//! A sandbox launched from its spec, in seven steps, and owned by a lease.
//!
//! [`SandboxSpec::launch`] checks the spec, forges its kit in memory, draws
//! the tokens of the MCP servers of the host, prepares the keys, creates the
//! sandbox, applies its HTTP rules and pushes its keys, then starts it, its
//! startup commands given both, and returns the [`Lease`] that
//! holds its session (`lease.rs`), with the [`Report`] of what it did
//! (`report.rs`). Each step is the brick of a domain: the kit of `spec`, the
//! tokens of `mcp`, the keys of `key`, the rules of `network`; this module
//! orders them. Nothing is written on the host at any step; the daemon keeps
//! the image of the base kit in its cache.
//!
//! A failure once the sandbox exists removes it, unless the spec keeps it
//! for a look inside, and the error names the sandbox, its id and the step.
//! An install command that fails already fails the creation, and the daemon
//! removes the sandbox itself. Once the sandbox exists, the rest of the
//! launch runs in a task of its own: a launch abandoned on the way, its
//! future dropped by a timeout, a `select!` or Ctrl-C, still removes the
//! sandbox it created, by its id, kept by the spec or not, as nobody is left
//! to look inside. Before, the creation does the same for itself. That task
//! is one of the `Client::background` tasks of the client, which a program
//! waits for before it exits: a runtime that ends drops it halfway, and the
//! sandbox stays.

mod lease;
mod report;

pub use self::lease::Lease;
pub use self::report::Report;

use docker_sandbox::Client;
use docker_sandbox::kit::KitPackage;
use docker_sandbox::policy::RuleChange;
use docker_sandbox::sandbox::{CreateRequest, DeleteOptions, ProxiedKey, Sandbox, SessionGuard};

use docker_sandbox_kit::KitCache;
use tokio::sync::oneshot;

use crate::error::{Error, LaunchStep, Result};
use crate::key::Keys;
use crate::mcp::Tokens;
use crate::spec::{Kit, SandboxSpec, WorkspaceSpec};

impl SandboxSpec {
    /// Launches the sandbox `name` from the spec, its keys given `keys`, and
    /// returns the [`Lease`] that owns it.
    ///
    /// The steps: check the spec and the values of its keys
    /// ([`SandboxSpec::check`], [`SandboxSpec::check_keys`]), and read the
    /// global network policy of the daemon when the spec allows hosts or
    /// refuses an open policy ([`SandboxSpec::with_open_policy_refused`]);
    /// forge its kit
    /// in memory; draw a token for each MCP server of the host, 32 bytes of
    /// `/dev/urandom` in hexadecimal, in its variable; prepare a
    /// `ProxiedKey` for each key, its placeholder in its variable; create the
    /// sandbox with the variables, the tokens, the placeholders, the
    /// workspace, the mounts and the resources; apply its HTTP rules and
    /// push its keys, then start it, which runs its startup commands, both
    /// in place; return the lease, which holds its session.
    ///
    /// ```no_run
    /// # async fn run(client: docker_sandbox::Client, key: String) -> docker_sandbox_blueprint::Result<()> {
    /// use docker_sandbox_blueprint::prelude::*;
    ///
    /// let spec = SandboxSpec::agent(Agent::Claude)
    ///     .with_key(KeySpec::for_service("ANTHROPIC_API_KEY", "anthropic"))
    ///     .with_mcp(McpServer::host("tools", 47813));
    /// let lease = spec
    ///     .launch(&client, "job-42", &Keys::new().with_key("ANTHROPIC_API_KEY", key))
    ///     .await?;
    /// // The server of the host checks this token in the requests of the agent.
    /// let token = lease.mcp_token("tools");
    /// # let _ = token;
    /// lease.shutdown().await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Before the sandbox exists, as [`SandboxSpec::check`] and
    /// [`SandboxSpec::check_keys`], with [`Error::OpenPolicy`] before the kit
    /// is forged when the spec refuses an open policy and a global rule of
    /// the daemon allows every host, and with [`Error::InvalidSpec`] when a
    /// refusal covers a host the kits declare for the service of a key;
    /// [`Error::Kit`] when the kit cannot be forged; [`Error::Client`] when
    /// the token source cannot be read or the daemon refuses the creation.
    /// Once it exists, [`Error::Launch`], which names the sandbox, the step
    /// and whether the sandbox was kept.
    pub async fn launch(
        &self,
        client: &Client,
        name: impl Into<String>,
        keys: &Keys,
    ) -> Result<Lease> {
        self.launch_from(client, name.into(), keys, None, None)
            .await
    }

    /// Launches the sandbox `name` as [`SandboxSpec::launch`] does, its kit
    /// taken from `cache`: forged once per composition, then reused while it
    /// suits the daemon. The sandboxes of a job, launched from one spec,
    /// forge their kit once.
    ///
    /// ```no_run
    /// # async fn run(client: docker_sandbox::Client) -> docker_sandbox_blueprint::Result<()> {
    /// use docker_sandbox_blueprint::prelude::*;
    ///
    /// let cache = KitCache::new();
    /// let spec = SandboxSpec::agent(Agent::Shell).with_network_deny(["*.pastebin.com"]);
    /// for job in ["job-1", "job-2"] {
    ///     // Forged for the first job, taken from the cache for the second.
    ///     let lease = spec.launch_with(&client, job, &Keys::new(), &cache).await?;
    ///     lease.shutdown().await?;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// As [`SandboxSpec::launch`].
    pub async fn launch_with(
        &self,
        client: &Client,
        name: impl Into<String>,
        keys: &Keys,
        cache: &KitCache,
    ) -> Result<Lease> {
        self.launch_from(client, name.into(), keys, Some(cache), None)
            .await
    }

    /// Launches the sandbox `name` as [`SandboxSpec::launch`] does, its base
    /// kit the package `package`: one the program holds in memory, forged
    /// once (`KitForge::build`, `KitCache::package`) or compiled by the CLI,
    /// with nothing written to a directory of its own. The spec names no base
    /// kit (`SandboxSpec::default()`), and the rules of
    /// [`SandboxSpec::package`] apply: the package suits the daemon, takes no
    /// `args`, and is launched as it is, or under the mixins of the spec,
    /// its own kits kept. The JSON form of a spec has no such base kit: a
    /// package in memory is a value of the program.
    ///
    /// ```no_run
    /// # async fn run(client: docker_sandbox::Client) -> docker_sandbox_blueprint::Result<()> {
    /// use docker_sandbox_blueprint::prelude::*;
    /// use docker_sandbox_kit::KitForge;
    ///
    /// // The shell kit, forged once in memory, for every sandbox of the job.
    /// let shell = KitForge::agent(client.clone(), Agent::Shell).build().await?;
    /// let spec = SandboxSpec::default().with_workspace("/srv/project");
    /// for job in ["job-1", "job-2"] {
    ///     let lease = spec.launch_package(&client, job, &Keys::new(), &shell).await?;
    ///     lease.shutdown().await?;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// As [`SandboxSpec::launch`], and with [`Error::InvalidSpec`] when the
    /// spec names a base kit of its own.
    pub async fn launch_package(
        &self,
        client: &Client,
        name: impl Into<String>,
        keys: &Keys,
        package: &KitPackage,
    ) -> Result<Lease> {
        self.launch_from(client, name.into(), keys, None, Some(package))
            .await
    }

    /// The launch of [`SandboxSpec::launch`], its kit taken from `cache`
    /// when there is one, its base kit `given` when there is one.
    async fn launch_from(
        &self,
        client: &Client,
        name: String,
        keys: &Keys,
        cache: Option<&KitCache>,
        given: Option<&KitPackage>,
    ) -> Result<Lease> {
        self.check_keys(keys)?;
        let kit = self.kit_from(client, given)?;
        // Before the kit is forged, so that a spec refusing an open policy
        // leaves nothing behind, not even the images of its kit.
        let network = self.network_report(client).await?;
        let package = match (kit, cache) {
            (Kit::Package(package), _) => package,
            (Kit::Forge(forge), Some(cache)) => cache.package(&forge).await?,
            (Kit::Forge(forge), None) => forge.build().await?,
        };
        let tokens = self.draw_tokens()?;
        let (proxied, left_out) = self.proxied_keys(&package, keys)?;
        let request = self.request(&package, &name, &tokens, &proxied)?;
        let created = package.create_with(client, &request).await?;
        let sandbox = client.sandbox(&name);
        // The sandbox exists: the rest runs in a task of its own, which
        // removes the sandbox when nobody waits for the launch any longer.
        let (answer, answered) = oneshot::channel();
        client.background().spawn(finish(Finish {
            sandbox: sandbox.clone(),
            id: created.id.clone(),
            keep: self.keep_on_failure,
            proxied: proxied.clone(),
            rules: self.http_changes(&name),
            answer,
        }));
        // Only a task that panicked, or a runtime shutting down, sends nothing.
        let gone = Error::Client(docker_sandbox::Error::Failed {
            operation: "sandbox launch",
            message: "the task of the launch ended without an answer".to_owned(),
        });
        let session = answered.await.unwrap_or(Err(gone))?;
        let report = self.report(&package, &created, &proxied, left_out, network);
        let tokens = tokens
            .into_iter()
            .map(|(server, (_, token))| (server, token))
            .collect();
        Ok(Lease::new(
            sandbox,
            session,
            created,
            package.agent(),
            report,
            tokens,
        ))
    }

    /// The creation request of the sandbox `name`.
    fn request(
        &self,
        package: &KitPackage,
        name: &str,
        tokens: &Tokens,
        proxied: &[ProxiedKey],
    ) -> Result<CreateRequest> {
        let mut request = package.request(name)?.with_envs(self.env.clone());
        for (env, token) in tokens.values() {
            request = request.with_env(env.clone(), token.expose_secret());
        }
        for key in proxied {
            request = request.with_proxied_key(key);
        }
        request = match &self.workspace {
            Some(WorkspaceSpec::Mount(dir)) => request.with_workspace(dir.clone()),
            Some(WorkspaceSpec::Clone(repository)) => {
                request.with_cloned_workspace(repository.clone())
            }
            None => request,
        };
        for mount in &self.mounts {
            request = request.with_additional_workspace(mount.clone());
        }
        if let Some(cpus) = self.resources.cpus {
            request = request.with_cpus(cpus);
        }
        if let Some(memory) = &self.resources.memory {
            request = request.with_memory(memory.clone());
        }
        Ok(request)
    }
}

/// The steps of a launch once its sandbox exists, run by [`finish`].
struct Finish {
    /// The sandbox.
    sandbox: Sandbox,
    /// Its identifier, so that no other sandbox of its name is removed.
    id: String,
    /// Whether the spec keeps a sandbox whose launch failed.
    keep: bool,
    /// The keys to push.
    proxied: Vec<ProxiedKey>,
    /// The HTTP rules to apply.
    rules: Vec<RuleChange>,
    /// Where the launch waits for the session, or for its error.
    answer: oneshot::Sender<Result<SessionGuard>>,
}

/// Applies the HTTP rules of the sandbox, pushes its keys and starts it,
/// then answers the launch. A
/// failure removes the sandbox unless the spec keeps it; a launch nobody
/// waits for any longer was abandoned, and its sandbox is removed, kept by
/// the spec or not.
async fn finish(task: Finish) {
    let Finish {
        sandbox,
        id,
        keep,
        proxied,
        rules,
        answer,
    } = task;
    match start(&sandbox, &proxied, &rules).await {
        Ok(session) => {
            // Refused, the session comes back and closes as it is dropped.
            if answer.send(Ok(session)).is_err() {
                remove(&sandbox, &id).await;
            }
        }
        Err((step, source)) => {
            let kept = keep || !remove(&sandbox, &id).await;
            let error = Error::Launch {
                sandbox: sandbox.name().to_owned(),
                id: id.clone(),
                step,
                kept,
                source: Box::new(source),
            };
            if answer.send(Err(error)).is_err() && kept {
                remove(&sandbox, &id).await;
            }
        }
    }
}

/// Removes the sandbox `sandbox` of identifier `id`, and says whether it is
/// gone.
async fn remove(sandbox: &Sandbox, id: &str) -> bool {
    let options = DeleteOptions::default().forced().with_expected_id(id);
    sandbox.delete_with(&options).await.is_ok()
}

/// Applies the HTTP rules `rules` of `sandbox` and pushes its keys, then
/// starts it, holding its session.
///
/// The daemon takes both for a sandbox created and not started yet, and the
/// startup commands the start runs get them (`kit-startup-order` of the
/// audit); its empty credentials update leaves the keys in place.
async fn start(
    sandbox: &Sandbox,
    proxied: &[ProxiedKey],
    rules: &[RuleChange],
) -> std::result::Result<SessionGuard, (LaunchStep, docker_sandbox::Error)> {
    if !rules.is_empty() {
        sandbox
            .client()
            .policy()
            .apply_all(rules)
            .await
            .map_err(|error| (LaunchStep::Network, error))?;
    }
    if !proxied.is_empty() {
        sandbox
            .push_proxied_keys(proxied)
            .await
            .map_err(|error| (LaunchStep::Keys, error))?;
    }
    sandbox
        .ensure_running()
        .await
        .map_err(|error| (LaunchStep::Start, error))
}
