//! The task the unattended examples give an agent, and the printing of its
//! output.
//!
//! None of this is the library. [`write_project`] writes, on the host, a
//! small project whose test suite fails (`calc`, in `common/task/`), and a
//! pristine copy to compare with afterwards; the examples mount both in the
//! sandbox. [`AgentOutput`] prints what an agent writes while it works
//! without a terminal: text as it comes, and one line per event when the
//! agent streams JSON lines.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use docker_sandbox::exec::OutputStream;
use docker_sandbox_kit::HeadlessOutput;
use serde_json::Value;

/// Files of the task, written on the host.
const TASK: &[(&str, &str, u32)] = &[
    ("calc.sh", include_str!("../task/calc.sh"), 0o755),
    ("test.sh", include_str!("../task/test.sh"), 0o755),
    ("README.md", include_str!("../task/README.md"), 0o644),
];

/// Prompt of the task.
pub const DEFAULT_PROMPT: &str = "The test suite of this project fails: run `sh test.sh` to see \
     it. Fix the bug in calc.sh so that every test passes, without changing test.sh. Then run \
     `sh test.sh` again to confirm, and summarize the fix in one sentence.";

/// Longest summary printed for one streamed event.
const SUMMARY_CHARS: usize = 300;

/// Where the task of each run is written, in the target directory of the
/// examples.
const RESULTS: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/../target/automation");

/// Writes the task for the run `name` under
/// `examples/target/automation/<name>/`, and returns the real paths of the
/// project and of its pristine copy.
///
/// The paths are real (`canonicalize`d), as a workspace must be given: it is
/// mounted at that path, and a `..` in it names nothing inside the sandbox.
///
/// # Errors
///
/// Fails when the files cannot be written.
pub fn write_project(name: &str) -> Result<(String, String)> {
    let run_dir = PathBuf::from(RESULTS).join(name);
    let (project, original) = (run_dir.join("calc"), run_dir.join("calc.orig"));
    write_task(&project)?;
    write_task(&original)?;
    Ok((canonical(&project)?, canonical(&original)?))
}

/// Writes the task into the host directory `dir`, created when missing.
fn write_task(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| dir.display().to_string())?;
    for (file, contents, mode) in TASK {
        let file = dir.join(file);
        std::fs::write(&file, contents).with_context(|| file.display().to_string())?;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(*mode))?;
    }
    Ok(())
}

/// The real path of `path`.
fn canonical(path: &Path) -> Result<String> {
    let real = std::fs::canonicalize(path).with_context(|| path.display().to_string())?;
    Ok(real.display().to_string())
}

/// Prints the output of an agent run without a terminal, chunk by chunk, as
/// the execution relays it: its standard error as it is, its standard output
/// as it is for text, one summary line per event for JSON lines.
#[derive(Debug)]
pub struct AgentOutput {
    /// What the agent writes on its standard output.
    format: HeadlessOutput,
    /// The start of a JSON line whose end has not come yet.
    pending: Vec<u8>,
}

impl AgentOutput {
    /// A printer for an agent whose standard output is `format`.
    #[must_use]
    pub fn new(format: HeadlessOutput) -> Self {
        Self {
            format,
            pending: Vec::new(),
        }
    }

    /// Prints `data`, a chunk the agent wrote on `stream`.
    ///
    /// # Errors
    ///
    /// Fails when the terminal cannot be written.
    pub fn print(&mut self, stream: OutputStream, data: &[u8]) -> Result<()> {
        let mut stdout = std::io::stdout();
        match (stream, self.format) {
            (OutputStream::Stdout, HeadlessOutput::JsonLines) => {
                self.pending.extend_from_slice(data);
                while let Some(end) = self.pending.iter().position(|&b| b == b'\n') {
                    let line: Vec<u8> = self.pending.drain(..=end).collect();
                    if let Some(summary) = summarize(&line) {
                        stdout.write_all(summary.as_bytes())?;
                    }
                }
            }
            // Text, and any format the profile may name later, printed as it
            // comes.
            (OutputStream::Stdout, _) => stdout.write_all(data)?,
            (OutputStream::Stderr, _) => std::io::stderr().write_all(data)?,
        }
        stdout.flush()?;
        Ok(())
    }

    /// Prints what remains once the output has ended: a last JSON line
    /// without its line feed.
    ///
    /// # Errors
    ///
    /// Fails when the terminal cannot be written.
    pub fn finish(self) -> Result<()> {
        if let Some(summary) = summarize(&self.pending) {
            std::io::stdout().write_all(summary.as_bytes())?;
        }
        Ok(())
    }
}

/// One line summarizing a JSON event of an agent, or the line itself when it
/// is not JSON. The fields read are those the agents document for their
/// streamed output: `type` and `subtype`, a `message` with content blocks of
/// `text` or `tool_use`, an `item` with a `text`, and the final `result`.
fn summarize(line: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(line);
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let Ok(event) = serde_json::from_str::<Value>(text) else {
        return Some(format!("{text}\n"));
    };
    let kind = event["type"].as_str().unwrap_or("event");
    let mut parts = Vec::new();
    if let Some(subtype) = event["subtype"].as_str() {
        parts.push(subtype.to_owned());
    }
    if let Some(blocks) = event.pointer("/message/content").and_then(Value::as_array) {
        for block in blocks {
            match block["type"].as_str() {
                Some("text") => parts.extend(block["text"].as_str().map(str::to_owned)),
                Some("tool_use") => {
                    parts.push(format!("tool {}", block["name"].as_str().unwrap_or("?")));
                }
                _ => {}
            }
        }
    }
    for pointer in ["/item/text", "/text", "/result"] {
        if let Some(value) = event.pointer(pointer).and_then(Value::as_str) {
            parts.push(value.to_owned());
        }
    }
    let summary: String = parts
        .join(" · ")
        .replace('\n', " ")
        .chars()
        .take(SUMMARY_CHARS)
        .collect();
    Some(format!("[{kind}] {summary}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streamed_events_are_summarized() {
        let assistant = br#"{"type":"assistant","message":{"content":[{"type":"text","text":"Running the tests"},{"type":"tool_use","name":"Bash"}]}}"#;
        assert_eq!(
            summarize(assistant).as_deref(),
            Some("[assistant] Running the tests · tool Bash\n")
        );
        let result = br#"{"type":"result","subtype":"success","result":"Fixed sub."}"#;
        assert_eq!(
            summarize(result).as_deref(),
            Some("[result] success · Fixed sub.\n")
        );
        assert_eq!(summarize(b"plain text").as_deref(), Some("plain text\n"));
        assert_eq!(summarize(b"  \n"), None);
    }
}
