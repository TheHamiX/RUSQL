//! Writes stay in one unpublished transaction between preview and commit.
//! Never execute SQL supplied with a commit or replay a previewed statement.
use super::*;
use crate::ast::{ForeignKeyAction, TableConstraint, TriggerEvent};
use crate::catalog::Catalog;
use crate::v2::disk::GuardedChange;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) const MAX_STATEMENTS: usize = 32;
const REVIEW_WINDOW: Duration = Duration::from_secs(120);

/// One host decision for the transaction currently staged by the agent.
/// The two read-only snapshots follow the same table grants as the session.
/// SQL text, bound values and data in both snapshots are untrusted input.
/// Keep these values out of logs unless the host explicitly allows it.
pub struct Review<'a> {
    pub preview_id: &'a str,
    pub commit_seq: u64,
    pub affected: usize,
    /// Original statement array, including any bound values, in compact JSON.
    pub statements_json: &'a str,
    pub changes: &'a [Change],
    pub before: &'a Snapshot,
    pub after: &'a Snapshot,
    /// The earlier of the commit request deadline and the preview expiration.
    pub expires_at: Instant,
}

type Approver = Box<dyn FnMut(Review<'_>) -> bool + Send>;
struct ReviewData {
    statements_json: String,
    changes: Vec<Change>,
}
struct Pending {
    id: String,
    review: Option<ReviewData>,
    affected: usize,
    expires: Instant,
}
pub(super) struct Writer {
    db: Database,
    // Only acquire committed snapshots while handling a read. Pinning one
    // across commit would prevent reuse of obsolete pages.
    reader: Database,
    pending: Option<Pending>,
    pub(super) approve: Option<Approver>,
    compiled: super::policy::Compiled,
    committed_rows: usize,
    commit_times: Vec<Instant>,
}
impl Writer {
    pub(super) fn open(
        path: &Path,
        options: DatabaseOptions,
        policy: &Policy,
    ) -> DatabaseResult<Self> {
        let db = if policy.create {
            Database::create_new_with_options(path, options)?
        } else {
            Database::open_existing_with_options(path, options)?
        };
        db.snapshot()?.restrict_tables(&policy.tables)?;
        let compiled = super::policy::Compiled::new(policy)
            .map_err(|error| DatabaseError::new(crate::v2::ErrorKind::Sql, error.message))?;
        Ok(Self {
            reader: db.connect()?,
            db,
            pending: None,
            approve: None,
            compiled,
            committed_rows: 0,
            commit_times: Vec::new(),
        })
    }
    pub(super) fn snapshot(&self, args: Fields<'_>, policy: &Policy) -> Reply<Snapshot> {
        let mut view = if get(args, "preview_id").is_some() {
            self.check_id(args)?;
            self.db.snapshot()?
        } else {
            self.reader.snapshot()?
        };
        view.restrict_tables(&policy.tables)?;
        Ok(view)
    }
    pub(in crate::agent) fn has_preview(&self) -> bool {
        self.pending.is_some()
    }
    pub(super) fn pending_summary(&self) -> Option<(String, usize)> {
        self.pending
            .as_ref()
            .map(|pending| (pending.id.clone(), pending.affected))
    }
    pub(super) fn expire(&mut self) -> Reply<()> {
        if self
            .pending
            .as_ref()
            .is_some_and(|p| p.expires <= Instant::now())
        {
            self.discard()?;
        }
        Ok(())
    }
    pub(super) fn discard(&mut self) -> DatabaseResult<()> {
        self.pending = None;
        if self.db.in_transaction() {
            self.db.rollback()?;
        }
        Ok(())
    }
    fn check_id(&self, args: Fields<'_>) -> Reply<()> {
        let id = text(args, "preview_id")?;
        if self.pending.as_ref().is_none_or(|p| p.id != id) {
            return Err(Failure::new(
                "invalid_preview",
                "preview is absent, expired or belongs to another request",
            ));
        }
        Ok(())
    }
    pub(super) fn change(
        &mut self,
        op: &str,
        args: Fields<'_>,
        policy: &Policy,
        deadline: Instant,
    ) -> Reply<Json> {
        self.db.set_deadline(deadline);
        if op == "preview" {
            return self.preview(args, policy);
        }
        only(args, &["preview_id"])?;
        if op != "discard" && (op != "commit" || policy.access != Access::Write) {
            return Err(denied("host has not enabled commit"));
        }
        self.check_id(args)?;
        if op == "discard" {
            self.discard()?;
            return Ok(object([("discarded", Json::Bool(true))]));
        }
        if let Some(limit) = policy.max_commits_per_minute {
            self.commit_times
                .retain(|time| time.elapsed() < Duration::from_secs(60));
            if self.commit_times.len() >= limit {
                return Err(Failure::new("rate_limited", "commit rate limit exceeded"));
            }
        }
        // Consume the review handle once, even if storage reports an unknown
        // outcome. Never retry an ambiguous durable commit automatically.
        let pending = self.pending.take().expect("checked preview");
        if let Err(error) = self.check_approval(&pending, policy, deadline) {
            self.discard()?;
            return Err(error);
        }
        let receipt = match self.db.commit() {
            Ok(r) => r,
            Err(e) => {
                let _ = self.discard();
                return Err(e.into());
            }
        };
        self.committed_rows = self.committed_rows.saturating_add(pending.affected);
        self.commit_times.push(Instant::now());
        // This fixed receipt fits within the smallest permitted byte budget.
        Ok(object([
            ("commit_seq", string(receipt.commit_seq.to_string())),
            ("tx_id", string(receipt.tx_id.to_string())),
            ("affected", number(pending.affected)),
        ]))
    }
    fn check_approval(
        &mut self,
        pending: &Pending,
        policy: &Policy,
        deadline: Instant,
    ) -> Reply<()> {
        let Some(approve) = &mut self.approve else {
            return Ok(());
        };
        let Some(details) = &pending.review else {
            return Err(denied("missing preview details for host approval"));
        };
        let expires_at = deadline.min(pending.expires);
        self.db.set_deadline(expires_at);
        let mut before = self.reader.snapshot()?;
        let mut after = self.db.snapshot()?;
        for snapshot in [&mut before, &mut after] {
            snapshot.restrict_tables(&policy.tables)?;
            snapshot.set_deadline(expires_at);
        }
        let cancelled = || self.db.cancellation_token().is_cancelled();
        if cancelled() {
            return Err(Failure::new("cancelled", "commit cancelled before review"));
        }
        if !approve(Review {
            preview_id: &pending.id,
            commit_seq: before.commit_seq(),
            affected: pending.affected,
            statements_json: &details.statements_json,
            changes: &details.changes,
            before: &before,
            after: &after,
            expires_at,
        }) {
            return Err(Failure::new(
                "approval_denied",
                "host declined the transaction",
            ));
        }
        if cancelled() {
            return Err(Failure::new(
                "cancelled",
                "commit cancelled or approval expired",
            ));
        }
        Ok(())
    }
    fn preview(&mut self, args: Fields<'_>, policy: &Policy) -> Reply<Json> {
        only(args, &["statements", "commit_seq"])?;
        if self.pending.is_some() {
            return Err(Failure::new(
                "preview_pending",
                "commit or discard the pending preview first",
            ));
        }
        let statements = match get(args, "statements") {
            Some(Json::Array(v)) if (1..=MAX_STATEMENTS).contains(&v.len()) => v,
            _ => return Err(invalid("expected 1 to 32 statements")),
        };
        let base = self.reader.snapshot()?.commit_seq();
        check_sequence(args, base)?;
        self.db.begin()?;
        let violations_before = self.filter_violations()?;
        let committed = self.committed_rows;
        let result = (|| {
            let mut total = 0usize;
            let mut changes = Vec::with_capacity(statements.len());
            for (index, item) in statements.iter().enumerate() {
                let result = self
                    .stage(fields(item)?, policy, policy.max_changes - total)
                    .map_err(|mut e| {
                        e.message = format!("statement {}: {}", index + 1, e.message);
                        e
                    })?;
                total += result.affected;
                changes.push(result);
            }
            // Flush pending insert batches before any preview is reported.
            self.db.snapshot()?;
            let violations_after = self.filter_violations()?;
            for (table, count) in violations_after {
                let before = violations_before.get(&table).copied().unwrap_or(0);
                if count > before {
                    return Err(Failure::new(
                        "policy_violation",
                        format!("row in {table} does not satisfy the row policy"),
                    ));
                }
            }
            if let Some(quota) = policy.max_write_rows {
                if committed.saturating_add(total) > quota {
                    return Err(limit("write quota exceeded"));
                }
            }
            let id = next_id();
            let result = object([
                ("preview_id", string(&id)),
                ("commit_seq", string(base.to_string())),
                ("affected", number(total)),
                ("expires_in_ms", number(REVIEW_WINDOW.as_millis() as usize)),
                (
                    "statements",
                    Json::Array(changes.iter().map(Change::json).collect()),
                ),
            ]);
            if render_compact(&result).len() > policy.max_result_bytes {
                return Err(limit("preview response exceeds the byte budget"));
            }
            let review = self.approve.as_ref().map(|_| ReviewData {
                statements_json: render_compact(
                    get(args, "statements").expect("validated statements"),
                ),
                changes,
            });
            self.pending = Some(Pending {
                id,
                review,
                affected: total,
                expires: Instant::now() + REVIEW_WINDOW,
            });
            Ok(result)
        })();
        if result.is_err() {
            self.discard()?;
        }
        result
    }
    fn filter_violations(&self) -> Reply<std::collections::BTreeMap<String, u64>> {
        let mut counts = std::collections::BTreeMap::new();
        for table in self.compiled.filter_tables() {
            let Some(condition) = self.compiled.filter_negation(&table) else {
                continue;
            };
            let sql = format!(
                "SELECT COUNT(*) FROM \"{}\" WHERE {condition}",
                table.replace('"', "\"\"")
            );
            let mut cursor = self.db.query(&sql).map_err(Failure::from)?;
            let row = cursor.next().transpose().map_err(Failure::from)?;
            let count = row
                .and_then(|row| row.into_iter().next())
                .map(|value| match value {
                    Value::Integer(n) => n.max(0) as u64,
                    _ => 0,
                })
                .unwrap_or(0);
            counts.insert(table, count);
        }
        Ok(counts)
    }
    fn stage(&mut self, args: Fields<'_>, policy: &Policy, remaining: usize) -> Reply<Change> {
        only(args, &["sql", "params", "many", "expect_rows"])?;
        let original = self.db.prepare_cached(text(args, "sql")?)?;
        let p = match self.compiled.rewrite(&original.inner.statement) {
            Some(statement) => crate::PreparedStatement {
                inner: std::sync::Arc::new(crate::statement::PreparedInner {
                    sql: original.inner.sql.clone(),
                    parameters: original.inner.parameters.clone(),
                    statement,
                }),
            },
            None => original,
        };
        self.compiled.check_write(&p.inner.statement)?;
        let mut change = authorize(&p.inner.statement, policy, self.db.snapshot()?.catalog())?;
        let expected = match get(args, "expect_rows") {
            Some(Json::Int(n)) if *n >= 0 && (*n as u64) <= remaining as u64 => Some(*n as usize),
            Some(Json::Int(n)) if *n > 0 => {
                return Err(limit("expected row count exceeds remaining change budget"))
            }
            Some(_) => return Err(invalid("expect_rows must be a nonnegative integer")),
            None if matches!(change.kind, "update" | "delete") => {
                return Err(invalid("UPDATE and DELETE require expect_rows"))
            }
            None => None,
        };
        if matches!(change.kind, "update" | "delete") {
            if get(args, "many").is_some() {
                return Err(invalid("many requires a single-row INSERT without params"));
            }
            let expected = expected.expect("required above");
            let parameters = Parameters::parse(args)?;
            let bindings = match &parameters {
                Parameters::Positional(v) => {
                    crate::params::Bindings::positional(&p.inner.parameters, v)?
                }
                Parameters::Named(v) => crate::params::Bindings::named(&p.inner.parameters, v)?,
            };
            match self.db.execute_guarded(&p, &bindings, expected)? {
                GuardedChange::Applied(n) => change.affected = n,
                GuardedChange::Mismatch(n) if n > remaining => {
                    return Err(limit("change budget exceeded, narrow the predicate"))
                }
                GuardedChange::Mismatch(n) => {
                    let qualifier = if n > expected { "at least " } else { "" };
                    return Err(Failure::new(
                        "row_count_mismatch",
                        format!("expected {expected} matched rows, got {qualifier}{n}"),
                    ));
                }
            }
            return Ok(change);
        }
        // Plain INSERT VALUES either inserts all rows or fails. CREATE
        // statements have no affected rows. Reject impossible counts before
        // evaluating SQL and retain the actual count check below.
        let verify_count = |actual: usize| -> Reply<()> {
            if let Some(n) = expected.filter(|&n| n != actual) {
                return Err(Failure::new(
                    "row_count_mismatch",
                    format!("expected {n} affected rows, got {actual}"),
                ));
            }
            Ok(())
        };
        let mut execute = |params: Parameters<'_>| -> Reply<()> {
            let result = match params {
                Parameters::Positional(v) => self.db.execute_prepared(&p, &v)?,
                Parameters::Named(v) => self.db.execute_prepared_named(&p, &v)?,
            };
            let crate::QueryResult::Command { affected, .. } = result else {
                return Err(denied("expected a change count"));
            };
            change.affected = change.affected.saturating_add(affected);
            if change.affected > remaining {
                return Err(limit("change budget exceeded; narrow the predicate"));
            }
            Ok(())
        };
        if let Some(many) = get(args, "many") {
            if get(args, "params").is_some()
                || !matches!(&p.inner.statement, Statement::Insert { rows, .. } if rows.len() == 1)
            {
                return Err(invalid("many requires a single-row INSERT without params"));
            }
            let Json::Array(batch) = many else {
                return Err(invalid("many must be an array of parameter sets"));
            };
            if batch.is_empty() {
                return Err(invalid("many cannot be empty"));
            }
            if batch.len() > remaining {
                return Err(limit("batch exceeds the change budget"));
            }
            verify_count(batch.len())?;
            for values in batch {
                execute(Parameters::values(Some(values))?)?;
            }
        } else {
            let rows = match &p.inner.statement {
                Statement::Insert { rows, .. } => rows.len(),
                _ => 0,
            };
            if rows > remaining {
                return Err(limit("INSERT exceeds the change budget"));
            }
            verify_count(rows)?;
            execute(Parameters::parse(args)?)?;
        }
        verify_count(change.affected)?;
        Ok(change)
    }
}

/// Correlation only. The host's access level determines permission to commit.
fn next_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    format!(
        "{:x}-{t:x}-{:x}",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    )
}
/// Effect of an authorized statement, in the order it was staged.
pub struct Change {
    /// One of `insert`, `update`, `delete`, `create_table` or `create_index`.
    pub kind: &'static str,
    pub table: String,
    pub affected: usize,
}
impl Change {
    fn json(&self) -> Json {
        object([
            ("kind", string(self.kind)),
            ("table", string(&self.table)),
            ("affected", number(self.affected)),
        ])
    }
}
fn authorize(statement: &Statement, policy: &Policy, catalog: &Catalog) -> Reply<Change> {
    let (kind, target) =
        match statement {
            Statement::Insert {
                table,
                or_conflict: None,
                on_conflict: None,
                returning,
                ..
            } if returning.is_empty() => ("insert", table),
            Statement::Update {
                table,
                from: None,
                where_clause: Some(_),
                returning,
                limit: None,
                offset: None,
                order_by,
                ..
            } if returning.is_empty() && order_by.is_empty() => ("update", table),
            Statement::Delete {
                table,
                where_clause: Some(_),
                returning,
                limit: None,
                offset: None,
                order_by,
                ..
            } if returning.is_empty() && order_by.is_empty() => ("delete", table),
            Statement::CreateTable {
                name,
                temporary: false,
                ..
            }
            | Statement::CreateConstrainedTable {
                name,
                temporary: false,
                ..
            } if policy.allow_schema => ("create_table", name),
            Statement::CreateIndex { table, .. } if policy.allow_schema => ("create_index", table),
            _ => return Err(denied(
                "expected plain INSERT VALUES, UPDATE or DELETE with WHERE, or a permitted CREATE",
            )),
        };
    if policy.insert_only && kind != "insert" {
        return Err(denied("host permits only INSERT VALUES"));
    }
    if target.contains('.') || !policy.permits_write(target) {
        return Err(denied("expected an unqualified, permitted base table"));
    }
    if crate::query::contains_subquery(statement) {
        return Err(denied("write expressions cannot contain subqueries"));
    }
    let table = target.to_ascii_lowercase();
    if kind != "create_table" && !catalog.tables.contains_key(&table) {
        return Err(denied("expected a permitted base table"));
    }
    // Command counts omit trigger writes and cascading references. Disallow
    // the corresponding actions instead of reporting an incomplete preview.
    for trigger in catalog
        .triggers
        .values()
        .filter(|t| t.table.eq_ignore_ascii_case(&table))
    {
        if matches!(
            (kind, &trigger.event),
            ("insert", TriggerEvent::Insert)
                | ("update", TriggerEvent::Update(_))
                | ("delete", TriggerEvent::Delete)
        ) {
            return Err(denied("target has a trigger for this operation"));
        }
    }
    if matches!(kind, "delete" | "update") {
        for constraint in catalog.constraints.values().flatten() {
            if let TableConstraint::ForeignKey {
                referenced_table,
                on_delete,
                on_update,
                ..
            } = crate::constraints::inner(constraint)
            {
                let action = if kind == "delete" {
                    on_delete
                } else {
                    on_update
                };
                if Catalog::bare_table_name(referenced_table) == table
                    && !matches!(
                        action,
                        ForeignKeyAction::NoAction | ForeignKeyAction::Restrict
                    )
                {
                    return Err(denied("target has a cascading reference action"));
                }
            }
        }
    }
    Ok(Change {
        kind,
        table,
        affected: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cancellation_during_host_review_discards_the_pending_transaction() {
        use std::sync::{Arc, Mutex};
        let dir = std::env::temp_dir().join(format!("rusql-review-cancel-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("db");
        let policy = Policy {
            access: Access::Write,
            create: true,
            allow_schema: true,
            ..Default::default()
        };
        let token = Arc::new(Mutex::new(crate::CancellationToken::new()));
        let cancel = Arc::clone(&token);
        let mut session = Session::open_reviewed(&path, policy, move |_| {
            cancel.lock().unwrap().cancel();
            true
        })
        .unwrap();
        *token.lock().unwrap() = session.interrupt.clone();
        let preview = session
            .handle(r#"{"op":"preview","statements":[{"sql":"CREATE TABLE transient(n INT)"}]}"#);
        let Source::Writer(w) = &session.source else {
            panic!("expected a writer")
        };
        let id = &w.pending.as_ref().unwrap_or_else(|| panic!("{preview}")).id;
        let commit = format!(r#"{{"op":"commit","preview_id":"{id}"}}"#);
        assert!(session.handle(&commit).contains("cancelled"));
        session.interrupt.reset();
        assert!(session.handle(&commit).contains("invalid_preview"));
        assert!(!session.handle(r#"{"op":"schema"}"#).contains("transient"));
        drop(session);
        assert_eq!(Database::open_read_only(path).unwrap().commit_seq(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn expired_preview_is_discarded_before_commit_or_the_next_query() {
        let dir = std::env::temp_dir().join(format!("rusql-preview-expiry-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("db");
        let policy = Policy {
            access: Access::Write,
            create: true,
            allow_schema: true,
            ..Default::default()
        };
        let mut session = Session::open(&path, policy).unwrap();
        let preview = session
            .handle(r#"{"op":"preview","statements":[{"sql":"CREATE TABLE transient(n INT)"}]}"#);
        let Source::Writer(w) = &mut session.source else {
            panic!("expected a writer")
        };
        let p = w.pending.as_mut().unwrap_or_else(|| panic!("{preview}"));
        p.expires = Instant::now();
        let commit = format!(r#"{{"op":"commit","preview_id":"{}"}}"#, p.id);
        assert!(session.handle(&commit).contains("invalid_preview"));
        assert!(!session.handle(r#"{"op":"schema"}"#).contains("transient"));
        drop(session);
        assert_eq!(Database::open_read_only(path).unwrap().commit_seq(), 0);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
