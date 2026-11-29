//! The images the daemon holds, as a program manages them: the list, the
//! details of one, a pull followed as it happens, the same pull waited for,
//! and what an unknown image gives.
//!
//! A program that creates sandboxes pulls the images of their kits ahead of
//! time, so that the first creation does not wait for them, shows the
//! progress of the pull, and reads what an image declares: its agent, its
//! user, its entrypoint. The image pulled here is the one of the `shell` kit,
//! `docker.io/sbx/shell`, as `sbx` pulls it. Saving a sandbox as an image,
//! exporting and loading it are in `shell-templates`.
//!
//! # What the example does
//!
//! 1. It connects to `sandboxd`, the daemon of Docker Sandboxes, through its
//!    Unix socket.
//! 2. It lists the images the daemon holds, the largest first.
//! 3. It notes whether the `latest` tag of the image of the `shell` kit is
//!    already held.
//! 4. It pulls that image while following its progress, then pulls it again,
//!    waiting for the outcome only.
//! 5. It reads the details of the image, then shows what an image that does
//!    not exist gives: no such image, an export not found, default local
//!    metadata.
//! 6. When the tag was not held before, it removes it, so that the daemon
//!    holds what it held, also when a step fails or Ctrl-C is pressed.
//!
//! # Running it
//!
//! ```sh
//! just example images
//! ```

use anyhow::{Context, Result, anyhow, bail, ensure};
use docker_sandbox::Client;
use docker_sandbox::image::{ImageSummary, Images};

/// The image pulled by the example, as `sbx` pulls the `shell` kit.
const KIT_IMAGE: &str = "docker.io/sbx/shell:latest";

/// An image that does not exist.
const UNKNOWN: &str = "example-no-such-image:latest";

/// Images listed, out of all the daemon holds.
const LISTED: usize = 5;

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
    // The handle of the images of the daemon, which owns a clone of the
    // client.
    let images = client.images();

    // Step 2: the images the daemon holds.
    list(&images).await?;

    // Step 3: the state to come back to. The images of the daemon are shared
    // by every sandbox of the user: a tag this program adds, it removes.
    let had = images.exists(KIT_IMAGE).await?;
    println!(
        "{KIT_IMAGE}: {}",
        if had { "already held" } else { "not held yet" }
    );

    // Steps 4 and 5, until they end or until Ctrl-C. Whatever happens, the
    // program goes on to step 6.
    let outcome = tokio::select! {
        outcome = pull_and_inspect(&images) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 6: leave the daemon as it was. The reference the example added
    // goes; an image held before the run stays as it was.
    if !had && images.exists(KIT_IMAGE).await? {
        images.remove(KIT_IMAGE).await?;
        println!("removed the {KIT_IMAGE} tag the example added");
    }
    outcome
}

/// Step 2: lists the images of the daemon, the largest first.
async fn list(images: &Images) -> Result<()> {
    let mut all: Vec<ImageSummary> = images.list().await?;
    all.sort_by_key(|image| std::cmp::Reverse(image.size.unwrap_or_default()));
    let total: u64 = all.iter().filter_map(|image| image.size).sum();
    println!("{} images, {} MiB in all", all.len(), total / (1 << 20));
    // An image that belongs to a kit names the agent of that kit, when the
    // daemon knows it.
    for image in all.iter().take(LISTED) {
        println!(
            "  {:<70} {:>6} MiB{}",
            image.reference(),
            image.size.unwrap_or_default() / (1 << 20),
            image
                .agent
                .as_deref()
                .map(|agent| format!(", agent {agent}"))
                .unwrap_or_default()
        );
    }
    eprintln!("step 2: the images listed");
    Ok(())
}

/// Steps 4 and 5: pulls the kit image while following its progress, pulls it
/// again waiting for the outcome, then reads its details and those of an
/// unknown image.
async fn pull_and_inspect(images: &Images) -> Result<()> {
    // Step 4: the pull, followed. The daemon streams the progress as the
    // registry answers, one line per event. A pull it refuses outright fails
    // here; a failure once the stream has started comes as a line of the
    // stream, so each line is read for an error.
    let mut progress = images.pull_stream(KIT_IMAGE).await?;
    let (mut lines, mut last) = (0, String::new());
    while let Some(line) = progress.next().await {
        let line = line?;
        if let Some(error) = line.error {
            bail!("pull failed: {error}");
        }
        lines += 1;
        // Layers report the same status many times: print each change once.
        let status = line.status.unwrap_or_default();
        if status != last {
            println!("  pull: {status}");
            last = status;
        }
    }
    println!("pulled {KIT_IMAGE}: {lines} progress lines");
    // The same pull, waited for: what a program that needs the image and
    // not the progress calls. The layers are held now, so nothing is
    // downloaded.
    images.pull(KIT_IMAGE).await?;
    println!("pulled again, waiting for the outcome: nothing to download");
    eprintln!("step 4: {KIT_IMAGE} pulled");

    // Step 5: what the image declares, and the metadata the daemon keeps of
    // it: whether it is a snapshot saved locally, as `shell-templates` saves
    // a sandbox, rather than an image of a registry.
    let inspect = images.inspect(KIT_IMAGE).await?;
    let metadata = images.local_metadata(KIT_IMAGE).await?;
    println!(
        "{KIT_IMAGE}: id {}, agent {}, user {}, entrypoint {:?}, a local snapshot: {}",
        inspect.id,
        inspect.agent.as_deref().unwrap_or("none"),
        inspect.user.as_deref().unwrap_or("default"),
        inspect.entrypoint,
        metadata.local_snapshot
    );

    // An unknown image: `exists` answers false rather than failing, an
    // export fails with a not-found error the program can tell apart, and
    // the local metadata are the defaults, without an error.
    ensure!(!images.exists(UNKNOWN).await?, "{UNKNOWN} exists");
    let error = images
        .export(UNKNOWN)
        .await
        .err()
        .context("an unknown image was exported")?;
    ensure!(error.is_not_found(), "unexpected error: {error}");
    let metadata = images.local_metadata(UNKNOWN).await?;
    println!(
        "{UNKNOWN}: does not exist, its export is not found, its local metadata the defaults (a local snapshot: {})",
        metadata.local_snapshot
    );
    eprintln!("step 5: the image read, and an unknown one");
    Ok(())
}
