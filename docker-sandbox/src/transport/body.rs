//! Request and response bodies streamed rather than held in memory.
//!
//! A request body is bytes held in memory, sent with their length, or a
//! stream of chunks, sent as they come (`Transfer-Encoding: chunked`, which
//! the daemon takes for file uploads and image loads: the `cp-to-a` and
//! `template-load` captures of the audit). Archives are written and read by
//! blocking code (`tar`, files of the host): [`written`] runs a writer on the
//! blocking thread pool and streams what it writes, [`ChunkReader`] hands the
//! chunks of a response to a blocking reader, and [`BodyChunks`] reads a
//! response body chunk by chunk. A bounded channel between both sides keeps
//! the memory of a transfer to a few chunks, whatever its size.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use bytes::{Bytes, BytesMut};
use futures_core::Stream;
use http_body_util::Full;
use hyper::body::{Body as HttpBody, Frame, Incoming, SizeHint};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::error::{Error, Result};

/// Size of the chunks a [`ChunkWriter`] sends.
const CHUNK: usize = 64 << 10;

/// Chunks in flight between a writer or a reader and the connection.
const IN_FLIGHT: usize = 4;

/// A stream of chunks, the body of a streamed request.
pub(crate) type ChunkStream = Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send + 'static>>;

/// The body of a request.
pub(crate) enum Body {
    /// Bytes held in memory, sent with their length.
    Full(Bytes),
    /// Chunks sent as they come; an error cuts the request.
    Stream(ChunkStream),
}

/// The body of a request as the HTTP connection sends it.
pub(crate) enum Outgoing {
    /// Bytes held in memory.
    Full(Full<Bytes>),
    /// Chunks sent as they come.
    Stream(ChunkStream),
}

impl From<Body> for Outgoing {
    /// The body `body`, ready to be sent.
    fn from(body: Body) -> Self {
        match body {
            Body::Full(bytes) => Self::Full(Full::new(bytes)),
            Body::Stream(stream) => Self::Stream(stream),
        }
    }
}

impl HttpBody for Outgoing {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<io::Result<Frame<Bytes>>>> {
        match self.get_mut() {
            Self::Full(full) => Pin::new(full)
                .poll_frame(cx)
                .map(|frame| frame.map(|frame| frame.map_err(|never| match never {}))),
            Self::Stream(stream) => stream
                .as_mut()
                .poll_next(cx)
                .map(|chunk| chunk.map(|chunk| chunk.map(Frame::data))),
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Self::Full(full) => full.is_end_stream(),
            Self::Stream(_) => false,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Self::Full(full) => full.size_hint(),
            // An unknown size: the request is sent chunked.
            Self::Stream(_) => SizeHint::default(),
        }
    }
}

/// The receiving side of a channel of chunks, as a stream.
struct Received(mpsc::Receiver<io::Result<Bytes>>);

impl Stream for Received {
    type Item = io::Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().0.poll_recv(cx)
    }
}

/// A blocking writer whose bytes go to a request body in chunks of
/// [`CHUNK`] bytes; the last one goes when the writing ends.
pub(crate) struct ChunkWriter {
    /// Where the chunks go.
    sender: mpsc::Sender<io::Result<Bytes>>,
    /// Bytes written and not sent yet.
    buffer: BytesMut,
}

impl ChunkWriter {
    /// Sends the bytes written so far.
    fn send(&mut self) -> io::Result<()> {
        let chunk = self.buffer.split().freeze();
        self.sender.blocking_send(Ok(chunk)).map_err(|_| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                "the request ended before its body",
            )
        })
    }

    /// Sends what is left once the writing is done.
    fn finish(&mut self) -> io::Result<()> {
        if self.buffer.is_empty() {
            return Ok(());
        }
        self.send()
    }
}

impl io::Write for ChunkWriter {
    /// Takes what fits in the current chunk, and sends the chunk once full,
    /// so that a large write never makes a large chunk.
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        let taken = data.len().min(CHUNK - self.buffer.len());
        self.buffer.extend_from_slice(&data[..taken]);
        if self.buffer.len() == CHUNK {
            self.send()?;
        }
        Ok(taken)
    }

    /// Does nothing: chunks go once full, and the last one when the
    /// writing ends, so that a body is never sent byte by byte.
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Runs `write` on the blocking thread pool and streams the bytes it writes,
/// a few chunks at a time, with the task that writes them.
///
/// A writing that fails cuts the stream with its error, so that the request
/// is cut rather than ended: the bytes already sent are never taken for the
/// whole body. The task then returns the error. A writing that fails because
/// the request stopped reading, the stream dropped, ends quietly: the answer
/// of the request says why.
pub(crate) fn written<F>(write: F) -> (ChunkStream, JoinHandle<io::Result<()>>)
where
    F: FnOnce(&mut ChunkWriter) -> io::Result<()> + Send + 'static,
{
    let (sender, receiver) = mpsc::channel(IN_FLIGHT);
    let task = tokio::task::spawn_blocking(move || {
        let mut writer = ChunkWriter {
            sender,
            buffer: BytesMut::new(),
        };
        match write(&mut writer).and_then(|()| writer.finish()) {
            Ok(()) => Ok(()),
            Err(_) if writer.sender.is_closed() => Ok(()),
            Err(error) => {
                let cut = io::Error::new(error.kind(), error.to_string());
                let _ = writer.sender.blocking_send(Err(cut));
                Err(error)
            }
        }
    });
    (Box::pin(Received(receiver)), task)
}

/// Waits for the task of [`written`], or of a blocking reader, and turns
/// its failure into an [`Error::File`] of `path`.
pub(crate) async fn joined<T>(
    task: JoinHandle<io::Result<T>>,
    path: &std::path::Path,
) -> Result<T> {
    task.await
        .unwrap_or_else(|panicked| Err(io::Error::other(panicked)))
        .map_err(|source| Error::File {
            path: path.to_owned(),
            source,
        })
}

/// A blocking reader of the chunks an asynchronous task hands it through
/// the sender of [`ChunkReader::channel`]. An error handed in fails the
/// read; the end of the sender ends the data.
pub(crate) struct ChunkReader {
    /// Where the chunks come from.
    receiver: mpsc::Receiver<io::Result<Bytes>>,
    /// What is left of the current chunk.
    chunk: Bytes,
}

impl ChunkReader {
    /// A reader, and the sender of its chunks.
    pub(crate) fn channel() -> (mpsc::Sender<io::Result<Bytes>>, Self) {
        let (sender, receiver) = mpsc::channel(IN_FLIGHT);
        let reader = Self {
            receiver,
            chunk: Bytes::new(),
        };
        (sender, reader)
    }
}

impl io::Read for ChunkReader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        while self.chunk.is_empty() {
            match self.receiver.blocking_recv() {
                Some(Ok(chunk)) => self.chunk = chunk,
                Some(Err(error)) => return Err(error),
                None => return Ok(0),
            }
        }
        let read = buffer.len().min(self.chunk.len());
        buffer[..read].copy_from_slice(&self.chunk.split_to(read));
        Ok(read)
    }
}

/// A response body read chunk by chunk.
pub(crate) struct BodyChunks {
    /// Operation the body answers, used in errors.
    pub(crate) operation: &'static str,
    /// Response body.
    body: Incoming,
}

impl BodyChunks {
    /// Reads `body`, the answer of `operation`.
    pub(crate) fn new(operation: &'static str, body: Incoming) -> Self {
        Self { operation, body }
    }
}

impl Stream for BodyChunks {
    type Item = Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        let item = match ready!(Pin::new(&mut this.body).poll_frame(cx)) {
            // A trailers frame holds no data: it reads as an empty chunk.
            Some(Ok(frame)) => Some(Ok(frame.into_data().unwrap_or_default())),
            Some(Err(source)) => Some(Err(Error::Http {
                operation: this.operation,
                source,
            })),
            None => None,
        };
        Poll::Ready(item)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};

    use super::*;

    /// The chunks of `stream`, until its end or its first error.
    async fn drain(mut stream: ChunkStream) -> (Vec<Bytes>, Option<io::Error>) {
        let mut chunks = Vec::new();
        while let Some(chunk) = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)).await {
            match chunk {
                Ok(chunk) => chunks.push(chunk),
                Err(error) => return (chunks, Some(error)),
            }
        }
        (chunks, None)
    }

    #[tokio::test]
    async fn writers_send_full_chunks_then_the_rest() {
        let data = vec![5_u8; CHUNK * 2 + 10];
        let written_data = data.clone();
        let (stream, task) = written(move |writer| {
            writer.write_all(&written_data)?;
            writer.flush()
        });
        let (chunks, error) = drain(stream).await;
        assert!(error.is_none());
        assert_eq!(
            chunks.iter().map(Bytes::len).collect::<Vec<_>>(),
            [CHUNK, CHUNK, 10]
        );
        assert_eq!(chunks.concat(), data);
        task.await.unwrap().unwrap();

        // Nothing written: no chunk at all.
        let (stream, task) = written(|_| Ok(()));
        assert!(drain(stream).await.0.is_empty());
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_failed_writing_cuts_the_stream_and_an_abandoned_one_ends_quietly() {
        let (stream, task) = written(|writer| {
            writer.write_all(b"half")?;
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "unreadable",
            ))
        });
        let (chunks, error) = drain(stream).await;
        assert!(chunks.is_empty(), "the bytes written are not sent alone");
        assert_eq!(error.unwrap().kind(), io::ErrorKind::PermissionDenied);
        let failed = joined(task, std::path::Path::new("/srv/project"))
            .await
            .unwrap_err();
        assert!(
            matches!(failed, Error::File { ref path, .. } if path.as_os_str() == "/srv/project"),
            "{failed}"
        );

        // The request stopped reading: the writer fails, the task does not.
        let (stream, task) = written(|writer| writer.write_all(&vec![0_u8; CHUNK * 8]));
        drop(stream);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn a_panicking_task_is_a_file_error() {
        let task = tokio::task::spawn_blocking(|| -> io::Result<()> { panic!("tar panicked") });
        let error = joined(task, std::path::Path::new("/srv"))
            .await
            .unwrap_err();
        assert!(matches!(error, Error::File { .. }), "{error}");
    }

    #[tokio::test]
    async fn readers_read_the_chunks_handed_to_them_then_their_end_or_error() {
        let (sender, mut reader) = ChunkReader::channel();
        let read = tokio::task::spawn_blocking(move || {
            let mut data = Vec::new();
            reader.read_to_end(&mut data).map(|_| data)
        });
        for chunk in [&b"ab"[..], b"", b"cde"] {
            sender.send(Ok(Bytes::from(chunk))).await.unwrap();
        }
        drop(sender);
        assert_eq!(read.await.unwrap().unwrap(), b"abcde");

        let (sender, mut reader) = ChunkReader::channel();
        let read = tokio::task::spawn_blocking(move || reader.read_to_end(&mut Vec::new()));
        sender.send(Ok(Bytes::from_static(b"a"))).await.unwrap();
        sender.send(Err(io::Error::other("cut"))).await.unwrap();
        assert_eq!(read.await.unwrap().unwrap_err().to_string(), "cut");
    }

    #[test]
    fn bodies_in_memory_have_a_length_and_streams_none() {
        let full = Outgoing::from(Body::Full(Bytes::from_static(b"abc")));
        assert_eq!(full.size_hint().exact(), Some(3));
        assert!(!full.is_end_stream());
        let empty = Outgoing::from(Body::Full(Bytes::new()));
        assert!(empty.is_end_stream());
        let (sender, receiver) = mpsc::channel(1);
        drop(sender);
        let stream = Outgoing::from(Body::Stream(Box::pin(Received(receiver))));
        assert_eq!(stream.size_hint().exact(), None);
        assert!(!stream.is_end_stream());
    }
}
