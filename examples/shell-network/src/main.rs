//! The network policy of a shell sandbox: hosts allowed and denied for this
//! sandbox only, what the proxy answers, policy checks and the activity log.
//!
//! A program that runs untrusted code, or an agent, in a sandbox narrows
//! what it may reach: every connection of the sandbox goes through the proxy
//! of the daemon, which applies the rules. The rules this example adds are
//! scoped to its sandbox, and go away with it: the policy of the other
//! sandboxes is left as it is.
//!
//! # What the example does
//!
//! 1. It connects to `sandboxd`, the daemon of Docker Sandboxes, through its
//!    Unix socket.
//! 2. It gets the `shell` kit, forged from its published image without the
//!    `sbx` CLI, then kept on disk for the next runs.
//! 3. It creates a sandbox from that kit.
//! 4. It reaches `example.org` from the sandbox, denies that host for this
//!    sandbox, and reaches it again: the proxy refuses it.
//! 5. It denies an HTTP method under a path of another host, for this
//!    sandbox only.
//! 6. It lists the rules of the sandbox, checks a host against the policy,
//!    and reads what the proxy logged for the sandbox.
//! 7. It removes the rule of `example.org`.
//! 8. It deletes the sandbox, the rules scoped to it with it, also when a
//!    step fails or Ctrl-C is pressed.
//!
//! # Running it
//!
//! ```sh
//! just example shell-network
//! ```

use anyhow::{Context, Result, anyhow};
use docker_sandbox::Client;
use docker_sandbox::exec::ExecSpec;
use docker_sandbox::policy::{NetworkCheck, Policy, RuleChange};
use docker_sandbox::sandbox::Sandbox;
use docker_sandbox_kit::{Agent, KitCache, KitForge};

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

/// A host the example denies.
const DENIED: &str = "example.org";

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
    let name = format!("example-network-{}", std::process::id());
    eprintln!("step 3: creating sandbox {name}");
    let created = package.create(&client, &name).await?;
    let sandbox = client.sandbox(created.name);

    // Steps 4 to 7: the work, until it ends or until Ctrl-C. The rules of
    // the sandbox and the checks go through the policy handle of the client,
    // or through the sandbox handle for the shortcuts of one sandbox.
    let policy = client.policy();
    let outcome = tokio::select! {
        outcome = work(&policy, &sandbox) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 8: the deletion, stopped first if it runs. The daemon removes the
    // rules scoped to the sandbox with it, those a failed step left behind
    // included. The error of the work comes first, then the one of the
    // deletion.
    eprintln!("step 8: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Steps 4 to 7: keeps `sandbox` running while its rules change.
async fn work(policy: &Policy, sandbox: &Sandbox) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes: the guard holds one until the end of the function.
    let _running = sandbox.ensure_running().await?;
    denied_host(sandbox).await?;
    http_rule(policy, sandbox).await?;
    inspect(policy, sandbox).await?;

    // Step 7: the rule of `DENIED` removed by its host, as it was added: the
    // sandbox reaches it again.
    eprintln!("step 7: removing the rule of {DENIED}");
    sandbox.remove_hosts([DENIED]).await?;
    Ok(())
}

/// Step 4: `DENIED` reached from the sandbox, denied, then reached again.
async fn denied_host(sandbox: &Sandbox) -> Result<()> {
    eprintln!("step 4: {DENIED} reached, denied, reached again");

    // `curl` prints the HTTP status it got and nothing else. Its exit code
    // is not checked: a refused connection makes it fail, and the status it
    // prints is the point.
    let status = |host: &str| {
        ExecSpec::new([
            "curl",
            "-sS",
            "-m",
            "10",
            "-o",
            "/dev/null",
            "-w",
            "%{http_code}",
            &format!("https://{host}"),
        ])
    };

    println!(
        "before: {DENIED} answers {}",
        sandbox.exec(&status(DENIED)).await?.stdout
    );

    // A deny of TCP and UDP, for this sandbox only: the daemon answers with
    // the identifier of each rule it created. The proxy applies it to the
    // next connection, without a restart of the sandbox.
    let denied = sandbox.deny_hosts([DENIED]).await?;
    println!("denied with rule {}", denied.created[0].rule_id);
    println!(
        "after: the proxy answers {}",
        sandbox.exec(&status(DENIED)).await?.stdout
    );
    Ok(())
}

/// Step 5: an HTTP rule, narrowed to a method and a path, for `sandbox`
/// only.
async fn http_rule(policy: &Policy, sandbox: &Sandbox) -> Result<()> {
    eprintln!("step 5: an HTTP rule for the sandbox");

    // HTTP rules narrow a host down to methods and paths: here `POST` under
    // `/admin/` of `example.net` is denied, its other requests are not.
    // `for_sandbox` scopes the change; without it, the rule would apply to
    // every sandbox. `apply_all` fails on the first change the daemon
    // reports as failed, which it does inside an HTTP 200.
    let http = policy
        .apply_all(&[RuleChange::deny_http(["example.net"])
            .with_methods(["POST"])
            .with_path("/admin/**")
            .for_sandbox(sandbox.name())])
        .await?;
    println!("HTTP rule {}", http[0].created[0].rule_id);
    Ok(())
}

/// Step 6: the rules of `sandbox`, a check of a host against the policy,
/// and the activity the proxy logged for the sandbox.
async fn inspect(policy: &Policy, sandbox: &Sandbox) -> Result<()> {
    eprintln!("step 6: rules, a check and the activity log");

    // The rules scoped to the sandbox: those of steps 4 and 5.
    for rule in sandbox.network_rules().await? {
        println!(
            "rule {:?} on {:?} ({})",
            rule.decision,
            rule.resources,
            rule.actions.join(", ")
        );
    }

    // A check asks the daemon what it would decide for a connection,
    // without making one, and which rule decides.
    let check = policy
        .check(&NetworkCheck::host("api.anthropic.com"))
        .await?;
    println!(
        "api.anthropic.com allowed: {} (rule {:?})",
        check.allowed, check.rule
    );

    // The log of the proxy holds the hosts every sandbox reached or was
    // refused, with a count: `for_sandbox` keeps those of this one.
    let log = policy.log().await?.for_sandbox(sandbox.name());
    for host in log.allowed_hosts.iter().chain(&log.blocked_hosts) {
        println!("activity: {} × {}", host.host, host.count_since);
    }
    Ok(())
}
