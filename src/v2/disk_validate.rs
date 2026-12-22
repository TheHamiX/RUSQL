//! Constraint validation over authoritative rows. Scratch files hold ordinary
//! keys or a fixed-size reference to wide values. A hash never decides equality.
use super::*;
use std::hash::{DefaultHasher, Hash, Hasher};

pub(super) struct UniqueCheck {
    small: RelationBuilder,
    wide: Option<RelationBuilder>,
    spill: Config,
}
impl UniqueCheck {
    pub(super) fn new(spill: Config, b: &Bindings<'_>) -> crate::Result<Self> {
        Ok(Self {
            small: RelationBuilder::with_cancellation(spill, b.cancellation_token())?,
            wide: None,
            spill,
        })
    }
    pub(super) fn push(&mut self, key: &[Value], rid: u64, b: &Bindings<'_>) -> crate::Result<()> {
        // Equal values must take the same path, including INTEGER/REAL pairs.
        if !key.iter().any(|v| {
            matches!(v,Value::Text(s) if s.len()>64)
                || matches!(v,Value::Blob(bytes) if bytes.len()>64)
        }) {
            return self.small.push(key);
        }
        let mut hash = DefaultHasher::new();
        key.hash(&mut hash);
        if self.wide.is_none() {
            self.wide = Some(RelationBuilder::with_cancellation(
                self.spill,
                b.cancellation_token(),
            )?);
        }
        self.wide.as_mut().expect("initialized").push(&[
            Value::Integer(hash.finish() as i64),
            Value::Integer(rid as i64),
        ])
    }
    pub(super) fn verify(
        self,
        source: &Snapshot,
        table: &Table,
        index: &super::super::plan::IndexInfo,
        b: &Bindings<'_>,
    ) -> crate::Result<()> {
        let mut previous = None;
        for item in self.small.finish()?.sort_by(Ord::cmp)?.iter()? {
            b.step(1)?;
            let row = item?;
            if previous.as_ref() == Some(&row) {
                return Err(duplicate());
            }
            previous = Some(row);
        }
        if let Some(wide) = self.wide {
            let tid = table_id(&source.state, &table.name)?;
            let sorted = wide.finish()?.sort_by(Ord::cmp)?;
            verify_wide(&sorted, b, |rid| {
                let row = get_row(source, tid, RowId(rid))?
                    .ok_or_else(|| sql_error("missing row during unique validation"))?;
                crate::index::key_for_parts(table, &index.keys, index.where_clause.as_ref(), &row)?
                    .ok_or_else(|| sql_error("missing unique key during validation"))
            })?;
        }
        Ok(())
    }
}
fn duplicate() -> crate::Error {
    sql_error("duplicate value violates unique constraint")
}

fn pair(row: &Row) -> crate::Result<(i64, u64)> {
    match row.as_slice() {
        [Value::Integer(hash), Value::Integer(rid)] => Ok((*hash, *rid as u64)),
        _ => Err(sql_error("invalid unique scratch entry")),
    }
}

fn verify_wide(
    rows: &Relation,
    b: &Bindings<'_>,
    load: impl Fn(u64) -> crate::Result<Row>,
) -> crate::Result<()> {
    let mut previous = None;
    let mut start = 0;
    for (pos, item) in rows.iter()?.enumerate() {
        b.step(1)?;
        let (hash, rid) = pair(&item?)?;
        if let Some((_, prior)) = previous.filter(|(h, _)| *h == hash) {
            let key = load(rid)?;
            if key == load(prior)? {
                return Err(duplicate());
            }
            // A genuine collision. Check any earlier rows in this bucket
            // without holding an unbounded set of potentially very large keys.
            if pos > start + 1 {
                for (i, old) in rows.iter()?.take(pos - 1).enumerate() {
                    b.step(1)?;
                    let (_, candidate) = pair(&old?)?;
                    if i >= start && key == load(candidate)? {
                        return Err(duplicate());
                    }
                }
            }
        } else {
            start = pos;
        }
        previous = Some((hash, rid));
    }
    Ok(())
}

impl Snapshot {
    /// FK routes use only unconditional, plain binary indexes. Inspect every
    /// candidate's full values again, including long-key digest collisions.
    pub(super) fn foreign_candidates(
        &self,
        name: &str,
        columns: &[String],
        wanted: &[Value],
    ) -> crate::Result<disk_query::RowScan<'_>> {
        if let Some(candidates) = self.probe(name, columns, wanted)? {
            Ok(candidates)
        } else {
            self.scan_main(name)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn colliding_scratch_keys_require_full_pairwise_comparison() {
        let b = Bindings::empty();
        let mut builder =
            RelationBuilder::with_cancellation(Config::default(), b.cancellation_token()).unwrap();
        for (hash, id) in [(0, 1), (3, 2), (3, 3), (3, 4), (3, 5)] {
            builder
                .push(&[Value::Integer(hash), Value::Integer(id)])
                .unwrap();
        }
        let sorted = builder.finish().unwrap();
        verify_wide(&sorted, &b, |id| Ok(vec![number(id)])).unwrap();
        assert!(verify_wide(&sorted, &b, |id| Ok(vec![number(if id == 5 {
            2
        } else {
            id
        })]))
        .is_err());
    }
}
