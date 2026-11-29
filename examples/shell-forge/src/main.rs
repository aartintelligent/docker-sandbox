//! A shell sandbox from a kit package forged through the socket alone: no
//! `sbx` CLI, not even once.
//!
//! A program that gives its sandboxes what a project needs on top of a
//! published kit (its tools installed, a service started, the hosts it may
//! reach) composes such a package: the kit, mixins described in Rust or read
//! from their directory, checked before anything reaches the daemon.
//!
//! The other examples forge the published kit of the `shell` agent, or of a
//! coding agent, as it is (`KitForge::agent`). This one composes a package of
//! its own with `KitForge`:
//!
//! - the **base kit** is `docker.io/sbx/shell:latest`, rebuilt from its
//!   published image: the daemon pulls and exports it, and the descriptor of
//!   the kit is read from the image;
//! - a **mixin built in Rust** (`KitDescriptor`, `LifecycleStep`): an install
//!   command given a variable of the sandbox, a startup command run in the
//!   background, a host allowed and one denied while the sandbox runs; it is
//!   also written as a kit directory the CLI reads (`Mixin::save`);
//! - a **mixin read from its directory**, [`json-mixin`](../json-mixin/spec.yaml),
//!   a `spec.yaml` written in the JSON subset of YAML (`Mixin::read`).
//!
//! The package is built in memory (`KitForge::build`), its images too
//! (`ImageArchive::Memory`). Nothing is written until the example saves it
//! (`KitPackage::save`) under `examples/target/forged/`, its images then files
//! of its directory (`ImageArchive::File`). The source images of the mixins
//! stay on the daemon, as the kit images of the other examples do.
//!
//! # What the example does
//!
//! 1. It connects to `sandboxd`, the daemon of Docker Sandboxes, through its
//!    Unix socket.
//! 2. It shows what a forged mixin may not declare: the library refuses it
//!    with a message, rather than sending the daemon a kit it would half
//!    apply. Its error tells a refused kit (`Error::InvalidKit`) from a
//!    failure of the client, which it keeps as it is (`Error::Client`): a
//!    mixin directory that does not exist.
//! 3. It names kits as the CLI takes them (`KitRef`): `shell` is the agent,
//!    and a base kit in a directory is refused, since only the CLI builds it.
//! 4. It describes the mixin in Rust, prints it as its `spec.yaml` and writes
//!    it as a kit directory; it reads the JSON mixin from its directory.
//! 5. It forges the package in memory: the base kit rebuilt from its image,
//!    then both mixins.
//! 6. It shows that the package is a creation request and its images: the
//!    request assembled again from its parts (`CreateRequest::for_agent`),
//!    then the package assembled by hand from its request and its images
//!    (`KitPackage::in_memory`, `PackageImage::in_memory`), as a kit forger
//!    of one's own would.
//! 7. It creates a sandbox from the package, and checks that both mixins ran
//!    and that the daemon applied the network rules of the first.
//! 8. It deletes the sandbox, also when a step fails or Ctrl-C is pressed,
//!    and checks that the daemon removed the rules with it.
//! 9. It saves the package, and takes its base kit for another composition
//!    (`KitForge::with_base_package`), without pulling the image again.
//!
//! # Running it
//!
//! ```sh
//! just example shell-forge
//! ```

use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use docker_sandbox::Client;
use docker_sandbox::exec::ExecSpec;
use docker_sandbox::kit::{ImageArchive, KitPackage, PackageImage};
use docker_sandbox::sandbox::{CreateRequest, Sandbox};
use docker_sandbox_kit::{KitDescriptor, KitForge, KitRef, LifecycleStep, Mixin};
use serde_json::{Value, json};

/// The published base kit, rebuilt from its image.
const BASE: &str = "docker.io/sbx/shell:latest";

/// Where the package is saved.
const OUTPUT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged/shell-forge");

/// The mixin read from its directory.
const JSON_MIXIN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/json-mixin");

/// The file the install command of the Rust mixin writes.
const INSTALLED: &str = "/home/agent/forged-tools.txt";

/// The file the startup command of the Rust mixin writes.
const STARTED: &str = "/tmp/forged-tools-started.txt";

/// The file the install command of the JSON mixin writes.
const JSON_MARKER: &str = "/home/agent/json-mixin.txt";

/// The host the Rust mixin allows; the example never calls it.
const ALLOWED: &str = "docs.example.com:443";

/// The host the Rust mixin denies.
const DENIED: &str = "ads.example.com";

/// Where the mixin built in Rust is written, as the CLI reads a local kit.
const SAVED_MIXIN: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/forged/forged-tools");

/// Where the second composition is written.
const REUSED: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../target/forged/shell-forge-reused"
);

/// How long the startup command, run in the background, may take.
const STARTUP_WAIT: Duration = Duration::from_secs(10);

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

    // Step 2: what a forged mixin may not declare, before anything is
    // forged.
    refusals()?;
    eprintln!("step 2: the mixins the library refuses, refused");

    // Step 3: kits named as the CLI takes them.
    kit_refs(&client).await?;
    eprintln!("step 3: kits named as the CLI takes them");

    // Step 4: the two mixins, one described in Rust, one read from its
    // directory.
    let (tools, read) = mixins()?;
    eprintln!("step 4: both mixins are ready");

    // Step 5: the package. The daemon pulls the base kit and exports its
    // image, from which `KitForge` reads the descriptor of the kit; each
    // mixin becomes a source image of its own and an artifact of the
    // request. `build` keeps it all in memory.
    eprintln!("step 5: forging the package: {BASE} rebuilt from its image, then both mixins");
    let package = KitForge::new(client.clone())
        .with_base(BASE)
        .with_mixin(tools)
        .with_mixin(read)
        .build()
        .await?;
    ensure!(package.dir().is_none(), "the package was written");
    println!(
        "the package holds {} kits, compiled by no sbx ({:?}), for the daemon API {}:",
        package.kit_refs().len(),
        package.compiled_with(),
        package.compiled_api().unwrap_or("unknown")
    );
    for reference in package.kit_refs() {
        println!("  {reference}");
    }

    // Step 6: the package, taken apart and put together again.
    parts(&package)?;
    eprintln!("step 6: the package is a creation request and its images");

    // Step 7: the sandbox. Its name is unique to this run, so that two runs
    // never meet. The daemon creates the network rules of the mixins at the
    // creation, as a policy of the sandbox named after it: `kit:<name>` for
    // the allowed hosts, `kit:<name>:deny` for the denied ones.
    let name = format!("example-forge-{}", std::process::id());
    let rule = format!("kit:{name}");
    eprintln!("step 7: creating sandbox {name}");
    // `create` loads the images of the package the daemon does not hold
    // yet, the source images of the mixins here, then creates the sandbox.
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

    // The checks, until they end or until Ctrl-C. Whatever happens, the
    // program goes on to step 8: a sandbox left behind would stay on the
    // daemon of the user, with its rules.
    let outcome = tokio::select! {
        outcome = check_sandbox(&sandbox, &rule) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 8: the deletion, and the rules of the sandbox with it.
    eprintln!("step 8: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    ensure!(
        !has_rule(&client, &rule, ALLOWED).await?,
        "the network rule outlived its sandbox"
    );
    println!("the daemon removed the rules with the sandbox");

    // Step 9: the package saved, and its base kit taken again.
    reuse(&client, &package).await
}

/// Step 2: shows what a forged mixin may not declare, each refused with its
/// reason, and a missing mixin directory reported as an error of the client.
fn refusals() -> Result<()> {
    // A forged mixin declares what the audit measured the daemon accepting
    // from one: install and startup commands, and network rules. Anything
    // else, a credential here, is refused before it reaches the daemon.
    let credential = json!({
        "schemaVersion": "3",
        "kind": "mixin",
        "displayName": "Credential",
        "capabilities": [{ "type": "com.docker.sandbox/credential@1", "config": { "service": "example" } }]
    });
    let error = KitDescriptor::from_json(credential)
        .err()
        .context("a mixin declaring a credential was accepted")?;
    // A refused kit names itself and the reason, and retrying never helps.
    let docker_sandbox_kit::Error::InvalidKit { kit, message } = &error else {
        bail!("a credential was refused as {error}, not as an invalid kit");
    };
    ensure!(
        !error.is_transient(),
        "a refused kit is reported as transient"
    );
    println!("refused, a credential: kit {kit}, {message}");

    // The forge reads a `spec.yaml` written in the JSON subset of YAML: the
    // `sbx` CLI reads it too, and a YAML one is the CLI's to compile.
    let yaml = "schemaVersion: \"3\"\nkind: mixin\ndisplayName: YAML\n";
    let error = KitDescriptor::parse(yaml)
        .err()
        .context("a spec.yaml in YAML was accepted")?;
    println!("refused, a spec.yaml in YAML: {error}");

    let nothing = KitDescriptor::mixin("Nothing").with_install(LifecycleStep::new("  "));
    let error = Mixin::new("/kits/nothing", nothing)
        .err()
        .context("a step without a command was accepted")?;
    println!("refused, a step without a command: {error}");

    // A directory that does not exist is no refusal of the kit: the error of
    // the client is kept as docker-sandbox reports it, a host file here, and
    // classified as the daemon errors are.
    let error = Mixin::read(format!("{JSON_MIXIN}-missing"))
        .err()
        .context("a missing mixin directory was read")?;
    let cause = error
        .client()
        .context("a missing directory is reported as a refusal")?;
    println!(
        "not read, a missing mixin directory: {cause} (not found by the daemon: {}, conflict: {}, \
         invalid input: {}, timeout: {}, worth retrying: {})",
        error.is_not_found(),
        error.is_conflict(),
        error.is_invalid_input(),
        error.is_timeout(),
        error.is_transient()
    );
    Ok(())
}

/// Step 3: names kits as the CLI takes them: an agent, and a directory as a
/// base kit, which only the CLI builds and the forge refuses.
async fn kit_refs(client: &Client) -> Result<()> {
    // `KitRef::base` reads its text as `sbx create <kit>` does: a name
    // without a slash is an agent.
    let shell = KitRef::base("shell")?;
    println!("sbx create shell takes {shell:?}");
    // The forge refuses it: only the CLI builds a base kit from a directory.
    let local = KitForge::new(client.clone())
        .with_kit(KitRef::base("./my-kit")?)
        .build()
        .await;
    ensure!(local.is_err(), "a base kit in a directory was forged");
    if let Err(error) = local {
        println!("refused, a base kit in a directory: {error}");
    }
    Ok(())
}

/// Step 4: the mixin built in Rust, printed and written as a kit directory,
/// and the mixin read from its directory.
fn mixins() -> Result<(Mixin, Mixin)> {
    let tools = tools_mixin()?;
    println!("the mixin built in Rust, as its spec.yaml:");
    println!("{}", tools.descriptor().to_spec());
    // Written as a kit directory, for `sbx create --kit` or `KitCompiler`.
    let saved = tools.save(SAVED_MIXIN)?;
    println!(
        "the mixin written as a kit directory the CLI reads, listed as {}",
        saved.reference()
    );
    // A descriptor can be read and inspected alone, without forging.
    let descriptor = KitDescriptor::read(format!("{JSON_MIXIN}/spec.yaml"))?;
    println!(
        "the descriptor of {}: version {}",
        descriptor.display_name().unwrap_or("no display name"),
        descriptor.to_json()["version"]
    );
    // The mixin is listed under the canonical path of its directory, as the
    // CLI lists a local kit.
    let read = Mixin::read(JSON_MIXIN)?;
    println!(
        "the mixin read from its directory: {}, listed as {}",
        read.name(),
        read.reference()
    );
    Ok((tools, read))
}

/// Step 4: the mixin built in Rust: an install command, a startup command and
/// a network rule.
fn tools_mixin() -> Result<Mixin> {
    let descriptor = KitDescriptor::mixin("Forged tools")
        .with_description("Mixin of the docker-sandbox examples, built in Rust")
        .with_version("0.1.0")
        // The hosts the sandbox may and may not reach while it runs: the
        // daemon turns them into rules of the sandbox at its creation.
        .with_network_allow([ALLOWED])
        .with_network_deny([DENIED])
        .with_install(
            LifecycleStep::new(format!(
                "echo 'forged tools installed' > {INSTALLED}; \
                 echo \"gateway: ${{MCP_GATEWAY_URL:-none}}\" >> {INSTALLED}"
            ))
            .as_user("agent")
            .with_description("Writes the marker of the forged tools")
            // Install commands run in an emptied environment: the step names
            // the variables it needs.
            .with_gateway_env(),
        )
        // A startup command runs at every start of the sandbox, alongside
        // its agent; in the background, the start does not wait for it.
        .with_startup(
            LifecycleStep::new(format!("date > {STARTED}"))
                .as_user("agent")
                .in_background(),
        );
    // The reference lists the mixin as the CLI lists a local kit: a path,
    // whose last part names it. The daemon finds the mixin by its source
    // image, so the path need not exist.
    Ok(Mixin::new("/kits/forged-tools", descriptor)?)
}

/// Step 6: checks that `package` is a creation request and its images: the
/// request assembled from its parts, and the package assembled by hand.
fn parts(package: &KitPackage) -> Result<()> {
    // A package is a creation request and the images it needs: the request
    // assembled from its parts, as a kit forger assembles it, is the one the
    // package replays. `{{name}}` stands for the name of each sandbox.
    let agent = package.agent().context("the package names no agent")?.name;
    let mut assembled = CreateRequest::for_agent("{{name}}", &agent);
    assembled.kits = package.kit_refs();
    assembled.kit_artifacts = package.kit_artifacts();
    ensure!(
        assembled == package.request("{{name}}")?,
        "the request assembled from the package differs from its own"
    );
    println!(
        "its creation request is a request for the {agent} agent with these kits and their \
         artifacts (CreateRequest::for_agent)"
    );
    by_hand(package, &assembled)
}

/// Step 6: assembles by hand the package `package` from its creation request
/// `request` and its images, as a kit forger of one's own would, and checks
/// that it is the same package.
fn by_hand(package: &KitPackage, request: &CreateRequest) -> Result<()> {
    let mut images = Vec::new();
    for image in package.images() {
        let (Some(reference), ImageArchive::Memory(archive)) = (&image.reference, &image.archive)
        else {
            bail!("an image of the package built in memory is not in memory");
        };
        println!("  image {reference}: {} bytes, in memory", archive.len());
        images.push(PackageImage::in_memory(reference, archive.clone()));
    }
    // The request template as JSON, no metadata (what `kit.json` holds,
    // `null` for none), and the images: all a package needs to create
    // sandboxes.
    let assembled = KitPackage::in_memory(serde_json::to_value(request)?, Value::Null, images)?;
    ensure!(
        assembled.request("{{name}}")? == package.request("{{name}}")?
            && assembled.images().len() == package.images().len(),
        "the package assembled by hand differs from the one built"
    );
    println!(
        "the same package assembled by hand from its request and its {} images \
         (KitPackage::in_memory)",
        assembled.images().len()
    );
    Ok(())
}

/// Step 7: starts `sandbox`, checks that both mixins ran, and that the daemon
/// holds the network rules of the Rust mixin, as the rule `rule`.
async fn check_sandbox(sandbox: &Sandbox, rule: &str) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes; the guard holds one until the end of the function. The install
    // commands ran at the creation, the startup command runs at this start.
    let _running = sandbox.ensure_running().await?;
    check_mixins(sandbox).await?;
    ensure!(
        has_rule(sandbox.client(), rule, ALLOWED).await?,
        "the daemon did not apply the allow rule of the mixin"
    );
    ensure!(
        has_rule(sandbox.client(), &format!("{rule}:deny"), DENIED).await?,
        "the daemon did not apply the deny rule of the mixin"
    );
    println!(
        "the daemon applied the network rules of the mixin: {rule} allows {ALLOWED}, \
         {rule}:deny denies {DENIED}"
    );
    Ok(())
}

/// Step 7: checks that the commands of both mixins ran in `sandbox`.
async fn check_mixins(sandbox: &Sandbox) -> Result<()> {
    let installed = output(sandbox, &format!("cat {INSTALLED}")).await?;
    let mut lines = installed.lines();
    ensure!(
        lines.next() == Some("forged tools installed"),
        "the install command did not run"
    );
    println!(
        "the install command of the Rust mixin ran, and saw the MCP {}",
        lines.next().unwrap_or("gateway: unknown")
    );

    // The startup command runs in the background: wait for its file.
    let tries = STARTUP_WAIT.as_secs() * 2;
    let started = output(
        sandbox,
        &format!(
            "for i in $(seq {tries}); do [ -s {STARTED} ] && break; sleep 0.5; done; cat {STARTED}"
        ),
    )
    .await?;
    ensure!(!started.is_empty(), "the startup command did not run");
    println!("its startup command ran at {}", started.trim());

    let json = output(sandbox, &format!("cat {JSON_MARKER}")).await?;
    ensure!(
        json == "json-mixin installed\n",
        "the JSON mixin did not run"
    );
    println!("the install command of the JSON mixin ran: {}", json.trim());
    Ok(())
}

/// The standard output of `script`, run with `sh -c` in `sandbox`.
async fn output(sandbox: &Sandbox, script: &str) -> Result<String> {
    Ok(sandbox
        .exec(&ExecSpec::new(["sh", "-c", script]))
        .await?
        .check()?
        .stdout)
}

/// Whether the daemon holds the network rule `rule` for `host`.
async fn has_rule(client: &Client, rule: &str, host: &str) -> Result<bool> {
    // A resource of a rule may name the host with its port or without: only
    // the host is looked for.
    let host = host.split(':').next().unwrap_or(host);
    Ok(client
        .policy()
        .rules()
        .await?
        .rules
        .iter()
        .any(|r| r.name == rule && r.resources.iter().any(|resource| resource.contains(host))))
}

/// Step 9: saves `package`, then composes its base kit again with another
/// mixin: kept on disk, it is pulled or exported no more.
async fn reuse(client: &Client, package: &KitPackage) -> Result<()> {
    // `save` writes the package beside `OUTPUT`, then renames it into place,
    // so that a half-written package never sits there.
    let saved = package.save(OUTPUT)?;
    println!(
        "the package, built in memory, saved to {}",
        saved
            .dir()
            .map_or_else(String::new, |dir| dir.display().to_string())
    );
    ensure!(
        saved
            .images()
            .iter()
            .all(|image| matches!(image.archive, ImageArchive::File(_))),
        "an image of the saved package is not a file"
    );
    eprintln!("step 9: the package saved, its images now files");
    println!(
        "its {} images are now files of that directory",
        saved.images().len()
    );
    // The mixin named as `sbx create --kit` takes it; `with_base_package`
    // takes the base kit of the saved package, its other kits left out.
    let reused = KitForge::new(client.clone())
        .with_base_package(saved)
        .with_mixin(Mixin::from_ref(&KitRef::mixin(JSON_MIXIN)?)?)
        .forge(REUSED)
        .await?;
    println!(
        "the base kit of the package composed again: {}",
        reused.kit_refs().join(", ")
    );
    Ok(())
}
