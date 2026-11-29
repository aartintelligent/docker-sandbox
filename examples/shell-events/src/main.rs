//! The daemon event stream: first the replay of recent state, which ends with
//! a `Sync` event and lets a program build its view of the sandboxes, then
//! live events only, followed while a sandbox is created, used and deleted.
//!
//! A program that shows the sandboxes of a user (a dashboard, the sidebar of
//! an IDE, a supervisor that restarts what stopped) follows this stream
//! rather than polling the daemon: it builds its view from the replay, then
//! keeps it up to date with each live event.
//!
//! # What the example does
//!
//! 1. It connects to `sandboxd`, the daemon of Docker Sandboxes, through its
//!    Unix socket.
//! 2. It gets the `shell` kit, forged from its published image without the
//!    `sbx` CLI, then kept on disk for the next runs.
//! 3. It subscribes to every event, counts those of the replay up to the
//!    `Sync` marker, and unsubscribes.
//! 4. It subscribes to live events only, and follows those of its sandbox in
//!    a task of its own, until the sandbox is deleted.
//! 5. It creates a sandbox from the kit.
//! 6. It keeps the sandbox running and reaches a host from it, which the
//!    proxy reports as network activity.
//! 7. It deletes the sandbox, also when a step fails or Ctrl-C is pressed.
//! 8. It waits for the event of the deletion, a few seconds at most.
//!
//! # Running it
//!
//! ```sh
//! just example shell-events
//! ```

use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use docker_sandbox::Client;
use docker_sandbox::event::EventKind;
use docker_sandbox::exec::ExecSpec;
use docker_sandbox::sandbox::Sandbox;
use docker_sandbox_kit::{Agent, KitCache, KitForge};

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

/// How long the event of the deletion is awaited once the deletion is done.
const DELETION_EVENT_TIMEOUT: Duration = Duration::from_secs(10);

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

    // Step 3: the full subscription replays recent state first, up to a
    // sync marker: what came before it describes the sandboxes as they are,
    // what comes after it happens now. Dropping the stream unsubscribes.
    eprintln!("step 3: the replay of recent state");
    let mut replay = client.events().subscribe().await?;
    let mut replayed = 0;
    while let Some(event) = replay.next().await {
        if event?.is_sync() {
            break;
        }
        replayed += 1;
    }
    drop(replay);
    println!("{replayed} events replayed before the sync marker");

    // Step 4: live events only, the replay skipped. The subscription opens
    // before the sandbox exists, so that its creation is seen: what happened
    // before a live subscription opens comes in its replay, which it skips.
    eprintln!("step 4: following the live events of the sandbox");
    let name = format!("example-events-{}", std::process::id());
    let mut events = client.events().subscribe_live().await?;
    let watched = name.clone();
    let follower = tokio::spawn(async move {
        while let Some(event) = events.next().await {
            let Ok(event) = event else { break };
            // The stream carries the events of every sandbox of the user:
            // the follower keeps those of its own.
            if !event.is_about(&watched) {
                continue;
            }
            // The family of an event says what changed; an unknown family
            // is still printed, as a newer daemon may send one.
            match event.kind() {
                EventKind::SandboxLifecycle => println!("event: sandbox {}", event.action),
                EventKind::SandboxPorts => println!("event: ports {}", event.action),
                EventKind::PolicyNetwork => println!("event: network {}", event.action),
                _ => println!("event: {} {}", event.event_type, event.action),
            }
            if event.action == "deleted" {
                break;
            }
        }
    });

    // Step 5: the sandbox, under a name unique to this run. The `shell` kit
    // declares no credential, so the daemon withholds none.
    eprintln!("step 5: creating sandbox {name}");
    let created = package.create(&client, &name).await?;
    let sandbox = client.sandbox(created.name);

    // Step 6: the work, until it ends or until Ctrl-C. Whatever happens, the
    // program goes on to step 7.
    let outcome = tokio::select! {
        outcome = work(&sandbox) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 7: the deletion, stopped first if it runs. The error of the work
    // comes first, then the one of the deletion.
    eprintln!("step 7: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;

    // Step 8: the event of the deletion arrives shortly after the deletion
    // itself; the follower ends with it, or is given up after the timeout.
    eprintln!("step 8: waiting for the event of the deletion");
    let _ = tokio::time::timeout(DELETION_EVENT_TIMEOUT, follower).await;
    Ok(())
}

/// Step 6: keeps `sandbox` running and reaches a host from it.
async fn work(sandbox: &Sandbox) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes: the guard holds one until the end of the function.
    let _running = sandbox.ensure_running().await?;
    eprintln!("step 6: reaching a host from the sandbox");

    // Every connection of the sandbox goes through the proxy of the daemon,
    // which reports it as network activity. The outcome of `curl` is not
    // the point: its exit code is not checked.
    sandbox
        .exec(&ExecSpec::new([
            "curl",
            "-sS",
            "-o",
            "/dev/null",
            "https://example.com",
        ]))
        .await?;
    Ok(())
}
