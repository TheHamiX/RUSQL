//! Explicit resident reference-engine shell; persistent production SQL uses `rusql`.

use std::io::{self, IsTerminal, Read, Write};
use std::process::ExitCode;

use rusql::lexer::{tokenize, Token};
use rusql::{Limits, MemoryDatabase as Database, OpenOptions, QueryResult, Value};

enum Input {
    Sql(String),
    File(String),
    ImportCsv { table: String, path: String },
    ExportCsv { table: String, path: String },
    Dump(String),
    Restore(String),
}

#[derive(Default)]
struct Options {
    database: Option<String>,
    input: Option<Input>,
    read_only: bool,
    busy_timeout: Option<std::time::Duration>,
}

fn main() -> ExitCode {
    let worker = std::thread::Builder::new()
        .name("rusql-memory".into())
        .stack_size(16 * 1024 * 1024)
        .spawn(run);
    match worker {
        Ok(handle) => match handle.join() {
            Ok(Ok(())) => ExitCode::SUCCESS,
            Ok(Err(error)) => {
                eprintln!("error: {error}");
                ExitCode::FAILURE
            }
            Err(_) => {
                eprintln!("error: shell thread panicked");
                ExitCode::FAILURE
            }
        },
        Err(error) => {
            eprintln!("error: spawning shell thread: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), String> {
    let mut options = Options::default();
    let mut args = std::env::args().skip(1);
    let mut positional_only = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" if !positional_only => positional_only = true,
            "--help" | "-h" if !positional_only => {
                print_help();
                return Ok(());
            }
            "--version" | "-V" if !positional_only => {
                println!("rusql {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--read-only" if !positional_only => {
                if options.read_only {
                    return Err("--read-only may only be specified once".into());
                }
                options.read_only = true;
            }
            "--busy-timeout" if !positional_only => {
                if options.busy_timeout.is_some() {
                    return Err("--busy-timeout may only be specified once".into());
                }
                let value = args.next().ok_or("--busy-timeout requires milliseconds")?;
                if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
                    return Err("--busy-timeout requires unsigned integer milliseconds".into());
                }
                let millis = value
                    .parse::<u64>()
                    .map_err(|_| "--busy-timeout milliseconds are out of range")?;
                options.busy_timeout = Some(std::time::Duration::from_millis(millis));
            }
            "--execute" | "-e" | "--file" | "-f" | "--dump" | "--restore" if !positional_only => {
                if options.input.is_some() {
                    return Err("use only one SQL input, CSV, dump or restore mode".to_string());
                }
                let value = args
                    .next()
                    .ok_or_else(|| format!("{arg} requires an argument"))?;
                options.input = Some(match arg.as_str() {
                    "--execute" | "-e" => Input::Sql(value),
                    "--dump" => Input::Dump(value),
                    "--restore" => Input::Restore(value),
                    _ => Input::File(value),
                });
            }
            "--import-csv" | "--export-csv" if !positional_only => {
                if options.input.is_some() {
                    return Err("use only one SQL input, CSV, dump or restore mode".to_string());
                }
                let table = args
                    .next()
                    .ok_or_else(|| format!("{arg} requires TABLE and PATH"))?;
                let path = args
                    .next()
                    .ok_or_else(|| format!("{arg} requires TABLE and PATH"))?;
                options.input = Some(if arg == "--import-csv" {
                    Input::ImportCsv { table, path }
                } else {
                    Input::ExportCsv { table, path }
                });
            }
            _ if !positional_only && arg.starts_with('-') => {
                return Err(format!("unknown option: {arg}; use --help for usage"));
            }
            _ => {
                if options.database.replace(arg).is_some() {
                    return Err("only one database file may be specified".to_string());
                }
            }
        }
    }

    if options.database.is_none() && (options.read_only || options.busy_timeout.is_some()) {
        return Err("--read-only and --busy-timeout require a database file".into());
    }
    if options.read_only
        && matches!(
            options.input,
            Some(Input::ImportCsv { .. } | Input::Restore(_))
        )
    {
        return Err("CSV import and restore are unavailable in read-only mode".into());
    }
    let connection_options = OpenOptions {
        read_only: options.read_only,
        busy_timeout: options.busy_timeout.unwrap_or_default(),
        ..OpenOptions::default()
    };
    let database_path = options.database.clone();
    let mut db = match options.database {
        Some(path) => Database::open_with_options(&path, connection_options)
            .map_err(|e| format!("opening '{path}': {e}"))?,
        None => Database::new(),
    };

    match &options.input {
        Some(Input::ImportCsv { table, path }) => {
            let csv = read_input(path, Limits::default().max_sql_bytes)?;
            let affected = db.import_csv(table, &csv).map_err(|e| e.to_string())?;
            println!("IMPORT {affected}");
            return Ok(());
        }
        Some(Input::ExportCsv { table, path }) => {
            let csv = db.export_csv(table).map_err(|e| e.to_string())?;
            write_output(path, database_path.as_deref(), csv.as_bytes())?;
            return Ok(());
        }
        Some(Input::Dump(path)) => {
            let dump = db.dump_sql().map_err(|e| e.to_string())?;
            write_output(path, database_path.as_deref(), dump.as_bytes())?;
            return Ok(());
        }
        Some(Input::Restore(path)) => {
            let dump = read_input(path, Limits::default().max_sql_bytes)?;
            db.restore_sql(&dump).map_err(|e| e.to_string())?;
            return Ok(());
        }
        _ => {}
    }
    let input = match options.input {
        Some(
            Input::ImportCsv { .. } | Input::ExportCsv { .. } | Input::Dump(_) | Input::Restore(_),
        ) => {
            unreachable!("interchange modes returned above")
        }
        Some(Input::Sql(sql)) => sql,
        Some(Input::File(path)) if path != "-" => {
            read_input(&path, Limits::default().max_sql_bytes)?
        }
        None if io::stdin().is_terminal() => return run_shell(&mut db, connection_options),
        _ => read_input("-", Limits::default().max_sql_bytes)?,
    };
    execute_and_print(&mut db, &input)?;
    if db.in_transaction() {
        return Err(
            "script ended with an open transaction; changes were not committed".to_string(),
        );
    }
    Ok(())
}

fn read_input(path: &str, limit: usize) -> Result<String, String> {
    if path == "-" {
        read_limited(io::stdin().lock(), limit).map_err(|error| format!("reading stdin: {error}"))
    } else {
        let file =
            std::fs::File::open(path).map_err(|error| format!("reading '{path}': {error}"))?;
        if file.metadata().map_err(|error| error.to_string())?.len() > limit as u64 {
            return Err(format!("reading '{path}': input byte limit exceeded"));
        }
        read_limited(file, limit).map_err(|error| format!("reading '{path}': {error}"))
    }
}

fn read_limited(mut reader: impl Read, limit: usize) -> Result<String, String> {
    let mut bytes = Vec::new();
    let mut chunk = [0; 8192];
    while bytes.len() < limit {
        let size = chunk.len().min(limit - bytes.len());
        let count = reader
            .read(&mut chunk[..size])
            .map_err(|error| error.to_string())?;
        if count == 0 {
            return String::from_utf8(bytes).map_err(|_| "input is not valid UTF-8".into());
        }
        bytes
            .try_reserve_exact(count)
            .map_err(|_| "input allocation failed".to_string())?;
        bytes.extend_from_slice(&chunk[..count]);
    }
    if reader
        .read(&mut chunk[..1])
        .map_err(|error| error.to_string())?
        != 0
    {
        return Err("input byte limit exceeded".into());
    }
    String::from_utf8(bytes).map_err(|_| "input is not valid UTF-8".into())
}

fn write_output(path: &str, database: Option<&str>, data: &[u8]) -> Result<(), String> {
    if path == "-" {
        io::stdout()
            .lock()
            .write_all(data)
            .map_err(|error| format!("writing stdout: {error}"))
    } else {
        export_file(
            std::path::Path::new(path),
            database.map(std::path::Path::new),
            data,
        )
    }
}

fn export_file(
    destination: &std::path::Path,
    database: Option<&std::path::Path>,
    data: &[u8],
) -> Result<(), String> {
    use std::fs::{self, OpenOptions};
    use std::sync::atomic::{AtomicUsize, Ordering};
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    if let Some(database) = database {
        if same_file(destination, database)? || same_destination(destination, database)? {
            return Err("export destination is the database file".into());
        }
        for suffix in [".lock", ".journal", ".wal"] {
            let mut sidecar = database.as_os_str().to_os_string();
            sidecar.push(suffix);
            let sidecar = std::path::PathBuf::from(sidecar);
            if same_file(destination, &sidecar)? || same_destination(destination, &sidecar)? {
                return Err("export destination is a database sidecar".into());
            }
        }
    }
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut temporary = None;
    for _ in 0..100 {
        let candidate = parent.join(format!(
            ".rusql-export-{}-{}.tmp",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(&candidate) {
            Ok(file) => {
                temporary = Some((candidate, file));
                break;
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(format!("creating export temporary file: {error}")),
        }
    }
    let (temp, mut file) =
        temporary.ok_or_else(|| "could not create an export temporary file".to_string())?;
    let result = (|| -> io::Result<()> {
        if let Ok(metadata) = fs::metadata(destination) {
            file.set_permissions(metadata.permissions())?;
        }
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temp, destination)?;
        if let Ok(directory) = fs::File::open(parent) {
            let _ = directory.sync_all();
        }
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result.map_err(|e| format!("exporting '{}': {e}", destination.display()))
}

fn same_destination(a: &std::path::Path, b: &std::path::Path) -> Result<bool, String> {
    let resolve = |path: &std::path::Path| -> Result<std::path::PathBuf, String> {
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or(std::path::Path::new("."));
        let name = path
            .file_name()
            .ok_or_else(|| "export path needs a file name".to_string())?;
        Ok(parent
            .canonicalize()
            .map_err(|error| error.to_string())?
            .join(name))
    };
    Ok(resolve(a)? == resolve(b)?)
}

fn same_file(a: &std::path::Path, b: &std::path::Path) -> Result<bool, String> {
    use std::fs;
    let left = match fs::metadata(a) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("checking export destination: {e}")),
    };
    let right = match fs::metadata(b) {
        Ok(meta) => meta,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("checking database path: {e}")),
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if left.dev() == right.dev() && left.ino() == right.ino() {
            return Ok(true);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (left, right);
    }
    Ok(fs::canonicalize(a).map_err(|e| e.to_string())?
        == fs::canonicalize(b).map_err(|e| e.to_string())?)
}

fn execute_and_print(db: &mut Database, sql: &str) -> Result<(), String> {
    let results = db.execute_sql(sql).map_err(|e| e.to_string())?;
    for result in results {
        print_result(result);
    }
    Ok(())
}

fn run_shell(db: &mut Database, connection_options: OpenOptions) -> Result<(), String> {
    println!(
        "rusql {} — a SQL engine written in Rust",
        env!("CARGO_PKG_VERSION")
    );
    println!("Type \\help for help, \\q to quit. Statements end with ';'.\n");

    let stdin = io::stdin();
    let mut buffer = String::new();
    loop {
        let prompt = if !buffer.is_empty() {
            "       ...> "
        } else if db.in_transaction() {
            "rusql(tx)> "
        } else {
            "rusql> "
        };
        print!("{prompt}");
        io::stdout().flush().map_err(|e| e.to_string())?;

        let mut line = String::new();
        if stdin.read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            // A final statement is valid without a trailing semicolon. Never
            // silently drop pending input at EOF; malformed SQL returns an error.
            let result = execute_and_print(db, &buffer);
            finish_shell(db);
            return result;
        }

        let trimmed = line.trim();
        if trimmed == "\\reset" {
            buffer.clear();
            continue;
        }
        if buffer.is_empty() {
            if trimmed.is_empty() {
                continue;
            }
            if let Some(rest) = trimmed.strip_prefix('\\') {
                if handle_command(rest, db, connection_options) {
                    finish_shell(db);
                    return Ok(());
                }
                continue;
            }
            if trimmed.eq_ignore_ascii_case("quit") || trimmed.eq_ignore_ascii_case("exit") {
                finish_shell(db);
                return Ok(());
            }
        }

        buffer.push_str(&line);
        if let Some(end) = complete_statement_end(&buffer) {
            let sql: String = buffer.drain(..end).collect();
            if let Err(e) = execute_and_print(db, &sql) {
                eprintln!("error: {e}");
            }
        }
        // Discard complete comments and whitespace after a statement, so the
        // next shell command is still recognized. Keep incomplete comments.
        if matches!(tokenize(&buffer).as_deref(), Ok([Token::Eof])) {
            buffer.clear();
        }
    }
}

fn finish_shell(db: &mut Database) {
    if db.in_transaction() {
        eprintln!("warning: rolling back the uncommitted transaction before exiting");
        // in_transaction() above guarantees there is a snapshot to discard.
        let _ = db.rollback();
    }
}

/// Last semicolon outside quoted strings/identifiers and comments. Returning a
/// byte offset permits executing complete statements before unfinished input.
fn complete_statement_end(sql: &str) -> Option<usize> {
    let bytes = sql.as_bytes();
    let mut i = 0;
    let mut quote = None;
    let mut block_depth = 0;
    let mut line_comment = false;
    let mut end = None;
    while i < bytes.len() {
        let c = bytes[i];
        let next = bytes.get(i + 1).copied();
        if line_comment {
            if c == b'\n' {
                line_comment = false;
            }
        } else if block_depth > 0 {
            if c == b'/' && next == Some(b'*') {
                block_depth += 1;
                i += 1;
            } else if c == b'*' && next == Some(b'/') {
                block_depth -= 1;
                i += 1;
            }
        } else if let Some(q) = quote {
            if c == q {
                if next == Some(q) {
                    i += 1;
                } else {
                    quote = None;
                }
            }
        } else if c == b'-' && next == Some(b'-') {
            line_comment = true;
            i += 1;
        } else if c == b'/' && next == Some(b'*') {
            block_depth = 1;
            i += 1;
        } else if matches!(c, b'\'' | b'"' | b'`') {
            quote = Some(c);
        } else if c == b';' {
            end = Some(i + 1);
        }
        i += 1;
    }
    end
}

fn print_help() {
    println!("Disk-backed SQL with bounded RAM: rusql --disk DATABASE [-e SQL | -f FILE] [--atomic] [--checkpoint]");
    println!("rusql — a small SQL database engine in Rust\n");
    println!("Usage: rusql [database-file] [OPTIONS]\n");
    println!("Options:");
    println!("  -e, --execute SQL  Execute SQL and exit");
    println!("  -f, --file PATH    Execute a UTF-8 SQL file (use '-' for stdin)");
    println!("      --import-csv TABLE PATH  Append CSV to an existing table (use '-' for stdin)");
    println!("      --export-csv TABLE PATH  Export CSV (use '-' for stdout)");
    println!("      --dump PATH     Export portable SQL schema and rows (use '-' for stdout)");
    println!("      --restore PATH  Restore a UTF-8 SQL dump atomically (use '-' for stdin)");
    println!("      --read-only     Open an existing database with a shared reader lock");
    println!("      --busy-timeout MS  Wait up to MS milliseconds for a database lock");
    println!("  -h, --help         Show this help");
    println!("  -V, --version      Show the version");
    println!("  --                Treat remaining arguments as a database path");
    println!("\nWithout a database file, use an in-memory database.");
    println!("Without -e/-f, read SQL from piped stdin or start an interactive shell.");
    println!("Multiple statements require semicolons; the last semicolon is optional.");
    println!("Script errors and uncommitted transactions return a nonzero exit status.");
    println!("Expressions support up to 64 nested parser levels and 128 AST levels.");
    println!("\nSupported statements:");
    println!("  CREATE TABLE / DROP TABLE / ALTER TABLE / CREATE [UNIQUE] INDEX / DROP INDEX");
    println!("  INSERT / UPDATE / DELETE");
    println!("  SELECT ... FROM ... [JOIN] [WHERE] [GROUP BY] [HAVING] [ORDER BY] [LIMIT]");
    println!("  SELECT ... UNION [ALL] SELECT ... [ORDER BY output_name] [LIMIT]");
    println!("  BEGIN / COMMIT / ROLLBACK");
    println!(
        "\nShell commands: \\help  \\tables  \\schema  \\open <file>  \\save [file]  \\reset  \\q"
    );
}

/// Returns true when the shell should exit.
fn handle_command(cmd: &str, db: &mut Database, connection_options: OpenOptions) -> bool {
    let mut parts = cmd.splitn(2, char::is_whitespace);
    let name = parts.next().unwrap_or("");
    let arg = parts.next().map(str::trim).unwrap_or("");
    match name {
        "q" | "quit" | "exit" => return true,
        "help" | "?" => print_help(),
        "tables" => {
            let tables = db.table_names();
            if tables.is_empty() {
                println!("(no tables)");
            } else {
                for t in tables {
                    println!("{t}");
                }
            }
        }
        "schema" => print!("{}", db.schema_text()),
        "open" => {
            if db.in_transaction() {
                eprintln!("error: commit or roll back the current transaction before opening another database");
            } else if arg.is_empty() {
                eprintln!("usage: \\open <file>");
            } else {
                match Database::open_with_options(arg, connection_options) {
                    Ok(new) => {
                        *db = new;
                        println!("opened {arg}");
                    }
                    Err(e) => eprintln!("error: {e}"),
                }
            }
        }
        "save" => {
            if arg.is_empty() {
                match db.save() {
                    Ok(()) => println!("saved"),
                    Err(e) => eprintln!("error: {e}"),
                }
            } else {
                match db.save_as(arg) {
                    Ok(()) => println!("saved to {arg}"),
                    Err(e) => eprintln!("error: {e}"),
                }
            }
        }
        other => eprintln!("unknown command: \\{other}"),
    }
    false
}

fn print_result(result: QueryResult) {
    match result {
        QueryResult::Select { columns, rows } => {
            if columns.is_empty() && rows.is_empty() {
                return;
            }
            let mut widths: Vec<usize> = columns.iter().map(|c| c.chars().count()).collect();
            let display: Vec<Vec<String>> = rows
                .iter()
                .map(|row| row.iter().map(Value::to_display).collect())
                .collect();
            for row in &display {
                for (i, cell) in row.iter().enumerate() {
                    widths[i] = widths[i].max(cell.chars().count());
                }
            }

            let mut header = String::new();
            for (i, c) in columns.iter().enumerate() {
                if i > 0 {
                    header.push_str("  ");
                }
                header.push_str(&pad(c, widths[i]));
            }
            println!("{header}");
            let rule: String = widths
                .iter()
                .map(|w| "-".repeat(*w))
                .collect::<Vec<_>>()
                .join("  ");
            println!("{rule}");
            for row in &display {
                let line: Vec<String> = row
                    .iter()
                    .enumerate()
                    .map(|(i, c)| pad(c, widths[i]))
                    .collect();
                println!("{}", line.join("  "));
            }
            let n = rows.len();
            println!("\n({n} row{})", if n == 1 { "" } else { "s" });
        }
        QueryResult::Command { tag, affected } => {
            if affected > 0 {
                println!("{tag} {affected}");
            } else {
                println!("{tag}");
            }
        }
    }
}

fn pad(s: &str, width: usize) -> String {
    let len = s.chars().count();
    if len >= width {
        s.to_string()
    } else {
        format!("{s}{}", " ".repeat(width - len))
    }
}

#[cfg(test)]
mod tests {
    use super::{complete_statement_end, finish_shell, read_limited};
    use rusql::MemoryDatabase as Database;

    #[test]
    fn shell_exit_discards_an_open_transaction() {
        let mut db = Database::new();
        db.execute_sql("BEGIN; CREATE TABLE pending (v INT)")
            .unwrap();
        finish_shell(&mut db);
        assert!(!db.in_transaction());
        assert!(db.table_names().is_empty());
    }

    #[test]
    fn bounded_reads_accept_exact_limit_and_reject_overflow_or_invalid_utf8() {
        assert_eq!(read_limited("سلام".as_bytes(), 8).unwrap(), "سلام");
        assert_eq!(read_limited(b"".as_slice(), 0).unwrap(), "");
        assert!(read_limited(b"x".as_slice(), 0)
            .unwrap_err()
            .contains("limit"));
        assert!(read_limited(b"four".as_slice(), 3)
            .unwrap_err()
            .contains("limit"));
        assert!(read_limited(b"\xff".as_slice(), 1)
            .unwrap_err()
            .contains("UTF-8"));
    }

    #[test]
    fn shell_statement_boundaries_respect_quotes_and_nested_comments() {
        for sql in [
            "SELECT ';'",
            "SELECT 'it''s;still a string'",
            "SELECT \"semi;colon\"",
            "SELECT `semi;colon`",
            "-- ;\nSELECT 1",
            "/* ; /* ; */ ; */ SELECT 1",
            "SELECT 1 /* ; unfinished",
        ] {
            assert_eq!(complete_statement_end(sql), None, "{sql}");
        }
        for (sql, expected) in [
            ("SELECT 1; -- ; trailing", "SELECT 1;"),
            ("SELECT 1; SELECT 'partial;", "SELECT 1;"),
            ("SELECT 1; SELECT 2; /* ;", "SELECT 1; SELECT 2;"),
            ("SELECT 'سلام;';", "SELECT 'سلام;';"),
        ] {
            assert_eq!(
                complete_statement_end(sql).map(|i| &sql[..i]),
                Some(expected)
            );
        }
    }
}
