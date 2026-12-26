//! Whole-file redo journal and checksummed page envelope.
//!
//! The caller owns writer exclusion and a trusted parent directory. A synced
//! journal, atomically installed and directory-synced, is the commit decision.
//! Recovery always validates that decision before replacing the main file and
//! can be repeated after interruption. Checksums detect accidental corruption;
//! they are not authentication. Directory syncing is available on Unix; other
//! platforms retain atomic replacement and process-crash recovery, without a
//! power-loss durability claim.

pub mod fault;
pub mod io;
pub(crate) mod packed;
pub mod pager;
pub mod recovery;
pub mod verify;
pub mod wal;
pub use wal::{StorageError, StorageErrorKind, StorageResult};

use std::borrow::Cow;
use std::ffi::OsString;
use std::fs::{self, File, OpenOptions, Permissions};
use std::io as stdio;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::catalog::Catalog;
use crate::error::{Error, Result};

const PREFIX: &str = "RUSQL\n";
const PAGE_SIZE: usize = crate::pager::PAGE_SIZE;
const INDETERMINATE: &str = "commit outcome indeterminate: ";
static TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

pub(crate) fn commit_is_indeterminate(error: &Error) -> bool {
    error.message.starts_with(INDETERMINATE)
}

pub(crate) struct Decoded<'a> {
    pub catalog: Cow<'a, str>,
    generation: u64,
    enveloped: bool,
}

fn corrupt(message: &str) -> Error {
    Error::new(format!("storage integrity error: {message}"))
}

const fn checksum_table() -> [u32; 256] {
    let mut table = [0; 256];
    let mut index = 0;
    while index < table.len() {
        let mut crc = index as u32;
        let mut bit = 0;
        while bit < 8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (0u32.wrapping_sub(crc & 1)));
            bit += 1;
        }
        table[index] = crc;
        index += 1;
    }
    table
}

// IEEE CRC-32, with the standard check value cbf43926 for "123456789".
fn checksum(bytes: &[u8]) -> u32 {
    extend_ieee(0, bytes)
}
pub(crate) fn extend_ieee(prior: u32, bytes: &[u8]) -> u32 {
    const TABLE: [u32; 256] = checksum_table();
    let mut crc = !prior;
    for &byte in bytes {
        crc = (crc >> 8) ^ TABLE[((crc ^ u32::from(byte)) & 0xff) as usize];
    }
    !crc
}

/// Page boundaries shared by the envelope writer and verifier. Pages are byte ranges;
/// a UTF-8 scalar may cross a page boundary without changing the stored text.
fn pages(bytes: &[u8]) -> impl ExactSizeIterator<Item = &[u8]> {
    bytes.chunks(PAGE_SIZE)
}

fn encode(catalog: &str, generation: u64) -> Result<String> {
    let body = catalog
        .strip_prefix(PREFIX)
        .ok_or_else(|| corrupt("invalid catalog header"))?;
    if generation == 0 {
        return Err(corrupt("invalid generation"));
    }
    let mut out = format!(
        "{PREFIX}STORAGE\t1\t{generation}\t{}\t{PAGE_SIZE}\t{}\n",
        body.len(),
        pages(body.as_bytes()).len()
    );
    for (index, page) in pages(body.as_bytes()).enumerate() {
        out.push_str(&format!(
            "PAGE\t{index}\t{}\t{:08x}\n",
            page.len(),
            checksum(page)
        ));
    }
    out.push_str("DATA\n");
    out.push_str(body);
    let sum = checksum(out.as_bytes());
    out.push_str(&format!(
        "COMPLETE\t{generation}\t{}\t{sum:08x}\n",
        body.len()
    ));
    Ok(out)
}

fn take_line<'a>(input: &mut &'a str) -> Result<&'a str> {
    let (line, rest) = input
        .split_once('\n')
        .ok_or_else(|| corrupt("incomplete envelope"))?;
    *input = rest;
    Ok(line)
}

fn number<T: std::str::FromStr>(field: &str) -> Result<T> {
    field
        .parse()
        .map_err(|_| corrupt("invalid envelope number"))
}

pub(crate) fn decode(data: &str) -> Result<Decoded<'_>> {
    let Some(mut input) = data.strip_prefix("RUSQL\nSTORAGE\t") else {
        return Ok(Decoded {
            catalog: Cow::Borrowed(data),
            generation: 0,
            enveloped: false,
        });
    };
    let header: Vec<_> = take_line(&mut input)?.split('\t').collect();
    if header.len() != 5 || header[0] != "1" {
        return Err(corrupt("unsupported or malformed envelope version"));
    }
    let generation: u64 = number(header[1])?;
    let length: usize = number(header[2])?;
    let page_size: usize = number(header[3])?;
    let count: usize = number(header[4])?;
    if generation == 0 || page_size != PAGE_SIZE || count != length.div_ceil(PAGE_SIZE) {
        return Err(corrupt("inconsistent envelope header"));
    }
    // Derive this bound from bytes already present before allocating metadata.
    if count > input.len() / "PAGE\t0\t1\t00000000\n".len() {
        return Err(corrupt("incomplete page directory"));
    }
    let mut expected = Vec::with_capacity(count);
    for index in 0..count {
        let record: Vec<_> = take_line(&mut input)?.split('\t').collect();
        if record.len() != 4 || record[0] != "PAGE" || number::<usize>(record[1])? != index {
            return Err(corrupt("invalid page directory"));
        }
        let len: usize = number(record[2])?;
        let sum =
            u32::from_str_radix(record[3], 16).map_err(|_| corrupt("invalid page checksum"))?;
        expected.push((len, sum));
    }
    if take_line(&mut input)? != "DATA" {
        return Err(corrupt("missing payload marker"));
    }
    if length > input.len() || !input.is_char_boundary(length) {
        return Err(corrupt("truncated payload"));
    }
    let (body, footer) = input.split_at(length);
    let footer_fields: Vec<_> = footer.split('\t').collect();
    if footer_fields.len() != 4
        || footer_fields[0] != "COMPLETE"
        || number::<u64>(footer_fields[1])? != generation
        || number::<usize>(footer_fields[2])? != length
        || footer_fields[3].len() != 9
        || !footer_fields[3].ends_with('\n')
    {
        return Err(corrupt("missing or invalid completion footer"));
    }
    let stored_sum = u32::from_str_radix(footer_fields[3].trim_end_matches('\n'), 16)
        .map_err(|_| corrupt("invalid completion checksum"))?;
    if checksum(&data.as_bytes()[..data.len() - footer.len()]) != stored_sum {
        return Err(corrupt("completion checksum mismatch"));
    }
    for (page, (len, sum)) in pages(body.as_bytes()).zip(expected) {
        if page.len() != len || checksum(page) != sum {
            return Err(corrupt("page checksum mismatch"));
        }
    }
    Ok(Decoded {
        catalog: Cow::Owned(format!("{PREFIX}{body}")),
        generation,
        enveloped: true,
    })
}

fn journal_path(path: &Path) -> PathBuf {
    let mut journal = path.as_os_str().to_os_string();
    journal.push(".journal");
    PathBuf::from(journal)
}

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn regular_metadata(path: &Path) -> Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_file() => Ok(Some(meta)),
        Ok(_) => Err(Error::new(format!(
            "storage path must be a regular file, not a symlink or directory: {}",
            path.display()
        ))),
        Err(e) if e.kind() == stdio::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn read_bytes(path: &Path, max_bytes: u64) -> Result<Vec<u8>> {
    regular_metadata(path)?.ok_or_else(|| Error::new("database file does not exist"))?;
    crate::pager::Pager::new(File::open(path)?, max_bytes, 2)?.read_all()
}

pub(crate) fn read(path: &Path, max_bytes: u64) -> Result<String> {
    String::from_utf8(read_bytes(path, max_bytes)?).map_err(|_| corrupt("database is not UTF-8"))
}

fn sync_directory(path: &Path) -> stdio::Result<()> {
    #[cfg(unix)]
    {
        File::open(parent(path))?.sync_all()
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(())
    }
}

struct Temporary {
    path: PathBuf,
    file: Option<File>,
}

impl Temporary {
    fn new(path: &Path, permissions: Option<Permissions>) -> Result<Self> {
        let name = path
            .file_name()
            .ok_or_else(|| Error::new("database path needs a file name"))?;
        loop {
            let seq = TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
            let mut name_with_suffix = OsString::from(".");
            name_with_suffix.push(name);
            name_with_suffix.push(format!(".{}.{}.tmp", std::process::id(), seq));
            let temp = parent(path).join(name_with_suffix);
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            match options.open(&temp) {
                Ok(file) => {
                    let temporary = Self {
                        path: temp,
                        file: Some(file),
                    };
                    if let Some(permissions) = permissions {
                        temporary
                            .file
                            .as_ref()
                            .unwrap()
                            .set_permissions(permissions)?;
                    }
                    return Ok(temporary);
                }
                Err(e) if e.kind() == stdio::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }

    fn write(&mut self, data: &str) -> stdio::Result<()> {
        crate::pager::write_pages(self.file.as_mut().unwrap(), data.as_bytes())
    }

    fn sync(&self) -> stdio::Result<()> {
        self.file.as_ref().unwrap().sync_all()
    }

    fn publish(mut self, path: &Path) -> stdio::Result<()> {
        drop(self.file.take());
        fs::rename(&self.path, path)
    }
}

impl Drop for Temporary {
    fn drop(&mut self) {
        drop(self.file.take());
        let _ = fs::remove_file(&self.path);
    }
}

// All real I/O still executes in injected runs. A private callback supplies
// deterministic failures or terminates a unit-test child immediately before
// one boundary. The production entrypoints always pass an inert callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    PrepareWrite,
    PrepareSync,
    JournalRename,
    JournalDirSync,
    MainWrite,
    MainSync,
    MainRename,
    MainDirSync,
    CleanupRemove,
    CleanupSync,
    RecoveryWrite,
    RecoverySync,
    RecoveryRename,
    RecoveryDirSync,
    RecoveryRemove,
    RecoveryCleanupSync,
}

type Hook<'a> = dyn FnMut(Step) -> stdio::Result<()> + 'a;

fn replace_main(path: &Path, data: &str, recovery: bool, hook: &mut Hook<'_>) -> Result<()> {
    let permissions = regular_metadata(path)?.map(|m| m.permissions());
    let mut temp = Temporary::new(path, permissions)?;
    hook(if recovery {
        Step::RecoveryWrite
    } else {
        Step::MainWrite
    })?;
    temp.write(data)?;
    hook(if recovery {
        Step::RecoverySync
    } else {
        Step::MainSync
    })?;
    temp.sync()?;
    hook(if recovery {
        Step::RecoveryRename
    } else {
        Step::MainRename
    })?;
    temp.publish(path)?;
    hook(if recovery {
        Step::RecoveryDirSync
    } else {
        Step::MainDirSync
    })?;
    sync_directory(path)?;
    Ok(())
}

/// Replay under the exclusive database lock, before loading the catalog.
/// Invalid journals are retained for diagnosis; they never replace main data.
pub(crate) fn recover(path: &Path, max_bytes: u64) -> Result<()> {
    recover_with(path, max_bytes, &mut |_| Ok(()))
}

fn recover_with(path: &Path, max_bytes: u64, hook: &mut Hook<'_>) -> Result<()> {
    let journal = journal_path(path);
    if regular_metadata(&journal)?.is_none() {
        return Ok(());
    }
    regular_metadata(path)?;
    let data = read(&journal, max_bytes)?;
    let committed = decode(&data)?;
    if !committed.enveloped {
        return Err(corrupt("journal lacks an integrity envelope"));
    }
    Catalog::from_storage_string(&data)?;
    let main = if regular_metadata(path)?.is_some() {
        // A corrupt/truncated main can be restored from a validated journal,
        // but a byte-limit or other read error must not be bypassed.
        Some(read_bytes(path, max_bytes)?)
    } else {
        None
    };
    let main_text = main
        .as_deref()
        .and_then(|data| std::str::from_utf8(data).ok());
    let current = main_text
        .and_then(|data| decode(data).ok())
        .filter(|decoded| Catalog::from_storage_string(&decoded.catalog).is_ok());
    let already_applied = match current {
        Some(current) if current.generation > committed.generation => true,
        Some(current) if current.generation == committed.generation => {
            if main_text != Some(data.as_str()) {
                return Err(corrupt("conflicting data for the same generation"));
            }
            true
        }
        Some(current) => {
            if current.generation.checked_add(1) != Some(committed.generation) {
                return Err(corrupt("journal generation does not follow main file"));
            }
            false
        }
        None => false,
    };
    if !already_applied {
        replace_main(path, &data, true, hook)?;
    } else {
        // Even when rename already happened, repeat its durability boundary
        // before removing the only recovery copy.
        hook(Step::RecoveryDirSync)?;
        sync_directory(path)?;
    }
    hook(Step::RecoveryRemove)?;
    fs::remove_file(&journal)?;
    hook(Step::RecoveryCleanupSync)?;
    sync_directory(path)?;
    Ok(())
}

pub(crate) fn save(path: &Path, catalog: &str) -> Result<()> {
    save_with(path, catalog, &mut |_| Ok(()))
}

fn save_with(path: &Path, catalog: &str, hook: &mut Hook<'_>) -> Result<()> {
    // A successful commit must be readable by this engine. Validate the exact
    // serialized candidate before any durable commit decision is published.
    Catalog::from_storage_string(catalog)?;
    regular_metadata(path)?;
    // A previous acknowledged commit may have left only cleanup outstanding.
    // Never overwrite its decision before replaying/validating it.
    recover_with(path, u64::MAX, hook)?;
    let generation = if regular_metadata(path)?.is_some() {
        let main = read(path, u64::MAX)?;
        if main.starts_with("RUSQL\nSTORAGE\t") {
            decode(&main)?.generation
        } else {
            0
        }
    } else {
        0
    };
    let generation = generation
        .checked_add(1)
        .ok_or_else(|| corrupt("generation exhausted"))?;
    let data = encode(catalog, generation)?;
    let journal = journal_path(path);
    let mut prepared = Temporary::new(&journal, None)?;
    hook(Step::PrepareWrite)?;
    prepared.write(&data)?;
    hook(Step::PrepareSync)?;
    prepared.sync()?;
    hook(Step::JournalRename)?;
    prepared.publish(&journal)?;

    // Journal visibility is the point after which a process restart may replay
    // the new state. Never report an ordinary, apparently rolled-back error.
    let finish = (|| -> Result<()> {
        hook(Step::JournalDirSync)?;
        sync_directory(path)?;
        replace_main(path, &data, false, hook)?;
        hook(Step::CleanupRemove)?;
        fs::remove_file(&journal)?;
        hook(Step::CleanupSync)?;
        sync_directory(path)?;
        Ok(())
    })();
    match finish {
        Ok(()) => Ok(()),
        Err(original) => match recover_with(path, u64::MAX, hook) {
            Ok(()) => Ok(()),
            Err(recovery) => Err(Error::new(format!(
                "{INDETERMINATE}{original}; recovery failed: {recovery}; close and reopen database before further use"
            ))),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    const OLD: &str = "RUSQL\nTABLE\ttitems\nCOL\ttn\tINTEGER\t0\t0\t0\t-\nROW\ti1\nENDTABLE\n";
    const NEW: &str = "RUSQL\nTABLE\ttitems\nCOL\ttn\tINTEGER\t0\t0\t0\t-\nROW\ti2\nENDTABLE\n";

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "rusql_storage_protocol_{}_{}",
                std::process::id(),
                TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn database(&self) -> PathBuf {
            self.0.join("test.db")
        }

        fn save_old(&self) -> Vec<u8> {
            save(&self.database(), OLD).unwrap();
            fs::read(self.database()).unwrap()
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn injected() -> stdio::Error {
        stdio::Error::new(stdio::ErrorKind::StorageFull, "injected I/O failure")
    }

    #[test]
    fn checksums_match_independent_known_vector_and_cover_every_page() {
        assert_eq!(checksum(b"123456789"), 0xcbf4_3926);
        let raw = format!("{PREFIX}{}", "é".repeat(PAGE_SIZE + 1));
        let encoded = encode(&raw, 42).unwrap();
        assert_eq!(decode(&encoded).unwrap().catalog, raw);
        assert_eq!(pages(raw.strip_prefix(PREFIX).unwrap().as_bytes()).len(), 3);
        let mut changed = encoded.into_bytes();
        let payload = changed.windows(5).position(|w| w == b"DATA\n").unwrap() + 5;
        changed[payload + PAGE_SIZE] ^= 1;
        assert!(decode(std::str::from_utf8(&changed).unwrap()).is_err());
    }

    #[test]
    fn malformed_lengths_versions_pages_and_footer_are_errors_without_panics() {
        let encoded = encode(NEW, 8).unwrap();
        for data in [
            encoded.replace("STORAGE\t1", "STORAGE\t2"),
            encoded.replace("STORAGE\t1\t8\t", "STORAGE\t1\t0\t"),
            encoded.replace("PAGE\t0\t", "PAGE\t1\t"),
            encoded.replace("\t4096\t", "\t0\t"),
            encoded.replace("COMPLETE\t8\t", "COMPLETE\t9\t"),
            encoded.replace("\t4096\t1\n", "\t4096\t18446744073709551615\n"),
            format!(
                "{}COMPLETE\t8\t1\téééé\n",
                encoded.split("COMPLETE").next().unwrap()
            ),
        ] {
            assert!(
                decode(&data).is_err(),
                "accepted malformed envelope {data:?}"
            );
        }
        for length in PREFIX.len() + 1..encoded.len() {
            assert!(Catalog::from_storage_string(&encoded[..length]).is_err());
        }
    }

    #[test]
    fn every_predecision_failure_preserves_old_bytes_and_cleans_temporary_files() {
        for failed in [Step::PrepareWrite, Step::PrepareSync, Step::JournalRename] {
            let dir = TempDir::new();
            let old = dir.save_old();
            let error = save_with(&dir.database(), NEW, &mut |step| {
                if step == failed {
                    Err(injected())
                } else {
                    Ok(())
                }
            })
            .unwrap_err();
            assert!(!commit_is_indeterminate(&error));
            assert_eq!(fs::read(dir.database()).unwrap(), old);
            assert!(!journal_path(&dir.database()).exists());
            assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
        }
    }

    #[test]
    fn invalid_candidate_never_publishes_a_journal_or_replaces_valid_data() {
        let dir = TempDir::new();
        let old = dir.save_old();
        let invalid = format!("{PREFIX}INVALID\n");
        let error = save(&dir.database(), &invalid).unwrap_err();
        assert!(!commit_is_indeterminate(&error));
        assert_eq!(fs::read(dir.database()).unwrap(), old);
        assert!(!journal_path(&dir.database()).exists());
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
        let absent = dir.0.join("absent.db");
        assert!(save(&absent, &invalid).is_err());
        assert!(!absent.exists());
        assert!(!journal_path(&absent).exists());
    }

    #[test]
    fn partial_prepared_file_is_removed_on_write_failure() {
        let dir = TempDir::new();
        let old = dir.save_old();
        let result = save_with(&dir.database(), NEW, &mut |step| {
            if step == Step::PrepareSync {
                for entry in fs::read_dir(&dir.0)? {
                    let entry = entry?;
                    if entry.file_name().to_string_lossy().ends_with(".tmp") {
                        OpenOptions::new()
                            .write(true)
                            .open(entry.path())?
                            .set_len(7)?;
                    }
                }
                Err(stdio::Error::new(
                    stdio::ErrorKind::WriteZero,
                    "injected short write",
                ))
            } else {
                Ok(())
            }
        });
        assert!(result.is_err());
        assert_eq!(fs::read(dir.database()).unwrap(), old);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn transient_postdecision_failures_complete_the_commit_through_recovery() {
        for failed in [
            Step::JournalDirSync,
            Step::MainWrite,
            Step::MainSync,
            Step::MainRename,
            Step::MainDirSync,
            Step::CleanupRemove,
            Step::CleanupSync,
        ] {
            let dir = TempDir::new();
            dir.save_old();
            let mut fired = false;
            save_with(&dir.database(), NEW, &mut |step| {
                if step == failed && !fired {
                    fired = true;
                    Err(injected())
                } else {
                    Ok(())
                }
            })
            .unwrap();
            assert!(fired);
            assert_eq!(
                Catalog::load_from(&dir.database())
                    .unwrap()
                    .to_storage_string(),
                NEW
            );
            assert!(!journal_path(&dir.database()).exists());
            assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
        }
    }

    #[test]
    fn persistent_postdecision_failure_is_explicitly_indeterminate_and_recoverable() {
        let dir = TempDir::new();
        let old = dir.save_old();
        let mut failed = false;
        let error = save_with(&dir.database(), NEW, &mut |step| {
            failed |= step == Step::MainRename;
            if failed {
                Err(injected())
            } else {
                Ok(())
            }
        })
        .unwrap_err();
        assert!(commit_is_indeterminate(&error));
        assert_eq!(fs::read(dir.database()).unwrap(), old);
        assert!(journal_path(&dir.database()).exists());
        recover(&dir.database(), u64::MAX).unwrap();
        recover(&dir.database(), u64::MAX).unwrap();
        assert_eq!(
            Catalog::load_from(&dir.database())
                .unwrap()
                .to_storage_string(),
            NEW
        );
    }

    #[test]
    fn generation_advances_and_stale_journal_never_rolls_back_main() {
        let dir = TempDir::new();
        let old = dir.save_old();
        save(&dir.database(), NEW).unwrap();
        let current = fs::read_to_string(dir.database()).unwrap();
        assert_eq!(decode(&current).unwrap().generation, 2);
        fs::write(journal_path(&dir.database()), old).unwrap();
        recover(&dir.database(), u64::MAX).unwrap();
        assert_eq!(fs::read_to_string(dir.database()).unwrap(), current);
        assert!(!journal_path(&dir.database()).exists());
    }

    #[test]
    fn recovery_rejects_conflicting_generation_and_invalid_catalog_before_publish() {
        let dir = TempDir::new();
        let old = dir.save_old();
        for invalid in [
            encode(NEW, 1).unwrap(),
            encode("RUSQL\nROW\ti1\n", 2).unwrap(),
        ] {
            fs::write(journal_path(&dir.database()), invalid).unwrap();
            assert!(recover(&dir.database(), u64::MAX).is_err());
            assert_eq!(fs::read(dir.database()).unwrap(), old);
        }
    }

    #[test]
    fn valid_journal_restores_missing_truncated_and_non_utf8_main_files() {
        for broken in [
            None,
            Some(b"RUSQL\nSTORAGE\t1".as_slice()),
            Some(b"\xff".as_slice()),
        ] {
            let dir = TempDir::new();
            if let Some(broken) = broken {
                fs::write(dir.database(), broken).unwrap();
            }
            fs::write(journal_path(&dir.database()), encode(NEW, 2).unwrap()).unwrap();
            recover(&dir.database(), u64::MAX).unwrap();
            assert_eq!(
                Catalog::load_from(&dir.database())
                    .unwrap()
                    .to_storage_string(),
                NEW
            );
        }
    }

    #[test]
    fn recovery_respects_limits_without_consuming_the_journal() {
        let dir = TempDir::new();
        let old = dir.save_old();
        fs::write(journal_path(&dir.database()), encode(NEW, 2).unwrap()).unwrap();
        assert!(recover(&dir.database(), 10)
            .unwrap_err()
            .message
            .contains("byte limit"));
        assert_eq!(fs::read(dir.database()).unwrap(), old);
        assert!(journal_path(&dir.database()).exists());
    }

    // Environment-controlled termination exists only in this test function;
    // production save/open never inspect these variables.
    #[test]
    fn crash_child() {
        let Ok(path) = std::env::var("RUSQL_UNIT_CRASH_PATH") else {
            return;
        };
        let crash = std::env::var("RUSQL_UNIT_CRASH_STEP").unwrap();
        let mut hook = |step| {
            if format!("{step:?}") == crash {
                std::process::exit(86);
            }
            Ok(())
        };
        if crash.starts_with("Recovery") {
            recover_with(Path::new(&path), u64::MAX, &mut hook).unwrap();
        } else {
            save_with(Path::new(&path), NEW, &mut hook).unwrap();
        }
        panic!("child did not reach crash boundary {crash}");
    }

    fn crash(path: &Path, step: Step) {
        let result = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "storage::tests::crash_child", "--nocapture"])
            .env("RUSQL_UNIT_CRASH_PATH", path)
            .env("RUSQL_UNIT_CRASH_STEP", format!("{step:?}"))
            .output()
            .unwrap();
        assert_eq!(
            result.status.code(),
            Some(86),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }

    #[test]
    fn child_process_crashes_leave_an_entire_old_or_new_commit() {
        for step in [
            Step::PrepareWrite,
            Step::PrepareSync,
            Step::JournalRename,
            Step::JournalDirSync,
            Step::MainWrite,
            Step::MainSync,
            Step::MainRename,
            Step::MainDirSync,
            Step::CleanupRemove,
            Step::CleanupSync,
        ] {
            let dir = TempDir::new();
            dir.save_old();
            crash(&dir.database(), step);
            recover(&dir.database(), u64::MAX).unwrap();
            recover(&dir.database(), u64::MAX).unwrap();
            let expected = if matches!(
                step,
                Step::PrepareWrite | Step::PrepareSync | Step::JournalRename
            ) {
                OLD
            } else {
                NEW
            };
            assert_eq!(
                Catalog::load_from(&dir.database())
                    .unwrap()
                    .to_storage_string(),
                expected,
                "{step:?}"
            );
        }
    }

    #[test]
    fn child_process_crashes_during_recovery_can_be_recovered_again() {
        for step in [
            Step::RecoveryWrite,
            Step::RecoverySync,
            Step::RecoveryRename,
            Step::RecoveryDirSync,
            Step::RecoveryRemove,
            Step::RecoveryCleanupSync,
        ] {
            let dir = TempDir::new();
            dir.save_old();
            fs::write(journal_path(&dir.database()), encode(NEW, 2).unwrap()).unwrap();
            crash(&dir.database(), step);
            recover(&dir.database(), u64::MAX).unwrap();
            recover(&dir.database(), u64::MAX).unwrap();
            assert_eq!(
                Catalog::load_from(&dir.database())
                    .unwrap()
                    .to_storage_string(),
                NEW
            );
            assert!(!journal_path(&dir.database()).exists());
        }
    }
}
