//! Kiro in a throw-away sandbox, its kit forged through the socket alone, the
//! terminal plugged into its session.
//!
//! This is what `sbx run kiro` does, written with the library: a program
//! that opens agents for its users (an IDE, a web terminal, a tool of a
//! team) does the same, without the `sbx` CLI.
//!
//! # What the example does
//!
//! 1. It reads its command line, as `sbx run kiro [PATH] [-- AGENT_ARGS...]`
//!    reads it: a directory of the host for the agent to work on, and
//!    arguments for the agent.
//! 2. It connects to the daemon and forges the `kiro` kit from its published
//!    image, without the `sbx` CLI.
//! 3. It looks for `KIRO_API_KEY` in the environment. `sbx` knows no service
//!    for the key of Kiro, so the proxy of the sandbox has no hosts to write
//!    it into: the key goes into the session of the agent as a variable, as
//!    it is.
//! 4. It creates the sandbox: the SSH agent of the host and the workspace.
//! 5. It starts the sandbox and opens the session of the agent in the
//!    terminal, with what `sbx run` passes from the host, and the key when
//!    the environment holds one.
//! 6. It deletes the sandbox once the session ends, or on a failure.
//!
//! # Credentials
//!
//! `sbx` can inject no credential for Kiro: it knows no service for its key.
//! Sign in with the device flow the agent offers on its first run, or set
//! `KIRO_API_KEY`, given to the session of the agent as it is: unlike a key
//! the proxy holds, its value is then visible inside the sandbox.
//!
//! # Running it
//!
//! ```sh
//! just example agent-kiro
//! just example agent-kiro ~/my-project
//! ```

use anyhow::{Context, Result, anyhow};
use docker_sandbox::Client;
use docker_sandbox::exec::AgentSessionSpec;
use docker_sandbox::sandbox::Sandbox;
use docker_sandbox_kit::{Agent, KitCache, KitForge};
use example_common::host::{self, RunArgs};
use example_common::terminal;
use serde_json::Value;

/// The agent of the example, as `sbx create kiro` names it. Its profile, in
/// `docker-sandbox-kit`, knows its kit and the variable it reads its key
/// from.
const AGENT: Agent = Agent::Kiro;

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

#[tokio::main]
async fn main() -> Result<()> {
    // Step 1: the command line, read as `sbx run` reads it.
    let run = RunArgs::from_command_line()?;

    // Step 2: the client, and the kit of the agent. `KitForge` rebuilds the
    // published `kiro` kit from its image through the socket alone: the
    // package holds the kit as the CLI resolves it, so that the daemon treats
    // the sandbox as one the CLI created. The `KitCache` keeps the package
    // for the next runs.
    let client = Client::connect()
        .await
        .context("cannot reach sandboxd: is Docker Sandboxes (sbx) installed and running?")?;
    let package = KitCache::new()
        .with_dir(KITS)
        .package(&KitForge::agent(client.clone(), AGENT))
        .await
        .context("forging the kiro kit")?;
    eprintln!("step 2: the kiro kit of {} is ready", AGENT.reference());

    // Step 3: the key of the agent found in the environment.
    let forwarded = forwarded_from_env();

    // Step 4: the sandbox. The creation request starts from the package,
    // which knows the kit; the SSH agent and the workspace are those
    // `sbx run` would give. The key is no part of it: it goes into the
    // session of the agent, at step 5.
    let name = format!("example-kiro-{}", std::process::id());
    let mut request = package.request(&name)?;
    let ssh_agent = ssh_agent_socket(&client).await;
    if let Some(socket) = &ssh_agent {
        request = request.with_ssh_agent_socket(socket);
    }
    if let Some(dir) = &run.workspace {
        // Mounted read-write at its own path: the agent changes the files of
        // the host, and nothing has to be copied back.
        eprintln!("workspace {dir}: mounted read-write, the agent changes its files");
        request = request.with_workspace(dir);
    }
    eprintln!("step 4: creating sandbox {name}");
    let created = package.create_with(&client, &request).await?;
    if !created.withheld.is_empty() {
        // The kit declares these credentials, and the daemon gives the
        // sandbox none of their values: the agent will ask for a login.
        eprintln!(
            "the daemon withholds the credentials the kit declares: {}",
            created.withheld.join(", ")
        );
    }
    let sandbox = client.sandbox(created.name);

    // Step 5: the session of the agent, until it ends or until Ctrl-C.
    // Whatever happens, the program goes on to step 6.
    let outcome = tokio::select! {
        outcome = session(&sandbox, forwarded, ssh_agent, run.agent_args) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 6: the deletion. The session, and the key it was given, go with
    // the sandbox.
    eprintln!("step 6: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Step 3: the variables of the key of the agent the environment holds, as
/// `(name, value)` pairs for the session.
fn forwarded_from_env() -> Vec<(String, String)> {
    // `AGENT.keys()` is empty for Kiro: `sbx` knows no service for its key,
    // so no kit declares the hosts a `ProxiedKey` would be written into. The
    // profile names instead the variables that go into the sandbox as they
    // are: `KIRO_API_KEY`.
    AGENT
        .forwarded_env()
        .iter()
        .filter_map(|name| {
            std::env::var(name)
                .ok()
                .filter(|value| !value.is_empty())
                .map(|value| ((*name).to_owned(), value))
        })
        .collect()
}

/// The SSH agent socket of the host, as `sbx run` forwards it: none when the
/// `ssh.agentForwardingEnabled` setting of the daemon is off, else its
/// `ssh.agentSocketPath` setting, else `$SSH_AUTH_SOCK`.
async fn ssh_agent_socket(client: &Client) -> Option<String> {
    let daemon = client.daemon();
    if let Ok(enabled) = daemon.setting("ssh.agentForwardingEnabled").await
        && enabled.value == Value::Bool(false)
    {
        return None;
    }
    if let Ok(path) = daemon.setting("ssh.agentSocketPath").await
        && let Some(path) = path.value.as_str().filter(|path| !path.is_empty())
    {
        return Some(path.to_owned());
    }
    std::env::var("SSH_AUTH_SOCK")
        .ok()
        .filter(|socket| !socket.is_empty())
}

/// Step 5: starts `sandbox` and plugs the terminal into the session of the
/// agent, given the `forwarded` variables, until the agent exits.
async fn session(
    sandbox: &Sandbox,
    forwarded: Vec<(String, String)>,
    ssh_agent: Option<String>,
    agent_args: Vec<String>,
) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes: the guard holds one for as long as the agent runs.
    let _running = sandbox.ensure_running().await?;

    if forwarded.is_empty() {
        eprintln!(
            "step 5: no KIRO_API_KEY in the environment: sign in with the device flow the agent \
             offers"
        );
    } else {
        let names: Vec<&str> = forwarded.iter().map(|(name, _)| name.as_str()).collect();
        eprintln!(
            "step 5: {} given to the session of the agent as it is, visible inside the sandbox",
            names.join(", ")
        );
    }

    // The session of the agent the kit declares, in a terminal of the size
    // of this one. The daemon starts it with the environment of the request
    // only: the terminal type, the time zone and the desktop session of the
    // host come from here, as `sbx run` passes them. The key comes in clear,
    // as a variable of the session: unlike a key the proxy holds, the agent
    // and every command it runs can read its value inside the sandbox.
    let mut spec = AgentSessionSpec::default()
        .with_tty(terminal::size())
        .with_envs(host::session_env())
        .with_envs(forwarded)
        .with_args(agent_args);
    if let Some(socket) = ssh_agent {
        spec = spec.with_ssh_agent_socket(socket);
    }
    let code = terminal::relay(sandbox.agent_session(&spec).await?).await?;
    eprintln!("the agent exited with code {code}");
    Ok(())
}
