//! Disk-authoritative SQL script runner with bounded input and row output.
//! Supports interactive input, sqlite3-style dot commands and output modes.
#![allow(clippy::too_many_arguments)]

use rusql::{
    ast::Statement,
    v2::{
        disk::{
            interchange::{ScriptItem, ScriptReader},
            Database,
        },
        spill::Config,
    },
    QueryResult, Value,
};
use std::fs::{File, OpenOptions};
use std::io::{self, BufWriter, IsTerminal, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Default)]
struct Args {
    path: Option<String>,
    input: Option<Input>,
    atomic: bool,
    interactive: Option<bool>,
    checkpoint: bool,
    verify_storage: bool,
    recovery_report: bool,
    cache_pages: Option<usize>,
    sort_bytes: Option<usize>,
    import: Option<String>,
    export: Option<String>,
    vacuum: Option<String>,
    backup: Option<String>,
    restore_backup: Option<String>,
    headers: Option<bool>,
    mode: Option<String>,
    separator: Option<String>,
    nullvalue: Option<String>,
    commands: Vec<String>,
}
enum Input {
    Sql(String),
    File(String),
    ImportCsv { table: String, path: String },
    ExportCsv { table: String, path: String },
    Dump(String),
    Restore(String),
}

const HELP: &str = "rusql DATABASE [-e SQL | -f FILE] [--atomic] [--checkpoint]
rusql DATABASE --verify-storage | --recovery-report
rusql (--agent | --mcp) DATABASE [--table NAME] [--max-rows N] [--max-bytes N]
      [--max-steps N] [--timeout-ms N] [--max-changes N]
      [--preview-only | --allow-write] [--write-table NAME] [--insert-only]
      [--allow-schema] [--create]
--agent accepts newline-delimited JSON. --mcp provides MCP tools over stdio.
Default access is read-only.
Repeat --table to restrict access to named base tables. --write-table
adds a readable table and limits writes to tables named by --write-table.
--insert-only permits plain INSERT VALUES as the only change.
--allow-schema permits CREATE TABLE and CREATE INDEX in previews. --create requires
--allow-write --allow-schema and a fresh path.
SQL executes from disk pages with bounded caches and work files.
Use a terminal for interactive SQL or pipe a script to stdin.
--interactive forces prompts on stderr. --batch disables prompts.
-f - reads stdin. SELECT output streams. DATABASE is required.
--cache-pages N bounds the page cache; --sort-bytes N bounds sort runs.
--import-csv TABLE PATH / --export-csv TABLE PATH stream typed CSV.
--dump PATH / --restore PATH stream SQL; PATH - uses stdin/stdout.
--import SOURCE migrates to a fresh DATABASE (RUSQL formats or SQLite 3
files); --export DEST writes an exact portable snapshot; --vacuum DEST
writes a compacted fresh database with dead pages removed.
--backup DEST copies a consistent snapshot while writers continue;
--restore-backup SOURCE restores a backup into a fresh DATABASE.
--verify-storage walks the journal, checkpoint, page file, root manifest
and free list without repairing anything and names every violated
invariant; it exits nonzero when any invariant is violated.
--recovery-report walks the same files without opening or repairing them
and shows what recovery would replay or truncate; it exits nonzero when
any invariant is violated.
Output flags: -header | -noheader, -list | -tabs | -csv, -separator S,
-nullvalue TEXT, -cmd COMMAND (run before input).
PRAGMA setters: foreign_keys=ON|OFF, case_sensitive_like=ON|OFF,
busy_timeout=MS, user_version=N, journal_mode=WAL,
synchronous=FULL|NORMAL|OFF.
Scripts accept sqlite3-style dot commands: .tables .schema .indexes
.databases .mode .headers .footer .separator .nullvalue .read .import
.dump .quit .help.
Durable storage syncs files; Unix also syncs directories.";

const DOT_HELP: &str = ".databases              List databases and their files
.dump [PATTERN ...]     Emit matching schema and rows
.footer on|off          Show or hide the (N rows) footer
.headers on|off         Show or hide column headers
.help                   Show this message
.import FILE TABLE      Import CSV records into a table
.indexes [PATTERN]      List index names
.mode list|tabs|csv|column|insert [TABLE]  Set output mode
.nullvalue TEXT         Set the text printed for NULL
.quit                   Exit the script
.read FILE              Run a script file
.schema [PATTERN]       Show matching tables, views, indexes and triggers
.separator TEXT         Set the column separator
.tables [PATTERN]       List table and view names";

fn agent(mut args: impl Iterator<Item = String>, mcp: bool) -> Result<(), String> {
    let path = args.next().ok_or("agent mode requires a database path")?;
    if path == "--help" || path == "-h" {
        println!("{HELP}");
        return Ok(());
    }
    use rusql::agent::Access;
    let mut policy = rusql::agent::Policy::default();
    let mut seen = std::collections::HashSet::new();
    while let Some(flag) = args.next() {
        if !matches!(flag.as_str(), "--table" | "--write-table") && !seen.insert(flag.clone()) {
            return Err(format!("duplicate flag: {flag}"));
        }
        match flag.as_str() {
            "--preview-only" | "--allow-write" => {
                if policy.access != Access::ReadOnly {
                    return Err("choose either --preview-only or --allow-write".into());
                }
                policy.access = if flag == "--preview-only" {
                    Access::PreviewOnly
                } else {
                    Access::Write
                };
                continue;
            }
            "--insert-only" => {
                policy.insert_only = true;
                continue;
            }
            "--allow-schema" => {
                policy.allow_schema = true;
                continue;
            }
            "--create" => {
                policy.create = true;
                continue;
            }
            _ => {}
        }
        let value = args.next().ok_or_else(|| format!("{flag} needs a value"))?;
        let invalid = || format!("invalid value for {flag}");
        match flag.as_str() {
            "--table" => policy.tables.push(value),
            "--write-table" => policy.write_tables.push(value),
            "--max-rows" => policy.max_rows = value.parse().map_err(|_| invalid())?,
            "--max-changes" => policy.max_changes = value.parse().map_err(|_| invalid())?,
            "--max-bytes" => policy.max_result_bytes = value.parse().map_err(|_| invalid())?,
            "--max-steps" => policy.max_steps = value.parse().map_err(|_| invalid())?,
            "--timeout-ms" => {
                policy.timeout =
                    std::time::Duration::from_millis(value.parse().map_err(|_| invalid())?)
            }
            _ => return Err(format!("unknown agent option: {flag}")),
        }
    }
    let mut session = rusql::agent::Session::open(&path, policy).map_err(|e| e.to_string())?;
    if mcp {
        session.serve_mcp(io::stdin().lock(), io::stdout())
    } else {
        session.serve(io::stdin().lock(), io::stdout().lock())
    }
    .map_err(|e| e.to_string())
}

pub fn run() -> Result<(), String> {
    let mut args = Args::default();
    let mut words = std::env::args().skip(1).peekable();
    if words
        .peek()
        .is_some_and(|arg| matches!(arg.as_str(), "--agent" | "--mcp"))
    {
        let mcp = words.next().as_deref() == Some("--mcp");
        return agent(words, mcp);
    }
    if words.peek().is_some_and(|arg| arg == "--disk") {
        words.next();
    }
    let mut positional = false;
    while let Some(word) = words.next() {
        match word.as_str() {
            "--" if !positional => positional = true,
            "--help" | "-h" if !positional => {
                println!("{HELP}");
                return Ok(());
            }
            "--version" | "-V" if !positional => {
                println!("rusql {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--import" | "--export" | "--vacuum" | "--backup" | "--restore-backup"
                if !positional =>
            {
                let value = words
                    .next()
                    .ok_or_else(|| format!("{word} requires a path"))?;
                let slot = if word == "--import" {
                    &mut args.import
                } else if word == "--export" {
                    &mut args.export
                } else if word == "--vacuum" {
                    &mut args.vacuum
                } else if word == "--backup" {
                    &mut args.backup
                } else {
                    &mut args.restore_backup
                };
                if slot.replace(value).is_some() {
                    return Err(format!("{word} specified twice"));
                }
            }
            "--atomic" if !positional => args.atomic = true,
            "-interactive" | "--interactive" if !positional => args.interactive = Some(true),
            "-batch" | "--batch" if !positional => args.interactive = Some(false),
            "--checkpoint" if !positional => args.checkpoint = true,
            "--verify-storage" if !positional => args.verify_storage = true,
            "--recovery-report" if !positional => args.recovery_report = true,
            "-header" if !positional => args.headers = Some(true),
            "-noheader" if !positional => args.headers = Some(false),
            "-csv" if !positional => args.mode = Some("csv".into()),
            "-list" if !positional => args.mode = Some("list".into()),
            "-tabs" if !positional => args.mode = Some("tabs".into()),
            "-separator" | "-nullvalue" | "-cmd" if !positional => {
                let value = words
                    .next()
                    .ok_or_else(|| format!("{word} requires an argument"))?;
                match word.as_str() {
                    "-separator" => {
                        if args.separator.replace(value).is_some() {
                            return Err("-separator specified twice".into());
                        }
                    }
                    "-nullvalue" => {
                        if args.nullvalue.replace(value).is_some() {
                            return Err("-nullvalue specified twice".into());
                        }
                    }
                    _ => args.commands.push(value),
                }
            }
            "--import-csv" | "--export-csv" if !positional => {
                if args.input.is_some() {
                    return Err("use only one SQL, CSV, dump or restore input mode".into());
                }
                let table = words
                    .next()
                    .ok_or_else(|| format!("{word} requires TABLE and PATH"))?;
                let path = words
                    .next()
                    .ok_or_else(|| format!("{word} requires TABLE and PATH"))?;
                args.input = Some(if word == "--import-csv" {
                    Input::ImportCsv { table, path }
                } else {
                    Input::ExportCsv { table, path }
                });
            }
            "-e" | "--execute" | "-f" | "--file" | "--dump" | "--restore" if !positional => {
                if args.input.is_some() {
                    return Err("use only one --execute or --file".into());
                }
                let value = words
                    .next()
                    .ok_or_else(|| format!("{word} requires an argument"))?;
                args.input = Some(match word.as_str() {
                    "-e" | "--execute" => Input::Sql(value),
                    "--dump" => Input::Dump(value),
                    "--restore" => Input::Restore(value),
                    _ => Input::File(value),
                });
            }
            "--cache-pages" | "--sort-bytes" if !positional => {
                let value = words
                    .next()
                    .ok_or_else(|| format!("{word} requires an argument"))?;
                let value = value
                    .parse::<usize>()
                    .ok()
                    .filter(|n| *n != 0)
                    .ok_or_else(|| format!("{word} requires a positive integer"))?;
                let slot = if word == "--cache-pages" {
                    &mut args.cache_pages
                } else {
                    &mut args.sort_bytes
                };
                if slot.replace(value).is_some() {
                    return Err(format!("{word} specified twice"));
                }
            }
            _ if !positional && word.starts_with('-') => {
                return Err(format!("unknown option: {word}"))
            }
            _ => {
                if args.path.replace(word).is_some() {
                    return Err("only one database path is allowed".into());
                }
            }
        }
    }
    let path = args.path.ok_or("a disk database path is required")?;
    if args.verify_storage && args.recovery_report {
        return Err("choose either --verify-storage or --recovery-report".into());
    }
    if args.verify_storage {
        let exclusive = args.input.is_some()
            || args.import.is_some()
            || args.export.is_some()
            || args.vacuum.is_some()
            || args.checkpoint
            || args.atomic
            || !args.commands.is_empty();
        if exclusive {
            return Err(
                "--verify-storage cannot be combined with SQL, import, export, vacuum or --atomic"
                    .into(),
            );
        }
        // Runs before any open: verification never creates, repairs or rewrites.
        let report = Database::verify_storage_file(&path).map_err(|error| error.to_string())?;
        println!("{}", report.render());
        if report.is_ok() {
            return Ok(());
        }
        return Err(format!(
            "storage verification failed: {} violated invariant(s)",
            report.violations.len()
        ));
    }
    if args.recovery_report {
        let exclusive = args.input.is_some()
            || args.import.is_some()
            || args.export.is_some()
            || args.vacuum.is_some()
            || args.checkpoint
            || args.atomic
            || !args.commands.is_empty();
        if exclusive {
            return Err(
                "--recovery-report cannot be combined with SQL, import, export, vacuum or --atomic"
                    .into(),
            );
        }
        // Runs before any open: the recovery report is read-only and never
        // creates, truncates, repairs, rewrites or locks the database.
        let report = Database::recovery_report_file(&path).map_err(|error| error.to_string())?;
        println!("{}", report.render());
        if report.is_ok() {
            return Ok(());
        }
        return Err(format!(
            "recovery report found {} violated invariant(s)",
            report.violations.len()
        ));
    }
    let mut options = Database::default_options();
    if let Some(pages) = args.cache_pages {
        options.pager_options.cache_pages = pages;
    }
    let max_sql = options.limits.max_sql_bytes;
    let mut db = if let Some(source) = &args.restore_backup {
        if args.import.is_some() {
            return Err("choose either --import or --restore-backup".into());
        }
        Database::restore_backup(source, &path)
    } else if let Some(source) = &args.import {
        rusql::v2::disk::migration::migrate(source, &path, options)
    } else {
        Database::open_with_options(&path, options)
    }
    .map_err(|e| e.to_string())?;
    if let Some(destination) = &args.backup {
        if args.input.is_some()
            || args.import.is_some()
            || args.restore_backup.is_some()
            || args.export.is_some()
            || args.vacuum.is_some()
            || args.checkpoint
            || args.atomic
            || !args.commands.is_empty()
        {
            return Err(
                "--backup cannot be combined with SQL, import, restore, export, vacuum or --atomic"
                    .into(),
            );
        }
        let sequence = db.backup(destination).map_err(|e| e.to_string())?;
        println!("backup commit_seq={sequence}");
        return Ok(());
    }
    if let Some(bytes) = args.sort_bytes {
        db.set_spill_config(Config {
            run_bytes: bytes,
            ..Config::default()
        });
    }
    let interactive = args
        .interactive
        .unwrap_or_else(|| args.input.is_none() && io::stdin().is_terminal())
        && (args.input.is_none() || matches!(&args.input,Some(Input::File(path)) if path=="-"));
    let input: Option<Box<dyn Read>> = match args.input {
        Some(Input::Sql(sql)) => Some(Box::new(io::Cursor::new(sql.into_bytes()))),
        Some(Input::File(path)) if path != "-" => {
            Some(Box::new(File::open(path).map_err(|e| e.to_string())?))
        }
        Some(Input::File(_)) => Some(Box::new(io::stdin())),
        Some(Input::ImportCsv { table, path }) => {
            let count = db
                .import_csv(&table, input_file(&path)?)
                .map_err(|e| e.to_string())?;
            println!("COPY {count}");
            None
        }
        Some(Input::ExportCsv { table, path }) => {
            if path != "-" {
                db.snapshot()
                    .map_err(|e| e.to_string())?
                    .validate_export_path(&path)
                    .map_err(|e| e.to_string())?;
            }
            write_file(&path, |out| {
                db.export_csv(&table, out).map_err(|e| e.to_string())
            })?;
            None
        }
        Some(Input::Dump(path)) => {
            if path != "-" {
                db.snapshot()
                    .map_err(|e| e.to_string())?
                    .validate_export_path(&path)
                    .map_err(|e| e.to_string())?;
            }
            write_file(&path, |out| db.dump_sql(out).map_err(|e| e.to_string()))?;
            None
        }
        Some(Input::Restore(path)) => {
            db.restore_sql(input_file(&path)?)
                .map_err(|e| e.to_string())?;
            None
        }
        None if args.checkpoint
            || args.import.is_some()
            || args.restore_backup.is_some()
            || args.export.is_some()
            || args.vacuum.is_some() =>
        {
            None
        }
        None => Some(Box::new(io::stdin())),
    };
    if input.is_some() || !args.commands.is_empty() {
        let mut format = Format::default();
        if let Some(mode) = &args.mode {
            apply_mode(&mut format, mode, None)?;
        }
        if let Some(headers) = args.headers {
            format.headers = headers;
        }
        if let Some(separator) = args.separator {
            format.separator = separator;
        }
        if let Some(nullvalue) = args.nullvalue {
            format.nullvalue = nullvalue;
        }
        let mut shell = Shell {
            format,
            atomic: args.atomic,
            max_sql,
            output: Output::new(args.atomic).map_err(|e| e.to_string())?,
            quit: false,
        };
        if args.atomic {
            db.begin().map_err(|e| e.to_string())?;
        }
        let mut failure = None;
        for command in &args.commands {
            if let Err(error) = shell.command(&mut db, command) {
                failure = Some(error);
                break;
            }
            if shell.quit {
                break;
            }
        }
        if failure.is_none() && !shell.quit {
            if let Some(input) = input {
                if let Err(error) = shell.script(&mut db, input, 0, interactive) {
                    failure = Some(error);
                }
            }
        }
        if let Some(error) = failure {
            if db.in_transaction() {
                let _ = db.rollback();
            }
            return Err(error);
        }
        if args.atomic {
            db.commit().map_err(|e| e.to_string())?;
        } else if db.in_transaction() {
            db.rollback().map_err(|e| e.to_string())?;
            return Err("script ended with an open transaction; changes were rolled back".into());
        }
        shell.output.publish().map_err(|e| {
            if args.atomic {
                format!("transaction committed; output failed: {e}")
            } else {
                e.to_string()
            }
        })?;
    }
    if args.checkpoint {
        db.checkpoint().map_err(|e| e.to_string())?;
    }
    if let Some(destination) = args.export {
        db.export(destination).map_err(|e| e.to_string())?;
    }
    if let Some(destination) = args.vacuum {
        db.vacuum(destination).map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn is_read(statement: &Statement) -> bool {
    match statement {
        Statement::Select(_) | Statement::CompoundSelect(_) | Statement::Values { .. } => true,
        Statement::Pragma { .. } => false,
        Statement::Derived(query) => is_read(query),
        Statement::Explain { .. } => true,
        Statement::With { ctes, body } | Statement::WithRecursive { ctes, body } => {
            ctes.iter().all(|c| is_read(&c.query)) && is_read(body)
        }
        _ => false,
    }
}

#[derive(Clone, PartialEq)]
enum Mode {
    List,
    Csv,
    Column,
    Insert(Option<String>),
}

#[derive(Clone)]
struct Format {
    headers: bool,
    footer: bool,
    separator: String,
    nullvalue: String,
    mode: Mode,
}

impl Default for Format {
    fn default() -> Self {
        Self {
            headers: true,
            footer: true,
            separator: "\t".into(),
            nullvalue: "NULL".into(),
            mode: Mode::List,
        }
    }
}

impl Format {
    fn write_header(&self, out: &mut impl Write, columns: &[String]) -> io::Result<()> {
        match self.mode {
            Mode::Insert(_) | Mode::Column => Ok(()),
            Mode::Csv => {
                if !self.headers {
                    return Ok(());
                }
                self.write_csv(out, columns.iter().map(String::as_str))
            }
            Mode::List => {
                if !self.headers {
                    return Ok(());
                }
                for (index, column) in columns.iter().enumerate() {
                    if index > 0 {
                        out.write_all(self.separator.as_bytes())?;
                    }
                    out.write_all(column.as_bytes())?;
                }
                out.write_all(b"\n")
            }
        }
    }

    /// SQLite-style fixed-width table: numeric columns are right aligned,
    /// columns are separated by two spaces, and headers have a dashed rule.
    fn write_column(
        &self,
        out: &mut impl Write,
        columns: &[String],
        rows: &[Vec<Value>],
    ) -> io::Result<()> {
        let width = columns.len();
        let cell = |value: &Value| -> String {
            if value.is_null() {
                self.nullvalue.clone()
            } else {
                value.to_display()
            }
        };
        let mut numeric = vec![true; width];
        for row in rows {
            for (index, value) in row.iter().enumerate().take(width) {
                numeric[index] = numeric[index]
                    && matches!(
                        value,
                        Value::Integer(_) | Value::Real(_) | Value::Boolean(_) | Value::Null
                    );
            }
        }
        let mut widths: Vec<usize> = columns.iter().map(|c| c.chars().count()).collect();
        let rendered: Vec<Vec<String>> = rows
            .iter()
            .map(|row| row.iter().take(width).map(cell).collect())
            .collect();
        for row in &rendered {
            for (index, text) in row.iter().enumerate() {
                widths[index] = widths[index].max(text.chars().count());
            }
        }
        let write_line =
            |out: &mut dyn Write, parts: Vec<String>, right: &[bool]| -> io::Result<()> {
                for (index, part) in parts.iter().enumerate() {
                    let len = part.chars().count();
                    let padding = widths[index].saturating_sub(len);
                    if right.get(index).copied().unwrap_or(false) && padding > 0 {
                        out.write_all(" ".repeat(padding).as_bytes())?;
                    }
                    out.write_all(part.as_bytes())?;
                    if !right.get(index).copied().unwrap_or(false) && padding > 0 {
                        out.write_all(" ".repeat(padding).as_bytes())?;
                    }
                    if index + 1 < widths.len() {
                        out.write_all(b"  ")?;
                    }
                }
                out.write_all(b"\n")
            };
        if self.headers {
            write_line(&mut *out, columns.to_vec(), &vec![false; width])?;
            let rule: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
            write_line(&mut *out, rule, &vec![false; width])?;
        }
        for row in rendered {
            write_line(out, row, &numeric)?;
        }
        Ok(())
    }

    fn write_csv<'a>(
        &self,
        out: &mut impl Write,
        fields: impl Iterator<Item = &'a str>,
    ) -> io::Result<()> {
        for (index, field) in fields.enumerate() {
            if index > 0 {
                out.write_all(b",")?;
            }
            if field.contains([',', '"', '\n', '\r']) {
                out.write_all(b"\"")?;
                out.write_all(field.replace('"', "\"\"").as_bytes())?;
                out.write_all(b"\"")?;
            } else {
                out.write_all(field.as_bytes())?;
            }
        }
        out.write_all(b"\n")
    }

    fn csv_field(&self, value: &Value) -> String {
        match value {
            Value::Null => self.nullvalue.clone(),
            Value::Blob(bytes) => {
                let mut text = String::from("X'");
                for byte in bytes {
                    text.push_str(&format!("{byte:02X}"));
                }
                text.push('\'');
                text
            }
            other => other.to_text(),
        }
    }

    fn write_row(&self, out: &mut impl Write, row: &[Value]) -> io::Result<()> {
        match &self.mode {
            Mode::Column => Ok(()),
            Mode::Insert(table) => {
                let table = table.as_deref().unwrap_or("table");
                write!(
                    out,
                    "INSERT INTO \"{}\" VALUES(",
                    table.replace('"', "\"\"")
                )?;
                for (index, value) in row.iter().enumerate() {
                    if index > 0 {
                        out.write_all(b",")?;
                    }
                    write!(out, "{}", sql_literal(value))?;
                }
                out.write_all(b");\n")
            }
            Mode::Csv => {
                let fields: Vec<String> = row.iter().map(|value| self.csv_field(value)).collect();
                self.write_csv(out, fields.iter().map(String::as_str))
            }
            Mode::List => {
                for (index, value) in row.iter().enumerate() {
                    if index > 0 {
                        out.write_all(self.separator.as_bytes())?;
                    }
                    let text = if value.is_null() {
                        self.nullvalue.clone()
                    } else {
                        value.to_display()
                    };
                    out.write_all(text.as_bytes())?;
                }
                out.write_all(b"\n")
            }
        }
    }
}

fn sql_literal(value: &Value) -> String {
    match value {
        Value::Null => "NULL".into(),
        Value::Boolean(flag) => if *flag { "1" } else { "0" }.into(),
        Value::Integer(number) => number.to_string(),
        Value::Real(number) => number.to_string(),
        Value::Text(text) => format!("'{}'", text.replace('\'', "''")),
        Value::Blob(bytes) => {
            let mut text = String::from("X'");
            for byte in bytes {
                text.push_str(&format!("{byte:02X}"));
            }
            text.push('\'');
            text
        }
    }
}

fn apply_mode(format: &mut Format, mode: &str, table: Option<String>) -> Result<(), String> {
    match mode {
        "list" => {
            format.mode = Mode::List;
            format.separator = "|".into();
        }
        "tabs" => {
            format.mode = Mode::List;
            format.separator = "\t".into();
        }
        "csv" => {
            format.mode = Mode::Csv;
            format.separator = ",".into();
            format.footer = false;
        }
        "column" => {
            format.mode = Mode::Column;
            format.footer = false;
        }
        "insert" => {
            format.mode = Mode::Insert(table);
            format.footer = false;
        }
        other => return Err(format!("unsupported output mode: {other}")),
    }
    Ok(())
}

struct Shell {
    format: Format,
    atomic: bool,
    max_sql: usize,
    output: Output,
    quit: bool,
}

impl Shell {
    fn command(&mut self, db: &mut Database, text: &str) -> Result<(), String> {
        self.script(db, text.as_bytes(), 0, false)
    }

    fn run_sql(&mut self, db: &mut Database, sql: &str) -> Result<(), String> {
        let parsed = rusql::parser::parse_statements(sql).map_err(|e| e.to_string())?;
        for statement in parsed {
            if self.atomic
                && matches!(
                    statement,
                    Statement::Begin
                        | Statement::Commit
                        | Statement::Rollback
                        | Statement::Savepoint(_)
                        | Statement::ReleaseSavepoint(_)
                        | Statement::RollbackTo(_)
                )
            {
                return Err("transaction control is not allowed with --atomic".into());
            }
            if is_read(&statement) {
                let mut rows = db.query(sql).map_err(|e| e.to_string())?;
                let columns = rows.columns().to_vec();
                if matches!(self.format.mode, Mode::Column) {
                    const MAX_COLUMN_ROWS: usize = 1_000_000;
                    const MAX_COLUMN_BYTES: usize = 64 * 1024 * 1024;
                    let mut collected = Vec::new();
                    let mut bytes = 0usize;
                    for row in &mut rows {
                        let row = row.map_err(|e| e.to_string())?;
                        for value in &row {
                            bytes = bytes.saturating_add(value.to_display().len());
                        }
                        collected.push(row);
                        if collected.len() > MAX_COLUMN_ROWS || bytes > MAX_COLUMN_BYTES {
                            return Err(
                                ".mode column buffers the whole result; it exceeds the row or byte ceiling"
                                    .into(),
                            );
                        }
                    }
                    let count = collected.len();
                    self.format
                        .write_column(&mut self.output, &columns, &collected)
                        .map_err(|e| e.to_string())?;
                    if self.format.footer {
                        writeln!(self.output, "({count} rows)").map_err(|e| e.to_string())?;
                    }
                    continue;
                }
                self.format
                    .write_header(&mut self.output, &columns)
                    .map_err(|e| e.to_string())?;
                let mut count = 0u64;
                for row in &mut rows {
                    let row = row.map_err(|e| e.to_string())?;
                    self.format
                        .write_row(&mut self.output, &row)
                        .map_err(|e| e.to_string())?;
                    count = count.checked_add(1).ok_or("output row count overflow")?;
                }
                if self.format.footer && matches!(self.format.mode, Mode::List) {
                    writeln!(self.output, "({count} rows)").map_err(|e| e.to_string())?;
                }
            } else {
                let result = if self.atomic {
                    db.execute_deferred(&statement)
                } else {
                    db.execute(&statement)
                }
                .map_err(|e| e.to_string())?;
                match result {
                    QueryResult::Command { tag, affected } => {
                        writeln!(self.output, "{tag} {affected}").map_err(|e| e.to_string())?
                    }
                    QueryResult::Select { columns, rows } => {
                        if columns.is_empty() && rows.is_empty() {
                            continue;
                        }
                        if matches!(self.format.mode, Mode::Column) {
                            self.format
                                .write_column(&mut self.output, &columns, &rows)
                                .map_err(|e| e.to_string())?;
                            if self.format.footer {
                                writeln!(self.output, "({} rows)", rows.len())
                                    .map_err(|e| e.to_string())?;
                            }
                        } else {
                            self.format
                                .write_header(&mut self.output, &columns)
                                .map_err(|e| e.to_string())?;
                            for row in &rows {
                                self.format
                                    .write_row(&mut self.output, row)
                                    .map_err(|e| e.to_string())?;
                            }
                            if self.format.footer && matches!(self.format.mode, Mode::List) {
                                writeln!(self.output, "({} rows)", rows.len())
                                    .map_err(|e| e.to_string())?;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn script(
        &mut self,
        db: &mut Database,
        input: impl Read,
        depth: usize,
        interactive: bool,
    ) -> Result<(), String> {
        if depth > 8 {
            return Err("nested .read depth exceeds 8".into());
        }
        let mut reader = ScriptReader::new(input, self.max_sql);
        while !self.quit {
            let Some(item) = reader
                .read(true, |continuation| {
                    if interactive {
                        self.output.flush()?;
                        let mut stderr = io::stderr().lock();
                        stderr.write_all(if continuation { b"  ...> " } else { b"rusql> " })?;
                        stderr.flush()?;
                    }
                    Ok(())
                })
                .map_err(|e| e.to_string())?
            else {
                break;
            };
            let result = match item {
                ScriptItem::Sql(sql) => self.run_sql(db, sql),
                ScriptItem::Dot(line) => self.dot(db, line, depth),
            };
            if let Err(error) = result {
                if !interactive || self.atomic {
                    return Err(error);
                }
                eprintln!("error: {error}");
            }
        }
        Ok(())
    }

    fn dot(&mut self, db: &mut Database, line: &str, depth: usize) -> Result<(), String> {
        let body = line.strip_prefix('.').unwrap_or(line).trim();
        let (name, rest) = match body.split_once(char::is_whitespace) {
            Some((name, rest)) => (name, rest.trim()),
            None => (body, ""),
        };
        match name {
            "help" => writeln!(self.output, "{DOT_HELP}").map_err(|e| e.to_string()),
            "quit" | "exit" => {
                self.quit = true;
                Ok(())
            }
            "headers" | "header" => {
                self.format.headers = parse_bool(rest, ".headers")?;
                Ok(())
            }
            "footer" => {
                self.format.footer = parse_bool(rest, ".footer")?;
                Ok(())
            }
            "separator" => {
                let args = split_dot_args(rest)?;
                let [value] = args.as_slice() else {
                    return Err(".separator requires one string".into());
                };
                self.format.separator = unescape(value);
                Ok(())
            }
            "nullvalue" => {
                let args = split_dot_args(rest)?;
                let [value] = args.as_slice() else {
                    return Err(".nullvalue requires one string".into());
                };
                self.format.nullvalue = unescape(value);
                Ok(())
            }
            "mode" => {
                let mut words = rest.split_whitespace();
                let mode = words.next().ok_or(".mode requires an argument")?;
                let table = if mode == "insert" {
                    words.next().map(str::to_string)
                } else {
                    None
                };
                if words.next().is_some() {
                    return Err(".mode takes at most one table name in insert mode".into());
                }
                apply_mode(&mut self.format, mode, table)
            }
            "tables" => {
                let names = schema_names(db)?;
                let args = split_dot_args(rest)?;
                let pattern = single_pattern(name, &args)?;
                let mut shown: Vec<String> = names
                    .into_iter()
                    .filter(|(_, kind, name)| {
                        matches!(kind.as_str(), "table" | "view")
                            && pattern.is_none_or(|p| like_match(p, name))
                    })
                    .map(|(_, _, name)| name)
                    .collect();
                shown.sort_by_key(|name| name.to_ascii_lowercase());
                if !shown.is_empty() {
                    writeln!(self.output, "{}", shown.join(" ")).map_err(|e| e.to_string())?;
                }
                Ok(())
            }
            "indexes" => {
                let names = schema_names(db)?;
                let args = split_dot_args(rest)?;
                let pattern = single_pattern(name, &args)?;
                let mut found = Vec::new();
                for (_, kind, table) in names {
                    if kind != "table" || !pattern.is_none_or(|p| like_match(p, &table)) {
                        continue;
                    }
                    let sql = format!("PRAGMA index_list({})", quote_ident(&table));
                    let rows = query_rows(db, &sql)?;
                    for row in rows {
                        if let Some(Value::Text(name)) = row.get(1) {
                            found.push(name.clone());
                        }
                    }
                }
                found.sort_by_key(|name| name.to_ascii_lowercase());
                found.dedup();
                if !found.is_empty() {
                    writeln!(self.output, "{}", found.join(" ")).map_err(|e| e.to_string())?;
                }
                Ok(())
            }
            "schema" | "dump" => {
                let args = split_dot_args(rest)?;
                let snapshot = db.snapshot().map_err(|e| e.to_string())?;
                if name == "schema" {
                    let pattern = single_pattern(name, &args)?;
                    snapshot.schema_sql_filtered(&mut self.output, |owner| {
                        pattern.is_none_or(|p| like_match(p, owner))
                    })
                } else {
                    snapshot.dump_sql_filtered(&mut self.output, |owner| {
                        args.is_empty() || args.iter().any(|p| like_match(p, owner))
                    })
                }
                .map_err(|e| e.to_string())
            }
            "databases" => {
                for row in query_rows(db, "PRAGMA database_list")? {
                    let name = row
                        .get(1)
                        .map(Value::to_display)
                        .unwrap_or_else(|| "main".into());
                    let file = row.get(2).map(Value::to_display).unwrap_or_default();
                    writeln!(self.output, "{name}: {file}").map_err(|e| e.to_string())?;
                }
                Ok(())
            }
            "read" => {
                let args = split_dot_args(rest)?;
                let [path] = args.as_slice() else {
                    return Err(".read requires one file path".into());
                };
                let file = File::open(path).map_err(|e| e.to_string())?;
                self.script(db, file, depth + 1, false)
            }
            "import" => {
                let args = split_dot_args(rest)?;
                let [path, table] = args.as_slice() else {
                    return Err(".import requires FILE and TABLE".into());
                };
                let file = File::open(path).map_err(|e| e.to_string())?;
                let count = db.import_csv(table, file).map_err(|e| e.to_string())?;
                writeln!(self.output, "COPY {count}").map_err(|e| e.to_string())
            }
            other => Err(format!("unknown dot command: .{other}")),
        }
    }
}

fn parse_bool(text: &str, command: &str) -> Result<bool, String> {
    match text.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" => Ok(true),
        "off" | "false" | "no" | "0" => Ok(false),
        _ => Err(format!("{command} requires on or off")),
    }
}

fn unescape(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some('t') => out.push('\t'),
            Some('n') => out.push('\n'),
            Some('r') => out.push('\r'),
            Some('\\') => out.push('\\'),
            Some(other) => {
                out.push('\\');
                out.push(other);
            }
            None => out.push('\\'),
        }
    }
    out
}

fn single_pattern<'a>(command: &str, args: &'a [String]) -> Result<Option<&'a str>, String> {
    match args {
        [] => Ok(None),
        [value] => Ok(Some(value)),
        _ => Err(format!(".{command} accepts at most one pattern")),
    }
}

fn split_dot_args(text: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut quote: Option<char> = None;
    let mut has = false;
    for ch in text.chars() {
        match quote {
            Some(delimiter) => {
                if ch == delimiter {
                    quote = None;
                } else {
                    current.push(ch);
                }
            }
            None if ch == '\'' || ch == '"' => {
                quote = Some(ch);
                has = true;
            }
            None if ch.is_whitespace() => {
                if has {
                    args.push(std::mem::take(&mut current));
                    has = false;
                }
            }
            None => {
                current.push(ch);
                has = true;
            }
        }
    }
    if quote.is_some() {
        return Err("unterminated quoted dot-command argument".into());
    }
    if has {
        args.push(current);
    }
    Ok(args)
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn query_rows(db: &mut Database, sql: &str) -> Result<Vec<Vec<Value>>, String> {
    let cursor = db.query(sql).map_err(|e| e.to_string())?;
    let mut rows = Vec::new();
    for row in cursor {
        rows.push(row.map_err(|e| e.to_string())?);
    }
    Ok(rows)
}

fn schema_names(db: &mut Database) -> Result<Vec<(String, String, String)>, String> {
    let mut names = Vec::new();
    for row in query_rows(db, "PRAGMA table_list")? {
        if let (Some(Value::Text(schema)), Some(Value::Text(name)), Some(Value::Text(kind))) =
            (row.first(), row.get(1), row.get(2))
        {
            names.push((schema.clone(), kind.clone(), name.clone()));
        }
    }
    Ok(names)
}

fn like_match(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.to_ascii_lowercase().chars().collect();
    let text: Vec<char> = text.to_ascii_lowercase().chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let mut star = usize::MAX;
    let mut mark = 0usize;
    while ti < text.len() {
        if pi < pattern.len()
            && (pattern[pi] == '_' || (pattern[pi] != '%' && pattern[pi] == text[ti]))
        {
            pi += 1;
            ti += 1;
        } else if pi < pattern.len() && pattern[pi] == '%' {
            star = pi;
            mark = ti;
            pi += 1;
        } else if star != usize::MAX {
            pi = star + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < pattern.len() && pattern[pi] == '%' {
        pi += 1;
    }
    pi == pattern.len()
}

/// Legacy helper retained for unit tests of the original statement splitter.
#[cfg(test)]
fn statements(
    input: impl Read,
    max: usize,
    mut execute: impl FnMut(&str) -> Result<(), String>,
) -> Result<(), String> {
    rusql::v2::disk::interchange::statements(input, max, |sql| {
        execute(sql).map_err(|error| rusql::v2::Error::new(rusql::v2::ErrorKind::Sql, error))
    })
    .map_err(|error| error.to_string())
}

fn input_file(path: &str) -> Result<Box<dyn Read>, String> {
    if path == "-" {
        Ok(Box::new(io::stdin()))
    } else {
        Ok(Box::new(File::open(path).map_err(|e| e.to_string())?))
    }
}
fn write_file(
    path: &str,
    write: impl FnOnce(&mut dyn Write) -> Result<(), String>,
) -> Result<(), String> {
    if path == "-" {
        let mut output = io::stdout().lock();
        write(&mut output)?;
        return output.flush().map_err(|e| e.to_string());
    }
    let mut write = Some(write);
    let mut failure = None;
    let result = rusql::storage::wal::atomic_create_streaming(std::path::Path::new(path), |file| {
        let write = write.take().expect("write callback is called once");
        let mut output = BufWriter::new(file);
        let result =
            write(&mut output).and_then(|()| output.flush().map_err(|error| error.to_string()));
        match result {
            Ok(()) => Ok(()),
            Err(error) => {
                failure = Some(error);
                Err(io::Error::other("export write failed"))
            }
        }
    });
    match result {
        Ok(()) => Ok(()),
        Err(error) => match failure {
            Some(original) => Err(original),
            None => Err(error.to_string()),
        },
    }
}

struct Output {
    writer: BufWriter<Box<dyn Write>>,
    staged: Option<(PathBuf, File)>,
}
impl Output {
    fn new(staged: bool) -> io::Result<Self> {
        if !staged {
            return Ok(Self {
                writer: BufWriter::new(Box::new(io::stdout())),
                staged: None,
            });
        }
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let directory = std::env::var_os("RUSQL_TEMP_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(io::Error::other)?
            .as_nanos();
        for _ in 0..64 {
            let path = directory.join(format!(
                "rusql-output-{}-{stamp}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            let mut options = OpenOptions::new();
            options.read(true).write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&path) {
                Ok(file) => {
                    let copy = match file.try_clone() {
                        Ok(copy) => copy,
                        Err(error) => {
                            drop(file);
                            let _ = std::fs::remove_file(path);
                            return Err(error);
                        }
                    };
                    return Ok(Self {
                        writer: BufWriter::new(Box::new(copy)),
                        staged: Some((path, file)),
                    });
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::other("unable to create atomic output spool"))
    }
    fn publish(&mut self) -> io::Result<()> {
        self.writer.flush()?;
        if let Some((_, file)) = &mut self.staged {
            file.seek(SeekFrom::Start(0))?;
            let mut stdout = io::stdout().lock();
            io::copy(file, &mut stdout)?;
            stdout.flush()?;
        }
        Ok(())
    }
}
impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.writer.write(bytes)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}
impl Drop for Output {
    fn drop(&mut self) {
        if let Some((path, _)) = &self.staged {
            let _ = std::fs::remove_file(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::statements;
    #[test]
    fn statement_reader_respects_quoted_delimiters_comments_and_final_statement() {
        let source =
            "SELECT ';', 'a'';b'; /* ; /* ; */ */ SELECT `semi;colon` FROM t; -- ;\nSELECT 3";
        let mut read = Vec::new();
        statements(source.as_bytes(), 1000, |sql| {
            read.push(sql.to_string());
            Ok(())
        })
        .unwrap();
        assert_eq!(read.len(), 3);
        assert!(read[0].contains("'a'';b'"));
        assert!(read[1].contains("`semi;colon`"));
        assert!(read[2].ends_with("SELECT 3"));
    }
    #[test]
    fn input_bound_is_per_statement_and_enforced_before_unbounded_read() {
        let mut count = 0;
        statements("SELECT 1;SELECT 2;".as_bytes(), 9, |_| {
            count += 1;
            Ok(())
        })
        .unwrap();
        assert_eq!(count, 2);
        assert!(statements("SELECT '123456789';".as_bytes(), 9, |_| Ok(()))
            .unwrap_err()
            .contains("byte limit"));
    }
}
