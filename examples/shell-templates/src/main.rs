//! A shell sandbox saved as an image, a new sandbox created from that image
//! with what the first one held, and the image exported to a file and loaded
//! back, as `sbx template save`, `sbx create -t` and `sbx template load` do.
//!
//! A program that prepares an environment once (dependencies installed, a
//! project built, a cache warmed) and starts many sandboxes from it, on this
//! host or on others, keeps it as such a template: each sandbox starts from
//! the image, without doing the work again.
//!
//! The first sandbox gets a file, is stopped and saved (`Sandbox::save`); the
//! second starts from the saved image (`CreateRequest::with_template`, with
//! `PullPolicy::Never`: the image is on this host only), its request stored as
//! JSON and replayed (`CreateRequest::from_template`), and finds the file.
//! The image is then exported to `examples/target/templates/`, written as the
//! daemon streams it (`Images::export_stream`), removed, and loaded back from
//! the file (`Images::load_file`), the way a template moves to another host.
//!
//! # What the example does
//!
//! 1. It connects to `sandboxd`, the daemon of Docker Sandboxes, through its
//!    Unix socket.
//! 2. It gets the `shell` kit, forged from its published image without the
//!    `sbx` CLI, then kept on disk for the next runs.
//! 3. It creates a first sandbox, writes a file in it, stops it and saves it
//!    as an image, then deletes it.
//! 4. It stores a creation request from that image as JSON, replays it under
//!    another name, checks that the new sandbox holds the file, then deletes
//!    it.
//! 5. It exports the image to a file, chunk by chunk, removes it from the
//!    daemon, and loads it back from the file.
//! 6. It removes the image and the file, also when a step fails or Ctrl-C is
//!    pressed; each sandbox is deleted whatever happens too.
//!
//! # Running it
//!
//! ```sh
//! just example shell-templates
//! ```

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, ensure};
use docker_sandbox::Client;
use docker_sandbox::exec::ExecSpec;
use docker_sandbox::kit::KitPackage;
use docker_sandbox::sandbox::{CreateRequest, PullPolicy, Sandbox, SavedImage};
use docker_sandbox_kit::{Agent, KitCache, KitForge};
use tokio::io::AsyncWriteExt;

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

/// Directory of the exported images.
const EXPORTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/templates");

/// The file the first sandbox holds when it is saved.
const SAVED_FILE: &str = "/home/agent/saved.txt";

/// What that file says.
const SAVED_TEXT: &str = "written before the save\n";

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
    // keeps the package in `KITS` for the next runs, while it suits the
    // daemon.
    let package = KitCache::new()
        .with_dir(KITS)
        .package(&KitForge::agent(client.clone(), Agent::Shell))
        .await
        .context("forging the shell kit")?;
    eprintln!("step 2: the shell kit is ready");

    // The image and its file are named after this run, so that two runs
    // never meet.
    let tag = format!("example-snapshot-{}:v1", std::process::id());
    let archive =
        PathBuf::from(EXPORTS).join(format!("example-snapshot-{}.tar", std::process::id()));

    // Steps 3 to 5. Whatever happens, the program goes on to step 6: the
    // image would stay on the daemon of the user otherwise.
    let outcome = templates(&client, &package, &tag, &archive).await;

    // Step 6: the image and its file go, whatever happened. The image is
    // only there when a step got as far as saving it.
    eprintln!("step 6: removing the image and its file");
    let images = client.images();
    if images.exists(&tag).await? {
        images.remove(&tag).await?;
        println!("removed the image {tag}");
    }
    let _ = std::fs::remove_file(&archive);
    outcome
}

/// Steps 3 to 5: saves a sandbox as `tag`, creates another from it, then
/// exports the image to `archive` and loads it back.
async fn templates(client: &Client, package: &KitPackage, tag: &str, archive: &Path) -> Result<()> {
    save_template(client, package, tag).await?;
    create_from_template(client, package, tag).await?;
    // Step 5, until it ends or until Ctrl-C: the program then goes on to
    // step 6, which removes what this step left.
    tokio::select! {
        outcome = move_image(client, tag, archive) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    }
}

/// Step 3: creates a sandbox from `package`, saves it as the image `tag`,
/// then deletes it, also when the save fails or Ctrl-C is pressed.
async fn save_template(client: &Client, package: &KitPackage, tag: &str) -> Result<()> {
    let name = format!("example-template-source-{}", std::process::id());
    eprintln!("step 3: creating sandbox {name}");
    let created = package.create(client, &name).await?;
    if !created.withheld.is_empty() {
        // The kit declares these credentials, and no bindings file authorizes
        // them: the daemon gives the sandbox none of their values.
        eprintln!(
            "the daemon withholds the credentials the kit declares: {}",
            created.withheld.join(", ")
        );
    }
    let sandbox = client.sandbox(created.name);

    // The save, until it ends or until Ctrl-C; the sandbox is deleted in
    // every case. The image outlives it: it belongs to the daemon, not to
    // the sandbox.
    let outcome = tokio::select! {
        outcome = save(&sandbox, tag) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };
    eprintln!("deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    let saved = outcome?;
    deleted?;
    println!("saved {name} as {} ({})", saved.tag, saved.image_id);
    Ok(())
}

/// Step 3: writes a file in `sandbox`, stops it and saves it as the image
/// `tag`.
async fn save(sandbox: &Sandbox, tag: &str) -> Result<SavedImage> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes; the guard holds one while the file is written.
    let running = sandbox.ensure_running().await?;
    sandbox.write_file(SAVED_FILE, SAVED_TEXT).await?;
    // The sandbox is stopped before it is saved, as the audit of `sbx
    // template save` does: its session closes first, so that nothing holds
    // it running, then the stop waits for the container to end.
    drop(running);
    sandbox.stop().await?;
    // The daemon commits the container to an image tagged `tag`, which
    // holds the changes made inside it.
    Ok(sandbox.save(tag).await?)
}

/// Step 4: creates a sandbox from the image `tag`, through a creation
/// request stored as JSON, checks that it holds the file of the first one,
/// then deletes it, also on a failure or Ctrl-C.
async fn create_from_template(client: &Client, package: &KitPackage, tag: &str) -> Result<()> {
    // A creation request is plain data: an application can store it, as JSON
    // in its database for instance, and replay it under another name. The
    // request of the package names its kit; the template replaces the image
    // the sandbox starts from, and `PullPolicy::Never` keeps the daemon from
    // looking for it in a registry: it is on this host only.
    let stored = serde_json::to_value(
        package
            .request("{{name}}")?
            .with_template(tag)
            .with_pull_policy(PullPolicy::Never),
    )?;
    let name = format!("example-template-copy-{}", std::process::id());
    let request = CreateRequest::from_template(stored, &name)?;
    eprintln!("step 4: creating sandbox {name} from the image {tag}");
    let created = package.create_with(client, &request).await?;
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
        outcome = check_saved_file(&sandbox) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };
    eprintln!("deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Step 4: checks that `sandbox` holds the file written before the save.
async fn check_saved_file(sandbox: &Sandbox) -> Result<()> {
    let _running = sandbox.ensure_running().await?;
    let text = sandbox
        .exec(&ExecSpec::new(["cat", SAVED_FILE]))
        .await?
        .check()?
        .stdout;
    ensure!(text == SAVED_TEXT, "the new sandbox holds {text:?}");
    println!(
        "{} starts from the image and holds {SAVED_FILE}",
        sandbox.name()
    );
    Ok(())
}

/// Step 5: exports the image `tag` to `archive`, removes it from the daemon,
/// and loads it back from the file.
async fn move_image(client: &Client, tag: &str, archive: &Path) -> Result<()> {
    // The way a template moves to another host: a file, loaded there. The
    // archive is written as the daemon sends it, never held whole in memory.
    let images = client.images();
    std::fs::create_dir_all(EXPORTS)?;
    let mut file = tokio::fs::File::create(archive)
        .await
        .with_context(|| format!("creating {}", archive.display()))?;
    let mut export = images.export_stream(tag).await?;
    let mut size = 0;
    while let Some(chunk) = export.next().await {
        let chunk = chunk?;
        size += chunk.len();
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    eprintln!("step 5: the image exported to {}", archive.display());
    println!(
        "exported to a file of {} MiB, chunk by chunk",
        size / (1 << 20)
    );
    images.remove(tag).await?;
    ensure!(!images.exists(tag).await?, "the image is still there");
    println!("image removed from the daemon");
    // The archive names its tag: the image comes back under the same one.
    images.load_file(archive).await?;
    ensure!(images.exists(tag).await?, "the image did not come back");
    println!("loaded back from the file: {tag} is there again");
    Ok(())
}
