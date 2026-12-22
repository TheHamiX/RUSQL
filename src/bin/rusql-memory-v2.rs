//! Explicit resident row-WAL reference adapter runner.
use rusql::{v2::MemoryDatabase as Database, QueryResult, Value};
use std::io::{self, IsTerminal, Read};
use std::process::ExitCode;

#[derive(Default)]
struct Options {
    path: Option<String>,
    input: Option<Input>,
    import: Option<String>,
    export: Option<String>,
    atomic: bool,
    checkpoint: bool,
}
enum Input {
    Sql(String),
    File(String),
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("error: {error}");
            ExitCode::FAILURE
        }
    }
}
fn run() -> Result<(), String> {
    let mut options = Options::default();
    let mut args = std::env::args().skip(1);
    let mut positional = false;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" if !positional => positional = true,
            "--help" | "-h" if !positional => {
                println!(
                    "rusql-v2 [DATABASE.wal] [-e SQL | -f FILE] [--atomic] [--checkpoint]\n\
                          rusql-v2 DESTINATION.wal --import-legacy SOURCE.db [-e SQL]\n\
                          rusql-v2 DATABASE.wal --export-legacy DESTINATION.db\n\n\
                          Read SQL from stdin with -f - or a pipe. Scripts use autocommit\n\
                          unless --atomic or explicit BEGIN/COMMIT is given. Migration\n\
                          destinations must not exist. Persistent v2 requires Unix\n\
                          directory sync support. No filename means an in-memory database."
                );
                return Ok(());
            }
            "--version" | "-V" if !positional => {
                println!("rusql-v2 {}", env!("CARGO_PKG_VERSION"));
                return Ok(());
            }
            "--atomic" if !positional => options.atomic = true,
            "--checkpoint" if !positional => options.checkpoint = true,
            "-e" | "--execute" | "-f" | "--file" if !positional => {
                if options.input.is_some() {
                    return Err("use only one --execute or --file".into());
                }
                let value = args
                    .next()
                    .ok_or_else(|| format!("{arg} requires an argument"))?;
                options.input = Some(if arg == "-e" || arg == "--execute" {
                    Input::Sql(value)
                } else {
                    Input::File(value)
                });
            }
            "--import-legacy" | "--export-legacy" if !positional => {
                let value = args
                    .next()
                    .ok_or_else(|| format!("{arg} requires an argument"))?;
                let slot = if arg == "--import-legacy" {
                    &mut options.import
                } else {
                    &mut options.export
                };
                if slot.replace(value).is_some() {
                    return Err(format!("{arg} specified twice"));
                }
            }
            _ if !positional && arg.starts_with('-') => {
                return Err(format!("unknown option: {arg}"))
            }
            _ => {
                if options.path.replace(arg).is_some() {
                    return Err("only one database path is allowed".into());
                }
            }
        }
    }
    if options.import.is_some() && options.export.is_some() {
        return Err("import and export must be separate operations".into());
    }
    if options.path.is_none()
        && (options.import.is_some() || options.export.is_some() || options.checkpoint)
    {
        return Err("migration and checkpoint require a database path".into());
    }
    let mut db = match (&options.path, &options.import) {
        (Some(destination), Some(source)) => Database::import_legacy(source, destination),
        (Some(path), None) => Database::open(path),
        (None, None) => Ok(Database::new()),
        (None, Some(_)) => unreachable!(),
    }
    .map_err(describe)?;
    let maintenance = options.import.is_some() || options.export.is_some() || options.checkpoint;
    let sql =
        match options.input {
            Some(Input::Sql(sql)) => Some(sql),
            Some(Input::File(path)) if path != "-" => {
                Some(std::fs::read_to_string(path).map_err(|e| e.to_string())?)
            }
            Some(Input::File(_)) => Some(read_stdin()?),
            None if maintenance => None,
            None if !io::stdin().is_terminal() => Some(read_stdin()?),
            None => return Err(
                "provide -e SQL, -f FILE or piped SQL; use rusql for the legacy interactive shell"
                    .into(),
            ),
        };
    if let Some(sql) = sql {
        let results = if options.atomic {
            db.execute_atomic(&sql)
        } else {
            db.execute_sql(&sql)
        }
        .map_err(describe)?;
        if db.in_transaction() {
            db.rollback().map_err(describe)?;
            return Err("script ended with an open transaction; changes were rolled back".into());
        }
        for result in results {
            print_result(result);
        }
    }
    if options.checkpoint {
        db.checkpoint().map_err(describe)?;
    }
    if let Some(destination) = options.export {
        db.export_legacy(destination).map_err(describe)?;
    }
    Ok(())
}
fn read_stdin() -> Result<String, String> {
    let mut sql = String::new();
    io::stdin()
        .read_to_string(&mut sql)
        .map_err(|e| e.to_string())?;
    Ok(sql)
}
fn describe(error: rusql::v2::Error) -> String {
    format!(
        "{:?}: {} (transaction {:?})",
        error.kind, error.message, error.tx_id
    )
}
fn print_result(result: QueryResult) {
    match result {
        QueryResult::Select { columns, rows } => {
            if columns.is_empty() && rows.is_empty() {
                return;
            }
            println!("{}", columns.join("\t"));
            for row in &rows {
                println!(
                    "{}",
                    row.iter()
                        .map(Value::to_display)
                        .collect::<Vec<_>>()
                        .join("\t")
                );
            }
            println!("({} rows)", rows.len());
        }
        QueryResult::Command { tag, affected } => println!("{tag} {affected}"),
    }
}
