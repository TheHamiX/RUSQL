//! Portable, complete I/O and the legacy atomic-replacement save adapter.
//!
//! These primitives complete the caller's bounded buffer or return an error.
//! They never treat a short write as a completed write. File sync is explicit;
//! the legacy save helper deliberately keeps directory sync best effort.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io;
#[cfg(not(any(unix, windows)))]
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);
static READ_BYTES: AtomicU64 = AtomicU64::new(0);
static WRITE_BYTES: AtomicU64 = AtomicU64::new(0);
static READ_OPS: AtomicU64 = AtomicU64::new(0);
static WRITE_OPS: AtomicU64 = AtomicU64::new(0);
const MAX_INTERRUPTED: usize = 16;

/// Process-wide byte and operation counters for the standard `FileIo` backend.
/// Counters are relaxed and intended for benchmark diagnostics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IoCounters {
    pub read_bytes: u64,
    pub write_bytes: u64,
    pub read_ops: u64,
    pub write_ops: u64,
}

pub fn io_counters() -> IoCounters {
    IoCounters {
        read_bytes: READ_BYTES.load(Ordering::Relaxed),
        write_bytes: WRITE_BYTES.load(Ordering::Relaxed),
        read_ops: READ_OPS.load(Ordering::Relaxed),
        write_ops: WRITE_OPS.load(Ordering::Relaxed),
    }
}

pub fn reset_io_counters() {
    READ_BYTES.store(0, Ordering::Relaxed);
    WRITE_BYTES.store(0, Ordering::Relaxed);
    READ_OPS.store(0, Ordering::Relaxed);
    WRITE_OPS.store(0, Ordering::Relaxed);
}

/// One file-like object. Offsets are absolute; implementations may transfer
/// fewer bytes than requested. A zero read means EOF and a zero write means no
/// progress. `sync_all` includes file metadata; `sync_data` need not.
///
/// A backend must not report more bytes than the supplied buffer contains.
/// FileIo uses positional I/O on Unix. On other platforms, avoid concurrent
/// operations on cloned handles that share the same file position.
pub trait IoBackend {
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize>;
    fn write_at(&mut self, offset: u64, buffer: &[u8]) -> io::Result<usize>;
    fn sync_all(&mut self) -> io::Result<()>;
    fn sync_data(&mut self) -> io::Result<()>;
    fn set_len(&mut self, len: u64) -> io::Result<()>;
    fn len(&mut self) -> io::Result<u64>;
    fn is_empty(&mut self) -> io::Result<bool> {
        self.len().map(|len| len == 0)
    }
}

/// Safe standard-library backend, usable with read-only or writable files.
#[derive(Debug)]
pub struct FileIo {
    file: File,
}

impl FileIo {
    pub fn new(file: File) -> Self {
        Self { file }
    }
    pub fn into_inner(self) -> File {
        self.file
    }
    pub fn file(&self) -> &File {
        &self.file
    }
}

impl IoBackend for FileIo {
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        #[cfg(unix)]
        let read = std::os::unix::fs::FileExt::read_at(&self.file, buffer, offset)?;
        #[cfg(windows)]
        let read = std::os::windows::fs::FileExt::seek_read(&self.file, buffer, offset)?;
        #[cfg(not(any(unix, windows)))]
        let read = {
            self.file.seek(SeekFrom::Start(offset))?;
            self.file.read(buffer)?
        };
        READ_BYTES.fetch_add(read as u64, Ordering::Relaxed);
        READ_OPS.fetch_add(1, Ordering::Relaxed);
        Ok(read)
    }
    fn write_at(&mut self, offset: u64, buffer: &[u8]) -> io::Result<usize> {
        #[cfg(unix)]
        let written = std::os::unix::fs::FileExt::write_at(&self.file, buffer, offset)?;
        #[cfg(windows)]
        let written = std::os::windows::fs::FileExt::seek_write(&self.file, buffer, offset)?;
        #[cfg(not(any(unix, windows)))]
        let written = {
            self.file.seek(SeekFrom::Start(offset))?;
            self.file.write(buffer)?
        };
        WRITE_BYTES.fetch_add(written as u64, Ordering::Relaxed);
        WRITE_OPS.fetch_add(1, Ordering::Relaxed);
        Ok(written)
    }
    fn sync_all(&mut self) -> io::Result<()> {
        self.file.sync_all()
    }
    fn sync_data(&mut self) -> io::Result<()> {
        self.file.sync_data()
    }
    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.file.set_len(len)
    }
    fn len(&mut self) -> io::Result<u64> {
        self.file.metadata().map(|meta| meta.len())
    }
}

fn check_range(offset: u64, len: usize) -> io::Result<()> {
    let len = u64::try_from(len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "I/O length exceeds u64"))?;
    offset
        .checked_add(len)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "I/O offset range overflow"))?;
    Ok(())
}

fn invalid_count() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "backend returned an invalid byte count",
    )
}

/// Fill exactly `buffer.len()` bytes, retrying short transfers and at most 16
/// interrupted calls. EOF before the buffer is full is `UnexpectedEof`.
pub fn read_exact_at<B: IoBackend + ?Sized>(
    backend: &mut B,
    mut offset: u64,
    mut buffer: &mut [u8],
) -> io::Result<()> {
    check_range(offset, buffer.len())?;
    let mut interrupted = 0;
    while !buffer.is_empty() {
        match backend.read_at(offset, buffer) {
            Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
            Ok(n) if n <= buffer.len() => {
                offset += n as u64;
                buffer = &mut buffer[n..];
            }
            Ok(_) => return Err(invalid_count()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted && interrupted < MAX_INTERRUPTED => {
                interrupted += 1;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Write every byte, retrying short transfers and at most 16 interrupted calls.
/// `WriteZero` stops a backend that makes no progress.
pub fn write_all_at<B: IoBackend + ?Sized>(
    backend: &mut B,
    mut offset: u64,
    mut buffer: &[u8],
) -> io::Result<()> {
    check_range(offset, buffer.len())?;
    let mut interrupted = 0;
    while !buffer.is_empty() {
        match backend.write_at(offset, buffer) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(n) if n <= buffer.len() => {
                offset += n as u64;
                buffer = &buffer[n..];
            }
            Ok(_) => return Err(invalid_count()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted && interrupted < MAX_INTERRUPTED => {
                interrupted += 1;
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Read through EOF without allocating from an untrusted on-disk length.
/// One additional byte detects an exceeded limit; it is never retained.
pub fn read_to_end_limited<B: IoBackend + ?Sized>(
    backend: &mut B,
    mut offset: u64,
    max_bytes: u64,
) -> io::Result<Vec<u8>> {
    let mut data = Vec::new();
    let mut chunk = [0; 8192];
    let mut interrupted = 0;
    loop {
        let remaining = max_bytes - data.len() as u64;
        let request = remaining.saturating_add(1).min(chunk.len() as u64) as usize;
        check_range(offset, request)?;
        match backend.read_at(offset, &mut chunk[..request]) {
            Ok(0) => return Ok(data),
            Ok(n) if n <= request => {
                if n as u64 > remaining {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "storage input exceeds byte limit",
                    ));
                }
                data.try_reserve(n)
                    .map_err(|_| io::Error::other("storage input allocation failed"))?;
                data.extend_from_slice(&chunk[..n]);
                offset += n as u64;
            }
            Ok(_) => return Err(invalid_count()),
            Err(e) if e.kind() == io::ErrorKind::Interrupted && interrupted < MAX_INTERRUPTED => {
                interrupted += 1;
            }
            Err(e) => return Err(e),
        }
    }
}

/// Failure stage before legacy publication. Directory sync is not a failing
/// stage because the historical policy acknowledges after rename.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveOperation {
    Path,
    Create,
    Permissions,
    Write,
    SyncFile,
    Rename,
}

/// Classified internal-save error. Display keeps the historical I/O message
/// so `Catalog::save_to` retains its existing public error facade.
#[derive(Debug)]
pub struct SaveError {
    pub operation: SaveOperation,
    pub source: io::Error,
}

impl fmt::Display for SaveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.source.fmt(f)
    }
}
impl std::error::Error for SaveError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}
impl SaveError {
    fn at(operation: SaveOperation, source: io::Error) -> Self {
        Self { operation, source }
    }
}

/// Adapter boundary used by the legacy save algorithm. Exposed so failure
/// harnesses can wrap actual files without process-global injection hooks.
/// This does not provide writer coordination or a new durability guarantee.
pub trait SaveIo {
    type Handle: IoBackend;
    /// Exclusively create a writable file (mode 0600 on Unix).
    fn create_new(&mut self, path: &Path) -> io::Result<Self::Handle>;
    /// Preserve target permissions when metadata is available. Missing or
    /// unreadable target metadata is ignored, matching the legacy path.
    fn preserve_permissions(&mut self, target: &Path, file: &mut Self::Handle) -> io::Result<()>;
    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()>;
    fn remove_file(&mut self, path: &Path) -> io::Result<()>;
    fn sync_directory(&mut self, path: &Path) -> io::Result<()>;
}

/// Standard-library adapter, preserving legacy platform behavior.
#[derive(Debug, Default)]
pub struct StdSaveIo;

impl SaveIo for StdSaveIo {
    type Handle = FileIo;
    fn create_new(&mut self, path: &Path) -> io::Result<FileIo> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path).map(FileIo::new)
    }
    fn preserve_permissions(&mut self, target: &Path, file: &mut FileIo) -> io::Result<()> {
        if let Ok(meta) = fs::metadata(target) {
            file.file.set_permissions(meta.permissions())?;
        }
        Ok(())
    }
    fn rename(&mut self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }
    fn remove_file(&mut self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }
    fn sync_directory(&mut self, path: &Path) -> io::Result<()> {
        File::open(path)?.sync_all()
    }
}

pub fn save_atomic(path: &Path, data: &[u8]) -> Result<(), SaveError> {
    save_atomic_with_io(path, data, &mut StdSaveIo)
}

/// Atomically replace a legacy file: create-new sibling, permissions, complete
/// write, file sync, close, rename, then best-effort directory sync. Failures
/// before rename clean up only the temporary file owned by this save.
/// A process kill can leave that temporary file behind; recovery ignores it.
pub fn save_atomic_with_io<S: SaveIo>(
    path: &Path,
    data: &[u8],
    io: &mut S,
) -> Result<(), SaveError> {
    let name = path.file_name().ok_or_else(|| {
        SaveError::at(
            SaveOperation::Path,
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "database path needs a file name",
            ),
        )
    })?;
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let (tmp, mut file) = loop {
        let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
        let mut temp_name = std::ffi::OsString::from(".");
        temp_name.push(name);
        temp_name.push(format!(".{}.{}.tmp", std::process::id(), seq));
        let tmp = dir.join(temp_name);
        match io.create_new(&tmp) {
            Ok(file) => break (tmp, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(SaveError::at(SaveOperation::Create, e)),
        }
    };
    let result = (|| {
        io.preserve_permissions(path, &mut file)
            .map_err(|e| SaveError::at(SaveOperation::Permissions, e))?;
        write_all_at(&mut file, 0, data).map_err(|e| SaveError::at(SaveOperation::Write, e))?;
        file.sync_all()
            .map_err(|e| SaveError::at(SaveOperation::SyncFile, e))
    })();
    // Close before cleanup or rename, including on platforms that prohibit
    // removing or renaming an open file.
    drop(file);
    let result = result.and_then(|()| {
        io.rename(&tmp, path)
            .map_err(|e| SaveError::at(SaveOperation::Rename, e))
    });
    if let Err(e) = result {
        let _ = io.remove_file(&tmp);
        return Err(e);
    }
    // Rename already published the new file; legacy never fails after it.
    let _ = io.sync_directory(dir);
    Ok(())
}

#[cfg(all(test, unix))]
mod positional_tests {
    use super::*;
    use std::io::Seek;
    #[test]
    fn file_io_leaves_the_shared_file_position_unchanged() {
        let path = std::env::temp_dir().join(format!("rusql-positional-{}", std::process::id()));
        let mut source = std::fs::OpenOptions::new()
            .create_new(true)
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        let mut backend = FileIo::new(source.try_clone().unwrap());
        write_all_at(&mut backend, 3, b"content").unwrap();
        assert_eq!(source.stream_position().unwrap(), 0);
        let mut bytes = [0; 7];
        read_exact_at(&mut backend, 3, &mut bytes).unwrap();
        assert_eq!(&bytes, b"content");
        assert_eq!(source.stream_position().unwrap(), 0);
    }
}
