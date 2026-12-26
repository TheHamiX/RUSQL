//! Read-only recovery inspection report.
//!
//! [`crate::Database::recovery_report_file`] and
//! [`crate::Database::recovery_report`] walk the journal, checkpoint, page
//! file and root manifest without creating, truncating, repairing or rewriting
//! a file, and without taking owner locks. The report names what a writable
//! open would replay and truncate, plus live-handle facts for an open database.

use super::verify::Violation;

/// One complete journal frame above the checkpoint frontier that recovery
/// would replay, in commit order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReplayedFrame {
    pub offset: u64,
    pub commit_seq: u64,
    pub tx_id: u64,
    pub lsn: u64,
}

/// Read-only recovery facts for the disk database family.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    /// Checkpoint frontier sequence, when a complete checkpoint record exists.
    pub checkpoint_seq: Option<u64>,
    /// Journal header base sequence.
    pub journal_base_seq: u64,
    /// Complete checksummed journal frames found in the journal file.
    pub journal_frames: u64,
    /// Frames at or below the checkpoint frontier already folded into it.
    pub skipped_frames: u64,
    /// Frames above the checkpoint frontier that recovery would replay.
    pub replayed: Vec<ReplayedFrame>,
    /// Journal offset where a torn trailing frame starts, when present.
    pub truncate_offset: Option<u64>,
    /// Bytes of a torn trailing journal frame a writable open would truncate.
    pub truncated_journal_bytes: u64,
    /// Trailing partial-page bytes a writable open would truncate.
    pub truncated_page_bytes: u64,
    /// `up to date` or `needs re-pin` for the redundant root manifest.
    pub manifest_action: String,
    /// Generation of the authoritative committed root.
    pub root_generation: Option<u64>,
    /// Page id of the authoritative committed root (`0` is an empty tree).
    pub root_page: Option<u64>,
    /// LSN of the authoritative committed root.
    pub root_lsn: Option<u64>,
    /// Live root generation for an open handle.
    pub live_generation: Option<u64>,
    /// Live root page id for an open handle.
    pub live_page: Option<u64>,
    /// Live root LSN for an open handle.
    pub live_lsn: Option<u64>,
    /// True when an open handle is fenced and requires reopen.
    pub live_poisoned: bool,
    /// Pages in an open handle's in-memory free list.
    pub live_free_pages: u64,
    /// Storage invariant violations found by the read-only walk.
    pub violations: Vec<Violation>,
}

impl RecoveryReport {
    /// True when no storage invariant is violated. Pending recovery is normal
    /// after a crash and does not fail this check.
    pub fn is_ok(&self) -> bool {
        self.violations.is_empty()
    }

    /// True when a writable open would replay or truncate something or re-pin
    /// the root manifest.
    pub fn needs_recovery(&self) -> bool {
        !self.replayed.is_empty()
            || self.truncated_journal_bytes != 0
            || self.truncated_page_bytes != 0
            || self.manifest_action != "up to date"
    }

    fn needs_repair(&self) -> bool {
        self.truncated_journal_bytes != 0
            || self.truncated_page_bytes != 0
            || self.manifest_action != "up to date"
    }

    /// Deterministic human-readable report text.
    pub fn render(&self) -> String {
        let mut lines = Vec::new();
        if !self.violations.is_empty() {
            lines.push(format!(
                "recovery report: {} violation(s)",
                self.violations.len()
            ));
        } else if self.needs_repair() {
            lines.push(format!(
                "recovery report: pending recovery (replayed={}, journal_truncated={} bytes, page_truncated={} bytes)",
                self.replayed.len(),
                self.truncated_journal_bytes,
                self.truncated_page_bytes
            ));
        } else {
            lines.push("recovery report: clean".to_string());
        }
        lines.push(match self.checkpoint_seq {
            Some(seq) => format!("  checkpoint: sequence {seq}"),
            None => "  checkpoint: none".to_string(),
        });
        lines.push(format!(
            "  journal: base_seq={} frames={} replayed={} skipped={}",
            self.journal_base_seq,
            self.journal_frames,
            self.replayed.len(),
            self.skipped_frames
        ));
        if self.replayed.is_empty() {
            lines.push("  replay: none".to_string());
        } else {
            for frame in &self.replayed {
                lines.push(format!(
                    "  replay: seq={} tx={} lsn={} offset={}",
                    frame.commit_seq, frame.tx_id, frame.lsn, frame.offset
                ));
            }
        }
        if self.truncated_journal_bytes == 0 && self.truncated_page_bytes == 0 {
            lines.push("  truncate: none".to_string());
        } else {
            if self.truncated_journal_bytes != 0 {
                let offset = self.truncate_offset.unwrap_or(0);
                lines.push(format!(
                    "  truncate: journal {} byte(s) at offset {offset}",
                    self.truncated_journal_bytes
                ));
            }
            if self.truncated_page_bytes != 0 {
                lines.push(format!(
                    "  truncate: page file {} byte(s)",
                    self.truncated_page_bytes
                ));
            }
        }
        lines.push(format!("  manifest: {}", self.manifest_action));
        let root = match (self.root_generation, self.root_page, self.root_lsn) {
            (Some(generation), Some(page), Some(lsn)) => {
                format!("  root: generation={generation} page={page} lsn={lsn}")
            }
            _ => "  root: none".to_string(),
        };
        lines.push(root);
        if self.live_generation.is_some()
            || self.live_page.is_some()
            || self.live_lsn.is_some()
            || self.live_poisoned
            || self.live_free_pages != 0
        {
            let generation = self.live_generation.unwrap_or(0);
            let page = self.live_page.unwrap_or(0);
            let lsn = self.live_lsn.unwrap_or(0);
            lines.push(format!(
                "  live: generation={generation} page={page} lsn={lsn} poisoned={} free_pages={}",
                self.live_poisoned, self.live_free_pages
            ));
        }
        for violation in &self.violations {
            lines.push(format!(
                "  violation [{}] {}",
                violation.invariant, violation.detail
            ));
        }
        lines.join("\n")
    }
}
