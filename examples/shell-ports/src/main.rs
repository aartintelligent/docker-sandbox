//! A web server started in a shell sandbox and published on a port of the
//! host, reached from the host, then unpublished.
//!
//! A program that runs a service in a sandbox, a preview of a web
//! application or a development server an agent started, does this: the
//! sandbox has a network of its own, and only a published port reaches it
//! from the host.
//!
//! The server is the `serve` command of
//! [`sandbox-tools`](../../sandbox-tools/src/main.rs), a program of this
//! workspace built as a static binary for the sandbox, copied into it and
//! started with an interactive execution.
//!
//! # What the example does
//!
//! 1. It connects to `sandboxd`, the daemon of Docker Sandboxes, through its
//!    Unix socket.
//! 2. It gets the `shell` kit, forged from its published image without the
//!    `sbx` CLI, then kept on disk for the next runs.
//! 3. It creates a sandbox from that kit.
//! 4. It writes the page to serve into the sandbox.
//! 5. It builds `sandbox-tools` for the sandbox, copies it there, and starts
//!    its web server, waiting until it listens.
//! 6. It publishes the port of the server on a port of the host.
//! 7. It reaches the server from the host, through that port.
//! 8. It unpublishes the port.
//! 9. It deletes the sandbox, the server with it, also when a step fails or
//!    Ctrl-C is pressed.
//!
//! # Running it
//!
//! ```sh
//! just example shell-ports
//! ```
//!
//! Building `sandbox-tools` needs the musl target of the architecture of the
//! sandbox: `rustup target add <arch>-unknown-linux-musl`.

use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use docker_sandbox::Client;
use docker_sandbox::exec::{AttachSpec, ExecSpec};
use docker_sandbox::sandbox::{PortBinding, Sandbox};
use docker_sandbox_kit::{Agent, KitCache, KitForge};
use example_common::program;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

/// Port of the server inside the sandbox.
const SANDBOX_PORT: u16 = 8000;

/// How long the server may take to listen.
const START_TIMEOUT: Duration = Duration::from_secs(10);

#[tokio::main]
async fn main() -> Result<()> {
    // Step 1: the client. It finds the socket of the daemon of the current
    // user and checks that the daemon speaks a supported API version.
    let client = Client::connect()
        .await
        .context("cannot reach sandboxd: is Docker Sandboxes (sbx) installed and running?")?;
    let health = client.health();
    eprintln!(
        "step 1: connected to sandboxd {} (API {})",
        health.version, health.api_version
    );

    // Step 2: the kit. The daemon cannot resolve a kit by its name: it
    // creates a sandbox from a kit package. `KitForge` rebuilds the `shell`
    // kit from its published image, through the socket alone; the `KitCache`
    // keeps the package in `KITS` for the next runs.
    let package = KitCache::new()
        .with_dir(KITS)
        .package(&KitForge::agent(client.clone(), Agent::Shell))
        .await
        .context("forging the shell kit")?;
    eprintln!("step 2: the shell kit is ready");

    // Step 3: the sandbox, under a name unique to this run. The `shell` kit
    // declares no credential, so the daemon withholds none.
    let name = format!("example-ports-{}", std::process::id());
    eprintln!("step 3: creating sandbox {name}");
    let created = package.create(&client, &name).await?;
    let sandbox = client.sandbox(created.name);

    // Steps 4 to 8: the work, until it ends or until Ctrl-C. The port of
    // the host is apart from those of another run: the daemon refuses a
    // host port already taken.
    let host_port = 40_000 + u16::try_from(std::process::id() % 20_000)?;
    let outcome = tokio::select! {
        outcome = work(&sandbox, host_port) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 9: the deletion, stopped first if it runs: the server ends with
    // the sandbox, and a port still published goes with it. The error of
    // the work comes first, then the one of the deletion.
    eprintln!("step 9: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Steps 4 to 8: keeps `sandbox` running while its server is published on
/// `host_port` and reached from the host.
async fn work(sandbox: &Sandbox, host_port: u16) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes, and the server with it: the guard holds a session until the
    // end of the function.
    let _running = sandbox.ensure_running().await?;

    // Step 4: the page, written into a directory created first: the daemon
    // extracts a file into a directory that exists, and does not create it.
    eprintln!("step 4: writing the page to serve");
    sandbox
        .exec(&ExecSpec::new(["mkdir", "-p", "/tmp/www"]))
        .await?
        .check()?;
    sandbox
        .write_file("/tmp/www/index.html", "<h1>served from a sandbox</h1>\n")
        .await?;

    // Step 5: the server, built for the architecture of the sandbox and
    // copied into it. An interactive execution starts it, rather than one
    // run to completion: the server does not end, and the program reads its
    // output as it comes. It runs as long as its execution, until the
    // sandbox goes.
    eprintln!("step 5: starting the web server in the sandbox");
    program::install_tools(sandbox).await?;
    let port = SANDBOX_PORT.to_string();
    let server = AttachSpec::new([program::TOOLS, "serve", port.as_str(), "/tmp/www"]);
    let (_input, mut output, _control) = sandbox.attach(&server).await?.split();

    // Its output is read until it says it listens: a port published before
    // would leave the host with refused connections for a while.
    let mut started = String::new();
    while !started.contains("listening on") {
        let chunk = tokio::time::timeout(START_TIMEOUT, output.next())
            .await
            .context("the server did not start")?
            .context("the server ended before listening")??;
        started.push_str(&String::from_utf8_lossy(&chunk.data));
    }

    // Step 6: the port published. The daemon binds it on the loopback
    // address of the host unless the binding names another one, and answers
    // with the bindings as it made them, which is what `unpublish` takes
    // back.
    eprintln!("step 6: publishing the port of the server");
    let published = sandbox
        .publish(&[PortBinding::tcp(SANDBOX_PORT, host_port)])
        .await?;
    println!(
        "published sandbox port {SANDBOX_PORT} on {}:{host_port}",
        published[0].host_ip.as_deref().unwrap_or("127.0.0.1")
    );

    // Step 7: the server reached from the host, through the published port.
    eprintln!("step 7: reaching the server from the host");
    let page = fetch(host_port).await?;
    println!("{}", page.lines().last().unwrap_or_default());

    // Step 8: the port unpublished. The server still runs in the sandbox,
    // out of reach of the host.
    eprintln!("step 8: unpublishing the port");
    sandbox.unpublish(&published).await?;
    println!("unpublished");
    Ok(())
}

/// Step 7: `GET /` on the loopback port, retried while the published port is
/// not ready: until then the connection is refused or reset.
async fn fetch(port: u16) -> Result<String> {
    for _ in 0..20 {
        if let Ok(response) = get(port).await
            && response.split_whitespace().nth(1) == Some("200")
        {
            return Ok(response);
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    None.context("the server did not answer on the published port")
}

/// One `GET /` on the loopback port, written by hand: HTTP/1.0, so that the
/// server closes the connection once it has answered.
async fn get(port: u16) -> std::io::Result<String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).await?;
    stream
        .write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n")
        .await?;
    let mut response = String::new();
    stream.read_to_string(&mut response).await?;
    Ok(response)
}
