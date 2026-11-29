//! The environment `sbx run` gives an agent session from the host.
//!
//! `sandboxd` starts the agent with the environment of the session request
//! only, and the CLI fills it from the host (`run --name` in the `sessions`
//! suite of the audit): the terminal type, so that the agent draws its
//! interface with the right capabilities and colors; the time zone, which is
//! UTC otherwise; and the desktop session of the host as `SBX_HOST_*`
//! variables, through which the sandbox reaches it (opening a URL in the host
//! browser). Reading them is no business of the library: the examples pass
//! [`session_env`] to `AgentSessionSpec::with_envs`.
//!
//! [`RunArgs`] reads what follows the name of an agent example on its
//! command line, as `sbx run AGENT [PATH] [-- AGENT_ARGS...]` reads it.

use anyhow::{Context, Result, bail};

/// Variables of the terminal, passed as they are.
const TERMINAL: &[&str] = &["TERM", "COLORTERM"];

/// Variables of the desktop session, passed as `SBX_HOST_<NAME>`.
const DESKTOP: &[&str] = &[
    "DBUS_SESSION_BUS_ADDRESS",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XAUTHORITY",
    "XDG_RUNTIME_DIR",
];

/// Zone file of the host, read when `TZ` is not set.
const LOCALTIME: &str = "/etc/localtime";

/// What follows the name of an agent example on its command line, as for
/// `sbx run AGENT [PATH] [-- AGENT_ARGS...]`.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RunArgs {
    /// Host directory the agent works on, as a real path, mounted read-write
    /// at that path. Without one, the agent works in the filesystem of the
    /// sandbox.
    pub workspace: Option<String>,
    /// Arguments of the agent: options added to its default command, or a
    /// prompt in its place.
    pub agent_args: Vec<String>,
}

impl RunArgs {
    /// Reads the command line of the program.
    ///
    /// # Errors
    ///
    /// Fails when the workspace does not exist, or when more than one path
    /// comes before `--`.
    pub fn from_command_line() -> Result<Self> {
        Self::parse(std::env::args().skip(1))
    }

    /// Reads `[PATH] [-- AGENT_ARGS...]` from `words`.
    fn parse(words: impl IntoIterator<Item = String>) -> Result<Self> {
        let mut words = words.into_iter();
        let mut run = Self::default();
        while let Some(word) = words.next() {
            if word == "--" {
                run.agent_args = words.collect();
                break;
            }
            if run.workspace.is_some() {
                bail!("one workspace at most, then `--` and the arguments of the agent");
            }
            let dir = std::fs::canonicalize(&word).with_context(|| format!("workspace {word}"))?;
            run.workspace = Some(dir.display().to_string());
        }
        Ok(run)
    }
}

/// `TERM`, `COLORTERM` and `TZ`, and the desktop session as `SBX_HOST_*`
/// variables, as far as the host has them.
#[must_use]
pub fn session_env() -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = TERMINAL
        .iter()
        .filter_map(|name| var(name).map(|value| ((*name).to_owned(), value)))
        .collect();
    if let Some(zone) = time_zone() {
        env.push(("TZ".to_owned(), zone));
    }
    env.extend(
        DESKTOP
            .iter()
            .filter_map(|name| var(name).map(|value| (format!("SBX_HOST_{name}"), value))),
    );
    env
}

/// The time zone of the host as a POSIX `TZ` rule: `$TZ`, else the rule that
/// ends the zone file of the host (`TZif` version 2 and later), daylight saving
/// time included.
fn time_zone() -> Option<String> {
    var("TZ").or_else(|| {
        let zone_file = std::fs::read(LOCALTIME).ok()?;
        tz_rule(&zone_file)
    })
}

/// The POSIX `TZ` rule of a `TZif` file: its last line, from version 2 on.
fn tz_rule(zone_file: &[u8]) -> Option<String> {
    let version = *zone_file.strip_prefix(b"TZif")?.first()?;
    if version < b'2' {
        return None;
    }
    let text = zone_file.strip_suffix(b"\n")?;
    let start = text.iter().rposition(|&b| b == b'\n')? + 1;
    let rule = std::str::from_utf8(&text[start..]).ok()?;
    (!rule.is_empty()).then(|| rule.to_owned())
}

/// The value of the environment variable `name`, when set and not empty.
fn var(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `words` as owned strings.
    fn words(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    #[test]
    fn a_workspace_and_agent_arguments_are_read_as_sbx_run_reads_them() {
        let dir = std::env::temp_dir();
        let path = dir.display().to_string();
        let canonical = std::fs::canonicalize(&dir).unwrap().display().to_string();

        assert_eq!(RunArgs::parse(words(&[])).unwrap(), RunArgs::default());
        let run = RunArgs::parse(words(&[&path, "--", "-p", "fix the build"])).unwrap();
        assert_eq!(run.workspace.as_deref(), Some(canonical.as_str()));
        assert_eq!(run.agent_args, ["-p", "fix the build"]);
        let run = RunArgs::parse(words(&["--", "--continue"])).unwrap();
        assert_eq!(run.workspace, None);
        assert_eq!(run.agent_args, ["--continue"]);

        assert!(RunArgs::parse(words(&["/zz-docker-sandbox-examples-none"])).is_err());
        assert!(RunArgs::parse(words(&[&path, &path])).is_err());
    }

    #[test]
    fn the_zone_rule_is_the_last_line_of_a_version_2_file() {
        let mut zone_file = b"TZif2".to_vec();
        zone_file.extend_from_slice(&[0; 40]);
        zone_file.extend_from_slice(b"\nCET-1CEST,M3.5.0,M10.5.0/3\n");
        assert_eq!(
            tz_rule(&zone_file).as_deref(),
            Some("CET-1CEST,M3.5.0,M10.5.0/3")
        );
        assert_eq!(tz_rule(b"TZif\0\nUTC0\n"), None, "version 1 has no rule");
        assert_eq!(tz_rule(b"not a zone file\n"), None);
    }
}
