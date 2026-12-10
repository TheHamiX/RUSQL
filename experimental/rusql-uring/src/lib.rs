//! Optional Linux io_uring adapter. The dependency-free RUSQL core remains safe
//! Rust. This companion has an audited unsafe SQ submission boundary only.
//! Requests are serialized: a sync cannot overtake any outstanding write.
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(clippy::undocumented_unsafe_blocks)]
use rusql::storage::{
    io::{FileIo, IoBackend},
    wal::IoFactory,
};
use std::path::{Path, PathBuf};
use std::{fs::File, io, sync::Arc};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Policy {
    RequireUring,
    PreferUring,
    Portable,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Selection {
    Uring,
    Portable { reason: String },
}
#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub ring_entries: u32,
    pub max_buffer_bytes: usize,
    pub direct: bool,
}
impl Default for Config {
    fn default() -> Self {
        Self {
            ring_entries: 8,
            max_buffer_bytes: 1024 * 1024,
            direct: false,
        }
    }
}
impl Config {
    fn validate(self) -> io::Result<()> {
        if self.direct {
            return Err(io::Error::new(io::ErrorKind::Unsupported, "direct I/O is not supported: WAL frames and checkpoint headers have variable unaligned lengths; buffered/direct overlap is forbidden"));
        }
        if self.ring_entries == 0
            || !self.ring_entries.is_power_of_two()
            || self.ring_entries > 4096
            || self.max_buffer_bytes < 4096
            || self.max_buffer_bytes > i32::MAX as usize
        {
            return Err(invalid("invalid ring/buffer limits"));
        }
        Ok(())
    }
}
fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

#[derive(Debug, Clone, Copy)]
pub struct Alignment(usize);
impl Alignment {
    pub fn new(bytes: usize) -> io::Result<Self> {
        if bytes == 0 || !bytes.is_power_of_two() {
            return Err(invalid("alignment must be a power of two"));
        }
        Ok(Self(bytes))
    }
    pub fn validate(self, offset: u64, bytes: usize) -> io::Result<()> {
        if !offset.is_multiple_of(self.0 as u64) || !bytes.is_multiple_of(self.0) {
            return Err(invalid("unaligned offset or transfer length"));
        }
        Ok(())
    }
}
#[repr(C, align(4096))]
#[derive(Clone)]
struct Block([u8; 4096]);
/// Owned stable allocation, independent of caller buffers. Rounded capacity is
/// charged before allocation, including the final partial 4096-byte block.
pub struct AlignedBuffer {
    blocks: Vec<Block>,
    len: usize,
}
impl AlignedBuffer {
    pub fn new(len: usize, max_bytes: usize) -> io::Result<Self> {
        let count = len
            .checked_add(4095)
            .ok_or_else(|| invalid("buffer size overflow"))?
            / 4096;
        let bytes = count
            .checked_mul(4096)
            .ok_or_else(|| invalid("buffer size overflow"))?;
        if bytes > max_bytes {
            return Err(invalid("owned buffer byte limit exceeded"));
        }
        let mut blocks = Vec::new();
        blocks
            .try_reserve_exact(count)
            .map_err(|_| io::Error::other("owned buffer allocation failed"))?;
        blocks.resize(count, Block([0; 4096]));
        Ok(Self { blocks, len })
    }
    pub fn as_ptr(&self) -> *const u8 {
        self.blocks.as_ptr().cast()
    }
    fn as_mut_ptr(&mut self) -> *mut u8 {
        self.blocks.as_mut_ptr().cast()
    }
    pub fn len(&self) -> usize {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn copy_from_slice(&mut self, bytes: &[u8]) -> io::Result<()> {
        if bytes.len() != self.len {
            return Err(invalid("buffer copy length mismatch"));
        }
        for (block, chunk) in self.blocks.iter_mut().zip(bytes.chunks(4096)) {
            block.0[..chunk.len()].copy_from_slice(chunk);
        }
        Ok(())
    }
    pub fn to_vec(&self) -> Vec<u8> {
        let mut out = vec![0; self.len];
        self.copy_to(&mut out);
        out
    }
    fn copy_to(&self, target: &mut [u8]) {
        for (block, chunk) in self.blocks.iter().zip(target.chunks_mut(4096)) {
            chunk.copy_from_slice(&block.0[..chunk.len()]);
        }
    }
}

#[allow(clippy::large_enum_variant)]
pub enum Backend {
    Portable(FileIo),
    #[cfg(target_os = "linux")]
    Uring(Native),
}
impl Backend {
    pub fn new(file: File, config: Config, policy: Policy) -> io::Result<(Self, Selection)> {
        Self::with_probe(file, config, policy, || Ok(()))
    }
    /// Testable capability boundary. The supplied probe can only deny native
    /// use; the real opcode/ring probe is still performed before selection.
    pub fn with_probe<F: FnOnce() -> io::Result<()>>(
        file: File,
        config: Config,
        policy: Policy,
        probe: F,
    ) -> io::Result<(Self, Selection)> {
        config.validate()?;
        if policy == Policy::Portable {
            return Ok((
                Self::Portable(FileIo::new(file)),
                Selection::Portable {
                    reason: "portable policy".into(),
                },
            ));
        }
        let ring = probe().and_then(|()| native_ring(config));
        match ring {
            #[cfg(target_os = "linux")]
            Ok(ring) => Ok((
                Self::Uring(Native {
                    file,
                    ring: Some(ring),
                    config,
                    generation: 0,
                }),
                Selection::Uring,
            )),
            #[cfg(not(target_os = "linux"))]
            Ok(()) => unreachable!(),
            Err(error) if policy == Policy::PreferUring => Ok((
                Self::Portable(FileIo::new(file)),
                Selection::Portable {
                    reason: error.to_string(),
                },
            )),
            Err(error) => Err(error),
        }
    }
    fn io(&mut self) -> &mut dyn IoBackend {
        match self {
            Self::Portable(io) => io,
            #[cfg(target_os = "linux")]
            Self::Uring(io) => io,
        }
    }
}
impl IoBackend for Backend {
    fn read_at(&mut self, offset: u64, buffer: &mut [u8]) -> io::Result<usize> {
        self.io().read_at(offset, buffer)
    }
    fn write_at(&mut self, offset: u64, buffer: &[u8]) -> io::Result<usize> {
        self.io().write_at(offset, buffer)
    }
    fn sync_all(&mut self) -> io::Result<()> {
        self.io().sync_all()
    }
    fn sync_data(&mut self) -> io::Result<()> {
        self.io().sync_data()
    }
    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.io().set_len(len)
    }
    fn len(&mut self) -> io::Result<u64> {
        self.io().len()
    }
}
/// Construct the adapter before transaction writes. Runtime I/O failure never
/// changes backend or retries the transaction on a fallback adapter.
pub fn wal_factory(config: Config, policy: Policy) -> IoFactory {
    Arc::new(move |file| {
        let (backend, _) = Backend::new(file, config, policy)?;
        Ok(Box::new(backend))
    })
}

/// Fixed-size direct-I/O page file. This is deliberately separate from the
/// variable-length WAL factory: the file is opened with `O_DIRECT`, every
/// transfer is exactly one 4096-byte page, and only the native io_uring policy
/// is accepted. There is no buffered fallback and this type is not installed
/// into SQL or checkpoint rotation.
pub struct DirectPageFile {
    path: PathBuf,
    file: Backend,
    lock: File,
}

impl DirectPageFile {
    pub const PAGE_BYTES: usize = 4096;

    pub fn open(path: impl AsRef<Path>, policy: Policy) -> io::Result<Self> {
        Self::open_mode(path.as_ref(), policy, false)
    }

    pub fn create_new(path: impl AsRef<Path>, policy: Policy) -> io::Result<Self> {
        Self::open_mode(path.as_ref(), policy, true)
    }

    fn open_mode(path: &Path, policy: Policy, exclusive: bool) -> io::Result<Self> {
        if policy != Policy::RequireUring {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "direct pages require Policy::RequireUring; buffered fallback is forbidden",
            ));
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (path, exclusive);
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "direct page I/O requires Linux O_DIRECT and io_uring",
            ));
        }
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::OpenOptionsExt;
            const O_DIRECT: i32 = 0o40000;
            let config = Config::default();
            // Reject a sandboxed/unsupported ring before creating lock or page
            // files. The selected backend probes again on the actual fd below.
            drop(native_ring(config)?);
            let parent = path
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .unwrap_or(Path::new("."))
                .canonicalize()?;
            let name = path
                .file_name()
                .ok_or_else(|| invalid("direct page path needs a file name"))?;
            let path = parent.join(name);
            let lock_path = rusql::storage::wal::sidecar(&path, ".lock");
            if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink())
                || std::fs::symlink_metadata(&lock_path)
                    .is_ok_and(|meta| meta.file_type().is_symlink())
            {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "direct page files and lock sidecars must not be symlinks",
                ));
            }
            let mut lock_options = std::fs::OpenOptions::new();
            lock_options
                .read(true)
                .write(true)
                .create(true)
                .truncate(false);
            lock_options.mode(0o600);
            let lock = lock_options.open(&lock_path)?;
            lock.try_lock().map_err(|error| {
                io::Error::new(
                    io::ErrorKind::WouldBlock,
                    format!("direct page lock unavailable: {error}"),
                )
            })?;
            let mut options = std::fs::OpenOptions::new();
            options.read(true).write(true).custom_flags(O_DIRECT);
            if exclusive {
                options.create_new(true);
            }
            let file = match options.open(&path) {
                Ok(file) => file,
                Err(error) => {
                    let _ = lock.unlock();
                    return Err(error);
                }
            };
            let length = file.metadata()?.len();
            use std::os::unix::fs::MetadataExt;
            if file.metadata()?.nlink() != 1 {
                let _ = lock.unlock();
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "direct page files with hard-link aliases are unsupported",
                ));
            }
            if length % Self::PAGE_BYTES as u64 != 0 {
                let _ = lock.unlock();
                return Err(invalid("direct page file length is not page aligned"));
            }
            let backend = match Backend::with_probe(file, config, Policy::RequireUring, || Ok(())) {
                Ok((backend, Selection::Uring)) => backend,
                Ok((_backend, Selection::Portable { .. })) => {
                    unreachable!("RequireUring selected portable backend")
                }
                Err(error) => {
                    let _ = lock.unlock();
                    return Err(error);
                }
            };
            if exclusive {
                if let Err(error) = backend_file_sync(&backend)
                    .and_then(|()| rusql::storage::wal::sync_directory(&parent))
                {
                    let _ = lock.unlock();
                    return Err(error);
                }
            }
            Ok(Self {
                path,
                file: backend,
                lock,
            })
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn page_count(&mut self) -> io::Result<u64> {
        let bytes = self.file.len()?;
        if bytes % Self::PAGE_BYTES as u64 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "direct page file length is not page aligned",
            ));
        }
        Ok(bytes / Self::PAGE_BYTES as u64)
    }

    pub fn read_page(&mut self, page: u64, output: &mut [u8]) -> io::Result<()> {
        if output.len() != Self::PAGE_BYTES {
            return Err(invalid("direct page read requires a 4096-byte buffer"));
        }
        let offset = page
            .checked_mul(Self::PAGE_BYTES as u64)
            .ok_or_else(|| invalid("direct page offset overflow"))?;
        match self.file.read_at(offset, output)? {
            Self::PAGE_BYTES => Ok(()),
            _ => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "direct page read completed short",
            )),
        }
    }

    pub fn write_page(&mut self, page: u64, input: &[u8]) -> io::Result<()> {
        if input.len() != Self::PAGE_BYTES {
            return Err(invalid("direct page write requires a 4096-byte buffer"));
        }
        let count = self.page_count()?;
        if page > count {
            return Err(invalid("direct page writes cannot create sparse pages"));
        }
        let offset = page
            .checked_mul(Self::PAGE_BYTES as u64)
            .ok_or_else(|| invalid("direct page offset overflow"))?;
        match self.file.write_at(offset, input)? {
            Self::PAGE_BYTES => Ok(()),
            _ => Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "direct page write completed short; page owner must recover",
            )),
        }
    }

    pub fn append_page(&mut self, input: &[u8]) -> io::Result<u64> {
        let page = self.page_count()?;
        self.write_page(page, input)?;
        Ok(page)
    }

    pub fn sync_data(&mut self) -> io::Result<()> {
        self.file.sync_data()
    }

    pub fn sync_all(&mut self) -> io::Result<()> {
        self.file.sync_all()
    }
}

#[cfg(target_os = "linux")]
fn backend_file_sync(backend: &Backend) -> io::Result<()> {
    match backend {
        Backend::Uring(native) => native.file.sync_all(),
        Backend::Portable(_) => unreachable!("direct pages require the native backend"),
    }
}

#[cfg(not(target_os = "linux"))]
fn backend_file_sync(_: &Backend) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "direct page I/O requires Linux",
    ))
}

impl Drop for DirectPageFile {
    fn drop(&mut self) {
        let _ = self.lock.unlock();
    }
}

#[cfg(target_os = "linux")]
fn native_ring(config: Config) -> io::Result<io_uring::IoUring> {
    let ring = io_uring::IoUring::new(config.ring_entries)?;
    let mut probe = io_uring::Probe::new();
    ring.submitter().register_probe(&mut probe)?;
    if ![
        io_uring::opcode::Read::CODE,
        io_uring::opcode::Write::CODE,
        io_uring::opcode::Fsync::CODE,
    ]
    .into_iter()
    .all(|opcode| probe.is_supported(opcode))
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "required READ/WRITE/FSYNC opcode unavailable",
        ));
    }
    Ok(ring)
}
#[cfg(not(target_os = "linux"))]
fn native_ring(_: Config) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "io_uring requires Linux",
    ))
}

#[cfg(target_os = "linux")]
pub struct Native {
    file: File,
    ring: Option<io_uring::IoUring>,
    config: Config,
    generation: u64,
}
#[cfg(target_os = "linux")]
impl Native {
    fn perform(
        &mut self,
        entry: io_uring::squeue::Entry,
        buffer: Option<AlignedBuffer>,
    ) -> io::Result<(usize, Option<AlignedBuffer>)> {
        self.generation = self
            .generation
            .checked_add(1)
            .ok_or_else(|| io::Error::other("operation generation exhausted"))?;
        let id = self.generation;
        let ring = self
            .ring
            .as_mut()
            .ok_or_else(|| io::Error::other("ring outcome unknown; reopen required"))?;
        // SAFETY: at most one request is outstanding. `buffer` owns a stable,
        // initialized allocation held through its matching CQE. `file` stays
        // owned by this backend. On indeterminate submission we quarantine the
        // allocation permanently below, so kernel access cannot outlive it.
        unsafe { ring.submission().push(&entry.user_data(id)) }
            .map_err(|_| io::Error::other("submission queue full"))?;
        let waited = (|| {
            let mut interrupted = 0;
            loop {
                match ring.submit_and_wait(1) {
                    Ok(_) => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted && interrupted < 16 => {
                        interrupted += 1;
                    }
                    Err(e) => return Err(e),
                }
            }
            let completion = ring
                .completion()
                .next()
                .ok_or_else(|| io::Error::other("missing completion"))?;
            if completion.user_data() != id {
                return Err(io::Error::other(
                    "stale or unexpected completion generation",
                ));
            }
            Ok(completion.result())
        })();
        match waited {
            Ok(result) if result >= 0 => {
                let n = result as usize;
                if buffer.as_ref().is_some_and(|buffer| n > buffer.len()) {
                    self.ring.take();
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "completion exceeds owned buffer",
                    ));
                }
                Ok((n, buffer))
            }
            Ok(result) => Err(io::Error::from_raw_os_error(
                result.checked_neg().unwrap_or(i32::MAX),
            )),
            Err(error) => {
                // An interrupted/failed submit can have handed the pointer to
                // the kernel. Never free it on an uncertain cancellation. The
                // fenced backend leaks at most one bounded allocation, then
                // tears down its ring and rejects all subsequent operations.
                if let Some(buffer) = buffer {
                    std::mem::forget(buffer);
                }
                self.ring.take();
                Err(error)
            }
        }
    }
    fn check_range(&self, offset: u64, len: usize) -> io::Result<()> {
        offset
            .checked_add(len as u64)
            .ok_or_else(|| invalid("I/O range overflow"))?;
        if self.ring.is_none() {
            return Err(io::Error::other("ring requires reopen"));
        }
        Ok(())
    }
    fn sync(&mut self, data_only: bool) -> io::Result<()> {
        use std::os::fd::AsRawFd;
        let flags = if data_only {
            io_uring::types::FsyncFlags::DATASYNC
        } else {
            io_uring::types::FsyncFlags::empty()
        };
        let entry = io_uring::opcode::Fsync::new(io_uring::types::Fd(self.file.as_raw_fd()))
            .flags(flags)
            .build();
        self.perform(entry, None).map(|_| ())
    }
}
#[cfg(target_os = "linux")]
impl IoBackend for Native {
    fn read_at(&mut self, offset: u64, target: &mut [u8]) -> io::Result<usize> {
        use std::os::fd::AsRawFd;
        self.check_range(offset, target.len())?;
        if target.is_empty() {
            return Ok(0);
        }
        let len = target.len().min(self.config.max_buffer_bytes / 4096 * 4096);
        let mut buffer = AlignedBuffer::new(len, self.config.max_buffer_bytes)?;
        let entry = io_uring::opcode::Read::new(
            io_uring::types::Fd(self.file.as_raw_fd()),
            buffer.as_mut_ptr(),
            len as u32,
        )
        .offset(offset)
        .build();
        let (n, buffer) = self.perform(entry, Some(buffer))?;
        buffer.expect("owned read buffer").copy_to(&mut target[..n]);
        Ok(n)
    }
    fn write_at(&mut self, offset: u64, source: &[u8]) -> io::Result<usize> {
        use std::os::fd::AsRawFd;
        self.check_range(offset, source.len())?;
        if source.is_empty() {
            return Ok(0);
        }
        let len = source.len().min(self.config.max_buffer_bytes / 4096 * 4096);
        let mut buffer = AlignedBuffer::new(len, self.config.max_buffer_bytes)?;
        buffer.copy_from_slice(&source[..len])?;
        let entry = io_uring::opcode::Write::new(
            io_uring::types::Fd(self.file.as_raw_fd()),
            buffer.as_ptr(),
            len as u32,
        )
        .offset(offset)
        .build();
        self.perform(entry, Some(buffer)).map(|(n, _)| n)
    }
    fn sync_all(&mut self) -> io::Result<()> {
        self.sync(false)
    }
    fn sync_data(&mut self) -> io::Result<()> {
        self.sync(true)
    }
    fn set_len(&mut self, len: u64) -> io::Result<()> {
        self.check_range(0, 0)?;
        self.file.set_len(len)
    }
    fn len(&mut self) -> io::Result<u64> {
        self.file.metadata().map(|m| m.len())
    }
}
