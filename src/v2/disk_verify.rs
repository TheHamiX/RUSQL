//! Storage contract verification for the disk engine.
//!
//! This walk is read-only: it opens the journal, checkpoint, page file and
//! root manifest as plain files and never creates, truncates, repairs or
//! rewrites them. Every violated invariant is named in a [`StorageReport`];
//! the format rules and names are listed in `docs/STORAGE-CONTRACT.md`.
use super::*;
use crate::storage::pager::verify::{verify_page_file, PageRootSpec};
use crate::storage::pager::PagerRoot;
use crate::storage::recovery::{RecoveryReport, ReplayedFrame};
use crate::storage::verify::{StorageReport, Violation};
use crate::storage::wal::{
    checksum, sidecar, verify_checkpoint_file, verify_wal_file, WalVerifyFacts,
};
use crate::v2::disk_store;
use std::collections::BTreeSet;
use std::fs::File;
use std::io::Read;
use std::path::Path;

/// Facts the file walk hands to the live connection checks.
pub(super) struct FileWalk {
    pub report: StorageReport,
    pub wal: Option<WalVerifyFacts>,
    pub reachable: BTreeSet<u64>,
    pub root: Option<PagerRoot>,
    pub page_slots: u64,
}

fn u32_le(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().expect("four bytes"))
}

fn u64_le(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().expect("eight bytes"))
}

/// Walk the journal, checkpoint, page file and root manifest of `path`.
pub(super) fn walk_files(path: &Path) -> FileWalk {
    let mut report = StorageReport::default();
    let wal = verify_wal_file(path, disk_store::MAX_FRAME_BYTES, &mut report);
    let checkpoint = verify_checkpoint_file(
        &sidecar(path, ".checkpoint"),
        disk_store::ROOT_RECORD_BYTES,
        &mut report,
    );
    let mut checkpoint_seq = 0u64;
    let mut checkpoint_root: Option<PagerRoot> = None;
    if let Some(facts) = &checkpoint {
        checkpoint_seq = facts.sequence;
        if let Some(wal) = &wal {
            if facts.database_id != wal.database_id {
                report.record(
                    "checkpoint.identity",
                    "checkpoint belongs to another database than the journal",
                );
            }
        }
        match disk_store::decode_root(&facts.payload) {
            Ok(root) => {
                if root.generation != facts.sequence {
                    report.record(
                        "checkpoint.sequence",
                        format!(
                            "checkpoint root generation {} does not match checkpoint sequence {}",
                            root.generation, facts.sequence
                        ),
                    );
                }
                checkpoint_root = Some(root);
            }
            Err(error) => report.record(
                "checkpoint.record",
                format!(
                    "checkpoint payload is not a disk-root record: {}",
                    error.message
                ),
            ),
        }
    }
    let mut root: Option<PagerRoot> = checkpoint_root;
    if let Some(wal) = &wal {
        if wal.base_seq > checkpoint_seq {
            report.record(
                "wal.base_seq",
                format!(
                    "journal base sequence {} is ahead of checkpoint sequence {checkpoint_seq}",
                    wal.base_seq
                ),
            );
        }
        let mut latest: Option<PagerRoot> = None;
        for frame in &wal.frames {
            let record = match disk_store::decode_root(&frame.payload) {
                Ok(record) => record,
                Err(error) => {
                    report.record(
                        "root.record",
                        format!(
                            "frame at offset {} is not a disk-root record: {}",
                            frame.offset, error.message
                        ),
                    );
                    continue;
                }
            };
            if let Err(detail) = disk_store::validate_delta_frame(&frame.payload) {
                report.record(
                    "root.delta",
                    format!(
                        "frame at offset {} has a malformed row-delta record: {detail}",
                        frame.offset
                    ),
                );
            }
            if record.generation != frame.commit_seq {
                report.record(
                    "root.generation",
                    format!(
                        "frame at offset {} generation {} does not match commit sequence {}",
                        frame.offset, record.generation, frame.commit_seq
                    ),
                );
            }
            if frame.commit_seq <= checkpoint_seq {
                continue;
            }
            if let Some(previous) = &latest {
                if record.id != previous.id || record.lsn < previous.lsn {
                    report.record(
                        "root.monotonic",
                        format!(
                            "commit {} moves the root back: id changed or lsn {} is below {}",
                            frame.commit_seq, record.lsn, previous.lsn
                        ),
                    );
                }
            }
            latest = Some(record);
        }
        let raw_seq = wal
            .frames
            .last()
            .map(|frame| frame.commit_seq)
            .unwrap_or(wal.base_seq);
        if raw_seq < checkpoint_seq {
            report.record(
                "wal.checkpoint",
                format!(
                    "journal frontier {raw_seq} is behind checkpoint sequence {checkpoint_seq}"
                ),
            );
        }
        if let (Some(latest), Some(checkpoint)) = (&latest, &checkpoint_root) {
            if latest.id != checkpoint.id || latest.lsn < checkpoint.lsn {
                report.record(
                    "root.checkpoint",
                    "journal root diverges from the checkpoint root",
                );
            }
        }
        let frontier = raw_seq.max(checkpoint_seq);
        if let Some(record) = latest.as_ref().or(checkpoint_root.as_ref()) {
            root = Some(*record);
            if record.generation != frontier {
                report.record(
                    "root.frontier",
                    format!(
                        "root generation {} does not match journal frontier {frontier}",
                        record.generation
                    ),
                );
            }
        } else if frontier != 0 {
            report.record(
                "root.frontier",
                format!("journal frontier {frontier} has no committed root"),
            );
        }
        report.stats.wal_commits = wal
            .frames
            .iter()
            .filter(|frame| frame.commit_seq > checkpoint_seq)
            .count() as u64;
    }
    report.stats.checkpoint_seq = checkpoint.as_ref().map(|facts| facts.sequence);
    report.stats.root_generation = root.as_ref().map(|record| record.generation);
    report.stats.root_page = root
        .as_ref()
        .filter(|record| record.root != 0)
        .map(|record| record.root);
    let live_spec = root.as_ref().map(|record| PageRootSpec {
        root: record.root,
        generation: record.generation,
        lsn: record.lsn,
    });
    let checkpoint_spec = checkpoint_root.as_ref().map(|record| PageRootSpec {
        root: record.root,
        generation: record.generation,
        lsn: record.lsn,
    });
    let pages = verify_page_file(
        &sidecar(path, ".pages"),
        root.as_ref().map(|record| record.id),
        live_spec,
        checkpoint_spec,
        &mut report,
    );
    if let (Some(record), Some(pages)) = (&root, &pages) {
        if record.id != pages.database_id {
            report.record(
                "root.identity",
                "root descriptor belongs to another page file",
            );
        }
    }
    if let (Some(record), Some(pages)) = (&checkpoint_root, &pages) {
        if record.id != pages.database_id {
            report.record(
                "checkpoint.identity",
                "checkpoint root belongs to another page file",
            );
        }
    }
    if wal.is_some() || pages.is_some() {
        check_manifest(
            path,
            pages.as_ref().map(|pages| pages.database_id),
            root.as_ref(),
            &mut report,
        );
    }
    let (reachable, page_slots) = match pages {
        Some(pages) => (pages.reachable, pages.slots),
        None => (BTreeSet::new(), report.stats.page_slots),
    };
    FileWalk {
        report,
        wal,
        reachable,
        root,
        page_slots,
    }
}

/// Compare the live free list with the pages reachable from the committed
/// root. A free page outside the page slots or reachable from the root would
/// let a writer overwrite committed data in place.
fn check_free_list(
    free: &[u64],
    reachable: &BTreeSet<u64>,
    slots: u64,
    report: &mut StorageReport,
) {
    report.stats.free_list_pages = free.len() as u64;
    for id in free {
        if *id == 0 || *id > slots {
            report.record(
                "free.range",
                format!("free list page {id} is outside the 1..={slots} page slots"),
            );
        } else if reachable.contains(id) {
            report.record(
                "free.overlap",
                format!("free list page {id} is reachable from the committed root"),
            );
        }
    }
}

fn check_manifest(
    path: &Path,
    pages_id: Option<[u8; 16]>,
    live: Option<&PagerRoot>,
    report: &mut StorageReport,
) {
    let manifest_path = sidecar(path, ".pages.root");
    let file = match File::open(&manifest_path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            report.note(
                "root manifest is missing; the next writable open rewrites it from the journal",
            );
            return;
        }
        Err(error) => {
            report.record(
                "manifest.unreadable",
                format!("{}: {error}", manifest_path.display()),
            );
            return;
        }
    };
    let mut data = Vec::with_capacity(53);
    if file.take(53).read_to_end(&mut data).is_err() {
        report.record("manifest.unreadable", "root manifest read failed");
        return;
    }
    if data.len() != 52 || &data[..8] != b"RUSQLP2\0" {
        report.record(
            "manifest.header",
            format!("root manifest is {} bytes or has another magic", data.len()),
        );
        return;
    }
    if u32_le(&data, 48) != checksum(&data[..48]) {
        report.record("manifest.checksum", "root manifest checksum mismatch");
        return;
    }
    let mut id = [0; 16];
    id.copy_from_slice(&data[8..24]);
    let root_page = u64_le(&data, 24);
    let generation = u64_le(&data, 32);
    let lsn = u64_le(&data, 40);
    if let Some(expected) = pages_id {
        if id != expected {
            report.record("manifest.identity", "root manifest names another page file");
        }
    }
    match live {
        Some(live) => {
            if generation > live.generation {
                report.record(
                    "manifest.ahead",
                    format!(
                        "root manifest generation {generation} is ahead of the committed root {}",
                        live.generation
                    ),
                );
            } else if generation == live.generation && (root_page != live.root || lsn != live.lsn) {
                report.record(
                    "manifest.diverges",
                    format!(
                        "root manifest names page {root_page} lsn {lsn} at generation {generation}; the journal root is page {} lsn {}",
                        live.root, live.lsn
                    ),
                );
            }
        }
        None => {
            if generation != 0 || root_page != 0 {
                report.record(
                    "manifest.ahead",
                    format!(
                        "root manifest claims generation {generation} without a committed journal root"
                    ),
                );
            }
        }
    }
}

fn manifest_action(path: &Path, live: Option<&PagerRoot>) -> String {
    let manifest_path = sidecar(path, ".pages.root");
    let file = match File::open(&manifest_path) {
        Ok(file) => file,
        Err(_) => return "needs re-pin".to_string(),
    };
    let mut data = Vec::with_capacity(53);
    if file.take(53).read_to_end(&mut data).is_err()
        || data.len() != 52
        || &data[..8] != b"RUSQLP2\0"
        || u32_le(&data, 48) != checksum(&data[..48])
    {
        return "needs re-pin".to_string();
    }
    let root_page = u64_le(&data, 24);
    let generation = u64_le(&data, 32);
    let lsn = u64_le(&data, 40);
    let current = match live {
        Some(root) => {
            generation == root.generation && root_page == root.root && lsn == root.lsn
        }
        None => generation == 0 && root_page == 0 && lsn == 0,
    };
    if current {
        "up to date".to_string()
    } else {
        "needs re-pin".to_string()
    }
}

fn build_recovery_report(path: &Path, walk: &FileWalk) -> RecoveryReport {
    let checkpoint_seq = walk.report.stats.checkpoint_seq;
    let mut replayed = Vec::new();
    let mut skipped_frames = 0u64;
    let mut truncate_offset = None;
    let mut truncated_journal_bytes = 0u64;
    if let Some(wal) = &walk.wal {
        let frontier = checkpoint_seq.unwrap_or(0);
        for frame in &wal.frames {
            if frame.commit_seq > frontier {
                replayed.push(ReplayedFrame {
                    offset: frame.offset,
                    commit_seq: frame.commit_seq,
                    tx_id: frame.tx_id,
                    lsn: frame.lsn,
                });
            } else {
                skipped_frames += 1;
            }
        }
        if wal.torn_bytes != 0 {
            truncate_offset = Some(wal.valid_end);
            truncated_journal_bytes = wal.torn_bytes;
        }
    }
    let truncated_page_bytes = std::fs::metadata(sidecar(path, ".pages"))
        .map_or(0, |meta| meta.len() % 4096);
    RecoveryReport {
        checkpoint_seq,
        journal_base_seq: walk.wal.as_ref().map_or(0, |wal| wal.base_seq),
        journal_frames: walk
            .wal
            .as_ref()
            .map_or(0, |wal| wal.frames.len() as u64),
        skipped_frames,
        replayed,
        truncate_offset,
        truncated_journal_bytes,
        truncated_page_bytes,
        manifest_action: manifest_action(path, walk.root.as_ref()),
        root_generation: walk.root.as_ref().map(|root| root.generation),
        root_page: walk.root.as_ref().map(|root| root.root),
        root_lsn: walk.root.as_ref().map(|root| root.lsn),
        live_generation: None,
        live_page: None,
        live_lsn: None,
        live_poisoned: false,
        live_free_pages: 0,
        violations: walk.report.violations.clone(),
    }
}

impl Database {
    /// Inspect what recovery would replay or truncate for this open database.
    ///
    /// The file walk is read-only and never creates, truncates, repairs or
    /// rewrites a file or takes owner locks. Live facts cover the open handle's
    /// root, poison state and in-memory free list.
    pub fn recovery_report(&self) -> Result<RecoveryReport> {
        let shared = self.shared.lock().map_err(|_| {
            Error::new(
                ErrorKind::OutcomeUnknown,
                "commit coordinator poisoned; reopen required",
            )
        })?;
        let store = &shared.store;
        let walk = walk_files(store.path());
        let mut report = build_recovery_report(store.path(), &walk);
        let free = store.live_free_pages();
        report.live_free_pages = free.len() as u64;
        for id in &free {
            if *id == 0 || *id > walk.page_slots {
                report.violations.push(Violation {
                    invariant: "free.range",
                    detail: format!(
                        "free list page {id} is outside the 1..={} page slots",
                        walk.page_slots
                    ),
                });
            } else if walk.reachable.contains(id) {
                report.violations.push(Violation {
                    invariant: "free.overlap",
                    detail: format!("free list page {id} is reachable from the committed root"),
                });
            }
        }
        report.live_poisoned = store.is_poisoned();
        if store.is_poisoned() {
            let detail = match store.manifest_error() {
                Some(error) => format!("store requires reopen: {}", error.message),
                None => "store requires reopen after an interrupted write".to_string(),
            };
            report.violations.push(Violation {
                invariant: "owner.poisoned",
                detail,
            });
        }
        if let Ok(live) = store.live_root() {
            report.live_generation = Some(live.generation);
            report.live_page = Some(live.root);
            report.live_lsn = Some(live.lsn);
            match &walk.root {
                Some(root) => {
                    if live.id != root.id
                        || live.root != root.root
                        || live.generation != root.generation
                        || live.lsn != root.lsn
                    {
                        report.violations.push(Violation {
                            invariant: "root.live",
                            detail: format!(
                                "live root page {} generation {} lsn {} differs from the committed root page {} generation {} lsn {}",
                                live.root, live.generation, live.lsn, root.root, root.generation, root.lsn
                            ),
                        });
                    }
                }
                None => {
                    if live.root != 0 || live.generation != 0 {
                        report.violations.push(Violation {
                            invariant: "root.live",
                            detail: format!(
                                "live root page {} generation {} has no committed root on disk",
                                live.root, live.generation
                            ),
                        });
                    }
                }
            }
        }
        Ok(report)
    }

    /// Inspect what recovery would replay or truncate at `path` without
    /// opening, locking, repairing or modifying the files. Missing, unreadable
    /// or corrupt files are reported as violations instead of panicking.
    pub fn recovery_report_file(path: impl AsRef<Path>) -> Result<RecoveryReport> {
        let path = path.as_ref();
        let walk = walk_files(path);
        Ok(build_recovery_report(path, &walk))
    }

    /// Verify the storage contract of this database.
    ///
    /// The walk covers the journal, checkpoint, page file, root manifest and
    /// the live connection's free list and committed root. It never creates,
    /// truncates, repairs or rewrites a file, so damage is reported by name
    /// instead of being repaired. Every invariant is listed in
    /// `docs/STORAGE-CONTRACT.md`.
    pub fn verify_storage(&self) -> Result<StorageReport> {
        let shared = self.shared.lock().map_err(|_| {
            Error::new(
                ErrorKind::OutcomeUnknown,
                "commit coordinator poisoned; reopen required",
            )
        })?;
        let store = &shared.store;
        let walk = walk_files(store.path());
        let mut report = walk.report;
        if store.is_poisoned() {
            let detail = match store.manifest_error() {
                Some(error) => format!("store requires reopen: {}", error.message),
                None => "store requires reopen after an interrupted write".to_string(),
            };
            report.record("owner.poisoned", detail);
        }
        let free = store.live_free_pages();
        check_free_list(&free, &walk.reachable, walk.page_slots, &mut report);
        if let Ok(live) = store.live_root() {
            match &walk.root {
                Some(root) => {
                    if live.id != root.id
                        || live.root != root.root
                        || live.generation != root.generation
                        || live.lsn != root.lsn
                    {
                        report.record(
                            "root.live",
                            format!(
                                "live root page {} generation {} lsn {} differs from the committed root page {} generation {} lsn {}",
                                live.root, live.generation, live.lsn, root.root, root.generation, root.lsn
                            ),
                        );
                    }
                }
                None => {
                    if live.root != 0 || live.generation != 0 {
                        report.record(
                            "root.live",
                            format!(
                                "live root page {} generation {} has no committed root on disk",
                                live.root, live.generation
                            ),
                        );
                    }
                }
            }
        }
        Ok(report)
    }

    /// Verify the storage files at `path` without opening, repairing or
    /// modifying them. A missing or unreadable file is reported as a
    /// violation rather than an error, so a damaged database can be inspected.
    pub fn verify_storage_file(path: impl AsRef<Path>) -> Result<StorageReport> {
        Ok(walk_files(path.as_ref()).report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_list_overlap_and_range_are_named() {
        let reachable: BTreeSet<u64> = [1u64, 3].into_iter().collect();
        let mut report = StorageReport::default();
        check_free_list(&[0, 2, 3, 9], &reachable, 5, &mut report);
        let names = report.violated();
        assert!(names.contains(&"free.range"), "{names:?}");
        assert!(names.contains(&"free.overlap"), "{names:?}");
        assert_eq!(report.stats.free_list_pages, 4);
        // Page 2 is unreachable and inside the file: no violation for it.
        assert!(
            !report
                .violations
                .iter()
                .any(|violation| violation.detail.contains("page 2")),
            "{:?}",
            report.violations
        );
    }

    #[test]
    fn an_empty_free_list_is_clean() {
        let mut report = StorageReport::default();
        check_free_list(&[], &BTreeSet::new(), 0, &mut report);
        assert!(report.is_ok());
        assert_eq!(report.stats.free_list_pages, 0);
    }
}
