//! Image operations against a fake daemon: inspection, existence, export and
//! removal, and the decoding of the progress lines of a pull.

#![allow(
    clippy::unwrap_used,
    reason = "test helpers fail the test that calls them by panicking"
)]

mod support;

use docker_sandbox::Error;
use docker_sandbox::image::ImageSummary;
use serde_json::json;
use support::{FakeDaemon, Reply, connect};

#[tokio::test]
async fn images_are_inspected_by_reference() {
    let daemon = FakeDaemon::builder()
        .route(
            "GET",
            "/docker/images/inspect",
            Reply::json(
                200,
                &json!({ "id": "sha256:6bde", "agent": "shell", "cmd": ["bash", "-l"], "user": "1000" }),
            ),
        )
        .route(
            "GET",
            "/docker/images/local-metadata",
            Reply::json(200, &json!({ "local_snapshot": true })),
        )
        .start();
    let client = connect(&daemon).await;
    let images = client.images();

    let inspect = images.inspect("docker.io/sbx/shell:latest").await.unwrap();
    assert_eq!(inspect.agent.as_deref(), Some("shell"));
    assert_eq!(inspect.cmd, ["bash", "-l"]);
    assert_eq!(
        daemon.request("GET", "/docker/images/inspect").query()["name"],
        "docker.io/sbx/shell:latest"
    );

    let metadata = images.local_metadata("job-42-snapshot:1").await.unwrap();
    assert!(metadata.local_snapshot);
    assert_eq!(
        daemon
            .request("GET", "/docker/images/local-metadata")
            .query()["name"],
        "job-42-snapshot:1"
    );
}

#[tokio::test]
async fn a_missing_image_is_not_an_error_for_exists() {
    for (status, expected) in [(200, Some(true)), (404, Some(false)), (500, None)] {
        let body = if status == 200 {
            json!({ "id": "sha256:6bde" })
        } else {
            json!({ "message": "image inspection failed" })
        };
        let daemon = FakeDaemon::builder()
            .route("GET", "/docker/images/inspect", Reply::json(status, &body))
            .start();
        let client = connect(&daemon).await;

        let exists = client.images().exists("docker.io/sbx/shell:latest").await;
        assert_eq!(exists.ok(), expected, "inspection answered {status}");
    }
}

#[tokio::test]
async fn images_are_exported_and_removed() {
    let daemon = FakeDaemon::builder()
        .route(
            "GET",
            "/docker/images/export",
            Reply::raw(200, "application/x-tar", b"tar bytes".as_slice()),
        )
        .route("DELETE", "/docker/images/remove", Reply::empty(200))
        .start();
    let client = connect(&daemon).await;
    let images = client.images();

    let archive = images.export("sbx-kit-src:spec-abc").await.unwrap();
    assert_eq!(archive.as_ref(), b"tar bytes");
    let export = daemon.request("GET", "/docker/images/export");
    assert_eq!(export.query()["name"], "sbx-kit-src:spec-abc");
    assert_eq!(export.headers["accept"], "application/x-tar");

    images.remove("sbx-kit-src:spec-abc").await.unwrap();
    assert_eq!(
        daemon.request("DELETE", "/docker/images/remove").query()["name"],
        "sbx-kit-src:spec-abc"
    );
}

#[tokio::test]
async fn image_files_are_loaded_as_they_are_read() {
    let dir = tempfile::tempdir().unwrap();
    let archive: Vec<u8> = (0..(700_u32 << 10)).map(|i| (i % 253) as u8).collect();
    let path = dir.path().join("image.tar");
    std::fs::write(&path, &archive).unwrap();
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/docker/images/load",
            Reply::json(200, &json!({ "message": "image loaded" })),
        )
        .start();
    let client = connect(&daemon).await;
    let images = client.images();

    images.load_file(&path).await.unwrap();
    let load = daemon.request("POST", "/docker/images/load");
    assert_eq!(load.headers["content-type"], "application/octet-stream");
    assert_eq!(load.headers["transfer-encoding"], "chunked");
    assert_eq!(load.body, archive);

    // A missing file fails before the request, one that cannot be read
    // (a directory opens, and fails to read) cuts it.
    let missing = images.load_file(dir.path().join("absent.tar")).await;
    assert!(matches!(missing, Err(Error::File { .. })), "{missing:?}");
    let unreadable = images.load_file(dir.path()).await.unwrap_err();
    assert!(
        matches!(unreadable, Error::File { ref path, .. } if path == dir.path()),
        "{unreadable}"
    );
    assert_eq!(
        daemon
            .requests()
            .iter()
            .filter(|r| r.path() == "/docker/images/load")
            .count(),
        1,
        "neither got an answer"
    );
}

#[tokio::test]
async fn image_exports_are_streamed_chunk_by_chunk() {
    let archive = vec![7_u8; 256 << 10];
    let daemon = FakeDaemon::builder()
        .route(
            "GET",
            "/docker/images/export",
            Reply::raw(200, "application/x-tar", archive.clone()),
        )
        .start();
    let client = connect(&daemon).await;

    let mut stream = client
        .images()
        .export_stream("docker.io/sbx/shell:latest")
        .await
        .unwrap();
    assert_eq!(
        format!("{stream:?}"),
        "ExportStream { operation: \"image export\", .. }"
    );
    let mut received = Vec::new();
    while let Some(chunk) = stream.next().await {
        received.extend_from_slice(&chunk.unwrap());
    }
    assert_eq!(received, archive);
    let export = daemon.request("GET", "/docker/images/export");
    assert_eq!(export.query()["name"], "docker.io/sbx/shell:latest");
    assert_eq!(export.headers["accept"], "application/x-tar");
}

#[tokio::test]
async fn image_export_streams_report_a_missing_image_and_a_broken_archive() {
    let daemon = FakeDaemon::builder()
        .route(
            "GET",
            "/docker/images/export",
            Reply::json(404, &json!({ "message": "image not found" })),
        )
        .start();
    let client = connect(&daemon).await;
    let error = client.images().export_stream("absent").await.unwrap_err();
    assert!(error.is_not_found(), "{error}");

    let daemon = FakeDaemon::builder()
        .route(
            "GET",
            "/docker/images/export",
            Reply::raw(200, "application/x-tar", b"half an archive".as_slice()).truncated(),
        )
        .start();
    let client = connect(&daemon).await;
    let mut stream = client.images().export_stream("broken").await.unwrap();
    let mut chunks = Vec::new();
    while let Some(chunk) = stream.next().await {
        chunks.push(chunk);
    }
    let error = chunks.pop().unwrap().unwrap_err().to_string();
    assert!(
        error.starts_with("image export: HTTP error while talking to sandboxd"),
        "{error}"
    );
}

#[test]
fn references_prefer_the_tag_then_the_digest_then_the_identifier() {
    let reference = |image: serde_json::Value| {
        serde_json::from_value::<ImageSummary>(image)
            .unwrap()
            .reference()
    };

    assert_eq!(
        reference(
            json!({ "repository": "docker.io/sbx/shell", "tag": "latest", "id": "sha256:1", "digest": "sha256:2" })
        ),
        "docker.io/sbx/shell:latest"
    );
    assert_eq!(
        reference(
            json!({ "repository": "docker.io/sbx/shell", "tag": "", "id": "sha256:1", "digest": "sha256:2" })
        ),
        "docker.io/sbx/shell@sha256:2"
    );
    assert_eq!(
        reference(json!({ "repository": "sbx-kit-src", "id": "sha256:1" })),
        "sbx-kit-src@sha256:1"
    );
}

#[tokio::test]
async fn pull_progress_skips_blank_lines_and_rejects_malformed_ones() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/docker/images/create",
            Reply::raw(
                200,
                "application/x-ndjson",
                "\n{\"status\":\"Pulling\"}\n\nnot json\n",
            ),
        )
        .start();
    let client = connect(&daemon).await;

    let mut stream = client.images().pull_stream("sbx/shell").await.unwrap();
    let first = stream.next().await.unwrap().unwrap();
    assert_eq!(first.status.as_deref(), Some("Pulling"));
    assert!(matches!(
        stream.next().await.unwrap(),
        Err(Error::Decode {
            operation: "image pull",
            ..
        })
    ));
}

#[tokio::test]
async fn pull_progress_of_the_wrong_shape_is_a_decoding_error() {
    let daemon = FakeDaemon::builder()
        .route(
            "POST",
            "/docker/images/create",
            Reply::ndjson(&[json!({ "status": 42 })]),
        )
        .start();
    let client = connect(&daemon).await;

    let error = client.images().pull("sbx/shell").await.unwrap_err();
    assert!(matches!(
        error,
        Error::Decode {
            operation: "image pull",
            ..
        }
    ));
}
