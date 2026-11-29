//! A Git repository given to a shell sandbox in clone mode, worked on inside,
//! and the work fetched back on the host, through the socket alone.
//!
//! A program that gives a repository to an agent and reviews its work before
//! it lands (a code review bot, a runner of coding tasks) works this way: the
//! agent commits in a clone of its own, and the program fetches its commits
//! into the repository of the host, where they wait as a remote branch.
//!
//! In clone mode (`CreateRequest::with_cloned_workspace`, `sbx run --clone`)
//! the sandbox works on a private clone of the repository, at the same path
//! and with its history, while the repository of the host is mounted
//! read-only at `/run/sandbox/source`: the agent can neither change it nor
//! push to it, and its commits stay in the sandbox until the host fetches
//! them.
//!
//! The `sbx` CLI fetches them through a Git remote whose `uploadpack` runs
//! `sbx upload-pack <sandbox>`: `git upload-pack` started in the sandbox, its
//! standard input and output relayed over the socket. This example does the
//! same with the library: `git fetch --upload-pack` runs the example binary
//! again as `upload-pack <sandbox> <repository>`, which relays the exchange of
//! Git to an interactive execution of `git upload-pack` in the sandbox. No
//! remote is written to the configuration of the repository.
//!
//! # What the example does
//!
//! 1. When `git fetch` starts this binary as its `uploadpack`, it relays its
//!    standard input and output to `git upload-pack` in the sandbox, exits
//!    with its code, and does nothing else.
//! 2. It connects to `sandboxd`, the daemon of Docker Sandboxes, through its
//!    Unix socket.
//! 3. It gets the `shell` kit, forged from its published image without the
//!    `sbx` CLI, then kept on disk for the next runs.
//! 4. It makes a repository with one commit on the host, under
//!    `examples/target/clone/`.
//! 5. It creates a sandbox from that kit, the repository given in clone mode.
//! 6. It starts the sandbox, and works in the clone as an agent would: it
//!    reads the history, commits a file, and tries to write to the repository
//!    of the host, which stays as it was.
//! 7. It fetches the commit of the sandbox on the host, as `sandbox/main`,
//!    through the relay of step 1.
//! 8. It deletes the sandbox, also when a step fails or Ctrl-C is pressed.
//!    The repository is left there to be looked at (`git log sandbox/main`).
//!
//! # Running it
//!
//! ```sh
//! just example shell-clone
//! ```
//!
//! It needs `git` on the host.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use docker_sandbox::Client;
use docker_sandbox::exec::{AttachSpec, ExecSpec, OutputStream};
use docker_sandbox::sandbox::Sandbox;
use docker_sandbox_kit::{Agent, KitCache, KitForge};
use tokio::io::AsyncWriteExt;

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

/// Directory of the repositories made by the runs.
const RUNS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/clone");

/// First argument with which `git fetch` runs the example binary as the
/// relay of `git upload-pack`.
const RELAY: &str = "upload-pack";

/// User of the sandbox that owns the clone, as the CLI runs `git upload-pack`.
const AGENT_UID: &str = "1000";

/// How long `git upload-pack` may take to exit once Git is done.
const EXIT_TIMEOUT: Duration = Duration::from_secs(30);

/// What the agent does in the clone: look at the history, commit a file,
/// then try to write to the repository of the host.
const AGENT_WORK: &str = "\
pwd
git log --format=%s
printf 'written in the sandbox\\n' > AGENT.md
git add AGENT.md
git -c user.name=agent -c user.email=agent@example.invalid -c commit.gpgsign=false \
    commit -q -m 'agent work'
touch /run/sandbox/source/AGENT.md 2>/dev/null && echo source-writable || echo source-read-only";

#[tokio::main]
async fn main() -> Result<()> {
    // Step 1: the relay. `git fetch` runs this binary again as its
    // `uploadpack`, with `upload-pack <sandbox> <repository>` and the URL of
    // the remote appended (step 7): then the program relays the exchange of
    // Git, and exits with the code of `git upload-pack`.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [command, sandbox, repository, ..] = args.as_slice()
        && command == RELAY
    {
        let code = upload_pack(sandbox, repository).await?;
        std::process::exit(code);
    }

    // Step 2: the client. It finds the socket of the daemon of the current
    // user and checks that the daemon speaks a supported API version.
    let client = Client::connect()
        .await
        .context("cannot reach sandboxd: is Docker Sandboxes (sbx) installed and running?")?;
    let health = client.health();
    eprintln!(
        "step 2: connected to sandboxd {} (API {})",
        health.version, health.api_version
    );

    // Step 3: the kit. The daemon cannot resolve a kit by its name: it
    // creates a sandbox from a kit package. `KitForge` rebuilds the `shell`
    // kit from its published image, through the socket alone; the `KitCache`
    // keeps the package in `KITS` for the next runs, while it suits the
    // daemon.
    let package = KitCache::new()
        .with_dir(KITS)
        .package(&KitForge::agent(client.clone(), Agent::Shell))
        .await
        .context("forging the shell kit")?;
    eprintln!("step 3: the shell kit is ready");

    // Step 4: the repository of the host, in a directory named after the
    // sandbox, which is unique to this run.
    let name = format!("example-clone-{}", std::process::id());
    let repository = seed(&PathBuf::from(RUNS).join(&name))?;
    eprintln!("step 4: repository made at {repository}");
    println!("repository of the host: one commit, `seed`");

    // Step 5: the sandbox. The creation request starts from the package,
    // which knows the kit; the repository is given in clone mode: the daemon
    // clones it into the sandbox at the same path, and mounts the original
    // read-only beside it.
    let request = package.request(&name)?.with_cloned_workspace(&repository);
    eprintln!("step 5: creating sandbox {name}");
    let created = package.create_with(&client, &request).await?;
    if !created.withheld.is_empty() {
        // The kit declares these credentials, and no bindings file authorizes
        // them: the daemon gives the sandbox none of their values.
        eprintln!(
            "the daemon withholds the credentials the kit declares: {}",
            created.withheld.join(", ")
        );
    }
    let sandbox = client.sandbox(created.name);

    // Steps 6 and 7, until they end or until Ctrl-C. Whatever happens, the
    // program goes on to step 8: a sandbox left behind would stay on the
    // daemon of the user.
    let outcome = tokio::select! {
        outcome = work(&sandbox, &repository) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 8: the deletion, and the clone with it: what was not fetched is
    // lost. The repository of the host stays.
    eprintln!("step 8: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Steps 6 and 7: works in the clone of `sandbox`, then fetches the work
/// into `repository`, the repository of the host.
async fn work(sandbox: &Sandbox, repository: &str) -> Result<()> {
    // Step 6: the daemon stops a sandbox about 30 seconds after its last
    // session closes; the guard holds one until the end of the function.
    // Each execution starts in the workspace, here the clone.
    let _running = sandbox.ensure_running().await?;
    let output = sandbox.exec(&ExecSpec::shell(AGENT_WORK)).await?.check()?;
    let lines: Vec<&str> = output.stdout.lines().collect();
    ensure!(
        lines == [repository, "seed", "source-read-only"],
        "unexpected work in the sandbox: {lines:?}"
    );
    println!(
        "in the sandbox: a clone at the same path, with the history, and the source read-only"
    );
    println!("the agent committed `agent work` in its clone");
    // The commit stays in the clone: nothing reaches the host by itself.
    ensure!(
        git(Path::new(repository), &["log", "--format=%s"])? == "seed\n",
        "the commit reached the repository of the host on its own"
    );
    eprintln!("step 6: the agent committed in its clone, the host repository is unchanged");
    println!("the repository of the host still has one commit");

    // Step 7: `git fetch` runs the relay through a shell, with the URL
    // appended: the URL only names the sandbox, as the remote of the CLI
    // does. The refspec puts the branches of the clone under `sandbox/`,
    // beside those of the host, which stay untouched.
    let exe = std::env::current_exe().context("finding the example binary")?;
    let upload_pack = format!(
        "'{}' {RELAY} {} '{repository}'",
        exe.display(),
        sandbox.name()
    );
    git(
        Path::new(repository),
        &[
            "fetch",
            "-q",
            "--upload-pack",
            &upload_pack,
            &format!("/sandbox/{}", sandbox.name()),
            "+refs/heads/*:refs/remotes/sandbox/*",
        ],
    )?;
    let fetched = git(
        Path::new(repository),
        &["log", "--format=%s", "sandbox/main"],
    )?;
    ensure!(
        fetched == "agent work\nseed\n",
        "unexpected history fetched: {fetched:?}"
    );
    let file = git(Path::new(repository), &["show", "sandbox/main:AGENT.md"])?;
    eprintln!("step 7: the work of the sandbox fetched as sandbox/main");
    println!(
        "fetched on the host as sandbox/main: `agent work` on top of `seed`, AGENT.md reads {:?}",
        file.trim_end()
    );
    Ok(())
}

/// Step 1: relays standard input and output to `git upload-pack repository`
/// in the sandbox `name`, and returns its exit code: the `uploadpack` side of
/// a `git fetch` from the sandbox.
async fn upload_pack(name: &str, repository: &str) -> Result<i32> {
    // A process of its own, started by `git`: it connects to the daemon
    // again, and only knows the sandbox by its name.
    let client = Client::connect()
        .await
        .context("cannot reach sandboxd: is Docker Sandboxes (sbx) installed and running?")?;
    let sandbox = client.sandbox(name);
    // An interactive execution, whose standard input stays open: Git talks
    // both ways. It runs as the owner of the clone, as the CLI runs it.
    let mut spec = AttachSpec::new(["git", "upload-pack", repository])
        .with_user(AGENT_UID)
        .with_working_dir("/");
    // Git asks for its protocol version through the environment.
    if let Ok(protocol) = std::env::var("GIT_PROTOCOL") {
        spec = spec.with_env("GIT_PROTOCOL", protocol);
    }
    // The session splits into its standard input, its outputs, told apart
    // chunk by chunk, and the control that waits for its exit code.
    let (mut input, mut output, control) = sandbox.attach(&spec).await?.split();
    tokio::spawn(async move {
        let mut stdin = tokio::io::stdin();
        // The end of the input of `git fetch` closes the one of `git
        // upload-pack`, which then knows the exchange is over.
        if tokio::io::copy(&mut stdin, &mut input).await.is_ok() {
            let _ = input.shutdown().await;
        }
    });
    let mut stdout = tokio::io::stdout();
    let mut stderr = tokio::io::stderr();
    while let Some(chunk) = output.next().await {
        let chunk = chunk?;
        // Git waits for each answer before it sends more: flush every chunk.
        match chunk.stream {
            OutputStream::Stdout => {
                stdout.write_all(&chunk.data).await?;
                stdout.flush().await?;
            }
            OutputStream::Stderr => stderr.write_all(&chunk.data).await?,
        }
    }
    Ok(control.wait(EXIT_TIMEOUT).await?)
}

/// Step 4: makes a repository with one commit in `dir`, and returns its
/// canonical path: the clone of the sandbox sits at that same path.
fn seed(dir: &Path) -> Result<String> {
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    git(dir, &["init", "-q", "-b", "main", "repo"])?;
    let repository = dir.join("repo").canonicalize()?;
    std::fs::write(
        repository.join("README.md"),
        "made by the shell-clone example\n",
    )?;
    git(&repository, &["add", "README.md"])?;
    git(&repository, &["commit", "-q", "-m", "seed"])?;
    repository
        .to_str()
        .map(str::to_owned)
        .context("the path of the repository is not UTF-8")
}

/// Runs `git args` in `dir`, without the hooks, signing and identity of the
/// user, and returns its standard output.
fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let output = std::process::Command::new("git")
        .current_dir(dir)
        .args([
            "-c",
            "user.name=example",
            "-c",
            "user.email=example@example.invalid",
        ])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .output()
        .context("running git")?;
    if !output.status.success() {
        bail!(
            "git {}: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8(output.stdout)?)
}
