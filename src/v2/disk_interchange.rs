//! Bounded streaming CSV and SQL interchange for disk-authoritative databases.
//!
//! Input limits apply to each CSV record or SQL statement, never the complete
//! stream. Exports pin one page root and emit values directly to the writer.
use super::*;
use crate::csv::Field;
use crate::value::{decode_hex, DataType};
use std::collections::{BTreeMap, HashSet};
use std::io::{self, BufReader, Bytes, Read, Write};
use std::iter::Peekable;

fn io_error(error: impl std::fmt::Display) -> Error {
    Error::new(ErrorKind::Sql, error.to_string())
}

impl Database {
    /// Import typed CSV records in one atomic operation. Missing columns use
    /// their declared defaults; an active transaction retains its earlier work.
    pub fn import_csv(&mut self, table: &str, input: impl Read) -> Result<usize> {
        let control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        control.step(0)?;
        let definition = self.snapshot()?.state.catalog.get_table(table)?.clone();
        let mut input = CsvRecords::new(
            input,
            self.options.limits.max_sql_bytes,
            self.options.cancellation.clone(),
        );
        let header = input
            .record()?
            .ok_or_else(|| io_error("CSV requires a header row"))?;
        let mut seen = HashSet::new();
        let mut positions = Vec::with_capacity(header.len());
        let mut columns = Vec::with_capacity(header.len());
        for field in header {
            let name = field.text.to_ascii_lowercase();
            if !seen.insert(name.clone()) {
                return Err(io_error(format!("duplicate CSV header: {name}")));
            }
            let position = definition
                .column_index(&name)
                .ok_or_else(|| io_error(format!("unknown CSV column: {name}")))?;
            positions.push(position);
            columns.push(name);
        }
        // Header-only imports are true no-ops: no writer admission or commit.
        let Some(first) = input.record()? else {
            return Ok(0);
        };
        let mut first = Some(first);
        let mut record_number = 1usize;
        let rows = std::iter::from_fn(move || {
            let fields = match first.take() {
                Some(fields) => fields,
                None => match input.record() {
                    Ok(Some(fields)) => fields,
                    Ok(None) => return None,
                    Err(error) => return Some(Err(sql_error(error))),
                },
            };
            record_number += 1;
            Some(csv_row(fields, &definition, &positions, record_number))
        });
        self.bulk_insert(table, &columns, rows)
    }

    pub fn export_csv(&self, table: &str, output: impl Write) -> Result<()> {
        self.snapshot()?.export_csv(table, output)
    }

    /// Emit portable SQL schema, indexes and typed INSERTs from one pinned root.
    pub fn dump_sql(&self, output: impl Write) -> Result<()> {
        self.snapshot()?.dump_sql(output)
    }

    /// Emit only schema definitions (tables, indexes, views and triggers)
    /// from one pinned root, as used by the CLI `.schema` command.
    pub fn schema_sql(&self, output: impl Write) -> Result<()> {
        self.snapshot()?.schema_sql(output)
    }

    /// Restore one statement at a time with final foreign-key validation. A
    /// late parse, I/O or constraint failure restores the entire entry root.
    pub fn restore_sql(&mut self, input: impl Read) -> Result<()> {
        let control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        control.set_pragmas(self.pragmas);
        control.step(0)?;
        let own = self.tx.is_none();
        let mut saved = None;
        let result = (|| {
            statements(input, self.options.limits.max_sql_bytes, |sql| {
                control.step(0)?;
                let parsed = crate::parser::parse_statements(sql)?;
                for statement in parsed {
                    if matches!(
                        statement,
                        Statement::Begin
                            | Statement::Commit
                            | Statement::Rollback
                            | Statement::Savepoint(_)
                            | Statement::ReleaseSavepoint(_)
                            | Statement::RollbackTo(_)
                    ) {
                        return Err(io_error("transaction control in SQL restore"));
                    }
                    crate::params::preflight(&statement, &Bindings::empty())?;
                    if crate::query::is_read(&statement) {
                        // Discard streamed rows without a result-sized array.
                        for row in self.query(sql)? {
                            row?;
                        }
                    } else {
                        if saved.is_none() {
                            if own {
                                self.begin()?;
                            }
                            let tx = self.tx.as_ref().unwrap();
                            tx.flush_inserts()?;
                            saved = Some((tx.rows.savepoint(), tx.state.clone()));
                        }
                        self.execute_inner(&statement, true)?;
                    }
                }
                Ok(())
            })?;
            if saved.is_some() {
                let empty = Bindings::empty();
                let bindings = Bindings::Controlled {
                    bindings: &empty,
                    control: &control,
                };
                validate(&self.snapshot()?, &bindings, self.spill, true)?;
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                if own && saved.is_some() {
                    self.commit_owned()?;
                }
                Ok(())
            }
            Err(error) => {
                if let Some((save, state)) = saved {
                    if own {
                        self.rollback()?;
                    } else {
                        let tx = self.tx.as_mut().unwrap();
                        tx.rows.restore(&save)?;
                        tx.state = state;
                    }
                }
                Err(error)
            }
        }
    }
}

impl Snapshot {
    pub fn export_csv(&self, table: &str, mut output: impl Write) -> Result<()> {
        let control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        control.step(0)?;
        let definition = self.state.catalog.get_table(table)?;
        let temporary = self.state.catalog.table_is_temp(table);
        for (i, column) in definition.columns.iter().enumerate() {
            if i > 0 {
                output.write_all(b",").map_err(io_error)?;
            }
            csv_field(&mut output, &column.name, false).map_err(io_error)?;
        }
        output.write_all(b"\r\n").map_err(io_error)?;
        for item in if temporary {
            self.scan(table)?
        } else {
            self.scan_main(table)?
        } {
            control.step(1)?;
            let (_, row) = item?;
            for (i, value) in row.iter().enumerate() {
                if i > 0 {
                    output.write_all(b",").map_err(io_error)?;
                }
                match value {
                    Value::Null => output.write_all(b"\\N"),
                    Value::Text(text) => csv_field(&mut output, text, false),
                    Value::Blob(bytes) => blob_literal(&mut output, bytes),
                    Value::Real(real) => write!(output, "{real}"),
                    other => output.write_all(other.to_text().as_bytes()),
                }
                .map_err(io_error)?;
            }
            output.write_all(b"\r\n").map_err(io_error)?;
        }
        output.flush().map_err(io_error)
    }

    pub fn dump_sql(&self, mut output: impl Write) -> Result<()> {
        let control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        control.step(0)?;
        schema(&self.state.catalog, &mut output).map_err(io_error)?;
        for table in self.state.catalog.tables.values() {
            for item in self.scan_main(&table.name)? {
                control.step(1)?;
                let (_, row) = item?;
                output.write_all(b"INSERT INTO ").map_err(io_error)?;
                quoted(&mut output, &table.name, b'"').map_err(io_error)?;
                output.write_all(b" (").map_err(io_error)?;
                for (i, column) in table.columns.iter().enumerate() {
                    if i > 0 {
                        output.write_all(b", ").map_err(io_error)?;
                    }
                    quoted(&mut output, &column.name, b'"').map_err(io_error)?;
                }
                output.write_all(b") VALUES (").map_err(io_error)?;
                for (i, value) in row.iter().enumerate() {
                    if i > 0 {
                        output.write_all(b", ").map_err(io_error)?;
                    }
                    literal(&mut output, value).map_err(io_error)?;
                }
                output.write_all(b");\n").map_err(io_error)?;
            }
        }
        for trigger in self.state.catalog.triggers.values() {
            let sql = crate::render::trigger_sql(trigger).map_err(io_error)?;
            output.write_all(sql.as_bytes()).map_err(io_error)?;
            output.write_all(b"\n").map_err(io_error)?;
        }
        output.flush().map_err(io_error)
    }

    /// Emit only schema definitions (tables, indexes, views and triggers).
    pub fn schema_sql(&self, mut output: impl Write) -> Result<()> {
        let control = ExecutionControl::new(
            self.options.execution_limits,
            self.options.cancellation.clone(),
        );
        control.step(0)?;
        schema(&self.state.catalog, &mut output).map_err(io_error)?;
        for trigger in self.state.catalog.triggers.values() {
            let sql = crate::render::trigger_sql(trigger).map_err(io_error)?;
            output.write_all(sql.as_bytes()).map_err(io_error)?;
            output.write_all(b"\n").map_err(io_error)?;
        }
        output.flush().map_err(io_error)
    }
}

fn csv_row(
    fields: Vec<Field>,
    table: &Table,
    positions: &[usize],
    record: usize,
) -> crate::Result<Row> {
    if fields.len() != positions.len() {
        return Err(sql_error(format!(
            "CSV record {record}: expected {} fields, found {}",
            positions.len(),
            fields.len()
        )));
    }
    fields
        .into_iter()
        .zip(positions)
        .map(|(field, &position)| {
            let column = &table.columns[position];
            let context = |error| {
                sql_error(format!(
                    "CSV record {record}, column '{}': {error}",
                    column.name
                ))
            };
            let value = if !field.quoted && field.text == "\\N" {
                Value::Null
            } else if column.data_type == DataType::Blob {
                let hex = field
                    .text
                    .strip_prefix("X'")
                    .or_else(|| field.text.strip_prefix("x'"))
                    .and_then(|s| s.strip_suffix('\''))
                    .ok_or_else(|| context(sql_error("BLOB requires X'HEX' or unquoted \\N")))?;
                Value::Blob(decode_hex(hex).map_err(context)?)
            } else {
                Value::Text(field.text)
            };
            value.coerce_to(column.data_type).map_err(context)
        })
        .collect()
}

struct CsvRecords<R: Read> {
    bytes: Peekable<Bytes<BufReader<R>>>,
    max: usize,
    record: usize,
    cancellation: crate::CancellationToken,
}
impl<R: Read> CsvRecords<R> {
    fn new(input: R, max: usize, cancellation: crate::CancellationToken) -> Self {
        Self {
            bytes: BufReader::new(input).bytes().peekable(),
            max,
            record: 0,
            cancellation,
        }
    }
    fn byte(&mut self, used: &mut usize) -> Result<Option<u8>> {
        if (*used).is_multiple_of(4096) && self.cancellation.is_cancelled() {
            return Err(io_error("execution cancelled"));
        }
        match self.bytes.next() {
            None => Ok(None),
            Some(byte) => {
                let byte = byte.map_err(io_error)?;
                if *used >= self.max {
                    return Err(Error::new(
                        ErrorKind::ResourceLimit,
                        "CSV record byte limit exceeded",
                    ));
                }
                *used += 1;
                Ok(Some(byte))
            }
        }
    }
    fn record(&mut self) -> Result<Option<Vec<Field>>> {
        let mut fields = Vec::new();
        let mut text = Vec::new();
        let mut quoted = false;
        let mut in_quotes = false;
        let mut after_quote = false;
        let mut pending = false;
        let mut used = 0;
        while let Some(byte) = self.byte(&mut used)? {
            if in_quotes {
                if byte == b'"' {
                    if self.bytes.peek().and_then(|b| b.as_ref().ok()).copied() == Some(b'"') {
                        self.byte(&mut used)?;
                        text.push(b'"');
                    } else {
                        in_quotes = false;
                        after_quote = true;
                    }
                } else {
                    text.push(byte);
                }
                continue;
            }
            if after_quote && !matches!(byte, b',' | b'\r' | b'\n') {
                return Err(self.error("unexpected text after closing quote"));
            }
            match byte {
                b'"' if text.is_empty() && !pending => {
                    quoted = true;
                    in_quotes = true;
                    pending = true;
                }
                b'"' => return Err(self.error("quote inside unquoted field")),
                b',' => {
                    fields.push(Self::field(std::mem::take(&mut text), quoted)?);
                    quoted = false;
                    after_quote = false;
                    pending = false;
                }
                b'\r' | b'\n' => {
                    if byte == b'\r' && self.byte(&mut used)? != Some(b'\n') {
                        return Err(self.error("expected LF after CR"));
                    }
                    fields.push(Self::field(text, quoted)?);
                    self.record += 1;
                    return Ok(Some(fields));
                }
                other => {
                    text.push(other);
                    pending = true;
                }
            }
        }
        if in_quotes {
            return Err(self.error("unterminated quoted field"));
        }
        if pending || !fields.is_empty() {
            fields.push(Self::field(text, quoted)?);
            self.record += 1;
            Ok(Some(fields))
        } else {
            Ok(None)
        }
    }
    fn error(&self, message: &str) -> Error {
        io_error(format!("CSV record {}: {message}", self.record + 1))
    }
    fn field(text: Vec<u8>, quoted: bool) -> Result<Field> {
        Ok(Field {
            text: String::from_utf8(text).map_err(io_error)?,
            quoted,
        })
    }
}

fn quoted(output: &mut impl Write, text: &str, delimiter: u8) -> io::Result<()> {
    output.write_all(&[delimiter])?;
    // Each segment is a borrowed slice; even large values need no escaped copy.
    let mut start = 0;
    for (offset, byte) in text.bytes().enumerate() {
        if byte == delimiter {
            output.write_all(&text.as_bytes()[start..=offset])?;
            output.write_all(&[delimiter])?;
            start = offset + 1;
        }
    }
    output.write_all(&text.as_bytes()[start..])?;
    output.write_all(&[delimiter])
}
fn csv_field(output: &mut impl Write, text: &str, is_null: bool) -> io::Result<()> {
    if is_null {
        output.write_all(b"\\N")
    } else if text == "\\N" || text.is_empty() || text.contains([',', '"', '\r', '\n']) {
        quoted(output, text, b'"')
    } else {
        output.write_all(text.as_bytes())
    }
}
fn blob_literal(output: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    output.write_all(b"X'")?;
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    // Fixed buffer keeps hex encoding bounded and avoids tiny per-byte writes.
    let mut buffer = [0; 2048];
    for chunk in bytes.chunks(buffer.len() / 2) {
        for (i, byte) in chunk.iter().enumerate() {
            buffer[2 * i] = HEX[(byte >> 4) as usize];
            buffer[2 * i + 1] = HEX[(byte & 15) as usize];
        }
        output.write_all(&buffer[..2 * chunk.len()])?;
    }
    output.write_all(b"'")
}
fn literal(output: &mut impl Write, value: &Value) -> io::Result<()> {
    match value {
        Value::Null => output.write_all(b"NULL"),
        Value::Boolean(true) => output.write_all(b"TRUE"),
        Value::Boolean(false) => output.write_all(b"FALSE"),
        Value::Integer(n) => write!(output, "{n}"),
        Value::Real(n) => write!(output, "'{n}'"),
        Value::Text(text) => quoted(output, text, b'\''),
        Value::Blob(bytes) => blob_literal(output, bytes),
    }
}

// Schema alone is resident metadata. Emit one definition at a time, retaining
// the compatibility dump's canonical/custom backing-index reconstruction rules.
fn schema(cat: &Catalog, output: &mut impl Write) -> io::Result<()> {
    for table in cat.tables.values() {
        let constraints = crate::constraints::schema_create_lines(cat, table);
        output.write_all(b"CREATE TABLE ")?;
        quoted(output, &table.name, b'"')?;
        output.write_all(b" (\n")?;
        for (i, column) in table.columns.iter().enumerate() {
            output.write_all(b"  ")?;
            quoted(output, &column.name, b'"')?;
            write!(output, " {}", column.data_type.name())?;
            if column.primary_key {
                output.write_all(b" PRIMARY KEY")?;
            }
            if column.autoincrement {
                output.write_all(b" AUTOINCREMENT")?;
            }
            if column.not_null && !column.primary_key {
                output.write_all(b" NOT NULL")?;
            }
            if column.unique {
                output.write_all(b" UNIQUE")?;
            }
            if let Some(collation) = column.collation {
                output.write_all(b" COLLATE ")?;
                output.write_all(collation.name().as_bytes())?;
            }
            if let Some(value) = &column.default {
                output.write_all(b" DEFAULT ")?;
                literal(output, value)?;
            }
            if i + 1 < table.columns.len() || !constraints.is_empty() {
                output.write_all(b",")?;
            }
            output.write_all(b"\n")?;
        }
        for (i, constraint) in constraints.iter().enumerate() {
            write!(output, "  {constraint}")?;
            if i + 1 < constraints.len() {
                output.write_all(b",")?;
            }
            output.write_all(b"\n")?;
        }
        output.write_all(b");\n")?;
        let automatic: BTreeMap<_, _> = table
            .columns
            .iter()
            .filter(|c| c.primary_key || c.unique)
            .map(|c| (format!("{}_{}_uniq", table.name, c.name), c.name.clone()))
            .collect();
        let conflicts: Vec<_> = automatic
            .iter()
            .filter(|(name, column)| {
                table.indexes.get(*name).is_some_and(|idx| {
                    !idx.unique
                        || idx.columns.len() != 1
                        || !idx.columns[0].eq_ignore_ascii_case(column)
                })
            })
            .collect();
        let mut temporary = Vec::new();
        for (_, column) in &conflicts {
            let mut suffix = temporary.len();
            let name = loop {
                let name = format!("__rusql_schema_{suffix}");
                if !table.indexes.contains_key(&name)
                    && !automatic.contains_key(&name)
                    && !temporary.contains(&name)
                {
                    break name;
                }
                suffix += 1;
            };
            output.write_all(b"CREATE UNIQUE INDEX ")?;
            quoted(output, &name, b'"')?;
            output.write_all(b" ON ")?;
            quoted(output, &table.name, b'"')?;
            output.write_all(b" (")?;
            quoted(output, column, b'"')?;
            output.write_all(b");\n")?;
            temporary.push(name);
        }
        for (name, _) in &conflicts {
            drop_index(output, &table.name, name)?;
        }
        for index in table.indexes.values() {
            output.write_all(if index.unique {
                b"CREATE UNIQUE INDEX IF NOT EXISTS "
            } else {
                b"CREATE INDEX IF NOT EXISTS "
            })?;
            quoted(output, &index.name, b'"')?;
            output.write_all(b" ON ")?;
            quoted(output, &table.name, b'"')?;
            output.write_all(b" (")?;
            for (i, key) in index.keys.iter().enumerate() {
                if i > 0 {
                    output.write_all(b", ")?;
                }
                match &key.expr {
                    crate::ast::Expr::Column { table: None, name } => quoted(output, name, b'"')?,
                    expr => {
                        let sql = crate::render::expr_sql(expr)
                            .map_err(|e| std::io::Error::other(e.message))?;
                        output.write_all(sql.as_bytes())?;
                    }
                }
            }
            output.write_all(b")")?;
            if let Some(where_clause) = &index.where_clause {
                let sql = crate::render::expr_sql(where_clause)
                    .map_err(|e| std::io::Error::other(e.message))?;
                output.write_all(b" WHERE ")?;
                output.write_all(sql.as_bytes())?;
            }
            output.write_all(b";\n")?;
        }
        for name in automatic
            .keys()
            .filter(|name| !table.indexes.contains_key(*name))
            .chain(temporary.iter())
        {
            drop_index(output, &table.name, name)?;
        }
    }
    // Invoke the existing clause renderer per table, rather than building the
    // entire schema's SQL string or a whole-database foreign-key statement list.
    for (name, constraints) in &cat.constraints {
        let mut one = Catalog::default();
        one.constraints.insert(name.clone(), constraints.clone());
        for line in crate::constraints::schema_foreign_lines(&one) {
            output.write_all(line.as_bytes())?;
        }
    }
    for view in cat.views.values() {
        let sql = crate::render::view_sql(view).map_err(|e| std::io::Error::other(e.message))?;
        output.write_all(sql.as_bytes())?;
        output.write_all(b"\n")?;
    }
    Ok(())
}

fn drop_index(output: &mut impl Write, table: &str, name: &str) -> io::Result<()> {
    output.write_all(b"DROP INDEX ")?;
    quoted(output, name, b'"')?;
    output.write_all(b" ON ")?;
    quoted(output, table, b'"')?;
    output.write_all(b";\n")
}

/// Split a UTF-8 script with one bounded statement buffer. Delimiters inside
/// strings, quoted identifiers, and nested block/line comments are preserved.
/// Callbacks can execute incrementally; callers supply their own atomic scope.
pub fn statements(
    input: impl Read,
    max: usize,
    mut execute: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let mut input = BufReader::new(input).bytes().peekable();
    let mut statement = Vec::new();
    let mut quote = None;
    let mut comments = 0usize;
    let mut line = false;
    let mut word = Vec::new();
    let mut word_count = 0u8;
    let mut create = false;
    let mut trigger = false;
    let mut trigger_body = false;
    let mut case_depth = 0usize;
    while let Some(byte) = input.next() {
        let byte = byte.map_err(io_error)?;
        push_statement(&mut statement, byte, max)?;
        let in_code = !line && comments == 0 && quote.is_none();
        if in_code && (byte.is_ascii_alphanumeric() || byte == b'_') {
            word.push(byte);
        } else if !word.is_empty() {
            let closed =
                trigger && trigger_body && case_depth == 0 && word.eq_ignore_ascii_case(b"END");
            if word_count == 0 {
                if word.eq_ignore_ascii_case(b"CREATE") {
                    create = true;
                    word_count = 1;
                } else {
                    word_count = 3;
                }
            } else if create && word_count == 1 {
                if word.eq_ignore_ascii_case(b"TRIGGER") {
                    trigger = true;
                    create = false;
                    word_count = 3;
                } else if word.eq_ignore_ascii_case(b"TEMP")
                    || word.eq_ignore_ascii_case(b"TEMPORARY")
                {
                    word_count = 2;
                } else {
                    create = false;
                    word_count = 3;
                }
            } else if create && word_count == 2 {
                if word.eq_ignore_ascii_case(b"TRIGGER") {
                    trigger = true;
                }
                create = false;
                word_count = 3;
            } else if trigger {
                if !trigger_body && word.eq_ignore_ascii_case(b"BEGIN") {
                    trigger_body = true;
                    case_depth = 0;
                } else if trigger_body && word.eq_ignore_ascii_case(b"CASE") {
                    case_depth += 1;
                } else if trigger_body && word.eq_ignore_ascii_case(b"END") && case_depth > 0 {
                    case_depth -= 1;
                }
            }
            word.clear();
            if closed {
                execute(std::str::from_utf8(&statement).map_err(io_error)?)?;
                statement.clear();
                word_count = 0;
                create = false;
                trigger = false;
                trigger_body = false;
                case_depth = 0;
            }
        }
        let next = input.peek().and_then(|b| b.as_ref().ok()).copied();
        let doubled = if line {
            if byte == b'\n' {
                line = false;
            }
            false
        } else if comments > 0 {
            if byte == b'/' && next == Some(b'*') {
                comments = comments
                    .checked_add(1)
                    .ok_or_else(|| io_error("SQL comment nesting overflow"))?;
                true
            } else if byte == b'*' && next == Some(b'/') {
                comments -= 1;
                true
            } else {
                false
            }
        } else if let Some(delimiter) = quote {
            if byte == delimiter {
                if next == Some(delimiter) {
                    true
                } else {
                    quote = None;
                    false
                }
            } else {
                false
            }
        } else if byte == b'-' && next == Some(b'-') {
            line = true;
            true
        } else if byte == b'/' && next == Some(b'*') {
            comments = 1;
            true
        } else if matches!(byte, b'\'' | b'"' | b'`') {
            quote = Some(byte);
            false
        } else {
            if byte == b';' && !trigger_body {
                if statement
                    .iter()
                    .any(|b| !b.is_ascii_whitespace() && *b != b';')
                {
                    execute(std::str::from_utf8(&statement).map_err(io_error)?)?;
                }
                statement.clear();
                word_count = 0;
                create = false;
                trigger = false;
                trigger_body = false;
                case_depth = 0;
            }
            false
        };
        if doubled {
            let next = input.next().expect("peeked byte").map_err(io_error)?;
            push_statement(&mut statement, next, max)?;
        }
    }
    if !word.is_empty()
        && trigger
        && trigger_body
        && case_depth == 0
        && word.eq_ignore_ascii_case(b"END")
    {
        execute(std::str::from_utf8(&statement).map_err(io_error)?)?;
        statement.clear();
    }
    if statement
        .iter()
        .any(|b| !b.is_ascii_whitespace() && *b != b';')
    {
        execute(std::str::from_utf8(&statement).map_err(io_error)?)?;
    }
    Ok(())
}
fn push_statement(statement: &mut Vec<u8>, byte: u8, max: usize) -> Result<()> {
    if statement.len() >= max {
        return Err(Error::new(
            ErrorKind::ResourceLimit,
            "SQL statement byte limit exceeded",
        ));
    }
    statement.push(byte);
    Ok(())
}
