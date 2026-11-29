//! SSH into a shell sandbox through the socket: the tunnel of the library
//! (`Sandbox::ssh_tunnel`), relayed to the SSH client of the system.
//!
//! A program that gives its users a remote shell, an editor session or file
//! transfers into a sandbox (an IDE, a web terminal, `scp` and `rsync`)
//! relays this tunnel the same way, without publishing a port.
//!
//! The daemon exposes SSH as an API: `POST /sandbox/{name}/ssh` turns the
//! connection into a tunnel to the SSH server of the sandbox, which greets
//! with `SSH-2.0-Go`. No network port is published and no client key is
//! needed: the socket is the boundary, and the server accepts the `none`
//! method for any user, `root` included. A program that relays this tunnel
//! further must therefore guard it as it guards the socket.
//!
//! `sbx setup ssh` writes a `ProxyCommand` running `sbx ssh proxy` into the
//! SSH configuration of the user. This example writes nothing there: it runs
//! `ssh` with `-F /dev/null`, a temporary `known_hosts`, no key and no agent,
//! and a `ProxyCommand` that runs the example binary again as
//! `ssh-proxy <sandbox>`, which relays standard input and output to the
//! tunnel.
//!
//! # What the example does
//!
//! 1. When `ssh` starts this binary as its `ProxyCommand`, it relays its
//!    standard input and output to the SSH tunnel of the sandbox, and does
//!    nothing else.
//! 2. It connects to `sandboxd`, the daemon of Docker Sandboxes, through its
//!    Unix socket.
//! 3. It gets the `shell` kit, forged from its published image without the
//!    `sbx` CLI, then kept on disk for the next runs.
//! 4. It creates a sandbox from that kit.
//! 5. It starts the sandbox, opens an SSH tunnel through the socket, and
//!    reads the greeting of the SSH server.
//! 6. It runs `id -un; pwd` as `agent`, then as `root`, with the SSH client
//!    of the system, through the relay of step 1.
//! 7. It deletes the sandbox, also when a step fails or Ctrl-C is pressed.
//!
//! # Running it
//!
//! ```sh
//! just example shell-ssh
//! ```
//!
//! It needs an SSH client (`ssh`) on the host.

use std::path::Path;

use anyhow::{Context, Result, anyhow, bail, ensure};
use docker_sandbox::Client;
use docker_sandbox::sandbox::Sandbox;
use docker_sandbox_kit::{Agent, KitCache, KitForge};
use tokio::io::{AsyncBufReadExt, BufReader};

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

/// First argument with which `ssh` runs the example binary as its proxy.
const RELAY: &str = "ssh-proxy";

#[tokio::main]
async fn main() -> Result<()> {
    // Step 1: the relay. `ssh` runs this binary again as its `ProxyCommand`,
    // with `ssh-proxy <sandbox>` (step 6): then the program relays its
    // standard input and output to the tunnel of that sandbox, and stops
    // there.
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let [command, name] = args.as_slice()
        && command == RELAY
    {
        return relay(name).await;
    }

    // Step 2: the client. It finds the socket of the daemon of the current
    // user and checks that the daemon speaks a supported API version.
    let client = Client::connect()
        .await
        .context("cannot reach sandboxd: is Docker Sandboxes (sbx) installed and running?")?;
    let health = client.health();
    eprintln!(
        "step 2: connected to sandboxd {} (API {})",
        health.version, health.api_version
    );

    // Step 3: the kit. The daemon cannot resolve a kit by its name: it
    // creates a sandbox from a kit package. `KitForge` rebuilds the `shell`
    // kit from its published image, through the socket alone; the `KitCache`
    // keeps the package in `KITS` for the next runs, while it suits the
    // daemon.
    let package = KitCache::new()
        .with_dir(KITS)
        .package(&KitForge::agent(client.clone(), Agent::Shell))
        .await
        .context("forging the shell kit")?;
    eprintln!("step 3: the shell kit is ready");

    // Step 4: the sandbox. Its name is unique to this run, so that two runs
    // never meet.
    let name = format!("example-ssh-{}", std::process::id());
    eprintln!("step 4: creating sandbox {name}");
    let created = package.create(&client, &name).await?;
    if !created.withheld.is_empty() {
        // The kit declares these credentials, and no bindings file authorizes
        // them: the daemon gives the sandbox none of their values.
        eprintln!(
            "the daemon withholds the credentials the kit declares: {}",
            created.withheld.join(", ")
        );
    }
    let sandbox = client.sandbox(created.name);

    // Steps 5 and 6, until they end or until Ctrl-C. Whatever happens, the
    // program goes on to step 7: a sandbox left behind would stay on the
    // daemon of the user.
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
    Ok(())
}

/// Step 1: relays standard input and output to the SSH tunnel of the sandbox
/// `name`: the `ProxyCommand` side of `ssh`.
async fn relay(name: &str) -> Result<()> {
    // A process of its own, started by `ssh`: it connects to the daemon
    // again, and only knows the sandbox by its name.
    let client = Client::connect()
        .await
        .context("cannot reach sandboxd: is Docker Sandboxes (sbx) installed and running?")?;
    let mut tunnel = client.sandbox(name).ssh_tunnel().await?;
    let mut local = tokio::io::join(tokio::io::stdin(), tokio::io::stdout());
    // The connection ends when either side closes it.
    let _ = tokio::io::copy_bidirectional(&mut tunnel, &mut local).await;
    Ok(())
}

/// Steps 5 and 6: starts `sandbox`, reads the greeting of its SSH server
/// through a tunnel, then runs a command in it as two users with the SSH
/// client of the system.
async fn work(sandbox: &Sandbox) -> Result<()> {
    // Step 5: the daemon stops a sandbox about 30 seconds after its last
    // session closes; the guard holds one until the end of the function.
    let _running = sandbox.ensure_running().await?;
    // `ssh_tunnel` turns a request of the socket into a raw connection to
    // the SSH server of the sandbox, which speaks first: its greeting names
    // the protocol and the server.
    let mut banner = String::new();
    BufReader::new(sandbox.ssh_tunnel().await?)
        .read_line(&mut banner)
        .await?;
    ensure!(
        banner.starts_with("SSH-2.0-"),
        "not an SSH server: {banner:?}"
    );
    eprintln!("step 5: the tunnel reaches the SSH server of the sandbox");
    println!("the tunnel reaches an SSH server: {}", banner.trim_end());

    // Step 6: a directory of this run holds the `known_hosts` file of `ssh`,
    // removed whatever happens.
    let scratch = std::env::temp_dir().join(format!("example-ssh-{}", std::process::id()));
    std::fs::create_dir_all(&scratch)?;
    let outcome = async {
        // The server accepts any user without a key: `root` as well as the
        // `agent` user the shell kit runs as.
        for user in ["agent", "root"] {
            let answer = ssh(&scratch, sandbox.name(), user, "id -un; pwd").await?;
            println!(
                "ssh {user}@{}: {}",
                sandbox.name(),
                answer.lines().collect::<Vec<_>>().join(", ")
            );
        }
        eprintln!("step 6: ssh ran as agent and as root, through the relay");
        anyhow::Ok(())
    }
    .await;
    let _ = std::fs::remove_dir_all(&scratch);
    outcome
}

/// Step 6: runs `command` as `user` in the sandbox `name` with the SSH client
/// of the system, through the relay of step 1, with no configuration, key or
/// agent of the user, and returns its standard output. `scratch` holds the
/// `known_hosts` file of the run.
async fn ssh(scratch: &Path, name: &str, user: &str, command: &str) -> Result<String> {
    // `ssh` runs the `ProxyCommand` through a shell: the path of this binary
    // is quoted, and the host name of the command line only names the
    // sandbox, which the relay finds by its name.
    let exe = std::env::current_exe().context("finding the example binary")?;
    let output = tokio::process::Command::new("ssh")
        // No configuration file of the user or of the system.
        .args(["-F", "/dev/null"])
        .arg("-o")
        .arg(format!("ProxyCommand='{}' {RELAY} {name}", exe.display()))
        .arg("-o")
        .arg(format!(
            "UserKnownHostsFile={}",
            scratch.join("known_hosts").display()
        ))
        .args(["-o", "GlobalKnownHostsFile=/dev/null"])
        // The host key is new at each run: accept it, and keep it for this
        // run only.
        .args(["-o", "StrictHostKeyChecking=accept-new"])
        // Never a prompt, and neither the agent nor the keys of the user:
        // the server lets the `none` method in.
        .args(["-o", "BatchMode=yes", "-o", "IdentityAgent=none"])
        .args(["-o", "IdentitiesOnly=yes", "-o", "IdentityFile=/dev/null"])
        .args(["-o", "ConnectTimeout=20", "-o", "LogLevel=ERROR"])
        .arg(format!("{user}@{name}"))
        .arg(command)
        .stdin(std::process::Stdio::null())
        .output()
        .await
        .context("running ssh: is an SSH client installed?")?;
    if !output.status.success() {
        bail!(
            "ssh {user}@{name}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8(output.stdout)?)
}
