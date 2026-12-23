//! Local, bounded SQL tools for agents. One session owns one host-selected
//! database. Requests carry values and SQL, never a file path or permissions.
mod schema;
mod wire;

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

/// Permissions and budgets are chosen by the host before accepting input.
#[derive(Clone, Debug)]
pub struct Policy {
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
        if !(1..=10000).contains(&self.max_rows)
            || !(256..=16 * 1024 * 1024).contains(&self.max_result_bytes)
            || self.max_steps == 0
            || self.timeout.is_zero()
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
    snapshot: Snapshot,
    cache: StatementCache,
}
impl Session {
    pub fn open(path: impl AsRef<Path>, policy: Policy) -> DatabaseResult<Self> {
        let mut snapshot = Database::open_read_only_with_options(path, policy.options()?)?;
        snapshot.restrict_tables(&policy.tables)?;
        Ok(Self {
            policy,
            snapshot,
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
    pub fn serve(&mut self, mut input: impl BufRead, mut output: impl Write) -> io::Result<()> {
        let mut buf = Vec::new();
        while frame(&mut input, &mut buf)? {
            let reply = if buf.len() > MAX_INPUT {
                Err(limit("request exceeds 256 KiB"))
            } else {
                std::str::from_utf8(&buf)
                    .map_err(|_| Failure::new("invalid_json", "expected UTF-8"))
                    .and_then(parse)
            };
            writeln!(output, "{}", self.respond(reply))?;
            output.flush()?;
        }
        Ok(())
    }
    fn dispatch(&mut self, op: &str, args: Fields<'_>) -> Reply<Json> {
        self.snapshot
            .set_deadline(Instant::now() + self.policy.timeout);
        let result = match op {
            "schema" => self.schema(args)?,
            "query" | "explain" => self.read(op, args)?,
            _ => return Err(denied("available operations: schema, query, explain")),
        };
        if render_compact(&result).len() > self.policy.max_result_bytes {
            return Err(limit(
                "result exceeds the JSON byte budget; narrow the selection",
            ));
        }
        Ok(result)
    }
    fn prepare(&mut self, sql: &str) -> Reply<PreparedStatement> {
        if let Some(p) = self.cache.get(sql) {
            return Ok(p);
        }
        let p = self.snapshot.prepare(sql)?;
        self.cache.insert(p.clone());
        Ok(p)
    }
    fn read(&mut self, op: &str, args: Fields<'_>) -> Reply<Json> {
        only(args, &["sql", "params", "max_rows"])?;
        let cap = positive(args, "max_rows", self.policy.max_rows)?;
        let sql = text(args, "sql")?;
        let mut p = self.prepare(sql)?;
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
        let cursor = self
            .snapshot
            .query_bound(&p.inner.statement, &bindings, Some(cap + 1))?;
        rows(
            cursor,
            cap,
            self.policy.max_result_bytes,
            self.snapshot.commit_seq(),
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
