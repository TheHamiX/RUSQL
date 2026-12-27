//! Per-query and per-connection byte budgets and live accounting.
//!
//! Every disk connection owns one accounting domain. Query execution installs
//! that domain in a thread-local so spill relations, sort buffers and scratch
//! directories can charge real allocations without widening every internal
//! call signature. Decode-cache accounting lives in the page cache and is
//! merged into the same statistics report.
use crate::storage::pager::{PagerLimits, PagerStats};
use crate::Value;
use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

pub(crate) const BUDGET_PREFIX: &str = "resource budget exceeded";

/// Byte and page budgets for one connection. Limits apply to allocations the
/// engine actually makes, not to source-volume or logical database size.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceLimits {
    /// Raw cached pages plus decoded page nodes retained by the pager.
    pub max_decode_cache_bytes: usize,
    /// Resident rows and sort scratch buffers across live query relations.
    pub max_sort_buffer_bytes: usize,
    /// Total bytes accepted by spill and scratch files for this connection.
    pub max_spill_file_bytes: usize,
    /// Total bytes in this connection's temporary directory, including spills.
    pub max_temp_dir_bytes: usize,
    /// Free pages on the pager free list that trigger tail reclamation.
    pub free_page_reclaim_threshold: usize,
    /// Free pages left available for reuse after tail reclamation.
    pub free_page_reclaim_target: usize,
}

impl Default for ResourceLimits {
    fn default() -> Self {
        Self {
            max_decode_cache_bytes: 64 * 1024 * 1024,
            max_sort_buffer_bytes: 256 * 1024 * 1024,
            max_spill_file_bytes: 4usize.saturating_mul(1024 * 1024 * 1024),
            max_temp_dir_bytes: 8usize.saturating_mul(1024 * 1024 * 1024),
            free_page_reclaim_threshold: 1024,
            free_page_reclaim_target: 256,
        }
    }
}

impl ResourceLimits {
    pub(crate) fn pager_limits(self) -> PagerLimits {
        PagerLimits {
            max_cache_bytes: self.max_decode_cache_bytes,
            free_reclaim_threshold: self.free_page_reclaim_threshold,
            free_reclaim_target: self.free_page_reclaim_target,
        }
    }
}

/// Live usage sampled from a connection's decoder cache, sort buffers, spill
/// files, temporary directory and pager free list. Limits are reported beside
/// usage so callers can see headroom without knowing internal field layouts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResourceStats {
    pub cache_bytes: usize,
    pub cache_peak_bytes: usize,
    pub cache_limit_bytes: usize,
    pub sort_buffer_bytes: usize,
    pub sort_buffer_peak_bytes: usize,
    pub sort_buffer_limit_bytes: usize,
    pub spill_file_bytes: usize,
    pub spill_file_peak_bytes: usize,
    pub spill_file_limit_bytes: usize,
    pub temp_dir_bytes: usize,
    pub temp_dir_peak_bytes: usize,
    pub temp_dir_limit_bytes: usize,
    pub cached_pages: usize,
    pub free_pages: usize,
    pub reclaimed_pages: u64,
    pub free_page_threshold: usize,
    pub free_page_target: usize,
}

impl Default for ResourceStats {
    fn default() -> Self {
        let limits = ResourceLimits::default();
        Self {
            cache_bytes: 0,
            cache_peak_bytes: 0,
            cache_limit_bytes: limits.max_decode_cache_bytes,
            sort_buffer_bytes: 0,
            sort_buffer_peak_bytes: 0,
            sort_buffer_limit_bytes: limits.max_sort_buffer_bytes,
            spill_file_bytes: 0,
            spill_file_peak_bytes: 0,
            spill_file_limit_bytes: limits.max_spill_file_bytes,
            temp_dir_bytes: 0,
            temp_dir_peak_bytes: 0,
            temp_dir_limit_bytes: limits.max_temp_dir_bytes,
            cached_pages: 0,
            free_pages: 0,
            reclaimed_pages: 0,
            free_page_threshold: limits.free_page_reclaim_threshold,
            free_page_target: limits.free_page_reclaim_target,
        }
    }
}

pub(crate) const PRAGMA_COLUMNS: &[&str] = &[
    "cache_bytes",
    "cache_peak_bytes",
    "cache_limit_bytes",
    "sort_buffer_bytes",
    "sort_buffer_peak_bytes",
    "sort_buffer_limit_bytes",
    "spill_file_bytes",
    "spill_file_peak_bytes",
    "spill_file_limit_bytes",
    "temp_dir_bytes",
    "temp_dir_peak_bytes",
    "temp_dir_limit_bytes",
    "cached_pages",
    "free_pages",
    "reclaimed_pages",
    "free_page_threshold",
    "free_page_target",
];

fn count(value: usize) -> Value {
    Value::Integer(value.min(i64::MAX as usize) as i64)
}

impl ResourceStats {
    /// Values in the same order as [`PRAGMA_COLUMNS`].
    pub(crate) fn pragma_values(&self) -> Vec<Value> {
        vec![
            count(self.cache_bytes),
            count(self.cache_peak_bytes),
            count(self.cache_limit_bytes),
            count(self.sort_buffer_bytes),
            count(self.sort_buffer_peak_bytes),
            count(self.sort_buffer_limit_bytes),
            count(self.spill_file_bytes),
            count(self.spill_file_peak_bytes),
            count(self.spill_file_limit_bytes),
            count(self.temp_dir_bytes),
            count(self.temp_dir_peak_bytes),
            count(self.temp_dir_limit_bytes),
            count(self.cached_pages),
            count(self.free_pages),
            Value::Integer(self.reclaimed_pages.min(i64::MAX as u64) as i64),
            count(self.free_page_threshold),
            count(self.free_page_target),
        ]
    }
}

pub(crate) fn budget_error(what: &str) -> crate::Error {
    crate::Error::new(format!("{BUDGET_PREFIX}: {what}"))
}

pub(crate) fn is_budget_error(message: &str) -> bool {
    message.contains(BUDGET_PREFIX)
}

#[derive(Debug, Default)]
struct Counters {
    sort_bytes: usize,
    sort_peak_bytes: usize,
    spill_bytes: usize,
    spill_peak_bytes: usize,
    spill_total_bytes: u64,
    temp_bytes: usize,
    temp_peak_bytes: usize,
}

#[derive(Debug)]
struct Workspace {
    root: Option<PathBuf>,
    entries: usize,
}

static NEXT_WORKSPACE: AtomicU64 = AtomicU64::new(0);
static NEXT_ENTRY: AtomicU64 = AtomicU64::new(0);

/// One connection's accounting domain and lazily created temporary workspace.
/// Clones of a connection's snapshots share the domain; separate connections
/// created by `connect` get their own quota and directory.
#[derive(Debug)]
pub(crate) struct ConnectionResources {
    limits: Mutex<ResourceLimits>,
    counters: Mutex<Counters>,
    workspace: Mutex<Workspace>,
}

impl ConnectionResources {
    pub(crate) fn new(limits: ResourceLimits) -> Self {
        Self {
            limits: Mutex::new(limits),
            counters: Mutex::new(Counters::default()),
            workspace: Mutex::new(Workspace {
                root: None,
                entries: 0,
            }),
        }
    }

    pub(crate) fn set_limits(&self, limits: ResourceLimits) {
        if let Ok(mut current) = self.limits.lock() {
            *current = limits;
        }
    }

    pub(crate) fn limits(&self) -> ResourceLimits {
        self.limits.lock().map(|limits| *limits).unwrap_or_default()
    }

    fn counters(&self) -> std::sync::MutexGuard<'_, Counters> {
        self.counters
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn parent_directory() -> PathBuf {
        std::env::var_os("RUSQL_TEMP_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir)
    }

    /// Create a private entry directory under this connection's workspace root,
    /// creating the root itself only when the first scratch file appears.
    pub(crate) fn create_temp_dir(&self) -> crate::Result<PathBuf> {
        let mut workspace = self
            .workspace
            .lock()
            .map_err(|_| crate::Error::new("resource workspace poisoned"))?;
        if workspace.root.is_none() {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_err(|_| crate::Error::new("spill clock predates epoch"))?
                .as_nanos();
            let root = Self::parent_directory().join(format!(
                "rusql-resource-{}-{stamp}-{}",
                std::process::id(),
                NEXT_WORKSPACE.fetch_add(1, Ordering::Relaxed)
            ));
            let options = directory_builder();
            options.create(&root)?;
            workspace.root = Some(root);
        }
        let directory = workspace
            .root
            .as_ref()
            .expect("workspace root initialized")
            .join(format!(
                "entry-{}",
                NEXT_ENTRY.fetch_add(1, Ordering::Relaxed)
            ));
        let options = directory_builder();
        options.create(&directory)?;
        workspace.entries = workspace.entries.saturating_add(1);
        Ok(directory)
    }

    /// Remove one entry directory. When the last entry is gone the empty
    /// workspace root is removed too, so scratch space is not left behind.
    pub(crate) fn release_temp_dir(&self, directory: &Path) {
        let _ = std::fs::remove_dir_all(directory);
        if let Ok(mut workspace) = self.workspace.lock() {
            workspace.entries = workspace.entries.saturating_sub(1);
            if workspace.entries == 0 {
                if let Some(root) = workspace.root.take() {
                    let _ = std::fs::remove_dir_all(root);
                }
            }
        }
    }

    pub(crate) fn reserve_sort(&self, bytes: usize) -> crate::Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        let mut counters = self.counters();
        let limits = self.limits();
        let next = counters
            .sort_bytes
            .checked_add(bytes)
            .ok_or_else(|| budget_error("sort buffer bytes"))?;
        if next > limits.max_sort_buffer_bytes {
            return Err(budget_error("sort buffer bytes"));
        }
        counters.sort_bytes = next;
        counters.sort_peak_bytes = counters.sort_peak_bytes.max(next);
        Ok(())
    }

    pub(crate) fn release_sort(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let mut counters = self.counters();
        counters.sort_bytes = counters.sort_bytes.saturating_sub(bytes);
    }

    pub(crate) fn reserve_spill(&self, bytes: usize) -> crate::Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        let mut counters = self.counters();
        let limits = self.limits();
        let spill = counters
            .spill_bytes
            .checked_add(bytes)
            .ok_or_else(|| budget_error("spill file bytes"))?;
        if spill > limits.max_spill_file_bytes {
            return Err(budget_error("spill file bytes"));
        }
        let temp = counters
            .temp_bytes
            .checked_add(bytes)
            .ok_or_else(|| budget_error("temp directory bytes"))?;
        if temp > limits.max_temp_dir_bytes {
            return Err(budget_error("temp directory bytes"));
        }
        counters.spill_bytes = spill;
        counters.spill_peak_bytes = counters.spill_peak_bytes.max(spill);
        counters.spill_total_bytes = counters
            .spill_total_bytes
            .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
        counters.temp_bytes = temp;
        counters.temp_peak_bytes = counters.temp_peak_bytes.max(temp);
        Ok(())
    }

    pub(crate) fn release_spill(&self, bytes: usize) {
        if bytes == 0 {
            return;
        }
        let mut counters = self.counters();
        counters.spill_bytes = counters.spill_bytes.saturating_sub(bytes);
        counters.temp_bytes = counters.temp_bytes.saturating_sub(bytes);
    }

    /// Cumulative spill bytes reserved by this connection.
    pub(crate) fn spill_total_bytes(&self) -> u64 {
        self.counters().spill_total_bytes
    }

    pub(crate) fn stats_with_pager(&self, pager: PagerStats) -> ResourceStats {
        let limits = self.limits();
        let counters = self.counters();
        ResourceStats {
            cache_bytes: pager.cache_bytes,
            cache_peak_bytes: pager.cache_peak_bytes,
            cache_limit_bytes: pager.cache_limit_bytes,
            sort_buffer_bytes: counters.sort_bytes,
            sort_buffer_peak_bytes: counters.sort_peak_bytes,
            sort_buffer_limit_bytes: limits.max_sort_buffer_bytes,
            spill_file_bytes: counters.spill_bytes,
            spill_file_peak_bytes: counters.spill_peak_bytes,
            spill_file_limit_bytes: limits.max_spill_file_bytes,
            temp_dir_bytes: counters.temp_bytes,
            temp_dir_peak_bytes: counters.temp_peak_bytes,
            temp_dir_limit_bytes: limits.max_temp_dir_bytes,
            cached_pages: pager.cached_pages,
            free_pages: pager.free_pages,
            reclaimed_pages: pager.reclaimed_pages,
            free_page_threshold: pager.free_reclaim_threshold,
            free_page_target: pager.free_reclaim_target,
        }
    }
}

impl Drop for ConnectionResources {
    fn drop(&mut self) {
        if let Ok(mut workspace) = self.workspace.lock() {
            if let Some(root) = workspace.root.take() {
                let _ = std::fs::remove_dir_all(root);
            }
        }
    }
}

fn directory_builder() -> std::fs::DirBuilder {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        let mut options = std::fs::DirBuilder::new();
        options.mode(0o700);
        options
    }
    #[cfg(not(unix))]
    {
        std::fs::DirBuilder::new()
    }
}

/// RAII reservation for resident sort and intermediate row buffers.
pub(crate) struct SortReservation {
    resources: Option<Arc<ConnectionResources>>,
    bytes: usize,
}

impl SortReservation {
    pub(crate) fn empty(resources: Option<Arc<ConnectionResources>>) -> Self {
        Self {
            resources,
            bytes: 0,
        }
    }

    pub(crate) fn grow(&mut self, bytes: usize) -> crate::Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        if let Some(resources) = &self.resources {
            resources.reserve_sort(bytes)?;
        }
        self.bytes = self.bytes.saturating_add(bytes);
        Ok(())
    }

    pub(crate) fn release(&mut self, bytes: usize) {
        let bytes = bytes.min(self.bytes);
        if bytes == 0 {
            return;
        }
        self.bytes -= bytes;
        if let Some(resources) = &self.resources {
            resources.release_sort(bytes);
        }
    }

    pub(crate) fn clear(&mut self) {
        let bytes = std::mem::take(&mut self.bytes);
        if let Some(resources) = &self.resources {
            resources.release_sort(bytes);
        }
    }
}

impl Drop for SortReservation {
    fn drop(&mut self) {
        self.clear();
    }
}

thread_local! {
    static ACTIVE: RefCell<Option<Arc<ConnectionResources>>> = const { RefCell::new(None) };
}

/// Restores the previously active connection when a nested query unwinds.
pub(crate) struct ActiveGuard {
    previous: Option<Arc<ConnectionResources>>,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        ACTIVE.with(|slot| {
            *slot.borrow_mut() = self.previous.take();
        });
    }
}

pub(crate) fn enter(resources: &Arc<ConnectionResources>) -> ActiveGuard {
    let previous = ACTIVE.with(|slot| {
        let mut current = slot.borrow_mut();
        current.replace(resources.clone())
    });
    ActiveGuard { previous }
}

pub(crate) fn active() -> Option<Arc<ConnectionResources>> {
    ACTIVE.with(|slot| slot.borrow().clone())
}

pub(crate) fn current_or_new(limits: ResourceLimits) -> Arc<ConnectionResources> {
    active().unwrap_or_else(|| Arc::new(ConnectionResources::new(limits)))
}
