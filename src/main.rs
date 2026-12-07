//! `rusql` — interactive SQL shell and script runner.

use std::io::{self, IsTerminal, Read, Write};
use std::process::ExitCode;

use rusql::lexer::{tokenize, Token};
use rusql::{Database, QueryResult, Value};

enum Input {
    Sql(String),
    File(String),
}

#[derive(Default)]
struct Options {
    database: Option<String>,
    input: Option<Input>,
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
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
            "--execute" | "-e" | "--file" | "-f" if !positional_only => {
                if options.input.is_some() {
                    return Err("use only one --execute or --file option".to_string());
                }
                let value = args
                    .next()
                    .ok_or_else(|| format!("{arg} requires an argument"))?;
                options.input = Some(if arg == "--execute" || arg == "-e" {
                    Input::Sql(value)
                } else {
                    Input::File(value)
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

    let mut db = match options.database {
        Some(path) => Database::open(&path).map_err(|e| format!("opening '{path}': {e}"))?,
        None => Database::new(),
    };

    let input = match options.input {
        Some(Input::Sql(sql)) => sql,
        Some(Input::File(path)) if path != "-" => {
            std::fs::read_to_string(&path).map_err(|e| format!("reading '{path}': {e}"))?
        }
        None if io::stdin().is_terminal() => return run_shell(&mut db),
        _ => {
            let mut sql = String::new();
            io::stdin()
                .read_to_string(&mut sql)
                .map_err(|e| format!("reading stdin: {e}"))?;
            sql
        }
    };
    execute_and_print(&mut db, &input)?;
    if db.in_transaction() {
        return Err(
            "script ended with an open transaction; changes were not committed".to_string(),
        );
    }
    Ok(())
}

fn execute_and_print(db: &mut Database, sql: &str) -> Result<(), String> {
    let results = db.execute_sql(sql).map_err(|e| e.to_string())?;
    for result in results {
        print_result(result);
    }
    Ok(())
}

fn run_shell(db: &mut Database) -> Result<(), String> {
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
                if handle_command(rest, db) {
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
    println!("rusql — a small SQL database engine in Rust\n");
    println!("Usage: rusql [database-file] [OPTIONS]\n");
    println!("Options:");
    println!("  -e, --execute SQL  Execute SQL and exit");
    println!("  -f, --file PATH    Execute a UTF-8 SQL file (use '-' for stdin)");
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
    println!("  BEGIN / COMMIT / ROLLBACK");
    println!(
        "\nShell commands: \\help  \\tables  \\schema  \\open <file>  \\save [file]  \\reset  \\q"
    );
}

/// Returns true when the shell should exit.
fn handle_command(cmd: &str, db: &mut Database) -> bool {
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
                match Database::open(arg) {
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
    use super::{complete_statement_end, finish_shell};
    use rusql::Database;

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
