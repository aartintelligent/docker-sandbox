//! An MCP server added from inside a sandbox, through the tools of its MCP
//! gateway, as an agent can do on its own.
//!
//! Besides the tools of its servers, the gateway of a sandbox offers tools of
//! its own: `mcp-find` searches the servers registered on the host, `mcp-add`
//! loads one into the gateway, `mcp-exec` calls a tool by name. An agent can
//! therefore load any server registered on the host by itself, and the
//! addition outlives its session: the daemon lists the server among those of
//! the gateway, and the next session still offers its tools, until the
//! program unloads it through the socket. A program that must keep the agent
//! to a fixed set creates the sandbox with a static MCP set, which offers
//! neither `mcp-find` nor `mcp-add` (see the `mcp-static` example).
//!
//! # What the example does
//!
//! 1. It connects to the daemon and forges the `shell` kit from its published
//!    image, without the `sbx` CLI.
//! 2. It serves the MCP tools of the examples over streamable HTTP, on a
//!    loopback port of the host, to requests carrying a dummy bearer token.
//! 3. It asks the MCP policy of the daemon whether that remote server may be
//!    registered, then stores the token as the `sbx` secret
//!    `mcp:<server>:token`.
//! 4. It registers the server with `sbx mcp add --url … --header
//!    'Authorization: Bearer ${token}'`, without loading it into any gateway.
//! 5. It creates a shell sandbox.
//! 6. It runs the `mcp-client` program inside the sandbox, which finds the
//!    server with `mcp-find`, adds it with `mcp-add`, calls its `sum` tool,
//!    and its `echo` tool through `mcp-exec`, in one session.
//! 7. It shows that the daemon lists the server added from inside, that a new
//!    session still offers its tools, and that unloading it through the
//!    socket takes them away.
//! 8. It deletes the sandbox, also when a step fails or Ctrl-C is pressed,
//!    then removes the registration and the secret.
//!
//! # Running it
//!
//! ```sh
//! just example mcp-dynamic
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
use example_common::mcp::{self, HttpServer, Registration, SandboxClient};
use serde_json::{Value, json};

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

/// Placeholder of the token in the header of the server, which `sbx` fills
/// from the secret `mcp:<server>:token`.
const PLACEHOLDER: &str = "token";

#[tokio::main]
async fn main() -> Result<()> {
    // Step 1: the client, and the kit. `KitForge` rebuilds the `shell` kit
    // from its published image, through the socket alone; the `KitCache`
    // keeps the package in `KITS` for the next runs.
    let client = Client::connect()
        .await
        .context("cannot reach sandboxd: is Docker Sandboxes (sbx) installed and running?")?;
    let health = client.health();
    eprintln!(
        "step 1: connected to sandboxd {} (API {})",
        health.version, health.api_version
    );
    let package = KitCache::new()
        .with_dir(KITS)
        .package(&KitForge::agent(client.clone(), Agent::Shell))
        .await
        .context("forging the shell kit")?;
    eprintln!("step 1: the shell kit is ready");

    // Step 2: the remote MCP server, served by this program until `http`
    // is dropped. The token is a dummy one, made for this run: never a real
    // credential.
    let token = mcp::dummy_token();
    let http = HttpServer::start(&token).await?;
    eprintln!("step 2: MCP server listening on {}", http.url());

    // Step 3: the policy, then the secret. The name of the server is unique
    // to this run, as the name of the sandbox is. The daemon answers whether
    // its policy allows a remote server at that URL; `sbx mcp add` asks the
    // same before it registers one.
    let name = format!("example-mcp-dynamic-{}", std::process::id());
    let server = format!("{name}-remote");
    let check = client
        .mcp()
        .check_registration(&McpServerCheck::remote(&server, http.url()))
        .await?;
    ensure!(
        check.allowed,
        "the MCP policy of the daemon refuses the server {server}"
    );
    eprintln!("step 3: the MCP policy of the daemon allows the server {server}");
    // The token goes to the secret store of `sbx`, before the registration:
    // `sbx mcp add` probes the server, with the header filled from it.
    mcp::set_secret(&server, PLACEHOLDER, &token).await?;

    // Steps 4 to 8, after which the secret is removed in every case, with
    // the binding to the URL of the server `sbx` adds beside it: both would
    // stay in the secret store of the user otherwise.
    let outcome = register_and_run(&client, &package, &name, &server, &http).await;
    let removed = mcp::remove_secret(&server, PLACEHOLDER).await;
    outcome?;
    removed?;
    Ok(())
}

/// Steps 4 to 8: registers the remote server `server` served by `http`, runs
/// the sandbox, then removes the registration whatever happened.
async fn register_and_run(
    client: &Client,
    package: &KitPackage,
    name: &str,
    server: &str,
    http: &HttpServer,
) -> Result<()> {
    // Step 4: the registration. The header names the placeholder, never the
    // token: `sbx` fills it from its secret store each time the gateway
    // connects to the server, and the sandbox never holds the value. The
    // server is registered on the host only: no gateway loads it yet.
    let header = format!("Authorization: Bearer ${{{PLACEHOLDER}}}");
    let registration = Registration::add_remote(server, http.url(), &[&header]).await?;
    eprintln!("step 4: {server} registered, loaded into no gateway");

    // Steps 5 to 8, after which the registration is removed in every case:
    // it would stay in the registry of the CLI otherwise. The error of the
    // sandbox comes first, then the one of the removal.
    let outcome = run_sandbox(client, package, name, server, http).await;
    let removed = registration.remove().await;
    outcome?;
    removed?;
    Ok(())
}

/// Steps 5 to 8: the sandbox, created, worked in, then deleted whatever
/// happens.
async fn run_sandbox(
    client: &Client,
    package: &KitPackage,
    name: &str,
    server: &str,
    http: &HttpServer,
) -> Result<()> {
    // Step 5: the sandbox, without any MCP option: its gateway is dynamic,
    // and empty. The kit declares no credential, so the daemon withholds
    // none.
    eprintln!("step 5: creating sandbox {name}");
    let created = package.create(client, name).await?;
    let sandbox = client.sandbox(created.name);

    // Steps 6 and 7, until they end or until Ctrl-C. Whatever happens, the
    // program goes on to step 8: a sandbox left behind would stay on the
    // daemon of the user.
    let outcome = tokio::select! {
        outcome = work(&sandbox, server, http) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 8: the deletion, stopped first if it runs. The gateway of the
    // sandbox goes with it, and the server it added.
    eprintln!("step 8: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Steps 6 and 7: adds `server` to the gateway of `sandbox` from inside,
/// calls it, then reads and undoes the addition through the socket.
async fn work(sandbox: &Sandbox, server: &str, http: &HttpServer) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes: the guard holds one for as long as the function runs.
    let _running = sandbox.ensure_running().await?;

    // The gateway answers inside the sandbox only, so the client runs there:
    // the `mcp-client` program, built for Linux and copied into the sandbox,
    // talks to the gateway as the agent of the sandbox would.
    let mcp_client = SandboxClient::install(sandbox).await?;
    let gateway = sandbox.mcp_gateway().await?;
    println!("servers loaded by the daemon: {:?}", gateway.servers);
    let url = gateway.url.context("the gateway has no URL")?;

    // Step 6: what an agent would do, in one session of the client. The
    // tools of the gateway take the name of the server as registered on the
    // host; once `mcp-add` loaded it, its tools are called by name, directly
    // or through `mcp-exec`.
    let session = mcp_client
        .session(
            &url,
            &[
                ("mcp-find", json!({ "query": server })),
                ("mcp-add", json!({ "name": server })),
                ("sum", json!({ "a": 2, "b": 3 })),
                (
                    "mcp-exec",
                    json!({ "name": "echo", "arguments": { "text": "added from inside" } }),
                ),
            ],
        )
        .await?;
    println!("the session opens with {:?}", session.tools);
    let mut calls = session.calls.into_iter();
    let found = calls.next().context("no answer to mcp-find")?.into_text()?;
    println!("mcp-find {server}: {}", names(&found));
    let added = calls.next().context("no answer to mcp-add")?.into_text()?;
    println!("mcp-add {server}: {}", added.trim());
    let sum = calls.next().context("no answer to sum")?.into_text()?;
    println!("sum(2, 3) = {sum}");
    let echo = calls.next().context("no answer to mcp-exec")?.into_text()?;
    println!("mcp-exec echo: {echo}");
    println!("the session then offers {:?}", session.tools_after);
    ensure!(sum == "5", "the added server answered {sum}, not 5");

    // The server counts the requests that carried its token: the gateway
    // reached it with the header `sbx` filled from the secret.
    println!(
        "the gateway reached the server with the token {} times",
        http.authorized()
    );
    eprintln!("step 6: {server} added from inside the sandbox, and called");

    // Step 7: the addition, seen from the socket. The daemon lists the
    // server among those of the gateway, as if the program had loaded it,
    // and a new session of the client still offers its tools.
    let gateway = sandbox.mcp_gateway().await?;
    println!("servers loaded by the daemon: {:?}", gateway.servers);
    ensure!(
        gateway.servers.iter().any(|loaded| loaded == server),
        "the daemon does not list the server added from inside"
    );
    let next = mcp_client.list(&url).await?;
    println!("a new session offers {:?}", next.tools);

    // The program keeps the last word: unloaded through the socket, the
    // server leaves the gateway, and the next session no longer offers it.
    sandbox.unload_mcp_server(server).await?;
    let next = mcp_client.list(&url).await?;
    println!(
        "unloaded through the socket: a new session offers {:?}",
        next.tools
    );
    ensure!(next.tool("sum").is_none(), "the server is still offered");
    eprintln!("step 7: {server} unloaded through the socket");
    Ok(())
}

/// Step 6: the names in the answer of `mcp-find`, a JSON list of
/// `{name, type}`, or the answer itself when it is not one.
fn names(found: &str) -> String {
    serde_json::from_str::<Vec<Value>>(found).map_or_else(
        |_| found.trim().to_owned(),
        |servers| {
            let names: Vec<&str> = servers.iter().filter_map(|s| s["name"].as_str()).collect();
            format!("{names:?}")
        },
    )
}
