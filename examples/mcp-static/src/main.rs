//! A sandbox created with a fixed set of MCP servers, as
//! `sbx create --static-mcp` does.
//!
//! A program that decides once and for all which tools the agent of a
//! sandbox gets names them in the creation request: the gateway serves them
//! from the start, without a load. A static gateway offers neither `mcp-find`
//! nor `mcp-add`, so the sandbox cannot load other servers by itself, which a
//! dynamic gateway lets it do (see the `mcp-dynamic` example). The program
//! keeps that power: the daemon still unloads and loads the servers of a
//! static set through the socket.
//!
//! # What the example does
//!
//! 1. When `sbx` starts this binary as the MCP server, it serves the tools
//!    on standard input and output, and does nothing else.
//! 2. It connects to the daemon and forges the `shell` kit from its published
//!    image, without the `sbx` CLI.
//! 3. It asks the MCP policy of the daemon whether the server may be
//!    registered, then registers this binary as a local MCP server with
//!    `sbx mcp add`: the registry of MCP servers is a file of the CLI.
//! 4. It creates a shell sandbox whose creation request names the server as
//!    its static MCP set (`CreateRequest::with_static_mcp_servers`).
//! 5. It runs the `mcp-client` program inside the sandbox: without any load,
//!    the gateway lists the tools of the server, and neither `mcp-find` nor
//!    `mcp-add`; the client calls `host_time`.
//! 6. It unloads the server through the socket and loads it again, and shows
//!    what the gateway lists after each.
//! 7. It deletes the sandbox, also when a step fails or Ctrl-C is pressed,
//!    then removes the registration of the server.
//!
//! # Running it
//!
//! ```sh
//! just example mcp-static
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

    // Step 2: the client, and the kit. `KitForge` rebuilds the `shell` kit
    // from its published image, through the socket alone; the `KitCache`
    // keeps the package in `KITS` for the next runs.
    let client = Client::connect()
        .await
        .context("cannot reach sandboxd: is Docker Sandboxes (sbx) installed and running?")?;
    let health = client.health();
    eprintln!(
        "step 2: connected to sandboxd {} (API {})",
        health.version, health.api_version
    );
    let package = KitCache::new()
        .with_dir(KITS)
        .package(&KitForge::agent(client.clone(), Agent::Shell))
        .await
        .context("forging the shell kit")?;
    eprintln!("step 2: the shell kit is ready");

    // Step 3: the MCP server, registered on the host before the sandbox is
    // created: the creation names it. Its name is unique to this run, as the
    // name of the sandbox is, so that two runs never meet.
    let name = format!("example-mcp-static-{}", std::process::id());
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

/// Steps 4 to 7: the sandbox, created with `server` as its static MCP set,
/// then deleted whatever happens.
async fn run_sandbox(
    client: &Client,
    package: &KitPackage,
    name: &str,
    server: &str,
) -> Result<()> {
    // Step 4: the sandbox. The creation request starts from the package,
    // which knows the kit; the static set fixes the servers of the gateway
    // at creation, as `sbx create --static-mcp` does. The kit declares no
    // credential, so the daemon withholds none.
    let request = package.request(name)?.with_static_mcp_servers([server]);
    eprintln!("step 4: creating sandbox {name}");
    let created = package.create_with(client, &request).await?;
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

/// Steps 5 and 6: lists and calls the static server of `sandbox` from inside,
/// then unloads and loads it again through the socket.
async fn work(sandbox: &Sandbox, server: &str) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes: the guard holds one for as long as the function runs.
    let _running = sandbox.ensure_running().await?;

    // The gateway answers inside the sandbox only, so the check runs there:
    // the `mcp-client` program, built for Linux and copied into the sandbox,
    // talks to the gateway as the agent of the sandbox would.
    let mcp_client = SandboxClient::install(sandbox).await?;

    // Step 5: the gateway as the creation left it. `static_servers` says the
    // set was fixed at creation, and the server is already among those it
    // serves: nothing was loaded.
    let gateway = sandbox.mcp_gateway().await?;
    println!(
        "gateway {}: servers {:?}, static {}",
        gateway.state.as_deref().unwrap_or("?"),
        gateway.servers,
        gateway.static_servers
    );
    let url = gateway.url.context("the gateway has no URL")?;

    let listing = mcp_client.list(&url).await?;
    println!("without any load, the gateway lists {:?}", listing.tools);
    // The tools a dynamic gateway adds to those of its servers, with which an
    // agent finds and loads servers of the host by itself: a static gateway
    // keeps them out.
    ensure!(
        listing.tool("mcp-add").is_none() && listing.tool("mcp-find").is_none(),
        "a static gateway offers mcp-add or mcp-find"
    );
    println!("no mcp-find nor mcp-add: the sandbox cannot load servers by itself");
    // The gateway names the tools of a server after it: the listing gives
    // the name of `host_time` as the agent sees it.
    let host_time = listing
        .tool("host_time")
        .context("the gateway lists no host_time tool")?;
    let answer = mcp_client.call(&url, host_time, &json!({})).await?;
    println!("{host_time}() = {answer}");
    eprintln!("step 5: the static server answers from inside the sandbox");

    // Step 6: the program, unlike the sandbox, still changes the set through
    // the socket. Each listing opens a new session of the client, which sees
    // the set as it is now.
    sandbox.unload_mcp_server(server).await?;
    let listing = mcp_client.list(&url).await?;
    println!("unloaded from the static set: {:?}", listing.tools);
    sandbox.load_mcp_server(server).await?;
    let listing = mcp_client.list(&url).await?;
    println!("loaded again: {:?}", listing.tools);
    eprintln!("step 6: {server} unloaded and loaded again through the socket");
    Ok(())
}
