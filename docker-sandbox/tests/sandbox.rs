//! Sandbox operations against a fake daemon: listing, creation, life cycle,
//! ports, credentials, files, sessions and SSH.

#![allow(
    clippy::unwrap_used,
    reason = "test helpers fail the test that calls them by panicking"
)]

mod support;

use std::time::Duration;

use docker_sandbox::kit::KitPackage;
use docker_sandbox::sandbox::{
    CreateEvent, CreateRequest, CredentialsUpdate, CustomSecret, DeleteOptions, PortBinding,
    ProxiedKey, PullPolicy, SandboxState, Secret, ServiceCredential, SkillsMode, StartOptions,
    UploadOptions, Workspace,
};
use docker_sandbox::{Background, Client, Error};
use serde_json::json;
use support::{FakeDaemon, Reply, connect, sandbox_json, tar_entries, tar_with_file};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// A creation template as captured from the CLI, with an unknown field.
fn create_template() -> serde_json::Value {
    json!({
        "name": "{{name}}",
        "agent": "shell",
        "kits": ["docker.io/sbx/shell@sha256:f3c1"],
        "kit_artifacts": [{ "manifest": { "name": "shell" } }],
        "pull_policy": "missing",
        "unknown_daemon_field": 1
    })
}

/// A creation request for `job-42`.
fn request() -> CreateRequest {
    CreateRequest::from_template(create_template(), "job-42").unwrap()
}

#[tokio::test]
async fn sandboxes_are_decoded_tolerantly() {
    let daemon = FakeDaemon::builder()
        .route(
            "GET",
            "/sandbox",
            Reply::json(
                200,
                &json!([
                    sandbox_json("job-1", "running"),
                    sandbox_json("job-2", "paused")
                ]),
            ),
        )
        .start();
    let client = connect(&daemon).await;

    let sandboxes = client.sandboxes().list().await.unwrap();
    assert_eq!(sandboxes.len(), 2);
    assert!(sandboxes[0].is_running());
    assert_eq!(sandboxes[1].status, SandboxState::Other("paused".into()));
    assert_eq!(sandboxes[0].extra["future_field"], json!({ "kept": true }));
    assert_eq!(
        daemon.request("GET", "/sandbox").query()["include_stopped_at"],
        "true"
    );
}

#[tokio::test]
async fn missing_sandboxes_are_reported_as_not_found() {
    let daemon = FakeDaemon::builder()
        .route(
            "GET",
            "/sandbox/ghost",
            Reply::json(404, &json!({ "message": "sandbox \"ghost\" not found" })),
        )
        .start();
    let client = connect(&daemon).await;

    let error = client.sandboxes().get("ghost").await.unwrap_err();
    assert!(error.is_not_found());
    assert!(error.to_string().contains("sandbox \"ghost\" not found"));
    assert!(client.sandboxes().find("ghost").await.unwrap().is_none());
    assert!(!client.sandbox("ghost").exists().await.unwrap());
}

#[tokio::test]
async fn create_resolves_the_progress_stream() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox",
            Reply::ndjson(&[
                json!({ "progress": "   ✓ assembled kit image ready (cached)\n" }),
                // A line this crate does not know is skipped.
                json!({ "notice": "kit cache is cold" }),
                json!({ "result": { "id": "abc", "name": "job-42", "agent": "shell", "status": "running", "workspace": "",
                                    "mcp": { "state": "ready", "static": false, "port": 41447 } } }),
            ]),
        )
        .start();
    let client = connect(&daemon).await;

    let created = client
        .sandboxes()
        .create(
            &request()
                .with_memory("4g")
                .with_cpus(2)
                .with_workspace("/srv/work")
                .with_envs([("A", "1"), ("B", "2")])
                .with_env("C", "3")
                .with_pull_policy(PullPolicy::Never)
                .with_ssh_agent_socket("/run/ssh-agent.sock")
                .with_static_mcp_servers(["docs"]),
        )
        .await
        .unwrap();
    assert_eq!(created.id, "abc");
    assert_eq!(created.mcp.unwrap().port, Some(41447));

    let sent = daemon.request("POST", "/sandbox");
    assert_eq!(sent.headers["accept"], "application/x-ndjson");
    let body = sent.json();
    assert_eq!(body["name"], "job-42");
    assert_eq!(body["memory"], "4g");
    assert_eq!(body["cpus"], 2);
    assert_eq!(body["workspace"], "/srv/work");
    assert_eq!(body["environment"], json!({ "A": "1", "B": "2", "C": "3" }));
    assert_eq!(body["pull_policy"], "never");
    assert_eq!(body["ssh_agent_socket_path"], "/run/ssh-agent.sock");
    // What `sbx create --static-mcp docs` sends (`create-s-static-mcp`).
    assert_eq!(body["mcp"], json!({ "servers": ["docs"], "static": true }));
    assert_eq!(
        body["unknown_daemon_field"], 1,
        "unknown template fields are forwarded"
    );
}

/// A credential a kit declares and no bindings file authorizes stays
/// withheld: named at creation, and again in the answer to a value pushed for
/// its service, which the proxy does not inject (`create-wc`,
/// `push-wc-credential` of the `kits` suite).
#[tokio::test]
async fn withheld_credentials_are_reported() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox",
            Reply::ndjson(&[
                json!({ "result": { "id": "abc", "name": "job-42", "agent": "shell", "status": "running", "workspace": "", "withheld": ["example"] } }),
            ]),
        )
        .route(
            "POST",
            "/sandbox/job-42/credentials",
            Reply::json(
                200,
                &json!({ "credential_source_updates_applied": true, "message": "Credentials updated", "withheld": ["example"] }),
            ),
        )
        .start();
    let client = connect(&daemon).await;

    let created = client.sandboxes().create(&request()).await.unwrap();
    assert_eq!(created.withheld, ["example"]);
    assert!(created.extra.is_empty(), "withheld is a typed field");

    let outcome = client
        .sandbox("job-42")
        .push_service_secret("example", "dummy")
        .await
        .unwrap();
    assert_eq!(outcome.withheld, ["example"]);
    assert_eq!(outcome.credential_source_updates_applied, Some(true));
    assert!(outcome.extra.is_empty());
}

#[tokio::test]
async fn create_reports_in_band_failures() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox",
            Reply::ndjson(&[
                json!({ "progress": "   → assembling kit image from 2 kits\n" }),
                json!({ "error": "image is not cached locally" }),
            ]),
        )
        .start();
    let client = connect(&daemon).await;

    let error = client.sandboxes().create(&request()).await.unwrap_err();
    assert!(
        matches!(error, Error::Failed { operation: "sandbox creation", ref message } if message == "image is not cached locally")
    );
}

#[tokio::test]
async fn create_without_outcome_is_an_error() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox",
            Reply::ndjson(&[json!({ "progress": "starting" })]),
        )
        .start();
    let client = connect(&daemon).await;

    assert!(matches!(
        client.sandboxes().create(&request()).await,
        Err(Error::Failed { .. })
    ));
}

#[tokio::test]
async fn create_stream_yields_progress_then_outcome() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox",
            Reply::ndjson(&[
                json!({ "progress": "   → assembling kit image from 2 kits\n" }),
                json!({ "progress": "   ✓ assembled kit image (3 layers)\n" }),
                json!({ "result": { "id": "abc", "name": "job-42", "agent": "shell", "status": "running" } }),
            ]),
        )
        .start();
    let client = connect(&daemon).await;

    let mut stream = client.sandboxes().create_stream(&request()).await.unwrap();
    let mut events = Vec::new();
    while let Some(event) = stream.next().await {
        events.push(event.unwrap());
    }
    assert!(stream.next().await.is_none(), "the stream stays ended");

    assert_eq!(events.len(), 3);
    assert_eq!(
        events[0],
        CreateEvent::Progress("   → assembling kit image from 2 kits".into())
    );
    assert!(matches!(&events[2], CreateEvent::Result(created) if created.id == "abc"));
}

/// The stream of a creation that ends with the sandbox `job-42`, whose
/// identifier is `abc`.
fn creation_stream() -> Reply {
    Reply::ndjson(&[
        json!({ "progress": "   → assembling kit image from 2 kits\n" }),
        json!({ "result": { "id": "abc", "name": "job-42", "agent": "shell", "status": "running" } }),
    ])
}

/// Waits until the fake daemon received `method path`, and returns it.
async fn received(daemon: &FakeDaemon, method: &str, path: &str) -> support::Recorded {
    for _ in 0..100 {
        if let Some(request) = daemon
            .requests()
            .into_iter()
            .find(|r| r.method == method && r.path() == path)
        {
            return request;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the daemon never received {method} {path}");
}

/// Checks that the sandbox of the creation was deleted, as made by this
/// request and whatever its state.
async fn assert_deleted(daemon: &FakeDaemon) {
    let deleted = received(daemon, "DELETE", "/sandbox/job-42").await;
    assert_eq!(deleted.query()["expected_id"], "abc");
    assert_eq!(deleted.query()["force"], "true");
}

#[tokio::test]
async fn a_creation_given_up_before_its_result_deletes_its_sandbox() {
    // The result comes once the caller has given up.
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox",
            creation_stream().with_body_after(Duration::from_millis(300)),
        )
        .route("DELETE", "/sandbox/job-42", Reply::empty(204))
        .start();
    let client = connect(&daemon).await;
    let sandboxes = client.sandboxes();
    let given_up =
        tokio::time::timeout(Duration::from_millis(100), sandboxes.create(&request())).await;
    assert!(given_up.is_err(), "the creation was still running");
    assert_deleted(&daemon).await;
}

#[tokio::test]
async fn a_creation_given_up_before_its_answer_deletes_its_sandbox() {
    // The daemon answers once the caller has given up, and the deletion it
    // sends then fails: it is only logged.
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox",
            creation_stream().delayed(Duration::from_millis(300)),
        )
        .start();
    let client = connect(&daemon).await;
    let sandboxes = client.sandboxes();
    let given_up =
        tokio::time::timeout(Duration::from_millis(100), sandboxes.create(&request())).await;
    assert!(given_up.is_err(), "the creation was still running");
    assert_deleted(&daemon).await;
}

#[tokio::test]
async fn a_program_waits_for_the_creations_it_gave_up() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox",
            creation_stream().with_body_after(Duration::from_millis(300)),
        )
        .route("DELETE", "/sandbox/job-42", Reply::empty(204))
        .start();
    let client = connect(&daemon).await;
    let background = client.background();
    assert_eq!(background.pending(), 0);
    let given_up = tokio::time::timeout(
        Duration::from_millis(100),
        client.sandboxes().create(&request()),
    )
    .await;
    assert!(given_up.is_err(), "the creation was still running");
    // The creation goes on in a task of the client, which deletes its
    // sandbox: the wait ends once it did.
    assert_eq!(background.pending(), 1);
    tokio::time::timeout(Duration::from_secs(5), background.wait())
        .await
        .unwrap();
    assert_eq!(background.pending(), 0);
    let deleted: Vec<_> = daemon
        .requests()
        .into_iter()
        .filter(|r| r.method == "DELETE")
        .collect();
    assert_eq!(deleted.len(), 1, "deleted before the wait ended");
}

#[tokio::test]
async fn clients_given_one_background_are_waited_for_together() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox",
            creation_stream().with_body_after(Duration::from_millis(300)),
        )
        .route("DELETE", "/sandbox/job-42", Reply::empty(204))
        .start();
    let background = Background::default();
    let shared = || async {
        Client::builder()
            .with_socket(daemon.socket())
            .with_background(background.clone())
            .connect()
            .await
            .unwrap()
    };
    let (first, second) = (shared().await, shared().await);
    let alone = connect(&daemon).await;
    let given_up = tokio::time::timeout(
        Duration::from_millis(100),
        first.sandboxes().create(&request()),
    )
    .await;
    assert!(given_up.is_err(), "the creation was still running");
    // The creation of the first client counts for the second, not for a
    // client of its own.
    assert_eq!(
        (second.background().pending(), alone.background().pending()),
        (1, 0)
    );
    tokio::time::timeout(Duration::from_secs(5), second.background().wait())
        .await
        .unwrap();
    assert_eq!(background.pending(), 0);
    assert_eq!(
        daemon
            .requests()
            .iter()
            .filter(|r| r.method == "DELETE")
            .count(),
        1,
        "deleted before the wait ended"
    );
}

#[tokio::test]
async fn a_creation_stream_dropped_before_its_result_deletes_its_sandbox() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox",
            creation_stream().with_body_after(Duration::from_millis(100)),
        )
        .route("DELETE", "/sandbox/job-42", Reply::empty(204))
        .start();
    let client = connect(&daemon).await;
    let stream = client.sandboxes().create_stream(&request()).await.unwrap();
    assert!(format!("{stream:?}").contains("relayed"), "{stream:?}");
    drop(stream);
    assert_deleted(&daemon).await;
}

#[tokio::test]
async fn a_creation_read_to_its_result_or_refused_deletes_nothing() {
    let daemon = FakeDaemon::builder()
        .route("POST", "/sandbox", creation_stream())
        .route("DELETE", "/sandbox/job-42", Reply::empty(204))
        .start();
    let client = connect(&daemon).await;
    let created = client.sandboxes().create(&request()).await.unwrap();
    assert_eq!(created.id, "abc");

    // A name another sandbox holds: refused before any stream, whether the
    // caller waits for the answer or gives it up.
    let taken = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox",
            Reply::json(
                409,
                &json!({ "code": "sandbox_name_conflict", "message": "sandbox \"job-42\" already exists" }),
            )
            .delayed(Duration::from_millis(100)),
        )
        .route("DELETE", "/sandbox/job-42", Reply::empty(204))
        .start();
    let taken_client = connect(&taken).await;
    let refused = taken_client.sandboxes().create(&request()).await;
    assert!(matches!(refused, Err(Error::Api { .. })), "{refused:?}");
    let sandboxes = taken_client.sandboxes();
    let given_up =
        tokio::time::timeout(Duration::from_millis(20), sandboxes.create(&request())).await;
    assert!(given_up.is_err(), "the creation was still running");

    tokio::time::sleep(Duration::from_millis(300)).await;
    for daemon in [&daemon, &taken] {
        let deletions = daemon
            .requests()
            .into_iter()
            .filter(|r| r.method == "DELETE")
            .count();
        assert_eq!(
            deletions, 0,
            "a sandbox this request did not leave was deleted"
        );
    }
}

#[tokio::test]
async fn deletion_is_guarded_by_the_sandbox_identifier() {
    let daemon = FakeDaemon::builder()
        .route(
            "GET",
            "/sandbox/job-42",
            Reply::json(200, &sandbox_json("job-42", "stopped")),
        )
        .route(
            "DELETE",
            "/sandbox/job-42",
            Reply::json(200, &json!({ "message": "sandbox \"job-42\" deleted" })),
        )
        .start();
    let client = connect(&daemon).await;
    let sandbox = client.sandbox("job-42");

    sandbox.force_delete().await.unwrap();
    let query = daemon.request("DELETE", "/sandbox/job-42").query();
    assert_eq!(query["expected_id"], "11765de3-dd25-4a0f-810f-af8f3bccc1ca");
    assert_eq!(query["force"], "true");
    assert_eq!(
        daemon.requests().len(),
        2,
        "the identifier is fetched first"
    );

    sandbox
        .delete_with(&DeleteOptions::default().with_expected_id("known-id"))
        .await
        .unwrap();
    let last = daemon.requests().pop().unwrap();
    assert_eq!(last.query()["expected_id"], "known-id");
    assert_eq!(last.query()["force"], "false");
    assert_eq!(
        daemon.requests().len(),
        3,
        "a known identifier is not fetched"
    );
}

#[tokio::test]
async fn life_cycle_requests_use_the_cli_bodies() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox/job-42/stop",
            Reply::json(200, &sandbox_json("job-42", "stopped")),
        )
        .route(
            "POST",
            "/sandbox/job-42/save",
            Reply::json(
                201,
                &json!({ "image_id": "sha256:1", "tag": "docker.io/library/snap:v1" }),
            ),
        )
        .route(
            "PUT",
            "/sandbox/job-42/working-directory",
            Reply::json(200, &json!({ "message": "ok" })),
        )
        .route(
            "POST",
            "/sandbox/job-42/mounts",
            Reply::json(200, &json!({ "message": "Allowed" })),
        )
        .start();
    let client = connect(&daemon).await;
    let sandbox = client.sandbox("job-42");

    assert_eq!(sandbox.stop().await.unwrap().status, SandboxState::Stopped);
    assert_eq!(
        daemon.request("POST", "/sandbox/job-42/stop").json(),
        json!({})
    );
    let saved = sandbox.save("snap:v1").await.unwrap();
    assert_eq!(saved.tag, "docker.io/library/snap:v1");
    assert_eq!(
        daemon.request("POST", "/sandbox/job-42/save").json(),
        json!({ "tag": "snap:v1" })
    );
    sandbox.set_working_dir("/work").await.unwrap();
    assert_eq!(
        daemon
            .request("PUT", "/sandbox/job-42/working-directory")
            .json(),
        json!({ "working_dir": "/work" })
    );
    sandbox.allow_host_path("/srv/data").await.unwrap();
    assert_eq!(
        daemon.request("POST", "/sandbox/job-42/mounts").json(),
        json!({ "host_path": "/srv/data" })
    );
}

#[tokio::test]
async fn ports_round_trip() {
    let bound = json!([{ "host_ip": "127.0.0.1", "host_port": 18080, "protocol": "tcp4", "sandbox_port": 8080 }]);
    let daemon = FakeDaemon::builder()
        .route("POST", "/sandbox/job-42/ports", Reply::json(200, &bound))
        .start();
    let client = connect(&daemon).await;

    let published = client
        .sandbox("job-42")
        .publish(&[PortBinding::tcp(8080, 18080)])
        .await
        .unwrap();

    assert_eq!(published[0].protocol.as_deref(), Some("tcp4"));
    assert_eq!(
        daemon.request("POST", "/sandbox/job-42/ports").json(),
        json!([{ "sandbox_port": 8080, "host_port": 18080, "host_ip": "127.0.0.1", "protocol": "tcp" }])
    );
}

#[tokio::test]
async fn credentials_are_pushed_in_the_daemon_format() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox/job-42/credentials",
            Reply::json(200, &json!({ "message": "Credentials updated" })),
        )
        .start();
    let client = connect(&daemon).await;

    let update = CredentialsUpdate::default().with_custom_secret(
        CustomSecret::new(["api.example.com"], "sbx-cs-1", "dummy").with_env_name("API_KEY"),
    );
    let outcome = client
        .sandbox("job-42")
        .push_credentials(&update)
        .await
        .unwrap();
    assert_eq!(outcome.message.as_deref(), Some("Credentials updated"));
    assert!(outcome.withheld.is_empty());
    assert_eq!(
        daemon.request("POST", "/sandbox/job-42/credentials").json(),
        json!({ "custom_secrets": [{ "env_name": "API_KEY", "sentinel": "sbx-cs-1", "target": "api.example.com", "targets": ["api.example.com"], "value": "dummy" }] })
    );
}

#[test]
fn proxied_keys_find_their_hosts_in_the_kits_of_a_package() {
    let dir = tempfile::tempdir().unwrap();
    let inject = |domains: &[&str]| json!({ "inject": domains.iter().map(|d| json!({ "domain": d, "header": "x-api-key" })).collect::<Vec<_>>() });
    let template = json!({
        "name": "{{name}}", "agent": "claude", "kits": ["docker.io/sbx/claude@sha256:aa", "/kits/tools"],
        "kit_artifacts": [
            { "credentials": [
                { "service": "anthropic", "apiKey": inject(&["api.anthropic.com", "mcp-proxy.anthropic.com"]) },
                { "service": "github", "oauth": {} }
              ],
              "optionalCredentials": [{ "service": "anthropic", "apiKey": inject(&["api.anthropic.com", "claude.ai"]) }] },
            { "manifest": { "name": "tools" } }
        ]
    });
    std::fs::write(dir.path().join("create-body.json"), template.to_string()).unwrap();
    let package = KitPackage::open(dir.path()).unwrap();

    let key = ProxiedKey::for_service(&package, "anthropic", "ANTHROPIC_API_KEY", "dummy").unwrap();
    assert_eq!(key.env(), "ANTHROPIC_API_KEY");
    assert_eq!(
        key.hosts(),
        ["api.anthropic.com", "mcp-proxy.anthropic.com", "claude.ai"]
    );

    let error = ProxiedKey::for_service(&package, "github", "GH_TOKEN", "dummy").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("no kit of the package declares where the key of github goes"),
        "{error}"
    );
    let error = ProxiedKey::for_service(&package, "anthropic", "not a name", "dummy").unwrap_err();
    assert!(
        error
            .to_string()
            .contains("is not the name of an environment variable"),
        "{error}"
    );
}

#[tokio::test]
async fn proxied_keys_leave_a_placeholder_in_the_sandbox_and_the_key_to_the_proxy() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox",
            Reply::ndjson(&[json!({ "result": { "id": "1", "name": "job-42", "agent": "claude", "status": "running" } })]),
        )
        .route(
            "POST",
            "/sandbox/job-42/credentials",
            Reply::json(200, &json!({ "message": "Credentials updated", "withheld": ["anthropic"] })),
        )
        .start();
    let client = connect(&daemon).await;
    let anthropic = ProxiedKey::new(
        "ANTHROPIC_API_KEY",
        ["api.anthropic.com", "mcp-proxy.anthropic.com"],
        "dummy-anthropic",
    )
    .unwrap();
    let openai = ProxiedKey::new("OPENAI_API_KEY", ["api.openai.com"], "dummy-openai").unwrap();

    let request =
        CreateRequest::from_template(json!({ "name": "{{name}}", "agent": "claude" }), "job-42")
            .unwrap()
            .with_proxied_key(&anthropic)
            .with_proxied_key(&openai);
    client.sandboxes().create(&request).await.unwrap();
    let created = daemon.request("POST", "/sandbox").json();
    assert_eq!(
        created["environment"],
        json!({ "ANTHROPIC_API_KEY": anthropic.placeholder(), "OPENAI_API_KEY": openai.placeholder() })
    );
    assert!(
        !created.to_string().contains("dummy"),
        "a key went into the creation"
    );

    // One update carries every key: custom secrets replace those of the
    // sandbox as a whole.
    let outcome = client
        .sandbox("job-42")
        .push_proxied_keys(&[anthropic.clone(), openai.clone()])
        .await
        .unwrap();
    assert_eq!(outcome.withheld, ["anthropic"]);
    assert_eq!(
        daemon.request("POST", "/sandbox/job-42/credentials").json(),
        json!({ "custom_secrets": [
            { "env_name": "ANTHROPIC_API_KEY", "sentinel": anthropic.placeholder(), "target": "api.anthropic.com",
              "targets": ["api.anthropic.com", "mcp-proxy.anthropic.com"], "value": "dummy-anthropic" },
            { "env_name": "OPENAI_API_KEY", "sentinel": openai.placeholder(), "target": "api.openai.com",
              "targets": ["api.openai.com"], "value": "dummy-openai" }
        ] })
    );
}

#[tokio::test]
async fn archives_are_sent_as_tar_with_an_encoded_path() {
    let daemon = FakeDaemon::builder()
        .route(
            "PUT",
            "/sandbox/job-42/files",
            Reply::json(200, &json!({ "message": "files copied" })),
        )
        .start();
    let client = connect(&daemon).await;

    client
        .sandbox("job-42")
        .upload_archive("/home/agent/my dir", &b"tar-bytes"[..])
        .await
        .unwrap();

    let sent = daemon.request("PUT", "/sandbox/job-42/files");
    assert_eq!(sent.headers["content-type"], "application/x-tar");
    assert_eq!(sent.query()["path"], "/home/agent/my dir");
    assert_eq!(sent.body, b"tar-bytes");
}

#[tokio::test]
async fn files_are_written_into_their_parent_directory() {
    let daemon = FakeDaemon::builder()
        .route(
            "PUT",
            "/sandbox/job-42/files",
            Reply::json(200, &json!({ "message": "files copied" })),
        )
        .start();
    let client = connect(&daemon).await;
    let sandbox = client.sandbox("job-42");

    sandbox
        .write_file_with_mode("/work/bin/run.sh", "echo ok\n", 0o755)
        .await
        .unwrap();
    let sent = daemon.request("PUT", "/sandbox/job-42/files");
    assert_eq!(sent.query()["path"], "/work/bin");
    assert_eq!(
        tar_entries(&sent.body),
        [("run.sh".to_owned(), 0o755, b"echo ok\n".to_vec())]
    );

    let invalid = sandbox.write_file("relative.txt", "x").await.unwrap_err();
    assert!(matches!(invalid, Error::InvalidRequest(_)));
}

#[tokio::test]
async fn files_and_directories_are_read_back() {
    let source = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(source.path().join("out/logs")).unwrap();
    std::fs::write(source.path().join("out/logs/run.log"), "done\n").unwrap();
    let mut builder = tar::Builder::new(Vec::new());
    builder
        .append_dir_all("out", source.path().join("out"))
        .unwrap();
    let directory = builder.into_inner().unwrap();

    let daemon = FakeDaemon::builder()
        .route(
            "GET",
            "/sandbox/job-42/files",
            Reply::raw(
                200,
                "application/x-tar",
                tar_with_file("app.toml", b"a = 1\n"),
            ),
        )
        .start();
    let client = connect(&daemon).await;
    let contents = client
        .sandbox("job-42")
        .read_file("/etc/app.toml")
        .await
        .unwrap();
    assert_eq!(&contents[..], b"a = 1\n");
    assert_eq!(
        daemon.request("GET", "/sandbox/job-42/files").query()["path"],
        "/etc/app.toml"
    );

    let daemon = FakeDaemon::builder()
        .route(
            "GET",
            "/sandbox/job-42/files",
            Reply::raw(200, "application/x-tar", directory),
        )
        .start();
    let client = connect(&daemon).await;
    let target = tempfile::tempdir().unwrap();
    let sandbox = client.sandbox("job-42");
    sandbox
        .download_dir("/work/out", target.path().join("results"))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(target.path().join("results/out/logs/run.log")).unwrap(),
        "done\n"
    );
    let not_a_file = sandbox.read_file("/work/out").await.unwrap_err();
    assert!(matches!(not_a_file, Error::Archive { .. }));
}

#[tokio::test]
async fn host_directories_are_uploaded_under_their_name() {
    let source = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(source.path().join("repo/src")).unwrap();
    std::fs::write(source.path().join("repo/src/main.rs"), "fn main() {}\n").unwrap();
    let daemon = FakeDaemon::builder()
        .route(
            "PUT",
            "/sandbox/job-42/files",
            Reply::json(200, &json!({ "message": "files copied" })),
        )
        .start();
    let client = connect(&daemon).await;

    client
        .sandbox("job-42")
        .upload_dir(source.path().join("repo"), "/home/agent")
        .await
        .unwrap();
    let sent = daemon.request("PUT", "/sandbox/job-42/files");
    assert_eq!(sent.query()["path"], "/home/agent");
    // Written while it is sent: chunked, as the CLI sends it.
    assert_eq!(sent.headers["transfer-encoding"], "chunked");
    assert!(!sent.headers.contains_key("content-length"));
    let paths: Vec<String> = tar_entries(&sent.body).into_iter().map(|e| e.0).collect();
    assert!(paths.contains(&"repo/src/main.rs".to_owned()), "{paths:?}");

    let missing = client
        .sandbox("job-42")
        .upload_dir(source.path().join("absent"), "/home/agent")
        .await
        .unwrap_err();
    assert!(matches!(missing, Error::File { .. }));
}

/// A repository under `dir`, with what an upload of its contents keeps and
/// leaves out.
fn repository(dir: &std::path::Path) -> std::path::PathBuf {
    let repo = dir.join("repo");
    for (file, contents) in [
        (".git/HEAD", "ref: refs/heads/main\n"),
        ("src/main.rs", "fn main() {}\n"),
        ("node_modules/left/index.js", "out\n"),
        ("web/node_modules/kept.js", "kept\n"),
        ("pkg/__pycache__/mod.pyc", "out\n"),
        ("pkg/mod.py", "x = 1\n"),
        ("run.log", "out\n"),
    ] {
        std::fs::create_dir_all(repo.join(file).parent().unwrap()).unwrap();
        std::fs::write(repo.join(file), contents).unwrap();
    }
    std::os::unix::fs::symlink("src", repo.join("link")).unwrap();
    repo
}

/// A daemon that takes every upload to `job-42`.
fn uploading() -> FakeDaemon {
    FakeDaemon::builder()
        .route(
            "PUT",
            "/sandbox/job-42/files",
            Reply::json(200, &json!({ "message": "files copied" })),
        )
        .start()
}

/// The options leaving out the dependencies, caches and logs of
/// [`repository`].
fn left_out() -> UploadOptions {
    UploadOptions::default().with_exclude(["node_modules", "**/__pycache__", "*.log"])
}

#[tokio::test]
async fn the_contents_of_a_directory_are_uploaded_less_what_is_left_out() {
    let source = tempfile::tempdir().unwrap();
    let repo = repository(source.path());
    let daemon = uploading();
    let client = connect(&daemon).await;
    let sandbox = client.sandbox("job-42");

    sandbox
        .upload_dir_contents(&repo, "/work", &left_out())
        .await
        .unwrap();
    let sent = daemon.request("PUT", "/sandbox/job-42/files");
    assert_eq!(sent.query()["path"], "/work");
    assert_eq!(sent.headers["transfer-encoding"], "chunked");
    let entries = tar_entries(&sent.body);
    let paths: Vec<&str> = entries
        .iter()
        .map(|entry| entry.0.trim_end_matches('/'))
        .collect();
    // No entry for the directory itself, nor for `/work`; `.git` and a
    // `node_modules` the pattern does not name are kept; links stay links.
    assert_eq!(
        paths,
        [
            ".git",
            ".git/HEAD",
            "link",
            "pkg",
            "pkg/mod.py",
            "src",
            "src/main.rs",
            "web",
            "web/node_modules",
            "web/node_modules/kept.js"
        ]
    );
    let main = entries
        .iter()
        .find(|entry| entry.0 == "src/main.rs")
        .unwrap();
    assert_eq!(main.2, b"fn main() {}\n");

    // Nothing is left out by default.
    sandbox
        .upload_dir_contents(&repo, "/work", &UploadOptions::default())
        .await
        .unwrap();
    let uploads: Vec<_> = daemon
        .requests()
        .into_iter()
        .filter(|r| r.method == "PUT")
        .collect();
    assert!(
        tar_entries(&uploads[1].body)
            .iter()
            .any(|entry| entry.0 == "run.log")
    );
}

#[tokio::test]
async fn an_upload_of_contents_is_refused_before_it_is_sent_or_cut_when_unreadable() {
    let source = tempfile::tempdir().unwrap();
    let repo = repository(source.path());
    let daemon = uploading();
    let client = connect(&daemon).await;
    let sandbox = client.sandbox("job-42");

    let invalid = UploadOptions::default().with_exclude(["/node_modules"]);
    let error = sandbox
        .upload_dir_contents(&repo, "/work", &invalid)
        .await
        .unwrap_err();
    assert!(matches!(error, Error::InvalidRequest(_)), "{error}");
    let error = sandbox
        .upload_dir_contents(repo.join("run.log"), "/work", &left_out())
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::InvalidRequest(ref m) if m.contains("is not a directory")),
        "{error}"
    );
    let error = sandbox
        .upload_dir_contents(repo.join("absent"), "/work", &left_out())
        .await
        .unwrap_err();
    assert!(matches!(error, Error::File { .. }), "{error}");
    assert!(daemon.requests().iter().all(|r| r.method != "PUT"));

    // A directory the host cannot read cuts the upload.
    let locked = repo.join("pkg");
    std::fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    let readable = std::fs::read_dir(&locked).is_ok();
    let result = sandbox
        .upload_dir_contents(&repo, "/work", &left_out())
        .await;
    std::fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    // Root reads it all the same.
    if !readable {
        let error = result.unwrap_err();
        assert!(
            matches!(error, Error::File { ref path, .. } if *path == repo),
            "{error}"
        );
    }
}

#[tokio::test]
async fn large_directories_are_streamed_whole_and_an_unreadable_one_cuts_the_upload() {
    let source = tempfile::tempdir().unwrap();
    let data: Vec<u8> = (0..(1_u32 << 20)).map(|i| (i % 251) as u8).collect();
    std::fs::create_dir_all(source.path().join("data/nested")).unwrap();
    std::fs::write(source.path().join("data/nested/blob.bin"), &data).unwrap();
    let daemon = FakeDaemon::builder()
        .route(
            "PUT",
            "/sandbox/job-42/files",
            Reply::json(200, &json!({ "message": "files copied" })),
        )
        .start();
    let client = connect(&daemon).await;
    let sandbox = client.sandbox("job-42");

    // Many chunks, more than the channel holds: every byte arrives in order.
    sandbox
        .upload_dir(source.path().join("data"), "/work")
        .await
        .unwrap();
    let sent = daemon.request("PUT", "/sandbox/job-42/files");
    let blob = tar_entries(&sent.body)
        .into_iter()
        .find(|entry| entry.0 == "data/nested/blob.bin")
        .unwrap();
    assert_eq!(blob.2, data);

    // A directory the host cannot read cuts the request: the daemon never
    // gets an archive that looks whole, and the error names the directory.
    let locked = source.path().join("data/nested");
    std::fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    let readable = std::fs::read_dir(&locked).is_ok();
    let result = sandbox
        .upload_dir(source.path().join("data"), "/work")
        .await;
    std::fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    // Root reads it all the same.
    if !readable {
        let error = result.unwrap_err();
        assert!(
            matches!(error, Error::File { ref path, .. } if path.ends_with("data")),
            "{error}"
        );
        assert_eq!(
            daemon
                .requests()
                .iter()
                .filter(|r| r.method == "PUT")
                .count(),
            1,
            "the cut upload got no answer"
        );
    }

    // A daemon gone before the body is read: its error, not the writer's.
    drop(daemon);
    let error = sandbox
        .upload_dir(source.path().join("data"), "/work")
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Connect { .. }), "{error}");
}

#[tokio::test]
async fn archives_are_sent_as_a_program_streams_them() {
    let daemon = FakeDaemon::builder()
        .route(
            "PUT",
            "/sandbox/job-42/files",
            Reply::json(200, &json!({ "message": "files copied" })),
        )
        .start();
    let client = connect(&daemon).await;
    let sandbox = client.sandbox("job-42");

    let archive = tar_with_file("app.toml", b"a = 1\n");
    let (sender, receiver) = tokio::sync::mpsc::channel(2);
    let chunks: Vec<bytes::Bytes> = archive
        .chunks(100)
        .map(bytes::Bytes::copy_from_slice)
        .collect();
    let feeder = tokio::spawn(async move {
        for chunk in chunks {
            sender.send(Ok(chunk)).await.unwrap();
        }
    });
    sandbox
        .upload_archive_stream("/etc", Received(receiver))
        .await
        .unwrap();
    feeder.await.unwrap();
    let sent = daemon.request("PUT", "/sandbox/job-42/files");
    assert_eq!(sent.query()["path"], "/etc");
    assert_eq!(sent.headers["content-type"], "application/x-tar");
    assert_eq!(sent.headers["transfer-encoding"], "chunked");
    assert_eq!(sent.body, archive);

    // An error of the stream cuts the request and comes back as its source.
    let (sender, receiver) = tokio::sync::mpsc::channel(2);
    sender
        .send(Ok(bytes::Bytes::from_static(b"half")))
        .await
        .unwrap();
    sender
        .send(Err(std::io::Error::other("the archive broke")))
        .await
        .unwrap();
    let error = sandbox
        .upload_archive_stream("/etc", Received(receiver))
        .await
        .unwrap_err();
    assert!(matches!(error, Error::Http { .. }), "{error}");
    assert!(
        std::error::Error::source(&error)
            .and_then(std::error::Error::source)
            .is_some_and(|source| source.to_string() == "the archive broke"),
        "{error:?}"
    );
}

/// The receiving side of a channel of chunks, as a stream.
struct Received(tokio::sync::mpsc::Receiver<std::io::Result<bytes::Bytes>>);

impl futures_core::Stream for Received {
    type Item = std::io::Result<bytes::Bytes>;

    fn poll_next(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.get_mut().0.poll_recv(cx)
    }
}

#[tokio::test]
async fn archives_are_read_back_chunk_by_chunk() {
    let source = tempfile::tempdir().unwrap();
    let data = vec![3_u8; 300 << 10];
    std::fs::create_dir_all(source.path().join("out")).unwrap();
    std::fs::write(source.path().join("out/big.bin"), &data).unwrap();
    let mut builder = tar::Builder::new(Vec::new());
    builder
        .append_dir_all("out", source.path().join("out"))
        .unwrap();
    let directory = builder.into_inner().unwrap();
    let daemon = FakeDaemon::builder()
        .route(
            "GET",
            "/sandbox/job-42/files",
            Reply::raw(200, "application/x-tar", directory.clone()),
        )
        .start();
    let client = connect(&daemon).await;
    let sandbox = client.sandbox("job-42");

    let mut stream = sandbox.download_archive_stream("/work/out").await.unwrap();
    assert_eq!(
        format!("{stream:?}"),
        "ArchiveStream { operation: \"file download\", .. }"
    );
    let mut received = Vec::new();
    while let Some(chunk) = stream.next().await {
        received.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(received, directory);
    let sent = daemon.request("GET", "/sandbox/job-42/files");
    assert_eq!(sent.query()["path"], "/work/out");
    assert_eq!(sent.headers["accept"], "application/x-tar");

    // Extracted as it arrives.
    let target = tempfile::tempdir().unwrap();
    sandbox
        .download_dir("/work/out", target.path())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(target.path().join("out/big.bin")).unwrap(),
        data
    );
}

#[tokio::test]
async fn a_download_cut_or_refused_by_the_host_says_why() {
    let source = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(source.path().join("out")).unwrap();
    std::fs::write(source.path().join("out/big.bin"), vec![1_u8; 200 << 10]).unwrap();
    let mut builder = tar::Builder::new(Vec::new());
    builder
        .append_dir_all("out", source.path().join("out"))
        .unwrap();
    let directory = builder.into_inner().unwrap();

    // The connection breaks halfway: the error of the stream, not of tar.
    let daemon = FakeDaemon::builder()
        .route(
            "GET",
            "/sandbox/job-42/files",
            Reply::raw(200, "application/x-tar", directory.clone()).truncated(),
        )
        .start();
    let client = connect(&daemon).await;
    let target = tempfile::tempdir().unwrap();
    let error = client
        .sandbox("job-42")
        .download_dir("/work/out", target.path())
        .await
        .unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("file download: HTTP error while talking to sandboxd"),
        "{error}"
    );

    // A target the host cannot write: the extraction stops the reading.
    let daemon = FakeDaemon::builder()
        .route(
            "GET",
            "/sandbox/job-42/files",
            Reply::raw(200, "application/x-tar", directory),
        )
        .start();
    let client = connect(&daemon).await;
    let file = target.path().join("file");
    std::fs::write(&file, "").unwrap();
    let error = client
        .sandbox("job-42")
        .download_dir("/work/out", file.join("results"))
        .await
        .unwrap_err();
    assert!(
        matches!(error, Error::File { ref path, .. } if *path == file.join("results")),
        "{error}"
    );

    // A missing path answers before any extraction.
    let daemon = FakeDaemon::builder()
        .route(
            "GET",
            "/sandbox/job-42/files",
            Reply::json(404, &json!({ "message": "no such file or directory" })),
        )
        .start();
    let error = connect(&daemon)
        .await
        .sandbox("job-42")
        .download_archive_stream("/work/absent")
        .await
        .unwrap_err();
    assert!(error.is_not_found(), "{error}");
}

#[tokio::test]
async fn sessions_are_reopened_until_the_last_guard_is_dropped() {
    // The fake daemon closes every session immediately, forcing reconnections.
    let daemon = FakeDaemon::builder()
        .route("GET", "/sandbox/job-42/session", Reply::empty(200))
        .start();
    let client = connect(&daemon).await;
    let sessions = || {
        daemon
            .requests()
            .iter()
            .filter(|r| r.path() == "/sandbox/job-42/session")
            .count()
    };

    let guard = client.sandbox("job-42").hold_session().await.unwrap();
    let shared = guard.clone();
    assert_eq!(shared.sandbox(), "job-42");
    drop(guard);
    tokio::time::sleep(Duration::from_millis(1_300)).await;
    assert!(
        sessions() >= 2,
        "a clone keeps the session ({} request)",
        sessions()
    );

    drop(shared);
    tokio::time::sleep(Duration::from_millis(700)).await;
    let after_drop = sessions();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(
        after_drop,
        sessions(),
        "session kept re-opening after the last guard was dropped"
    );
}

#[tokio::test]
async fn ensure_running_follows_the_cli_sequence() {
    let daemon = FakeDaemon::builder()
        .route("GET", "/sandbox/job-42/session", Reply::empty(200))
        .route(
            "POST",
            "/sandbox/job-42/credentials",
            Reply::json(200, &json!({ "message": "Credentials updated" })),
        )
        .route(
            "POST",
            "/sandbox/job-42/start",
            Reply::json(200, &sandbox_json("job-42", "running")),
        )
        .start();
    let client = connect(&daemon).await;

    let _running = client.sandbox("job-42").ensure_running().await.unwrap();
    let paths: Vec<String> = daemon
        .requests()
        .iter()
        .map(|r| r.path().to_owned())
        .take(3)
        .collect();
    assert_eq!(
        paths,
        [
            "/sandbox/job-42/session",
            "/sandbox/job-42/credentials",
            "/sandbox/job-42/start"
        ]
    );
}

#[tokio::test]
async fn holding_a_session_on_a_missing_sandbox_fails() {
    let daemon = FakeDaemon::builder()
        .route(
            "GET",
            "/sandbox/ghost/session",
            Reply::json(404, &json!({ "message": "sandbox \"ghost\" not found" })),
        )
        .start();
    let client = connect(&daemon).await;

    assert!(
        client
            .sandbox("ghost")
            .hold_session()
            .await
            .unwrap_err()
            .is_not_found()
    );
}

#[tokio::test]
async fn ssh_tunnel_asks_for_the_ssh_protocol() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox/job-42/ssh",
            Reply::upgrade("ssh", &[], b"SSH-2.0-Go\r\n".to_vec()),
        )
        .start();
    let client = connect(&daemon).await;

    let mut tunnel = client.sandbox("job-42").ssh_tunnel().await.unwrap();
    let mut banner = vec![0_u8; 12];
    tunnel.read_exact(&mut banner).await.unwrap();
    assert_eq!(banner, b"SSH-2.0-Go\r\n");
    drop(tunnel);

    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        daemon.request("POST", "/sandbox/job-42/ssh").headers["upgrade"],
        "ssh"
    );
}

#[tokio::test]
async fn service_secrets_are_pushed_as_the_cli_scopes_them() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox/job-42/credentials",
            Reply::json(200, &json!({ "message": "Credentials updated" })),
        )
        .start();
    let client = connect(&daemon).await;
    let sandbox = client.sandbox("job-42");

    sandbox
        .push_service_secret("github", "dummy")
        .await
        .unwrap();
    sandbox.remove_service_secret("github").await.unwrap();
    let bodies: Vec<serde_json::Value> = daemon
        .requests()
        .iter()
        .map(support::Recorded::json)
        .collect();
    assert_eq!(
        bodies,
        [
            json!({ "credential_values": [{ "service": "github", "value": "dummy" }],
                    "credential_sources": { "github": { "source": "SANDBOX_STORED_CREDENTIAL_JOB_42_GITHUB", "type": "env" } } }),
            json!({ "credential_values": [{ "service": "github", "value": "" }],
                    "removed_credential_sources": ["github"] }),
        ]
    );
}

#[tokio::test]
async fn existence_is_told_apart_from_failures() {
    for (status, expected) in [(200, Some(true)), (404, Some(false)), (500, None)] {
        let body = if status == 200 {
            sandbox_json("job-42", "running")
        } else {
            json!({ "message": "sandbox inspection failed" })
        };
        let daemon = FakeDaemon::builder()
            .route("GET", "/sandbox/job-42", Reply::json(status, &body))
            .start();
        let client = connect(&daemon).await;

        let exists = client.sandbox("job-42").exists().await;
        assert_eq!(exists.ok(), expected, "inspection answered {status}");
        let found = client.sandboxes().find("job-42").await;
        assert_eq!(
            found.ok().map(|sandbox| sandbox.is_some()),
            expected,
            "inspection answered {status}"
        );
    }
}

#[tokio::test]
async fn deletion_mounts_and_metrics_use_the_cli_requests() {
    let daemon = FakeDaemon::builder()
        .route(
            "GET",
            "/sandbox/job-42",
            Reply::json(200, &sandbox_json("job-42", "stopped")),
        )
        .route(
            "DELETE",
            "/sandbox/job-42",
            Reply::json(200, &json!({ "message": "sandbox \"job-42\" deleted" })),
        )
        .route(
            "DELETE",
            "/sandbox/job-42/mounts",
            Reply::json(200, &json!({ "message": "Revoked" })),
        )
        .route(
            "GET",
            "/sandbox/job-42/debug/vm",
            Reply::raw(200, "text/plain", "vm_up 1\n"),
        )
        .start();
    let client = connect(&daemon).await;
    let sandbox = client.sandbox("job-42");

    sandbox.delete().await.unwrap();
    let query = daemon.request("DELETE", "/sandbox/job-42").query();
    assert_eq!(query["expected_id"], "11765de3-dd25-4a0f-810f-af8f3bccc1ca");
    assert_eq!(query["force"], "false", "a plain deletion is not forced");

    sandbox.revoke_host_path("/srv/data").await.unwrap();
    assert_eq!(
        daemon.request("DELETE", "/sandbox/job-42/mounts").json(),
        json!({ "host_path": "/srv/data" })
    );

    assert_eq!(sandbox.vm_metrics().await.unwrap(), "vm_up 1\n");
    let metrics = daemon.request("GET", "/sandbox/job-42/debug/vm");
    assert_eq!(metrics.query()["route"], "/metrics");
    assert_eq!(metrics.headers["accept"], "*/*");
}

#[tokio::test]
async fn start_options_forward_the_ssh_agent() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox/job-42/start",
            Reply::json(200, &sandbox_json("job-42", "running")),
        )
        .start();
    let client = connect(&daemon).await;

    let options = StartOptions::default().with_ssh_agent_socket("/run/ssh-agent.sock");
    let started = client.sandbox("job-42").start_with(&options).await.unwrap();
    assert!(started.is_running());
    assert_eq!(
        daemon.request("POST", "/sandbox/job-42/start").json(),
        json!({ "ssh_agent_socket_path": "/run/ssh-agent.sock" })
    );
}

#[tokio::test]
async fn ports_are_listed_unpublished_and_replaced() {
    let bound = json!([{ "host_ip": "0.0.0.0", "host_port": 15353, "protocol": "udp4", "sandbox_port": 5353 }]);
    let daemon = FakeDaemon::builder()
        .route("GET", "/sandbox/job-42/ports", Reply::json(200, &bound))
        .route(
            "POST",
            "/sandbox/job-42/ports/unpublish",
            Reply::json(200, &json!({ "message": "ok" })),
        )
        .route(
            "POST",
            "/sandbox/job-42/ports/replace-desired",
            Reply::json(200, &json!({ "message": "ok" })),
        )
        .start();
    let client = connect(&daemon).await;
    let sandbox = client.sandbox("job-42");
    let dns = PortBinding::udp(5353, 15353).with_host_ip("0.0.0.0");

    let ports = sandbox.ports().await.unwrap();
    assert_eq!(ports[0].sandbox_port, 5353);
    assert_eq!(ports[0].protocol.as_deref(), Some("udp4"));

    sandbox.unpublish(std::slice::from_ref(&dns)).await.unwrap();
    assert_eq!(
        daemon
            .request("POST", "/sandbox/job-42/ports/unpublish")
            .json(),
        json!([{ "sandbox_port": 5353, "host_port": 15353, "host_ip": "0.0.0.0", "protocol": "udp" }])
    );

    let web = PortBinding::tcp(8080, 18080);
    sandbox.replace_desired_port(&dns, &web).await.unwrap();
    let body = daemon
        .request("POST", "/sandbox/job-42/ports/replace-desired")
        .json();
    assert_eq!(body["old"]["protocol"], "udp");
    assert_eq!(body["new"]["host_port"], 18080);
}

#[tokio::test]
async fn ssh_tunnels_carry_bytes_both_ways() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox/job-42/ssh",
            Reply::upgrade("ssh", &[], b"SSH-2.0-Go\r\n".to_vec()),
        )
        .start();
    let client = connect(&daemon).await;

    let mut tunnel = client.sandbox("job-42").ssh_tunnel().await.unwrap();
    assert_eq!(format!("{tunnel:?}"), "SshTunnel { .. }");
    tunnel.write_all(b"SSH-2.0-OpenSSH\r\n").await.unwrap();
    tunnel.flush().await.unwrap();
    tunnel.shutdown().await.unwrap();
    let mut banner = Vec::new();
    tunnel.read_to_end(&mut banner).await.unwrap();
    assert_eq!(banner, b"SSH-2.0-Go\r\n");

    assert_eq!(
        daemon.request("POST", "/sandbox/job-42/ssh").upgrade_input,
        b"SSH-2.0-OpenSSH\r\n"
    );
}

/// A `SecretString` the program holds is passed on without the program
/// exposing it (feature `secrecy`).
#[cfg(feature = "secrecy")]
#[test]
fn secrecy_strings_are_taken_as_secrets() {
    let secret = Secret::from(secrecy::SecretString::from("dummy-value".to_owned()));
    assert_eq!(secret.expose_secret(), "dummy-value");
    assert_eq!(format!("{secret:?}"), "Secret(***)");
}

#[test]
fn secrets_never_show_in_debug_output() {
    let secret = Secret::new("dummy-value");
    assert_eq!(secret.expose_secret(), "dummy-value");
    assert_eq!(format!("{secret:?}"), "Secret(***)");
    assert_eq!(
        Secret::from("dummy-value".to_owned()).expose_secret(),
        secret.expose_secret()
    );
    // The daemon takes the value as a plain JSON string, both ways.
    assert_eq!(serde_json::to_value(&secret).unwrap(), json!("dummy-value"));
    let read: Secret = serde_json::from_value(json!("dummy-value")).unwrap();
    assert_eq!(read.expose_secret(), "dummy-value");

    let cleared = ServiceCredential::cleared("github");
    assert_eq!(cleared.value.expose_secret(), "");
    assert!(!format!("{:?}", ServiceCredential::new("github", "dummy-value")).contains("dummy"));
}

#[test]
fn empty_credential_updates_are_recognised() {
    assert!(CredentialsUpdate::default().is_empty());
    let update = CredentialsUpdate::default().with_custom_secret(CustomSecret::new(
        ["api.example.com"],
        "sbx-cs-1",
        "dummy",
    ));
    assert!(!update.is_empty());
}

#[test]
fn sandbox_states_print_as_the_daemon_spells_them() {
    for (state, wire) in [
        (SandboxState::Running, "running"),
        (SandboxState::Stopped, "stopped"),
        (SandboxState::Other("paused".into()), "paused"),
    ] {
        assert_eq!(state.as_str(), wire);
        assert_eq!(
            format!("{state:>8}"),
            format!("{wire:>8}"),
            "padding is honoured"
        );
        assert_eq!(String::from(state), wire);
    }
}

#[tokio::test]
async fn creation_streams_reject_malformed_lines() {
    for line in ["not json", r#"{"result":{"id":42}}"#] {
        let daemon = FakeDaemon::builder()
            .route(
                "POST",
                "/sandbox",
                Reply::raw(200, "application/x-ndjson", format!("{line}\n")),
            )
            .start();
        let client = connect(&daemon).await;

        let error = client.sandboxes().create(&request()).await.unwrap_err();
        assert!(
            matches!(
                error,
                Error::Decode {
                    operation: "sandbox creation",
                    ..
                }
            ),
            "{line}: {error}"
        );
    }
}

#[tokio::test]
async fn a_held_session_reports_its_connection() {
    // The daemon keeps the session open well past the assertions.
    let daemon = FakeDaemon::builder()
        .route(
            "GET",
            "/sandbox/job-42/session",
            Reply::empty(200).with_body_after(Duration::from_secs(5)),
        )
        .start();
    let client = connect(&daemon).await;

    let guard = client.sandbox("job-42").hold_session().await.unwrap();
    assert!(guard.is_connected());
    guard.release();
}

#[tokio::test]
async fn sessions_end_once_the_sandbox_is_gone() {
    // The first session closes at once and cannot be re-opened: a daemon
    // error is retried, a missing sandbox ends the session.
    let daemon = FakeDaemon::builder()
        .route_sequence(
            "GET",
            "/sandbox/job-42/session",
            vec![
                Reply::raw(200, "text/plain", "keep-alive").truncated(),
                Reply::json(500, &json!({ "message": "session failed" })),
                Reply::json(404, &json!({ "message": "sandbox \"job-42\" not found" })),
            ],
        )
        .start();
    let client = connect(&daemon).await;

    let attempts = || {
        daemon
            .requests()
            .iter()
            .filter(|r| r.path() == "/sandbox/job-42/session")
            .count()
    };

    let guard = client.sandbox("job-42").hold_session().await.unwrap();
    // Re-opened after 0.5 s, then after 1 s more.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while attempts() < 3 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(!guard.is_connected());
    // A further attempt would come 2 s after the last one.
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    assert_eq!(attempts(), 3, "no attempt after the sandbox is gone");
}

#[tokio::test]
async fn creation_options_use_the_fields_the_cli_sends() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox",
            Reply::ndjson(&[json!({ "result": { "id": "1", "name": "job-42", "agent": "shell", "status": "running" } })]),
        )
        .start();
    let client = connect(&daemon).await;

    let request = request()
        .with_workspace("/srv/project")
        .with_additional_workspace(Workspace::new("/srv/docs").read_only())
        .with_additional_workspace(Workspace::new("/srv/data").at("/workspace/data"))
        .with_additional_workspace(Workspace::new("/srv/project/README.md").read_only())
        .with_port(PortBinding::tcp(8082, 18082))
        .with_skills(SkillsMode::Off)
        .with_profile("strict")
        .with_bindings_path("/home/agent/.config/sbx/credentials.yaml");
    client.sandboxes().create(&request).await.unwrap();

    // What `create-w-workspaces` and `create-s-options` of the `agents` suite
    // sent, the CLI rewriting `tcp` as `tcp4`.
    let body = daemon.request("POST", "/sandbox").json();
    assert_eq!(body["workspace"], "/srv/project");
    assert_eq!(
        body["additional_workspaces"],
        json!([
            { "dir": "/srv/docs", "read_only": true },
            { "dir": "/srv/data", "target": "/workspace/data" },
            { "dir": "/srv/project/README.md", "read_only": true }
        ])
    );
    assert_eq!(
        body["ports"],
        json!([{ "sandbox_port": 8082, "host_port": 18082, "host_ip": "127.0.0.1", "protocol": "tcp" }])
    );
    assert_eq!(body["skills"], "off");
    assert_eq!(body["profile"], "strict");
    assert_eq!(
        body["bindings_path"],
        "/home/agent/.config/sbx/credentials.yaml"
    );
    assert!(
        body.get("clone").is_none(),
        "a plain workspace is not cloned"
    );
}

#[tokio::test]
async fn a_saved_sandbox_is_the_template_of_a_new_one() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox/job-42/save",
            Reply::json(201, &json!({ "image_id": "sha256:5a7e", "tag": "docker.io/library/job-42-snapshot:v1" })),
        )
        .route(
            "POST",
            "/sandbox",
            Reply::ndjson(&[json!({ "result": { "id": "2", "name": "job-43", "agent": "shell", "status": "running" } })]),
        )
        .start();
    let client = connect(&daemon).await;

    let saved = client
        .sandbox("job-42")
        .save("job-42-snapshot:v1")
        .await
        .unwrap();
    // The daemon answers with the normalized reference of the tag.
    assert_eq!(saved.tag, "docker.io/library/job-42-snapshot:v1");
    let mut from_saved = request()
        .with_template("job-42-snapshot:v1")
        .with_pull_policy(PullPolicy::Never);
    from_saved.name = "job-43".to_owned();
    client.sandboxes().create(&from_saved).await.unwrap();

    // What `create-b-from-template` of the `templates` suite sent for
    // `sbx create -t audit-snap:v1 --pull never`.
    let body = daemon.request("POST", "/sandbox").json();
    assert_eq!(body["template"], "job-42-snapshot:v1");
    assert_eq!(body["pull_policy"], "never");
    assert!(request().template.is_none(), "no template by default");
    assert!(
        serde_json::to_value(request())
            .unwrap()
            .get("template")
            .is_none()
    );
}

#[test]
fn clone_mode_and_creation_options_round_trip() {
    let cloned = request().with_cloned_workspace("/srv/repo");
    let body = serde_json::to_value(&cloned).unwrap();
    assert_eq!(body["workspace"], "/srv/repo");
    assert_eq!(body["clone"], true);
    assert!(body.get("additional_workspaces").is_none());
    assert!(body.get("ports").is_none());

    let template = json!({
        "name": "{{name}}", "agent": "shell", "clone": true, "workspace": "/srv/repo",
        "skills": "readwrite", "additional_workspaces": [{ "dir": "/srv/docs", "read_only": true }]
    });
    let decoded = CreateRequest::from_template(template, "job-42").unwrap();
    assert!(decoded.clone);
    assert_eq!(decoded.skills, Some(SkillsMode::Readwrite));
    assert_eq!(
        decoded.additional_workspaces,
        [Workspace::new("/srv/docs").read_only()]
    );
    assert!(decoded.extra.is_empty(), "every field is known");
}

#[tokio::test]
async fn an_unknown_profile_is_refused_before_creation() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox",
            Reply::json(
                400,
                &json!({ "message": "profile \"zz-audit-none\" not found. Use an existing profile (sbx policy profile ls) or omit --profile" }),
            ),
        )
        .start();
    let client = connect(&daemon).await;

    let error = client
        .sandboxes()
        .create(&request().with_profile("zz-audit-none"))
        .await
        .unwrap_err();
    assert!(error.is_invalid_input(), "{error}");
}

#[tokio::test]
async fn custom_secrets_are_replaced_whole_or_removed_on_purpose() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/sandbox/job-42/credentials",
            Reply::json(200, &json!({ "message": "Credentials updated" })),
        )
        .start();
    let client = connect(&daemon).await;
    let sandbox = client.sandbox("job-42");

    sandbox
        .push_credentials(&CredentialsUpdate::default())
        .await
        .unwrap();
    sandbox
        .push_credentials(&CredentialsUpdate::default().without_custom_secrets())
        .await
        .unwrap();
    let bodies: Vec<serde_json::Value> = daemon
        .requests()
        .iter()
        .map(support::Recorded::json)
        .collect();
    // An empty update leaves the custom secrets of the sandbox; an empty list
    // removes them.
    assert_eq!(bodies, [json!({}), json!({ "custom_secrets": [] })]);

    assert!(CredentialsUpdate::default().is_empty());
    assert!(
        !CredentialsUpdate::default()
            .without_custom_secrets()
            .is_empty()
    );
    let decoded: CredentialsUpdate =
        serde_json::from_value(json!({ "custom_secrets": [] })).unwrap();
    assert!(
        decoded
            .custom_secrets
            .is_some_and(|secrets| secrets.is_empty())
    );
    let decoded: CredentialsUpdate = serde_json::from_value(json!({})).unwrap();
    assert!(decoded.custom_secrets.is_none());
}
