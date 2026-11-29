//! Commands in a shell sandbox: outputs and exit codes, users, working
//! directory and environment, per-command deadlines, standard input, an
//! execution followed by its identifier, and the agent of the kit run without
//! a terminal.
//!
//! A program that runs builds, tests or tools in a sandbox does this: it runs
//! a command, reads what it printed and how it ended, and tells a failure of
//! the command from a failure of the daemon. An interactive execution feeds a
//! command its input, and its identifier lets another task follow it.
//!
//! # What the example does
//!
//! 1. It connects to `sandboxd`, the daemon of Docker Sandboxes, through its
//!    Unix socket.
//! 2. It gets the `shell` kit, forged from its published image without the
//!    `sbx` CLI, then kept on disk for the next runs.
//! 3. It creates a sandbox from that kit.
//! 4. It keeps the sandbox running and runs commands to completion: a program
//!    and its arguments, a shell script as root with a working directory and
//!    a variable, a command that fails, a program that does not exist, and a
//!    command that outlives its own deadline.
//! 5. It runs interactive executions: one that reads its standard input, and
//!    one followed by its identifier until it ends.
//! 6. It opens a session with the agent of the kit, bash for `shell`, without
//!    a terminal, its standard output and error apart.
//! 7. It deletes the sandbox, also when a step fails or Ctrl-C is pressed.
//!
//! # Running it
//!
//! ```sh
//! just example shell-exec
//! ```

use std::time::Duration;

use anyhow::{Context, Result, anyhow};
use docker_sandbox::exec::{AgentSessionSpec, AttachSpec, ExecSpec};
use docker_sandbox::sandbox::Sandbox;
use docker_sandbox::{Client, Error};
use docker_sandbox_kit::{Agent, KitCache, KitForge};

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

/// How long the exit code of an interactive execution is awaited: once its
/// output has ended for `collect`, from the start of the wait for a control
/// handle.
const EXIT_TIMEOUT: Duration = Duration::from_secs(10);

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
    let name = format!("example-exec-{}", std::process::id());
    eprintln!("step 3: creating sandbox {name}");
    let created = package.create(&client, &name).await?;
    let sandbox = client.sandbox(created.name);

    // Steps 4 to 6: the work, until it ends or until Ctrl-C. Whatever
    // happens, the program goes on to step 7: a sandbox left behind would
    // stay on the daemon of the user.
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

/// Steps 4 to 6: keeps `sandbox` running while the commands run in it.
async fn work(sandbox: &Sandbox) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes: the guard holds one until the end of the function, and every
    // command below finds the sandbox running.
    let _running = sandbox.ensure_running().await?;
    commands(sandbox).await?;
    interactive(sandbox).await?;
    agent_without_terminal(sandbox).await
}

/// Step 4: runs commands to completion and reads how each one ended.
async fn commands(sandbox: &Sandbox) -> Result<()> {
    eprintln!("step 4: commands run to completion");

    // A program and its arguments, not interpreted by a shell: nothing in an
    // argument needs quoting. The command runs as the user of the kit.
    let whoami = sandbox.exec(&ExecSpec::new(["id", "-un"])).await?.check()?;
    println!("default user: {}", whoami.stdout.trim());

    // A shell script (`sh -c`), as root, in a working directory, with a
    // variable. The user, the directory and the variables apply to this
    // command only: the next one runs with the defaults of the kit again.
    let script = ExecSpec::shell("echo \"$GREETING from $(pwd) as $(id -un)\"")
        .with_user("0")
        .with_working_dir("/tmp")
        .with_env("GREETING", "hello");
    print!("{}", sandbox.exec(&script).await?.check()?.stdout);

    // A non-zero exit code is an output, not an error of the daemon: the
    // command ran. `check` turns it into `Error::CommandFailed`, which keeps
    // the outputs, for a program to which any failure is an error.
    let failing = sandbox
        .exec(&ExecSpec::shell("echo failing >&2; exit 3"))
        .await?;
    println!("exit code {}", failing.exit_code);
    if let Err(Error::CommandFailed(output)) = failing.check() {
        println!(
            "checked: code {}, stderr {:?}",
            output.exit_code,
            output.stderr.trim()
        );
    }

    // A missing program is not an error either: it exits with 127, as in a
    // shell, and its message is on the standard error.
    let missing = sandbox.exec(&ExecSpec::new(["no-such-program"])).await?;
    println!("missing program: exit code {}", missing.exit_code);

    // A command can have its own deadline, shorter than the one of the
    // client. The deadline is the client's alone: it stops waiting with
    // `Error::Timeout`, and the process keeps running in the sandbox until
    // it ends, here nine seconds later.
    let slow = ExecSpec::new(["sleep", "10"]).with_timeout(Duration::from_secs(1));
    match sandbox.exec(&slow).await {
        Err(error) if error.is_timeout() => println!("deadline: {error}"),
        other => println!("unexpected: {other:?}"),
    }
    Ok(())
}

/// Step 5: interactive executions, one fed on its standard input, one
/// followed by its identifier.
async fn interactive(sandbox: &Sandbox) -> Result<()> {
    eprintln!("step 5: interactive executions");

    // An interactive execution is a connection of its own, upgraded to a raw
    // stream: what the program writes reaches the standard input of the
    // command. `collect` writes the input, closes it, which ends `wc`, and
    // reads the whole output.
    let counted = sandbox
        .attach(&AttachSpec::new(["wc", "-l"]))
        .await?
        .collect("one\ntwo\nthree\n", EXIT_TIMEOUT)
        .await?;
    println!(
        "wc -l read {} lines",
        String::from_utf8_lossy(&counted.stdout).trim()
    );

    // An execution followed by its identifier, as a program that hands it
    // to another task, or polls it, does. The control handle reads the state
    // and the exit code through requests of its own, apart from the
    // connection, whose two halves are kept, unread, until the end.
    let session = sandbox
        .attach(&AttachSpec::shell("sleep 1; exit 3"))
        .await?;
    let id = session.id().to_owned();
    let (_input, _output, control) = session.split();
    let state = sandbox.exec_inspect(&id).await?;
    let short = &id[..12];
    println!("execution {short}: running {}", state.running);
    let code = control.wait(EXIT_TIMEOUT).await?;
    println!("execution {short}: ended with exit code {code}");

    // Once the daemon has reported its end, it forgets the execution: a
    // program that polls an identifier treats not found as the end, not as
    // a failure.
    match sandbox.exec_inspect(&id).await {
        Err(error) if error.is_not_found() => {
            println!("execution {short}: forgotten by the daemon once ended");
        }
        Err(error) => return Err(error.into()),
        Ok(state) => println!("execution {short}: still known, running {}", state.running),
    }
    Ok(())
}

/// Step 6: the agent of the kit, in a session without a terminal.
async fn agent_without_terminal(sandbox: &Sandbox) -> Result<()> {
    eprintln!("step 6: the agent of the kit without a terminal");

    // The daemon starts the agent the kit declares, bash for `shell`. Its
    // arguments start with `-`, so they follow the default command of the
    // kit instead of replacing it. Without a terminal, its standard output
    // and error come apart, as an unattended program needs them; with one,
    // they would be merged into a single raw stream.
    let spec = AgentSessionSpec::default()
        .without_tty()
        .with_args(["-c", "echo out; echo err >&2"]);
    let agent = sandbox
        .agent_session(&spec)
        .await?
        .collect("", EXIT_TIMEOUT)
        .await?;
    println!(
        "agent session without a terminal: stdout {:?}, stderr {:?}",
        String::from_utf8_lossy(&agent.stdout),
        String::from_utf8_lossy(&agent.stderr)
    );
    Ok(())
}
