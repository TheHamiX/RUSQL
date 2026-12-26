//! Decoded search pages. The two frequent packed layouts have a shared
//! prefix, then an optional INTEGER and an eight-byte BLOB. Keep this suffix
//! in a flat array. Mixed pages, older layouts and all other types continue
//! through the normal decoder. This does not alter serialized page bytes.
use super::{corrupt, packed_nodes, Inner, Key, Node, PageId, StorageResult, Value, ValueRef};
use crate::storage::packed::Reader;
use std::{borrow::Cow, cmp::Ordering};

pub(super) enum ReadNode {
    Full(Node),
    Flat(Flat),
}
pub(super) struct Flat {
    prefix: Key,
    indexed: bool,
    suffix: Vec<(i64, u64)>,
    values: Vec<ValueRef>,
    children: Vec<PageId>,
}

fn integer(r: &mut Reader<'_>) -> StorageResult<i64> {
    let n = r.number()?;
    Ok(((n >> 1) as i64) ^ -((n & 1) as i64))
}
fn blob(id: u64) -> Value {
    Value::Blob(id.to_be_bytes().to_vec())
}

impl Flat {
    fn decode(id: PageId, kind: u8, data: &[u8]) -> StorageResult<Option<Self>> {
        if !matches!(kind, packed_nodes::LEAF | packed_nodes::BRANCH) {
            return Ok(None);
        }
        let mut input = Reader(data);
        let count = u32::from_le_bytes(input.take(4)?.try_into().unwrap()) as usize;
        if count == 0 || count > input.0.len() / 2 {
            return Err(corrupt("invalid packed node count"));
        }
        let indexed = match input.0.first() {
            Some(3) => false,
            Some(5) => true,
            _ => return Ok(None),
        };
        let mut first = Reader(&input.0[1..]);
        if first.take(1)? != [1] {
            return Ok(None);
        }
        let tag = integer(&mut first)?;
        if first.take(1)? != [7] {
            return Ok(None);
        }
        let mut prefix = vec![Value::Integer(tag), blob(first.number()?)];
        if indexed {
            if first.take(1)? != [7] {
                return Ok(None);
            }
            prefix.push(blob(first.number()?));
        }
        let header = &input.0[..input.0.len() - first.0.len()];
        let leaf = kind == packed_nodes::LEAF;
        let mut suffix = Vec::with_capacity(count);
        let mut values = Vec::with_capacity(if leaf { count } else { 0 });
        let mut children = Vec::with_capacity(if leaf { 0 } else { count });
        for _ in 0..count {
            let Some(rest) = input.0.strip_prefix(header) else {
                return Ok(None);
            };
            input.0 = rest;
            let n = if indexed {
                if input.take(1)? != [1] {
                    return Ok(None);
                }
                integer(&mut input)?
            } else {
                0
            };
            if input.take(1)? != [7] {
                return Ok(None);
            }
            let entry = (n, input.number()?);
            if suffix.last().is_some_and(|k| *k >= entry) {
                return Err(corrupt("unordered packed keys"));
            }
            suffix.push(entry);
            if leaf {
                let value = packed_nodes::reference(&mut input)?;
                if value.page >= id {
                    return Err(corrupt("value reference is not older than its leaf"));
                }
                values.push(value);
            } else {
                let child = u64::from_le_bytes(input.take(8)?.try_into().unwrap());
                if child == 0 || child >= id {
                    return Err(corrupt("invalid child page"));
                }
                children.push(child);
            }
        }
        if !input.0.is_empty() {
            return Err(corrupt("trailing packed node bytes"));
        }
        if !children.windows(2).all(|p| p[0] < p[1]) {
            let mut sorted = children.clone();
            sorted.sort_unstable();
            if sorted.windows(2).any(|p| p[0] == p[1]) {
                return Err(corrupt("duplicate child page"));
            }
        }
        Ok(Some(Self {
            prefix,
            indexed,
            suffix,
            values,
            children,
        }))
    }
    fn key(&self, i: usize) -> Key {
        let (n, rid) = self.suffix[i];
        let mut key = Vec::with_capacity(if self.indexed { 5 } else { 3 });
        key.extend_from_slice(&self.prefix);
        if self.indexed {
            key.push(Value::Integer(n));
        }
        key.push(blob(rid));
        key
    }
    fn prefix_order(&self, key: &[Value]) -> Ordering {
        self.prefix
            .as_slice()
            .cmp(&key[..self.prefix.len().min(key.len())])
    }
    fn bound(&self, key: &[Value], inclusive: bool) -> usize {
        match self.prefix_order(key) {
            Ordering::Less => return self.suffix.len(),
            Ordering::Greater => return 0,
            Ordering::Equal => {}
        }
        let tail = &key[self.prefix.len()..];
        // Resolve the common whole-id and integer-prefix bounds once.
        let plain = match (self.indexed, tail) {
            (false, [Value::Blob(id)]) => Some((0, id)),
            (true, [Value::Integer(n)]) => return self.suffix.partition_point(|(v, _)| v < n),
            (true, [Value::Integer(n), Value::Blob(id)]) => Some((*n, id)),
            _ => None,
        };
        if let Some((number, id)) = plain {
            if let Ok(bytes) = <[u8; 8]>::try_from(id.as_slice()) {
                let end = (number, u64::from_be_bytes(bytes));
                return self
                    .suffix
                    .partition_point(|v| *v < end || inclusive && *v == end);
            }
        }
        self.suffix.partition_point(|&entry| {
            let cmp = self.compare_tail(entry, tail);
            cmp.is_lt() || inclusive && cmp.is_eq()
        })
    }
    fn compare(&self, i: usize, key: &[Value]) -> Ordering {
        self.prefix_order(key)
            .then_with(|| self.compare_tail(self.suffix[i], &key[self.prefix.len()..]))
    }
    fn compare_tail(&self, (n, rid): (i64, u64), mut tail: &[Value]) -> Ordering {
        if self.indexed {
            let Some((first, rest)) = tail.split_first() else {
                return Ordering::Greater;
            };
            let cmp = Value::Integer(n).cmp(first);
            if !cmp.is_eq() {
                return cmp;
            }
            tail = rest;
        }
        match tail.first() {
            None => Ordering::Greater,
            Some(Value::Blob(bytes)) => rid
                .to_be_bytes()
                .as_slice()
                .cmp(bytes)
                .then_with(|| 1usize.cmp(&tail.len())),
            Some(other) => Value::Blob(Vec::new()).cmp(other),
        }
    }
}
impl ReadNode {
    /// Heap payload owned by this decoded node, excluding the enclosing
    /// `Arc<ReadNode>` allocation. Vector capacities and inline byte buffers
    /// are counted at their real allocation sizes.
    pub(super) fn heap_bytes(&self) -> usize {
        fn value_payload(value: &Value) -> usize {
            match value {
                Value::Text(text) => text.capacity(),
                Value::Blob(bytes) => bytes.capacity(),
                _ => 0,
            }
        }
        fn key_bytes(key: &Key) -> usize {
            key.capacity()
                .saturating_mul(std::mem::size_of::<Value>())
                .saturating_add(
                    key.iter()
                        .fold(0usize, |n, value| n.saturating_add(value_payload(value))),
                )
        }
        fn inline_bytes(value: &ValueRef) -> usize {
            value.inline.as_ref().map_or(0, |bytes| {
                bytes.len().saturating_add(2 * std::mem::size_of::<usize>())
            })
        }
        match self {
            Self::Full(Node::Leaf(entries)) => entries
                .capacity()
                .saturating_mul(std::mem::size_of::<(Key, ValueRef)>())
                .saturating_add(entries.iter().fold(0usize, |n, (key, value)| {
                    n.saturating_add(key_bytes(key))
                        .saturating_add(inline_bytes(value))
                })),
            Self::Full(Node::Branch(entries)) => entries
                .capacity()
                .saturating_mul(std::mem::size_of::<(Key, PageId)>())
                .saturating_add(
                    entries
                        .iter()
                        .fold(0usize, |n, (key, _)| n.saturating_add(key_bytes(key))),
                ),
            Self::Flat(page) => key_bytes(&page.prefix)
                .saturating_add(
                    page.suffix
                        .capacity()
                        .saturating_mul(std::mem::size_of::<(i64, u64)>()),
                )
                .saturating_add(
                    page.values
                        .capacity()
                        .saturating_mul(std::mem::size_of::<ValueRef>()),
                )
                .saturating_add(
                    page.values
                        .iter()
                        .fold(0usize, |n, value| n.saturating_add(inline_bytes(value))),
                )
                .saturating_add(
                    page.children
                        .capacity()
                        .saturating_mul(std::mem::size_of::<PageId>()),
                ),
        }
    }
    pub(super) fn decode(id: PageId, kind: u8, data: &[u8]) -> StorageResult<Self> {
        Ok(match Flat::decode(id, kind, data)? {
            Some(page) => Self::Flat(page),
            None => Self::Full(Inner::decode_checked(id, kind, data)?),
        })
    }
    #[cfg(test)]
    pub(super) fn compact(&self) -> bool {
        matches!(self, Self::Flat(_))
    }
    pub(super) fn leaf(&self) -> bool {
        match self {
            Self::Full(node) => matches!(node, Node::Leaf(_)),
            Self::Flat(page) => page.children.is_empty(),
        }
    }
    pub(super) fn len(&self) -> usize {
        match self {
            Self::Full(Node::Leaf(entries)) => entries.len(),
            Self::Full(Node::Branch(entries)) => entries.len(),
            Self::Flat(page) => page.suffix.len(),
        }
    }
    pub(super) fn child(&self, i: usize) -> PageId {
        match self {
            Self::Full(Node::Branch(entries)) => entries[i].1,
            Self::Flat(page) => page.children[i],
            _ => unreachable!("expected a branch"),
        }
    }
    pub(super) fn value(&self, i: usize) -> &ValueRef {
        match self {
            Self::Full(Node::Leaf(entries)) => &entries[i].1,
            Self::Flat(page) => &page.values[i],
            _ => unreachable!("expected a leaf"),
        }
    }
    pub(super) fn key(&self, i: usize) -> Cow<'_, [Value]> {
        match self {
            Self::Full(Node::Leaf(entries)) => Cow::Borrowed(&entries[i].0),
            Self::Full(Node::Branch(entries)) => Cow::Borrowed(&entries[i].0),
            Self::Flat(page) => Cow::Owned(page.key(i)),
        }
    }
    pub(super) fn compare(&self, i: usize, key: &[Value]) -> Ordering {
        match self {
            Self::Flat(page) => page.compare(i, key),
            Self::Full(_) => self.key(i).as_ref().cmp(key),
        }
    }
    pub(super) fn bound(&self, key: &[Value], inclusive: bool) -> usize {
        let before = |k: &Key| {
            let cmp = k.as_slice().cmp(key);
            cmp.is_lt() || inclusive && cmp.is_eq()
        };
        match self {
            Self::Full(Node::Leaf(entries)) => entries.partition_point(|(k, _)| before(k)),
            Self::Full(Node::Branch(entries)) => entries.partition_point(|(k, _)| before(k)),
            Self::Flat(page) => page.bound(key, inclusive),
        }
    }
}
