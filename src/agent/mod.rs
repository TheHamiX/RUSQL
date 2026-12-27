//! Local, bounded SQL tools for agents. One session owns one host-selected
//! database. Requests carry values and SQL, never a file path or permissions.
mod mcp;
mod policy;
mod schema;
mod wire;
mod write;

pub use write::{Change, Review};

/// Declarative row filter for one table. The predicate is a SQL boolean
/// expression over that table's columns, applied to reads and checked on writes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RowFilter {
    pub table: String,
    pub predicate: String,
}

/// Column visibility policy. `mask = None` hides the column from results and
/// `SELECT *`; `Some(value)` replaces its returned value.
#[derive(Clone, Debug)]
pub struct ColumnPolicy {
    pub table: String,
    pub column: String,
    pub mask: Option<Value>,
}

/// One session audit record for a processed operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionAudit {
    pub operation: String,
    pub ok: bool,
    pub detail: String,
}

/// Version of the newline-delimited JSON wire protocol and MCP tool schema.
pub const API_VERSION: &str = "1";

use crate::{
    ast::Statement,
    json::{render_compact, Json},
    statement_cache::StatementCache,
    v2::{disk::Cursor, disk_query::DiskRead, ErrorKind, Snapshot},
    Database, DatabaseError, DatabaseOptions, DatabaseResult, ExecutionLimits, PreparedStatement,
    QueryLimits, Value,
};
use std::{
    io::{self, BufRead, Write},
    path::Path,
    time::{Duration, Instant},
};
use wire::*;

/// Preview and write modes require exclusive access. A preview-only host
/// can evaluate a batch but cannot publish a new database root.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Access {
    #[default]
    ReadOnly,
    PreviewOnly,
    Write,
}
impl Access {
    fn label(self) -> &'static str {
        match self {
            Self::ReadOnly => "read_only",
            Self::PreviewOnly => "preview_only",
            Self::Write => "write",
        }
    }
}

/// Permissions and budgets are chosen by the host before accepting input.
#[derive(Clone, Debug)]
pub struct Policy {
    pub access: Access,
    /// Grant additive CREATE TABLE and CREATE INDEX only.
    pub allow_schema: bool,
    /// Require a new database at this path. Existing files are never adopted.
    pub create: bool,
    /// Maximum combined number of changed rows across one preview.
    pub max_changes: usize,
    /// Readable base tables, plus any listed in `write_tables`. If both lists
    /// are empty, reads include the whole database. Otherwise hide views,
    /// unlisted tables and references to other tables from SQL binding.
    pub tables: Vec<String>,
    /// When nonempty, only these base tables may be changed. Otherwise write
    /// and preview sessions can change any visible base table.
    pub write_tables: Vec<String>,
    /// Limit changes to plain INSERT VALUES, including parameter batches.
    pub insert_only: bool,
    pub max_rows: usize,
    /// Cap the compact JSON result, including column names and escaped text.
    pub max_result_bytes: usize,
    pub max_steps: u64,
    /// Cooperative deadline checked during SQL work, excluding blocked I/O.
    pub timeout: Duration,
    /// Declarative row filters applied to reads and verified on writes.
    pub row_filters: Vec<RowFilter>,
    /// Hidden or masked columns.
    pub column_policies: Vec<ColumnPolicy>,
    /// Maximum total rows changed by committed previews in this session.
    pub max_write_rows: Option<usize>,
    /// Maximum commits per rolling minute in this session.
    pub max_commits_per_minute: Option<usize>,
    /// Wall-clock deadline measured from session open.
    pub session_timeout: Option<Duration>,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            access: Access::ReadOnly,
            allow_schema: false,
            create: false,
            max_changes: 100,
            tables: Vec::new(),
            write_tables: Vec::new(),
            insert_only: false,
            max_rows: 100,
            max_result_bytes: 256 * 1024,
            max_steps: 1_000_000,
            timeout: Duration::from_secs(5),
            row_filters: Vec::new(),
            column_policies: Vec::new(),
            max_write_rows: None,
            max_commits_per_minute: None,
            session_timeout: None,
        }
    }
}
impl Policy {
    fn permits_write(&self, table: &str) -> bool {
        let names = if self.write_tables.is_empty() {
            &self.tables
        } else {
            &self.write_tables
        };
        self.access != Access::ReadOnly
            && (names.is_empty() || names.iter().any(|name| name.eq_ignore_ascii_case(table)))
    }
    fn options(&self) -> DatabaseResult<DatabaseOptions> {
        if self.access == Access::ReadOnly && (self.insert_only || !self.write_tables.is_empty()) {
            return Err(DatabaseError::new(
                ErrorKind::Sql,
                "--insert-only and --write-table require preview or write access",
            ));
        }
        if self.create && (self.access != Access::Write || !self.allow_schema) {
            return Err(DatabaseError::new(
                ErrorKind::Sql,
                "--create requires --allow-write and --allow-schema",
            ));
        }
        if self.allow_schema
            && (self.access == Access::ReadOnly
                || !self.tables.is_empty()
                || !self.write_tables.is_empty()
                || self.insert_only)
        {
            return Err(DatabaseError::new(
                ErrorKind::Sql,
                "--allow-schema requires preview or write access without table or insert restrictions",
            ));
        }
        if self.max_write_rows == Some(0)
            || self.max_commits_per_minute == Some(0)
            || self.session_timeout.is_some_and(|timeout| {
                timeout < Duration::from_millis(1) || timeout > Duration::from_secs(86_400)
            })
        {
            return Err(DatabaseError::new(
                ErrorKind::ResourceLimit,
                "agent quotas require positive row/commit limits and a 1..86400000ms session timeout",
            ));
        }
        if !(1..=10000).contains(&self.max_changes) {
            return Err(DatabaseError::new(
                ErrorKind::ResourceLimit,
                "--max-changes must be in 1..10000",
            ));
        }
        if !(1..=10000).contains(&self.max_rows)
            || !(256..=16 * 1024 * 1024).contains(&self.max_result_bytes)
            || self.max_steps == 0
            || self.timeout < Duration::from_millis(1)
            || self.timeout > Duration::from_secs(300)
        {
            return Err(DatabaseError::new(ErrorKind::ResourceLimit,
                "agent limits require 1..10000 rows, 256..16777216 result bytes, positive steps and 1..300000 timeout milliseconds"));
        }
        let mut options = DatabaseOptions {
            execution_limits: ExecutionLimits {
                max_output_rows: self.max_rows,
                max_output_bytes: self.max_result_bytes,
                max_work_steps: self.max_steps,
            },
            query_limits: QueryLimits::default(),
            ..DatabaseOptions::default()
        };
        options.limits.max_sql_bytes = 64 * 1024;
        Ok(options)
    }
}

#[derive(Debug)]
struct Failure {
    code: &'static str,
    message: String,
    tx_id: Option<u64>,
}
type Reply<T> = std::result::Result<T, Failure>;
fn invalid(message: impl Into<String>) -> Failure {
    Failure::new("invalid_request", message)
}
fn limit(message: impl Into<String>) -> Failure {
    Failure::new("limit_exceeded", message)
}
fn denied(message: impl Into<String>) -> Failure {
    Failure::new("not_allowed", message)
}
impl Failure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            tx_id: None,
        }
    }
    fn json(&self) -> Json {
        let mut fields = vec![
            ("code".into(), string(self.code)),
            (
                "message".into(),
                string(self.message.chars().take(512).collect::<String>()),
            ),
            (
                "retryable".into(),
                Json::Bool(matches!(self.code, "busy" | "retry_conflict")),
            ),
        ];
        if let Some(id) = self.tx_id {
            fields.push(("tx_id".into(), string(id.to_string())));
        }
        Json::Object(fields)
    }
}
impl From<DatabaseError> for Failure {
    fn from(error: DatabaseError) -> Self {
        let code = match error.kind {
            ErrorKind::Sql
                if error.message.contains("limit exceeded")
                    || error.message.contains("exceeds byte limit") =>
            {
                "limit_exceeded"
            }
            ErrorKind::Sql if error.message == "execution cancelled" => "cancelled",
            ErrorKind::Sql => "sql_error",
            ErrorKind::NotCommitted => "not_committed",
            ErrorKind::OutcomeUnknown => "outcome_unknown",
            ErrorKind::RetryConflict => "retry_conflict",
            ErrorKind::Busy => "busy",
            ErrorKind::Corruption => "corruption",
            ErrorKind::ResourceLimit => "limit_exceeded",
        };
        Self {
            code,
            message: error.message,
            tx_id: error.tx_id,
        }
    }
}
impl From<crate::Error> for Failure {
    fn from(error: crate::Error) -> Self {
        DatabaseError::from(error).into()
    }
}

/// One persistent connection. Statement syntax and disk pages are reused
/// across requests. The host can pass a single JSON object to [`Self::handle`]
/// or serve newline-delimited JSON with [`Self::serve`].
pub struct Session {
    policy: Policy,
    source: Source,
    cache: StatementCache,
    interrupt: crate::CancellationToken,
    compiled: policy::Compiled,
    opened: Instant,
    audit: Vec<SessionAudit>,
}
enum Source {
    Reader(Box<Snapshot>),
    Writer(Box<write::Writer>),
}
impl Session {
    pub fn open(path: impl AsRef<Path>, mut policy: Policy) -> DatabaseResult<Self> {
        let options = policy.options()?;
        let compiled = policy::Compiled::new(&policy)
            .map_err(|error| DatabaseError::new(ErrorKind::Sql, error.message))?;
        // A write grant includes read access to that target. Apply the same
        // union to discovery, ordinary queries and uncommitted previews.
        policy.tables.extend_from_slice(&policy.write_tables);
        let interrupt = options.cancellation.clone();
        let source = if policy.access == Access::ReadOnly {
            let mut snapshot = Database::open_read_only_with_options(path, options)?;
            snapshot.restrict_tables(&policy.tables)?;
            Source::Reader(Box::new(snapshot))
        } else {
            Source::Writer(Box::new(write::Writer::open(
                path.as_ref(),
                options,
                &policy,
            )?))
        };
        Ok(Self {
            policy,
            source,
            cache: StatementCache::default(),
            interrupt,
            compiled,
            opened: Instant::now(),
            audit: Vec::new(),
        })
    }
    /// Audit log of operations processed by this session.
    pub fn audit_log(&self) -> &[SessionAudit] {
        &self.audit
    }
    /// Open a write session with a mandatory trusted host decision on each commit.
    /// The same check applies to `handle`, JSON lines and MCP. A denied decision
    /// consumes the preview and rolls it back. The callback runs synchronously
    /// and must finish within the request timeout and the preview window.
    /// Use a separate trusted channel when a human makes the decision.
    pub fn open_reviewed(
        path: impl AsRef<Path>,
        policy: Policy,
        approve: impl FnMut(Review<'_>) -> bool + Send + 'static,
    ) -> DatabaseResult<Self> {
        if policy.access != Access::Write {
            return Err(DatabaseError::new(
                ErrorKind::Sql,
                "host approval requires write access",
            ));
        }
        let mut session = Self::open(path, policy)?;
        let Source::Writer(writer) = &mut session.source else {
            unreachable!("write policy requires a writer");
        };
        writer.approve = Some(Box::new(approve));
        Ok(session)
    }
    fn approval_required(&self) -> bool {
        matches!(&self.source, Source::Writer(w) if w.approve.is_some())
    }
    /// Process one strict JSON request. Errors are machine-readable and do not
    /// end the session. SQL values in results must be treated as untrusted data.
    pub fn handle(&mut self, request: &str) -> String {
        self.respond(parse(request))
    }
    fn respond(&mut self, request: Reply<Json>) -> String {
        let mut id = Json::Null;
        let reply = request.and_then(|request| {
            let args = fields(&request)?;
            if let Some(value) = get(args, "id") {
                if !valid_id(value) {
                    return Err(invalid("id must be an integer or a short string"));
                }
                id = value.clone();
            }
            let op = text(args, "op")?;
            let args = args
                .iter()
                .filter(|(k, _)| k != "op" && k != "id")
                .cloned()
                .collect::<Vec<_>>();
            self.dispatch(op, &args)
        });
        render_compact(&envelope(id, reply))
    }
    /// Flush exactly one response per input line and stop at EOF.
    pub fn serve(&mut self, mut input: impl BufRead, mut output: impl Write) -> io::Result<()> {
        let result = (|| {
            let mut buf = Vec::new();
            while let Some(request) = read_message(&mut input, &mut buf)? {
                writeln!(output, "{}", self.respond(request))?;
                output.flush()?;
            }
            Ok(())
        })();
        self.disconnect()?;
        result
    }
    fn disconnect(&mut self) -> io::Result<()> {
        self.interrupt.reset();
        if let Source::Writer(w) = &mut self.source {
            w.discard().map_err(io::Error::other)?;
        }
        Ok(())
    }
    fn dispatch(&mut self, op: &str, args: Fields<'_>) -> Reply<Json> {
        let result = self.dispatch_inner(op, args);
        let detail = match &result {
            Ok(_) => String::new(),
            Err(error) => error.code.to_string(),
        };
        self.audit.push(SessionAudit {
            operation: op.to_string(),
            ok: result.is_ok(),
            detail,
        });
        result
    }
    fn dispatch_inner(&mut self, op: &str, args: Fields<'_>) -> Reply<Json> {
        let session_deadline = self
            .policy
            .session_timeout
            .map(|timeout| self.opened + timeout);
        if session_deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(Failure::new(
                "deadline_exceeded",
                "session wall-clock deadline reached",
            ));
        }
        let deadline = session_deadline.map_or(
            Instant::now() + self.policy.timeout,
            |session| (Instant::now() + self.policy.timeout).min(session),
        );
        let mut snapshot = match &mut self.source {
            Source::Reader(s) => {
                if get(args, "preview_id").is_some() {
                    return Err(denied("this session has no previews"));
                }
                s.as_ref().clone()
            }
            Source::Writer(w) => {
                w.expire()?;
                if matches!(op, "preview" | "commit" | "discard") {
                    return w.change(op, args, &self.policy, deadline);
                }
                w.snapshot(args, &self.policy)?
            }
        };
        snapshot.set_deadline(deadline);
        check_sequence(args, snapshot.commit_seq())?;
        let mut result = match op {
            "schema" => self.schema(&snapshot, args)?,
            "schema_context" => self.schema_context(&snapshot, args)?,
            "counters" => {
                only(args, &["commit_seq", "preview_id"])?;
                let stats = snapshot.resource_stats();
                object([
                    ("api_version", string(API_VERSION)),
                    ("commit_seq", string(snapshot.commit_seq().to_string())),
                    (
                        "cache_bytes",
                        number(usize::try_from(stats.cache_bytes).unwrap_or(usize::MAX)),
                    ),
                    (
                        "cache_peak_bytes",
                        number(usize::try_from(stats.cache_peak_bytes).unwrap_or(usize::MAX)),
                    ),
                    ("cached_pages", number(stats.cached_pages)),
                    ("free_pages", number(stats.free_pages)),
                    (
                        "spill_file_bytes",
                        number(usize::try_from(stats.spill_file_bytes).unwrap_or(usize::MAX)),
                    ),
                    (
                        "temp_dir_bytes",
                        number(usize::try_from(stats.temp_dir_bytes).unwrap_or(usize::MAX)),
                    ),
                ])
            }
            "query" | "explain" => self.read(&snapshot, op, args)?,
            "analyze" => self.analyze(&snapshot, args)?,
            _ => return Err(denied("operation is unavailable for this session")),
        };
        self.compiled.apply_result(&mut result);
        if let (Some(id), Json::Object(fields)) = (get(args, "preview_id"), &mut result) {
            fields.push(("preview_id".into(), id.clone()));
            fields.push(("committed".into(), Json::Bool(false)));
        }
        if render_compact(&result).len() > self.policy.max_result_bytes {
            return Err(limit(
                "result exceeds the JSON byte budget; narrow the selection",
            ));
        }
        Ok(result)
    }
    fn prepare(&mut self, snapshot: &Snapshot, sql: &str) -> Reply<PreparedStatement> {
        if let Some(p) = self.cache.get(sql) {
            return Ok(p);
        }
        let p = snapshot.prepare(sql)?;
        self.cache.insert(p.clone());
        Ok(p)
    }
    fn analyze(&mut self, snapshot: &Snapshot, args: Fields<'_>) -> Reply<Json> {
        only(
            args,
            &["sql", "params", "max_rows", "preview_id", "commit_seq"],
        )?;
        let sql = text(args, "sql")?;
        let mut prepared = self.prepare(snapshot, sql)?;
        if let Some(statement) = self.compiled.rewrite(&prepared.inner.statement) {
            prepared = PreparedStatement {
                inner: std::sync::Arc::new(crate::statement::PreparedInner {
                    sql: prepared.inner.sql.clone(),
                    parameters: prepared.inner.parameters.clone(),
                    statement,
                }),
            };
        }
        if !allows_read(&prepared.inner.statement) {
            return Err(denied(
                "expected one SELECT, WITH query or VALUES statement",
            ));
        }
        let params = Parameters::parse(args)?;
        let bindings = match &params {
            Parameters::Positional(v) => {
                crate::params::Bindings::positional(&prepared.inner.parameters, v)?
            }
            Parameters::Named(v) => {
                crate::params::Bindings::named(&prepared.inner.parameters, v)?
            }
        };
        let analysis =
            crate::analysis::analyze_bound(snapshot, &prepared.inner.statement, &bindings)?;
        Ok(analysis.json())
    }
    fn read(&mut self, snapshot: &Snapshot, op: &str, args: Fields<'_>) -> Reply<Json> {
        only(
            args,
            &["sql", "params", "max_rows", "preview_id", "commit_seq"],
        )?;
        let cap = positive(args, "max_rows", self.policy.max_rows)?;
        let sql = text(args, "sql")?;
        let mut p = self.prepare(snapshot, sql)?;
        if let Some(statement) = self.compiled.rewrite(&p.inner.statement) {
            p = PreparedStatement {
                inner: std::sync::Arc::new(crate::statement::PreparedInner {
                    sql: p.inner.sql.clone(),
                    parameters: p.inner.parameters.clone(),
                    statement,
                }),
            };
        }
        if !allows_read(&p.inner.statement) {
            return Err(denied(
                "expected one SELECT, WITH query or VALUES statement",
            ));
        }
        if op == "explain" {
            // Validate the original AST before wrapping it. No raw statement
            // fragments are concatenated and parameters retain their slots.
            p = PreparedStatement {
                inner: std::sync::Arc::new(crate::statement::PreparedInner {
                    sql: p.inner.sql.clone(),
                    parameters: p.inner.parameters.clone(),
                    statement: Statement::Explain {
                        query_plan: true,
                        statement: Box::new(p.inner.statement.clone()),
                    },
                }),
            };
        }
        let params = Parameters::parse(args)?;
        let bindings = match &params {
            Parameters::Positional(v) => {
                crate::params::Bindings::positional(&p.inner.parameters, v)?
            }
            Parameters::Named(v) => crate::params::Bindings::named(&p.inner.parameters, v)?,
        };
        // Probe one extra result to distinguish a complete response from a prefix.
        let cursor = snapshot.query_bound(&p.inner.statement, &bindings, Some(cap + 1))?;
        rows(
            cursor,
            cap,
            self.policy.max_result_bytes,
            snapshot.commit_seq(),
        )
    }
}

fn check_sequence(args: Fields<'_>, current: u64) -> Reply<()> {
    if get(args, "commit_seq").is_some() && text(args, "commit_seq")? != current.to_string() {
        return Err(Failure::new(
            "stale_snapshot",
            "commit sequence changed, read the current state before continuing",
        ));
    }
    Ok(())
}

fn allows_read(statement: &Statement) -> bool {
    match statement {
        Statement::Select(_) | Statement::CompoundSelect(_) | Statement::Values { .. } => true,
        Statement::Derived(q) => allows_read(q),
        Statement::With { ctes, body } | Statement::WithRecursive { ctes, body } => {
            ctes.iter().all(|cte| allows_read(&cte.query)) && allows_read(body)
        }
        _ => false,
    }
}
fn rows(cursor: Cursor, cap: usize, max_bytes: usize, seq: u64) -> Reply<Json> {
    let columns = strings(cursor.columns());
    let mut bytes = render_compact(&columns).len();
    let mut rows = Vec::new();
    let mut truncated = false;
    for row in cursor {
        let row = row?;
        if rows.len() == cap {
            truncated = true;
            break;
        }
        if row.len() > max_bytes || row.iter().any(|v| v.payload_bytes() > max_bytes) {
            return Err(limit(
                "row exceeds the JSON byte budget; project fewer or shorter values",
            ));
        }
        let value = Json::Array(row.iter().map(json_value).collect::<Reply<_>>()?);
        bytes = bytes.saturating_add(render_compact(&value).len() + 1);
        if bytes > max_bytes {
            return Err(limit(
                "result exceeds the JSON byte budget; select fewer rows",
            ));
        }
        rows.push(value);
    }
    Ok(object([
        ("commit_seq", string(seq.to_string())),
        ("columns", columns),
        ("row_count", number(rows.len())),
        ("rows", Json::Array(rows)),
        ("truncated", Json::Bool(truncated)),
    ]))
}
fn envelope(id: Json, reply: Reply<Json>) -> Json {
    match reply {
        Ok(value) => object([("id", id), ("ok", Json::Bool(true)), ("result", value)]),
        Err(e) => object([("id", id), ("ok", Json::Bool(false)), ("error", e.json())]),
    }
}
