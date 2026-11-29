//! Kiro run unattended on a task: one prompt, no terminal, and a check of its
//! work that does not trust the agent.
//!
//! This is the flow of a runner that gives tasks to an agent (fix a failing
//! build, review a change, migrate a code base), written by hand with the
//! library. The `blueprint` example runs the same kind of task from a
//! `SandboxSpec`, which does these steps in one call.
//!
//! # What the example does
//!
//! 1. It reads the prompt from its command line, or takes the default task:
//!    fix a small project whose test suite fails.
//! 2. It connects to the daemon and forges the `kiro` kit from its published
//!    image, without the `sbx` CLI; the kit declares the agent program and
//!    the options of its sessions.
//! 3. It writes the project on the host, under `examples/target/automation/`,
//!    with a pristine copy to compare with afterwards.
//! 4. It looks for `KIRO_API_KEY` in the environment. `sbx` knows no service
//!    for the key of Kiro, so the proxy of the sandbox has no hosts to write
//!    it into: the key goes to the agent as a variable, as it is.
//! 5. It creates the sandbox: the project as its workspace, read-write, and
//!    the copy read-only.
//! 6. It starts the sandbox and runs the tests once, to show that they fail.
//! 7. It runs the agent without a terminal, with the command the profile of
//!    the agent gives and the key, its output printed as it comes, under a
//!    deadline.
//! 8. It checks the work: the tests again, the diff against the copy, and the
//!    hosts the sandbox reached, as its proxy logged them. It exits with an
//!    error when the tests still fail.
//! 9. It deletes the sandbox, also on a failure; the project stays on the
//!    host.
//!
//! # Credentials
//!
//! Nobody can log in while the agent runs unattended: it needs
//! `KIRO_API_KEY` (paid plans) in the environment. `sbx` knows no service
//! secret for Kiro, so the key cannot go through the proxy of the sandbox:
//! it is passed to the agent process as it is, and is visible inside the
//! sandbox.
//!
//! # Running it
//!
//! ```sh
//! just example agent-kiro-automation
//! just example agent-kiro-automation "Add a div operation to calc.sh, with its tests"
//! ```
//!
//! The command comes from the [documentation of the agent][docs], through
//! its profile in `docker-sandbox-kit` (`Agent::headless`).
//!
//! [docs]: https://kiro.dev/docs/cli/headless

use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use docker_sandbox::Client;
use docker_sandbox::exec::{AttachSpec, ExecOutput, ExecSpec};
use docker_sandbox::kit::KitAgent;
use docker_sandbox::sandbox::{Sandbox, Workspace};
use docker_sandbox_kit::{Agent, KitCache, KitForge};
use example_common::task::{self, AgentOutput};
use tokio::io::AsyncWriteExt;

/// The agent of the example, as `sbx create kiro` names it. Its profile, in
/// `docker-sandbox-kit`, knows its kit, the variable it reads its key from
/// and how it runs a prompt without a terminal.
const AGENT: Agent = Agent::Kiro;

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

/// How long the agent may work on the task.
const DEADLINE: Duration = Duration::from_secs(15 * 60);

/// How long the exit code of the agent is awaited once its output has ended.
const EXIT_TIMEOUT: Duration = Duration::from_secs(30);

#[tokio::main]
async fn main() -> Result<()> {
    // Step 1: the prompt, from the command line or the default task.
    let words: Vec<String> = std::env::args().skip(1).collect();
    let prompt = if words.is_empty() {
        task::DEFAULT_PROMPT.to_owned()
    } else {
        words.join(" ")
    };

    // Step 2: the client, and the kit of the agent, forged from its
    // published image through the socket alone and kept for the next runs.
    // The kit declares the agent program and the options of its sessions
    // (`chat --trust-all-tools` for Kiro): the sandbox is the boundary of
    // what the agent may do.
    let client = Client::connect()
        .await
        .context("cannot reach sandboxd: is Docker Sandboxes (sbx) installed and running?")?;
    let package = KitCache::new()
        .with_dir(KITS)
        .package(&KitForge::agent(client.clone(), AGENT))
        .await
        .context("forging the kiro kit")?;
    let kit_agent = package
        .agent()
        .context("the kit declares no agent program")?
        .clone();
    eprintln!("step 2: the kiro kit of {} is ready", AGENT.reference());

    // Step 3: the project, on the host. It is mounted at its own path, so
    // that the agent changes the files of the host and nothing has to be
    // copied back; the pristine copy, mounted read-only, gives the diff
    // without the agent being able to alter it.
    let name = format!("example-kiro-auto-{}", std::process::id());
    let (project, original) = task::write_project(&name)?;
    eprintln!("step 3: the project is written to {project}");

    // Step 4: the key of the agent found in the environment.
    let forwarded = forwarded_from_env();

    // Step 5: the sandbox. The key is no part of it: it goes to the agent
    // alone, at step 7.
    let request = package
        .request(&name)?
        .with_workspace(&project)
        .with_additional_workspace(Workspace::new(&original).read_only());
    eprintln!("step 5: creating sandbox {name}");
    let created = package.create_with(&client, &request).await?;
    if !created.withheld.is_empty() {
        // The kit declares these credentials, and the daemon gives the
        // sandbox none of their values: without a key, the agent cannot log
        // in, unattended.
        eprintln!(
            "the daemon withholds the credentials the kit declares: {}",
            created.withheld.join(", ")
        );
    }
    let sandbox = client.sandbox(created.name);

    // Steps 6 to 8, until they end or until Ctrl-C. Whatever happens, the
    // program goes on to step 9.
    let outcome = tokio::select! {
        outcome = work(&sandbox, forwarded, &kit_agent, &prompt, &project, &original) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 9: the deletion. The agent, and the key it was given, go with
    // the sandbox; the project stays on the host, as the agent left it.
    eprintln!("step 9: deleting sandbox {name}; the project stays in {project}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Step 4: the variables of the key of the agent the environment holds, as
/// `(name, value)` pairs for the execution of the agent.
fn forwarded_from_env() -> Vec<(String, String)> {
    // `AGENT.keys()` is empty for Kiro: `sbx` knows no service for its key,
    // so no kit declares the hosts a `ProxiedKey` would be written into. The
    // profile names instead the variables that go into the sandbox as they
    // are: `KIRO_API_KEY`.
    let forwarded: Vec<(String, String)> = AGENT
        .forwarded_env()
        .iter()
        .filter_map(|name| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.is_empty())
                .map(|value| ((*name).to_owned(), value))
        })
        .collect();
    if forwarded.is_empty() {
        eprintln!(
            "step 4: no KIRO_API_KEY in the environment: sbx can inject no credential for Kiro, \
             and unattended, the agent cannot log in"
        );
    }
    forwarded
}

/// Steps 6 to 8: runs the agent on the project in `sandbox`, given the
/// `forwarded` variables, then checks its work.
async fn work(
    sandbox: &Sandbox,
    forwarded: Vec<(String, String)>,
    kit_agent: &KitAgent,
    prompt: &str,
    project: &str,
    original: &str,
) -> Result<()> {
    // Step 6: the sandbox runs as long as the guard holds its session.
    let _running = sandbox.ensure_running().await?;
    let before = tests(sandbox, project).await?;
    eprintln!(
        "step 6: tests before the agent: exit code {}",
        before.exit_code
    );

    // Step 7: the agent. The profile of the agent gives the command that runs
    // one prompt and exits, its program and the options of its sessions
    // taken from the kit, and the format of its output (text for Kiro).
    let headless = AGENT
        .headless(kit_agent, prompt)
        .context("the agent runs no prompt without a terminal")?;
    eprintln!(
        "step 7: running {} without a terminal",
        headless.command.join(" ")
    );
    if !forwarded.is_empty() {
        let names: Vec<&str> = forwarded.iter().map(|(name, _)| name.as_str()).collect();
        eprintln!(
            "step 7: {} given to the agent as it is, visible inside the sandbox",
            names.join(", ")
        );
    }
    // The key goes in clear, as a variable of the execution of the agent:
    // unlike a key the proxy holds, the agent and every command it runs can
    // read its value inside the sandbox.
    let spec = AttachSpec::new(headless.command)
        .with_working_dir(project)
        .with_envs(forwarded);
    let code = tokio::time::timeout(
        DEADLINE,
        run_agent(sandbox, &spec, AgentOutput::new(headless.output)),
    )
    .await
    .context("the agent did not finish within its deadline")??;
    eprintln!("step 7: the agent exited with code {code}");

    // Step 8: the check, which does not take the word of the agent: the
    // tests of the project, the diff against the pristine copy, and the
    // hosts the sandbox reached.
    let after = tests(sandbox, project).await?;
    print!("{}", after.stdout);
    let diff = sandbox
        .exec(&ExecSpec::new(["diff", "-ru", original, project]))
        .await?;
    println!("changes made by the agent:\n{}", diff.stdout);
    report_network(sandbox).await?;
    after
        .check()
        .map(drop)
        .context("the tests still fail after the agent")
}

/// Runs the test suite of the project in `sandbox`. A failing suite is an
/// output, with its exit code, not an error.
async fn tests(sandbox: &Sandbox, project: &str) -> Result<ExecOutput> {
    Ok(sandbox
        .exec(&ExecSpec::new(["sh", "test.sh"]).with_working_dir(project))
        .await?)
}

/// Step 7: runs `spec` in `sandbox` without a terminal, prints its output as
/// it comes, and returns its exit code.
async fn run_agent(sandbox: &Sandbox, spec: &AttachSpec, mut printed: AgentOutput) -> Result<i32> {
    // An attached execution streams its output while it runs, where `exec`
    // would return it at the end. Its three parts are used apart: the input,
    // the output, and the control that waits for the exit code.
    let (mut input, mut output, control) = sandbox.attach(spec).await?.split();
    // Nothing is typed: closing the input keeps the agent from waiting for
    // it.
    input.shutdown().await?;
    while let Some(chunk) = output.next().await {
        let chunk = chunk?;
        printed.print(chunk.stream, &chunk.data)?;
    }
    printed.finish()?;
    Ok(control.wait(EXIT_TIMEOUT).await?)
}

/// Step 8: prints the hosts the sandbox reached or was refused, as the proxy
/// of the daemon logged them.
async fn report_network(sandbox: &Sandbox) -> Result<()> {
    let log = sandbox
        .client()
        .policy()
        .log()
        .await?
        .for_sandbox(sandbox.name());
    for host in &log.allowed_hosts {
        eprintln!(
            "network: reached {} ({} times)",
            host.host, host.count_since
        );
    }
    for host in &log.blocked_hosts {
        eprintln!(
            "network: refused {} ({} times)",
            host.host, host.count_since
        );
    }
    Ok(())
}
