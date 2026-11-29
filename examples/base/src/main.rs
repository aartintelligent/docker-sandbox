//! The first steps with the library: connect to the daemon, look at what it
//! holds, create a sandbox, run a command in it, and delete it.
//!
//! Every program that drives Docker Sandboxes follows these steps, whatever
//! it does in the sandbox: the other examples add their own work between the
//! creation and the deletion.
//!
//! # What the example does
//!
//! 1. It connects to `sandboxd`, the daemon of Docker Sandboxes, through its
//!    Unix socket, and lists the sandboxes and the images it holds.
//! 2. It gets the kit of the sandbox: the `shell` kit, forged from its
//!    published image without the `sbx` CLI, then kept on disk for the next
//!    runs.
//! 3. It creates a sandbox from that kit.
//! 4. It keeps the sandbox running, inspects it and runs `uname -a` in it.
//! 5. It deletes the sandbox, also when a step fails or Ctrl-C is pressed.
//!
//! # Running it
//!
//! ```sh
//! just example base
//! ```

use anyhow::{Context, Result, anyhow};
use docker_sandbox::Client;
use docker_sandbox::exec::ExecSpec;
use docker_sandbox::sandbox::Sandbox;
use docker_sandbox_kit::{Agent, KitCache, KitForge};

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

#[tokio::main]
async fn main() -> Result<()> {
    // Step 1: the client. It finds the socket of the daemon of the current
    // user, checks that the daemon speaks a supported API version, and is
    // cheap to clone: one client serves the whole program.
    let client = Client::connect()
        .await
        .context("cannot reach sandboxd: is Docker Sandboxes (sbx) installed and running?")?;
    let health = client.health();
    eprintln!(
        "step 1: connected to sandboxd {} (API {})",
        health.version, health.api_version
    );
    for existing in client.sandboxes().list().await? {
        println!(
            "sandbox {:<30} {:<8} {}",
            existing.name, existing.status, existing.agent
        );
    }
    println!(
        "{} images held by the daemon",
        client.images().list().await?.len()
    );

    // Step 2: the kit. The daemon cannot resolve a kit by its name: it
    // creates a sandbox from a kit package, which `docker-sandbox-kit`
    // writes. `KitForge` rebuilds the `shell` kit from its published image,
    // through the socket alone, in about a second; the `KitCache` keeps the
    // package in `KITS`, so that the next runs take it from there while it
    // suits the daemon.
    let package = KitCache::new()
        .with_dir(KITS)
        .package(&KitForge::agent(client.clone(), Agent::Shell))
        .await
        .context("forging the shell kit")?;
    eprintln!("step 2: the shell kit is ready");

    // Step 3: the sandbox. Its name is unique to this run, so that two runs
    // never meet. The creation pulls the images of the kit the first time,
    // then answers with the sandbox and the credentials of its kits the
    // daemon withholds (none for `shell`).
    let name = format!("example-base-{}", std::process::id());
    eprintln!("step 3: creating sandbox {name}");
    let created = package.create(&client, &name).await?;
    let sandbox = client.sandbox(created.name);

    // Step 4: the work, until it ends or until Ctrl-C. Whatever happens,
    // the program goes on to step 5: a sandbox left behind would stay on the
    // daemon of the user.
    let outcome = tokio::select! {
        outcome = work(&sandbox) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 5: the deletion, stopped first if it runs. The error of the work
    // comes first, then the one of the deletion.
    eprintln!("step 5: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Step 4: keeps `sandbox` running, inspects it and runs a command in it.
async fn work(sandbox: &Sandbox) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes. `ensure_running` starts it and opens a session, held by the
    // guard: the sandbox runs as long as `_running` lives, here until the
    // end of the function.
    let _running = sandbox.ensure_running().await?;
    let info = sandbox.inspect().await?;
    eprintln!("step 4: {} is {} (id {})", info.name, info.status, info.id);

    // A program and its arguments, run to completion: the output holds the
    // exit code and both outputs. `check` turns a non-zero exit code into an
    // error that keeps them.
    let output = sandbox
        .exec(&ExecSpec::new(["uname", "-a"]))
        .await?
        .check()?;
    print!("{}", output.stdout);
    Ok(())
}
