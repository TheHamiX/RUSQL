//! Sorted shadow edits. Descend once per touched child, carry untouched
//! separators forward, then pack the result into byte-balanced pages.
use super::{
    alloc_page, corrupt, err, free_value_chain, packed_nodes, write_value, Inner, Key, Node,
    PageId, PagerRoot, PagerWrite, StorageErrorKind, StorageResult, ValueRef, PAYLOAD,
};
use std::collections::{btree_map, BTreeMap};
use std::iter::Peekable;

type Changes = BTreeMap<Key, Option<Vec<u8>>>;
type Pending = Peekable<btree_map::IntoIter<Key, Option<Vec<u8>>>>;
type Children = Vec<(Key, PageId)>;

impl PagerWrite {
    pub(crate) fn change_many(&mut self, changes: Changes) -> StorageResult<()> {
        if changes.is_empty() {
            return Ok(());
        }
        if self.failed {
            return Err(err(
                StorageErrorKind::NotCommitted,
                "private page transaction failed",
            ));
        }
        let mut inner = self
            .inner
            .lock()
            .map_err(|_| corrupt("pager lock poisoned"))?;
        // Reject limit errors before any physical I/O so SQL can roll back
        // the statement without fencing the whole transaction.
        for (key, value) in &changes {
            if value
                .as_ref()
                .is_some_and(|v| v.len() > inner.options.max_value_bytes)
            {
                return Err(err(StorageErrorKind::Limit, "value exceeds pager limit"));
            }
            if !super::key_fits(key) {
                return Err(err(
                    StorageErrorKind::Limit,
                    "index key does not fit a page",
                ));
            }
        }
        for key in changes.keys() {
            if self.delta_overflow || self.delta_keys.len() >= super::MAX_DELTA_KEYS {
                self.delta_overflow = true;
                break;
            }
            self.delta_keys.push(key.clone());
        }
        self.failed = true;
        let mut batch = Batch {
            inner: &mut inner,
            root: self.current,
            pages: &mut self.edits,
            edits: changes.into_iter().peekable(),
        };
        let result = batch.apply();
        match result {
            Ok(root) => {
                self.current.root = root;
                self.failed = false;
                Ok(())
            }
            Err(mut e) => {
                if e.kind == StorageErrorKind::OutcomeUnknown {
                    e.kind = StorageErrorKind::NotCommitted;
                }
                Err(e)
            }
        }
    }
}

struct Batch<'a> {
    inner: &'a mut Inner,
    root: PagerRoot,
    pages: &'a mut super::ShadowPages,
    edits: Pending,
}
impl Batch<'_> {
    fn apply(&mut self) -> StorageResult<PageId> {
        let mut children = self.merge(self.root.root, None, 0)?;
        while children.len() > 1 {
            children = self.branches(children)?;
        }
        debug_assert!(self.edits.peek().is_none());
        Ok(children[0].1)
    }

    fn pending(&mut self, upper: Option<&Key>) -> bool {
        self.edits
            .peek()
            .is_some_and(|(key, _)| upper.is_none_or(|bound| key < bound))
    }

    fn merge(&mut self, id: PageId, upper: Option<&Key>, depth: usize) -> StorageResult<Children> {
        if depth > 64 {
            return Err(corrupt("batch insertion depth/cycle limit"));
        }
        let node = if id == 0 {
            Node::Leaf(Vec::new())
        } else {
            self.pages.garbage.push(id);
            self.inner.node(id)?
        };
        match node {
            Node::Branch(children) => {
                let mut merged = Vec::with_capacity(children.len());
                let mut current = children.into_iter().peekable();
                while let Some((key, page)) = current.next() {
                    let end = current.peek().map(|(key, _)| key).or(upper);
                    if self.pending(end) {
                        merged.extend(self.merge(page, end, depth + 1)?);
                    } else {
                        merged.push((key, page));
                    }
                }
                self.branches(merged)
            }
            Node::Leaf(entries) => {
                let mut merged = Vec::with_capacity(entries.len());
                let mut old = entries.into_iter().peekable();
                while self.pending(upper) {
                    let (key, bytes) = self.edits.next().unwrap();
                    while old.peek().is_some_and(|(k, _)| k < &key) {
                        merged.push(old.next().unwrap());
                    }
                    if old.peek().is_some_and(|(k, _)| k == &key) {
                        free_value_chain(
                            self.inner,
                            &old.next().unwrap().1,
                            &mut self.pages.garbage,
                        )?;
                    }
                    merged.push((key, write_value(self.inner, bytes, self.root, self.pages)?));
                }
                merged.extend(old);
                // A completely empty child retains one separator tombstone so
                // its parent can still route the next insertion correctly.
                if merged.iter().any(|(_, v)| !v.deleted) {
                    merged.retain(|(_, v)| !v.deleted);
                } else {
                    merged.truncate(1);
                }
                self.pack(
                    &merged,
                    packed_nodes::LEAF,
                    packed_nodes::encode_entry,
                    |v: &ValueRef| v.page,
                )
            }
        }
    }
    fn branches(&mut self, entries: Children) -> StorageResult<Children> {
        self.pack(
            &entries,
            packed_nodes::BRANCH,
            |buf, key, page| packed_nodes::encode_child(buf, key, *page),
            |p| *p,
        )
    }

    fn pack<T>(
        &mut self,
        entries: &[(Key, T)],
        kind: u8,
        encode: impl Fn(&mut Vec<u8>, &Key, &T) -> StorageResult<()>,
        referenced: impl Fn(&T) -> PageId,
    ) -> StorageResult<Children> {
        let mut data = vec![0; 4];
        let mut offsets = Vec::with_capacity(entries.len() + 1);
        offsets.push(4);
        for (key, v) in entries {
            encode(&mut data, key, v)?;
            offsets.push(data.len());
        }
        let capacity = PAYLOAD - 4;
        let mut children = Vec::new();
        let mut first = 0;
        while first < entries.len() {
            let start = offsets[first];
            let remaining = data.len() - start;
            let target = remaining.div_ceil(remaining.div_ceil(capacity));
            let mut end = offsets.partition_point(|&at| at <= start + target) - 1;
            // Branches must reduce the number of children at every level.
            let minimum = if kind == packed_nodes::BRANCH { 2 } else { 1 };
            end = end.max((first + minimum).min(entries.len()));
            if offsets[end] - start > capacity {
                return Err(corrupt("oversized batch entry"));
            }
            let min = entries[first..end]
                .iter()
                .map(|(_, v)| referenced(v))
                .max()
                .unwrap_or(0);
            // The previous page is already written. Reuse its final four
            // scratch bytes for the next page header without copying records.
            data[start - 4..start].copy_from_slice(&((end - first) as u32).to_le_bytes());
            let page = alloc_page(
                self.inner,
                kind,
                &data[start - 4..offsets[end]],
                min,
                self.root.generation,
                self.root.lsn,
                Some(self.pages),
            )?;
            children.push((entries[first].0.clone(), page));
            first = end;
        }
        Ok(children)
    }
}
