//! What a program reads of the daemon to watch it, and the few things it
//! changes on it: a client configured before it connects, the health and
//! version of the daemon, its settings and log levels, the disk it uses, the
//! state of the network policy, its internal state and diagnostics, then the
//! resources and the VM metrics of a sandbox created with limits.
//!
//! A program that runs sandboxes for others watches the daemon this way: it
//! reports its version and health, the settings the user changed, the disk
//! its sandboxes and images take, and the memory and traffic of each
//! sandbox. The settings and log levels are those of the user, shared by
//! every sandbox: a program that changes one restores it.
//!
//! # What the example does
//!
//! 1. It connects with explicit options: the socket of the user, the
//!    deadlines of requests and of long operations, and a refusal of an API
//!    version the library was not checked against.
//! 2. It reads the health of the daemon, the settings changed from their
//!    default, the log levels, the disk usage and the state of the network
//!    policy.
//! 3. It changes one setting and one log level, then restores both to what
//!    they were, also when a change fails.
//! 4. It reads the top-level parts of the internal state of the daemon and of
//!    its diagnostics report.
//! 5. It forges the `shell` kit from its published image, without the `sbx`
//!    CLI.
//! 6. It creates a sandbox limited to one CPU and 2 GiB of memory.
//! 7. It reads the resources the daemon records for the sandbox, and the
//!    metrics its VM reports.
//! 8. It deletes the sandbox, also when a step fails or Ctrl-C is pressed.
//!
//! # Running it
//!
//! ```sh
//! just example daemon
//! ```

use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use docker_sandbox::daemon::Daemon;
use docker_sandbox::sandbox::Sandbox;
use docker_sandbox::{Client, VersionPolicy, default_socket_path};
use docker_sandbox_kit::{Agent, KitCache, KitForge};
use serde_json::Value;

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

/// Virtual CPUs of the sandbox of the example.
const CPUS: u32 = 1;

/// Memory limit of the sandbox of the example, in `sbx` notation.
const MEMORY: &str = "2g";

/// Metric families shown, out of the many the VM exposes: the memory of the
/// guest, its network traffic, the processes the kernel killed for memory.
const WATCHED: [&str; 5] = [
    "sailor_guest_mem_total_pages",
    "sailor_guest_mem_available_pages",
    "sailor_guest_net_rx_bytes_total",
    "sailor_guest_net_tx_bytes_total",
    "sailor_guest_oom_kill_total",
];

/// The setting changed then restored, as the live tests of the library do.
const SETTING: &str = "sandbox.disk.dockerVolume";

/// Its value while it is changed.
const SETTING_VALUE: &str = "12g";

/// The log category changed then restored.
const LOG_TARGET: &str = "proxy";

#[tokio::main]
async fn main() -> Result<()> {
    // Step 1: the client, configured before it connects.
    let client = connect().await?;
    let daemon = client.daemon();

    // Step 2: what the daemon says of itself.
    report(&client).await?;

    // Step 3: a setting and a log level, changed then restored.
    changed_and_restored(&daemon).await?;

    // Step 4: the internal state and the diagnostics.
    internals(&daemon).await?;

    // Steps 5 to 8: a sandbox with limits, and what its VM reports.
    sandbox_with_limits(&client).await
}

/// Step 1: connects with explicit options: the socket of the user, the
/// deadlines of requests and of long operations, and a refusal of an API
/// version the library was not checked against.
async fn connect() -> Result<Client> {
    // The socket `Client::connect` finds by itself, named here: a program
    // that drives the daemon of another user, or a test daemon, gives its
    // own.
    let socket = default_socket_path().context("no state directory to find the socket in")?;
    // A request answers within the first deadline; a long operation, such as
    // a creation that pulls the images of its kit or a command run in a
    // sandbox, within the second. `Strict`, the default, named here, refuses
    // at connection time a daemon whose API version lies outside the range
    // the library was checked against, rather than misreading it later.
    let client = Client::builder()
        .with_socket(&socket)
        .with_timeout(Duration::from_secs(30))
        .with_long_operation_timeout(Duration::from_secs(20 * 60))
        .with_version_policy(VersionPolicy::Strict)
        .connect()
        .await
        .context("cannot reach sandboxd: is Docker Sandboxes (sbx) installed and running?")?;
    ensure!(client.socket_path() == socket, "another socket");
    println!(
        "connected to {} of the state directory of the user",
        socket.file_name().unwrap_or_default().to_string_lossy()
    );
    eprintln!("step 1: connected with a strict version policy");
    Ok(client)
}

/// Step 2: reads the health, the settings changed from their default, the
/// log levels, the disk usage and the state of the network policy.
async fn report(client: &Client) -> Result<()> {
    let daemon = client.daemon();
    // The health answered at connection time, and asked again: a program
    // that watches the daemon asks it periodically.
    let health = daemon.health().await?;
    println!(
        "daemon {} (API {}), {}",
        health.version,
        health.api_version,
        if health.is_healthy() {
            "healthy"
        } else {
            health.status.as_str()
        }
    );

    // The settings that differ from their default, and where they come from:
    // the user, or the remote configuration of Docker.
    let settings = daemon.settings().await?;
    let changed: Vec<_> = settings
        .iter()
        .filter(|setting| setting.value != setting.default)
        .collect();
    println!(
        "{} settings, {} of them changed from their default:",
        settings.len(),
        changed.len()
    );
    for setting in changed {
        let source = setting.source.as_deref().unwrap_or("unknown source");
        println!("  {} = {} ({source})", setting.key, setting.value);
    }
    // One level per category of the logs of the daemon.
    for (target, level) in daemon.log_levels().await? {
        println!("log level of {target}: {level}");
    }

    // The disk taken by each kind of resource of the daemon (images,
    // containers, volumes), how many of them are in use, and how much of
    // that disk could be reclaimed.
    for summary in daemon.disk_usage().await?.summaries {
        println!(
            "disk: {:<14} {:>3} ({} in use), {}, {} reclaimable",
            summary.resource_type,
            summary.total_count,
            summary.active,
            size(summary.size),
            size(summary.reclaimable)
        );
    }

    // The network policy is set up once, by the `sbx` CLI: the library
    // reads whether that was done, and never does it itself.
    let policy = client.policy();
    println!(
        "network policy: {}, {} profiles",
        if policy.setup_needed().await? {
            "to be set up with the sbx CLI"
        } else {
            "set up"
        },
        policy.profiles().await?.len()
    );
    eprintln!("step 2: the daemon reported");
    Ok(())
}

/// Step 3: changes [`SETTING`] and the log level of [`LOG_TARGET`], then
/// restores both, also when a change fails.
async fn changed_and_restored(daemon: &Daemon) -> Result<()> {
    // The setting as it is, and where its value comes from, read before the
    // change: the restoration depends on it.
    let before = daemon.setting(SETTING).await?;
    let changed = daemon.set_setting(SETTING, SETTING_VALUE).await;
    // The restoration runs whether the change succeeded or not: a change
    // the daemon applied before failing would stay otherwise. A default
    // value is restored by removing the override, any other by setting it
    // again.
    let restored = if before.source.as_deref() == Some("default") {
        daemon.unset_setting(SETTING).await
    } else {
        daemon
            .set_setting(SETTING, before.value.clone())
            .await
            .map(drop)
    };
    let changed = changed?;
    restored?;
    // Restored means the same value from the same source: a default value
    // set as an override of the user would not be.
    let after = daemon.setting(SETTING).await?;
    ensure!(
        (&after.value, &after.source) == (&before.value, &before.source),
        "{SETTING} was not restored"
    );
    println!(
        "{SETTING}: {} ({}), set to {} ({}), restored to {} ({})",
        before.value,
        before.source.as_deref().unwrap_or("?"),
        changed.value,
        changed.source.as_deref().unwrap_or("?"),
        after.value,
        after.source.as_deref().unwrap_or("?")
    );

    // The log level, changed and restored the same way: the level read
    // first is set again whatever happened to the change.
    let levels = daemon.log_levels().await?;
    let previous = levels
        .get(LOG_TARGET)
        .context("no log level for the proxy")?
        .clone();
    let changed = daemon.set_log_level(LOG_TARGET, "debug").await;
    let during = daemon.log_levels().await;
    daemon.set_log_level(LOG_TARGET, &previous).await?;
    changed?;
    let during = during?;
    ensure!(
        daemon.log_levels().await? == levels,
        "log levels not restored"
    );
    println!(
        "log level of {LOG_TARGET}: {previous}, set to {}, restored to {previous}",
        during.get(LOG_TARGET).map_or("?", String::as_str)
    );
    eprintln!("step 3: {SETTING} and the log level of {LOG_TARGET} restored");
    Ok(())
}

/// Step 4: the top-level parts of the internal state and of the diagnostics
/// report, whose shapes are not stable: secrets show there as `***`.
async fn internals(daemon: &Daemon) -> Result<()> {
    // Only the keys are printed: the shapes change between versions of the
    // daemon, so a program reads them as JSON, never as types.
    let keys = |value: &Value| {
        value
            .as_object()
            .map(|object| object.keys().cloned().collect::<Vec<_>>().join(", "))
            .unwrap_or_default()
    };
    println!("internal state: {}", keys(&daemon.debug_state().await?));
    println!("diagnostics: {}", keys(&daemon.diagnostics().await?));
    eprintln!("step 4: the internals read");
    Ok(())
}

/// Steps 5 to 8: creates a sandbox with CPU and memory limits, reads what
/// the daemon records and what its VM reports, then deletes it whatever
/// happens.
async fn sandbox_with_limits(client: &Client) -> Result<()> {
    // Step 5: the kit. The daemon cannot resolve a kit by its name:
    // `KitForge` rebuilds the `shell` kit from its published image, through
    // the socket alone, and the `KitCache` keeps the package in `KITS` for
    // the next runs.
    let package = KitCache::new()
        .with_dir(KITS)
        .package(&KitForge::agent(client.clone(), Agent::Shell))
        .await
        .context("forging the shell kit")?;
    eprintln!("step 5: the shell kit is ready");

    // Step 6: the sandbox, its limits in the creation request, as
    // `sbx create --cpus --memory` gives them. Its name is unique to this
    // run, so that two runs never meet. The kit declares no credential, so
    // the daemon withholds none.
    let name = format!("example-daemon-{}", std::process::id());
    let request = package.request(&name)?.with_cpus(CPUS).with_memory(MEMORY);
    eprintln!("step 6: creating sandbox {name}");
    let created = package.create_with(client, &request).await?;
    let sandbox = client.sandbox(created.name);

    // Step 7, until it ends or until Ctrl-C. Whatever happens, the program
    // goes on to step 8: a sandbox left behind would stay on the daemon of
    // the user.
    let outcome = tokio::select! {
        outcome = resources(&sandbox) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 8: the deletion, stopped first if it runs. The error of the work
    // comes first, then the one of the deletion.
    eprintln!("step 8: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Step 7: reads the resources the daemon records for `sandbox`, and the
/// metrics its VM reports.
async fn resources(sandbox: &Sandbox) -> Result<()> {
    // The VM reports metrics while it runs only. The daemon stops a sandbox
    // about 30 seconds after its last session closes: the guard holds one
    // for as long as the function runs.
    let _running = sandbox.ensure_running().await?;
    let info = sandbox.inspect().await?;
    println!(
        "{}: {} CPU, {} of memory",
        info.name,
        info.cpus
            .map_or_else(|| "?".to_owned(), |cpus| cpus.to_string()),
        info.memory.as_deref().unwrap_or("?")
    );
    // Prometheus text: one sample per line, named by its family.
    let metrics = sandbox.vm_metrics().await?;
    let samples: Vec<&str> = metrics
        .lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
        .collect();
    let families: BTreeSet<&str> = samples
        .iter()
        .filter_map(|line| line.split(['{', ' ']).next())
        .collect();
    println!(
        "VM metrics: {} samples in {} families, among them:",
        samples.len(),
        families.len()
    );
    for line in samples
        .iter()
        .filter(|line| WATCHED.iter().any(|family| line.starts_with(family)))
    {
        println!("  {line}");
    }
    eprintln!("step 7: the resources and the VM metrics read");
    Ok(())
}

/// `bytes` in the largest binary unit that keeps a whole part.
fn size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KiB", "MiB", "GiB", "TiB"];
    let mut value = bytes;
    let mut unit = 0;
    while value >= 1024 && unit < UNITS.len() - 1 {
        value /= 1024;
        unit += 1;
    }
    format!("{value} {}", UNITS[unit])
}
