//! Window arguments and results are scratch relations. The input relation
//! remains in source order. Stable sorting and an original ordinal let us
//! evaluate arbitrary frames without retaining a complete partition in RAM.
use super::*;
use crate::ast::WindowExpr;
use crate::eval::window::{evaluate_partition, WindowInput, WindowPartition};
use crate::exec::ColumnName;
use crate::v2::spill::indexed::{Index, IndexBuilder, Lookup};

struct Partition<'a> {
    lookup: &'a Lookup<'a>,
    rows: Index,
    peers: Index,
    window: &'a WindowExpr,
    collation: Collation,
}
impl WindowPartition for Partition<'_> {
    fn len(&self) -> usize {
        self.rows.len()
    }
    fn groups(&self) -> usize {
        self.peers.len()
    }
    fn group_start(&self, group: usize) -> Result<usize> {
        if group == self.groups() {
            return Ok(self.len());
        }
        let start = self.peers.get(group)?.0;
        usize::try_from(start)
            .ok()
            .filter(|&pos| pos < self.len())
            .ok_or_else(|| Error::new("invalid window peer boundary"))
    }
    fn descending(&self) -> bool {
        self.window.order_by.first().is_some_and(|o| o.desc)
    }
    fn input(&self, pos: usize) -> Result<impl std::borrow::Borrow<WindowInput> + '_> {
        let (address, ordinal) = self.rows.get(pos)?;
        let mut row = self.lookup.get(address)?;
        let start = self.window.partition_by.len();
        let end = start + self.window.order_by.len();
        if row.get(end) != Some(&Value::Integer(ordinal as i64)) {
            return Err(Error::new("invalid window input ordinal"));
        }
        let Some(&Value::Boolean(included)) = row.get(end + 1) else {
            return Err(Error::new("invalid window input flag"));
        };
        let args = row.split_off(end + 2);
        row.truncate(end);
        row.drain(..start);
        Ok(WindowInput {
            partition: Vec::new(),
            order: row,
            args,
            included,
            collation: self.collation,
        })
    }
}

fn column(
    rows: &Relation,
    names: &[ColumnName],
    window: &WindowExpr,
    config: Config,
    b: &Bindings<'_>,
) -> Result<Relation> {
    let part_keys = window.partition_by.len();
    let keys = part_keys + window.order_by.len();
    let mut inputs = builder(config, b)?;
    let mut collation = Collation::Binary;
    for (index, row) in rows.iter()?.enumerate() {
        b.step(1)?;
        let scope = crate::exec::scope_from_row(names, &row?);
        let WindowInput {
            mut partition,
            order,
            args,
            included,
            collation: arg_collation,
        } = WindowInput::evaluate(window, &scope, b)?;
        // Collation comes from the bound expression and its schema.
        collation = arg_collation;
        partition.extend(order);
        partition.push(Value::Integer(
            i64::try_from(index).map_err(|_| Error::new("window input count overflow"))?,
        ));
        partition.push(Value::Boolean(included));
        partition.extend(args);
        inputs.push(&partition)?;
    }
    let sorted = inputs.finish()?.sort_by(|a, b| {
        let partition = a[..part_keys].cmp(&b[..part_keys]);
        if !partition.is_eq() {
            return partition;
        }
        for (i, key) in window.order_by.iter().enumerate() {
            let cmp = a[part_keys + i].cmp(&b[part_keys + i]);
            if !cmp.is_eq() {
                return if key.desc { cmp.reverse() } else { cmp };
            }
        }
        Ordering::Equal
    })?;
    let lookup = Lookup::new(&sorted)?;
    let mut scan = sorted.iter()?;
    let mut output = builder(config, b)?;
    let mut bytes = 0;
    let mut evaluate = |rows: IndexBuilder, peers: IndexBuilder| -> Result<()> {
        let part = Partition {
            lookup: &lookup,
            rows: rows.finish()?,
            peers: peers.finish()?,
            window,
            collation,
        };
        evaluate_partition(window, &part, b, &mut bytes, |pos, value| {
            let ordinal = part.rows.get(pos)?.1;
            output.push(&[Value::Integer(ordinal as i64), value])
        })
    };
    let mut positions = IndexBuilder::default();
    let mut peers = IndexBuilder::default();
    let mut previous: Option<Row> = None;
    loop {
        let address = lookup.address(&scan);
        let Some(mut row) = scan.next().transpose()? else {
            break;
        };
        b.step(1)?;
        if previous
            .as_ref()
            .is_some_and(|old| old[..part_keys] != row[..part_keys])
        {
            evaluate(std::mem::take(&mut positions), std::mem::take(&mut peers))?;
        }
        let Some(&Value::Integer(ordinal)) = row.get(keys) else {
            return Err(Error::new("missing window input ordinal"));
        };
        row.truncate(keys);
        if previous.as_ref() != Some(&row) {
            peers.push(positions.len() as u64, 0)?;
            previous = Some(row);
        }
        positions.push(address, ordinal as u64)?;
    }
    if positions.len() > 0 {
        evaluate(positions, peers)?;
    }
    output.finish()?.sort_by(|a, b| a[0].cmp(&b[0]))
}

pub(super) fn extend(
    rows: Relation,
    names: &[ColumnName],
    windows: &[WindowExpr],
    config: Config,
    b: &Bindings<'_>,
) -> Result<Relation> {
    // Limit simultaneous open column readers even for a long SELECT list.
    let mut extended = rows.clone();
    for batch in windows.chunks(8) {
        let mut columns = batch
            .iter()
            .map(|window| column(&rows, names, window, config, b)?.iter())
            .collect::<Result<Vec<_>>>()?;
        let mut next = builder(config, b)?;
        for (index, row) in extended.iter()?.enumerate() {
            b.step(1)?;
            let mut row = row?;
            for reader in &mut columns {
                let mut entry = reader
                    .next()
                    .transpose()?
                    .ok_or_else(|| Error::new("missing window result"))?;
                if entry.len() != 2 || entry[0] != Value::Integer(index as i64) {
                    return Err(Error::new("invalid window result ordinal"));
                }
                row.push(entry.pop().unwrap());
            }
            next.push(&row)?;
        }
        for reader in &mut columns {
            if reader.next().transpose()?.is_some() {
                return Err(Error::new("extra window result"));
            }
        }
        extended = next.finish()?;
    }
    Ok(extended)
}
