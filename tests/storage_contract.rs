//! Contract tests for `Database::verify_storage()` and `--verify-storage`.
//! Each test breaks one storage invariant and asserts that the read-only walk
//! names it; the format and invariant names are fixed in docs/STORAGE-CONTRACT.md.
use rusql::storage::wal::{checksum, sidecar, WalBarrier};
use rusql::{Database, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

const PAGE: usize = 4096;
const ID: [u8; 16] = [7u8; 16];

struct Scratch(PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "rusql-contract-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&dir).unwrap();
        Self(dir.join("db"))
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn dir(&self) -> &Path {
        self.0.parent().unwrap()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(self.dir());
    }
}

fn seeded(tag: &str) -> Scratch {
    let scratch = Scratch::new(tag);
    let mut db = Database::open(scratch.path()).unwrap();
    db.execute_atomic(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, body TEXT NOT NULL);
         CREATE INDEX t_body ON t(body);",
    )
    .unwrap();
    for id in 0..20 {
        db.execute_params(
            "INSERT INTO t VALUES (?, ?)",
            &[
                Value::Integer(id),
                Value::Text(format!("row-{id:04}-{}", "x".repeat(700))),
            ],
        )
        .unwrap();
    }
    drop(db);
    scratch
}

fn checkpointed(tag: &str) -> Scratch {
    let scratch = seeded(tag);
    let db = Database::open(scratch.path()).unwrap();
    db.checkpoint().unwrap();
    drop(db);
    scratch
}

fn gather(path: &Path) -> rusql::storage::verify::StorageReport {
    Database::verify_storage_file(path).unwrap()
}

fn assert_named(report: &rusql::storage::verify::StorageReport, invariant: &'static str) {
    assert!(
        report.violated().contains(&invariant),
        "expected {invariant}, got {}",
        report.render()
    );
}

fn family_bytes(path: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    for suffix in ["", ".checkpoint", ".pages", ".pages.root"] {
        let file = sidecar(path, suffix);
        if let Ok(bytes) = fs::read(&file) {
            files.insert(suffix.to_string(), bytes);
        }
    }
    files
}

fn write_family(path: &Path, files: &[(&str, &[u8])]) {
    for (suffix, bytes) in files {
        fs::write(sidecar(path, suffix), bytes).unwrap();
    }
}

fn patch(path: &Path, suffix: &str, change: impl FnOnce(&mut Vec<u8>)) {
    let file = sidecar(path, suffix);
    let mut bytes = fs::read(&file).unwrap();
    change(&mut bytes);
    fs::write(&file, bytes).unwrap();
}

// ------------------------------------------------------------ journal layout

fn wal_frames(bytes: &[u8]) -> Vec<(usize, usize)> {
    let mut frames = Vec::new();
    let mut at = 64;
    while at + 40 <= bytes.len() {
        let len = u64::from_le_bytes(bytes[at + 8..at + 16].try_into().unwrap()) as usize;
        frames.push((at, len));
        at += 40 + len + 24;
    }
    frames
}

fn fix_frame_header_crc(bytes: &mut [u8], at: usize) {
    let crc = checksum(&bytes[at..at + 32]);
    bytes[at + 32..at + 36].copy_from_slice(&crc.to_le_bytes());
}

// ------------------------------------------------------- synthetic families

fn root_record(id: [u8; 16], root: u64, generation: u64, lsn: u64) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(44);
    bytes.extend_from_slice(b"DPR1");
    bytes.extend_from_slice(&id);
    bytes.extend_from_slice(&root.to_le_bytes());
    bytes.extend_from_slice(&generation.to_le_bytes());
    bytes.extend_from_slice(&lsn.to_le_bytes());
    bytes
}

fn wal_with(id: [u8; 16], base_seq: u64, frames: &[(u64, u64, Vec<u8>)]) -> Vec<u8> {
    let mut out = vec![0u8; 64];
    out[..8].copy_from_slice(b"RUSQLW2\0");
    out[8..12].copy_from_slice(&1u32.to_le_bytes());
    out[12..16].copy_from_slice(&64u32.to_le_bytes());
    out[16..32].copy_from_slice(&id);
    out[32..40].copy_from_slice(&base_seq.to_le_bytes());
    out[40..48].copy_from_slice(&0u64.to_le_bytes());
    let crc = checksum(&out[..48]);
    out[48..52].copy_from_slice(&crc.to_le_bytes());
    for (tx, seq, payload) in frames {
        let mut h = [0u8; 40];
        h[..4].copy_from_slice(b"TXN2");
        h[4..8].copy_from_slice(&1u32.to_le_bytes());
        h[8..16].copy_from_slice(&(payload.len() as u64).to_le_bytes());
        h[16..24].copy_from_slice(&tx.to_le_bytes());
        h[24..32].copy_from_slice(&seq.to_le_bytes());
        let header_crc = checksum(&h[..32]);
        h[32..36].copy_from_slice(&header_crc.to_le_bytes());
        let mut body = h.to_vec();
        body.extend_from_slice(payload);
        let frame_crc = checksum(&body);
        let mut tail = [0u8; 24];
        tail[..4].copy_from_slice(b"CMIT");
        tail[4..12].copy_from_slice(&tx.to_le_bytes());
        tail[12..20].copy_from_slice(&seq.to_le_bytes());
        tail[20..24].copy_from_slice(&frame_crc.to_le_bytes());
        out.extend_from_slice(&body);
        out.extend_from_slice(&tail);
    }
    out
}

fn checkpoint_with(id: [u8; 16], seq: u64, payload: &[u8]) -> Vec<u8> {
    let mut data = Vec::new();
    data.extend_from_slice(b"RUSQLC2\0");
    data.extend_from_slice(&id);
    data.extend_from_slice(&seq.to_le_bytes());
    data.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    data.extend_from_slice(payload);
    let crc = checksum(&data);
    data.extend_from_slice(b"DONE");
    data.extend_from_slice(&crc.to_le_bytes());
    data
}

struct Page {
    kind: u8,
    generation: u64,
    lsn: u64,
    payload: Vec<u8>,
}

fn page_bytes(id: u64, page: &Page) -> [u8; PAGE] {
    assert!(page.payload.len() <= PAGE - 48);
    let mut bytes = [0u8; PAGE];
    bytes[..4].copy_from_slice(b"PGV2");
    bytes[4] = page.kind;
    bytes[8..16].copy_from_slice(&id.to_le_bytes());
    bytes[16..24].copy_from_slice(&page.generation.to_le_bytes());
    bytes[24..32].copy_from_slice(&page.lsn.to_le_bytes());
    bytes[36..40].copy_from_slice(&(page.payload.len() as u32).to_le_bytes());
    bytes[48..48 + page.payload.len()].copy_from_slice(&page.payload);
    let crc = checksum(&bytes);
    bytes[40..44].copy_from_slice(&crc.to_le_bytes());
    bytes
}

fn page_file(id: [u8; 16], pages: &[Page]) -> Vec<u8> {
    let mut header = [0u8; PAGE];
    header[..8].copy_from_slice(b"RUSQLPG2");
    header[8..12].copy_from_slice(&1u32.to_le_bytes());
    header[12..16].copy_from_slice(&(PAGE as u32).to_le_bytes());
    header[16..32].copy_from_slice(&id);
    let crc = checksum(&header[..32]);
    header[32..36].copy_from_slice(&crc.to_le_bytes());
    let mut out = header.to_vec();
    for (index, page) in pages.iter().enumerate() {
        out.extend_from_slice(&page_bytes(index as u64 + 1, page));
    }
    out
}

fn fix_page_crc(page: &mut [u8]) {
    page[40..44].copy_from_slice(&[0; 4]);
    let crc = checksum(page);
    page[40..44].copy_from_slice(&crc.to_le_bytes());
}

fn legacy_key(out: &mut Vec<u8>, key: &[Value]) {
    out.extend_from_slice(&(key.len() as u32).to_le_bytes());
    for value in key {
        let encoded = value.encode();
        out.extend_from_slice(&(encoded.len() as u32).to_le_bytes());
        out.extend_from_slice(encoded.as_bytes());
    }
}

/// Entries are (key, page, length, deleted).
fn leaf(entries: &[(i64, u64, u64, bool)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
    for (key, page, len, deleted) in entries {
        legacy_key(&mut out, &[Value::Integer(*key)]);
        out.extend_from_slice(&page.to_le_bytes());
        out.extend_from_slice(&len.to_le_bytes());
        out.push(u8::from(*deleted));
    }
    out
}

fn branch(children: &[(i64, u64)]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&(children.len() as u32).to_le_bytes());
    for (key, child) in children {
        legacy_key(&mut out, &[Value::Integer(*key)]);
        out.extend_from_slice(&child.to_le_bytes());
    }
    out
}

fn leaf_page(entries: &[(i64, u64, u64, bool)]) -> Page {
    Page {
        kind: 1,
        generation: 1,
        lsn: 0,
        payload: leaf(entries),
    }
}

fn branch_page(children: &[(i64, u64)]) -> Page {
    Page {
        kind: 2,
        generation: 1,
        lsn: 0,
        payload: branch(children),
    }
}

/// A synthetic database rooted at `root` with the given pages.
fn synthetic(tag: &str, pages: &[Page], root: u64) -> Scratch {
    let scratch = Scratch::new(tag);
    let wal = wal_with(ID, 0, &[(1, 1, root_record(ID, root, 1, 0))]);
    write_family(
        scratch.path(),
        &[("", &wal), (".pages", &page_file(ID, pages))],
    );
    scratch
}

// ------------------------------------------------------------------- clean

#[test]
fn a_clean_database_verifies_and_the_walk_is_read_only() {
    let scratch = Scratch::new("clean");
    let mut db = Database::open(scratch.path()).unwrap();
    db.execute_atomic(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, body TEXT NOT NULL);
         CREATE INDEX t_body ON t(body);",
    )
    .unwrap();
    for id in 0..24 {
        db.execute_params(
            "INSERT INTO t VALUES (?, ?)",
            &[
                Value::Integer(id),
                Value::Text(format!("row-{id:04}-{}", "x".repeat(700))),
            ],
        )
        .unwrap();
    }
    for id in 0..8 {
        db.execute_params(
            "UPDATE t SET body = ? WHERE id = ?",
            &[
                Value::Text(format!("changed-{id}-{}", "y".repeat(700))),
                Value::Integer(id),
            ],
        )
        .unwrap();
    }
    for id in 20..24 {
        db.execute_params("DELETE FROM t WHERE id = ?", &[Value::Integer(id)])
            .unwrap();
    }
    let report = db.verify_storage().unwrap();
    assert!(report.is_ok(), "{}", report.render());
    assert!(report.notes.is_empty(), "{}", report.render());
    assert!(report.stats.root_generation.unwrap() > 30);
    assert!(report.stats.reachable_pages > 0);
    assert!(report.stats.wal_frames > 30);
    assert!(report.stats.free_list_pages > 0, "{}", report.render());
    let report = gather(scratch.path());
    assert!(report.is_ok(), "{}", report.render());
    db.checkpoint().unwrap();
    let report = db.verify_storage().unwrap();
    assert!(report.is_ok(), "{}", report.render());
    assert!(report.stats.checkpoint_seq.is_some());
    drop(db);
    let before = family_bytes(scratch.path());
    let report = gather(scratch.path());
    assert!(report.is_ok(), "{}", report.render());
    assert_eq!(before, family_bytes(scratch.path()));
}

#[test]
fn a_missing_database_names_both_missing_files() {
    let scratch = Scratch::new("missing");
    let report = gather(scratch.path());
    assert_named(&report, "wal.missing");
    assert_named(&report, "pages.missing");
    assert!(report.notes.is_empty(), "{}", report.render());
}

#[test]
fn a_torn_journal_tail_is_a_note_and_is_not_truncated() {
    let scratch = seeded("torn");
    patch(scratch.path(), "", |bytes| {
        bytes.extend_from_slice(&[0xAA; 9])
    });
    let before = family_bytes(scratch.path());
    let report = gather(scratch.path());
    assert!(report.is_ok(), "{}", report.render());
    assert!(
        report.notes.iter().any(|note| note.contains("torn")),
        "{}",
        report.render()
    );
    assert_eq!(before, family_bytes(scratch.path()));
    // A writable open repairs the tail; the verifier after it is clean.
    drop(Database::open(scratch.path()).unwrap());
    let report = gather(scratch.path());
    assert!(report.is_ok(), "{}", report.render());
    assert!(report.notes.is_empty(), "{}", report.render());
}

#[test]
fn a_corrupt_final_frame_is_a_torn_tail_note_and_recovers_prefix() {
    let scratch = seeded("corrupt-final");
    let frames_before = gather(scratch.path()).stats.wal_frames;
    patch(scratch.path(), "", |bytes| {
        let frames = wal_frames(bytes);
        let (at, len) = *frames.last().unwrap();
        let last = at + 40 + len + 23;
        bytes[last] ^= 1;
    });
    let before = family_bytes(scratch.path());
    let report = gather(scratch.path());
    assert_eq!(report.stats.wal_frames, frames_before - 1);
    assert!(
        report.notes.iter().any(|note| note.contains("torn")),
        "{}",
        report.render()
    );
    assert!(
        !report
            .violated()
            .iter()
            .any(|name| name.starts_with("wal.frame.")),
        "{}",
        report.render()
    );
    assert_eq!(before, family_bytes(scratch.path()));
    drop(Database::open(scratch.path()).unwrap());
    let recovered = gather(scratch.path());
    assert!(recovered.is_ok(), "{}", recovered.render());
    assert_eq!(recovered.stats.wal_frames, frames_before - 1);
}

// ---------------------------------------------------------------- journal

#[test]
fn journal_header_and_frame_invariants_are_named() {
    // Header magic.
    let scratch = seeded("wal-magic");
    patch(scratch.path(), "", |bytes| bytes[0] = b'X');
    assert_named(&gather(scratch.path()), "wal.header");

    // Header checksum.
    let scratch = seeded("wal-hcrc");
    patch(scratch.path(), "", |bytes| bytes[48] ^= 1);
    assert_named(&gather(scratch.path()), "wal.header");

    // Truncated header.
    let scratch = seeded("wal-short");
    patch(scratch.path(), "", |bytes| bytes.truncate(40));
    assert_named(&gather(scratch.path()), "wal.header");

    // Frame header version.
    let scratch = seeded("wal-frame");
    patch(scratch.path(), "", |bytes| {
        let (at, _) = wal_frames(bytes)[0];
        bytes[at + 4] ^= 1;
    });
    assert_named(&gather(scratch.path()), "wal.frame.header");

    // Frame payload checksum.
    let scratch = seeded("wal-payload");
    patch(scratch.path(), "", |bytes| {
        let (at, _) = wal_frames(bytes)[0];
        bytes[at + 40] ^= 1;
    });
    let report = gather(scratch.path());
    assert_named(&report, "wal.frame.checksum");

    // Frame trailer marker.
    let scratch = seeded("wal-marker");
    patch(scratch.path(), "", |bytes| {
        let (at, len) = wal_frames(bytes)[0];
        bytes[at + 40 + len] = b'X';
    });
    let report = gather(scratch.path());
    assert_named(&report, "wal.frame.trailer");

    // Commit sequence gap: the frame header still has a valid checksum.
    let scratch = seeded("wal-seq");
    patch(scratch.path(), "", |bytes| {
        let (at, _) = wal_frames(bytes)[0];
        bytes[at + 24..at + 32].copy_from_slice(&7u64.to_le_bytes());
        fix_frame_header_crc(bytes, at);
    });
    let report = gather(scratch.path());
    assert_named(&report, "wal.frame.sequence");

    // Frame payload over the disk frame limit.
    let scratch = seeded("wal-limit");
    patch(scratch.path(), "", |bytes| {
        let (at, _) = wal_frames(bytes)[0];
        bytes[at + 8..at + 16].copy_from_slice(&(64u64 * 1024 + 1).to_le_bytes());
        fix_frame_header_crc(bytes, at);
    });
    let report = gather(scratch.path());
    assert_named(&report, "wal.frame.limit");
}

#[test]
fn journal_and_checkpoint_frontiers_are_named() {
    // Base sequence ahead of the checkpoint sequence.
    let scratch = checkpointed("wal-base");
    let checkpoint = fs::read(sidecar(scratch.path(), ".checkpoint")).unwrap();
    let seq = u64::from_le_bytes(checkpoint[24..32].try_into().unwrap());
    patch(scratch.path(), "", |bytes| {
        bytes[32..40].copy_from_slice(&(seq + 5).to_le_bytes());
        let crc = checksum(&bytes[..48]);
        bytes[48..52].copy_from_slice(&crc.to_le_bytes());
    });
    let report = gather(scratch.path());
    assert_named(&report, "wal.base_seq");

    // Journal frontier behind the checkpoint sequence.
    let scratch = checkpointed("wal-frontier");
    patch(scratch.path(), "", |bytes| {
        bytes[32..40].copy_from_slice(&0u64.to_le_bytes());
        let crc = checksum(&bytes[..48]);
        bytes[48..52].copy_from_slice(&crc.to_le_bytes());
    });
    let report = gather(scratch.path());
    assert_named(&report, "wal.checkpoint");
}

#[test]
fn checkpoint_record_invariants_are_named() {
    // Magic.
    let scratch = checkpointed("cp-magic");
    patch(scratch.path(), ".checkpoint", |bytes| bytes[0] = b'X');
    assert_named(&gather(scratch.path()), "checkpoint.header");

    // Truncated record.
    let scratch = checkpointed("cp-short");
    patch(scratch.path(), ".checkpoint", |bytes| bytes.truncate(12));
    assert_named(&gather(scratch.path()), "checkpoint.header");

    // Completion marker.
    let scratch = checkpointed("cp-marker");
    patch(scratch.path(), ".checkpoint", |bytes| {
        let len = u64::from_le_bytes(bytes[32..40].try_into().unwrap()) as usize;
        bytes[40 + len..44 + len].copy_from_slice(b"XXXX");
    });
    assert_named(&gather(scratch.path()), "checkpoint.marker");

    // Payload checksum.
    let scratch = checkpointed("cp-crc");
    patch(scratch.path(), ".checkpoint", |bytes| bytes[40] ^= 1);
    assert_named(&gather(scratch.path()), "checkpoint.checksum");

    // Declared payload length disagrees with the file.
    let scratch = checkpointed("cp-len");
    patch(scratch.path(), ".checkpoint", |bytes| {
        bytes[36] = 43;
    });
    assert_named(&gather(scratch.path()), "checkpoint.length");

    // Record identity names another database.
    let scratch = checkpointed("cp-id");
    patch(scratch.path(), ".checkpoint", |bytes| {
        bytes[8..24].copy_from_slice(&[9u8; 16]);
        let len = u64::from_le_bytes(bytes[32..40].try_into().unwrap()) as usize;
        let crc = checksum(&bytes[..40 + len]);
        bytes[44 + len..48 + len].copy_from_slice(&crc.to_le_bytes());
    });
    let report = gather(scratch.path());
    assert_named(&report, "checkpoint.identity");

    // Root generation differs from the checkpoint sequence.
    let scratch = checkpointed("cp-seq");
    patch(scratch.path(), ".checkpoint", |bytes| {
        let len = u64::from_le_bytes(bytes[32..40].try_into().unwrap()) as usize;
        let mut payload = bytes[40..40 + len].to_vec();
        payload[28..36].copy_from_slice(&77u64.to_le_bytes());
        bytes[40..40 + len].copy_from_slice(&payload);
        let crc = checksum(&bytes[..40 + len]);
        bytes[44 + len..48 + len].copy_from_slice(&crc.to_le_bytes());
    });
    let report = gather(scratch.path());
    assert_named(&report, "checkpoint.sequence");

    // Payload is not a disk-root record.
    let scratch = checkpointed("cp-record");
    let path = scratch.path();
    let id = {
        let wal = fs::read(path).unwrap();
        let mut id = [0u8; 16];
        id.copy_from_slice(&wal[16..32]);
        id
    };
    let wal = fs::read(path).unwrap();
    let seq = u64::from_le_bytes(wal[32..40].try_into().unwrap());
    let record = checkpoint_with(id, seq, &[0u8; 44]);
    write_family(path, &[(".checkpoint", &record)]);
    let report = gather(path);
    assert_named(&report, "checkpoint.record");
}

// ----------------------------------------------------------- root records

#[test]
fn root_record_invariants_are_named() {
    // A frame payload that is not a DPR1 record.
    let scratch = Scratch::new("root-record");
    let mut payload = b"XXXX".to_vec();
    payload.extend_from_slice(&[0u8; 40]);
    let wal = wal_with(ID, 0, &[(1, 1, payload)]);
    write_family(
        scratch.path(),
        &[
            ("", &wal),
            (".pages", &page_file(ID, &[leaf_page(&[(1, 0, 0, true)])])),
        ],
    );
    assert_named(&gather(scratch.path()), "root.record");

    // Root generation mismatch.
    let scratch = Scratch::new("root-gen");
    let wal = wal_with(ID, 0, &[(1, 1, root_record(ID, 1, 9, 0))]);
    write_family(
        scratch.path(),
        &[
            ("", &wal),
            (".pages", &page_file(ID, &[leaf_page(&[(1, 0, 0, true)])])),
        ],
    );
    let report = gather(scratch.path());
    assert_named(&report, "root.generation");
    assert_named(&report, "root.frontier");

    // Root record names another database id.
    let scratch = Scratch::new("root-id");
    let wal = wal_with(ID, 0, &[(1, 1, root_record([9u8; 16], 1, 1, 0))]);
    write_family(
        scratch.path(),
        &[
            ("", &wal),
            (".pages", &page_file(ID, &[leaf_page(&[(1, 0, 0, true)])])),
        ],
    );
    let report = gather(scratch.path());
    assert_named(&report, "root.identity");

    // Nonmonotonic root journal: the LSN decreases between commits.
    let scratch = Scratch::new("root-mono");
    let wal = wal_with(
        ID,
        0,
        &[
            (1, 1, root_record(ID, 0, 1, 10)),
            (2, 2, root_record(ID, 0, 2, 5)),
        ],
    );
    write_family(
        scratch.path(),
        &[("", &wal), (".pages", &page_file(ID, &[]))],
    );
    let report = gather(scratch.path());
    assert_named(&report, "root.monotonic");

    // The journal root diverges from the checkpoint root.
    let scratch = Scratch::new("root-diverge");
    let wal = wal_with(ID, 1, &[(2, 2, root_record(ID, 0, 2, 5))]);
    let checkpoint = checkpoint_with(ID, 1, &root_record(ID, 0, 1, 9));
    write_family(
        scratch.path(),
        &[
            ("", &wal),
            (".checkpoint", &checkpoint),
            (".pages", &page_file(ID, &[])),
        ],
    );
    let report = gather(scratch.path());
    assert_named(&report, "root.checkpoint");

    // A nonzero journal frontier with no committed root.
    let scratch = Scratch::new("root-frontier");
    let wal = wal_with(ID, 3, &[]);
    write_family(
        scratch.path(),
        &[("", &wal), (".pages", &page_file(ID, &[]))],
    );
    let report = gather(scratch.path());
    assert_named(&report, "root.frontier");
}

// ------------------------------------------------------------- page file

#[test]
fn page_file_and_page_invariants_are_named() {
    // Page file header magic.
    let scratch = synthetic("pages-magic", &[leaf_page(&[(1, 0, 0, true)])], 1);
    patch(scratch.path(), ".pages", |bytes| bytes[0] = b'X');
    assert_named(&gather(scratch.path()), "pages.header");

    // Page file identity differs from the journal.
    let scratch = synthetic("pages-id", &[leaf_page(&[(1, 0, 0, true)])], 1);
    let pages = page_file([9u8; 16], &[leaf_page(&[(1, 0, 0, true)])]);
    write_family(scratch.path(), &[(".pages", &pages)]);
    let report = gather(scratch.path());
    assert_named(&report, "pages.identity");

    // Missing page file.
    let scratch = synthetic("pages-missing", &[leaf_page(&[(1, 0, 0, true)])], 1);
    fs::remove_file(sidecar(scratch.path(), ".pages")).unwrap();
    assert_named(&gather(scratch.path()), "pages.missing");

    // Page kind: rewrite kind to 9 with a valid checksum.
    let scratch = synthetic("page-kind", &[leaf_page(&[(1, 0, 0, true)])], 1);
    patch(scratch.path(), ".pages", |bytes| {
        bytes[PAGE + 4] = 9;
        fix_page_crc(&mut bytes[PAGE..2 * PAGE]);
    });
    assert_named(&gather(scratch.path()), "page.header");

    // Page identity: slot 1 claims another page id.
    let scratch = synthetic("page-id", &[leaf_page(&[(1, 0, 0, true)])], 1);
    patch(scratch.path(), ".pages", |bytes| {
        bytes[PAGE + 8..PAGE + 16].copy_from_slice(&5u64.to_le_bytes());
        fix_page_crc(&mut bytes[PAGE..2 * PAGE]);
    });
    assert_named(&gather(scratch.path()), "page.identity");

    // Page checksum: flip a payload byte.
    let scratch = synthetic("page-crc", &[leaf_page(&[(1, 0, 0, true)])], 1);
    patch(scratch.path(), ".pages", |bytes| bytes[PAGE + 50] ^= 1);
    assert_named(&gather(scratch.path()), "page.checksum");

    // Page payload does not decode: a zero entry count.
    let scratch = synthetic(
        "page-payload",
        &[Page {
            kind: 1,
            generation: 1,
            lsn: 0,
            payload: vec![0, 0, 0, 0],
        }],
        1,
    );
    assert_named(&gather(scratch.path()), "page.payload");

    // Page exceeds its root frontier: generation 2 above root generation 1.
    let scratch = synthetic(
        "page-frontier",
        &[Page {
            kind: 1,
            generation: 2,
            lsn: 0,
            payload: leaf(&[(1, 0, 0, true)]),
        }],
        1,
    );
    assert_named(&gather(scratch.path()), "page.frontier");

    // Root page outside the page file.
    let scratch = synthetic("page-root", &[leaf_page(&[(1, 0, 0, true)])], 9);
    assert_named(&gather(scratch.path()), "page.reference");

    // Child page is not older than its parent.
    let scratch = synthetic(
        "page-order",
        &[leaf_page(&[(1, 0, 0, true)]), branch_page(&[(1, 2)])],
        2,
    );
    assert_named(&gather(scratch.path()), "page.order");

    // Overflow chain disagrees with the declared value length.
    let scratch = synthetic(
        "page-value",
        &[
            Page {
                kind: 3,
                generation: 1,
                lsn: 0,
                payload: {
                    let mut payload = 0u64.to_le_bytes().to_vec();
                    payload.extend_from_slice(b"abc");
                    payload
                },
            },
            leaf_page(&[(1, 1, 10, false)]),
        ],
        2,
    );
    assert_named(&gather(scratch.path()), "page.value");

    // A page reachable from two parents.
    let scratch = synthetic(
        "page-shared",
        &[
            leaf_page(&[(1, 0, 0, true)]),
            leaf_page(&[(2, 0, 0, true)]),
            branch_page(&[(1, 1), (2, 2)]),
            branch_page(&[(1, 1), (3, 3)]),
        ],
        4,
    );
    assert_named(&gather(scratch.path()), "page.shared");
}

#[test]
fn a_tree_deeper_than_64_levels_is_named() {
    let mut pages = vec![leaf_page(&[(1, 0, 0, true)])];
    for id in 2..=66u64 {
        pages.push(branch_page(&[(1, id - 1)]));
    }
    let scratch = synthetic("page-depth", &pages, 66);
    assert_named(&gather(scratch.path()), "page.depth");
}

// -------------------------------------------------------------- manifest

#[test]
fn manifest_invariants_are_named() {
    // Missing manifest is a note, not a violation.
    let scratch_missing = seeded("manifest-missing");
    fs::remove_file(sidecar(scratch_missing.path(), ".pages.root")).unwrap();
    let report = gather(scratch_missing.path());
    assert!(report.is_ok(), "{}", report.render());
    assert!(
        report.notes.iter().any(|note| note.contains("manifest")),
        "{}",
        report.render()
    );

    // Header magic.
    let scratch = seeded("manifest-magic");
    patch(scratch.path(), ".pages.root", |bytes| bytes[0] = b'X');
    assert_named(&gather(scratch.path()), "manifest.header");

    // Checksum.
    let scratch = seeded("manifest-crc");
    patch(scratch.path(), ".pages.root", |bytes| bytes[48] ^= 1);
    assert_named(&gather(scratch.path()), "manifest.checksum");

    // Identity names another page file.
    let scratch = seeded("manifest-id");
    patch(scratch.path(), ".pages.root", |bytes| {
        bytes[8..24].copy_from_slice(&[9u8; 16]);
        let crc = checksum(&bytes[..48]);
        bytes[48..52].copy_from_slice(&crc.to_le_bytes());
    });
    assert_named(&gather(scratch.path()), "manifest.identity");

    // Manifest ahead of the committed root.
    let scratch = seeded("manifest-ahead");
    let generation = gather(scratch.path()).stats.root_generation.unwrap();
    patch(scratch.path(), ".pages.root", |bytes| {
        bytes[32..40].copy_from_slice(&(generation + 5).to_le_bytes());
        let crc = checksum(&bytes[..48]);
        bytes[48..52].copy_from_slice(&crc.to_le_bytes());
    });
    assert_named(&gather(scratch.path()), "manifest.ahead");

    // Manifest names another root at the committed generation.
    let scratch = seeded("manifest-diverges");
    let generation = gather(scratch.path()).stats.root_generation.unwrap();
    patch(scratch.path(), ".pages.root", |bytes| {
        bytes[24..32].copy_from_slice(&999u64.to_le_bytes());
        bytes[32..40].copy_from_slice(&generation.to_le_bytes());
        let crc = checksum(&bytes[..48]);
        bytes[48..52].copy_from_slice(&crc.to_le_bytes());
    });
    assert_named(&gather(scratch.path()), "manifest.diverges");
}

// --------------------------------------------------- live handle invariants

#[test]
fn a_poisoned_store_reports_live_and_owner_invariants_until_reopen() {
    let scratch = Scratch::new("poisoned");
    let mut db = Database::open(scratch.path()).unwrap();
    db.execute_atomic("CREATE TABLE t(id INTEGER PRIMARY KEY, body TEXT NOT NULL)")
        .unwrap();
    db.execute_params(
        "INSERT INTO t VALUES (?, ?)",
        &[Value::Integer(1), Value::Text("first".into())],
    )
    .unwrap();
    {
        let report = db.verify_storage().unwrap();
        assert!(report.is_ok(), "{}", report.render());
    }
    db.set_storage_observer(Some(Arc::new(|barrier| {
        if barrier == WalBarrier::AfterSync {
            Err(std::io::Error::other("interrupted after sync"))
        } else {
            Ok(())
        }
    })))
    .unwrap();
    let error = db
        .execute_params(
            "INSERT INTO t VALUES (?, ?)",
            &[Value::Integer(2), Value::Text("second".into())],
        )
        .unwrap_err();
    assert_eq!(error.kind, rusql::v2::ErrorKind::OutcomeUnknown);
    let report = db.verify_storage().unwrap();
    assert_named(&report, "owner.poisoned");
    assert_named(&report, "root.live");
    assert!(
        !report
            .violated()
            .iter()
            .any(|name| name.starts_with("page.")
                || name.starts_with("wal.")
                || name.starts_with("manifest.")),
        "{}",
        report.render()
    );
    drop(db);
    // Reopen replays the durable frame and the contract holds again.
    let db = Database::open(scratch.path()).unwrap();
    let report = db.verify_storage().unwrap();
    assert!(report.is_ok(), "{}", report.render());
    // The interrupted commit was durable: both rows exist.
    let mut rows = db.query_params("SELECT count(*) FROM t", &[]).unwrap();
    let row = rows.next().unwrap().unwrap();
    assert_eq!(row, vec![Value::Integer(2)]);
}
