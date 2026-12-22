//! Page kinds 4 and 5 are the shadow store's compact leaf and branch layouts.
//! The legacy public map keeps writing kinds 1 and 2. Both readers accept
//! mixed trees so updating an old database needs no up-front rewrite.
use super::{corrupt, Key, Node, PageId, StorageResult, ValueRef, PAYLOAD};
use crate::storage::packed::{number, values, Reader};
use std::sync::Arc;

pub(super) const INLINE: usize = 384;
pub(super) const LEAF: u8 = 4;
pub(super) const BRANCH: u8 = 5;
const MAX_SEPARATOR: usize = (PAYLOAD - 4) / 2 - 8;

pub(super) fn encode_entry(out: &mut Vec<u8>, key: &Key, value: &ValueRef) -> StorageResult<()> {
    values(out, key, usize::MAX)?;
    if value.deleted {
        out.push(0);
    } else if let Some(bytes) = &value.inline {
        number(out, 2 + bytes.len() as u64);
        out.extend_from_slice(bytes);
    } else if value.page != 0 {
        out.push(1);
        number(out, value.page);
        number(out, value.len);
    } else {
        out.push(2); // empty live value
    }
    Ok(())
}

pub(super) fn encode_child(out: &mut Vec<u8>, key: &Key, page: PageId) -> StorageResult<()> {
    values(out, key, usize::MAX)?;
    out.extend_from_slice(&page.to_le_bytes());
    Ok(())
}

pub(super) fn encode(node: &Node) -> StorageResult<(u8, Vec<u8>)> {
    let mut out = Vec::with_capacity(PAYLOAD);
    match node {
        Node::Leaf(entries) => {
            out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
            for (key, value) in entries {
                encode_entry(&mut out, key, value)?;
            }
            Ok((LEAF, out))
        }
        Node::Branch(entries) => {
            out.extend_from_slice(&(entries.len() as u32).to_le_bytes());
            for (key, page) in entries {
                encode_child(&mut out, key, *page)?;
            }
            Ok((BRANCH, out))
        }
    }
}

fn reference(input: &mut Reader<'_>) -> StorageResult<ValueRef> {
    let tag = input.number()?;
    let mut value = ValueRef {
        page: 0,
        len: 0,
        deleted: tag == 0,
        inline: None,
    };
    match tag {
        0 | 2 => (),
        1 => {
            value.page = input.number()?;
            value.len = input.number()?;
            if value.page == 0 || value.len == 0 {
                return Err(corrupt("invalid packed overflow reference"));
            }
        }
        n if n - 2 <= INLINE as u64 => {
            value.len = n - 2;
            value.inline = Some(Arc::from(input.take(value.len as usize)?));
        }
        _ => return Err(corrupt("invalid inline value length")),
    }
    Ok(value)
}

pub(super) fn decode(kind: u8, data: &[u8]) -> StorageResult<Node> {
    let mut input = Reader(data);
    let count = u32::from_le_bytes(input.take(4)?.try_into().unwrap()) as usize;
    if count == 0 || count > input.0.len() / 2 {
        return Err(corrupt("invalid packed node count"));
    }
    let mut leaf: Vec<(Key, ValueRef)> = Vec::new();
    let mut branch: Vec<(Key, PageId)> = Vec::new();
    if kind == LEAF {
        leaf.reserve(count);
    } else {
        branch.reserve(count);
    }
    for _ in 0..count {
        let start = input.0.len();
        let key = input.values()?;
        if start - input.0.len() > MAX_SEPARATOR {
            return Err(corrupt("oversized packed separator"));
        }
        if kind == LEAF {
            if leaf.last().is_some_and(|(prev, _)| prev >= &key) {
                return Err(corrupt("unordered packed leaf"));
            }
            leaf.push((key, reference(&mut input)?));
        } else {
            if branch.last().is_some_and(|(prev, _)| prev >= &key) {
                return Err(corrupt("unordered packed branch"));
            }
            let page = u64::from_le_bytes(input.take(8)?.try_into().unwrap());
            if page == 0 {
                return Err(corrupt("null child page"));
            }
            branch.push((key, page));
        }
    }
    if !input.0.is_empty() {
        return Err(corrupt("trailing packed node bytes"));
    }
    if kind == LEAF {
        Ok(Node::Leaf(leaf))
    } else {
        Ok(Node::Branch(branch))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Value;

    #[test]
    fn malformed_lengths_references_and_tree_order_are_rejected() {
        let valid = [1, 0, 0, 0, 1, 1, 2, 5, 7, 8, 9];
        for n in 0..valid.len() {
            assert!(decode(LEAF, &valid[..n]).is_err());
        }
        let leaf = decode(LEAF, &valid).unwrap();
        assert_eq!(encode(&leaf).unwrap().1, valid);
        for bad in [
            &[1, 0, 0, 0, 0, 1, 0, 3][..],
            &[1, 0, 0, 0, 0, 1, 2, 0],
            &[1, 0, 0, 0, 0, 3],
            &[1, 0, 0, 0, 0, 2, 0],
            &[2, 0, 0, 0, 0, 2, 0, 2],
        ] {
            assert!(decode(LEAF, bad).is_err(), "{bad:?}");
        }
        let branch = Node::Branch(vec![
            (vec![Value::Integer(4)], 2),
            (vec![Value::Integer(1)], 1),
        ]);
        assert!(decode(BRANCH, &encode(&branch).unwrap().1).is_err());
    }
}

#[cfg(test)]
#[test]
fn mixed_page_generations_remain_readable_across_writes_and_reopen() {
    use super::{PagedMap, PagerOptions};
    use crate::Value;
    let dir = std::env::temp_dir().join(format!("rusql-mixed-pages-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("pages");
    let mut map = PagedMap::create_new(&path, PagerOptions::default()).unwrap();
    let key = |n| vec![Value::Integer(n), Value::Text("t".repeat(300))];
    for i in 0..25 {
        map.put(key(i), vec![i as u8], 1, 1).unwrap();
    }
    let original = map.snapshot();
    let mut tx = map.begin_shadow().unwrap();
    tx.change(key(24), Some(vec![111])).unwrap();
    map.install_shadow(tx.prepare().unwrap()).unwrap();
    assert_eq!(original.get(&key(24)).unwrap(), Some(vec![24]));
    assert_eq!(map.snapshot().get(&key(24)).unwrap(), Some(vec![111]));
    drop((original, tx));
    map.put(key(25), vec![99], 2, 2).unwrap();
    drop(map);
    let map = PagedMap::open(&path, PagerOptions::default()).unwrap();
    for i in 0..26 {
        let expected = match i {
            24 => 111,
            25 => 99,
            _ => i as u8,
        };
        assert_eq!(map.snapshot().get(&key(i)).unwrap(), Some(vec![expected]));
    }
    drop(map);
    std::fs::remove_dir_all(dir).unwrap();
}
