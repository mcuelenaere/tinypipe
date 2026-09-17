//! Shared file plumbing for the file-carrying features (clipboard file
//! copy/paste and drag-and-drop). A file is just a representation with a
//! `file_name`, so both features land their bytes through the same machinery
//! here and inherit the same safety rules.
//!
//! ## The threat model
//!
//! Every `file_name` and `size` on the wire is **peer-supplied and untrusted**.
//! A hostile or buggy peer must not be able to write outside the destination
//! directory, overwrite an existing file, fill the disk, or leave debris:
//!
//! - **Name** — [`sanitize_file_name`] fails closed. A name must be exactly one
//!   path component with no separators, no `..`, no drive/ADS colon, no control
//!   characters, and must not be a Windows reserved device name (checked on
//!   every host, so a received tree stays usable if it later lands on Windows).
//! - **Placement** — bytes go to a hidden temp file *in the destination
//!   directory* (same filesystem, so the finishing rename is atomic) and are
//!   moved into place only after the transfer completes and its length checks
//!   out. A reader never sees a partial file under the real name.
//! - **Overwrite** — the final name is claimed with `create_new`, which fails
//!   atomically if it is taken; collisions get a ` (2)`, ` (3)`, … suffix. An
//!   existing file is never clobbered.
//! - **Size** — the declared size is preflighted against the filesystem's free
//!   space (keeping [`FREE_SPACE_HEADROOM`] in reserve) and capped at
//!   [`MAX_FILE_BYTES`]; the writer then enforces that ceiling *incrementally*,
//!   so a peer that streams more than it declared fails mid-write instead of
//!   after filling the volume.
//! - **Debris** — [`FileHandle`]'s `Drop` unlinks the temp file unless the
//!   transfer committed, which covers error returns *and* an aborted task (a
//!   superseded offer, a cancelled drag, a disconnect). [`sweep_orphans`]
//!   clears anything a hard kill left behind.

use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::{Duration, SystemTime};

use thiserror::Error;
use tokio::io::AsyncWrite;
use tracing::{debug, trace, warn};

/// Longest accepted file name, in bytes. Deliberately below the usual 255-byte
/// filesystem limit so the temp prefix and a collision suffix still fit.
pub const MAX_FILE_NAME_BYTES: usize = 200;

/// Absolute ceiling on one received file. Free space is the real guard (see
/// [`FREE_SPACE_HEADROOM`]); this is a sanity bound far above any plausible
/// clipboard or drag payload, so a wildly bogus declared `size` is rejected
/// before we touch the filesystem at all.
pub const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024 * 1024;

/// Free space to leave unconsumed when preflighting a transfer, so filling the
/// destination volume can't be a side effect of accepting a file.
pub const FREE_SPACE_HEADROOM: u64 = 64 * 1024 * 1024;

/// Prefix for in-progress temp files: hidden (leading dot) and recognizable, so
/// [`sweep_orphans`] can identify our own debris and nothing else.
pub const TEMP_PREFIX: &str = ".tinypipe-part-";

/// How many ` (n)` variants to try before giving up on a colliding name.
const MAX_COLLISION_TRIES: u32 = 999;

/// Windows reserved device names. Rejected on every platform: a file called
/// `NUL` is at best unusable and at worst surprising once the received tree is
/// read on Windows.
const RESERVED_STEMS: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Distinguishes concurrent temp files for the same destination name.
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Error, Debug)]
pub enum FileError {
    #[error("unsafe file name {name:?}: {why}")]
    UnsafeName { name: String, why: &'static str },

    #[error("declared size {size} exceeds the per-file limit of {MAX_FILE_BYTES} bytes")]
    TooLarge { size: u64 },

    #[error("not enough free space in {dir}: need {need} bytes, {available} available")]
    NoSpace {
        dir: String,
        need: u64,
        available: u64,
    },

    #[error("no free name for {0:?} after {MAX_COLLISION_TRIES} attempts")]
    NameTaken(String),

    #[error("io: {0}")]
    Io(#[from] io::Error),
}

/// Validate a peer-supplied file name as a single safe path component.
///
/// Fails closed: anything not obviously a plain file name is rejected rather
/// than rewritten, so a name that *looks* wrong never silently becomes a
/// different (possibly existing) file. See the module docs for the rules.
pub fn sanitize_file_name(raw: &str) -> Result<String, FileError> {
    let bad = |why: &'static str| {
        Err(FileError::UnsafeName {
            name: raw.to_string(),
            why,
        })
    };

    if raw.is_empty() {
        return bad("empty");
    }
    if raw.len() > MAX_FILE_NAME_BYTES {
        return bad("longer than MAX_FILE_NAME_BYTES");
    }
    // NUL, newlines, and friends: never legitimate, and a classic way to make a
    // name read differently to a shell, a log, or a UI than to the filesystem.
    if raw.chars().any(char::is_control) {
        return bad("control character");
    }
    // Both separators regardless of host: the peer may run a different OS, and a
    // `\` that is an ordinary character here becomes a separator over there.
    if raw.contains('/') || raw.contains('\\') {
        return bad("path separator");
    }
    // Drive-relative paths (`C:file`) and NTFS alternate data streams
    // (`file:stream`).
    if raw.contains(':') {
        return bad("colon (drive or NTFS alternate data stream)");
    }
    if raw == "." || raw == ".." {
        return bad("dot component");
    }
    // Windows silently strips these, so `evil.txt.` would land as `evil.txt` —
    // a name we never validated as the destination.
    if raw.ends_with('.') || raw.ends_with(' ') {
        return bad("trailing dot or space");
    }
    // Would make our own in-progress files indistinguishable from a received
    // one, so `sweep_orphans` could delete a legitimately committed file.
    if raw.starts_with(TEMP_PREFIX) {
        return bad("reserved temp-file prefix");
    }
    let stem = raw.split('.').next().unwrap_or(raw).to_ascii_uppercase();
    if RESERVED_STEMS.contains(&stem.as_str()) {
        return bad("Windows reserved device name");
    }
    // Belt-and-braces: after the checks above, the OS's own parse of the name
    // must still yield exactly this one component.
    if Path::new(raw).file_name() != Some(raw.as_ref()) {
        return bad("not a single path component");
    }

    Ok(raw.to_string())
}

/// The `AsyncWrite` half of an inbound file: appends to the temp file and
/// enforces `cap` incrementally, so an over-long stream fails on the write that
/// would exceed it rather than after the whole payload has hit the disk. Same
/// contract as the in-memory sink in [`crate::stream`].
#[derive(Debug)]
pub struct FileWriter {
    file: tokio::fs::File,
    written: Arc<AtomicU64>,
    cap: u64,
}

impl AsyncWrite for FileWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        if me.written.load(Ordering::Relaxed) + buf.len() as u64 > me.cap {
            return Poll::Ready(Err(io::Error::other(
                "inbound file exceeds its declared size",
            )));
        }
        match Pin::new(&mut me.file).poll_write(cx, buf) {
            Poll::Ready(Ok(n)) => {
                me.written.fetch_add(n as u64, Ordering::Relaxed);
                Poll::Ready(Ok(n))
            }
            other => other,
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().file).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().file).poll_shutdown(cx)
    }
}

/// Finalizer for an inbound file. Owns the temp file until the transfer either
/// [`commit`](Self::commit)s it into place or the handle is dropped, which
/// unlinks it — so a failed, cancelled, or aborted transfer leaves nothing
/// behind and never publishes a partial file under the real name.
/// Where a received file ends up once it is complete.
#[derive(Debug)]
enum Destination {
    /// Claim a free name for the peer's `file_name` inside this directory —
    /// the peer named the file, so collisions get a suffix and nothing is
    /// overwritten.
    Claim { dir: PathBuf, name: String },
    /// Write exactly here. The path came from the *local* OS (a drag promise's
    /// destination), which already picked a free name, so we neither rename nor
    /// suffix — the receiving app is waiting for a file at this precise path.
    Exact(PathBuf),
}

impl Destination {
    /// Directory the temp file must live in, so the finishing move is a rename
    /// on one filesystem rather than a copy across two.
    fn dir(&self) -> &Path {
        match self {
            Self::Claim { dir, .. } => dir,
            Self::Exact(path) => path.parent().unwrap_or(Path::new(".")),
        }
    }
}

#[derive(Debug)]
pub struct FileHandle {
    temp: PathBuf,
    dest: Destination,
    written: Arc<AtomicU64>,
    committed: bool,
}

impl FileHandle {
    /// Bytes written to the temp file so far — the caller's completeness check
    /// against the representation's declared `size`.
    pub fn written(&self) -> u64 {
        self.written.load(Ordering::Relaxed)
    }

    /// The temp file's path, for diagnostics.
    pub fn temp_path(&self) -> &Path {
        &self.temp
    }

    /// Claim a free destination name and atomically move the finished temp file
    /// onto it. Returns the final path.
    ///
    /// The caller MUST drop the writer (and anything wrapping it) first: the
    /// rename needs the file closed on Windows.
    pub async fn commit(mut self) -> Result<PathBuf, FileError> {
        let dest = match &self.dest {
            Destination::Claim { .. } => self.claim_dest().await?,
            // The OS already chose (and reserved) this name.
            Destination::Exact(path) => path.clone(),
        };
        // Replaces the empty placeholder `claim_dest` just created (both
        // `std::fs::rename` and tokio's wrapper replace an existing file on
        // Unix and Windows alike).
        if let Err(e) = tokio::fs::rename(&self.temp, &dest).await {
            // Don't leave the placeholder squatting a name we failed to fill.
            let _ = tokio::fs::remove_file(&dest).await;
            return Err(e.into());
        }
        self.committed = true;
        debug!(path = %dest.display(), "inbound file committed");
        Ok(dest)
    }

    /// Reserve the final name by *creating* it, so a name that already exists
    /// (or that a concurrent transfer grabs at the same moment) can never be
    /// overwritten — `create_new` is atomic. Collisions fall through to
    /// ` (2)`, ` (3)`, ….
    async fn claim_dest(&self) -> Result<PathBuf, FileError> {
        let Destination::Claim { dir, name } = &self.dest else {
            unreachable!("claim_dest is only called for a Claim destination");
        };
        for attempt in 0..=MAX_COLLISION_TRIES {
            let candidate = dir.join(collision_name(name, attempt));
            match tokio::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&candidate)
                .await
            {
                Ok(_) => return Ok(candidate),
                // Taken by a file, a directory, or a racing transfer — try the
                // next variant.
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
        Err(FileError::NameTaken(match &self.dest {
            Destination::Claim { name, .. } => name.clone(),
            Destination::Exact(path) => path.display().to_string(),
        }))
    }
}

impl Drop for FileHandle {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        // Synchronous on purpose: `Drop` can't await, and this must also run
        // when the owning task is *aborted* (superseded offer, cancelled drag,
        // disconnect) — dropping the task's future drops this handle, which is
        // what makes partial transfers self-cleaning. One unlink is cheap
        // enough to do inline.
        match std::fs::remove_file(&self.temp) {
            Ok(()) => trace!(path = %self.temp.display(), "removed partial transfer"),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                warn!(path = %self.temp.display(), error = %e, "could not remove partial transfer")
            }
        }
    }
}

/// `name` for `attempt == 0`, then `stem (2).ext`, `stem (3).ext`, … — the
/// suffix goes before the extension so `report.pdf` becomes `report (2).pdf`.
fn collision_name(name: &str, attempt: u32) -> String {
    if attempt == 0 {
        return name.to_string();
    }
    let n = attempt + 1;
    // Split on the LAST dot so `archive.tar.gz` keeps `.gz` as the extension;
    // a leading dot (dotfile) is not an extension separator.
    match name.rfind('.').filter(|i| *i > 0) {
        Some(i) => format!("{} ({}){}", &name[..i], n, &name[i..]),
        None => format!("{name} ({n})"),
    }
}

/// Prepare to receive one file into `dir`.
///
/// Sanitizes the peer's name, rejects an implausible size, preflights free
/// space, and opens a hidden temp file inside `dir` (same filesystem as the
/// destination, so [`FileHandle::commit`]'s rename is atomic rather than a
/// cross-device copy). `cap` bounds what the writer will accept; pass the
/// declared size.
pub async fn create(
    dir: &Path,
    raw_name: &str,
    declared_size: u64,
) -> Result<(FileWriter, FileHandle), FileError> {
    let name = sanitize_file_name(raw_name)?;
    tokio::fs::create_dir_all(dir).await?;
    open_temp(
        Destination::Claim {
            dir: dir.to_path_buf(),
            name,
        },
        declared_size,
    )
    .await
}

/// Prepare to receive one file at an exact path.
///
/// For a destination the *local* OS chose — a drag promise hands us the URL the
/// receiving app expects the file at — rather than a peer-supplied name inside a
/// directory we picked. So there is no name to sanitize (nothing from the peer
/// reaches this path) and no collision suffixing (the app already resolved the
/// name and is waiting for that exact one). Everything else is identical: the
/// size ceiling, the free-space preflight, the temp file, and the atomic move.
pub async fn create_at(
    path: &Path,
    declared_size: u64,
) -> Result<(FileWriter, FileHandle), FileError> {
    let parent = path.parent().unwrap_or(Path::new("."));
    tokio::fs::create_dir_all(parent).await?;
    open_temp(Destination::Exact(path.to_path_buf()), declared_size).await
}

/// Shared tail of [`create`] / [`create_at`]: check the size, preflight space,
/// and open the hidden temp file next to where the bytes will land.
async fn open_temp(
    dest: Destination,
    declared_size: u64,
) -> Result<(FileWriter, FileHandle), FileError> {
    if declared_size > MAX_FILE_BYTES {
        return Err(FileError::TooLarge {
            size: declared_size,
        });
    }
    let dir = dest.dir().to_path_buf();
    preflight_space(&dir, declared_size)?;

    // Unique per process and per transfer, so two concurrent files with the
    // same destination name don't share a temp path.
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let temp = dir.join(format!("{TEMP_PREFIX}{}-{seq}", std::process::id()));
    let file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)
        .await?;

    let written = Arc::new(AtomicU64::new(0));
    trace!(temp = %temp.display(), ?dest, declared_size, "receiving file");
    Ok((
        FileWriter {
            file,
            written: written.clone(),
            cap: declared_size,
        },
        FileHandle {
            temp,
            dest,
            written,
            committed: false,
        },
    ))
}

/// Refuse the transfer if accepting it would eat into [`FREE_SPACE_HEADROOM`].
fn preflight_space(dir: &Path, need: u64) -> Result<(), FileError> {
    let available = fs4::available_space(dir)?;
    let required = need.saturating_add(FREE_SPACE_HEADROOM);
    if available < required {
        return Err(FileError::NoSpace {
            dir: dir.display().to_string(),
            need: required,
            available,
        });
    }
    Ok(())
}

/// Delete temp files in `dir` left over from a previous run — a hard kill (or a
/// panic in the runtime) skips [`FileHandle`]'s `Drop`, so debris is possible
/// even though the normal paths clean up after themselves.
///
/// Only files carrying [`TEMP_PREFIX`] and older than `min_age` are removed, so
/// a concurrently running transfer (this process's or another's) is left alone.
/// Returns how many files were deleted.
pub async fn sweep_orphans(dir: &Path, min_age: Duration) -> io::Result<usize> {
    let mut entries = match tokio::fs::read_dir(dir).await {
        Ok(e) => e,
        // Nothing to sweep in a directory that doesn't exist yet.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut removed = 0usize;
    while let Some(entry) = entries.next_entry().await? {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if !name.starts_with(TEMP_PREFIX) {
            continue;
        }
        let old_enough = match entry.metadata().await.and_then(|m| m.modified()) {
            Ok(modified) => SystemTime::now()
                .duration_since(modified)
                .map(|age| age >= min_age)
                // A timestamp in the future: leave it be.
                .unwrap_or(false),
            Err(_) => false,
        };
        if !old_enough {
            continue;
        }
        match tokio::fs::remove_file(entry.path()).await {
            Ok(()) => {
                debug!(path = %entry.path().display(), "swept orphaned partial transfer");
                removed += 1;
            }
            Err(e) => warn!(path = %entry.path().display(), error = %e, "could not sweep orphan"),
        }
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    /// A scratch directory under the system temp dir, removed on drop. (No
    /// `tempfile` dependency for a handful of tests.)
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir()
                .join(format!("tinypipe-test-{}-{tag}-{seq}", std::process::id()));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn sanitize_accepts_ordinary_names() {
        for name in [
            "report.pdf",
            "archive.tar.gz",
            ".bashrc",
            "no-extension",
            "Ünïcödé wîth spaces.txt",
            "file(1).txt",
        ] {
            assert!(
                sanitize_file_name(name).is_ok(),
                "{name:?} should be accepted"
            );
        }
    }

    #[test]
    fn sanitize_rejects_traversal_and_separators() {
        for name in [
            "..",
            ".",
            "../etc/passwd",
            "sub/dir.txt",
            "sub\\dir.txt",
            "/absolute.txt",
            "C:\\Windows\\evil.exe",
            "C:file.txt",
            "stream.txt:hidden",
        ] {
            let err = sanitize_file_name(name).unwrap_err();
            assert!(
                matches!(err, FileError::UnsafeName { .. }),
                "{name:?} should be rejected, got {err:?}"
            );
        }
    }

    #[test]
    fn sanitize_rejects_control_chars_reserved_and_oversize() {
        for name in [
            "evil\0.txt",
            "two\nlines.txt",
            "NUL",
            "nul.txt",
            "CON.log",
            "com1",
            "LPT9.txt",
            "trailing.",
            "trailing ",
            "",
        ] {
            assert!(
                sanitize_file_name(name).is_err(),
                "{name:?} should be rejected"
            );
        }
        let long = "a".repeat(MAX_FILE_NAME_BYTES + 1);
        assert!(sanitize_file_name(&long).is_err(), "over-long name");
        assert!(
            sanitize_file_name(&"a".repeat(MAX_FILE_NAME_BYTES)).is_ok(),
            "a name exactly at the limit is fine"
        );
    }

    /// Our own temp prefix is reserved — otherwise a committed file could look
    /// like debris to `sweep_orphans`.
    #[test]
    fn sanitize_rejects_our_temp_prefix() {
        assert!(sanitize_file_name(&format!("{TEMP_PREFIX}123-4")).is_err());
    }

    #[test]
    fn collision_names_insert_before_the_extension() {
        assert_eq!(collision_name("report.pdf", 0), "report.pdf");
        assert_eq!(collision_name("report.pdf", 1), "report (2).pdf");
        assert_eq!(collision_name("report.pdf", 8), "report (9).pdf");
        assert_eq!(collision_name("archive.tar.gz", 1), "archive.tar (2).gz");
        assert_eq!(collision_name("no-extension", 1), "no-extension (2)");
        // A dotfile's leading dot isn't an extension separator.
        assert_eq!(collision_name(".bashrc", 1), ".bashrc (2)");
    }

    #[tokio::test]
    async fn write_then_commit_lands_the_file() {
        let dir = TempDir::new("commit");
        let (mut w, h) = create(dir.path(), "hello.txt", 5).await.unwrap();
        w.write_all(b"hello").await.unwrap();
        w.shutdown().await.unwrap();
        assert_eq!(h.written(), 5);
        drop(w); // close before rename (Windows)

        let path = h.commit().await.unwrap();
        assert_eq!(path, dir.path().join("hello.txt"));
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"hello");
    }

    /// The temp file must be hidden and NOT under the destination name while
    /// the transfer is in flight — a reader should never see a partial file.
    #[tokio::test]
    async fn partial_file_is_not_visible_under_the_real_name() {
        let dir = TempDir::new("partial");
        let (mut w, h) = create(dir.path(), "big.bin", 100).await.unwrap();
        w.write_all(b"half").await.unwrap();
        assert!(!dir.path().join("big.bin").exists(), "no partial publish");
        assert!(h
            .temp_path()
            .file_name()
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with(TEMP_PREFIX));
    }

    /// Dropping the handle without committing (error, cancel, or an aborted
    /// task) must remove the temp file.
    #[tokio::test]
    async fn drop_without_commit_removes_the_temp_file() {
        let dir = TempDir::new("abort");
        let (mut w, h) = create(dir.path(), "gone.txt", 10).await.unwrap();
        w.write_all(b"partial").await.unwrap();
        let temp = h.temp_path().to_path_buf();
        assert!(temp.exists());
        drop(w);
        drop(h);
        assert!(!temp.exists(), "partial temp file must be unlinked");
        // And nothing landed under the destination name.
        assert!(!dir.path().join("gone.txt").exists());
    }

    /// An existing file is never overwritten; the new arrival gets a suffix.
    #[tokio::test]
    async fn commit_never_overwrites_an_existing_file() {
        let dir = TempDir::new("collide");
        tokio::fs::write(dir.path().join("dup.txt"), b"original")
            .await
            .unwrap();

        let (mut w, h) = create(dir.path(), "dup.txt", 3).await.unwrap();
        w.write_all(b"new").await.unwrap();
        drop(w);
        let path = h.commit().await.unwrap();

        assert_eq!(path, dir.path().join("dup (2).txt"));
        assert_eq!(
            tokio::fs::read(dir.path().join("dup.txt")).await.unwrap(),
            b"original",
            "the original must be untouched"
        );
        assert_eq!(tokio::fs::read(&path).await.unwrap(), b"new");
    }

    /// Two transfers of the same name both land, under distinct names.
    #[tokio::test]
    async fn concurrent_same_name_transfers_get_distinct_names() {
        let dir = TempDir::new("concurrent");
        let (mut w1, h1) = create(dir.path(), "same.txt", 1).await.unwrap();
        let (mut w2, h2) = create(dir.path(), "same.txt", 1).await.unwrap();
        assert_ne!(h1.temp_path(), h2.temp_path(), "temp paths must differ");
        w1.write_all(b"1").await.unwrap();
        w2.write_all(b"2").await.unwrap();
        drop(w1);
        drop(w2);
        let p1 = h1.commit().await.unwrap();
        let p2 = h2.commit().await.unwrap();
        assert_ne!(p1, p2);
        assert_eq!(p1, dir.path().join("same.txt"));
        assert_eq!(p2, dir.path().join("same (2).txt"));
    }

    /// Writing past the declared size fails on the offending write, not after
    /// the whole payload has landed.
    #[tokio::test]
    async fn writer_enforces_the_declared_size_incrementally() {
        let dir = TempDir::new("cap");
        let (mut w, h) = create(dir.path(), "capped.bin", 8).await.unwrap();
        w.write_all(b"12345678").await.unwrap();
        let err = w.write_all(b"9").await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Other);
        assert_eq!(h.written(), 8, "the over-cap write contributed nothing");
    }

    #[tokio::test]
    async fn create_rejects_unsafe_name_and_absurd_size() {
        let dir = TempDir::new("reject");
        assert!(matches!(
            create(dir.path(), "../escape.txt", 1).await.unwrap_err(),
            FileError::UnsafeName { .. }
        ));
        assert!(matches!(
            create(dir.path(), "huge.bin", MAX_FILE_BYTES + 1)
                .await
                .unwrap_err(),
            FileError::TooLarge { .. }
        ));
        // Neither attempt may leave anything behind.
        let mut entries = tokio::fs::read_dir(dir.path()).await.unwrap();
        assert!(entries.next_entry().await.unwrap().is_none(), "no debris");
    }

    /// The free-space guard is exercised directly: reaching it through
    /// [`create`] would need a volume with under `MAX_FILE_BYTES` free, since
    /// the per-file cap is checked first.
    #[test]
    fn preflight_rejects_a_size_beyond_free_space() {
        let dir = TempDir::new("space");
        let err = preflight_space(dir.path(), u64::MAX).unwrap_err();
        assert!(
            matches!(err, FileError::NoSpace { .. }),
            "expected NoSpace, got {err:?}"
        );
        // A zero-byte ask still has to clear the headroom, which any dev
        // machine or CI runner has.
        assert!(preflight_space(dir.path(), 0).is_ok());
    }

    #[tokio::test]
    async fn sweep_removes_only_aged_temp_files() {
        let dir = TempDir::new("sweep");
        let orphan = dir.path().join(format!("{TEMP_PREFIX}999-0"));
        tokio::fs::write(&orphan, b"debris").await.unwrap();
        let keeper = dir.path().join("real-file.txt");
        tokio::fs::write(&keeper, b"keep").await.unwrap();

        // A zero min_age sweeps the orphan but must not touch the real file.
        let removed = sweep_orphans(dir.path(), Duration::ZERO).await.unwrap();
        assert_eq!(removed, 1);
        assert!(!orphan.exists());
        assert!(keeper.exists(), "non-temp files are never swept");

        // A long min_age leaves fresh temp files (a live transfer) alone.
        tokio::fs::write(&orphan, b"debris").await.unwrap();
        let removed = sweep_orphans(dir.path(), Duration::from_secs(3600))
            .await
            .unwrap();
        assert_eq!(removed, 0, "a fresh temp file is an active transfer");
        assert!(orphan.exists());
    }

    #[tokio::test]
    async fn sweep_of_missing_dir_is_not_an_error() {
        let missing = std::env::temp_dir().join("tinypipe-test-does-not-exist-xyz");
        assert_eq!(sweep_orphans(&missing, Duration::ZERO).await.unwrap(), 0);
    }
}
