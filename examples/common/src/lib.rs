//! What the docker-sandbox examples share: what is not the library.
//!
//! Each example is a tutorial: it writes every call to the crates itself,
//! from the connection to the deletion of its sandbox, so that its reader
//! sees the code a program needs. What lives here is what an example needs
//! around those calls and that the library does not do:
//!
//! - [`mcp`] serves the MCP tools of the examples (standard input and output,
//!   streamable HTTP, with `rmcp`), registers them with the `sbx` CLI, which
//!   holds the registry of MCP servers, and checks a gateway from inside a
//!   sandbox with the `mcp-client` program;
//! - [`program`] builds a program of this workspace as a static binary for a
//!   sandbox and copies it there, [`program::install_tools`] the tools of
//!   `sandbox-tools`;
//! - [`terminal`] plugs the local terminal into an interactive execution, in
//!   raw mode, and [`host`] reads the environment `sbx run` gives an agent
//!   session from the host;
//! - [`task`] writes the project the unattended examples give an agent, and
//!   prints what the agent writes while it works.

pub mod host;
pub mod mcp;
pub mod program;
pub mod task;
pub mod terminal;
