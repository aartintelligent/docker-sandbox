//! An MCP server loaded into the gateway of a sandbox, then checked from
//! inside the sandbox with an MCP client, the way the agent of the sandbox
//! would use it.
//!
//! A program gives the agent of a sandbox tools of its own this way: the
//! server runs on the host, registered with the `sbx` CLI, and the gateway of
//! the sandbox relays its tools to the agent at
//! `http://mcp-gateway.docker.internal/mcp`. The server never runs in the
//! sandbox, and the program decides which servers each sandbox sees.
//!
//! # What the example does
//!
//! 1. When `sbx` starts this binary as the MCP server, it serves the tools
//!    on standard input and output, and does nothing else.
//! 2. It connects to the daemon, reads which MCP gateway it uses, and forges
//!    the `shell` kit from its published image, without the `sbx` CLI.
//! 3. It asks the MCP policy of the daemon whether the server may be
//!    registered, then registers this binary as a local MCP server with
//!    `sbx mcp add`: the registry of MCP servers is a file of the CLI.
//! 4. It creates a shell sandbox.
//! 5. It loads the server into the gateway of the sandbox, and runs the
//!    `mcp-client` program inside the sandbox: it lists the tools and calls
//!    `sum`.
//! 6. It shows that the port of the gateway on the host refuses a request
//!    that does not come through the proxy of the sandbox, then unloads the
//!    server and lists what the gateway still offers.
//! 7. It deletes the sandbox, also when a step fails or Ctrl-C is pressed,
//!    then removes the registration of the server.
//!
//! # Running it
//!
//! ```sh
//! just example mcp-gateway
//! ```
//!
//! The client inside the sandbox is the `mcp-client` program of the
//! examples, built for Linux: `rustup target add x86_64-unknown-linux-musl`
//! (or `aarch64-unknown-linux-musl` on an Arm machine).

use anyhow::{Context, Result, anyhow, ensure};
use docker_sandbox::Client;
use docker_sandbox::kit::KitPackage;
use docker_sandbox::mcp::McpServerCheck;
use docker_sandbox::sandbox::Sandbox;
use docker_sandbox_kit::{Agent, KitCache, KitForge};
use example_common::mcp::{self, Registration, SandboxClient};
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

#[tokio::main]
async fn main() -> Result<()> {
    // Step 1: the MCP server. `sbx` starts the binary it registered with
    // the argument `mcp-serve` (step 3): then the program serves the tools
    // of the examples with `rmcp`, on standard input and output, and stops
    // there.
    if mcp::serve_if_requested().await? {
        return Ok(());
    }

    // Step 2: the client, and the kit. The gateway mode says whether the
    // sandboxes of the daemon use its local gateway or a remote one.
    let client = Client::connect()
        .await
        .context("cannot reach sandboxd: is Docker Sandboxes (sbx) installed and running?")?;
    let health = client.health();
    eprintln!(
        "step 2: connected to sandboxd {} (API {})",
        health.version, health.api_version
    );
    let mode = client.mcp().gateway_mode().await?;
    println!("MCP gateway of the daemon: {}", mode.decision);
    // `KitForge` rebuilds the `shell` kit from its published image, through
    // the socket alone; the `KitCache` keeps the package in `KITS` for the
    // next runs.
    let package = KitCache::new()
        .with_dir(KITS)
        .package(&KitForge::agent(client.clone(), Agent::Shell))
        .await
        .context("forging the shell kit")?;
    eprintln!("step 2: the shell kit is ready");

    // Step 3: the MCP server, registered on the host. Its name is unique to
    // this run, as the name of the sandbox is, so that two runs never meet.
    let name = format!("example-mcp-gateway-{}", std::process::id());
    let server = format!("{name}-tools");
    let registration = register(&client, &server).await?;

    // Steps 4 to 7, after which the registration is removed in every case:
    // it would stay in the registry of the CLI otherwise. The error of the
    // sandbox comes first, then the one of the removal.
    let outcome = run_sandbox(&client, &package, &name, &server).await;
    let removed = registration.remove().await;
    outcome?;
    removed?;
    Ok(())
}

/// Step 3: registers this binary as the local MCP server `server`, once the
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
    eprintln!("step 3: the MCP policy of the daemon allows the server {server}");
    Registration::add(server, &command).await
}

/// Steps 4 to 7: the sandbox, created, given the MCP server `server`, then
/// deleted whatever happens.
async fn run_sandbox(
    client: &Client,
    package: &KitPackage,
    name: &str,
    server: &str,
) -> Result<()> {
    // Step 4: the sandbox. A shell sandbox has a gateway as any other: the
    // daemon gives one to every sandbox, empty until a server is loaded. Its
    // kit declares no credential, so the daemon withholds none.
    eprintln!("step 4: creating sandbox {name}");
    let created = package.create(client, name).await?;
    let sandbox = client.sandbox(created.name);

    // Steps 5 and 6, until they end or until Ctrl-C. Whatever happens, the
    // program goes on to step 7: a sandbox left behind would stay on the
    // daemon of the user.
    let outcome = tokio::select! {
        outcome = work(&sandbox, server) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 7: the deletion, stopped first if it runs. The gateway of the
    // sandbox goes with it.
    eprintln!("step 7: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Steps 5 and 6: loads `server` into the gateway of `sandbox`, calls it from
/// inside, shows the port of the gateway refusing the host, then unloads it.
async fn work(sandbox: &Sandbox, server: &str) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes: the guard holds one for as long as the function runs.
    let _running = sandbox.ensure_running().await?;

    // The gateway answers inside the sandbox only, so the check runs there:
    // the `mcp-client` program, built for Linux and copied into the sandbox,
    // talks to the gateway as the agent of the sandbox would.
    let mcp_client = SandboxClient::install(sandbox).await?;

    // Step 5: the server, loaded into the gateway. The daemon starts the
    // registered command on the host and relays its tools; the gateway then
    // lists the server among its own.
    sandbox.load_mcp_server(server).await?;
    let gateway = sandbox.mcp_gateway().await?;
    println!(
        "gateway {}: servers {:?}, static {}",
        gateway.state.as_deref().unwrap_or("?"),
        gateway.servers,
        gateway.static_servers
    );
    // The URL of the gateway as the sandbox sees it, the one its agent is
    // pointed at.
    let url = gateway.url.context("the gateway has no URL")?;
    eprintln!("step 5: {server} loaded into the gateway at {url}");

    // The gateway names the tools of a server after it: the listing gives
    // the name of `sum` as the agent sees it.
    let listing = mcp_client.list(&url).await?;
    println!("{url} ({}) lists {:?}", listing.server, listing.tools);
    let sum = listing
        .tool("sum")
        .context("the gateway lists no sum tool")?;
    let answer = mcp_client
        .call(&url, sum, &json!({ "a": 2, "b": 3 }))
        .await?;
    println!("{sum}(2, 3) = {answer}");
    ensure!(answer == "5", "the server answered {answer}, not 5");

    // Step 6: the port of the gateway on the host. It listens on the
    // loopback of the host, yet refuses a request that does not come
    // through the proxy of the sandbox: another process of the host cannot
    // use the servers of a sandbox.
    if let Some(port) = gateway.port {
        println!(
            "from the host, port {port} of the gateway answers: {}",
            status_line(port).await?
        );
    }

    // Unloaded, the server leaves the gateway: the next session of the
    // client no longer sees its tools. The registration on the host stays.
    sandbox.unload_mcp_server(server).await?;
    let listing = mcp_client.list(&url).await?;
    println!(
        "once {server} is unloaded, the gateway lists {:?}",
        listing.tools
    );
    eprintln!("step 6: {server} unloaded from the gateway");
    Ok(())
}

/// Step 6: the status line of the answer to an MCP request sent straight to
/// `port` on the host, without the proxy of a sandbox.
async fn status_line(port: u16) -> Result<String> {
    // A plain `ping` of MCP over HTTP/1.1, written by hand: what any client
    // of the host could send.
    let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    stream.write_all(request.as_bytes()).await?;
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await?;
    Ok(answer.lines().next().unwrap_or_default().to_owned())
}
