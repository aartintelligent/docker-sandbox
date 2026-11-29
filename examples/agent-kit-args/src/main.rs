//! Arguments a kit declares, chosen when the kit is compiled with the `sbx`
//! CLI: the model and the effort of the `claude` kit, as
//! `sbx create --kit-arg model=…` sets them.
//!
//! A kit declares its arguments with a default, a description and a pattern
//! or a list of values; the `claude` kit declares `model` and
//! `reasoningEffort`. The CLI resolves their values into the kit artifact
//! when it compiles the kit (`CompileJob::with_arg`): the sandbox gets them as
//! environment variables, and the install command of the kit writes them into
//! `~/.claude/settings.json`. A program that offers a choice of model compiles
//! one package per choice, once, and creates its sandboxes from it. The
//! `agent-kit-forge` example chooses the same arguments without the CLI, with
//! `KitForge::with_arg`.
//!
//! # What the example does
//!
//! 1. It connects to `sandboxd`, the daemon of Docker Sandboxes, through its
//!    Unix socket.
//! 2. It gets the package of the `claude` kit with `model=claude-haiku-5-5`
//!    and `reasoningEffort=low`: compiled by the `sbx` CLI the first time,
//!    then kept on disk for the next runs while it suits the daemon.
//! 3. It creates a sandbox from that package.
//! 4. It keeps the sandbox running and reads both values, in its environment
//!    and in the settings of Claude Code, without starting Claude: no
//!    credential is used.
//! 5. It deletes the sandbox, also when a step fails or Ctrl-C is pressed.
//!
//! # Running it
//!
//! ```sh
//! just example agent-kit-args
//! ```
//!
//! The first run compiles the kit with the `sbx` CLI, which must be
//! installed and run as the user owning the daemon: it creates a throw-away
//! sandbox once, and can take a few minutes while it pulls the images of the
//! kit.

use std::path::Path;

use anyhow::{Context, Result, anyhow, ensure};
use docker_sandbox::Client;
use docker_sandbox::exec::ExecSpec;
use docker_sandbox::kit::KitPackage;
use docker_sandbox::sandbox::Sandbox;
use docker_sandbox_kit::{CompileJob, KitCache, KitCompiler};
use serde_json::Value;

/// Where the kits compiled by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it was
/// compiled by the `sbx` version the daemon runs.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/kits");

/// The base kit, as `sbx create` names it.
const KIT: &str = "claude";

/// The model chosen for the sandbox.
const MODEL: &str = "claude-haiku-5-5";

/// The effort chosen for the sandbox.
const EFFORT: &str = "low";

#[tokio::main]
async fn main() -> Result<()> {
    // Step 1: the client. It finds the socket of the daemon of the current
    // user, checks that the daemon speaks a supported API version, and is
    // cheap to clone: one client serves the whole program.
    let client = Client::connect()
        .await
        .context("cannot reach sandboxd: is Docker Sandboxes (sbx) installed and running?")?;
    let health = client.health();
    eprintln!(
        "step 1: connected to sandboxd {} (API {})",
        health.version, health.api_version
    );

    // Step 2: the kit, with its arguments, as `--kit-arg` gives them.
    let package = compile(&client, &[("model", MODEL), ("reasoningEffort", EFFORT)]).await?;

    // Step 3: the sandbox. Its name is unique to this run, so that two runs
    // never meet. The package replays the creation request the CLI sent,
    // the arguments resolved in it.
    let name = format!("example-kit-args-{}", std::process::id());
    eprintln!("step 3: creating sandbox {name}");
    let created = package.create(&client, &name).await?;
    if !created.withheld.is_empty() {
        // The kit declares these credentials, and the daemon gives the
        // sandbox none of their values. The example never starts Claude, so
        // it needs none.
        eprintln!(
            "the daemon withholds the credentials the kit declares: {}",
            created.withheld.join(", ")
        );
    }
    let sandbox = client.sandbox(created.name);

    // Step 4: the work, until it ends or until Ctrl-C. Whatever happens,
    // the program goes on to step 5: a sandbox left behind would stay on the
    // daemon of the user.
    let outcome = tokio::select! {
        outcome = work(&sandbox) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 5: the deletion, stopped first if it runs. The error of the work
    // comes first, then the one of the deletion.
    eprintln!("step 5: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Step 2: the package of [`KIT`] compiled with the kit arguments `args`
/// (`name=value` for every kit, `kit.name=value` for one), from the cache
/// while it suits the daemon, else compiled by the `sbx` CLI.
async fn compile(client: &Client, args: &[(&str, &str)]) -> Result<KitPackage> {
    // The label names the composition in the messages, and the directory
    // the compiler writes the package to without a cache:
    // `claude@model=…,reasoningEffort=…`.
    let pairs: Vec<String> = args
        .iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect();
    let label = format!("{KIT}@{}", pairs.join(","));

    // The composition: the base kit, and each argument as `--kit-arg` takes
    // it. The CLI checks every value against the values or the pattern the
    // kit declares: an argument the kit does not declare, or a value it
    // refuses, fails the compilation before any sandbox is created from it.
    let mut job = CompileJob::new(KIT, Path::new(KITS).join(&label));
    for (name, value) in args {
        job = job.with_arg(*name, *value);
    }
    eprintln!(
        "step 2: the {label} kit, compiled with the sbx CLI or taken from the cache (a first \
         compilation can take a while)"
    );

    // The compiler runs `sbx create` once, found in the `PATH`, on a
    // throw-away sandbox, behind a proxy that keeps the exact bytes the CLI
    // sends: the package replays them through the socket alone. The work
    // directory holds the socket of that proxy, so its path is short (a Unix
    // socket path is limited to about 100 bytes) and unique to this run.
    let work = std::env::temp_dir().join(format!("example-kc-{}", std::process::id()));
    let compiler = KitCompiler::new("sbx", client.clone(), &work);

    // The cache keeps the package under `KITS`, by composition: a later run
    // with the same arguments takes it from there, as long as the daemon
    // runs the `sbx` version that compiled it; another choice of model is
    // another composition, compiled once too. With a directory, the cache
    // writes the package under it rather than to the output of the job.
    let package = KitCache::new()
        .with_dir(KITS)
        .compiled(&compiler, &job)
        .await;
    // The work directory held the sockets of the proxy only.
    let _ = std::fs::remove_dir_all(&work);
    package.with_context(|| format!("compiling the {label} kit"))
}

/// Step 4: keeps `sandbox` running and reads the values of the arguments in
/// its environment and in the settings of Claude Code.
async fn work(sandbox: &Sandbox) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes: the guard holds one for as long as the function runs.
    let _running = sandbox.ensure_running().await?;

    // The kit sets each argument in the variable it names: `printenv`
    // prints their values, one per line, in the order asked.
    let env = sandbox
        .exec(&ExecSpec::new([
            "printenv",
            "CLAUDE_MODEL",
            "CLAUDE_REASONING_EFFORT",
        ]))
        .await?
        .check()?
        .stdout;
    let env: Vec<&str> = env.lines().collect();
    ensure!(env == [MODEL, EFFORT], "unexpected environment: {env:?}");
    println!("environment of the sandbox: CLAUDE_MODEL={MODEL}, CLAUDE_REASONING_EFFORT={EFFORT}");

    // Only the two fields the install command writes from the arguments are
    // read from the settings. The file comes through the socket, as a tar
    // archive the daemon makes of it: no command runs in the sandbox.
    let settings = sandbox
        .read_file("/home/agent/.claude/settings.json")
        .await?;
    let settings: Value = serde_json::from_slice(&settings).context("settings.json is JSON")?;
    ensure!(
        settings["model"] == MODEL && settings["effortLevel"] == EFFORT,
        "unexpected settings: model {}, effortLevel {}",
        settings["model"],
        settings["effortLevel"]
    );
    println!("~/.claude/settings.json: model {MODEL}, effortLevel {EFFORT}");
    eprintln!("step 4: the arguments of the kit reached the sandbox");
    Ok(())
}
