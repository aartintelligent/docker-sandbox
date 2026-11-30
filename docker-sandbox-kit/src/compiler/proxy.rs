//! A capturing HTTP proxy between the `sbx` CLI and `sandboxd`.
//!
//! The proxy listens on its own Unix socket and forwards every request to the
//! daemon socket unchanged, streaming bodies in both directions. Bodies of the
//! requests matching the capture rules are buffered and recorded before being
//! forwarded. Connection upgrades are not supported (sandbox creation does not
//! use them).
//!
//! The creation is carried to its end even when the CLI goes away, killed by
//! the timeout of the compiler: cut short, the daemon would give it up and keep
//! the network rules of its kits under the name of the throw-away sandbox,
//! which no sandbox takes again (`audit/assets/notes.md`, "Creation"). A task
//! of its own reads the answer of the daemon to its end, and
//! [`CaptureProxy::finish`] waits for it, so that the sandbox it made can be
//! removed.

use std::convert::Infallible;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use bytes::Bytes;
use docker_sandbox::Background;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::{Body, Frame, Incoming};
use hyper::service::service_fn;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{mpsc, oneshot};

/// Requests carried to their end once the CLI goes away: `(method, exact
/// path)`. The creation only: a session, whose stream never ends, would never
/// let the proxy finish.
const CARRIED: &[(&str, &str)] = &[("POST", "/sandbox")];

type ProxyBody = BoxBody<Bytes, hyper::Error>;
type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// A request body recorded by the proxy.
#[derive(Debug, Clone)]
pub(crate) struct CapturedRequest {
    pub(crate) path: String,
    pub(crate) body: Bytes,
}

/// Requests to capture: `(method, exact path)`.
pub(crate) type CaptureRules = &'static [(&'static str, &'static str)];

/// A running proxy. Stops accepting connections when finished or dropped;
/// connections already accepted are served to their end.
#[derive(Debug)]
pub(crate) struct CaptureProxy {
    socket: PathBuf,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    /// Ends the accept loop when dropped, with the proxy.
    _stop: oneshot::Sender<()>,
    /// The creations carried to their end, which [`CaptureProxy::finish`]
    /// waits for.
    relays: Background,
}

#[derive(Debug)]
struct Shared {
    upstream: PathBuf,
    rules: CaptureRules,
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    /// The tasks that carry the creations to their end.
    relays: Background,
}

/// The body of an answer relayed by a task of its own, frame after frame:
/// dropped, it leaves the task reading the rest from the daemon.
struct Relayed {
    /// The frames the task reads, then `None` once the daemon ends the body.
    frames: mpsc::UnboundedReceiver<Result<Frame<Bytes>, hyper::Error>>,
}

impl CaptureProxy {
    /// Starts listening on `listen`, forwarding to the daemon socket `upstream`.
    pub(crate) fn start(
        listen: PathBuf,
        upstream: PathBuf,
        rules: CaptureRules,
    ) -> std::io::Result<Self> {
        let _ = std::fs::remove_file(&listen);
        let listener = UnixListener::bind(&listen)?;
        std::fs::set_permissions(&listen, std::fs::Permissions::from_mode(0o600))?;

        let captured = Arc::new(Mutex::new(Vec::new()));
        let relays = Background::new();
        let shared = Arc::new(Shared {
            upstream,
            rules,
            captured: Arc::clone(&captured),
            relays: relays.clone(),
        });
        let (stop, mut stopped) = oneshot::channel::<()>();
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    accepted = listener.accept() => {
                        // A listener that fails stops accepting for good.
                        let Ok((stream, _)) = accepted else { break };
                        tokio::spawn(serve(stream, Arc::clone(&shared)));
                    }
                    _ = &mut stopped => break,
                }
            }
        });
        Ok(Self {
            socket: listen,
            captured,
            _stop: stop,
            relays,
        })
    }

    /// Path of the socket clients should connect to.
    pub(crate) fn socket(&self) -> &std::path::Path {
        &self.socket
    }

    /// Stops the proxy, waits for the creations it carries to end, and
    /// returns the captured requests, in arrival order.
    pub(crate) async fn finish(self) -> Vec<CapturedRequest> {
        let Self {
            socket,
            captured,
            _stop: stop,
            relays,
        } = self;
        drop(stop);
        let _ = std::fs::remove_file(&socket);
        relays.wait().await;
        std::mem::take(
            &mut *captured
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }
}

/// Serves one connection of the CLI, request after request.
async fn serve(stream: UnixStream, shared: Arc<Shared>) {
    let service = service_fn(move |request| forward(request, Arc::clone(&shared)));
    if let Err(error) = hyper::server::conn::http1::Builder::new()
        .serve_connection(TokioIo::new(stream), service)
        .await
    {
        tracing::trace!(%error, "capture proxy connection ended with an error");
    }
}

/// Forwards one request to the daemon, answering `502` when it cannot be
/// reached.
async fn forward(
    request: Request<Incoming>,
    shared: Arc<Shared>,
) -> Result<Response<ProxyBody>, Infallible> {
    match try_forward(request, &shared).await {
        Ok(response) => Ok(response),
        Err(error) => {
            tracing::warn!(%error, "capture proxy could not reach sandboxd");
            let body = Full::new(Bytes::from(format!(
                "{{\"message\":\"capture proxy: {error}\"}}"
            )))
            .map_err(|never| match never {})
            .boxed();
            let mut response = Response::new(body);
            *response.status_mut() = StatusCode::BAD_GATEWAY;
            Ok(response)
        }
    }
}

/// Forwards one request to the daemon, keeping a copy of it when a capture
/// rule matches.
async fn try_forward(
    request: Request<Incoming>,
    shared: &Shared,
) -> Result<Response<ProxyBody>, BoxError> {
    let (parts, body) = request.into_parts();
    let capture = shared
        .rules
        .iter()
        .any(|(method, path)| parts.method.as_str() == *method && parts.uri.path() == *path);

    let body: ProxyBody = if capture {
        let bytes = body.collect().await?.to_bytes();
        shared
            .captured
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(CapturedRequest {
                path: parts.uri.path().to_owned(),
                body: bytes.clone(),
            });
        Full::new(bytes).map_err(|never| match never {}).boxed()
    } else {
        body.boxed()
    };

    let carried = CARRIED
        .iter()
        .any(|(method, path)| parts.method.as_str() == *method && parts.uri.path() == *path);
    let stream = UnixStream::connect(&shared.upstream).await?;
    let (mut sender, connection) =
        hyper::client::conn::http1::handshake::<_, ProxyBody>(TokioIo::new(stream)).await?;
    // The driver hands its errors to the request or the response body
    // waiting on it, which report them; its own result adds nothing.
    tokio::spawn(connection);
    let request = Request::from_parts(parts, body);
    if !carried {
        let response = sender.send_request(request).await?;
        return Ok(response.map(BodyExt::boxed));
    }

    // The exchange runs in a task of its own, which the CLI going away does
    // not drop: it reads the answer of the daemon to its end.
    let (head, answered) = oneshot::channel();
    let (frames, received) = mpsc::unbounded_channel();
    shared.relays.spawn(async move {
        let response = match sender.send_request(request).await {
            Ok(response) => response,
            Err(error) => {
                let _ = head.send(Err(error));
                return;
            }
        };
        let (parts, mut body) = response.into_parts();
        let _ = head.send(Ok(parts));
        while let Some(frame) = body.frame().await {
            // Refused once the CLI is gone: the rest is read all the same.
            let _ = frames.send(frame);
        }
    });
    let parts = answered
        .await
        .map_err(|_| "the relay of the creation ended")??;
    Ok(Response::from_parts(
        parts,
        Relayed { frames: received }.boxed(),
    ))
}

impl Body for Relayed {
    type Data = Bytes;
    type Error = hyper::Error;

    /// The next frame the task read, or the end of the body.
    fn poll_frame(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, hyper::Error>>> {
        self.frames.poll_recv(context)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// Writes the raw HTTP request `raw` to the proxy listening on `socket`
    /// and returns everything it answers.
    async fn send(socket: &Path, raw: &[u8]) -> String {
        let mut stream = UnixStream::connect(socket).await.unwrap();
        stream.write_all(raw).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        answer
    }

    #[tokio::test]
    async fn an_unreachable_daemon_is_a_bad_gateway() {
        let dir = tempfile::tempdir().unwrap();
        let proxy = CaptureProxy::start(
            dir.path().join("proxy.sock"),
            dir.path().join("absent.sock"),
            &[("POST", "/sandbox")],
        )
        .unwrap();

        let answer = send(
            proxy.socket(),
            b"POST /sandbox HTTP/1.1\r\nhost: sandboxd\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
        )
        .await;
        assert!(answer.starts_with("HTTP/1.1 502"), "{answer}");
        assert!(answer.contains("capture proxy"), "{answer}");
        let captured = proxy.finish().await;
        assert_eq!(captured.len(), 1, "captured before being forwarded");
        assert_eq!(captured[0].body.as_ref(), b"{}");
    }

    #[tokio::test]
    async fn a_daemon_answering_nonsense_is_a_bad_gateway() {
        let dir = tempfile::tempdir().unwrap();
        let upstream = UnixListener::bind(dir.path().join("daemon.sock")).unwrap();
        let hang_up = tokio::spawn(async move {
            let (mut stream, _) = upstream.accept().await.unwrap();
            let mut head = [0_u8; 16];
            let _ = stream.read(&mut head).await;
            stream.write_all(b"NOT HTTP\r\n\r\n").await.unwrap();
        });
        let proxy = CaptureProxy::start(
            dir.path().join("proxy.sock"),
            dir.path().join("daemon.sock"),
            &[],
        )
        .unwrap();

        let answer = send(
            proxy.socket(),
            b"GET /daemon/health HTTP/1.1\r\nhost: sandboxd\r\nconnection: close\r\n\r\n",
        )
        .await;
        hang_up.await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 502"), "{answer}");
    }

    #[tokio::test]
    async fn a_creation_to_a_daemon_answering_nonsense_is_a_bad_gateway() {
        let dir = tempfile::tempdir().unwrap();
        let upstream = UnixListener::bind(dir.path().join("daemon.sock")).unwrap();
        let hang_up = tokio::spawn(async move {
            let (mut stream, _) = upstream.accept().await.unwrap();
            let mut head = [0_u8; 16];
            let _ = stream.read(&mut head).await;
            stream.write_all(b"NOT HTTP\r\n\r\n").await.unwrap();
        });
        let proxy = CaptureProxy::start(
            dir.path().join("proxy.sock"),
            dir.path().join("daemon.sock"),
            &[],
        )
        .unwrap();

        let answer = send(
            proxy.socket(),
            b"POST /sandbox HTTP/1.1\r\nhost: sandboxd\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}",
        )
        .await;
        hang_up.await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 502"), "{answer}");
        assert!(proxy.finish().await.is_empty());
    }

    #[tokio::test]
    async fn a_creation_goes_on_to_its_end_once_the_cli_hangs_up() {
        // The daemon answers at once, and sends the result of the creation
        // once the CLI is gone, as a CLI killed by the timeout leaves it.
        let dir = tempfile::tempdir().unwrap();
        let upstream = UnixListener::bind(dir.path().join("daemon.sock")).unwrap();
        let daemon = tokio::spawn(async move {
            let (mut stream, _) = upstream.accept().await.unwrap();
            let mut request = [0_u8; 512];
            let _ = stream.read(&mut request).await;
            stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\ncontent-type: application/x-ndjson\r\ntransfer-encoding: chunked\r\n\r\n\
                      11\r\n{\"progress\":\"a\"}\n\r\n",
                )
                .await
                .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            stream
                .write_all(b"d\r\n{\"result\":1}\n\r\n0\r\n\r\n")
                .await
                .unwrap();
            let mut rest = Vec::new();
            stream.read_to_end(&mut rest).await.unwrap();
        });
        let proxy = CaptureProxy::start(
            dir.path().join("proxy.sock"),
            dir.path().join("daemon.sock"),
            &[("POST", "/sandbox")],
        )
        .unwrap();

        let mut cli = UnixStream::connect(proxy.socket()).await.unwrap();
        cli.write_all(b"POST /sandbox HTTP/1.1\r\nhost: sandboxd\r\ncontent-length: 2\r\n\r\n{}")
            .await
            .unwrap();
        let mut head = [0_u8; 64];
        let read = cli.read(&mut head).await.unwrap();
        assert!(head[..read].starts_with(b"HTTP/1.1 200"));
        drop(cli);
        let hung_up = std::time::Instant::now();

        // The proxy reads the creation to its end before it finishes.
        let captured = proxy.finish().await;
        assert!(
            hung_up.elapsed() >= std::time::Duration::from_millis(250),
            "finished before the creation ended"
        );
        assert_eq!(captured.len(), 1);
        daemon.await.unwrap();
    }

    #[tokio::test]
    async fn malformed_requests_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let proxy = CaptureProxy::start(
            dir.path().join("proxy.sock"),
            dir.path().join("absent.sock"),
            &[],
        )
        .unwrap();

        let answer = send(proxy.socket(), b"NOT HTTP\r\n\r\n").await;
        assert!(answer.starts_with("HTTP/1.1 400"), "{answer}");
        assert!(proxy.finish().await.is_empty());
    }
}
