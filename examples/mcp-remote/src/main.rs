//! A remote MCP server over streamable HTTP, reached from a sandbox with a
//! credential that the sandbox never sees, then rotated.
//!
//! A program gives the agent of a sandbox a remote server that needs a key
//! this way: the key stays in the secret store of `sbx` on the host, the
//! registration of the server names a placeholder in its header, and the
//! gateway of the sandbox fills it each time it connects to the server. The
//! agent calls the tools of the server, and nothing in the sandbox holds the
//! key, which the program rotates without touching the sandbox.
//!
//! # What the example does
//!
//! 1. It connects to the daemon and forges the `shell` kit from its published
//!    image, without the `sbx` CLI.
//! 2. It serves the MCP tools of the examples over streamable HTTP, on a
//!    loopback port of the host, to requests carrying a dummy bearer token.
//! 3. It asks the MCP policy of the daemon whether that remote server may be
//!    registered, then stores the token as the `sbx` secret
//!    `mcp:<server>:token` — before the registration, since `sbx mcp add`
//!    probes the server.
//! 4. It registers the server with `sbx mcp add --url … --header
//!    'Authorization: Bearer ${token}'`.
//! 5. It creates a shell sandbox.
//! 6. It loads the server into the gateway of the sandbox, and calls `echo`
//!    with the `mcp-client` program inside the sandbox: the server sees the
//!    token, and the environment of the sandbox does not hold it, which the
//!    example checks.
//! 7. It rotates the token on the server, shows the gateway refused with the
//!    old secret, stores the new one, and shows what the gateway needs to use
//!    it.
//! 8. It deletes the sandbox, also when a step fails or Ctrl-C is pressed,
//!    then removes the registration and the secret.
//!
//! # Running it
//!
//! ```sh
//! just example mcp-remote
//! ```
//!
//! The client inside the sandbox is the `mcp-client` program of the
//! examples, built for Linux: `rustup target add x86_64-unknown-linux-musl`
//! (or `aarch64-unknown-linux-musl` on an Arm machine).

use anyhow::{Context, Result, anyhow, ensure};
use docker_sandbox::Client;
use docker_sandbox::exec::ExecSpec;
use docker_sandbox::kit::KitPackage;
use docker_sandbox::mcp::McpServerCheck;
use docker_sandbox::sandbox::Sandbox;
use docker_sandbox_kit::{Agent, KitCache, KitForge};
use example_common::mcp::{self, HttpServer, Registration, SandboxClient};
use serde_json::json;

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
    // is dropped. The token is a dummy one, made for this run and removed
    // with it: never a real credential.
    let token = mcp::dummy_token();
    let http = HttpServer::start(&token).await?;
    println!("MCP server listening on {}", http.url());

    // Step 3: the policy, then the secret. The name of the server is unique
    // to this run, as the name of the sandbox is. The daemon answers whether
    // its policy allows a remote server at that URL; `sbx mcp add` asks the
    // same before it registers one.
    let name = format!("example-mcp-remote-{}", std::process::id());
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
    let outcome = register_and_run(&client, &package, &name, &server, &http, &token).await;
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
    token: &str,
) -> Result<()> {
    // Step 4: the registration. The header names the placeholder, never the
    // token: `sbx` fills it from its secret store each time the gateway
    // connects to the server.
    let header = format!("Authorization: Bearer ${{{PLACEHOLDER}}}");
    let registration = Registration::add_remote(server, http.url(), &[&header]).await?;

    // Steps 5 to 8, after which the registration is removed in every case:
    // it would stay in the registry of the CLI otherwise. The error of the
    // sandbox comes first, then the one of the removal.
    let outcome = run_sandbox(client, package, name, server, http, token).await;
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
    token: &str,
) -> Result<()> {
    // Step 5: the sandbox. The kit declares no credential, so the daemon
    // withholds none; the token of the server is no credential of a kit,
    // and the sandbox gets nothing of it.
    eprintln!("step 5: creating sandbox {name}");
    let created = package.create(client, name).await?;
    let sandbox = client.sandbox(created.name);

    // Steps 6 and 7, until they end or until Ctrl-C. Whatever happens, the
    // program goes on to step 8: a sandbox left behind would stay on the
    // daemon of the user.
    let outcome = tokio::select! {
        outcome = work(&sandbox, server, http, token) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 8: the deletion, stopped first if it runs. The gateway of the
    // sandbox goes with it.
    eprintln!("step 8: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Steps 6 and 7: loads `server` into the gateway of `sandbox`, calls it with
/// `token`, then rotates the token.
async fn work(sandbox: &Sandbox, server: &str, http: &HttpServer, token: &str) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes: the guard holds one for as long as the function runs.
    let _running = sandbox.ensure_running().await?;

    // The gateway answers inside the sandbox only, so the client runs there:
    // the `mcp-client` program, built for Linux and copied into the sandbox,
    // talks to the gateway as the agent of the sandbox would.
    let mcp_client = SandboxClient::install(sandbox).await?;
    let url = sandbox
        .mcp_gateway()
        .await?
        .url
        .context("the gateway has no URL")?;

    // Step 6: the server, loaded into the gateway. The gateway connects to
    // it from the host, with the header filled from the secret store.
    sandbox.load_mcp_server(server).await?;
    let session = mcp_client.list(&url).await?;
    println!("the gateway lists {:?}", session.tools);
    println!("echo answered: {}", echo(&mcp_client, &url).await?);
    // The server counts the requests that carried its token: the gateway
    // sent it, though the sandbox holds none.
    println!(
        "the server accepted {} requests carrying the token",
        http.authorized()
    );
    ensure!(http.authorized() > 0, "no request carried the token");
    ensure_absent(sandbox, token).await?;
    eprintln!("step 6: {server} reached with a token the sandbox never holds");

    // Step 7: the rotation. The server takes a new token at once, so the
    // gateway, which still sends the old secret, is refused.
    let rotated = mcp::dummy_token();
    http.rotate_token(&rotated);
    let refused = http.refused();
    match echo(&mcp_client, &url).await {
        Ok(answer) => println!("token rotated on the server, echo still answers: {answer}"),
        Err(error) => {
            println!("token rotated on the server, the old secret fails: {error:#}");
        }
    }
    println!("the server refused {} requests", http.refused() - refused);

    // The new token, stored under the same secret. A gateway already
    // connected keeps the value it read: when the call still fails, the
    // server is unloaded and loaded again, so that the gateway connects
    // anew and reads the secret again. The sandbox is left untouched.
    mcp::set_secret(server, PLACEHOLDER, &rotated).await?;
    match echo(&mcp_client, &url).await {
        Ok(answer) => println!("new secret stored, echo answers: {answer}"),
        Err(error) => {
            println!("new secret stored, echo still fails: {error:#}");
            sandbox.unload_mcp_server(server).await?;
            sandbox.load_mcp_server(server).await?;
            println!(
                "server reloaded, echo answers: {}",
                echo(&mcp_client, &url).await?
            );
        }
    }
    ensure_absent(sandbox, &rotated).await?;
    sandbox.unload_mcp_server(server).await?;
    eprintln!("step 7: the token rotated, the sandbox untouched");
    Ok(())
}

/// Steps 6 and 7: calls `echo` through the gateway, from inside the sandbox.
async fn echo(client: &SandboxClient, url: &str) -> Result<String> {
    client
        .call(url, "echo", &json!({ "text": "hello from the sandbox" }))
        .await
}

/// Steps 6 and 7: checks that `token` appears nowhere in the environment of
/// the sandbox.
async fn ensure_absent(sandbox: &Sandbox, token: &str) -> Result<()> {
    // `env` as the user of the sandbox sees it: the variables an agent, or
    // a program it runs, could read.
    let env = sandbox.exec(&ExecSpec::new(["env"])).await?.check()?;
    ensure!(
        !env.stdout.contains(token),
        "the token is visible inside the sandbox"
    );
    println!("the token is nowhere in the environment of the sandbox");
    Ok(())
}
