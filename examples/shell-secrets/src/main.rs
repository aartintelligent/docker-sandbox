//! Secrets given to a shell sandbox through the socket, and what the proxy of
//! the sandbox does with them, checked from inside with a public echo service.
//!
//! A program that lets the code it runs call an API (a token of one of its
//! users, a key of its own) gives the sandbox a secret this way: the sandbox
//! holds a placeholder, and its proxy writes the value into the requests to
//! the hosts the secret names. The code inside never sees the value, and
//! cannot send it anywhere else.
//!
//! The example pushes two custom secrets with dummy values, one for the echo
//! service and one for another host, then sends requests from the sandbox to
//! the echo service with a placeholder in the `Authorization` header. The
//! service answers with the headers it received: the proxy writes the value of
//! the echo secret in place of its placeholder, and leaves the placeholder of
//! the other one as it is, since the request does not go to its host. Then
//! come the credentials of services that `sbx` knows (`github`, `openai`, …),
//! as `sbx secret set <service> --sandbox` gives them: the daemon records
//! where each comes from, and the sandbox keeps the fixed placeholders it was
//! created with (`GH_TOKEN` for GitHub), never a value.
//!
//! # What the example does
//!
//! 1. It connects to `sandboxd`, the daemon of Docker Sandboxes, through its
//!    Unix socket.
//! 2. It gets the `shell` kit, forged from its published image without the
//!    `sbx` CLI, then kept on disk for the next runs.
//! 3. It creates a sandbox from that kit.
//! 4. It starts the sandbox, and copies into it the `sandbox-tools` program,
//!    whose `get` command sends HTTP requests through the proxy.
//! 5. It pushes two custom secrets with dummy values, and checks what the
//!    echo service receives in place of each placeholder.
//! 6. It checks that the sandbox holds neither value: not in its environment,
//!    not in its files.
//! 7. It checks how long the secrets last: through a restart, through an
//!    update without custom secrets, and until an empty list removes them.
//! 8. It gives the sandbox credentials of services `sbx` knows, then takes
//!    them back, checking what the daemon records and what the sandbox holds.
//! 9. It deletes the sandbox, also when a step fails or Ctrl-C is pressed.
//!
//! # Credentials
//!
//! Every value is a dummy, and everything goes through the socket: no `sbx
//! secret` command, nothing stored by the CLI, no stored secret of the user
//! read or changed. The secrets go with the sandbox. Only the dummy values
//! leave the machine, to `postman-echo.com` over plain HTTP.
//!
//! Each update gets the answer of the daemon (`CredentialsOutcome`), which
//! names the credentials it withholds: those a kit declares and no bindings
//! file authorizes; the shell kit declares none. A program that holds its
//! secrets as `secrecy::SecretString` hands them to the library as they are,
//! the second secret shows it.
//!
//! # Running it
//!
//! ```sh
//! just example shell-secrets
//! ```
//!
//! The requests are sent by the `get` command of
//! [`sandbox-tools`](../../sandbox-tools/src/main.rs), built for the sandbox
//! (it needs the target: `rustup target add <arch>-unknown-linux-musl`).

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use docker_sandbox::Client;
use docker_sandbox::exec::ExecSpec;
use docker_sandbox::sandbox::{
    CredentialSource, CredentialsUpdate, CustomSecret, Sandbox, Secret, ServiceCredential,
    SessionGuard,
};
use docker_sandbox_kit::{Agent, KitCache, KitForge};
use example_common::program;
use secrecy::SecretString;

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

/// Public service answering with the headers it received.
const ECHO_HOST: &str = "postman-echo.com";

/// Host of the second secret, which the requests of the example never reach.
const OTHER_HOST: &str = "api.example.com";

/// Dummy value of the secret of the echo service.
const ECHO_VALUE: &str = "example-dummy-value-not-a-secret";

/// Environment variable the echo secret names for its placeholder.
const ECHO_ENV: &str = "EXAMPLE_ECHO_KEY";

/// Dummy value of the secret of the other host.
const OTHER_VALUE: &str = "example-other-dummy-value";

/// Dummy value of the GitHub credential.
const GITHUB_VALUE: &str = "example-github-dummy-value";

/// Dummy value of the `OpenAI` credential.
const OPENAI_VALUE: &str = "example-openai-dummy-value";

/// Source recorded for the `OpenAI` credential: an environment variable, as
/// the CLI declares the credentials it stores.
const OPENAI_SOURCE: &str = "EXAMPLE_OPENAI_SOURCE";

/// File the search of the values must find, to show that it reads files.
const CANARY: &str = "/tmp/example-search-canary";

/// How long the search of the values through the files may take.
const SEARCH_TIMEOUT: Duration = Duration::from_secs(120);

/// What the echo service received in place of a placeholder.
#[derive(Debug, PartialEq, Eq)]
enum Received {
    /// The value of the echo secret.
    EchoValue,
    /// The value of the other secret.
    OtherValue,
    /// The placeholder, unchanged.
    Placeholder,
    /// Anything else, or no header at all.
    Other(Option<String>),
}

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

    // Step 3: the sandbox. Its name is unique to this run, so that two runs
    // never meet.
    let name = format!("example-secrets-{}", std::process::id());
    eprintln!("step 3: creating sandbox {name}");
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

    // Steps 4 to 8, until they end or until Ctrl-C. Whatever happens, the
    // program goes on to step 9: a sandbox left behind would stay on the
    // daemon of the user, with its secrets.
    let outcome = tokio::select! {
        outcome = work(&sandbox) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 9: the deletion. The secrets the daemon held for the sandbox go
    // with it: nothing was stored anywhere else.
    eprintln!("step 9: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Steps 4 to 8: starts `sandbox`, gives it secrets and service credentials,
/// and checks what reaches the echo service and what the sandbox holds.
async fn work(sandbox: &Sandbox) -> Result<()> {
    // Step 4: the daemon stops a sandbox about 30 seconds after its last
    // session closes; the guard holds one until step 7 restarts the sandbox.
    let running = sandbox.ensure_running().await?;
    // A sandbox runs Linux, whatever the host: `install_tools` builds
    // `sandbox-tools` as a static binary for the architecture of the sandbox
    // and copies it to `program::TOOLS`.
    program::install_tools(sandbox).await?;
    eprintln!("step 4: {} runs, with sandbox-tools", sandbox.name());

    // The placeholders are what the sandbox sees; the values only travel
    // over the socket, to the daemon. Both are unique to this run.
    let echo = format!("sbx-cs-echo{}", std::process::id());
    let other = format!("sbx-cs-other{}", std::process::id());

    push_custom_secrets(sandbox, &echo, &other).await?;
    check_nothing_held(sandbox).await?;
    let running = lifetime(sandbox, running, &echo).await?;
    services(sandbox).await?;
    drop(running);
    Ok(())
}

/// Step 5: pushes the two custom secrets, under the placeholders `echo` and
/// `other`, and checks what the echo service receives in place of each.
async fn push_custom_secrets(sandbox: &Sandbox, echo: &str, other: &str) -> Result<()> {
    // A value a program logs by mistake shows redacted; reading it takes an
    // explicit `expose_secret`.
    let value = Secret::new(ECHO_VALUE);
    println!(
        "the value of the echo secret, as a log prints it: {value:?} ({} characters)",
        value.expose_secret().len()
    );
    // A secret the program holds as a `SecretString` is handed over as it
    // is: nothing exposes its value on the way.
    let held = SecretString::from(OTHER_VALUE);

    // A custom secret is the hosts its value goes to, the placeholder the
    // sandbox sees, and the value. The proxy of the sandbox writes the value
    // in place of the placeholder in the requests to those hosts only.
    // `with_env_name` records a variable for the placeholder too, which step
    // 6 shows the daemon does not set.
    let secrets = CredentialsUpdate::default()
        .with_custom_secret(
            CustomSecret::new([ECHO_HOST], echo, value.clone()).with_env_name(ECHO_ENV),
        )
        .with_custom_secret(CustomSecret::new([OTHER_HOST], other, held));
    // The update goes to the daemon over the socket, which hands the values
    // to the proxy of this sandbox. Its answer names the credentials it
    // withholds.
    let outcome = sandbox.push_credentials(&secrets).await?;
    eprintln!("step 5: two custom secrets pushed, for {ECHO_HOST} and {OTHER_HOST}");
    println!("pushed two custom secrets with dummy values, for {ECHO_HOST} and {OTHER_HOST}");
    ensure!(
        outcome.withheld.is_empty(),
        "the daemon withholds {:?}",
        outcome.withheld
    );
    println!(
        "the daemon answers {:?} and withholds nothing: the shell kit declares no credential",
        outcome.message.as_deref().unwrap_or("nothing")
    );

    // The same header, with one placeholder or the other: only the
    // placeholder of a secret of `ECHO_HOST` is replaced.
    expect(sandbox, echo, Received::EchoValue).await?;
    println!("{ECHO_HOST} received the value of its secret in place of the placeholder");
    expect(sandbox, other, Received::Placeholder).await?;
    println!("it received the placeholder of the {OTHER_HOST} secret unchanged");
    Ok(())
}

/// Step 6: checks that `sandbox` holds neither value, in its environment or
/// in its files, and has no variable for the echo placeholder either.
async fn check_nothing_held(sandbox: &Sandbox) -> Result<()> {
    let environment = sandbox.exec(&ExecSpec::new(["env"])).await?.check()?.stdout;
    // The search runs as root, so that no file escapes it, and must find a
    // file written for it: an empty answer then means that no file holds a
    // value, not that none was read.
    let canary = format!("example-search-canary-{}", std::process::id());
    sandbox.write_file(CANARY, format!("{canary}\n")).await?;
    // `grep` exits with a non-zero code when a file cannot be read: its
    // output is read as it is, without `check`.
    let files = sandbox
        .exec(
            &ExecSpec::new([
                "grep",
                "-rlsF",
                "--exclude-dir=proc",
                "--exclude-dir=sys",
                "--exclude-dir=dev",
                "-e",
                ECHO_VALUE,
                "-e",
                OTHER_VALUE,
                "-e",
                &canary,
                "/",
            ])
            .with_user("root")
            .with_timeout(SEARCH_TIMEOUT),
        )
        .await?;
    let found: Vec<&str> = files.stdout.lines().collect();
    ensure!(
        ![ECHO_VALUE, OTHER_VALUE]
            .iter()
            .any(|value| environment.contains(value)),
        "a value is in the environment of the sandbox"
    );
    ensure!(
        found == [CANARY],
        "the search of the files of the sandbox found {found:?}, not only {CANARY}"
    );
    eprintln!("step 6: neither value is in the sandbox");
    println!("the sandbox holds neither value: not in its environment, not in its files");
    // `env_name` is recorded with the secret, but the daemon puts no such
    // variable in the environment of an execution.
    ensure!(
        !environment
            .lines()
            .any(|line| line.starts_with(&format!("{ECHO_ENV}="))),
        "{ECHO_ENV} is in the environment"
    );
    println!("no {ECHO_ENV} variable either, although the secret names it");
    Ok(())
}

/// Step 7: checks that the daemon keeps the custom secrets of `sandbox`
/// through a restart and through an update without custom secrets, and that
/// an empty list removes them. Takes the session `running` holds, and returns
/// the one of the restarted sandbox.
async fn lifetime(sandbox: &Sandbox, running: SessionGuard, echo: &str) -> Result<SessionGuard> {
    // The session of step 4 closes first, so that nothing holds the sandbox
    // running once it stops; `ensure_running` opens a new one and starts it
    // again. The daemon keeps the secrets of a sandbox through a restart.
    drop(running);
    sandbox.stop().await?;
    let running = sandbox.ensure_running().await?;
    expect(sandbox, echo, Received::EchoValue).await?;
    eprintln!("step 7: the secrets outlive a restart");
    println!("after a stop and a start, without a new push: still the value");

    // An update that carries no list of custom secrets, a service
    // credential for instance, leaves them as they are.
    sandbox
        .push_credentials(&CredentialsUpdate::default())
        .await?;
    expect(sandbox, echo, Received::EchoValue).await?;
    println!("after an update without custom secrets: still the value");

    // An empty list replaces them all with none: this is how a program takes
    // its custom secrets back.
    sandbox
        .push_credentials(&CredentialsUpdate::default().without_custom_secrets())
        .await?;
    expect(sandbox, echo, Received::Placeholder).await?;
    println!("after an update with an empty list: the placeholder, unchanged");
    Ok(running)
}

/// Step 8: gives `sandbox` service credentials with dummy values, the way
/// `sbx secret set <service> --sandbox` does and with an explicit source,
/// then takes them back, checking what the daemon records and what the
/// sandbox holds at each step.
async fn services(sandbox: &Sandbox) -> Result<()> {
    // The sandbox was created with fixed placeholders for the services
    // `sbx` knows: `GH_TOKEN` for GitHub.
    let placeholder = environment(sandbox, "GH_TOKEN").await?;
    println!(
        "the sandbox was created with the placeholder GH_TOKEN={}",
        placeholder.as_deref().unwrap_or("(none)")
    );

    // `push_service_secret` is the shortcut of `sbx secret set github
    // --sandbox`: a value, and a source the CLI names after the sandbox
    // (`CredentialsUpdate::with_sandbox_secret`).
    let outcome = sandbox.push_service_secret("github", GITHUB_VALUE).await?;
    println!(
        "the daemon answers {:?} to the github credential, sources updated: {:?}, withholding {:?}",
        outcome.message.as_deref().unwrap_or("nothing"),
        outcome.credential_source_updates_applied,
        outcome.withheld
    );
    // By hand: the value of the service, and the source the daemon records
    // for it, here an environment variable of the host.
    let explicit = CredentialsUpdate::default()
        .with_service_credential("openai", OPENAI_VALUE)
        .with_credential_source("openai", CredentialSource::env(OPENAI_SOURCE));
    sandbox.push_credentials(&explicit).await?;
    // The description of the sandbox lists the sources the daemon records,
    // never the values.
    let recorded = sandbox.inspect().await?.credential_sources;
    for (service, source) in &recorded {
        println!("the daemon records the {service} credential, from {source}");
    }
    ensure!(
        recorded.keys().map(String::as_str).eq(["github", "openai"]),
        "unexpected credential sources: {recorded:?}"
    );
    let env = sandbox.exec(&ExecSpec::new(["env"])).await?.check()?.stdout;
    ensure!(
        ![GITHUB_VALUE, OPENAI_VALUE]
            .iter()
            .any(|value| env.contains(value)),
        "a service credential is in the environment of the sandbox"
    );
    ensure!(
        environment(sandbox, "GH_TOKEN").await? == placeholder,
        "GH_TOKEN changed"
    );
    eprintln!("step 8: two service credentials given, the sandbox holds neither value");
    println!("the sandbox still holds the same placeholder, and neither value");

    // `remove_service_secret` is the shortcut of `sbx secret rm github
    // --sandbox` (`CredentialsUpdate::without_sandbox_secret`); by hand, an
    // empty value and the source removed.
    sandbox.remove_service_secret("github").await?;
    let mut taken_back = CredentialsUpdate::default().without_credential_source("openai");
    taken_back
        .credential_values
        .push(ServiceCredential::cleared("openai"));
    sandbox.push_credentials(&taken_back).await?;
    let recorded = sandbox.inspect().await?.credential_sources;
    ensure!(recorded.is_empty(), "credentials left: {recorded:?}");
    println!("both taken back: the daemon records no credential any more");
    Ok(())
}

/// The value of the environment variable `name` in an execution of `sandbox`.
async fn environment(sandbox: &Sandbox, name: &str) -> Result<Option<String>> {
    let env = sandbox.exec(&ExecSpec::new(["env"])).await?.check()?.stdout;
    Ok(env
        .lines()
        .find_map(|line| line.strip_prefix(&format!("{name}=")).map(str::to_owned)))
}

/// Sends `Authorization: Bearer <placeholder>` to the echo service from the
/// sandbox, and fails unless it received what `expected` says.
async fn expect(sandbox: &Sandbox, placeholder: &str, expected: Received) -> Result<()> {
    let received = received(sandbox, placeholder).await?;
    if received != expected {
        bail!("the echo service received {received:?}, not {expected:?}");
    }
    Ok(())
}

/// What the echo service received in the `Authorization` header of a request
/// from the sandbox that carries `placeholder`.
async fn received(sandbox: &Sandbox, placeholder: &str) -> Result<Received> {
    let bearer = format!("Bearer {placeholder}");
    // The request goes through the proxy of the sandbox, as every request
    // of a program inside does: the proxy sees the header on its way to the
    // echo service.
    let url = format!("http://{ECHO_HOST}/headers");
    let output = sandbox
        .exec(&ExecSpec::new([
            program::TOOLS,
            "get",
            &url,
            "Authorization",
            &bearer,
        ]))
        .await?
        .check()?;
    let echo: serde_json::Value =
        serde_json::from_str(&output.stdout).context("the echo service answers with JSON")?;
    let header = echo["headers"]["authorization"]
        .as_str()
        .and_then(|header| header.strip_prefix("Bearer "));
    Ok(match header {
        Some(ECHO_VALUE) => Received::EchoValue,
        Some(OTHER_VALUE) => Received::OtherValue,
        Some(value) if value == placeholder => Received::Placeholder,
        other => Received::Other(other.map(str::to_owned)),
    })
}
