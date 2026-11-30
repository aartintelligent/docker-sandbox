//! The network rules of a spec: the hosts it allows and refuses, as a mixin
//! of the kit.
//!
//! The rules become a generated `network-policy@1` mixin, whose rules the
//! daemon creates with the sandbox and removes with it. Rules of the running
//! sandbox (`runtime`), they apply from its creation on, the install commands
//! of every kit of the sandbox included (the `network` suite of the audit).
//! Every host is a [`HostPattern`]: the
//! daemon stores `https://host` or `host/path` and never applies them. A
//! refusal wins over any allowance (the `network` suite of the audit), so a
//! refusal that covers the host of a key or of an MCP server of the spec is
//! refused before the sandbox is created.
//!
//! While a global rule of the daemon allows every host (`**`, the default
//! policy of `sbx`), the allowances of a spec restrict nothing: the report of
//! the launch warns of it, and a spec that refuses an open policy is not
//! launched at all. The global policy is the user's: the crate reads it and
//! never changes it.

mod host;
mod http;

pub(crate) use self::host::{authority, covers};
use self::http::HttpRule;
pub use self::http::HttpRuleReport;

use docker_sandbox::Client;
use docker_sandbox::policy::{Decision, HostPattern};
use docker_sandbox_kit::{KitDescriptor, Mixin};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result, invalid};
use crate::spec::SandboxSpec;

/// Reference of the mixin of the network rules of a spec, beside the
/// `/kits/docker-sandbox-mcp-<agent>` of the MCP servers.
pub(crate) const NETWORK_MIXIN: &str = "/kits/docker-sandbox-network";

/// The network rules of a spec, as host patterns.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Network {
    /// Hosts allowed.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) allow: Vec<String>,
    /// Hosts refused, whatever else allows them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) deny: Vec<String>,
    /// HTTP requests allowed, applied before the sandbox starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) http_allow: Vec<HttpRule>,
    /// HTTP requests refused, applied before the sandbox starts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) http_deny: Vec<HttpRule>,
    /// Whether the launch fails while a global rule of the daemon allows
    /// every host.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(crate) refuse_open_policy: bool,
}

/// The network rules of a launch, as its report shows them.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
#[non_exhaustive]
pub struct NetworkReport {
    /// Hosts the spec allows.
    pub allow: Vec<String>,
    /// Hosts the spec refuses.
    pub deny: Vec<String>,
    /// HTTP requests the spec allows.
    pub http_allow: Vec<HttpRuleReport>,
    /// HTTP requests the spec refuses.
    pub http_deny: Vec<HttpRuleReport>,
    /// Why the allowances restrict nothing, when a global rule of the daemon
    /// allows every host (`**`): a refusal is then what keeps a sandbox from
    /// a host.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}

impl Network {
    /// Whether the spec names no rule and refuses no policy.
    pub(crate) fn is_empty(&self) -> bool {
        self.allow.is_empty()
            && self.deny.is_empty()
            && self.http_allow.is_empty()
            && self.http_deny.is_empty()
            && !self.refuse_open_policy
    }

    /// Whether the spec allows hosts or HTTP requests, which restrict
    /// nothing under an open global policy.
    fn allows(&self) -> bool {
        !self.allow.is_empty() || !self.http_allow.is_empty()
    }
}

impl SandboxSpec {
    /// Allows `hosts`, host patterns as `HostPattern` reads them. A refusal
    /// wins over an allowance, and while a global rule of the daemon allows
    /// every host, an allowance restricts nothing: the report of the launch
    /// says so ([`NetworkReport::warning`]).
    #[must_use]
    pub fn with_network_allow(
        mut self,
        hosts: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.network.allow.extend(hosts.into_iter().map(Into::into));
        self
    }

    /// Refuses `hosts`, host patterns as `HostPattern` reads them, whatever
    /// else allows them.
    #[must_use]
    pub fn with_network_deny(mut self, hosts: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.network.deny.extend(hosts.into_iter().map(Into::into));
        self
    }

    /// Refuses to launch the sandbox while a global rule of the daemon
    /// allows every host (`**`, the default policy of `sbx`), under which the
    /// allowances of the spec would restrict nothing. The launch reads the
    /// global policy before it forges or creates anything, whether the spec
    /// allows hosts or not, and fails with [`Error::OpenPolicy`];
    /// [`SandboxSpec::check`] fails the same way.
    ///
    /// The option refuses that rule and promises nothing more: what the
    /// allowances of a sandbox let through under another global policy was
    /// not measured, and the user may change the global policy once the
    /// sandbox runs.
    ///
    /// ```no_run
    /// # async fn run(client: docker_sandbox::Client) -> docker_sandbox_blueprint::Result<()> {
    /// use docker_sandbox_blueprint::prelude::*;
    ///
    /// let spec = SandboxSpec::agent(Agent::Shell)
    ///     .with_network_allow(["api.example.com"])
    ///     .with_open_policy_refused();
    /// let lease = match spec.launch(&client, "job-42", &Keys::new()).await {
    ///     // Nothing was created: the error names the global rule,
    ///     // `default-allow-all` on a daemon left as installed.
    ///     Err(Error::OpenPolicy { .. }) => return Ok(()),
    ///     launched => launched?,
    /// };
    /// lease.shutdown().await?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn with_open_policy_refused(mut self) -> Self {
        self.network.refuse_open_policy = true;
        self
    }

    /// The mixin of the network rules of the spec, if it names any. Its
    /// rules apply from the creation of the sandbox, the install commands of
    /// every kit included, and go with it.
    pub(crate) fn network_mixin(&self) -> Result<Option<Mixin>> {
        // The HTTP rules are applied by the launch, not by the mixin.
        if self.network.allow.is_empty() && self.network.deny.is_empty() {
            return Ok(None);
        }
        let mut descriptor = KitDescriptor::mixin("Network rules")
            .with_description("The network rules of a sandbox spec");
        if !self.network.allow.is_empty() {
            descriptor = descriptor.with_network_allow(self.network.allow.clone());
        }
        if !self.network.deny.is_empty() {
            descriptor = descriptor.with_network_deny(self.network.deny.clone());
        }
        Mixin::new(NETWORK_MIXIN, descriptor)
            .map(Some)
            .map_err(Error::from)
    }

    /// The refusals of `network`, every host of it read as a host pattern.
    pub(crate) fn refusals(&self) -> Result<Vec<HostPattern>> {
        for host in &self.network.allow {
            HostPattern::parse(host.as_str())
                .map_err(|error| invalid(format!("network.allow: {error}")))?;
        }
        self.network
            .deny
            .iter()
            .map(|host| {
                HostPattern::parse(host.as_str())
                    .map_err(|error| invalid(format!("network.deny: {error}")))
            })
            .collect()
    }

    /// Checks that no refusal covers a host a key of the spec goes to or an
    /// MCP server is reached at.
    pub(crate) fn check_reach(&self) -> Result<()> {
        let deny = self.refusals()?;
        let mut reached: Vec<(String, u16, String)> = Vec::new();
        for key in &self.keys {
            for host in key.hosts() {
                let (host, port) = authority(host, 443);
                reached.push((host.to_owned(), port, format!("the key {}", key.env())));
            }
        }
        for server in &self.mcp {
            if let Some(url) = server.url() {
                let (scheme, rest) = url.split_once("://").unwrap_or(("https", url));
                let default = if scheme == "http" { 80 } else { 443 };
                let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
                let (host, port) = authority(host, default);
                reached.push((
                    host.to_owned(),
                    port,
                    format!("the MCP server {}", server.name()),
                ));
            }
        }
        for pattern in &deny {
            if let Some((host, port, what)) = reached
                .iter()
                .find(|(host, port, _)| covers(pattern, host, *port))
            {
                return Err(invalid(format!(
                    "network.deny: {pattern} refuses {host}:{port}, where {what} goes; a \
                     refusal wins over any allowance"
                )));
            }
        }
        Ok(())
    }

    /// The name of the global rule of the daemon that allows every host, if
    /// one does, read only when the spec allows hosts or refuses an open
    /// policy.
    ///
    /// # Errors
    ///
    /// [`Error::OpenPolicy`] when the spec refuses an open policy and such a
    /// rule exists, [`Error::Client`] when the policy cannot be read.
    pub(crate) async fn open_policy(&self, client: &Client) -> Result<Option<String>> {
        if !self.network.allows() && !self.network.refuse_open_policy {
            return Ok(None);
        }
        let rules = client.policy().rules().await?;
        let open = rules
            .rules
            .into_iter()
            .find(|rule| {
                rule.decision == Decision::Allow
                    && rule.scope.as_deref() == Some("global")
                    && rule.resource_type.as_deref() == Some("network")
                    && rule.resources.iter().any(|resource| resource == "**")
            })
            .map(|rule| rule.name);
        match open {
            Some(rule) if self.network.refuse_open_policy => Err(Error::OpenPolicy { rule }),
            open => Ok(open),
        }
    }

    /// The network rules of a launch, with a warning when the global policy
    /// of the daemon allows every host: the allowances of the spec then
    /// restrict nothing.
    ///
    /// # Errors
    ///
    /// As [`SandboxSpec::open_policy`].
    pub(crate) async fn network_report(&self, client: &Client) -> Result<NetworkReport> {
        let warning = self.open_policy(client).await?.map(|rule| {
            format!(
                "the global rule {rule} of the daemon allows every host: the allowances of the \
                 spec restrict nothing, only its refusals keep the sandbox from a host"
            )
        });
        Ok(NetworkReport {
            allow: self.network.allow.clone(),
            deny: self.network.deny.clone(),
            http_allow: self
                .network
                .http_allow
                .iter()
                .map(HttpRule::report)
                .collect(),
            http_deny: self
                .network
                .http_deny
                .iter()
                .map(HttpRule::report)
                .collect(),
            warning,
        })
    }
}

#[cfg(test)]
mod tests {
    use docker_sandbox_kit::{Agent, McpServer};

    use super::*;
    use crate::key::KeySpec;
    use crate::spec::broken;

    /// A claude spec.
    fn claude() -> SandboxSpec {
        SandboxSpec::agent(Agent::Claude)
    }

    #[test]
    fn refusals_never_cover_a_host_the_sandbox_needs() {
        let key = claude()
            .with_key(KeySpec::for_hosts("ACME_TOKEN", ["api.acme.example"]))
            .with_network_deny(["*.acme.example"]);
        assert_eq!(
            broken(&key),
            "network.deny: *.acme.example refuses api.acme.example:443, where the key ACME_TOKEN \
             goes; a refusal wins over any allowance"
        );
        let host = claude()
            .with_mcp(McpServer::host("tools", 47813))
            .with_network_deny(["host.docker.internal:47813"]);
        assert!(broken(&host).contains("where the MCP server tools goes"));
        let remote = claude()
            .with_mcp(McpServer::remote("docs", "http://mcp.example.com/mcp"))
            .with_network_deny(["mcp.example.com:80"]);
        assert!(broken(&remote).contains("refuses mcp.example.com:80"));
        // Another port, or another host, is not covered.
        claude()
            .with_mcp(McpServer::remote(
                "docs",
                "https://mcp.example.com:8443/mcp",
            ))
            .with_mcp(McpServer::stdio("files", "mcp-fs"))
            .with_network_deny(["mcp.example.com:443", "*.pastebin.com"])
            .with_network_allow(["**"])
            .prepare()
            .unwrap();
        let allow = claude().with_network_allow(["api.example.com/v1"]);
        assert!(broken(&allow).starts_with("network.allow: invalid host pattern"));
        assert!(broken(&claude().with_network_deny(["*"])).starts_with("network.deny: "));
    }

    #[test]
    fn the_network_rules_are_a_mixin() {
        assert!(claude().network_mixin().unwrap().is_none());
        let mixin = claude()
            .with_network_allow(["api.example.com"])
            .network_mixin()
            .unwrap()
            .unwrap();
        assert_eq!(mixin.reference(), NETWORK_MIXIN);
        let deny = claude()
            .with_network_deny(["*.pastebin.com"])
            .network_mixin()
            .unwrap()
            .unwrap();
        assert_eq!(deny.name(), "docker-sandbox-network");
    }
}
