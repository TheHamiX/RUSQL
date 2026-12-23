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
    fn compare(&self, i: usize, key: &[Value]) -> Ordering {
        let prefix_len = self.prefix.len();
        let mut cmp = self
            .prefix
            .as_slice()
            .cmp(&key[..prefix_len.min(key.len())]);
        if !cmp.is_eq() {
            return cmp;
        }
        let mut tail = &key[prefix_len..];
        let (n, rid) = self.suffix[i];
        if self.indexed {
            let Some((first, rest)) = tail.split_first() else {
                return Ordering::Greater;
            };
            cmp = Value::Integer(n).cmp(first);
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
        let (mut lo, mut hi) = (0, self.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let cmp = self.compare(mid, key);
            if cmp.is_lt() || inclusive && cmp.is_eq() {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        lo
    }
}
