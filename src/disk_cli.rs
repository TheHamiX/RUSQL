//! Disk-authoritative SQL script runner with bounded input and row output.

use rusql::{
    ast::Statement,
    v2::{disk::Database, spill::Config},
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
    checkpoint: bool,
    cache_pages: Option<usize>,
    sort_bytes: Option<usize>,
    import: Option<String>,
    export: Option<String>,
}
enum Input {
    Sql(String),
    File(String),
    ImportCsv { table: String, path: String },
    ExportCsv { table: String, path: String },
    Dump(String),
    Restore(String),
}

pub fn run() -> Result<(), String> {
    let mut args = Args::default();
    let mut words = std::env::args().skip(1).peekable();
    if words.peek().is_some_and(|arg| arg == "--disk") {
        words.next();
    }
    let mut positional = false;
    while let Some(word) = words.next() {
        match word.as_str() {
            "--" if !positional => positional = true,
            "--help" | "-h" if !positional => {
                println!(
                    "rusql DATABASE [-e SQL | -f FILE] [--atomic] [--checkpoint]\n\
                    SQL executes from disk pages with bounded caches and work files.\n\
                    -f - reads stdin; SELECT output streams. DATABASE is required.\n\
                    --cache-pages N bounds the page cache; --sort-bytes N bounds sort runs.\n\
                    --import-csv TABLE PATH / --export-csv TABLE PATH stream typed CSV.\n\
                    --dump PATH / --restore PATH stream SQL; PATH - uses stdin/stdout.\n\
                    --import SOURCE migrates to a fresh DATABASE; --export DEST writes\n\
                    an exact portable snapshot. Export destinations must be new.\n\
                    Persistent storage requires Unix directory sync."
                );
                return Ok(());
            }
            "--version" | "-V" if !positional => {
                println!("rusql {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--import" | "--export" if !positional => {
                let value = words
                    .next()
                    .ok_or_else(|| format!("{word} requires a path"))?;
                let slot = if word == "--import" {
                    &mut args.import
                } else {
                    &mut args.export
                };
                if slot.replace(value).is_some() {
                    return Err(format!("{word} specified twice"));
                }
            }
            "--atomic" if !positional => args.atomic = true,
            "--checkpoint" if !positional => args.checkpoint = true,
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
    let mut options = Database::default_options();
    if let Some(pages) = args.cache_pages {
        options.pager_options.cache_pages = pages;
    }
    let max_sql = options.limits.max_sql_bytes;
    let mut db = if let Some(source) = &args.import {
        rusql::v2::disk::migration::migrate(source, &path, options)
    } else {
        Database::open_with_options(&path, options)
    }
    .map_err(|e| e.to_string())?;
    if let Some(bytes) = args.sort_bytes {
        db.set_spill_config(Config {
            run_bytes: bytes,
            ..Config::default()
        });
    }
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
        None if args.checkpoint || args.import.is_some() || args.export.is_some() => None,
        None if !io::stdin().is_terminal() => Some(Box::new(io::stdin())),
        None => return Err("provide -e SQL, -f FILE or piped SQL".into()),
    };
    if let Some(input) = input {
        let mut output = Output::new(args.atomic).map_err(|e| e.to_string())?;
        if args.atomic {
            db.begin().map_err(|e| e.to_string())?;
        }
        let execution = statements(input, max_sql, |sql| {
            let parsed = rusql::parser::parse_statements(sql).map_err(|e| e.to_string())?;
            for statement in parsed {
                if args.atomic
                    && matches!(
                        statement,
                        Statement::Begin | Statement::Commit | Statement::Rollback
                    )
                {
                    return Err("transaction control is not allowed with --atomic".into());
                }
                if is_read(&statement) {
                    let mut rows = db.query(sql).map_err(|e| e.to_string())?;
                    writeln!(output, "{}", rows.columns().join("\t")).map_err(|e| e.to_string())?;
                    let mut count = 0u64;
                    for row in &mut rows {
                        let row = row.map_err(|e| e.to_string())?;
                        write_row(&mut output, &row).map_err(|e| e.to_string())?;
                        count = count.checked_add(1).ok_or("output row count overflow")?;
                    }
                    writeln!(output, "({count} rows)").map_err(|e| e.to_string())?;
                } else {
                    let result = if args.atomic {
                        db.execute_deferred(&statement)
                    } else {
                        db.execute(&statement)
                    }
                    .map_err(|e| e.to_string())?;
                    match result {
                        QueryResult::Command { tag, affected } => {
                            writeln!(output, "{tag} {affected}").map_err(|e| e.to_string())?
                        }
                        QueryResult::Select { .. } => {
                            return Err("read statement was not routed to streaming output".into())
                        }
                    }
                }
            }
            Ok(())
        });
        if let Err(error) = execution {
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
        output.publish().map_err(|e| {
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
    Ok(())
}
fn is_read(statement: &Statement) -> bool {
    match statement {
        Statement::Select(_) | Statement::CompoundSelect(_) => true,
        Statement::Derived(query) => is_read(query),
        Statement::With { ctes, body } => ctes.iter().all(|c| is_read(&c.query)) && is_read(body),
        _ => false,
    }
}
fn write_row(output: &mut impl Write, row: &[Value]) -> io::Result<()> {
    for (index, value) in row.iter().enumerate() {
        if index != 0 {
            write!(output, "\t")?;
        }
        write!(output, "{}", value.to_display())?;
    }
    writeln!(output)
}

/// Parse at most one bounded statement at a time, retaining quote/comment state
/// across buffered reads. A script can be much larger than the process memory.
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
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(path).map_err(|e| e.to_string())?;
    let mut output = BufWriter::new(file);
    let result = write(&mut output).and_then(|()| output.flush().map_err(|e| e.to_string()));
    drop(output);
    if result.is_err() {
        let _ = std::fs::remove_file(path);
    }
    result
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
