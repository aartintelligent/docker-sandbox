//! Kiro in a throw-away sandbox, with an MCP server of the host: the tools of
//! this program, loaded into the gateway of the sandbox.
//!
//! The example is `agent-kiro`, plus what a program does to offer tools of
//! its own in a sandbox: it registers an MCP server, loads it into the
//! gateway of the sandbox, and checks from inside the sandbox that the
//! gateway serves its tools. Ask the agent to call the `sum`, `echo` or
//! `host_time` tool.
//!
//! # What the example does
//!
//! 1. When `sbx` starts this binary as the MCP server, it serves the tools
//!    on standard input and output, and does nothing else.
//! 2. It reads its command line, as `sbx run kiro [PATH] [-- AGENT_ARGS...]`
//!    reads it: a directory of the host for the agent to work on, and
//!    arguments for the agent.
//! 3. It connects to the daemon and forges the `kiro` kit from its published
//!    image, without the `sbx` CLI.
//! 4. It asks the MCP policy of the daemon whether the server may be
//!    registered, then registers this binary as a local MCP server with
//!    `sbx mcp add`: the registry of MCP servers is a file of the CLI.
//! 5. It looks for `KIRO_API_KEY` in the environment. `sbx` knows no service
//!    for the key of Kiro, so the proxy of the sandbox has no hosts to write
//!    it into: the key goes into the session of the agent as a variable, as
//!    it is.
//! 6. It creates the sandbox: the SSH agent of the host and the workspace.
//! 7. It starts the sandbox, loads the MCP server into the gateway of the
//!    sandbox, calls `sum` through the gateway from inside the sandbox, and
//!    opens the session of the agent in the terminal, with the key when the
//!    environment holds one.
//! 8. It deletes the sandbox once the session ends, or on a failure, then
//!    the registration of the server.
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
//! just example agent-kiro-mcp
//! just example agent-kiro-mcp ~/my-project
//! ```
//!
//! The check from inside the sandbox runs the `mcp-client` program of the
//! examples, built for Linux: `rustup target add x86_64-unknown-linux-musl`
//! (or `aarch64-unknown-linux-musl` on an Arm machine).

use anyhow::{Context, Result, anyhow, ensure};
use docker_sandbox::Client;
use docker_sandbox::exec::AgentSessionSpec;
use docker_sandbox::kit::KitPackage;
use docker_sandbox::mcp::McpServerCheck;
use docker_sandbox::sandbox::Sandbox;
use docker_sandbox_kit::{Agent, KitCache, KitForge};
use example_common::host::{self, RunArgs};
use example_common::mcp::{self, Registration, SandboxClient};
use example_common::terminal;
use serde_json::{Value, json};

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
    // Step 1: the MCP server. `sbx` starts the binary it registered with
    // the argument `mcp-serve` (step 4): then the program serves the tools
    // of the examples with `rmcp`, on standard input and output, and stops
    // there.
    if mcp::serve_if_requested().await? {
        return Ok(());
    }

    // Step 2: the command line, read as `sbx run` reads it.
    let run = RunArgs::from_command_line()?;

    // Step 3: the client, and the kit of the agent. `KitForge` rebuilds the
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
    eprintln!("step 3: the kiro kit of {} is ready", AGENT.reference());

    // Step 4: the MCP server, registered on the host. Its name is unique to
    // this run, as the name of the sandbox is.
    let name = format!("example-kiro-{}", std::process::id());
    let server = format!("{name}-tools");
    let registration = register(&client, &server).await?;

    // Steps 5 to 8, after which the registration is removed in every case:
    // it would stay in the registry of the CLI otherwise.
    let outcome = run_sandbox(&client, &package, &name, &server, run).await;
    let removed = registration.remove().await;
    outcome?;
    removed?;
    Ok(())
}

/// Step 4: registers this binary as the local MCP server `server`, once the
/// MCP policy of the daemon allows it.
async fn register(client: &Client, server: &str) -> Result<Registration> {
    // The command `sbx` will start the server with: this binary, with
    // `mcp-serve`. The daemon answers whether its policy allows that server;
    // `sbx mcp add` asks the same before it registers one.
    let command = mcp::serve_command()?;
    let check = client
        .mcp()
        .check_registration(&McpServerCheck::local(server, &command))
        .await?;
    ensure!(
        check.allowed,
        "the MCP policy of the daemon refuses the server {server}"
    );
    eprintln!("step 4: the MCP policy of the daemon allows the server {server}");
    Registration::add(server, &command).await
}

/// Steps 5 to 8: the sandbox of the agent, with the MCP server `server`.
async fn run_sandbox(
    client: &Client,
    package: &KitPackage,
    name: &str,
    server: &str,
    run: RunArgs,
) -> Result<()> {
    // Step 5: the key of the agent found in the environment.
    let forwarded = forwarded_from_env();

    // Step 6: the sandbox. The creation request starts from the package,
    // which knows the kit; the SSH agent and the workspace are those
    // `sbx run` would give. The key is no part of it: it goes into the
    // session of the agent, at step 7.
    let mut request = package.request(name)?;
    let ssh_agent = ssh_agent_socket(client).await;
    if let Some(socket) = &ssh_agent {
        request = request.with_ssh_agent_socket(socket);
    }
    if let Some(dir) = &run.workspace {
        // Mounted read-write at its own path: the agent changes the files of
        // the host, and nothing has to be copied back.
        eprintln!("workspace {dir}: mounted read-write, the agent changes its files");
        request = request.with_workspace(dir);
    }
    eprintln!("step 6: creating sandbox {name}");
    let created = package.create_with(client, &request).await?;
    if !created.withheld.is_empty() {
        // The kit declares these credentials, and the daemon gives the
        // sandbox none of their values: the agent will ask for a login.
        eprintln!(
            "the daemon withholds the credentials the kit declares: {}",
            created.withheld.join(", ")
        );
    }
    let sandbox = client.sandbox(created.name);

    // Step 7: the session of the agent, until it ends or until Ctrl-C.
    // Whatever happens, the program goes on to step 8.
    let outcome = tokio::select! {
        outcome = session(&sandbox, forwarded, server, ssh_agent, run.agent_args) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 8: the deletion. The session, and the key it was given, go with
    // the sandbox, and so does the gateway of the sandbox.
    eprintln!("step 8: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Step 5: the variables of the key of the agent the environment holds, as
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

/// Step 7: starts `sandbox`, loads the MCP server `server` into its gateway,
/// checks it from inside, and plugs the terminal into the session of the
/// agent, given the `forwarded` variables, until the agent exits.
async fn session(
    sandbox: &Sandbox,
    forwarded: Vec<(String, String)>,
    server: &str,
    ssh_agent: Option<String>,
    agent_args: Vec<String>,
) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes: the guard holds one for as long as the agent runs.
    let _running = sandbox.ensure_running().await?;

    if forwarded.is_empty() {
        eprintln!(
            "step 7: no KIRO_API_KEY in the environment: sign in with the device flow the agent \
             offers"
        );
    } else {
        let names: Vec<&str> = forwarded.iter().map(|(name, _)| name.as_str()).collect();
        eprintln!(
            "step 7: {} given to the session of the agent as it is, visible inside the sandbox",
            names.join(", ")
        );
    }

    // The gateway of the sandbox starts the registered server on the host
    // and relays its tools inside the sandbox: until the server is loaded,
    // the gateway does not offer them.
    sandbox.load_mcp_server(server).await?;
    eprintln!("step 7: MCP server {server} loaded into the gateway of the sandbox");
    check_gateway(sandbox).await?;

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

/// Calls the `sum` tool through the gateway of `sandbox`, from inside the
/// sandbox, where the agent runs.
///
/// The gateway answers inside the sandbox only: its port on the host refuses
/// requests that do not come through the proxy of the sandbox. The
/// `mcp-client` program of the examples, built for Linux and copied into the
/// sandbox, talks to it from there.
async fn check_gateway(sandbox: &Sandbox) -> Result<()> {
    let url = sandbox
        .mcp_gateway()
        .await?
        .url
        .context("the gateway has no URL")?;
    let client = SandboxClient::install(sandbox).await?;
    // The gateway names the tools of a server after it: the listing gives
    // the name of `sum` as the gateway offers it.
    let listing = client.list(&url).await?;
    let sum = listing
        .tool("sum")
        .context("the gateway lists no sum tool")?;
    let answer = client.call(&url, sum, &json!({ "a": 2, "b": 3 })).await?;
    ensure!(answer == "5", "the gateway answered sum(2, 3) = {answer}");
    eprintln!(
        "step 7: checked from inside the sandbox: the gateway answers sum(2, 3) = 5, ask the \
         agent to call its `sum` tool"
    );
    Ok(())
}
