//! An interactive shell in a sandbox, relayed to the local terminal: keys go
//! to the shell, its output comes back, and resizing the window resizes its
//! terminal. Leave it with `exit`.
//!
//! A program that opens a shell in a sandbox for its users (a web terminal,
//! the terminal panel of an IDE) does this: an execution with a
//! pseudo-terminal, its output written to the screen, the keys of the user
//! written to its input, and the size of the window followed.
//!
//! # What the example does
//!
//! 1. It connects to `sandboxd`, the daemon of Docker Sandboxes, through its
//!    Unix socket.
//! 2. It gets the `shell` kit, forged from its published image without the
//!    `sbx` CLI, then kept on disk for the next runs.
//! 3. It creates a sandbox from that kit.
//! 4. It keeps the sandbox running, starts a login shell in it with a
//!    terminal of the size of this one, and relays the local terminal to it
//!    until the shell exits.
//! 5. It deletes the sandbox, also when a step fails or Ctrl-C is pressed
//!    before the shell starts.
//!
//! # Running it
//!
//! ```sh
//! just example shell-interactive
//! ```

use anyhow::{Context, Result, anyhow};
use docker_sandbox::Client;
use docker_sandbox::exec::AttachSpec;
use docker_sandbox::sandbox::Sandbox;
use docker_sandbox_kit::{Agent, KitCache, KitForge};
use example_common::terminal;

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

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
    let name = format!("example-interactive-{}", std::process::id());
    eprintln!("step 3: creating sandbox {name}");
    let created = package.create(&client, &name).await?;
    let sandbox = client.sandbox(created.name);

    // Step 4: the shell, until it exits or until Ctrl-C. Once the terminal
    // is in raw mode, Ctrl-C is a key like another, which goes to the shell
    // in the sandbox: the signal only comes before the relay starts, or when
    // the input is not a terminal.
    let outcome = tokio::select! {
        outcome = shell(&sandbox) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 5: the deletion, stopped first if it runs. The error of the shell
    // comes first, then the one of the deletion.
    eprintln!("step 5: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Step 4: keeps `sandbox` running and relays the local terminal to a login
/// shell in it, until the shell exits.
async fn shell(sandbox: &Sandbox) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes: the guard holds one for as long as the shell runs.
    let _running = sandbox.ensure_running().await?;
    eprintln!("step 4: a login shell, relayed to this terminal; leave it with `exit`");

    // A pseudo-terminal, of the size of the local one: the shell prompts,
    // edits lines and draws full-screen programs as it would on a console.
    // With a terminal, the output is a single raw stream, standard error
    // included.
    let spec = AttachSpec::new(["bash", "-l"]).with_tty(terminal::size());

    // The relay switches the local terminal to raw mode, writes every key to
    // the input of the execution, its output to the screen, and resizes the
    // terminal of the execution with the window. It returns the exit code
    // once the output ends.
    let code = terminal::relay(sandbox.attach(&spec).await?).await?;
    eprintln!("shell exited with code {code}");
    Ok(())
}
