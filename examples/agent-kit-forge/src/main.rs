//! The arguments of the `claude` kit chosen without the `sbx` CLI, and MCP
//! servers given to Claude Code by a mixin: the same sandbox as
//! [`agent-kit-args`](../../agent-kit-args/src/main.rs), from a package forged
//! through the socket alone.
//!
//! A program that runs Claude Code with a model of its choice and tools of
//! its own writes its package this way: rebuilt from the published image of
//! the kit in about a second, without the CLI, its arguments and its MCP
//! servers checked before anything is created, and the tokens of those
//! servers given to each sandbox at its creation.
//!
//! # The forge
//!
//! `KitForge` rebuilds the kit from its published image: the daemon pulls and
//! exports it, and the descriptor of the kit is read from the image. The
//! values given with `KitForge::with_arg` are checked as the CLI checks them,
//! against the values or the pattern the kit declares: a value the kit
//! refuses, or an argument it does not declare, is an error before anything
//! is created. They are then substituted in the commands of the kit and set
//! in its variables: the sandbox gets `CLAUDE_MODEL` and
//! `CLAUDE_REASONING_EFFORT`, and the install command of the kit writes them
//! into `~/.claude/settings.json`.
//!
//! # The MCP servers
//!
//! The MCP server of the examples is served by this program on a loopback
//! port of the host. `Mixin::mcp` registers it in Claude Code at install time
//! (`claude mcp add`, inside the sandbox): no file is written on the host and
//! nothing is registered with the daemon. Its bearer token, random and
//! different at every run, is given at creation in the variable the server
//! names; Claude Code keeps a reference to that variable, which it reads when
//! it connects. The example then sends, from inside the sandbox, the
//! `initialize` request Claude Code sends, to the URL and with the header it
//! registered, and checks that the server received the token. The mixin also
//! registers a remote server, whose bearer is read from a variable of the
//! sandbox, and a stdio server, a Python program Claude Code would start in
//! the sandbox: the example reads the registration of the first, never calls
//! it, and starts the second as Claude Code would. The servers are plain
//! data: the example prints them in the JSON form a program in another
//! language declares them in.
//!
//! # Credentials
//!
//! The kit is resolved as the CLI resolves it, the order of its effective
//! capabilities included: the daemon authorizes the credential it declares,
//! `anthropic`, as for a sandbox the CLI creates, and the proxy would write
//! the credential stored for it into the requests of the agent. The example
//! never starts Claude, so that none is sent.
//!
//! # What the example does
//!
//! 1. It connects to the daemon, and lists the agents `sbx` knows.
//! 2. It serves the MCP tools of the examples on a loopback port of the host,
//!    to requests carrying a dummy token, and declares the three servers
//!    Claude Code gets: that one, a remote one and a stdio one.
//! 3. It forges the package: the `claude` kit rebuilt from its image, with
//!    `model=claude-haiku-5-5` and `reasoningEffort=low`, and the mixin of
//!    the servers.
//! 4. It creates the sandbox, the tokens of the servers in its variables.
//! 5. It keeps the sandbox running and reads both values of the arguments, in
//!    its environment and in the settings of Claude Code.
//! 6. It sends, from inside the sandbox, the request Claude Code would send to
//!    the server of the host, and checks that the server received the token.
//! 7. It reads the registration of the remote server, and starts the stdio
//!    server as Claude Code would.
//! 8. It deletes the sandbox, also when a step fails or Ctrl-C is pressed.
//!
//! # Running it
//!
//! ```sh
//! just example agent-kit-forge
//! ```

use anyhow::{Context, Result, anyhow, ensure};
use docker_sandbox::Client;
use docker_sandbox::exec::ExecSpec;
use docker_sandbox::sandbox::Sandbox;
use docker_sandbox_kit::{Agent, KitForge, McpServer, Mixin};
use example_common::mcp::{HttpServer, dummy_token};
use serde_json::Value;

/// Where the package is written. It is forged again at every run: its mixin
/// holds the port the server of this run listens on.
const OUTPUT: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../target/forged/agent-kit-forge"
);

/// The model chosen for the sandbox.
const MODEL: &str = "claude-haiku-5-5";

/// The effort chosen for the sandbox.
const EFFORT: &str = "low";

/// The name Claude Code knows the MCP server of the examples under.
const SERVER: &str = "example-tools";

/// The remote MCP server registered beside it, in a reserved domain: never
/// called.
const REMOTE: &str = "https://mcp.example.com/mcp";

/// The variable of the sandbox holding the bearer of the remote server.
const REMOTE_TOKEN: &str = "EXAMPLE_DOCS_TOKEN";

/// Prints the type and URL Claude Code registered for the server named in
/// its first argument, and whether its bearer is a reference to the variable
/// named in the second.
const REGISTERED: &str = r#"
import json, sys
server = json.load(open("/home/agent/.claude.json"))["mcpServers"][sys.argv[1]]
bearer = server.get("headers", {}).get("Authorization") == "Bearer ${%s}" % sys.argv[2]
print(server["type"], server["url"], bearer)
"#;

/// The name Claude Code knows the stdio server of the example under.
const STDIO: &str = "example-files";

/// A stdio MCP server, run by `python3 -c`: it answers `initialize`, and
/// `-32601` to anything else.
const STDIO_SERVER: &str = r#"
import json, sys
for line in sys.stdin:
    message = json.loads(line)
    if "id" not in message:
        continue
    if message.get("method") == "initialize":
        answer = {"result": {"protocolVersion": "2025-03-26", "capabilities": {},
                             "serverInfo": {"name": "example-files", "version": "0.0.0"}}}
    else:
        answer = {"error": {"code": -32601, "message": "method not found"}}
    print(json.dumps({"jsonrpc": "2.0", "id": message["id"], **answer}), flush=True)
"#;

/// Starts the stdio server named in its argument with the command Claude
/// Code registered for it, as Claude Code would, sends it `initialize`, and
/// prints the type of the registration and the name the server answers with.
const START_STDIO: &str = r#"
import json, subprocess, sys
server = json.load(open("/home/agent/.claude.json"))["mcpServers"][sys.argv[1]]
request = {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
    "protocolVersion": "2025-03-26", "capabilities": {},
    "clientInfo": {"name": "agent-kit-forge", "version": "0.0.0"}}}
process = subprocess.run([server["command"], *server["args"]], input=json.dumps(request) + "\n",
                         capture_output=True, text=True, timeout=30)
print(server["type"], json.loads(process.stdout)["result"]["serverInfo"]["name"])
"#;

/// Sends, from inside the sandbox, the `initialize` request of an MCP client
/// to the URL and with the headers Claude Code registered for the server
/// named in its argument, their references to variables read as Claude Code
/// reads them, and prints the status of the answer.
const INITIALIZE: &str = r#"
import json, os, sys, urllib.request
server = json.load(open("/home/agent/.claude.json"))["mcpServers"][sys.argv[1]]
body = {"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
    "protocolVersion": "2025-03-26", "capabilities": {},
    "clientInfo": {"name": "agent-kit-forge", "version": "0.0.0"}}}
headers = {k: os.path.expandvars(v) for k, v in server.get("headers", {}).items()}
headers.update({"Content-Type": "application/json", "Accept": "application/json, text/event-stream"})
request = urllib.request.Request(server["url"], json.dumps(body).encode(), headers)
print(server["type"], server["url"], urllib.request.urlopen(request, timeout=30).status)
"#;

#[tokio::main]
async fn main() -> Result<()> {
    // Step 1: the client. It finds the socket of the daemon of the current
    // user, checks that the daemon speaks a supported API version, and is
    // cheap to clone: one client serves the whole program.
    let client = Client::connect()
        .await
        .context("cannot reach sandboxd: is Docker Sandboxes (sbx) installed and running?")?;
    let health = client.health();
    eprintln!(
        "step 1: connected to sandboxd {} (API {})",
        health.version, health.api_version
    );
    // `Agent` names the agents `sbx` knows, each with its published kit and
    // its profile: the keys it takes and how it runs without a terminal.
    let known: Vec<&str> = Agent::ALL.iter().map(|agent| agent.name()).collect();
    println!("the agents sbx knows: {}", known.join(", "));

    // Step 2: the MCP servers. The server of the host is served by this
    // program until `http` is dropped, to requests carrying its token: a
    // dummy one, random and made for this run.
    let token = dummy_token();
    let http = HttpServer::start(&token).await?;
    // The server the sandbox reaches on the loopback of the host, through
    // `host.docker.internal`.
    let tools = McpServer::host(SERVER, http.port());
    println!(
        "MCP server listening on {}, given to Claude Code as {} at {}",
        http.url(),
        tools.name(),
        tools.url().unwrap_or_default()
    );
    // A remote server, called by the agent itself. A dummy bearer here; for a
    // real key, the placeholder of a `ProxiedKey` for its host, so that the
    // sandbox never holds the key.
    let docs = McpServer::remote("example-docs", REMOTE).with_bearer_env(REMOTE_TOKEN);
    // A server Claude Code starts in the sandbox, here a program given to
    // `python3 -c`.
    let files = McpServer::stdio(STDIO, "python3").with_args(["-c", STDIO_SERVER]);
    // The servers are plain data, serialized as a program in another
    // language would declare them.
    for server in [&tools, &docs] {
        println!("declared as JSON: {}", serde_json::to_string(server)?);
    }
    eprintln!("step 2: three MCP servers declared");

    // Step 3: the package. The published kit of the claude agent, rebuilt
    // from its image, its arguments given as `--kit-arg` gives them, and the
    // mixin that registers the servers in Claude Code and allows the hosts
    // of those reached at a URL. `Mixin::mcp` refuses a server it cannot
    // register, before anything is pulled.
    let agent = Agent::Claude;
    eprintln!(
        "step 3: forging the package: {} rebuilt from its image, with model={MODEL} and \
         reasoningEffort={EFFORT}",
        agent.reference()
    );
    let package = KitForge::agent(client.clone(), agent)
        .with_arg("model", MODEL)
        .with_arg("reasoningEffort", EFFORT)
        .with_mixin(Mixin::mcp(agent, [tools.clone(), docs.clone(), files])?)
        .forge(OUTPUT)
        .await?;
    // The artifact of the base kit, as the CLI would send it: the arguments
    // the kit declares, and the values resolved for this package.
    let artifact = package
        .kit_artifacts()
        .into_iter()
        .next()
        .context("the package has no kit")?;
    println!(
        "the kit declares the arguments {}; their values: {}",
        names(&artifact["args"]),
        artifact["v3ArgValues"]
    );

    // Step 4: the sandbox. Its name is unique to this run, so that two runs
    // never meet. The token of the server of the host goes in the variable
    // the server names, which Claude Code reads when it connects: the
    // sandbox holds it, since the proxy rewrites no request to the host,
    // which is why it is random and its own. The bearer of the remote
    // server is a dummy too.
    let name = format!("example-kit-forge-{}", std::process::id());
    let token_env = tools
        .token_env()
        .context("a server of the host takes a token")?;
    let request = package
        .request(&name)?
        .with_env(token_env, &token)
        .with_env(REMOTE_TOKEN, dummy_token());
    eprintln!("step 4: creating sandbox {name}");
    let created = package.create_with(&client, &request).await?;
    if !created.withheld.is_empty() {
        // The kit declares these credentials, and the daemon gives the
        // sandbox none of their values. The example never starts Claude, so
        // it needs none.
        eprintln!(
            "the daemon withholds the credentials the kit declares: {}",
            created.withheld.join(", ")
        );
    }
    let sandbox = client.sandbox(created.name);

    // Steps 5 to 7, until they end or until Ctrl-C. Whatever happens, the
    // program goes on to step 8: a sandbox left behind would stay on the
    // daemon of the user.
    let outcome = tokio::select! {
        outcome = work(&sandbox, &http, &docs) => outcome,
        _ = tokio::signal::ctrl_c() => Err(anyhow!("interrupted")),
    };

    // Step 8: the deletion, stopped first if it runs. The tokens go with the
    // sandbox: they were its own.
    eprintln!("step 8: deleting sandbox {name}");
    let deleted = sandbox.force_delete().await;
    outcome?;
    deleted?;
    Ok(())
}

/// Steps 5 to 7: keeps `sandbox` running, reads the values of the arguments,
/// then checks the servers Claude Code got.
async fn work(sandbox: &Sandbox, http: &HttpServer, docs: &McpServer) -> Result<()> {
    // The daemon stops a sandbox about 30 seconds after its last session
    // closes: the guard holds one for as long as the function runs.
    let _running = sandbox.ensure_running().await?;

    // Step 5: the arguments. The kit sets each in the variable it names:
    // `printenv` prints their values, one per line, in the order asked.
    let env = sandbox
        .exec(&ExecSpec::new([
            "printenv",
            "CLAUDE_MODEL",
            "CLAUDE_REASONING_EFFORT",
        ]))
        .await?
        .check()?
        .stdout;
    let env: Vec<&str> = env.lines().collect();
    ensure!(env == [MODEL, EFFORT], "unexpected environment: {env:?}");
    println!("environment of the sandbox: CLAUDE_MODEL={MODEL}, CLAUDE_REASONING_EFFORT={EFFORT}");

    // Only the two fields the install command writes from the arguments
    // are read from the settings.
    let settings = sandbox
        .read_file("/home/agent/.claude/settings.json")
        .await?;
    let settings: Value = serde_json::from_slice(&settings).context("settings.json is JSON")?;
    ensure!(
        settings["model"] == MODEL && settings["effortLevel"] == EFFORT,
        "unexpected settings: model {}, effortLevel {}",
        settings["model"],
        settings["effortLevel"]
    );
    println!("~/.claude/settings.json: model {MODEL}, effortLevel {EFFORT}");
    eprintln!("step 5: the arguments of the kit reached the sandbox");

    // Steps 6 and 7: the servers.
    check_server(sandbox, http).await?;
    check_registrations(sandbox, docs).await?;
    Ok(())
}

/// Step 6: checks that Claude Code got the MCP server of the mixin, and that
/// the server is reached from the sandbox with the token given at creation,
/// without starting Claude.
async fn check_server(sandbox: &Sandbox, http: &HttpServer) -> Result<()> {
    // The request Claude Code sends first, built from what it registered in
    // `~/.claude.json`: a status 200 means the URL and the header it holds
    // reach the server.
    let answered = sandbox
        .exec(&ExecSpec::new(["python3", "-c", INITIALIZE, SERVER]))
        .await?
        .check()?
        .stdout;
    println!(
        "~/.claude.json registers {SERVER}, which answers: {}",
        answered.trim()
    );
    ensure!(
        answered.trim().ends_with(" 200"),
        "the server did not answer the registered request"
    );
    // The server counts the requests with and without its token: every
    // request of the sandbox carried it.
    ensure!(
        http.authorized() > 0 && http.refused() == 0,
        "the server received {} requests with its token, {} without",
        http.authorized(),
        http.refused()
    );
    println!(
        "the server received the token given at creation ({} request)",
        http.authorized()
    );
    eprintln!("step 6: {SERVER} reached from the sandbox with its token");
    Ok(())
}

/// Step 7: checks the registrations of the remote server, never called, and
/// of the stdio server, started as Claude Code would start it.
async fn check_registrations(sandbox: &Sandbox, docs: &McpServer) -> Result<()> {
    // The remote server is read, never called: its URL is in a reserved
    // domain, and its bearer a reference to the variable, not its value.
    let registered = sandbox
        .exec(&ExecSpec::new([
            "python3",
            "-c",
            REGISTERED,
            docs.name(),
            REMOTE_TOKEN,
        ]))
        .await?
        .check()?
        .stdout;
    ensure!(
        registered.trim() == format!("http {REMOTE} True"),
        "unexpected registration of {}: {}",
        docs.name(),
        registered.trim()
    );
    println!(
        "~/.claude.json registers {} at {REMOTE}, its bearer read from {REMOTE_TOKEN}",
        docs.name()
    );
    // The stdio server runs in the sandbox, started with the command Claude
    // Code registered: its answer to `initialize` names it.
    let started = sandbox
        .exec(&ExecSpec::new(["python3", "-c", START_STDIO, STDIO]))
        .await?
        .check()?
        .stdout;
    ensure!(
        started.trim() == format!("stdio {STDIO}"),
        "unexpected stdio server: {}",
        started.trim()
    );
    println!("~/.claude.json registers {STDIO}, started as Claude Code would: it answers");
    eprintln!("step 7: the remote and stdio servers registered in Claude Code");
    Ok(())
}

/// Step 3: the names of the argument declarations `args`, comma-separated.
fn names(args: &Value) -> String {
    args.as_object()
        .map(|declared| declared.keys().cloned().collect::<Vec<_>>().join(", "))
        .unwrap_or_default()
}
