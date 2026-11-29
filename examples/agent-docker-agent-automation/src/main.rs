//! Docker Agent run unattended on a task: one prompt, no terminal, and a
//! check of its work that does not trust the agent.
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
//! 2. It connects to the daemon and forges the `docker-agent` kit from its
//!    published image, without the `sbx` CLI; the kit declares the agent
//!    program and the options of its sessions.
//! 3. It writes the project on the host, under `examples/target/automation/`,
//!    with a pristine copy to compare with afterwards.
//! 4. It looks for the API keys of the agent in the environment, one per
//!    model provider, and prepares each as a `ProxiedKey`: the sandbox only
//!    ever holds placeholders.
//! 5. It creates the sandbox: the project as its workspace, read-write, the
//!    copy read-only, and the placeholders of the keys.
//! 6. It starts the sandbox, gives the keys to its proxy, and runs the tests
//!    once, to show that they fail.
//! 7. It runs the agent without a terminal, with the command the profile of
//!    the agent gives, its output printed as it comes, under a deadline.
//! 8. It checks the work: the tests again, the diff against the copy, and the
//!    hosts the sandbox reached, as its proxy logged them. It exits with an
//!    error when the tests still fail.
//! 9. It deletes the sandbox, also on a failure; the project stays on the
//!    host.
//!
//! # Credentials
//!
//! Nobody can log in while the agent runs unattended: it needs the key of a
//! model provider in the environment (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`,
//! …), which reaches it through the proxy of the sandbox alone, or a
//! credential the daemon holds for the kit.
//!
//! # Running it
//!
//! ```sh
//! just example agent-docker-agent-automation
//! just example agent-docker-agent-automation "Add a div operation to calc.sh, with its tests"
//! ```
//!
//! The command comes from the [documentation of the agent][docs], through
//! its profile in `docker-sandbox-kit` (`Agent::headless`).
//!
//! [docs]: https://docs.docker.com/ai/docker-agent/guides/headless/

use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use docker_sandbox::Client;
use docker_sandbox::exec::{AttachSpec, ExecOutput, ExecSpec};
use docker_sandbox::kit::{KitAgent, KitPackage};
use docker_sandbox::sandbox::{ProxiedKey, Sandbox, Workspace};
use docker_sandbox_kit::{Agent, KitCache, KitForge};
use example_common::task::{self, AgentOutput};
use tokio::io::AsyncWriteExt;

/// The agent of the example, as `sbx create docker-agent` names it. Its
/// profile, in `docker-sandbox-kit`, knows its kit, the keys it takes and how
/// it runs a prompt without a terminal.
const AGENT: Agent = Agent::DockerAgent;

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
    // (`run --yolo` for Docker Agent): the sandbox is the boundary of what
    // the agent may do.
    let client = Client::connect()
        .await
        .context("cannot reach sandboxd: is Docker Sandboxes (sbx) installed and running?")?;
    let package = KitCache::new()
        .with_dir(KITS)
        .package(&KitForge::agent(client.clone(), AGENT))
        .await
        .context("forging the docker-agent kit")?;
    let kit_agent = package
        .agent()
        .context("the kit declares no agent program")?
        .clone();
    eprintln!(
        "step 2: the docker-agent kit of {} is ready",
        AGENT.reference()
    );

    // Step 3: the project, on the host. It is mounted at its own path, so
    // that the agent changes the files of the host and nothing has to be
    // copied back; the pristine copy, mounted read-only, gives the diff
    // without the agent being able to alter it.
    let name = format!("example-docker-agent-auto-{}", std::process::id());
    let (project, original) = task::write_project(&name)?;
    eprintln!("step 3: the project is written to {project}");

    // Step 4: the keys of the agent found in the environment.
    let keys = keys_from_env(&package);

    // Step 5: the sandbox.
    let mut request = package
        .request(&name)?
        .with_workspace(&project)
        .with_additional_workspace(Workspace::new(&original).read_only());
    for key in &keys {
        request = request.with_proxied_key(key);
    }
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
        outcome = work(&sandbox, &keys, &kit_agent, &prompt, &project, &original) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 9: the deletion. The keys go with the sandbox; the project stays
    // on the host, as the agent left it.
    eprintln!("step 9: deleting sandbox {name}; the project stays in {project}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Step 4: the API keys of the agent the environment holds, each prepared
/// for the proxy of the sandbox.
fn keys_from_env(package: &KitPackage) -> Vec<ProxiedKey> {
    let mut keys = Vec::new();
    // The profile of the agent names its keys: the service of the kits each
    // belongs to, and the variables the agent reads it from, in order of
    // preference. Docker Agent takes one key per model provider, eight in
    // all (`anthropic` from `ANTHROPIC_API_KEY`, `openai` from
    // `OPENAI_API_KEY`, `google` from `GEMINI_API_KEY` or else
    // `GOOGLE_API_KEY`, then `openrouter`, `groq`, `mistral`, `nebius` and
    // `xai`): the loop gives it every key the environment holds, each to the
    // hosts of its own service.
    for key in AGENT.keys() {
        let found = key.env.iter().find_map(|env| {
            std::env::var(env)
                .ok()
                .filter(|value| !value.is_empty())
                .map(|value| (*env, value))
        });
        let Some((env, value)) = found else {
            continue;
        };
        // `for_service` takes the hosts the kits of the package declare for
        // the service: the proxy writes the key into the requests to those
        // hosts only, so that no provider receives the key of another. A key
        // whose service no kit declares has nowhere to go.
        match ProxiedKey::for_service(package, key.service, env, value) {
            Ok(proxied) => keys.push(proxied),
            Err(error) => eprintln!("{env} is left out: {error}"),
        }
    }
    if keys.is_empty() {
        eprintln!(
            "step 4: no key in the environment: the agent relies on the credential the daemon \
             holds for its kit; unattended, it cannot log in"
        );
    }
    keys
}

/// Steps 6 to 8: runs the agent on the project in `sandbox`, then checks its
/// work.
async fn work(
    sandbox: &Sandbox,
    keys: &[ProxiedKey],
    kit_agent: &KitAgent,
    prompt: &str,
    project: &str,
    original: &str,
) -> Result<()> {
    // Step 6: the sandbox runs as long as the guard holds its session, and
    // its proxy takes the keys once it runs.
    let _running = sandbox.ensure_running().await?;
    if !keys.is_empty() {
        sandbox.push_proxied_keys(keys).await?;
        let described: Vec<String> = keys
            .iter()
            .map(|key| format!("{} for {}", key.env(), key.hosts().join(", ")))
            .collect();
        eprintln!(
            "step 6: keys given to the proxy of the sandbox: {}",
            described.join("; ")
        );
    }
    let before = tests(sandbox, project).await?;
    eprintln!(
        "step 6: tests before the agent: exit code {}",
        before.exit_code
    );

    // Step 7: the agent. The profile of the agent gives the command that runs
    // one prompt and exits, its program and the options of its sessions
    // taken from the kit, and the format of its output (text for Docker
    // Agent).
    let headless = AGENT
        .headless(kit_agent, prompt)
        .context("the agent runs no prompt without a terminal")?;
    eprintln!(
        "step 7: running {} without a terminal",
        headless.command.join(" ")
    );
    let spec = AttachSpec::new(headless.command).with_working_dir(project);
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
