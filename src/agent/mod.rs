//! Local, bounded SQL tools for agents. One session owns one host-selected
//! database. Requests carry values and SQL, never a file path or permissions.
mod schema;
mod wire;
mod write;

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
    /// Empty grants reads of the whole database. Listing base tables hides
    /// views, unlisted tables, and references to other tables from SQL binding.
    pub tables: Vec<String>,
    pub max_rows: usize,
    /// Cap the compact JSON result, including column names and escaped text.
    pub max_result_bytes: usize,
    pub max_steps: u64,
    /// Cooperative deadline checked during SQL work, excluding blocked I/O.
    pub timeout: Duration,
}
impl Default for Policy {
    fn default() -> Self {
        Self {
            access: Access::ReadOnly,
            allow_schema: false,
            create: false,
            max_changes: 100,
            tables: Vec::new(),
            max_rows: 100,
            max_result_bytes: 256 * 1024,
            max_steps: 1_000_000,
            timeout: Duration::from_secs(5),
        }
    }
}
impl Policy {
    fn options(&self) -> DatabaseResult<DatabaseOptions> {
        if self.create && (self.access != Access::Write || !self.allow_schema) {
            return Err(DatabaseError::new(
                ErrorKind::Sql,
                "--create requires --allow-write and --allow-schema",
            ));
        }
        if self.allow_schema && (self.access == Access::ReadOnly || !self.tables.is_empty()) {
            return Err(DatabaseError::new(
                ErrorKind::Sql,
                "--allow-schema requires preview or write access without --table",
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
}
enum Source {
    Reader(Box<Snapshot>),
    Writer(Box<write::Writer>),
}
impl Session {
    pub fn open(path: impl AsRef<Path>, policy: Policy) -> DatabaseResult<Self> {
        let options = policy.options()?;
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
        })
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
    pub fn serve(&mut self, input: impl BufRead, output: impl Write) -> io::Result<()> {
        self.serve_with(input, output, |session, request| {
            Some(session.respond(request))
        })
    }
    fn serve_with(
        &mut self,
        mut input: impl BufRead,
        mut output: impl Write,
        mut handle: impl FnMut(&mut Self, Reply<Json>) -> Option<String>,
    ) -> io::Result<()> {
        let result = (|| {
            let mut buf = Vec::new();
            while frame(&mut input, &mut buf)? {
                let reply = if buf.len() > MAX_INPUT {
                    Err(limit("request exceeds 256 KiB"))
                } else {
                    std::str::from_utf8(&buf)
                        .map_err(|_| Failure::new("invalid_json", "expected UTF-8"))
                        .and_then(parse)
                };
                if let Some(response) = handle(self, reply) {
                    writeln!(output, "{response}")?;
                    output.flush()?;
                }
            }
            Ok(())
        })();
        // The host may reuse this Session for a later client. A disconnected
        // client's unpublished changes must never transfer to the next one.
        if let Source::Writer(w) = &mut self.source {
            w.discard().map_err(io::Error::other)?;
        }
        result
    }
    fn dispatch(&mut self, op: &str, args: Fields<'_>) -> Reply<Json> {
        let deadline = Instant::now() + self.policy.timeout;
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
        let mut result = match op {
            "schema" => self.schema(&snapshot, args)?,
            "query" | "explain" => self.read(&snapshot, op, args)?,
            _ => return Err(denied("operation is unavailable for this session")),
        };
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
    fn read(&mut self, snapshot: &Snapshot, op: &str, args: Fields<'_>) -> Reply<Json> {
        only(args, &["sql", "params", "max_rows", "preview_id"])?;
        let cap = positive(args, "max_rows", self.policy.max_rows)?;
        let sql = text(args, "sql")?;
        let mut p = self.prepare(snapshot, sql)?;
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
