//! Read-only page file verification.
//!
//! Walks the fixed page layout, the tree nodes and the overflow chains from
//! one committed root and names every violated invariant. Unreachable slots
//! may hold uncommitted shadow pages or older versions and are never an error
//! by themselves; they are only counted. Nothing here writes, repairs or
//! creates a file.
use super::{decode_node, page_checksum, u32at, u64at, Node, PageId, ValueRef, PAGE, PAYLOAD};
use crate::storage::verify::StorageReport;
use crate::storage::wal::checksum;
use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

/// One committed root the page file must serve.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PageRootSpec {
    pub root: PageId,
    pub generation: u64,
    pub lsn: u64,
}

/// Facts collected by the read-only page file walk.
pub(crate) struct PageFileFacts {
    pub database_id: [u8; 16],
    pub slots: u64,
    pub reachable: BTreeSet<PageId>,
    pub max_depth: u32,
}

struct PageHeader {
    kind: u8,
    payload: usize,
}

/// A committed tree node or overflow page header. `frontier` is the root a
/// snapshot pins: pages must not carry a newer generation or LSN. A checkpoint
/// root page is only checked as a page header, as `validate_root_page` does.
fn check_page(
    bytes: &[u8; PAGE],
    id: PageId,
    frontier: Option<PageRootSpec>,
    report: &mut StorageReport,
) -> Option<PageHeader> {
    let mut valid = true;
    if &bytes[..4] != b"PGV2"
        || !matches!(bytes[4], 1..=5)
        || bytes[5..8].iter().any(|&byte| byte != 0)
    {
        report.record(
            "page.header",
            format!("page {id} has an invalid magic, kind or reserved bytes"),
        );
        valid = false;
    }
    let declared = u32at(bytes, 36);
    if declared as usize > PAYLOAD
        || bytes[32..36].iter().any(|&byte| byte != 0)
        || bytes[44..48].iter().any(|&byte| byte != 0)
    {
        report.record(
            "page.header",
            format!("page {id} has an invalid payload length or reserved field"),
        );
        valid = false;
    }
    let field_id = u64at(bytes, 8);
    if field_id != id {
        report.record(
            "page.identity",
            format!("page slot {id} carries identity {field_id}"),
        );
        valid = false;
    }
    if u32at(bytes, 40) != page_checksum(bytes) {
        report.record("page.checksum", format!("page {id} checksum mismatch"));
        valid = false;
    }
    if !valid {
        return None;
    }
    if let Some(root) = frontier {
        let generation = u64at(bytes, 16);
        let lsn = u64at(bytes, 24);
        if generation > root.generation || lsn > root.lsn {
            report.record(
                "page.frontier",
                format!(
                    "page {id} generation {generation}/lsn {lsn} exceeds root {}/{}",
                    root.generation, root.lsn
                ),
            );
        }
    }
    Some(PageHeader {
        kind: bytes[4],
        payload: declared as usize,
    })
}

struct Walker<'a> {
    file: &'a mut File,
    slots: u64,
    frontier: PageRootSpec,
    reachable: BTreeSet<PageId>,
    max_depth: u32,
    report: &'a mut StorageReport,
}

impl Walker<'_> {
    fn read(&mut self, id: PageId) -> Option<([u8; PAGE], PageHeader)> {
        let Some(offset) = id.checked_mul(PAGE as u64) else {
            self.report
                .record("page.reference", format!("page {id} offset overflows"));
            return None;
        };
        let mut bytes = [0u8; PAGE];
        if self.file.seek(SeekFrom::Start(offset)).is_err()
            || self.file.read_exact(&mut bytes).is_err()
        {
            self.report.record(
                "page.reference",
                format!("page {id} cannot be read at offset {offset}"),
            );
            return None;
        }
        let header = check_page(&bytes, id, Some(self.frontier), self.report)?;
        Some((bytes, header))
    }

    fn walk_tree(&mut self, root: PageId) {
        let mut stack: Vec<(PageId, u32)> = vec![(root, 1)];
        while let Some((id, depth)) = stack.pop() {
            if depth > 64 {
                self.report.record(
                    "page.depth",
                    format!("tree path through page {id} exceeds 64 levels"),
                );
                continue;
            }
            if !self.reachable.insert(id) {
                self.report.record(
                    "page.shared",
                    format!("page {id} is reachable from more than one place"),
                );
                continue;
            }
            self.max_depth = self.max_depth.max(depth);
            let Some((bytes, header)) = self.read(id) else {
                continue;
            };
            let payload = &bytes[48..48 + header.payload];
            let node = match decode_node(header.kind, payload) {
                Ok(node) => node,
                Err(error) => {
                    self.report
                        .record("page.payload", format!("page {id}: {}", error.message));
                    continue;
                }
            };
            match node {
                Node::Leaf(entries) => {
                    for (_, value) in entries {
                        self.check_value(id, &value);
                    }
                }
                Node::Branch(children) => {
                    let mut listed = BTreeSet::new();
                    for (_, child) in children {
                        if child == 0 {
                            self.report
                                .record("page.reference", format!("page {id} has a null child"));
                        } else if child >= id {
                            self.report.record(
                                "page.order",
                                format!("page {id} child {child} is not older than its parent"),
                            );
                        } else if child > self.slots {
                            self.report.record(
                                "page.reference",
                                format!(
                                    "page {id} child {child} is outside the {}-page file",
                                    self.slots
                                ),
                            );
                        } else if !listed.insert(child) {
                            self.report.record(
                                "page.shared",
                                format!("page {id} lists child {child} twice"),
                            );
                        } else {
                            stack.push((child, depth + 1));
                        }
                    }
                }
            }
        }
    }

    fn check_value(&mut self, leaf: PageId, value: &ValueRef) {
        if value.page == 0 {
            // Inline, deleted and empty live values carry no page. Only a
            // length without storage breaks the reference layout.
            if value.inline.is_none() && value.len != 0 {
                self.report.record(
                    "page.value",
                    format!(
                        "page {leaf} has a {}-byte value with no page and no inline bytes",
                        value.len
                    ),
                );
            }
            return;
        }
        if value.deleted {
            self.report.record(
                "page.value",
                format!(
                    "page {leaf} marks a tombstone that still references page {}",
                    value.page
                ),
            );
        }
        if value.len == 0 {
            self.report.record(
                "page.value",
                format!(
                    "page {leaf} has an empty overflow reference to page {}",
                    value.page
                ),
            );
        }
        if value.page >= leaf {
            self.report.record(
                "page.order",
                format!(
                    "page {leaf} references value page {} that is not older than its leaf",
                    value.page
                ),
            );
            return;
        }
        if value.page > self.slots {
            self.report.record(
                "page.reference",
                format!(
                    "page {leaf} references value page {} outside the {}-page file",
                    value.page, self.slots
                ),
            );
            return;
        }
        self.walk_overflow(leaf, value);
    }

    fn walk_overflow(&mut self, leaf: PageId, value: &ValueRef) {
        let Ok(expected) = usize::try_from(value.len) else {
            self.report.record(
                "page.value",
                format!(
                    "page {leaf} has an unrepresentable value length {}",
                    value.len
                ),
            );
            return;
        };
        let limit = expected.div_ceil(PAYLOAD - 8).max(1);
        let mut id = value.page;
        let mut total = 0usize;
        let mut steps = 0usize;
        while id != 0 {
            steps += 1;
            if steps > limit {
                self.report.record(
                    "page.value",
                    format!("page {leaf} overflow chain exceeds its {expected}-byte length"),
                );
                return;
            }
            if id >= leaf {
                self.report.record(
                    "page.order",
                    format!("page {leaf} overflow page {id} is not older than its leaf"),
                );
                return;
            }
            if id > self.slots {
                self.report.record(
                    "page.reference",
                    format!(
                        "page {leaf} references overflow page {id} outside the {}-page file",
                        self.slots
                    ),
                );
                return;
            }
            if !self.reachable.insert(id) {
                self.report.record(
                    "page.shared",
                    format!("overflow page {id} is reachable from more than one place"),
                );
                return;
            }
            let Some((bytes, header)) = self.read(id) else {
                return;
            };
            if header.kind != 3 {
                self.report.record(
                    "page.value",
                    format!("overflow page {id} has kind {}", header.kind),
                );
                return;
            }
            if header.payload < 8 {
                self.report.record(
                    "page.value",
                    format!("overflow page {id} carries only {} bytes", header.payload),
                );
                return;
            }
            total = match total.checked_add(header.payload - 8) {
                Some(total) => total,
                None => {
                    self.report.record(
                        "page.value",
                        format!("overflow chain from page {leaf} overflows"),
                    );
                    return;
                }
            };
            if total > expected {
                self.report.record(
                    "page.value",
                    format!(
                        "overflow chain from page {leaf} exceeds its declared {expected} bytes"
                    ),
                );
                return;
            }
            let next = u64at(&bytes, 48);
            if next == 0 {
                break;
            }
            if next >= id {
                self.report.record(
                    "page.order",
                    format!("overflow chain is not backwards at page {id}"),
                );
                return;
            }
            id = next;
        }
        if total != expected {
            self.report.record(
                "page.value",
                format!(
                    "overflow chain from page {leaf} yields {total} bytes; the reference declares {expected}"
                ),
            );
        }
    }
}

/// Walk the page file without creating, truncating or rewriting it. `live_root`
/// is the authoritative committed root; its tree and overflow chains are
/// checked in full. `checkpoint_root` is only checked as a page header, because
/// recovery validates that page alone and older writers could recycle it.
pub(crate) fn verify_page_file(
    path: &Path,
    expected_id: Option<[u8; 16]>,
    live_root: Option<PageRootSpec>,
    checkpoint_root: Option<PageRootSpec>,
    report: &mut StorageReport,
) -> Option<PageFileFacts> {
    let mut file = match File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            report.record(
                "pages.missing",
                format!("no page file at {}", path.display()),
            );
            return None;
        }
        Err(error) => {
            report.record("pages.unreadable", format!("{}: {error}", path.display()));
            return None;
        }
    };
    let length = match file.metadata() {
        Ok(meta) => meta.len(),
        Err(error) => {
            report.record("pages.unreadable", format!("{}: {error}", path.display()));
            return None;
        }
    };
    let total_pages = length / PAGE as u64;
    if total_pages == 0 {
        report.record(
            "pages.header",
            format!("page file is {length} bytes; shorter than one page"),
        );
        return None;
    }
    let mut header = [0u8; PAGE];
    if file.read_exact(&mut header).is_err() {
        report.record("pages.unreadable", "page file header read failed");
        return None;
    }
    if &header[..8] != b"RUSQLPG2" {
        report.record("pages.header", "page file magic is not RUSQLPG2");
    } else if u32at(&header, 8) != 1 || u32at(&header, 12) != PAGE as u32 {
        report.record(
            "pages.header",
            "page file version or page size is unsupported",
        );
    }
    if u32at(&header, 32) != checksum(&header[..32]) || header[36..].iter().any(|&byte| byte != 0) {
        report.record(
            "pages.header",
            "page file header checksum or padding is invalid",
        );
    }
    let mut database_id = [0; 16];
    database_id.copy_from_slice(&header[16..32]);
    if let Some(expected) = expected_id {
        if database_id != expected {
            report.record(
                "pages.identity",
                format!(
                    "page file {} names another database than the committed root",
                    path.display()
                ),
            );
        }
    }
    if length % PAGE as u64 != 0 {
        report.note(format!(
            "page file has {} trailing bytes; recovery truncates them",
            length % PAGE as u64
        ));
    }
    let slots = total_pages - 1;
    report.stats.page_slots = slots;
    let mut facts = PageFileFacts {
        database_id,
        slots,
        reachable: BTreeSet::new(),
        max_depth: 0,
    };
    if let Some(spec) = live_root {
        if spec.root > slots {
            report.record(
                "page.reference",
                format!("root page {} is outside the {slots}-page file", spec.root),
            );
        } else if spec.root != 0 {
            let mut walker = Walker {
                file: &mut file,
                slots,
                frontier: spec,
                reachable: BTreeSet::new(),
                max_depth: 0,
                report: &mut *report,
            };
            walker.walk_tree(spec.root);
            facts.reachable = walker.reachable;
            facts.max_depth = walker.max_depth;
        }
    }
    if let Some(spec) = checkpoint_root {
        let live = live_root.map(|root| root.root).unwrap_or(0);
        if spec.root != 0 && spec.root != live {
            if spec.root > slots {
                report.record(
                    "page.reference",
                    format!(
                        "checkpoint root page {} is outside the {slots}-page file",
                        spec.root
                    ),
                );
            } else {
                let offset = spec.root * PAGE as u64;
                let mut bytes = [0u8; PAGE];
                if file.seek(SeekFrom::Start(offset)).is_err()
                    || file.read_exact(&mut bytes).is_err()
                {
                    report.record(
                        "page.reference",
                        format!("checkpoint root page {} cannot be read", spec.root),
                    );
                } else {
                    let _ = check_page(&bytes, spec.root, None, report);
                }
            }
        }
    }
    report.stats.reachable_pages = facts.reachable.len() as u64;
    report.stats.orphan_pages = slots.saturating_sub(report.stats.reachable_pages);
    report.stats.max_tree_depth = facts.max_depth;
    Some(facts)
}
