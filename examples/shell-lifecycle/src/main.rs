//! The life of a shell sandbox step by step, with the errors a program meets
//! on the way and how it tells them apart.
//!
//! A program that keeps sandboxes for its users (a pool of workspaces, a
//! runner that reuses a sandbox between jobs) does more than create and
//! delete them: it follows a creation as it happens, stops and starts them,
//! keeps them running with sessions, changes their ports, and retries what
//! is worth retrying. The typed errors of the library tell it which.
//!
//! # What the example does
//!
//! 1. It connects to `sandboxd`, the daemon of Docker Sandboxes, through its
//!    Unix socket.
//! 2. It gets the `shell` kit, forged from its published image without the
//!    `sbx` CLI, then kept on disk for the next runs.
//! 3. It asks for a creation with an unknown governance profile, which the
//!    daemon refuses before anything is created (`Error::is_invalid_input`).
//! 4. It creates the sandbox and follows the creation as it happens
//!    (`Sandboxes::create_stream`), with a port published from the start, the
//!    shared skills store turned off and the credential bindings file of the
//!    host recorded, as the CLI does; a failure would come as a line of that
//!    stream.
//! 5. It meets the errors of a sandbox that does not exist
//!    (`Error::is_not_found`) and of a command in a stopped sandbox
//!    (`Error::is_conflict`).
//! 6. It holds a session (`Sandbox::hold_session`), which keeps the sandbox
//!    running once it is started (`Sandbox::start_with`); the daemon stops it
//!    about 30 seconds after the last session closes. It then changes the
//!    ports: the port published from the start is part of the *desired*
//!    configuration, and replacing it there changes nothing until the next
//!    start; a UDP port is published and unpublished on the running sandbox.
//! 7. It records the working directory of the sandbox.
//! 8. It deletes the sandbox naming the identifier returned at creation: a
//!    deletion that names another one is refused, so that a program never
//!    deletes a sandbox recreated under the same name by someone else. On a
//!    failure or Ctrl-C, the sandbox is deleted all the same.
//!
//! # Running it
//!
//! ```sh
//! just example shell-lifecycle
//! ```

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail, ensure};
use docker_sandbox::exec::ExecSpec;
use docker_sandbox::kit::KitPackage;
use docker_sandbox::sandbox::{
    CreateEvent, Created, DeleteOptions, PortBinding, Sandbox, SkillsMode, StartOptions,
};
use docker_sandbox::{Client, Error};
use docker_sandbox_kit::{Agent, KitCache, KitForge};

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

/// Port of the sandbox published from the start.
const SANDBOX_PORT: u16 = 8080;

/// UDP port of the sandbox published while it runs.
const UDP_PORT: u16 = 5353;

/// Working directory recorded for the sandbox.
const WORKING_DIR: &str = "/tmp";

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

    // Steps 3 to 8: the life of the sandbox, until it ends or until Ctrl-C.
    let name = format!("example-lifecycle-{}", std::process::id());
    let outcome = tokio::select! {
        outcome = run(&client, &package, &name) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 8 deletes the sandbox itself; this deletion is for an early exit,
    // a failed step or Ctrl-C. Not found means there is nothing left to
    // delete: the sandbox was never created, or step 8 deleted it.
    match client.sandbox(&name).force_delete().await {
        Err(error) if !error.is_not_found() => eprintln!("cannot delete {name}: {error}"),
        _ => {}
    }
    outcome
}

/// Steps 3 to 8: the life of the sandbox `name`, from its creation to its
/// deletion.
async fn run(client: &Client, package: &KitPackage, name: &str) -> Result<()> {
    // Ports of the host this run publishes on, apart from those of another
    // run: the daemon refuses a host port already taken.
    let base_port = 40_000 + u16::try_from(std::process::id() % 20_000)?;
    let sandbox = client.sandbox(name);

    // Step 3: a creation the daemon refuses.
    refused_creation(client, package, name).await?;

    // Step 4: the creation, followed as it happens.
    let created = streamed_creation(client, package, name, base_port).await?;

    // Step 5: the errors of a missing sandbox, and of a stopped one.
    eprintln!("step 5: the errors of a missing and of a stopped sandbox");
    let missing = client.sandbox("example-no-such-sandbox").inspect().await;
    if let Err(error) = &missing {
        // The library sorts the errors of the daemon by kind: the program
        // asks `is_not_found` rather than matching an HTTP status, and the
        // code of the daemon stays available for a log.
        ensure!(error.is_not_found(), "unexpected error: {error}");
        println!(
            "a sandbox that does not exist: not found (code {})",
            error.api_code().unwrap_or("none")
        );
    }
    // A sandbox runs right after its creation, until about 30 seconds after
    // its last session; stopped at once here.
    let info = sandbox.stop().await?;
    ensure!(!info.is_running(), "still running");
    println!("stopped: {}", info.status);
    stopped_command(&sandbox).await?;

    // Step 6: a session keeps the sandbox running once started. The session
    // is opened first: started without one, the sandbox would stop again
    // about 30 seconds later. Holding it does not start the sandbox, which
    // `start_with` does.
    eprintln!("step 6: a session, a start and port changes");
    let session = sandbox.hold_session().await?;
    let info = sandbox.start_with(&StartOptions::default()).await?;
    ensure!(info.is_running(), "not running");
    println!(
        "started: {}, session open: {}",
        info.status,
        session.is_connected()
    );
    port_changes(&sandbox, base_port).await?;

    // Step 7: the working directory, recorded by the daemon, running or
    // stopped: the agent sessions that name none start there.
    eprintln!("step 7: the working directory");
    sandbox.set_working_dir(WORKING_DIR).await?;
    let info = sandbox.inspect().await?;
    println!(
        "working directory recorded: {}",
        info.working_dir.as_deref().unwrap_or("(none)")
    );

    // Step 8: the session is released first, then the sandbox deleted,
    // naming the identifier its creation returned.
    session.release();
    guarded_deletion(&sandbox, &created.id).await
}

/// Step 3: asks for `name` with an unknown governance profile, which the
/// daemon refuses before creating anything.
async fn refused_creation(client: &Client, package: &KitPackage, name: &str) -> Result<()> {
    eprintln!("step 3: a creation with an unknown governance profile");

    // The creation request starts from the package, which knows the kit;
    // the profile is what `sbx create --profile` would name.
    let refused = package
        .request(name)?
        .with_profile("example-no-such-profile");
    let error = package
        .create_with(client, &refused)
        .await
        .err()
        .context("a creation with an unknown profile succeeded")?;
    ensure!(error.is_invalid_input(), "unexpected error: {error}");

    // Refused before anything is created: a program need not clean up after
    // an invalid request.
    ensure!(
        client
            .sandbox(name)
            .inspect()
            .await
            .is_err_and(|error| error.is_not_found()),
        "the refused sandbox exists"
    );
    println!("unknown profile: refused as invalid input, nothing created ({error})");
    Ok(())
}

/// Step 4: creates `name` with a port published from the start and no skills
/// store, following the creation as it happens.
async fn streamed_creation(
    client: &Client,
    package: &KitPackage,
    name: &str,
    host_port: u16,
) -> Result<Created> {
    eprintln!("step 4: creating sandbox {name}, followed as it happens");

    // A port published from the start, as `sbx create -p` does, becomes part
    // of the desired configuration: the daemon publishes it again at every
    // start. The shared skills store of the host is of no use to a shell.
    let mut request = package
        .request(name)?
        .with_port(PortBinding::tcp(SANDBOX_PORT, host_port))
        .with_skills(SkillsMode::Off);

    // The CLI records the file of the credentials the user approved for
    // third-party kits; built-in kits need none. The daemon reads it, the
    // example does not.
    if let Some(home) = std::env::var_os("HOME") {
        let bindings = Path::new(&home).join(".config/sbx/credentials.yaml");
        request = request.with_bindings_path(bindings.to_string_lossy());
    }

    // `create_with` loads the image archives of the package and creates the
    // sandbox in one call; the stream needs them loaded first. A package
    // forged for a published kit holds none: the daemon pulls the image of
    // the kit itself, as it creates the sandbox.
    let loaded = package.load_images(client).await?;
    println!("{loaded} kit archives loaded, the others already on the daemon");

    // The daemon answers the creation with HTTP 200 and a stream of lines:
    // progress messages, then the result or the error. A program that shows
    // a progress bar, or relays the creation to its own users, reads them as
    // they come.
    let mut events = client.sandboxes().create_stream(&request).await?;
    let mut progress = 0;
    let created = loop {
        match events
            .next()
            .await
            .context("the creation stream ended early")??
        {
            CreateEvent::Progress(message) => {
                progress += 1;
                println!("  creating: {message}");
            }
            // The result is boxed: `*created` moves it out.
            CreateEvent::Result(created) => break *created,
            CreateEvent::Error(message) => bail!("creation failed: {message}"),
            // A line this library does not know is kept, so that a newer
            // daemon does not break the stream.
            CreateEvent::Unknown(line) => println!("  unknown line: {line}"),
            other => println!("  other event: {other:?}"),
        }
    };
    println!(
        "created {} (id {}), {}, after {progress} progress lines",
        created.name, created.id, created.status
    );

    // A failure comes as a line of the stream, the answer being HTTP 200: a
    // program that relays the stream reads its lines with `parse_line`. This
    // one is the shape the daemon sends for a missing kit image.
    let failure = r#"{"error": "image is not cached locally: image \"sbx-kit-src:spec-0\""}"#;
    if let Some(CreateEvent::Error(message)) = CreateEvent::parse_line(failure)? {
        println!("a failed creation, read from its line: {message}");
    }
    Ok(created)
}

/// Step 6: replaces the desired port, which applies at the next start, then
/// publishes and unpublishes a UDP port on the running sandbox.
async fn port_changes(sandbox: &Sandbox, base_port: u16) -> Result<()> {
    println!(
        "published from the start: {}",
        ports(&sandbox.ports().await?)
    );

    // The desired configuration is what the daemon publishes at a start;
    // the ports published now are left as they are.
    let old = PortBinding::tcp(SANDBOX_PORT, base_port);
    let new = PortBinding::tcp(SANDBOX_PORT, base_port + 1);
    sandbox.replace_desired_port(&old, &new).await?;
    println!(
        "desired port replaced, published now: {}",
        ports(&sandbox.ports().await?)
    );

    // A stop and a start apply it. The session of step 6 is still held: the
    // sandbox keeps running once started again.
    sandbox.stop().await?;
    sandbox.start_with(&StartOptions::default()).await?;
    println!(
        "after a stop and a start: {}",
        ports(&sandbox.ports().await?)
    );

    // A port published on a running sandbox is not part of the desired
    // configuration, which `publish` leaves alone. The answer holds the
    // bindings as the daemon made them, which is what `unpublish` takes
    // back.
    let udp = PortBinding::udp(UDP_PORT, base_port + 2).with_host_ip("127.0.0.1");
    let published = sandbox.publish(&[udp]).await?;
    println!("UDP published: {}", ports(&published));
    sandbox.unpublish(&published).await?;
    println!("UDP unpublished: {}", ports(&sandbox.ports().await?));
    Ok(())
}

/// Step 8: deletes `sandbox` naming another identifier, which the daemon
/// refuses, then naming its own `id`.
async fn guarded_deletion(sandbox: &Sandbox, id: &str) -> Result<()> {
    eprintln!("step 8: a deletion guarded by the identifier");

    // The daemon deletes a sandbox only when the request names its
    // identifier. Without one, the library fetches it first; naming the one
    // of the creation makes sure the sandbox deleted is the one created.
    let wrong = DeleteOptions::default()
        .forced()
        .with_expected_id("not-the-id-of-the-sandbox");
    let error = sandbox
        .delete_with(&wrong)
        .await
        .err()
        .context("a deletion with another identifier succeeded")?;
    ensure!(error.is_conflict(), "unexpected error: {error}");
    println!(
        "deletion with another identifier: refused as a conflict (code {})",
        error.api_code().unwrap_or("none")
    );

    // Forced: the sandbox runs, and a deletion that is not forced is refused
    // while it is in use.
    let right = DeleteOptions::default().forced().with_expected_id(id);
    sandbox.delete_with(&right).await?;
    ensure!(
        sandbox
            .inspect()
            .await
            .is_err_and(|error| error.is_not_found()),
        "the sandbox is still there"
    );
    println!("deleted with its own identifier");
    Ok(())
}

/// Step 5: runs a command in the stopped sandbox, which the daemon refuses.
async fn stopped_command(sandbox: &Sandbox) -> Result<()> {
    // A conflict is a state the sandbox is in, not a bad request: the same
    // command succeeds once the sandbox runs, which `is_transient` says.
    let refused = sandbox.exec(&ExecSpec::new(["true"])).await;
    match refused {
        Err(error @ Error::Api(_)) if error.is_conflict() => {
            println!(
                "a command in a stopped sandbox: conflict, worth retrying once it runs: {}",
                error.is_transient()
            );
            Ok(())
        }
        Err(error) => Err(error.into()),
        Ok(_) => bail!("a command ran in a stopped sandbox"),
    }
}

/// `ports` as `host:port->sandbox_port/protocol` items.
fn ports(ports: &[PortBinding]) -> String {
    if ports.is_empty() {
        return "none".to_owned();
    }
    ports
        .iter()
        .map(|port| {
            format!(
                "{}:{}->{}/{}",
                port.host_ip.as_deref().unwrap_or("*"),
                port.host_port,
                port.sandbox_port,
                port.protocol.as_deref().unwrap_or("tcp")
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}
