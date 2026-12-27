//! Standalone offline migration tool for RUSQL format generations.
//!
//! Usage:
//!   rusql-migrate SOURCE DESTINATION [--dry-run] [--verify]
//!   rusql-migrate --in-place DATABASE [--dry-run] [--verify]
//!
//! The tool detects the source generation from its header, migrates into a
//! fresh file family, verifies the destination and offers a rollback copy for
//! in-place upgrades. Existing files are never overwritten without `--in-place`.
use rusql::v2::disk::{migration, Database};
use std::path::{Path, PathBuf};

const SUFFIXES: [&str; 7] = [
    "",
    ".lock",
    ".checkpoint",
    ".pages",
    ".pages.root",
    ".pages.lock",
    ".gate.lock",
];

fn family(path: &Path) -> Vec<PathBuf> {
    SUFFIXES
        .iter()
        .map(|suffix| rusql::storage::wal::sidecar(path, suffix))
        .collect()
}

fn detect(source: &Path) -> Result<&'static str, String> {
    let mut file = std::fs::File::open(source).map_err(|error| error.to_string())?;
    let mut magic = [0u8; 16];
    use std::io::Read;
    let n = file.read(&mut magic).map_err(|error| error.to_string())?;
    if magic[..n.min(8)] == *b"RUSQLX1\0" {
        Ok("portable snapshot (RUSQLX1)")
    } else if magic[..n.min(8)] == *b"RUSQLW2\0" {
        Ok("disk journal generation 2+ (RUSQLW2)")
    } else if magic[..n.min(6)] == *b"RUSQL\n" {
        Ok("legacy whole-file journal")
    } else if magic[..n.min(15)] == *b"SQLite format 3" {
        Ok("SQLite 3 database")
    } else {
        Err("unrecognized source format".into())
    }
}

fn verify(path: &Path) -> Result<(), String> {
    let report = Database::verify_storage_file(path).map_err(|error| error.to_string())?;
    if report.is_ok() {
        Ok(())
    } else {
        Err(report.render())
    }
}

fn rename_family(source: &Path, destination: &Path) -> Result<(), String> {
    for (from, to) in family(source).into_iter().zip(family(destination)) {
        if from.exists() {
            std::fs::rename(&from, &to).map_err(|error| error.to_string())?;
        }
    }
    Ok(())
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut dry_run = false;
    let mut verify_after = false;
    let mut in_place = false;
    let mut positional = Vec::new();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--dry-run" => dry_run = true,
            "--verify" => verify_after = true,
            "--in-place" => in_place = true,
            "-h" | "--help" => {
                println!("rusql-migrate SOURCE DEST [--dry-run] [--verify]\nrusql-migrate --in-place DATABASE [--dry-run] [--verify]");
                return;
            }
            other => positional.push(other.to_string()),
        }
    }
    if let Err(error) = run(positional, dry_run, verify_after, in_place) {
        eprintln!("rusql-migrate: {error}");
        std::process::exit(1);
    }
}

fn run(args: Vec<String>, dry_run: bool, verify_after: bool, in_place: bool) -> Result<(), String> {
    let (source, destination, rollback) = if in_place {
        let database = args
            .first()
            .map(PathBuf::from)
            .ok_or("--in-place requires a DATABASE path")?;
        let staging = database.with_extension("rusql-migrate-new");
        let rollback = database.with_extension("rusql-migrate-backup");
        (database, staging, Some(rollback))
    } else {
        let source = args
            .first()
            .map(PathBuf::from)
            .ok_or("SOURCE path is required")?;
        let destination = args
            .get(1)
            .map(PathBuf::from)
            .ok_or("DESTINATION path is required")?;
        (source, destination, None)
    };
    let detected = detect(&source)?;
    println!("source: {} ({detected})", source.display());
    println!("destination: {}", destination.display());
    if destination.exists() && !in_place {
        return Err("destination already exists; choose a fresh path".into());
    }
    if dry_run {
        println!("dry-run: no files written; run without --dry-run to migrate");
        return Ok(());
    }
    if in_place {
        for file in family(&destination) {
            let _ = std::fs::remove_file(file);
        }
    }
    let db = migration::migrate(&source, &destination, Database::default_options())
        .map_err(|error| error.to_string())?;
    drop(db);
    if verify_after || in_place {
        verify(&destination)?;
    }
    if let Some(rollback) = rollback {
        for file in family(&rollback) {
            let _ = std::fs::remove_file(file);
        }
        rename_family(&source, &rollback)?;
        if let Err(error) = rename_family(&destination, &source) {
            let _ = rename_family(&rollback, &source);
            return Err(error);
        }
        println!(
            "in-place upgrade complete; rollback copy: {}",
            rollback.display()
        );
    } else if verify_after {
        println!("migration complete and verified");
    } else {
        println!("migration complete (use --verify to validate the destination)");
    }
    Ok(())
}
