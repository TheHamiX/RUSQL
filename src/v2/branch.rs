//! Snapshot branches: fork a database at a commit sequence into an isolated
//! copy, stage statements, inspect a row-level diff, then commit into the
//! main line after approval or discard. Every statement and decision is
//! recorded in an append-only audit log.
use super::disk::{migration, Database, Snapshot};
use super::{CommitReceipt, Error, ErrorKind, Result};
use crate::v2::disk_query::DiskRead;
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_BRANCH: AtomicU64 = AtomicU64::new(1);

/// One append-only audit record. `sequence` increases by one per event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditEntry {
    pub sequence: u64,
    pub action: String,
    pub detail: String,
    pub commit_seq: u64,
}

/// One row-level difference between a branch and the main line.
#[derive(Clone, Debug, PartialEq)]
pub struct RowChange {
    /// `insert`, `delete` or `update`.
    pub kind: &'static str,
    pub table: String,
    pub before: Option<Vec<crate::Value>>,
    pub after: Option<Vec<crate::Value>>,
}

/// Row-level diff between a branch and another database snapshot.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct BranchDiff {
    pub base_seq: u64,
    pub target_seq: u64,
    pub changes: Vec<RowChange>,
}

impl BranchDiff {
    pub fn is_empty(&self) -> bool {
        self.changes.is_empty()
    }
}

/// An isolated staging branch. Drop discards its temporary database.
pub struct Branch {
    name: String,
    base_seq: u64,
    directory: PathBuf,
    db: Option<Database>,
    statements: Vec<String>,
    audit: Vec<AuditEntry>,
    approved: Option<bool>,
}

impl Drop for Branch {
    fn drop(&mut self) {
        drop(self.db.take());
        let _ = std::fs::remove_dir_all(&self.directory);
    }
}

impl Branch {
    fn from_snapshot(snapshot: &Snapshot, name: &str) -> Result<Self> {
        if name.trim().is_empty() {
            return Err(Error::new(ErrorKind::Sql, "branch name cannot be empty"));
        }
        let parent = std::env::var_os("RUSQL_TEMP_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let directory = parent.join(format!(
            "rusql-branch-{}-{}-{}",
            std::process::id(),
            NEXT_BRANCH.fetch_add(1, Ordering::Relaxed),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|time| time.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&directory)
            .map_err(|error| Error::new(ErrorKind::Sql, error.to_string()))?;
        let source = directory.join("base.snapshot");
        let destination = directory.join("branch.db");
        let result = (|| -> Result<Database> {
            migration::export(snapshot, &source)?;
            let db = Database::import(&source, &destination)?;
            let _ = std::fs::remove_file(&source);
            Ok(db)
        })();
        let db = match result {
            Ok(db) => db,
            Err(error) => {
                let _ = std::fs::remove_dir_all(&directory);
                return Err(error);
            }
        };
        let base_seq = snapshot.commit_seq();
        let mut branch = Self {
            name: name.to_string(),
            base_seq,
            directory,
            db: Some(db),
            statements: Vec::new(),
            audit: Vec::new(),
            approved: None,
        };
        branch.record("branch", format!("forked at commit_seq {base_seq}"));
        Ok(branch)
    }
    pub fn name(&self) -> &str {
        &self.name
    }
    pub fn base_seq(&self) -> u64 {
        self.base_seq
    }
    pub fn database(&self) -> &Database {
        self.db.as_ref().expect("branch database is live")
    }
    /// Append-only audit trail of statements, approvals and lifecycle events.
    pub fn audit_log(&self) -> &[AuditEntry] {
        &self.audit
    }
    fn record(&mut self, action: &str, detail: impl Into<String>) {
        let sequence = self.audit.len() as u64 + 1;
        let commit_seq = self
            .db
            .as_ref()
            .and_then(|db| db.snapshot().ok().map(|snapshot| snapshot.commit_seq()))
            .unwrap_or(self.base_seq);
        self.audit.push(AuditEntry {
            sequence,
            action: action.to_string(),
            detail: detail.into(),
            commit_seq,
        });
    }
    /// Execute one atomic SQL script on the branch and record it in the audit
    /// log. Failed statements are recorded before the error is returned.
    pub fn execute_sql(&mut self, sql: &str) -> Result<Vec<crate::QueryResult>> {
        let Some(db) = self.db.as_mut() else {
            return Err(Error::new(ErrorKind::Sql, "branch is closed"));
        };
        match db.execute_atomic(sql) {
            Ok(results) => {
                self.record("statement", sql.to_string());
                self.statements.push(sql.to_string());
                Ok(results)
            }
            Err(error) => {
                self.record("statement_failed", format!("{sql}: {error}"));
                Err(error)
            }
        }
    }
    /// Record the approval decision required before committing to main.
    pub fn approve(&mut self, approved: bool) {
        self.approved = Some(approved);
        self.record(
            "approval",
            if approved { "approved" } else { "denied" }.to_string(),
        );
    }
    /// Row-level diff between the branch and `main`'s current snapshot.
    pub fn diff(&self, main: &Database) -> Result<BranchDiff> {
        let branch_snapshot = self.database().snapshot()?;
        let main_snapshot = main.snapshot()?;
        let target_seq = branch_snapshot.commit_seq();
        let branch_catalog = branch_snapshot.catalog();
        let main_catalog = main_snapshot.catalog();
        let mut tables = branch_catalog
            .tables
            .keys()
            .chain(main_catalog.tables.keys())
            .cloned()
            .collect::<Vec<_>>();
        tables.sort();
        tables.dedup();
        let mut changes = Vec::new();
        for key in tables {
            let branch_table = branch_catalog.tables.get(&key);
            let main_table = main_catalog.tables.get(&key);
            match (branch_table, main_table) {
                (Some(table), None) => {
                    for row in snapshot_rows(&branch_snapshot, &table.name)? {
                        changes.push(RowChange {
                            kind: "insert",
                            table: table.name.clone(),
                            before: None,
                            after: Some(row),
                        });
                    }
                }
                (None, Some(table)) => {
                    for row in snapshot_rows(&main_snapshot, &table.name)? {
                        changes.push(RowChange {
                            kind: "delete",
                            table: table.name.clone(),
                            before: Some(row),
                            after: None,
                        });
                    }
                }
                (Some(branch_table), Some(main_table)) => {
                    let branch_rows = snapshot_rows(&branch_snapshot, &branch_table.name)?;
                    let main_rows = snapshot_rows(&main_snapshot, &main_table.name)?;
                    diff_table(
                        &branch_table.name,
                        branch_table
                            .columns
                            .iter()
                            .zip(&main_table.columns)
                            .all(|(left, right)| left.name.eq_ignore_ascii_case(&right.name))
                            .then(|| primary_key_position(branch_table))
                            .flatten(),
                        branch_rows,
                        main_rows,
                        &mut changes,
                    );
                }
                (None, None) => {}
            }
        }
        Ok(BranchDiff {
            base_seq: self.base_seq,
            target_seq,
            changes,
        })
    }
    /// Apply the branch statements to `main` in one transaction after
    /// `approve(true)`. Fails with `RetryConflict` if main moved since the fork.
    pub fn commit(mut self, main: &mut Database) -> Result<CommitReceipt> {
        if self.approved != Some(true) {
            self.record("commit_rejected", "approval required");
            return Err(Error::new(
                ErrorKind::Sql,
                "branch changes require approve(true) before commit",
            ));
        }
        let current = main.snapshot()?.commit_seq();
        if current != self.base_seq {
            self.record(
                "commit_rejected",
                format!("main advanced from {} to {}", self.base_seq, current),
            );
            return Err(Error::new(
                ErrorKind::RetryConflict,
                format!(
                    "branch base commit_seq {} no longer matches main {}",
                    self.base_seq, current
                ),
            ));
        }
        main.begin()?;
        for sql in &self.statements {
            if let Err(error) = main.execute_sql(sql) {
                let _ = main.rollback();
                self.record("commit_failed", format!("{sql}: {error}"));
                return Err(error);
            }
        }
        let receipt = main.commit()?;
        self.record(
            "commit",
            format!("published commit_seq {}", receipt.commit_seq),
        );
        Ok(receipt)
    }
    /// Discard the branch and return its complete audit trail.
    pub fn discard(mut self) -> Vec<AuditEntry> {
        self.record("discard", "branch discarded");
        self.audit.clone()
    }
    /// Append the audit trail as tab-separated lines to an external log file.
    pub fn append_audit(&self, path: impl AsRef<std::path::Path>) -> std::io::Result<()> {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?;
        for entry in &self.audit {
            writeln!(
                file,
                "{}\t{}\t{}\t{}",
                entry.sequence,
                entry.commit_seq,
                entry.action.replace(|c| c == '\t' || c == '\n', " "),
                entry.detail.replace(|c| c == '\t' || c == '\n', " ")
            )?;
        }
        Ok(())
    }
}

impl Database {
    /// Fork this database at its current commit sequence into an isolated branch.
    pub fn branch(&self, name: &str) -> Result<Branch> {
        let snapshot = self.snapshot()?;
        Branch::from_snapshot(&snapshot, name)
    }
    /// Fork at a specific commit sequence. The live generation can be forked
    /// directly; older sequences require a live [`Snapshot`] calling
    /// [`Snapshot::branch`].
    pub fn branch_at(&self, name: &str, sequence: u64) -> Result<Branch> {
        let snapshot = self.snapshot()?;
        if snapshot.commit_seq() == sequence {
            return Branch::from_snapshot(&snapshot, name);
        }
        if sequence > snapshot.commit_seq() {
            return Err(Error::new(
                ErrorKind::Sql,
                format!(
                    "commit sequence {sequence} is newer than the live generation {}",
                    snapshot.commit_seq()
                ),
            ));
        }
        Err(Error::new(
            ErrorKind::Sql,
            format!(
                "commit sequence {sequence} is historical; hold a Snapshot from that sequence and call Snapshot::branch"
            ),
        ))
    }
}

impl Snapshot {
    /// Fork a branch from this pinned snapshot's commit sequence.
    pub fn branch(&self, name: &str) -> Result<Branch> {
        Branch::from_snapshot(self, name)
    }
}

fn snapshot_rows(snapshot: &Snapshot, name: &str) -> Result<Vec<Vec<crate::Value>>> {
    let mut rows = Vec::new();
    for row in snapshot.scan_table(name)? {
        rows.push(row?.1);
    }
    Ok(rows)
}

fn primary_key_position(table: &crate::catalog::Table) -> Option<usize> {
    let mut positions = table
        .columns
        .iter()
        .enumerate()
        .filter(|(_, column)| column.primary_key)
        .map(|(index, _)| index);
    let first = positions.next()?;
    positions.next().map_or(Some(first), |_| None)
}

fn canonical(row: &[crate::Value]) -> String {
    format!("{row:?}")
}

fn diff_table(
    table: &str,
    key_position: Option<usize>,
    branch_rows: Vec<Vec<crate::Value>>,
    main_rows: Vec<Vec<crate::Value>>,
    changes: &mut Vec<RowChange>,
) {
    if let Some(key) = key_position {
        let mut branch = BTreeMap::new();
        for row in branch_rows {
            if let Some(value) = row.get(key) {
                branch.insert(canonical(&[value.clone()]), row);
            }
        }
        let mut main = BTreeMap::new();
        for row in main_rows {
            if let Some(value) = row.get(key) {
                main.insert(canonical(&[value.clone()]), row);
            }
        }
        let mut keys = branch
            .keys()
            .chain(main.keys())
            .cloned()
            .collect::<Vec<_>>();
        keys.sort();
        keys.dedup();
        for key in keys {
            match (main.get(&key), branch.get(&key)) {
                (None, Some(after)) => changes.push(RowChange {
                    kind: "insert",
                    table: table.to_string(),
                    before: None,
                    after: Some(after.clone()),
                }),
                (Some(before), None) => changes.push(RowChange {
                    kind: "delete",
                    table: table.to_string(),
                    before: Some(before.clone()),
                    after: None,
                }),
                (Some(before), Some(after)) if before != after => changes.push(RowChange {
                    kind: "update",
                    table: table.to_string(),
                    before: Some(before.clone()),
                    after: Some(after.clone()),
                }),
                _ => {}
            }
        }
        return;
    }
    let mut branch = branch_rows
        .into_iter()
        .map(|row| (canonical(&row), row))
        .collect::<BTreeMap<_, _>>();
    let mut main = main_rows
        .into_iter()
        .map(|row| (canonical(&row), row))
        .collect::<BTreeMap<_, _>>();
    let mut keys = branch
        .keys()
        .chain(main.keys())
        .cloned()
        .collect::<Vec<_>>();
    keys.sort();
    keys.dedup();
    for key in keys {
        let before = main.remove(&key);
        let after = branch.remove(&key);
        match (before, after) {
            (None, Some(after)) => changes.push(RowChange {
                kind: "insert",
                table: table.to_string(),
                before: None,
                after: Some(after),
            }),
            (Some(before), None) => changes.push(RowChange {
                kind: "delete",
                table: table.to_string(),
                before: Some(before),
                after: None,
            }),
            _ => {}
        }
    }
}
