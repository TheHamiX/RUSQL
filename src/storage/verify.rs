//! Storage contract verification report.
//!
//! [`crate::Database::verify_storage`] and `rusql --verify-storage` walk the WAL,
//! checkpoint record, page file, root manifest and live free list and record
//! every violated invariant by name. The walk never creates, truncates, repairs
//! or rewrites a file, so damage is reported instead of repaired.
//! [docs/STORAGE-CONTRACT.md](../../docs/STORAGE-CONTRACT.md) fixes the formats
//! and lists every invariant name used here.

/// One violated storage invariant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Violation {
    /// Stable dotted invariant name, for example `wal.frame.checksum`.
    pub invariant: &'static str,
    /// The page id, frame offset or file involved.
    pub detail: String,
}

/// Counters describing the storage that the verifier walked.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StorageStats {
    /// Size of the journal file in bytes.
    pub wal_bytes: u64,
    /// Journal frames with valid headers, trailers and checksums.
    pub wal_frames: u64,
    /// Valid journal commits above the checkpoint frontiers.
    pub wal_commits: u64,
    /// Sequence of the checkpoint record, when one exists.
    pub checkpoint_seq: Option<u64>,
    /// Generation of the authoritative committed root.
    pub root_generation: Option<u64>,
    /// Page id of the authoritative committed root, when it is not empty.
    pub root_page: Option<u64>,
    /// Page slots in the page file, excluding the header page.
    pub page_slots: u64,
    /// Pages reachable from the committed root.
    pub reachable_pages: u64,
    /// Page slots that no committed snapshot reaches (reusable or shadow).
    pub orphan_pages: u64,
    /// Pages in the live connection's free list; only an open handle has one.
    pub free_list_pages: u64,
    /// Deepest branch path walked from the committed root.
    pub max_tree_depth: u32,
}

/// Result of walking a database's storage.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StorageReport {
    /// Every violated invariant, in the order the walk found it.
    pub violations: Vec<Violation>,
    /// States that recovery repairs or tolerates, not invariant breaks.
    pub notes: Vec<String>,
    /// What was walked.
    pub stats: StorageStats,
}

impl StorageReport {
    /// True when no invariant is violated. Notes never fail a check.
    pub fn is_ok(&self) -> bool {
        self.violations.is_empty()
    }

    /// Record one violated invariant.
    pub fn record(&mut self, invariant: &'static str, detail: impl Into<String>) {
        self.violations.push(Violation {
            invariant,
            detail: detail.into(),
        });
    }

    /// Record a tolerated state that the next writable open repairs.
    pub fn note(&mut self, detail: impl Into<String>) {
        self.notes.push(detail.into());
    }

    /// Distinct violated invariant names, in first-seen order.
    pub fn violated(&self) -> Vec<&'static str> {
        let mut names = Vec::new();
        for violation in &self.violations {
            if !names.contains(&violation.invariant) {
                names.push(violation.invariant);
            }
        }
        names
    }

    /// Human-readable report: a summary line, one line per violation or note,
    /// then the counters of what was walked.
    pub fn render(&self) -> String {
        let mut lines = Vec::new();
        if self.violations.is_empty() {
            lines.push("storage ok".to_string());
        } else {
            lines.push(format!(
                "storage violations: {} ({})",
                self.violations.len(),
                self.violated().join(", ")
            ));
        }
        for violation in &self.violations {
            lines.push(format!("  [{}] {}", violation.invariant, violation.detail));
        }
        for note in &self.notes {
            lines.push(format!("  note: {note}"));
        }
        lines.push(format!("  {}", self.stats.render()));
        lines.join("\n")
    }
}

impl StorageStats {
    fn render(&self) -> String {
        let checkpoint = match self.checkpoint_seq {
            Some(seq) => seq.to_string(),
            None => "-".to_string(),
        };
        let generation = match self.root_generation {
            Some(seq) => seq.to_string(),
            None => "-".to_string(),
        };
        let root = match self.root_page {
            Some(page) => page.to_string(),
            None => "-".to_string(),
        };
        format!(
            "pages={} reachable={} unreachable={} free_list={} root_page={} root_generation={} checkpoint_seq={} wal_frames={} wal_commits={} depth={}",
            self.page_slots,
            self.reachable_pages,
            self.orphan_pages,
            self.free_list_pages,
            root,
            generation,
            checkpoint,
            self.wal_frames,
            self.wal_commits,
            self.max_tree_depth
        )
    }
}
