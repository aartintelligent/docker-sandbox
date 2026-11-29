//! A mixin kit added to running shell sandboxes, the two ways the socket
//! offers: installed in place, or added by a swap of the container.
//!
//! A program that gives a running sandbox more tools on demand (a language
//! toolchain, the client of a database, the tools of a project) adds a mixin
//! this way, without creating the sandbox again and losing the work done in
//! it.
//!
//! The mixin of the example ([`example-mixin`](../example-mixin/spec.yaml))
//! writes a marker file when it is installed. Each sandbox is created from the
//! `shell` kit alone, given some work in progress, then gets the mixin from a
//! package of both kits:
//!
//! - **in place** (`KitPackage::install_into`): the install command runs in
//!   the running container. Fast, but the kit list of the sandbox stays as it
//!   was, so a recreation of the container would lose the kit;
//! - **by a swap** (`KitPackage::add_to`): the daemon commits the container to
//!   an image, then recreates it with the longer kit list. The work in
//!   progress is kept, the sandbox keeps its identity, and the kit list now
//!   holds the mixin.
//!
//! A third sandbox gets both changes by hand, from the parts of the package
//! (its kit artifacts and references, the agent its base kit describes, its
//! images) and the two routes of the daemon (`Sandbox::add_kit_artifact`,
//! `Sandbox::swap_container`): what a program does to compose kits itself.
//!
//! # Why the `sbx` CLI compiles the mixin
//!
//! The mixin is given by reference, as `sbx create --kit ./example-mixin`
//! takes it: a kit directory whose `spec.yaml` is written in YAML. Forging
//! (`KitForge`, `Mixin::read`) reads a `spec.yaml` written in the JSON subset
//! of YAML only, and leaves a kit of an image, a ZIP file or a Git repository
//! to the CLI. So the package of the `shell` kit and this mixin is compiled by
//! the CLI (`KitCompiler`): it runs `sbx create` once on a throw-away sandbox,
//! behind a proxy that keeps what the CLI sends, and the `KitCache` keeps the
//! package while the daemon runs the same `sbx` version. The plain `shell`
//! kit the sandboxes start from is forged, as in the other examples; the
//! `shell-forge` example forges mixins described in Rust or read from a JSON
//! `spec.yaml`, without the CLI.
//!
//! # What the example does
//!
//! 1. It connects to `sandboxd`, the daemon of Docker Sandboxes, through its
//!    Unix socket.
//! 2. It gets the `shell` kit, forged from its published image without the
//!    `sbx` CLI, then kept on disk for the next runs.
//! 3. It gets the package of the `shell` kit and the mixin, compiled once by
//!    the `sbx` CLI, then kept on disk for the next runs.
//! 4. It creates a sandbox from the `shell` kit, writes work in progress in
//!    it, and installs the mixin in place.
//! 5. It creates a second sandbox, writes work in progress in it, and adds the
//!    mixin by a swap of its container.
//! 6. It creates a third sandbox, and makes both changes by hand from the
//!    parts of the package.
//!
//! Each sandbox is deleted at the end of its step, also when the step fails
//! or Ctrl-C is pressed.
//!
//! # Running it
//!
//! ```sh
//! just example shell-kits
//! ```
//!
//! The first run compiles the package with the `sbx` CLI, which must be
//! installed: it can take a while; the next runs take the package from
//! `examples/target/kits/`.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, ensure};
use docker_sandbox::Client;
use docker_sandbox::exec::ExecSpec;
use docker_sandbox::kit::{KitAgent, KitPackage};
use docker_sandbox::sandbox::{Sandbox, SwapRequest};
use docker_sandbox_kit::{Agent, CompileJob, KitCache, KitCompiler, KitForge};

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

/// Where the kits the `sbx` CLI compiles for the examples are kept, in their
/// target directory: a later run takes its package from there, as long as
/// the daemon runs the `sbx` version that compiled it.
const COMPILED: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/kits");

/// The mixin kit of the example.
const MIXIN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/example-mixin");

/// The file the mixin writes when it is installed.
const MARKER: &str = "/home/agent/example-mixin.txt";

/// Work in progress, written before the kit changes.
const WORK: &str = "/home/agent/work-in-progress.txt";

/// Label of a sandbox that lists its kits, as a JSON array of references.
const KITS_LABEL: &str = "com.docker.sandbox.kits";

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

    // Step 2: the kit the sandboxes start from. The daemon cannot resolve a
    // kit by its name: it creates a sandbox from a kit package. `KitForge`
    // rebuilds the `shell` kit from its published image, through the socket
    // alone; the `KitCache` keeps the package in `KITS` for the next runs.
    let base = KitCache::new()
        .with_dir(KITS)
        .package(&KitForge::agent(client.clone(), Agent::Shell))
        .await
        .context("forging the shell kit")?;
    eprintln!("step 2: the shell kit is ready");

    // Step 3: the package of the `shell` kit and the mixin, compiled by the
    // CLI.
    let mixed = compile_with_mixin(&client).await?;
    eprintln!("step 3: the shell+example-mixin kit is ready");

    // Step 4: the mixin installed in place. Each sandbox has a name unique to
    // this run, so that two runs never meet; its work runs until it ends or
    // until Ctrl-C, and the sandbox is deleted whatever happens.
    let name = format!("example-kits-in-place-{}", std::process::id());
    eprintln!("step 4: creating sandbox {name}");
    let created = base.create(&client, &name).await?;
    if !created.withheld.is_empty() {
        // The kit declares these credentials, and no bindings file authorizes
        // them: the daemon gives the sandbox none of their values.
        eprintln!(
            "the daemon withholds the credentials the kit declares: {}",
            created.withheld.join(", ")
        );
    }
    let sandbox = client.sandbox(created.name);
    let outcome = tokio::select! {
        outcome = in_place(&sandbox, &mixed) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };
    eprintln!("deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;

    // Step 5: the mixin added by a swap of the container.
    let name = format!("example-kits-swap-{}", std::process::id());
    eprintln!("step 5: creating sandbox {name}");
    let created = base.create(&client, &name).await?;
    if !created.withheld.is_empty() {
        // As in step 4: none for the shell kit.
        eprintln!(
            "the daemon withholds the credentials the kit declares: {}",
            created.withheld.join(", ")
        );
    }
    let sandbox = client.sandbox(created.name);
    let outcome = tokio::select! {
        outcome = by_swap(&sandbox, &mixed) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };
    eprintln!("deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;

    // Step 6: both changes by hand, from the parts of the package.
    let name = format!("example-kits-by-hand-{}", std::process::id());
    eprintln!("step 6: creating sandbox {name}");
    let created = base.create(&client, &name).await?;
    if !created.withheld.is_empty() {
        // As in step 4: none for the shell kit.
        eprintln!(
            "the daemon withholds the credentials the kit declares: {}",
            created.withheld.join(", ")
        );
    }
    let sandbox = client.sandbox(created.name);
    let outcome = tokio::select! {
        outcome = by_hand(&sandbox, &mixed) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };
    eprintln!("deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Step 3: the package of the `shell` kit composed with the mixin of
/// `MIXIN`, compiled by the `sbx` CLI on the first run, then taken from the
/// cache while it suits the daemon.
async fn compile_with_mixin(client: &Client) -> Result<KitPackage> {
    // The CLI takes the mixin by its path; the canonical one keeps the
    // composition the same, wherever the example is run from.
    let mixin = Path::new(MIXIN)
        .canonicalize()
        .with_context(|| format!("reading the mixin {MIXIN}"))?;
    let label = "shell+example-mixin";
    // The composition, as `sbx create shell --kit <mixin>` takes it. The
    // job names where the compiler writes the package; the cache below
    // writes it under `COMPILED` instead, in a directory named after the
    // composition.
    let job = CompileJob::new("shell", PathBuf::from(COMPILED).join(label))
        .with_mixin(mixin.to_string_lossy());
    eprintln!(
        "the {label} kit, compiled with the sbx CLI or taken from the cache (a first compilation \
         can take a while)"
    );
    // The compiler runs the `sbx` of `PATH` once, on a throw-away sandbox it
    // removes, pointed at a capturing proxy whose socket lives in `work`: a
    // short path, as a Unix socket path is limited to about 100 bytes. The
    // kit images the CLI builds stay on the daemon, as the cache of the next
    // sandboxes.
    let work = std::env::temp_dir().join(format!("example-kc-{}", std::process::id()));
    let compiler = KitCompiler::new("sbx", client.clone(), &work);
    // The cache compiles again when the daemon runs another `sbx` version,
    // or when the text of the `spec.yaml` of the mixin changed.
    let package = KitCache::new()
        .with_dir(COMPILED)
        .compiled(&compiler, &job)
        .await;
    let _ = std::fs::remove_dir_all(&work);
    package.with_context(|| format!("compiling the {label} kit"))
}

/// Step 4: installs the mixin of `mixed` into `sandbox`, in place, and checks
/// that it ran while the kit list stayed as it was.
async fn in_place(sandbox: &Sandbox, mixed: &KitPackage) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes; the guard holds one until the end of the function.
    let _running = sandbox.ensure_running().await?;
    let before = prepare(sandbox).await?;
    // `install_into` loads the images of the mixin, then runs its install
    // commands in the running container; the base kit of the package is
    // skipped, the sandbox has one.
    let installed = mixed.install_into(sandbox).await?;
    let after = state(sandbox).await?;
    println!(
        "in place: {installed} mixin installed, marker {}, same sandbox: {}, kits listed: {} then {}",
        presence(after.marker),
        after.id == before.id,
        before.kits,
        after.kits
    );
    ensure!(after.marker, "the mixin did not run");
    ensure!(after.kits == before.kits, "the kit list changed");
    Ok(())
}

/// Step 5: adds the mixin of `mixed` to `sandbox` by a swap of its container,
/// and checks that it ran, that the work in progress was kept and that the
/// kit list grew.
async fn by_swap(sandbox: &Sandbox, mixed: &KitPackage) -> Result<()> {
    let running = sandbox.ensure_running().await?;
    let before = prepare(sandbox).await?;
    // `add_to` loads the images of the package, then asks the daemon to
    // commit the container and recreate it with the kit list of the package.
    // Nothing asks for an approval: the network rules of the mixin, were
    // there any, would apply at once.
    let outcome = mixed.add_to(sandbox).await?;
    println!(
        "container swapped: the previous one committed to {}",
        outcome.committed_image_id.as_deref().unwrap_or("an image")
    );
    // The new container needs a session of its own.
    drop(running);
    let _running = sandbox.ensure_running().await?;
    let after = state(sandbox).await?;
    let work = sandbox.exec(&ExecSpec::new(["cat", WORK])).await?.success();
    println!(
        "by a swap: marker {}, work in progress {}, same sandbox: {}, kits listed: {} then {}",
        presence(after.marker),
        if work { "kept" } else { "lost" },
        after.id == before.id,
        before.kits,
        after.kits
    );
    ensure!(after.marker, "the mixin did not run");
    ensure!(work, "the work in progress was lost");
    ensure!(after.kits == before.kits + 1, "the kit list did not grow");
    Ok(())
}

/// Step 6: the same two changes made by hand on `sandbox` from the parts of
/// `mixed`: its kit artifacts and references, its images, then the two
/// routes of the daemon.
async fn by_hand(sandbox: &Sandbox, mixed: &KitPackage) -> Result<()> {
    // A package lists its kits base first: the artifact of the base kit
    // describes the agent of the sandbox, the next ones are the mixins.
    let artifacts = mixed.kit_artifacts();
    let refs = mixed.kit_refs();
    let agent = KitAgent::from_artifact(&artifacts[0]).context("the base kit has no manifest")?;
    println!(
        "the package holds {} kits, base first: agent {} ({}), then {}",
        refs.len(),
        agent.name,
        agent.binary.as_deref().unwrap_or("no program"),
        refs.iter().skip(1).cloned().collect::<Vec<_>>().join(", ")
    );

    let running = sandbox.ensure_running().await?;
    let before = prepare(sandbox).await?;
    // The images of the mixin first: the daemon resolves nothing itself.
    mixed.load_images(sandbox.client()).await?;
    // In place: the artifact of the mixin alone.
    sandbox.add_kit_artifact(&artifacts[1]).await?;
    ensure!(state(sandbox).await?.marker, "the mixin did not run");
    println!("by hand, in place: the artifact of the mixin installed");

    // By a swap: the whole kit list, base kit included, under a container
    // name of its own, which the daemon gives the new container.
    let request = SwapRequest {
        docker_name_override: format!("{}-swap-by-hand", sandbox.name()),
        kit_artifacts: artifacts,
        kit_refs: refs,
    };
    sandbox.swap_container(&request).await?;
    drop(running);
    let _running = sandbox.ensure_running().await?;
    let after = state(sandbox).await?;
    ensure!(after.kits == before.kits + 1, "the kit list did not grow");
    println!(
        "by hand, by a swap: the complete kit list, {} kits listed",
        after.kits
    );
    Ok(())
}

/// What the example compares before and after a kit change.
struct State {
    /// Identifier of the sandbox.
    id: String,
    /// Number of kits the sandbox lists.
    kits: usize,
    /// Whether the marker of the mixin is there.
    marker: bool,
}

/// Writes the work in progress, checks that the mixin is not there yet, and
/// returns the state of the sandbox.
async fn prepare(sandbox: &Sandbox) -> Result<State> {
    sandbox.write_file(WORK, "half done\n").await?;
    let state = state(sandbox).await?;
    ensure!(!state.marker, "the mixin is there too early");
    Ok(state)
}

/// The identifier, kit count and marker of `sandbox`.
async fn state(sandbox: &Sandbox) -> Result<State> {
    // The daemon lists the kits of a sandbox in one of its labels: an
    // install in place leaves it, a swap writes it again.
    let info = sandbox.inspect().await?;
    let kits: Vec<String> = serde_json::from_str(
        info.labels
            .get(KITS_LABEL)
            .context("the sandbox lists no kits")?,
    )
    .context("the kit list is a JSON array")?;
    let marker = sandbox
        .exec(&ExecSpec::new(["test", "-e", MARKER]))
        .await?
        .success();
    Ok(State {
        id: info.id,
        kits: kits.len(),
        marker,
    })
}

/// `there` or `absent`.
fn presence(present: bool) -> &'static str {
    if present { "there" } else { "absent" }
}
