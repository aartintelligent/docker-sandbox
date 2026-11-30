//! File transfers between the host and a sandbox.
//!
//! The daemon exchanges tar archives (`PUT` and `GET /sandbox/{name}/files`):
//! it extracts an upload into an existing directory, as root, and answers a
//! download with an archive whose entries are named after the last component
//! of the requested path, as `docker cp` does. Directories go as streams: the
//! archive of a host directory is written while it is sent, chunked as the
//! CLI sends it (`cp-to-a` of the audit), and a downloaded archive is
//! extracted as it arrives, so that a transfer holds a few chunks in memory
//! whatever its size. The contents of a host directory go without the
//! directory itself, its entries at the root of the archive, less those the
//! patterns of [`UploadOptions`] leave out (`exclude.rs`). Single files and the archives given or returned as
//! `Bytes` stay in memory. Host file access runs on the blocking thread pool.

use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use futures_core::Stream;

use super::Sandbox;
use super::exclude::{Pattern, UploadOptions};
use crate::error::{Error, Result};
use crate::transport::{BodyChunks, ChunkReader, ChunkStream, Request, TAR, joined, written};

/// Mode of the files written by [`Sandbox::write_file`].
const DEFAULT_FILE_MODE: u32 = 0o644;

/// Operation of the file downloads, named in their errors.
const DOWNLOAD: &str = "file download";

/// A tar archive read from a sandbox chunk by chunk, returned by
/// [`Sandbox::download_archive_stream`].
///
/// Implements [`Stream`]; the inherent [`ArchiveStream::next`] serves callers
/// that use no stream combinator library. A chunk may be empty. Dropping the
/// stream closes the connection.
pub struct ArchiveStream {
    /// The response body.
    chunks: BodyChunks,
}

impl Sandbox {
    /// Extracts a tar archive into the existing directory `dir` of the sandbox
    /// (`PUT /sandbox/{name}/files?path=…`). Files are created as root.
    ///
    /// # Errors
    ///
    /// Fails with a conflict [`Error::Api`] if the sandbox is stopped. A
    /// directory that does not exist, or an archive that cannot be
    /// extracted, is answered with a server error (500, `tar extract
    /// failed`).
    pub async fn upload_archive(&self, dir: &str, archive: impl Into<Bytes>) -> Result<()> {
        let request = Request::put("file upload", self.path("files"))
            .query("path", dir)
            .body(archive.into(), TAR)
            .long_running();
        self.transport().unit(request).await
    }

    /// Extracts a tar archive into the existing directory `dir` of the
    /// sandbox, sending it chunk by chunk as `archive` yields it, for a
    /// program that writes its archive while it is sent. Files are created as
    /// root.
    ///
    /// An error of `archive` cuts the request, so that the daemon never takes
    /// the chunks sent before it for the whole archive; the entries already
    /// extracted may stay in the sandbox.
    ///
    /// # Errors
    ///
    /// As [`Sandbox::upload_archive`], and with [`Error::Http`] when
    /// `archive` fails, its error as the source.
    pub async fn upload_archive_stream<S>(&self, dir: &str, archive: S) -> Result<()>
    where
        S: Stream<Item = io::Result<Bytes>> + Send + 'static,
    {
        self.upload_chunks(dir, Box::pin(archive)).await
    }

    /// Sends the chunks `archive` to be extracted into `dir`.
    async fn upload_chunks(&self, dir: &str, archive: ChunkStream) -> Result<()> {
        let request = Request::put("file upload", self.path("files"))
            .query("path", dir)
            .stream(archive, TAR)
            .long_running();
        self.transport().unit(request).await
    }

    /// Reads `path` of the sandbox as a tar archive
    /// (`GET /sandbox/{name}/files?path=…`). The entries are named after the
    /// last component of `path`.
    ///
    /// # Errors
    ///
    /// Fails with a conflict [`Error::Api`] if the sandbox is stopped, and
    /// with a not-found one if the path does not exist.
    pub async fn download_archive(&self, path: &str) -> Result<Bytes> {
        self.transport().bytes(self.download_request(path)).await
    }

    /// Reads `path` of the sandbox as a tar archive, chunk by chunk as the
    /// daemon sends it (`GET /sandbox/{name}/files?path=…`). The entries are
    /// named after the last component of `path`. The long-operation timeout
    /// of the client covers the head of the answer; the archive is then read
    /// for as long as it lasts.
    ///
    /// # Errors
    ///
    /// As [`Sandbox::download_archive`]; a connection that breaks while the
    /// archive is read is an [`Error::Http`] of the stream.
    pub async fn download_archive_stream(&self, path: &str) -> Result<ArchiveStream> {
        let body = self.transport().stream(self.download_request(path)).await?;
        Ok(ArchiveStream {
            chunks: BodyChunks::new(DOWNLOAD, body),
        })
    }

    /// The request reading `path` as a tar archive.
    fn download_request(&self, path: &str) -> Request {
        Request::get(DOWNLOAD, self.path("files"))
            .query("path", path)
            .accept(TAR)
            .long_running()
    }

    /// Writes `contents` to the file at the absolute `path` of the sandbox,
    /// with mode `0644`. The parent directory must exist; an existing file is
    /// replaced.
    ///
    /// ```no_run
    /// # async fn run(sandbox: docker_sandbox::sandbox::Sandbox) -> docker_sandbox::Result<()> {
    /// sandbox.write_file("/home/agent/.config/app.toml", "debug = true\n").await?;
    /// let contents = sandbox.read_file("/home/agent/.config/app.toml").await?;
    /// assert_eq!(&contents[..], b"debug = true\n");
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidRequest`] if `path` is not an absolute file
    /// path, and as [`Sandbox::upload_archive`] otherwise: a conflict if the
    /// sandbox is stopped, a server error if the directory does not exist.
    pub async fn write_file(&self, path: &str, contents: impl Into<Bytes>) -> Result<()> {
        self.write_file_with_mode(path, contents, DEFAULT_FILE_MODE)
            .await
    }

    /// Writes `contents` to the file at the absolute `path` of the sandbox,
    /// with the Unix permissions `mode` (for instance `0o755` for a script).
    ///
    /// # Errors
    ///
    /// See [`Sandbox::write_file`].
    pub async fn write_file_with_mode(
        &self,
        path: &str,
        contents: impl Into<Bytes>,
        mode: u32,
    ) -> Result<()> {
        let (dir, name) = split_file_path(path)?;
        let archive = single_file_archive(name, &contents.into(), mode)?;
        self.upload_archive(dir, archive).await
    }

    /// Reads the regular file at `path` of the sandbox.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::Archive`] if `path` is not a regular file, and as
    /// [`Sandbox::download_archive`] otherwise.
    pub async fn read_file(&self, path: &str) -> Result<Bytes> {
        let archive = self.download_archive(path).await?;
        root_file(&archive)?.ok_or_else(|| Error::Archive {
            operation: DOWNLOAD,
            message: format!("{path} is not a regular file"),
        })
    }

    /// Copies the host directory `host_dir` into the existing directory `dir`
    /// of the sandbox: `upload_dir("./src", "/work")` creates `/work/src`.
    /// Symbolic links are copied as links. The archive is written while it
    /// is sent, a few chunks at a time.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::File`] if `host_dir` cannot be read, and with the
    /// daemon error if the sandbox is not running or `dir` does not exist. A
    /// file that cannot be read halfway cuts the upload; the entries already
    /// extracted may stay in the sandbox.
    pub async fn upload_dir(&self, host_dir: impl AsRef<Path>, dir: &str) -> Result<()> {
        let host_dir = host_dir.as_ref().to_owned();
        let root = host_dir.clone();
        let (canonical, name) = blocking(move || archive_root(&root)).await?;
        let (archive, task) = written(move |writer| {
            let mut builder = tar::Builder::new(writer);
            builder.follow_symlinks(false);
            builder.append_dir_all(name, &canonical)?;
            builder.into_inner().map(drop)
        });
        let sent = self.upload_chunks(dir, archive).await;
        // A host file that cannot be read cut the request: its error says
        // more than the cut connection.
        joined(task, &host_dir).await?;
        sent
    }

    /// Copies the contents of the host directory `host_dir` into the
    /// existing directory `dir` of the sandbox, without the directory itself,
    /// less the entries `options` leave out:
    /// `upload_dir_contents("./repo", "/work", &options)` turns
    /// `./repo/src/main.rs` into `/work/src/main.rs`. A directory left out
    /// takes everything under it; nothing else is left out, `.git` included.
    /// Symbolic links are copied as links, the entries of a directory in the
    /// order of their names. The archive is written while it is sent, a few
    /// chunks at a time, and holds no entry for `dir` itself, whose owner and
    /// mode stay as they are.
    ///
    /// ```no_run
    /// # async fn run(sandbox: docker_sandbox::sandbox::Sandbox) -> docker_sandbox::Result<()> {
    /// use docker_sandbox::sandbox::UploadOptions;
    ///
    /// let options = UploadOptions::default().with_exclude(["node_modules", "target", "**/__pycache__"]);
    /// sandbox.upload_dir_contents("./repo", "/work", &options).await?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// Fails with [`Error::InvalidRequest`] if a pattern of `options` cannot
    /// be read or `host_dir` is not a directory, before anything is sent,
    /// then as [`Sandbox::upload_dir`].
    pub async fn upload_dir_contents(
        &self,
        host_dir: impl AsRef<Path>,
        dir: &str,
        options: &UploadOptions,
    ) -> Result<()> {
        let patterns = options.patterns()?;
        let host_dir = host_dir.as_ref().to_owned();
        let root = host_dir.clone();
        let canonical = blocking(move || contents_root(&root)).await?;
        let (archive, task) = written(move |writer| {
            let mut builder = tar::Builder::new(writer);
            builder.follow_symlinks(false);
            append_contents(&mut builder, &canonical, &mut PathBuf::new(), &patterns)?;
            builder.into_inner().map(drop)
        });
        let sent = self.upload_chunks(dir, archive).await;
        // A host file that cannot be read cut the request: its error says
        // more than the cut connection.
        joined(task, &host_dir).await?;
        sent
    }

    /// Copies the directory or file at `path` of the sandbox into the host
    /// directory `host_dir`, created when missing:
    /// `download_dir("/work/out", "./results")` creates `./results/out`.
    ///
    /// Entries that would land outside `host_dir` are skipped. The archive
    /// is extracted as it arrives, a few chunks at a time.
    ///
    /// # Errors
    ///
    /// Fails with [`Error::File`] if `host_dir` cannot be written, with the
    /// daemon error if the sandbox is not running or the path does not exist,
    /// and with the [`Error::Http`] of the stream if the connection breaks; the
    /// entries already extracted then stay in `host_dir`.
    pub async fn download_dir(&self, path: &str, host_dir: impl AsRef<Path>) -> Result<()> {
        let mut archive = self.download_archive_stream(path).await?;
        let host_dir = host_dir.as_ref().to_owned();
        let (sender, reader) = ChunkReader::channel();
        let target = host_dir.clone();
        let task = tokio::task::spawn_blocking(move || unpack(reader, &target));
        let mut broken = None;
        while let Some(chunk) = archive.next().await {
            let chunk = match chunk {
                Ok(chunk) => Ok(chunk),
                Err(error) => {
                    broken = Some(error);
                    Err(io::Error::other("the archive was cut"))
                }
            };
            let last = chunk.is_err();
            // A refused chunk means the extraction failed: its error says why.
            if sender.send(chunk).await.is_err() || last {
                break;
            }
        }
        drop(sender);
        let unpacked = joined(task, &host_dir).await;
        broken.map_or(unpacked, Err)
    }
}

impl ArchiveStream {
    /// Waits for the next chunk of the archive. Returns `None` once the
    /// archive has ended.
    pub async fn next(&mut self) -> Option<Result<Bytes>> {
        std::future::poll_fn(|cx| Pin::new(&mut *self).poll_next(cx)).await
    }
}

impl Stream for ArchiveStream {
    type Item = Result<Bytes>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        Pin::new(&mut self.get_mut().chunks).poll_next(cx)
    }
}

impl fmt::Debug for ArchiveStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ArchiveStream")
            .field("operation", &self.chunks.operation)
            .finish_non_exhaustive()
    }
}

/// Splits an absolute file path into its directory and file name.
fn split_file_path(path: &str) -> Result<(&str, &str)> {
    let invalid = || Error::InvalidRequest(format!("{path:?} is not an absolute file path"));
    if !path.starts_with('/') || path.ends_with('/') {
        return Err(invalid());
    }
    let (dir, name) = path.rsplit_once('/').ok_or_else(invalid)?;
    if name.is_empty() || name == "." || name == ".." {
        return Err(invalid());
    }
    Ok((if dir.is_empty() { "/" } else { dir }, name))
}

/// A tar archive holding one regular file.
fn single_file_archive(name: &str, contents: &[u8], mode: u32) -> Result<Bytes> {
    let mut header = tar::Header::new_gnu();
    header.set_entry_type(tar::EntryType::Regular);
    header.set_size(contents.len() as u64);
    header.set_mode(mode);
    header.set_mtime(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs()),
    );
    let mut builder = tar::Builder::new(Vec::new());
    builder
        .append_data(&mut header, name, contents)
        .and_then(|()| builder.into_inner())
        .map(Bytes::from)
        .map_err(|e| Error::Archive {
            operation: "file upload",
            message: format!("cannot build the archive of {name}: {e}"),
        })
}

/// Contents of the root entry of `archive` when it is a regular file.
fn root_file(archive: &[u8]) -> Result<Option<Bytes>> {
    let unreadable = |e: io::Error| Error::Archive {
        operation: DOWNLOAD,
        message: format!("unreadable archive: {e}"),
    };
    let mut archive = tar::Archive::new(archive);
    let Some(entry) = archive.entries().map_err(unreadable)?.next() else {
        return Ok(None);
    };
    let mut entry = entry.map_err(unreadable)?;
    if !entry.header().entry_type().is_file() {
        return Ok(None);
    }
    let mut contents = Vec::new();
    entry.read_to_end(&mut contents).map_err(unreadable)?;
    Ok(Some(Bytes::from(contents)))
}

/// The real path of `host_dir` and the name its entries take in its
/// archive, its last component.
fn archive_root(host_dir: &Path) -> Result<(PathBuf, PathBuf)> {
    let canonical = host_dir.canonicalize().map_err(|source| Error::File {
        path: host_dir.to_owned(),
        source,
    })?;
    let name = canonical.file_name().map(PathBuf::from).ok_or_else(|| {
        Error::InvalidRequest(format!("{} has no directory name", host_dir.display()))
    })?;
    Ok((canonical, name))
}

/// The real path of `host_dir`, whose contents are uploaded.
fn contents_root(host_dir: &Path) -> Result<PathBuf> {
    let canonical = host_dir.canonicalize().map_err(|source| Error::File {
        path: host_dir.to_owned(),
        source,
    })?;
    if !canonical.is_dir() {
        return Err(Error::InvalidRequest(format!(
            "{} is not a directory, whose contents an upload takes",
            host_dir.display()
        )));
    }
    Ok(canonical)
}

/// Appends to `builder` the entries of the directory `root`/`relative`,
/// under their path relative to `root`, in the order of their names, less
/// those `patterns` match, and the contents of each directory kept. A name
/// that is not UTF-8 is matched in its lossy form and archived as it is.
fn append_contents<W: io::Write>(
    builder: &mut tar::Builder<W>,
    root: &Path,
    relative: &mut PathBuf,
    patterns: &[Pattern],
) -> io::Result<()> {
    let mut entries = std::fs::read_dir(root.join(&*relative))?.collect::<io::Result<Vec<_>>>()?;
    entries.sort_by_key(std::fs::DirEntry::file_name);
    for entry in entries {
        relative.push(entry.file_name());
        let names: Vec<String> = relative
            .iter()
            .map(|name| name.to_string_lossy().into_owned())
            .collect();
        let components: Vec<&str> = names.iter().map(String::as_str).collect();
        if !patterns.iter().any(|pattern| pattern.matches(&components)) {
            builder.append_path_with_name(entry.path(), &*relative)?;
            if entry.file_type()?.is_dir() {
                append_contents(builder, root, relative, patterns)?;
            }
        }
        relative.pop();
    }
    Ok(())
}

/// Extracts the archive `archive` reads into `host_dir`, created when
/// missing.
fn unpack(archive: impl Read, host_dir: &Path) -> io::Result<()> {
    std::fs::create_dir_all(host_dir)?;
    tar::Archive::new(archive).unpack(host_dir)
}

/// Runs blocking host file access on the blocking thread pool.
async fn blocking<T, F>(work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| Error::File {
            path: PathBuf::new(),
            source: io::Error::other(e),
        })?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_paths_must_be_absolute_and_name_a_file() {
        assert_eq!(
            split_file_path("/etc/app.toml").unwrap(),
            ("/etc", "app.toml")
        );
        assert_eq!(split_file_path("/app.toml").unwrap(), ("/", "app.toml"));
        for invalid in ["app.toml", "/etc/", "/etc/..", "/", ""] {
            assert!(
                matches!(split_file_path(invalid), Err(Error::InvalidRequest(_))),
                "{invalid:?}"
            );
        }
    }

    #[test]
    fn single_files_round_trip_through_an_archive() {
        let archive = single_file_archive("run.sh", b"echo ok\n", 0o755).unwrap();
        let mut entries = tar::Archive::new(&archive[..]);
        let entry = entries.entries().unwrap().next().unwrap().unwrap();
        assert_eq!(entry.path().unwrap(), Path::new("run.sh"));
        assert_eq!(entry.header().mode().unwrap(), 0o755);
        assert_eq!(
            root_file(&archive).unwrap().as_deref(),
            Some(&b"echo ok\n"[..])
        );
    }

    #[test]
    fn directories_are_archived_under_their_name_and_unpacked() {
        let source = tempfile::tempdir().unwrap();
        let tree = source.path().join("src");
        std::fs::create_dir_all(tree.join("nested")).unwrap();
        std::fs::write(tree.join("nested/a.txt"), "a").unwrap();

        let (canonical, name) = archive_root(&tree.join("nested/..")).unwrap();
        assert_eq!(name, Path::new("src"));
        let mut builder = tar::Builder::new(Vec::new());
        builder.append_dir_all(&name, &canonical).unwrap();
        let archive = builder.into_inner().unwrap();
        let target = tempfile::tempdir().unwrap();
        unpack(&archive[..], &target.path().join("out")).unwrap();
        assert_eq!(
            std::fs::read_to_string(target.path().join("out/src/nested/a.txt")).unwrap(),
            "a"
        );
        assert!(
            root_file(&archive).unwrap().is_none(),
            "a directory is not a file"
        );
    }

    #[test]
    fn names_a_tar_header_cannot_hold_are_archive_errors() {
        assert!(matches!(
            single_file_archive("a\0b", b"", 0o644),
            Err(Error::Archive {
                operation: "file upload",
                ..
            })
        ));
    }

    #[test]
    fn empty_and_corrupt_archives_hold_no_file() {
        assert!(root_file(&[]).unwrap().is_none(), "no entry");
        assert!(matches!(
            root_file(&[0xff; 512]),
            Err(Error::Archive {
                operation: "file download",
                ..
            })
        ));
    }

    #[test]
    fn the_root_directory_has_no_name_to_archive_under() {
        assert!(matches!(
            archive_root(Path::new("/")),
            Err(Error::InvalidRequest(_))
        ));
        assert!(matches!(
            archive_root(Path::new("/nonexistent/docker-sandbox")),
            Err(Error::File { .. })
        ));
    }

    #[test]
    fn unpacking_below_a_file_fails() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file");
        std::fs::write(&file, "").unwrap();
        let archive = single_file_archive("a.txt", b"a", 0o644).unwrap();
        assert!(unpack(&archive[..], &file.join("out")).is_err());
    }

    #[tokio::test]
    async fn a_panic_in_blocking_work_is_reported_as_an_error() {
        let result: Result<()> = blocking(|| panic!("tar panicked")).await;
        assert!(matches!(result, Err(Error::File { .. })));
    }
}
