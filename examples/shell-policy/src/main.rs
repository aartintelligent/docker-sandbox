//! The policy beyond the hosts of one sandbox (see `shell-network` for
//! those): global rules, protocols, rules removed by identifier, failures the
//! daemon reports inside a success, hosts a rule cannot name, the reload of
//! the policy, permissions on host paths, and the stream of approval prompts.
//!
//! A program that administers Docker Sandboxes for a team (a policy kept as
//! code, a tool that opens a host for a job and closes it after) works at
//! this level: it changes the rules every sandbox shares, and must leave
//! them as it found them, whatever happens. The global rule of this example
//! is a deny of TCP to a host of the reserved `.invalid` domain, which no
//! real traffic reaches, and it is removed by identifier on every path: the
//! global policy ends as it began.
//!
//! # What the example does
//!
//! 1. It connects to `sandboxd`, the daemon of Docker Sandboxes, through its
//!    Unix socket, and counts the rules in force.
//! 2. It adds a **global** rule, which applies to every sandbox, checks it,
//!    then removes it by identifier, also when the check fails or Ctrl-C is
//!    pressed.
//! 3. It asks for the removal of a rule that does not exist: the daemon
//!    answers a batch of rule changes with HTTP 200 and reports the failed
//!    change inside (`RuleChangeResult::is_applied`, `into_result`).
//! 4. It shows the hosts a rule cannot name, refused by the library as the
//!    CLI refuses them, before anything is sent (`HostPattern`): a bare `*`,
//!    a bare IPv6 address, and the URL and path forms the daemon would
//!    accept but never apply.
//! 5. It reloads the policy.
//! 6. It gets the `shell` kit, forged from its published image without the
//!    `sbx` CLI, then kept on disk for the next runs.
//! 7. It creates a sandbox from that kit.
//! 8. It adds rules scoped to the sandbox, for a host and for an HTTP method
//!    and path, and removes them through the sandbox: the global removal
//!    does not find them.
//! 9. It grants the sandbox a host path (`Sandbox::allow_host_path`), a grant
//!    listed with its runtime mounts, not a mount, and revokes it.
//! 10. It deletes the sandbox, also when a step fails or Ctrl-C is pressed.
//! 11. It reads the stream of approval prompts (`Prompts::subscribe`), which
//!     starts with a `synced` line, and shows that an unknown prompt cannot
//!     be answered.
//!
//! # Running it
//!
//! ```sh
//! just example shell-policy
//! ```

use anyhow::{Context, Result, anyhow, bail, ensure};
use docker_sandbox::policy::{
    CreatedRule, HostPattern, InvalidHostPattern, NetworkCheck, Policy, Protocol, RuleChange,
};
use docker_sandbox::sandbox::Sandbox;
use docker_sandbox::{Client, Error};
use docker_sandbox_kit::{Agent, KitCache, KitForge};

/// Where the kits forged by the examples are kept, in their target
/// directory: a later run takes its kit from there, as long as it suits the
/// daemon.
const KITS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged-cache");

/// Host of the global rule, in a domain reserved to never resolve.
const GLOBAL_HOST: &str = "example-global-rule.invalid";

/// Host allowed for the sandbox only.
const SANDBOX_HOST: &str = "example-sandbox-rule.invalid";

#[tokio::main]
async fn main() -> Result<()> {
    // Step 1: the client, and the rules in force. Global rules apply to
    // every sandbox; the others are scoped to one. Governance, when active,
    // means that an organization policy governs the rules.
    let client = Client::connect()
        .await
        .context("cannot reach sandboxd: is Docker Sandboxes (sbx) installed and running?")?;
    let health = client.health();
    eprintln!(
        "step 1: connected to sandboxd {} (API {})",
        health.version, health.api_version
    );
    let policy = client.policy();
    let rules = policy.rules().await?;
    let global = rules
        .rules
        .iter()
        .filter(|rule| rule.scope.as_deref() == Some("global"))
        .count();
    println!(
        "{} rules, {global} of them global, governance {}",
        rules.rules.len(),
        if rules.governance_active {
            "active"
        } else {
            "inactive"
        }
    );

    // Step 2: the global rule, added, checked and removed. Only its check
    // races Ctrl-C: the removal must run once the rule exists, whatever the
    // check gives.
    let added = add_global_rule(&policy).await?;
    let checked = tokio::select! {
        checked = check_global_rule(&policy) => checked,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };
    let removed = remove_global_rule(&policy, &added).await;
    checked?;
    removed?;

    // Steps 3 to 6: once the program has listened for Ctrl-C, as step 2 did,
    // the signal no longer ends the process: tokio catches it until the
    // program exits. Each later step listens for it too, or a Ctrl-C would
    // go unnoticed.
    let package = tokio::select! {
        package = async {
            failed_change(&policy).await?;
            refused_hosts(&policy).await?;

            // Step 5: the reload of the policy, from what the daemon stores.
            policy.refresh().await?;
            eprintln!("step 5: the policy reloaded");
            println!("policy reloaded");

            // Step 6: the kit. The daemon cannot resolve a kit by its name:
            // it creates a sandbox from a kit package. `KitForge` rebuilds
            // the `shell` kit from its published image, through the socket
            // alone; the `KitCache` keeps the package in `KITS` for the next
            // runs.
            let package = KitCache::new()
                .with_dir(KITS)
                .package(&KitForge::agent(client.clone(), Agent::Shell))
                .await
                .context("forging the shell kit")?;
            eprintln!("step 6: the shell kit is ready");
            anyhow::Ok(package)
        } => package?,
        _ = tokio::signal::ctrl_c() => bail!("interrupted"),
    };

    // Step 7: the sandbox, under a name unique to this run. The `shell` kit
    // declares no credential, so the daemon withholds none.
    let name = format!("example-policy-{}", std::process::id());
    eprintln!("step 7: creating sandbox {name}");
    let created = package.create(&client, &name).await?;
    let sandbox = client.sandbox(created.name);

    // Steps 8 and 9: the work, until it ends or until Ctrl-C. Whatever
    // happens, the program goes on to step 10.
    let outcome = tokio::select! {
        outcome = work(&policy, &sandbox) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 10: the deletion, stopped first if it runs. The rules scoped to
    // the sandbox go with it, those a failed step left behind included. The
    // error of the work comes first, then the one of the deletion.
    eprintln!("step 10: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;

    // Step 11: the approval prompts.
    prompts(&client).await
}

/// Step 2: adds a global deny of TCP to [`GLOBAL_HOST`], and returns the
/// rules the daemon created for it.
async fn add_global_rule(policy: &Policy) -> Result<Vec<CreatedRule>> {
    eprintln!("step 2: a global rule, added, checked and removed");

    // A deny without `for_sandbox` is global. It denies TCP and UDP unless
    // its protocols are given: TCP alone here. The daemon answers with the
    // identifier of each rule it created, which the removal names.
    let change = RuleChange::deny([GLOBAL_HOST]).with_protocols([Protocol::Tcp]);
    let results = policy.apply_all(&[change]).await?;
    let created: Vec<CreatedRule> = results
        .into_iter()
        .flat_map(|result| result.created)
        .collect();
    for rule in &created {
        println!(
            "global rule {} added: deny {} over {}",
            rule.rule_id,
            rule.resource,
            rule.protocols.join(", ")
        );
    }
    Ok(created)
}

/// Step 2: checks that the policy denies [`GLOBAL_HOST`] on port 443.
async fn check_global_rule(policy: &Policy) -> Result<()> {
    // A check asks the daemon what it would decide for a connection, without
    // making one, and which rule decides: the rule just added.
    let check = policy
        .check(&NetworkCheck::host(format!("{GLOBAL_HOST}:443")))
        .await?;
    ensure!(!check.allowed, "{GLOBAL_HOST} is allowed");
    println!(
        "check of {GLOBAL_HOST}:443: denied by {}",
        check.rule.as_deref().unwrap_or("a rule")
    );
    Ok(())
}

/// Step 2: removes the rules of `added` from the global policy, by
/// identifier.
async fn remove_global_rule(policy: &Policy, added: &[CreatedRule]) -> Result<()> {
    // By identifier rather than by host: a rule of the same host the user
    // had before the example is left alone.
    for rule in added {
        policy.remove_rule(&rule.rule_id).await?;
    }
    println!("global rule removed by identifier");
    Ok(())
}

/// Step 3: asks for the removal of a rule that does not exist: the daemon
/// answers with a success that holds the failure.
async fn failed_change(policy: &Policy) -> Result<()> {
    eprintln!("step 3: a failed change inside a success");

    // `apply`, unlike `apply_all`, returns one outcome per change, failed or
    // not: a program that sends a batch reads each.
    let results = policy
        .apply(&[RuleChange::remove_rule("example-no-such-rule")])
        .await?;
    let result = results.into_iter().next().context("no result")?;
    ensure!(!result.is_applied(), "a missing rule was removed");
    let error = result
        .into_result()
        .err()
        .context("the failed change is a success")?;
    println!("removal of a missing rule: HTTP 200, the change failed: {error}");
    Ok(())
}

/// Step 4: shows the hosts a rule cannot name, each refused with its reason,
/// and a change naming one refused before anything reaches the daemon.
async fn refused_hosts(policy: &Policy) -> Result<()> {
    eprintln!("step 4: the hosts a rule cannot name");

    // `HostPattern` reads a host as the CLI reads it: a leading `**` label
    // stands for any number of labels, and a port narrows the rule to it.
    let accepted = HostPattern::parse("**.example.com:443")?;
    println!(
        "host accepted: {}; the CLI forms also take ?, [12], IPv4, CIDR and [IPv6]:port",
        accepted.as_str()
    );
    for host in [
        "*",
        "2001:db8::1",
        "https://api.example.com",
        "api.example.com/v1",
    ] {
        let Err(InvalidHostPattern { pattern, reason }) = HostPattern::parse(host) else {
            bail!("{host} was accepted");
        };
        println!("host refused: {pattern:?}, {reason}");
    }

    // The change is refused by the library, not by the daemon: the daemon,
    // which would accept the URL form and never apply it, receives nothing.
    // `Error::InvalidRequest` is the library's own refusal; an invalid input
    // would be the daemon's.
    let error = policy
        .apply(&[RuleChange::allow(["https://api.example.com"])])
        .await
        .err()
        .context("a rule naming a URL was sent")?;
    ensure!(
        matches!(error, Error::InvalidRequest(_)) && !error.is_invalid_input(),
        "the change reached the daemon: {error}"
    );
    println!("rule change refused before it was sent (Error::InvalidRequest): {error}");
    Ok(())
}

/// Steps 8 and 9: keeps `sandbox` running while its rules and grants change.
async fn work(policy: &Policy, sandbox: &Sandbox) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes, and refuses a host path grant to a stopped one: the guard
    // holds a session until the end of the function.
    let _running = sandbox.ensure_running().await?;
    sandbox_rules(policy, sandbox).await?;
    host_path(sandbox).await
}

/// Step 8: allows [`SANDBOX_HOST`] for `sandbox`, lists the rule, shows that
/// the global removal does not find it, then removes it through the sandbox;
/// then the same for an HTTP rule.
async fn sandbox_rules(policy: &Policy, sandbox: &Sandbox) -> Result<()> {
    eprintln!("step 8: rules scoped to the sandbox");

    // A rule for this sandbox only, through the shortcut of its handle.
    let result = sandbox.allow_hosts([SANDBOX_HOST]).await?;
    let id = result
        .created
        .first()
        .map(|rule| rule.rule_id.clone())
        .context("no rule created")?;
    let listed = sandbox.network_rules().await?;
    ensure!(
        listed
            .iter()
            .any(|rule| rule.id == id && rule.is_for_sandbox(sandbox.name())),
        "the rule is not listed for the sandbox"
    );
    println!("sandbox rule {id} added: allow {SANDBOX_HOST}");

    // The daemon looks for a rule in the scope the removal names: the global
    // policy has no rule of that identifier, and the removal fails there.
    let global = policy.remove_rule(&id).await;
    ensure!(global.is_err(), "the global removal found a sandbox rule");
    println!(
        "its global removal fails: {}",
        global
            .err()
            .map(|error| error.to_string())
            .unwrap_or_default()
    );
    sandbox.remove_network_rule(&id).await?.into_result()?;
    println!("removed through the sandbox");

    // An HTTP rule, narrowed to a method and a path, for this sandbox only:
    // `for_sandbox` scopes a change of the policy handle to it.
    let http = RuleChange::allow_http([SANDBOX_HOST])
        .with_methods(["GET"])
        .with_path("/v1/**")
        .for_sandbox(sandbox.name());
    let results = policy.apply_all(&[http]).await?;
    let ids: Vec<String> = results
        .iter()
        .flat_map(|result| &result.created)
        .map(|rule| rule.rule_id.clone())
        .collect();
    let rule = sandbox
        .network_rules()
        .await?
        .into_iter()
        .find(|rule| ids.contains(&rule.id))
        .context("the HTTP rule is not listed")?;
    let targets: Vec<String> = rule
        .http_targets
        .iter()
        .map(|target| {
            format!(
                "{}{}",
                target.host,
                target.path.as_deref().unwrap_or_default()
            )
        })
        .collect();
    println!(
        "HTTP rule {} added: {:?} {} {}",
        rule.id,
        rule.decision,
        rule.methods.join(","),
        targets.join(", ")
    );
    for id in &ids {
        sandbox.remove_network_rule(id).await?.into_result()?;
    }
    println!("HTTP rule removed through the sandbox");
    Ok(())
}

/// Step 9: grants `sandbox` a host directory made for the run, then revokes
/// it. The path must exist on the host: the daemon refuses another one.
async fn host_path(sandbox: &Sandbox) -> Result<()> {
    eprintln!("step 9: a host path granted and revoked");

    // The path is canonical, the symbolic links of the temporary directory
    // resolved: the grant names the directory itself.
    let dir = std::env::temp_dir().join(format!("example-host-path-{}", std::process::id()));
    std::fs::create_dir_all(&dir)?;
    let path = dir
        .canonicalize()?
        .to_str()
        .context("the temporary directory is not UTF-8")?
        .to_owned();
    let outcome = grant_and_revoke(sandbox, &path).await;
    let _ = std::fs::remove_dir(&dir);
    outcome
}

/// Step 9: grants `sandbox` the host path `path`, then revokes it, reading the
/// runtime mounts of the sandbox after each.
async fn grant_and_revoke(sandbox: &Sandbox, path: &str) -> Result<()> {
    let granted = || async {
        let info = sandbox.inspect().await?;
        anyhow::Ok(
            info.runtime_mounts
                .iter()
                .any(|mount| mount.host_path == path),
        )
    };

    // A grant mounts nothing: it permits the sandbox to use the path, and
    // shows with the runtime mounts of its description.
    sandbox.allow_host_path(path).await?;
    println!(
        "host path granted, listed with the runtime mounts: {}",
        granted().await?
    );
    sandbox.revoke_host_path(path).await?;
    ensure!(!granted().await?, "the grant is still listed");
    println!("revoked: no longer listed");
    Ok(())
}

/// Step 11: reads the prompt stream until its `synced` line, and answers a
/// prompt that does not exist.
async fn prompts(client: &Client) -> Result<()> {
    eprintln!("step 11: the approval prompts");

    // The stream first delivers the prompts pending now, then a `synced`
    // line, then the prompts as the sandboxes raise them. It never ends on
    // its own: dropping it, at the end of the function, unsubscribes.
    let prompts = client.prompts();
    let mut stream = prompts.subscribe().await?;
    let mut pending = 0;
    loop {
        let event = stream.next().await.context("the prompt stream ended")??;
        if event.is_synced() {
            break;
        }
        pending += 1;
    }
    println!("prompt stream synced, {pending} prompts pending");

    // A prompt is answered with the identifier of one of its options; an
    // unknown prompt is not found.
    let error = prompts
        .respond("example-no-such-prompt", "allow")
        .await
        .err()
        .context("an unknown prompt was answered")?;
    ensure!(error.is_not_found(), "unexpected error: {error}");
    println!("an unknown prompt cannot be answered: not found");
    Ok(())
}
