//! Docker Agent in a throw-away sandbox, with an MCP server of the host: the
//! tools of this program, loaded into the gateway of the sandbox.
//!
//! The example is `agent-docker-agent`, plus what a program does to offer
//! tools of its own in a sandbox: it registers an MCP server, loads it into
//! the gateway of the sandbox, and checks from inside the sandbox that the
//! gateway serves its tools. Ask the agent to call the `sum`, `echo` or
//! `host_time` tool.
//!
//! # What the example does
//!
//! 1. When `sbx` starts this binary as the MCP server, it serves the tools
//!    on standard input and output, and does nothing else.
//! 2. It reads its command line, as
//!    `sbx run docker-agent [PATH] [-- AGENT_ARGS...]` reads it: a directory
//!    of the host for the agent to work on, and arguments for the agent.
//! 3. It connects to the daemon and forges the `docker-agent` kit from its
//!    published image, without the `sbx` CLI.
//! 4. It asks the MCP policy of the daemon whether the server may be
//!    registered, then registers this binary as a local MCP server with
//!    `sbx mcp add`: the registry of MCP servers is a file of the CLI.
//! 5. It looks for the API keys of the agent in the environment, one per
//!    model provider, and prepares each as a `ProxiedKey`: the sandbox only
//!    ever holds placeholders, which its proxy replaces with the keys in the
//!    requests to the API of each provider.
//! 6. It creates the sandbox: the placeholders of the keys, the SSH agent of
//!    the host and the workspace.
//! 7. It starts the sandbox, gives the keys to its proxy, loads the MCP
//!    server into the gateway of the sandbox, calls `sum` through the gateway
//!    from inside the sandbox, and opens the session of the agent in the
//!    terminal.
//! 8. It deletes the sandbox once the session ends, or on a failure, then
//!    the registration of the server.
//!
//! # Credentials
//!
//! Docker Agent takes the key of any model provider: `ANTHROPIC_API_KEY`,
//! `OPENAI_API_KEY`, `GEMINI_API_KEY` (or `GOOGLE_API_KEY`),
//! `OPENROUTER_API_KEY`, `GROQ_API_KEY`, `MISTRAL_API_KEY`, `NEBIUS_API_KEY`
//! or `XAI_API_KEY`. Each one the environment holds reaches the agent through
//! the proxy, for the hosts of its provider only. Without any, the daemon
//! gives the sandbox the credential it holds for the kit, and when it holds
//! none, the agent offers its own login inside the session.
//!
//! # Running it
//!
//! ```sh
//! just example agent-docker-agent-mcp
//! just example agent-docker-agent-mcp ~/my-project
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
use docker_sandbox::sandbox::{ProxiedKey, Sandbox};
use docker_sandbox_kit::{Agent, KitCache, KitForge};
use example_common::host::{self, RunArgs};
use example_common::mcp::{self, Registration, SandboxClient};
use example_common::terminal;
use serde_json::{Value, json};

/// The agent of the example, as `sbx create docker-agent` names it. Its
/// profile, in `docker-sandbox-kit`, knows its kit and the keys it takes.
const AGENT: Agent = Agent::DockerAgent;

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
    // published `docker-agent` kit from its image through the socket alone:
    // the package holds the kit as the CLI resolves it, so that the daemon
    // treats the sandbox as one the CLI created, and gives it the credential
    // it holds for the kit. The `KitCache` keeps the package for the next
    // runs.
    let client = Client::connect()
        .await
        .context("cannot reach sandboxd: is Docker Sandboxes (sbx) installed and running?")?;
    let package = KitCache::new()
        .with_dir(KITS)
        .package(&KitForge::agent(client.clone(), AGENT))
        .await
        .context("forging the docker-agent kit")?;
    eprintln!(
        "step 3: the docker-agent kit of {} is ready",
        AGENT.reference()
    );

    // Step 4: the MCP server, registered on the host. Its name is unique to
    // this run, as the name of the sandbox is.
    let name = format!("example-docker-agent-{}", std::process::id());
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
    // Step 5: the keys of the agent found in the environment.
    let keys = keys_from_env(package);

    // Step 6: the sandbox. The creation request starts from the package,
    // which knows the kit; each key adds the placeholder the agent reads;
    // the SSH agent and the workspace are those `sbx run` would give.
    let mut request = package.request(name)?;
    for key in &keys {
        request = request.with_proxied_key(key);
    }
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
        outcome = session(&sandbox, &keys, server, ssh_agent, run.agent_args) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 8: the deletion. The keys go with the sandbox: the proxy held
    // them for this sandbox only. The gateway of the sandbox goes with it
    // too.
    eprintln!("step 8: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Step 5: the API keys of the agent the environment holds, each prepared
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
    keys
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

/// Step 7: starts `sandbox`, gives `keys` to its proxy, loads the MCP server
/// `server` into its gateway, checks it from inside, and plugs the terminal
/// into the session of the agent until the agent exits.
async fn session(
    sandbox: &Sandbox,
    keys: &[ProxiedKey],
    server: &str,
    ssh_agent: Option<String>,
    agent_args: Vec<String>,
) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes: the guard holds one for as long as the agent runs.
    let _running = sandbox.ensure_running().await?;

    // The proxy of the sandbox takes the keys once it runs. The sandbox
    // already holds their placeholders, from its creation.
    if keys.is_empty() {
        eprintln!(
            "step 7: no key in the environment: the agent uses the credential the daemon holds \
             for its kit, or offers its own login"
        );
    } else {
        sandbox.push_proxied_keys(keys).await?;
        let described: Vec<String> = keys
            .iter()
            .map(|key| format!("{} for {}", key.env(), key.hosts().join(", ")))
            .collect();
        eprintln!(
            "step 7: keys given to the proxy of the sandbox: {}",
            described.join("; ")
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
    // host come from here, as `sbx run` passes them.
    let mut spec = AgentSessionSpec::default()
        .with_tty(terminal::size())
        .with_envs(host::session_env())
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
