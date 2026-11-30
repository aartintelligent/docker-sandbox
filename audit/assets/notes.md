## Observed behaviors (not inferable from the captures)

Measured on sbx v0.54.0 (api_version 0.52.0), checked again on v0.54.1 (same
API) by the live tests and the `shell-network` example. Check them again after
every `sbx` upgrade.

### Life cycle and sessions

- **A sandbox only stays running while a session is open.** `GET /sandbox/{name}/session`
  is a stream that never sends data; it keeps the sandbox running. About **30 s**
  after the last session is closed, the sandbox becomes `stopped` (measured: 32 s;
  a session held for 45 s kept it running).
- Before every action, the CLI chains `GET /sandbox/{name}/session` (open for the
  whole command) → `GET /sandbox/{name}` → `POST /sandbox/{name}/credentials` →
  `POST /sandbox/{name}/start` (idempotent when already running). A manager that
  drives long-lived sandboxes must **hold its own session**.
- Routes acting inside the VM answer `409 {"message":"sandbox \"X\" is not running"}`
  when the sandbox is stopped (`files`, `mounts`, port publication…).
- `DELETE /sandbox/{name}` expects `expected_id` (the id returned at creation) and
  `force=true|false` in the query string.

### Creation

- `POST /sandbox` (`Accept: application/x-ndjson`) answers with a stream:
  `{"progress": "…"}` lines, then one `{"result": {...}}` line.
- The body holds `kit_artifacts` (about 17 KB per kit), **assembled by the CLI**
  from the kit references (OCI resolution, manifests, capability selection). The
  daemon only builds the image (`sandbox-kit-assembled:<hash>`). Replaying a
  captured `kit_artifacts` works (tested).
- Without a workspace path there is no bind mount: the agent works in the
  container file system.
- `ssh_agent_socket_path` and `bindings_path` are **host** paths provided by the
  client. For the SSH agent, the daemon checks the protocol (it sends
  `SSH2_AGENTC_REQUEST_IDENTITIES`) and keeps the previous socket when the answer is
  invalid. Both fields are optional.
- A sandbox does not mix kit formats: a v3 kit (`# syntax=docker/sandbox-kit:3`,
  built by BuildKit) only accepts v3 mixins.
- Without `Accept: application/x-ndjson`, `POST /sandbox` answers `201` and
  the sandbox once it is created, with no stream.
- **A creation whose connection closes before its result** (`create-ab1-abandoned`,
  `create-ab2-abandoned`, `create-ab3-abandoned`: the stream cut 300 ms and
  1 s after the request, as a dropped future of the library cuts it; the same
  without the stream, and through `docker-sandbox` itself) is given up by the
  daemon: no sandbox is left (`inspect-ab1-after`, `404`). The network rules of
  its kits are left, scoped to its name (`kit:<name>`, `kit:<name>:deny`,
  `rules-ab-orphaned`), and `policy rm` refuses them ("managed by a kit and is
  recreated at sandbox create"). The next sandbox of that name gets them,
  whatever its kits: one created with the `shell` kit alone has the deny of the
  abandoned mixin applied by its proxy (`probe-ab3-orphan-deny`: `403` for the
  denied host, `502` for another). They go when that sandbox is removed
  (`rules-ab-after-rm`). A creation the daemon gives up itself, an install
  command that fails, leaves no rule (`rules-ifn-after`).
- A creation under the name of a sandbox that exists is refused with `409
  {"code":"sandbox_name_conflict"}` before any stream (`create-abc-taken`).

### Custom kits (mixins)

Tested end to end with `assets/kits/audit-mixin-v3` (a v3 mixin with a
`lifecycle@1` install command), then replayed **without the CLI**.

- **Format.** A v3 kit is a directory whose `spec.yaml` starts with
  `# syntax=docker/sandbox-kit:3` (`schemaVersion: "3"`, `kind: mixin|workload`,
  `capabilities: [...]`). A sandbox does not mix v3 with v1/v2 kits. In a mixin,
  `agent-context@1` requires a `filename` with an explicit directory.
- **No build for a declarative mixin.** No builder (`sbx kit builder status` stays
  "not created"), no BuildKit, no host Docker: the CLI packs the directory and the
  daemon assembles it.
- **Loading the source**: `POST /docker/images/load` (`application/octet-stream`),
  whose body is a deterministic **OCI image layout archive** (1970 timestamps):
  - `oci-layout`, `index.json` (annotation
    `org.opencontainers.image.ref.name = sbx-kit-src:spec-<hash>`);
  - a manifest annotated with `vnd.docker.sandbox.kit.descriptor` (the spec as
    JSON), `.capabilities`, `.schema-version` and `.built-by`;
  - a minimal config and **one layer** holding `usr/share/sandbox/kit/spec/kit.yaml`.

  The daemon stores the image as `sbx-kit-src:spec-<hash>`.
- **Creation**: `POST /sandbox` with `kits` = [base kit reference, mixin path] and
  one `kit_artifacts` entry per kit. For the mixin: `manifest` (including
  `template: sbx-kit-src:spec-<hash>`), `v3` (raw spec), `v3Effective` (normalized
  spec, commands as arrays), `v3Selection`, `commands` (install commands
  **wrapped by the CLI**: `env -i PATH=… HTTP_PROXY=… …`), `v3Digest` (digest of
  the loaded OCI manifest), `v3Reference` and `kitUsage` (`source_type: local-dir`).
- **The daemon assembles** a `sandbox-kit-assembled:<hash>` image (plus the
  `-kit-0`, `-kit-1` and `-template` tags), runs the `install` commands (logged in
  `/var/log/sbx-kits`), then caches the image: recreating the same composition does
  not read the source again.
- **When the source is missing** (and nothing is cached), the answer is still
  **HTTP 200**: the failure arrives in the ndjson stream as an
  `{"error": "… image is not cached locally: image \"sbx-kit-src:spec-…\" …"}`
  line. A client must read the stream until the `result` or the `error`.
- **Adding a mixin to a running sandbox** (`sbx kit add`): `POST /docker/images/load`,
  then **`POST /sandbox/{name}/swap-container`**
  `{docker_name_override, kit_artifacts, kit_refs}` →
  `201 {committed_image_id, container_id, docker_name}`. The daemon commits the
  current container to an image (`sandboxes-swap/<name>:<tag>`, removed with the
  sandbox) and recreates it with the longer kit list: same sandbox id, changes kept.
- **Replay without the CLI, verified**: an OCI archive and a `kit_artifacts`
  captured once → `POST /docker/images/load`, then `POST /sandbox` → the sandbox is
  created and the install command runs.
- `kit inspect --json` only gives a summary (8 fields): the full `kit_artifact` is
  only visible by capturing the CLI traffic.
- **Source directories are not needed for a replay**: the daemon resolves each
  mixin by its `sbx-kit-src:spec-<hash>` image, not by the `v3Reference` path
  (tested with two mixins, one of whose directories had been deleted).
- **Network rules of a mixin** (`assets/kits/audit-mixin-net`, a
  `network-policy@1` with `runtime.allow` and `runtime.deny`): the CLI copies
  them into the `caps.network` of the artifact and sends no policy request; the
  **daemon** creates them at `POST /sandbox`, as a policy of its own (`SOURCE
  kit` in `sbx policy ls`) holding an allow rule `kit:<sandbox>` (provenance
  `provisioned`) and a deny rule `kit:<sandbox>:deny`, both scoped to the
  sandbox and not editable, and removes them with the sandbox. The kit lock of
  the sandbox records them as `networkRuntimeAllow`, `networkRuntimeDeny` and
  their HTTP forms (`ANY <host>/**`). A package replayed through the socket alone
  gets the same rules (`create-x-from-package`, `policy-ls-x`).
- **Install-phase network rules in a mixin** (`install.allow`) are accepted on
  this daemon and recorded in the kit lock as `networkInstallAllow`; the CLI
  puts no `caps` in the artifact, the daemon reads the descriptor itself. The
  binary refuses them on another backend ("accepts only from the workload
  Kit").
- **Credentials of a mixin** (`assets/kits/audit-mixin-cred`, a
  `credential@1` with `apiKey.inject`): the CLI refuses a credential whose
  inject domain is not in the runtime allow list of the kit ("inject domain …
  is not in the network policy's runtime allow list"). A service `sbx` does not
  know is accepted. Without a binding in the bindings file of the host
  (`~/.config/sbx/credentials.yaml`), the credential is not injected: the CLI
  says so and creates the sandbox, even for a credential not marked
  `optional` (warnings only). A creation replayed through the socket answers
  `"withheld": ["<service>"]` in its `result`. The kit lock records
  `credentialsRuntime`. The artifact carries `credentials` and
  `optionalCredentials`; `kit inspect` shows the descriptor as the CLI reads
  it (`permissions.network`, `credentials`).
- **MCP from a mixin**: no dedicated capability is needed. Install and startup
  commands given `env: [MCP_GATEWAY_URL, MCP_SENTINEL_TOKEN_NAME]` get the
  gateway of the sandbox (`http://mcp-gateway.docker.internal/mcp`) and its
  sentinel token name (`assets/kits/audit-mixin-mcp`). Startup commands run on
  `POST /sandbox/{name}/start`: a sandbox created through the socket runs them
  once it is started, as `Sandbox::ensure_running` does.
- **MCP servers registered in the agent** (measured by hand on the kits
  `claude` 2.1.332, `copilot` 1.0.117 and `opencode` 2.4.2, dummy tokens: a
  mixin registers, at install time and as `agent`, a server of the host on its
  loopback and a stdio server in the sandbox; the `copilot` and `opencode`
  sessions were started by the maintainer, with no prompt). Each kit registers
  its gateway in the configuration of its agent at each start, and keeps the
  servers a mixin registered beside it:
  - `claude`: `claude mcp add <name> <url> --transport http --scope user
    --header …` and `claude mcp add --scope user --transport stdio <name> -e
    VAR=value -- <command> <args>…` write `mcpServers` of `~/.claude.json`
    (`type` `http` or `stdio`). `claude mcp get <name>` connects to that
    server alone.
  - `copilot`: `mcpServers` of `~/.copilot/mcp-config.json`, `{type: "http",
    url, headers, tools: ["*"]}` or `{type: "local", command, args, env,
    tools}`. The kit merges its gateway with `jq`, under a `flock` of
    `.mcp-config.lock`. `copilot mcp list` and `get` read the file but connect
    to nothing; the session connects.
  - `opencode`: `mcp` of `~/.config/opencode/opencode.json`, `{type: "remote",
    url, enabled, headers}` or `{type: "local", command: […], enabled,
    environment}`. The kit merges its gateway with `jq -s '.[0] * .[1]'`.
    `opencode mcp list` answers "No MCP servers configured", the gateway of
    the kit included, unless `OPENCODE_CONFIG` names that file; the session
    connects. Sessions share a service (`opencode serve --service`) that
    outlives them: a server that failed is not started again until it stops.
    Its requests carry `?codemode=false`.
  - A header reads a variable of the sandbox when the agent connects:
    `${VAR}` for `claude` and `copilot`, `{env:VAR}` for `opencode`. The token
    is then written in no file.
  - A stdio server is started as `agent`, in the workspace, with the variables
    its registration gives and the whole environment of the sandbox. It is to
    answer each line as it arrives: `mawk` reads by blocks without `-W
    interactive`, and the agent waits (`copilot` gives up after 60 s).
  - The three agents send `server/discover` first, then `initialize` once the
    server answers `-32601`. A server of the host receives `Host:
    localhost:<port>` and the bearer intact.
  - `claude` ships `python3`; `copilot` and `opencode` ship neither `python3`
    nor `node`, but `jq` and `flock`.
- **An install command that fails** (`assets/kits/audit-mixin-install-fail`,
  `exit 3`; `create-if-install-fail`): the creation fails with `failed to
  apply kit to sandbox`, which names neither the command nor its exit code, and
  the sandbox is gone (`inspect-if-after`, `404`). A program creating through
  the socket gets the same failure in the creation stream.
- **Adding permissions to an existing sandbox**: `sbx kit add` asks to approve
  the permissions a mixin adds ("this change requests permissions beyond what
  this sandbox was granted", refused with `--no-input`). The daemon asks for
  nothing: `POST /sandbox/{name}/swap-container` with the network mixin applies
  its allow and deny rules (`swap-y-net`). The approval is the CLI's alone. A
  swap that would change the credentials of the sandbox is refused with `409`
  ("binding-gated credential set, which the running proxy cannot pick up live;
  remove and recreate the sandbox instead", `swap-y-caps`).
- **A mixin forged without the CLI** (`audit kit-forge`, mixins
  `assets/kits/audit-mixin-json*`, the base kit artifact taken from a package
  the CLI compiled): the daemon accepts a source image and a kit artifact
  written from the kit directory alone. The forged artifact is the one the CLI
  writes but for the name of the source image and its digest. The daemon does
  not check that name (`sbx-kit-src:spec-<hash>` with a hash of our own), the
  `built-by` annotation, nor the form of `kit.yaml` in the layer (the source
  text as is). What it needs, measured by leaving fields out
  (`create-f…-forged`): `manifest` (with `template`, the source image), `v3`
  (the descriptor, from which it derives the permissions and the network
  rules: `caps` is not needed) and `commands` (the install commands it runs).
  `v3Effective`, `v3Selection`, `v3Digest`, `v3Reference`, `kitUsage` and
  `caps` can be left out. **Without `commands` the sandbox is created and no
  install command runs, without any error.** Startup commands run on `POST
  /sandbox/{name}/start`, as for a compiled package.
- **An argument named by its kit** (measured by hand with `audit
  kit-compile --base claude --kit-arg`): `--kit-arg claude.model=…` gives the
  argument `model` of the kit `claude`, the artifact being the one of
  `--kit-arg model=…`, and the creation request keeps the name as written
  (`kit_args: {"claude.model": …}`). The CLI refuses the argument of a kit
  that does not declare it (`kit "audit-mixin-json" declares no argument
  "model"`), of a kit outside the composition (`no kit named "other" was
  resolved (kits: audit-mixin-json, claude)`), and an argument no kit declares
  (`no kit declares this argument (available: model, reasoningEffort)`).
- **A kit read from its name** (measured by hand with `sbx create`, in a
  directory of its own): as a base kit, a name without a slash is an agent
  (`unknown agent "foo:1"` otherwise), even when a directory of that name
  exists; `kits/tools` is an image of `docker.io`, even when that directory
  exists; `~/…` is a path, `~` expanded. As a mixin (`--kit`), a path relative
  to the current directory that exists is that directory, written `tools` or
  `kits/tools`; one that does not exist is an image when it holds a slash, and
  refused otherwise (`not a local path and does not look like a registry
  reference`, which lists `./my-kit/`, `./my-kit.zip`, `ghcr.io/org/kit:tag`,
  `oci://…`, `git+https://…`, `git+ssh://…`, `#ref=…`, `#dir=…`). The kit list
  of the sandbox shows a local mixin under the path as written.
- **The kit an agent resolves to** (`kit-compile-shortcut`, measured by hand
  on more forms with `audit kit-compile --base`): `sbx create <agent>` uses
  the kit the setting `kit.shortcuts.<agent>` names, when it names one, in
  place of `docker.io/sbx/<agent>:latest`; the daemon lists one for every
  agent, `claude-bedrock` and `claude-vertex` included, empty by default. The
  CLI records a base reference the same way whether it comes from a shortcut
  or `--base`: `kits` and `v3Reference` pin it by digest; `storageSource` is
  `oci://` and the reference as written (`oci://sbx/shell`, an `oci://`
  prefix kept once); the capability selection names it normalized, by digest
  when pinned (`docker.io/sbx/shell@sha256:…`, a tag dropped), by its tag
  when it names one, and by the version of the kit otherwise (`sbx/shell` is
  `docker.io/sbx/shell:1.1.0`). `audit kit-forge --base-agent <agent>
  --library` forges as `KitForge::agent` does, the shortcut followed: every
  field of the base artifact is the one the CLI wrote (`kit-forge-shortcut`).
- **A base kit rebuilt without the CLI** (`audit kit-forge --base-image
  docker.io/sbx/shell:latest`): the image is pulled and exported through the
  socket (`GET /docker/images/export`, an OCI image layout); its image index
  carries the descriptor as JSON in the `vnd.docker.sandbox.kit.descriptor`
  annotation (equal to the `v3` the CLI sends), and its configuration the
  entrypoint and command (`manifest.binary`, `runOptions`, `v3Entrypoint`).
  The artifact rebuilt from them is equal, field by field, to the one the CLI
  writes, and a sandbox created from it and a forged mixin, with nothing from
  the CLI, works as one from a compiled package (install command, network
  rule, agent context in `/home/agent/AGENTS.md`). The daemon needs
  `manifest`, `v3` and `v3Effective` of a base kit: without `v3Effective` it
  composes the raw descriptor and refuses the creation with `400
  invalid_input` ("agent-context: selected @1 and @2 requests cannot
  compose"), the selection the CLI makes being missing. `v3Selection`,
  `agentContext`, the digests, references and publication fields can be left
  out.
- **The claude kit rebuilt without the CLI** (`kit-forge --base-image
  docker.io/sbx/claude:latest --base-arg model=… --base-arg
  reasoningEffort=…`): beyond the fields of the shell kit, its artifact holds
  `commands` (install commands wrapped, startup commands kept as the lists
  the kit writes), `caps`, `credentials` and `optionalCredentials` (the
  declaration of `credential@1`: service, description, `apiKey` named `""`
  when unnamed, `oauth`; no value), `skillsRequests` (mode `readonly`),
  `args` (the declarations without their variable, build arguments left
  out), `v3ArgValues` and `environment.variables`; the creation request gets
  `kit_args`. The values are checked against the declared values or pattern
  and substituted for `${{ kit.args.<name> }}` everywhere but in `v3`.
  Compared with the packages the CLI compiled for the same image digests,
  with and without arguments, every field is equal but the order of the
  capabilities in `v3Effective`, which the CLI sorts (see below); the daemon
  accepts ours. A sandbox created from it gets `CLAUDE_MODEL` and
  `CLAUDE_REASONING_EFFORT`, the `model` and `effortLevel` its install
  commands write to `~/.claude/settings.json`, its agent context in
  `/home/agent/.claude/CLAUDE.md`, and the network rule of the mixin. The
  creation answers `"withheld": ["anthropic"]`, because of that order only
  (next item). The suite never runs the CLI on the
  claude kit: `exec`, `run`, `cp`, `kit add` and `port publish` push the
  stored credentials of the user before acting (`policy ls` and `rm` do not).
- **The order of `v3Effective` decides the credential of a published kit**
  (measured on 2026-11-27 through the socket, with sandboxes of the claude kit
  the library forged and the agent never started): the claude kit the CLI
  compiled, created without a bindings file, answers `"withheld": []`, and an
  agent run in it uses the credential stored for `anthropic` (a Claude
  subscription, its OAuth tokens kept by the proxy, refreshed at
  `platform.claude.com`). The same kit forged for the same image digest,
  with or without kit arguments, answers `"withheld": ["anthropic"]`. The only
  difference is the order of the capabilities of `v3Effective`, and it is the
  cause: the forged package in the order of the CLI answers `[]`, the
  compiled one in the order of the descriptor `["anthropic"]`. The CLI sorts
  them by type, stable for one type (the seven credentials of opencode keep
  their order): `network-policy@1`, `sbx@1`, `credential@1`,
  `agent-skills@1`, `acp@1`, `agent-sessions@1`,
  `agent-interactive-sessions@1`, `lifecycle@1`, `agent-context` (packages of
  shell, claude, copilot, opencode and mixins); `v3Selection` keeps the order
  of the descriptor. It also leaves out an optional capability of a type it
  does not support, with the message "unsupported capability type
  com.docker.sandbox/dockerd@1" (`dockerd@1` of opencode), as it leaves out
  `agent-context@1`. The `KitForge` of `docker-sandbox-kit` writes that order
  (`RESOLVED` in `docker-sandbox-kit/src/forge/artifact.rs`). The `claude` kit
  declares an optional `open-url@1` since its version 2.1.332 (2026-11-28),
  a type the binary of `sbx` v0.54.1 does not name: the CLI leaves it out the
  same way ("unsupported capability type com.docker.sandbox/open-url@1",
  `audit kit-compile --base claude`), and the package `KitForge` writes is
  the one it compiles, field by field (`audit kit-forge --library
  --compare`); `UNSUPPORTED` lists both types. The kits declared the type
  ahead of the CLI that enforces it: it comes from sandbox-kit-spec
  v3.0.0-m.13, a permission without configuration to open an http or https
  URL in the browser of the host, and the kits declare it optional, as they
  can print the URL instead. The binaries of `sbx` v0.55.0-rc5 (2026-11-24)
  and of its nightly of 2026-11-27 name it, with the `browser.enabled`
  setting that gates the host browser, and five other types v0.54.1 does not
  name: `auto-restart@1`, `fuse@1`, `kvm@1`, `network-proxy@1` and `slot@1`.
  The upgrade to v0.55 measures where its CLI places each of them.
- **A withheld credential stays withheld** (`assets/kits/audit-mixin-cred-echo`,
  a credential of a service no secret can be named after, injected into a
  header of the public echo service; `create-wc` … `probe-wc-after`): a
  sandbox created through the socket without a bindings file answers
  `"withheld": ["audit-withheld-probe"]`; a dummy value then pushed for that
  service (`credential_values` and `credential_sources`, as
  `Sandbox::push_service_secret` sends them) is accepted
  (`"credential_source_updates_applied": true`), shows in the
  `credential_sources` of the sandbox, but the answer lists the service as
  withheld again and the echo service receives no such header. A credential a
  mixin declares for its own service is injected only when the bindings file
  the daemon reads (`bindings_path`) authorizes it; pushing a value is not
  enough. Custom
  secrets, which target hosts rather than declared services, do not depend on
  it (see "Secrets").
- **The credential of an agent through the socket alone** (`create-ag` …
  `probe-ag-removed`, the claude kit rebuilt without the CLI, its own
  credential withheld by the order above): the variable the agent reads its key from
  (`ANTHROPIC_API_KEY`) is set to a placeholder at creation (`environment`),
  and a dummy custom secret for that placeholder is pushed for a host (the
  echo service, standing for the API). A request carrying the placeholder in
  `x-api-key` reaches the host with the value instead (its digest checked),
  the placeholder before the push and after the removal; a search of the
  files of the sandbox as root finds no value. A program gives an agent its
  key this way, with no bindings file and no CLI.
- **Tool**: `audit kit-compile <dir>… [--base shell] [--kit-arg k=v]` writes
  `target/audit/kits/<name>/` (`kit.json`, `create-body.json` with
  `"name": "{{name}}"`, `images/NN.oci.tar`), cleans the daemon up, then verifies
  the package by replaying it through the socket alone. A package is tied to the
  sbx version (`compiled_with`): compile it again after an upgrade.
- **Before the first start** (`kit-startup-order`, a package of the shell kit
  and two probe mixins replayed through the socket): the creation answers
  `201` with `"status": "running"`, and the sandbox takes an HTTP rule of its
  own (`http-deny`, `http-deny-ns-stopped`) and a custom secret
  (`push-ns-custom-secret-stopped`) before its first
  `POST /sandbox/{name}/start`. The startup commands that start runs get both:
  the host the rule denies is answered `403`, and the placeholder of the dummy
  key reaches the echo service replaced (`verify-ns`, the same as an
  execution once the sandbox runs). The CLI pushes its credentials before the
  start too.

### Execution

- `POST /sandbox/{name}/exec`: synchronous, JSON answer `{exit_code, stdout, stderr}`.
  Fields: `cmd`, `user` (e.g. `"0"` for root), `working_dir`, `env`. The CLI never
  sends `env`; the daemon applies it (`exec-env`).
- `POST /sandbox/{name}/exec/attach`: `Connection: Upgrade`, `Upgrade: tcp` → `101`,
  then an `application/vnd.docker.raw-stream` stream (Docker stdcopy multiplexing).
  The execution id is in the **`Sandboxes-Exec-Id`** response header; the exit code
  is then read with `GET /sandbox/{name}/exec/{exec_id}` → `{exit_code, id, running}`.
- `POST /sandbox/{name}/exec/{exec_id}/resize?h=<rows>&w=<columns>`: resizes the
  terminal; `409 exec_not_running` once the command has ended.
- Body of `exec/attach`: `cmd`, `user`, `working_dir`, `env` (object), `tty`
  (boolean), `terminal_size` (`{height, width}`). Without a terminal, the output is
  multiplexed in the stdcopy format (stdout = 1, stderr = 2, daemon errors = 3);
  with a terminal, it is raw. Closing the write side of the connection closes the
  standard input of the process.
- `POST /sandbox/{name}/agent/session`: same mechanism as `exec/attach` (101 +
  `Sandboxes-Exec-Id`), starts the agent of the kit. The CLI forwards `SBX_HOST_*`
  variables of the host graphical session (masked in the captures). It never sends
  `terminal_size`; the daemon applies it (`agent-session-sized`: `stty size`
  prints `33 111`).
- `POST /sandbox/{name}/ssh`: `Connection: Upgrade`, **`Upgrade: ssh`** → a tunnel
  to an SSH server (banner `SSH-2.0-Go`). Measured by the `shell-ssh` example
  with the OpenSSH client behind a `ProxyCommand` relaying the tunnel: the
  server authenticates any user with the `none` method, `root` included, and
  offers an ed25519 host key; the socket is the only boundary. `sbx setup ssh`
  wires `sbx ssh proxy HOST` as that `ProxyCommand` in the configuration of
  the user (`ssh <sandbox>.sbx`).
- **A connection that closes does not stop its process** (`exec-cut`): an
  execution (`POST /sandbox/{name}/exec`), an attached command
  (`exec/attach`) and an agent session, each cut 1 s in, go on: their
  processes still run once their connections closed (`processes-after-cut`),
  and each writes its marker at its end (`verify-cut`). No route of the
  daemon stops a process: those of an execution are `exec`, `exec/{id}`,
  `exec/{id}/resize` and `exec/attach`. The shell kit runs the arguments of
  an agent session that start with a flag as `bash -l -c …`.

### Files

- `PUT /sandbox/{name}/files?path=<directory>`: `application/x-tar` body (chunked),
  extracted into the target directory; files are created as root.
- `GET /sandbox/{name}/files?path=<path>`: answers with a tar archive.

### Secrets

- Stored on the client side (keychain, `~/.config/sbx/credentials.yaml`) and pushed
  with `POST /sandbox/{name}/credentials` (`{}` when there is nothing to push). A
  `custom_secrets` push **replaces** the previous list of the sandbox (verified:
  `[A]` then `[B]` → the daemon only keeps `B`). Values travel **in clear text**
  and can never be read back through the socket (`/daemon/debug/state` shows
  `"value": "***"`).
- Measured by the live tests, with dummy values and a public echo service: a
  custom secret pushed through the socket reaches a request of the sandbox
  that carries its placeholder in a header, over HTTP as over HTTPS; the proxy
  writes the value in place of the placeholder, and the sandbox never holds
  it: a search of its files run as root (`/proc`, `/sys` and `/dev` aside)
  finds no value. A secret goes to its own targets only: the placeholder of a
  secret for another host reaches the echo service unchanged. The secret
  stays through a stop and a start without being pushed again.
  An empty update (`{}`, as before every operation of the CLI) leaves the
  custom secrets alone; `"custom_secrets": []` removes them all.
- The proxy leaves the placeholder unchanged in a request to a server of the
  host (`host.docker.internal`). A custom secret pushed through the socket, or
  set by `sbx secret set-custom --sandbox`, puts no variable named after its
  `env_name` in the environment of an execution, of a login shell or of the
  profile files.
- The secrets a program pushes live in the daemon only and go with the
  sandbox. `sbx secret set-custom --sandbox` also records the secret in the
  store of the CLI, where it stays once the sandbox is removed:
  `sbx secret rm --placeholder <placeholder> --sandbox <name> -f` removes it
  (the placeholder alone removes nothing).
- Service credentials, measured by the `shell-secrets` example with dummy
  values: every sandbox is created with the placeholder
  `GH_TOKEN=gho_sbxproxymanaged000…` in its environment. A credential pushed
  for a sandbox (`credential_values` and `credential_sources`) shows in the
  `credential_sources` of its description (`{"source": …, "type": "env"}`)
  and leaves the environment unchanged; an empty value with the source removed
  takes it back.
- `POST /oauth/{service}/reload`: `400 unsupported oauth service` for an unknown
  service.

### Ports

- `POST /sandbox/{name}/ports`: an array `[{host_ip?, host_port, protocol?, sandbox_port}]`;
  refused when the sandbox is stopped.
- `POST /sandbox/{name}/ports/replace-desired`: `{old, new}`; replaces the
  **desired** configuration (applied again at start) without touching the ports
  published right now.
- A UDP binding (`"protocol": "udp"`) is published on a running sandbox and
  unpublished as a TCP one is (measured by the `shell-lifecycle` example).

### Miscellaneous

- The daemon removes assembled kit images on its own, without any request:
  its log reads `assembled kit image gc` with the `removed` and `kept` counts.
  Once observed about eight minutes after the last sandbox went away, it
  removed the `sandbox-kit-assembled:…` tags and kept the kit images they
  pointed to (`docker.io/sbx/claude`, `docker.io/sbx/shell`), untagged:
  `GET /docker/images` lists tagged images only, `?all=true` lists them too. A
  reference that disappears during an audit or a live test is not necessarily
  removed by it.
- `POST`/`DELETE /sandbox/{name}/mounts` `{host_path}`: manages a host path
  **permission** ("Allowed …" / "Removed explicit host-path permission …"), not an
  immediate mount. Measured by the `shell-policy` example: the path must exist
  on the host (`400 resolve mount source: lstat …: no such file or
  directory`), and a grant is listed in the `runtime_mounts` of the sandbox
  until it is revoked.
- `PUT /sandbox/{name}/working-directory` `{working_dir}`: records the working
  directory.
- Templates (`templates` suite): `POST /sandbox/{name}/save` `{tag}` answers
  `201 {image_id, tag}`, the tag normalized (`docker.io/library/<tag>`).
  `sbx create -t IMAGE --pull never` sends `"template": "IMAGE"` and
  `"pull_policy": "never"` in `POST /sandbox`; the new sandbox holds the
  changes saved with the image (`create-b-from-template`, `exec-b-saved`).
- `POST /sandbox/{name}/kits` `{kit_artifact: …}`: never called by the v0.54 CLI.
  Fed with the mixin artifact of a compiled package (its source image loaded
  first), it answers `200 {"message": "kit \"…\" added to sandbox \"…\""}` and
  runs the install commands **in the running container**, which is not recreated;
  the kit list of the sandbox (`com.docker.sandbox.kits` label) is not updated
  (`kits-add-artifact`). `swap-container` is the persistent alternative.
- `GET /sandbox/{name}/debug/vm?route=…`: relays an allow-listed set of internal
  VM diagnostics; `/metrics` (Prometheus format) is allowed. `POST` and `DELETE`
  have their own allow-lists, which do not include `/metrics` (400).
- `GET /user-prompts`: stream of approval requests (starts with
  `{"action":"synced"}`); answered with `POST /user-prompts/{id}/response` `{option_id}`.
  A connection denied by a rule is answered `403` by the proxy and leaves no
  prompt (`exec-blocked`, `user-prompts-after-block`). Prompts are presumably
  raised when no rule decides, which the default `default-allow-all` rule never
  lets happen: no prompt payload has been observed.
- Static MCP sets (`create-s-static-mcp`): `sbx create --static-mcp NAME` sends
  `mcp: {"servers": ["NAME"], "static": true}`; the gateway then lists
  `servers` and `static: true`, and still accepts unloading (`204`) and loading
  (`200`) servers through the socket.
- `servers` of `GET /sandbox/{name}/mcp/gateway` lists the servers the daemon
  loaded, and also those the sandbox loaded itself through the `mcp-add` tool
  of its gateway. The side of the gateway inside the sandbox is outside the
  socket and the audit; the `mcp-*` examples show it (`examples/README.md`).
- `POST /mcp/registration/check` accepts a minimal `spec` (`Name`, `Type`, and
  `Command` or `URL`) instead of the whole structure the CLI sends, and answers
  `{allowed, name}`; nothing is registered.
- `POST /docker/images/create`: a pull the registry refuses fails with an HTTP
  status (`403 {"code": "registry_access_denied"}`), not an in-band line.
- Global network rules (`policy-allow-global`, `policy-rm-global`): the same
  bodies as sandbox-scoped ones, without `sandbox_id`.
- `POST /policy/network/rules` knows six actions: `allow`, `deny`, `http-allow`,
  `http-deny` (`methods`, `path`), `remove-resource` and `remove-id` (`{"action":
  "remove-id", "id": …}`, without `resources`). A change that fails — unknown
  action, unknown rule identifier — is still answered **HTTP 200**: its entry in
  `results` carries an `error`. An empty `actions` list is a 400. A `remove-id`
  of a sandbox-scoped rule needs its `sandbox_id`: without it the daemon only
  looks in the global policy (`rule … exists in sandbox …, not in the global
  policy`, measured by the live tests of the library).

### Network policy (`network` suite)

Measured from inside shell sandboxes, with dummy hosts under `example.invalid`
that never resolve: nothing leaves the machine, a `403` is the answer of the
policy, and the proxy answers `502` for a host the policy lets through.

- **Default.** The global policy allows every host (`default-allow-all`, `**`,
  in `local-policy`), behind a fallback that denies what no rule decides
  (`default-deny-all`). A sandbox without rules reaches every host.
- **Forms of a host.** A rule accepts any string. A deny rule applies to a plain
  host, to a wildcard (`*.domain`) and to `host:port` (`probe-np-forms`). A
  host written with a scheme (`https://host`) or a path (`host/path`) is
  stored, listed and answered `200` like the others, but **never applies**: the
  host stays reachable.
- **Deny wins.** For a sandbox whose rules deny `**`, an allow rule of the same
  sandbox does not reopen a host, nor does an HTTP allow rule (`http-allow`,
  `GET /**`): every request is answered `403` (`probe-nq`). The same holds for
  the rules of its kits: a mixin that denies `**` and allows a host, composed
  with another that allows a second host, leaves both answered `403`
  (`probe-nk`). The rules of the two mixins are composed into one allow and one
  deny rule of the sandbox (`policy-ls-nk`), and go with it.
- **No lockdown of a sandbox.** It follows that, as long as the global policy
  allows every host, a sandbox cannot be limited to a list of hosts: its deny
  rules restrict, its allow rules add nothing. They only matter under a
  global policy that does not allow everything, which the audit does not
  change (the global setup is never called).
- **The check ignores the rules of a sandbox.** `POST /policy/network/check`
  answers `allowed` by `default-allow-all` for a host a rule of a sandbox
  denies (`check-np-plain-global`): it evaluates the global policy. What a
  sandbox reaches is only known from inside it.
- An `http-allow` change without a `path` is refused in its result (`path must
  not be empty for "http-allow"`), measured by a program through the socket.
- **Kit rules and install commands** (`network-install`). The run-time deny
  of a mixin applies to the install commands of another mixin of the same
  kit, which go through the proxy (`proxy=set`), as it does to its startup
  commands and to executions: `403` at each (`verify-ni`). A deny in the
  install phase of a mixin (`install.deny`) applies to the install commands
  only: `403` at install, `502` at startup and later (`verify-nj`). The
  activity log names its rule `kit:<name>:install:deny`; `policy ls` no
  longer lists it once the sandbox is created (`policy-ls-nj`).
- **An HTTP allowance under the global allow** (`network-http`): an
  `http-allow` rule of a sandbox (`GET`, `/allowed/**`) changes nothing while
  the global policy allows every host. Another path and another method on
  the same host are let through as well (`502`, `probe-nh`).
- **The activity log keeps removed sandboxes** (`network-log`): once the
  sandboxes of the suite are removed, `GET /policy/network/log` still lists
  their hosts, by `vm_name` (`log-network-after-rm`). A later sandbox of the
  same name continues their counts: the `since` of `audit-nk` goes back to an
  earlier run of the suite.

### Error answers (`errors` suite)

- An unknown setting is a `404` for `GET`, `POST` and `DELETE`. An unknown log
  category or level is a `400`; levels are `debug`, `info`, `warn`, `error`.
- A sandbox that does not exist is a `404` for start, stop, deletion, save,
  session, credentials, exec, ports and MCP gateway, sometimes with the code
  `sandbox_not_found`. Deleting with another `expected_id` is a
  `409 sandbox_identity_changed`.
- A stopped sandbox: `exec`, `exec/attach` and both `files` routes answer `409`.
  The SSH tunnel still opens (`101`, banner) and the sandbox stays stopped; the
  working directory is recorded; an **agent session starts the sandbox**.
- In a running sandbox: an upload into a missing directory is a `500` (`tar
  extract failed`); a missing path to download is a `404`; an empty `cmd` is a
  `400`; a missing program is a `200` with exit code `127`; an unknown execution
  is a `404`; unpublishing a port that is not published is a `200`. An
  execution is forgotten once its end has been reported: inspecting it again
  is a `404` (measured by the `shell-exec` example).
- Images: exporting an unknown image is a `404`; its local metadata is a `200`
  with the defaults; an archive that is not an image is a `500`.
- `POST /policy/network/check` with no target or an unknown type is a `400`
  (`type must be "network" or "http"`); an unknown prompt is a `404`; a
  registration check without `spec` is a `400`.
- `GET /events`: see the dedicated section.
- Errors: `{"message": "…"}`, sometimes with a `code` (`invalid_input`,
  `desired_port_not_found`, `exec_not_running`…) or an `error`.

### Agents: workspaces, clone mode, sessions (`agents` suite)

- Workspaces: the first path is `workspace`, the others are
  `additional_workspaces`, each `{"dir", "read_only"?, "target"?}`. Each is
  mounted at its own path, or at `target`; `:ro` mounts it read-only, and a
  single file held `:ro` inside a writable workspace cannot be written. The
  working directory of the sandbox is the primary workspace. Without a path,
  there is no `workspace` field and no bind mount.
- Further workspaces need a primary one: a creation request with
  `additional_workspaces` and no `workspace`, which the CLI never sends, is
  refused with `400 invalid_input` ("additional_workspaces requires a primary
  workspace") before anything is pulled, and no sandbox is created. The
  primary workspace is read-write: `sbx create shell DIR:ro` is refused by the
  CLI itself ("primary workspace must be read/write"), and the request has no
  field to make it read-only.
- Clone mode: `"clone": true` with the repository as `workspace`. The host
  repository is mounted read-only at `/run/sandbox/source`; the clone sits at
  the path of the repository, with its history, and the agent commits there.
  After the creation, the CLI reads the setting `clone.legacyTcpRemote`, then
  checks the remote by running `git upload-pack <repository>` in the sandbox
  (`exec/attach`, `GIT_PROTOCOL=version=2`, user `1000`, working directory `/`,
  `expected_id` of the sandbox).
- The remote is host Git configuration, written by the CLI:
  `remote.sandbox-<name>.url` is `/sandbox/<name>`, two refspecs
  (`refs/remotes/sandbox-<name>/*` and `refs/sandboxes/<name>/*`), and
  `remote.sandbox-<name>.uploadpack` runs `sbx upload-pack <name>` with
  `DOCKER_SANDBOXES_API` set to the daemon socket the CLI resolved — the real
  one, not the one it was pointed at, so a fetch bypasses the spy. Removing the
  sandbox removes the remote.
- Agent arguments: the session request carries them as `args`, whether they
  start with a flag (`-c …`, kept after the default command) or a word (`echo
  …`, in place of the default command); the daemon applies the rule. `-e` and
  `-w` of `sbx run` become the `env` and `working_dir` of the session. A
  session opened with `"tty": false` multiplexes its output, standard output
  and error apart, as an execution without a terminal (measured by the
  `shell-exec` example).
- Kit arguments (`--kit-arg name=value`) are resolved by the CLI into the kit
  artifacts: a kit declares each argument with a default, a description and a
  pattern or a list of values (`model` and `reasoningEffort` for `claude`),
  and the resolved values reach the sandbox as the variables the kit names
  (`CLAUDE_MODEL`, `CLAUDE_REASONING_EFFORT`) and through its install command
  (`~/.claude/settings.json`); measured by the `agent-kit-args` example.
- Every session the CLI opens carries `TERM`, `COLORTERM`, `TZ` (a POSIX rule
  without daylight saving time, e.g. `CET-1`), the desktop session of the host
  as `SBX_HOST_*`, `ssh_agent_socket_path` and `working_dir` (empty for the
  default); the start request carries `ssh_agent_socket_path` too.
- At creation: `-e` is `environment`, `-p` is `ports` (`tcp` becomes `tcp4`),
  `--skills` is `skills` (`off`, `readonly`, `readwrite`; absent by default),
  and each `--deny-network` host becomes a sandbox deny rule
  (`POST /policy/network/rules`) right after the creation. `--profile` is
  `profile`; the daemon refuses an unknown one with a `400` (`profile "…" not
  found`), before creating anything.
- **What a clone holds** (`clone-contents`): the commits of the repository
  only. A staged file, a change not staged, an untracked file and an ignored
  one are not in the clone, whose `git status` is clean, and a submodule is
  registered but not checked out (`-<commit> sub`, an empty directory)
  (`exec-cl-contents`). Git LFS is not measured: it needs `git-lfs` on the
  host.
- **Who owns the directories above a workspace**: above a clone, the agent
  (`1000:1000`, `exec-cl-contents`); above a mounted workspace, root, its
  direct parent aside (`0:0`, `exec-cm-owners`). A program that keeps its
  files as the agent in one of the directories above a mounted workspace
  cannot write there.

### Routes known but deliberately not exercised

- `/daemon/reset` (wipes everything) and `/daemon/shutdown` (stops the daemon):
  found in the binary, never probed.
- `POST /policy/network/setup`: changes the global network policy.
- `POST /oauth/{service}/reload` with a real service: it would act on the stored
  OAuth credentials of the user.
