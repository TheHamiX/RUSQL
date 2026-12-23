//! Writes stay in one unpublished transaction between preview and commit.
//! Never execute SQL supplied with a commit or replay a previewed statement.
use super::*;
use crate::ast::{ForeignKeyAction, TableConstraint, TriggerEvent};
use crate::catalog::Catalog;
use crate::v2::disk::GuardedChange;
use std::sync::atomic::{AtomicU64, Ordering};

pub(super) const MAX_STATEMENTS: usize = 32;
const REVIEW_WINDOW: Duration = Duration::from_secs(120);

struct Pending {
    id: String,
    affected: usize,
    expires: Instant,
}
pub(super) struct Writer {
    db: Database,
    // Only acquire committed snapshots while handling a read. Pinning one
    // across commit would prevent reuse of obsolete pages.
    reader: Database,
    pending: Option<Pending>,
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
        Ok(Self {
            reader: db.connect()?,
            db,
            pending: None,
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
        // Consume the review handle once, even if storage reports an unknown
        // outcome. Never retry an ambiguous durable commit automatically.
        let pending = self.pending.take().expect("checked preview");
        let receipt = match self.db.commit() {
            Ok(r) => r,
            Err(e) => {
                let _ = self.discard();
                return Err(e.into());
            }
        };
        // This fixed receipt fits within the smallest permitted byte budget.
        Ok(object([
            ("commit_seq", string(receipt.commit_seq.to_string())),
            ("tx_id", string(receipt.tx_id.to_string())),
            ("affected", number(pending.affected)),
        ]))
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
        let result = (|| {
            let mut total = 0usize;
            let mut details = Vec::new();
            for (index, item) in statements.iter().enumerate() {
                let result = self
                    .stage(fields(item)?, policy, policy.max_changes - total)
                    .map_err(|mut e| {
                        e.message = format!("statement {}: {}", index + 1, e.message);
                        e
                    })?;
                total += result.count;
                details.push(result.json());
            }
            // Flush pending insert batches before any preview is reported.
            self.db.snapshot()?;
            let id = next_id();
            let result = object([
                ("preview_id", string(&id)),
                ("commit_seq", string(base.to_string())),
                ("affected", number(total)),
                ("expires_in_ms", number(REVIEW_WINDOW.as_millis() as usize)),
                ("statements", Json::Array(details)),
            ]);
            if render_compact(&result).len() > policy.max_result_bytes {
                return Err(limit("preview response exceeds the byte budget"));
            }
            self.pending = Some(Pending {
                id,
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
    fn stage(&mut self, args: Fields<'_>, policy: &Policy, remaining: usize) -> Reply<Change> {
        only(args, &["sql", "params", "many", "expect_rows"])?;
        let p = self.db.prepare_cached(text(args, "sql")?)?;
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
                GuardedChange::Applied(n) => change.count = n,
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
            change.count = change.count.saturating_add(affected);
            if change.count > remaining {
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
        verify_count(change.count)?;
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
struct Change {
    kind: &'static str,
    table: String,
    count: usize,
}
impl Change {
    fn json(&self) -> Json {
        object([
            ("kind", string(self.kind)),
            ("table", string(&self.table)),
            ("affected", number(self.count)),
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
        count: 0,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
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
