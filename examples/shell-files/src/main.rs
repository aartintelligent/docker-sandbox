//! Files in and out of a shell sandbox: a configuration file, an executable
//! script, whole directories in both directions, and tar archives as they
//! are, for a program that stores or streams them itself.
//!
//! A program that hands work to a sandbox does this: it copies in the
//! project and the settings the work needs, runs it, and copies the results
//! back to the host. The daemon moves files as tar archives, through the
//! socket alone: nothing of the host is mounted into the sandbox.
//!
//! # What the example does
//!
//! 1. It connects to `sandboxd`, the daemon of Docker Sandboxes, through its
//!    Unix socket.
//! 2. It gets the `shell` kit, forged from its published image without the
//!    `sbx` CLI, then kept on disk for the next runs.
//! 3. It creates a sandbox from that kit.
//! 4. It writes a small project in a temporary directory of the host.
//! 5. It writes a configuration file into the sandbox and reads it back, then
//!    an executable script.
//! 6. It copies the project into the sandbox, runs the script on it, and
//!    copies the project back to the host, the result of the script included.
//! 7. It reads the same directory as a tar archive, kept as bytes, and
//!    extracts it again elsewhere in the sandbox.
//! 8. It deletes the sandbox and the temporary directory, also when a step
//!    fails or Ctrl-C is pressed.
//!
//! # Running it
//!
//! ```sh
//! just example shell-files
//! ```

use std::path::Path;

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
    let name = format!("example-files-{}", std::process::id());
    eprintln!("step 3: creating sandbox {name}");
    let created = package.create(&client, &name).await?;
    let sandbox = client.sandbox(created.name);

    // Steps 4 to 7: the work, until it ends or until Ctrl-C. The temporary
    // directory of the host is named here, so that step 8 removes it
    // whatever happens.
    let host = std::env::temp_dir().join(format!("example-files-{}", std::process::id()));
    let outcome = tokio::select! {
        outcome = work(&sandbox, &host) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 8: the deletion of the sandbox, stopped first if it runs, then of
    // the temporary directory. The error of the work comes first, then the
    // one of the deletion.
    eprintln!("step 8: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    let _ = std::fs::remove_dir_all(&host);
    outcome?;
    deleted?;
    Ok(())
}

/// Steps 4 to 7: keeps `sandbox` running while files go in and out, the
/// host side under `host`.
async fn work(sandbox: &Sandbox, host: &Path) -> Result<()> {
    // Step 4: a small project on the host, copied into the sandbox at step 6.
    let project = host.join("project");
    std::fs::create_dir_all(project.join("src")).context("creating the host project")?;
    std::fs::write(project.join("src/data.txt"), "1\n2\n3\n")?;
    eprintln!("step 4: project written in {}", project.display());

    // The daemon refuses file transfers into a stopped sandbox, and stops a
    // sandbox about 30 seconds after its last session closes: the guard
    // holds one until the end of the function.
    let _running = sandbox.ensure_running().await?;
    single_files(sandbox).await?;
    directories(sandbox, host, &project).await?;
    archives(sandbox).await
}

/// Step 5: a configuration file written and read back, then an executable
/// script.
async fn single_files(sandbox: &Sandbox) -> Result<()> {
    eprintln!("step 5: single files");

    // A single file, mode `0644`, into a directory that exists: the daemon
    // extracts an archive into a directory, and does not create it. An
    // existing file is replaced.
    sandbox
        .write_file("/tmp/settings.toml", "level = \"debug\"\n")
        .await?;
    let settings = sandbox.read_file("/tmp/settings.toml").await?;
    print!("settings.toml: {}", String::from_utf8_lossy(&settings));

    // A script needs its mode: written with `0o755`, it runs as a program,
    // without `sh` in front of it.
    sandbox
        .write_file_with_mode(
            "/tmp/sum.sh",
            "#!/bin/sh\nawk '{ s += $1 } END { print s }' \"$1\" > /tmp/project/result.txt\n",
            0o755,
        )
        .await?;
    Ok(())
}

/// Step 6: `project` copied into the sandbox, worked on, and copied back
/// under `host`.
async fn directories(sandbox: &Sandbox, host: &Path, project: &Path) -> Result<()> {
    eprintln!("step 6: directories in both directions");

    // The host directory lands under its own name in the directory of the
    // sandbox: `/tmp/project`. The library packs it as a tar archive, which
    // the daemon extracts there; symbolic links are copied as links.
    sandbox.upload_dir(project, "/tmp").await?;
    sandbox
        .exec(&ExecSpec::new(["/tmp/sum.sh", "/tmp/project/src/data.txt"]))
        .await?
        .check()?;

    // And comes back, results included, under `back/project`: the host
    // directory is created when missing, and an entry that would land
    // outside of it is skipped.
    sandbox
        .download_dir("/tmp/project", host.join("back"))
        .await?;
    let result = std::fs::read_to_string(host.join("back/project/result.txt"))?;
    println!("sum computed in the sandbox: {}", result.trim());
    Ok(())
}

/// Step 7: the project as a tar archive, kept as bytes, then extracted again
/// elsewhere in the sandbox.
async fn archives(sandbox: &Sandbox) -> Result<()> {
    eprintln!("step 7: tar archives as they are");

    // The archive the daemon sends, untouched: a program that stores the
    // results, or streams them on, needs no copy on the disk of the host.
    // Its entries are named after the last component of the path.
    let archive = sandbox.download_archive("/tmp/project").await?;

    // An archive is extracted into a directory that exists: the daemon
    // answers a missing one with a server error.
    sandbox
        .exec(&ExecSpec::new(["mkdir", "-p", "/tmp/copy"]))
        .await?
        .check()?;
    sandbox.upload_archive("/tmp/copy", archive.clone()).await?;
    let copied = sandbox
        .exec(&ExecSpec::new(["cat", "/tmp/copy/project/result.txt"]))
        .await?
        .check()?;
    println!(
        "archive of {} bytes extracted again: result.txt reads {}",
        archive.len(),
        copied.stdout.trim()
    );
    Ok(())
}
