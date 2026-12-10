//! Bounded, typed column storage. NULL masks use one bit per physical row;
//! selection indices address physical rows while ordinals preserve source order.
use super::budget::{Budget, Reservation};
use crate::{Error, Result, Row, Value};
use std::mem::size_of;

pub const MAX_BATCH_ROWS: usize = 1024;
#[derive(Debug)]
pub enum ColumnData {
    Null(usize),
    Boolean(Vec<bool>),
    Integer(Vec<i64>),
    Real(Vec<f64>),
    Text {
        bytes: Vec<u8>,
        offsets: Vec<usize>,
    },
    Blob {
        bytes: Vec<u8>,
        offsets: Vec<usize>,
    },
    /// Expressions/foreign iterators can contain several concrete types.
    Mixed(Vec<Value>),
}
#[derive(Debug)]
pub struct Column {
    pub data: ColumnData,
    nulls: Vec<u64>,
}
impl Column {
    pub fn is_null(&self, row: usize) -> bool {
        self.nulls[row / 64] & (1 << (row % 64)) != 0
    }
    pub fn null_mask(&self) -> &[u64] {
        &self.nulls
    }
    fn value(&self, row: usize) -> Value {
        if self.is_null(row) {
            return Value::Null;
        }
        match &self.data {
            ColumnData::Null(_) => Value::Null,
            ColumnData::Boolean(values) => Value::Boolean(values[row]),
            ColumnData::Integer(values) => Value::Integer(values[row]),
            ColumnData::Real(values) => Value::Real(values[row]),
            ColumnData::Text { bytes, offsets } => Value::Text(
                String::from_utf8(bytes[offsets[row]..offsets[row + 1]].to_vec())
                    .expect("text column is valid UTF-8"),
            ),
            ColumnData::Blob { bytes, offsets } => {
                Value::Blob(bytes[offsets[row]..offsets[row + 1]].to_vec())
            }
            ColumnData::Mixed(values) => values[row].clone(),
        }
    }
}
#[derive(Debug)]
pub struct Batch {
    columns: Vec<Column>,
    ordinals: Vec<u64>,
    selection: Vec<u16>,
    bytes: usize,
    _reservation: Reservation,
}

/// Conservative owned-row allocation accounting, including Value slots.
pub fn row_bytes(row: &[Value]) -> usize {
    row.iter().fold(
        size_of::<Row>() + row.len().saturating_mul(size_of::<Value>()),
        |n, v| {
            n.saturating_add(match v {
                Value::Text(s) => s.len(),
                Value::Blob(b) => b.len(),
                _ => 0,
            })
        },
    )
}
fn kind(value: &Value) -> u8 {
    match value {
        Value::Null => 0,
        Value::Boolean(_) => 1,
        Value::Integer(_) => 2,
        Value::Real(_) => 3,
        Value::Text(_) => 4,
        Value::Blob(_) => 5,
    }
}
impl Batch {
    pub fn from_rows(
        rows: Vec<Row>,
        ordinals: Vec<u64>,
        budget: &Budget,
        max_bytes: usize,
    ) -> Result<Self> {
        if rows.len() > MAX_BATCH_ROWS {
            return Err(Error::new("batch row limit exceeded"));
        }
        if rows.len() != ordinals.len() {
            return Err(Error::new("batch ordinal count mismatch"));
        }
        let width = rows.first().map_or(0, Vec::len);
        if rows.iter().any(|row| row.len() != width) {
            return Err(Error::new("batch row width mismatch"));
        }
        let bytes = rows
            .iter()
            .fold(width.saturating_mul(size_of::<Column>()), |n, row| {
                n.saturating_add(row_bytes(row) + 18)
            });
        if bytes > max_bytes {
            return Err(Error::new("batch byte limit exceeded"));
        }
        // Includes both row staging and column construction at peak. It remains
        // conservatively charged while the output lives, so queues need no
        // separate payload charge when they move this owned Batch.
        let reservation = budget.reserve(
            bytes
                .checked_mul(2)
                .ok_or_else(|| Error::new("batch size overflow"))?,
        )?;
        let count = rows.len();
        let mut columns = Vec::with_capacity(width);
        for index in 0..width {
            let mut column_kind = 0;
            for row in &rows {
                let k = kind(&row[index]);
                if k != 0 {
                    if column_kind == 0 {
                        column_kind = k;
                    } else if column_kind != k {
                        column_kind = 6;
                        break;
                    }
                }
            }
            let mut nulls = vec![0; count.div_ceil(64)];
            for (i, row) in rows.iter().enumerate() {
                if row[index].is_null() {
                    nulls[i / 64] |= 1 << (i % 64);
                }
            }
            let data = match column_kind {
                0 => ColumnData::Null(count),
                1 => ColumnData::Boolean(
                    rows.iter()
                        .map(|r| matches!(r[index], Value::Boolean(true)))
                        .collect(),
                ),
                2 => ColumnData::Integer(
                    rows.iter()
                        .map(|r| {
                            if let Value::Integer(n) = r[index] {
                                n
                            } else {
                                0
                            }
                        })
                        .collect(),
                ),
                3 => ColumnData::Real(
                    rows.iter()
                        .map(|r| {
                            if let Value::Real(n) = r[index] {
                                n
                            } else {
                                0.0
                            }
                        })
                        .collect(),
                ),
                4 | 5 => {
                    let total = rows
                        .iter()
                        .map(|r| match &r[index] {
                            Value::Text(s) => s.len(),
                            Value::Blob(b) => b.len(),
                            _ => 0,
                        })
                        .sum();
                    let mut bytes = Vec::with_capacity(total);
                    let mut offsets = Vec::with_capacity(count + 1);
                    offsets.push(0);
                    for row in &rows {
                        match &row[index] {
                            Value::Text(s) => bytes.extend_from_slice(s.as_bytes()),
                            Value::Blob(b) => bytes.extend_from_slice(b),
                            _ => {}
                        }
                        offsets.push(bytes.len());
                    }
                    if column_kind == 4 {
                        ColumnData::Text { bytes, offsets }
                    } else {
                        ColumnData::Blob { bytes, offsets }
                    }
                }
                _ => ColumnData::Mixed(rows.iter().map(|r| r[index].clone()).collect()),
            };
            columns.push(Column { data, nulls });
        }
        Ok(Self {
            columns,
            ordinals,
            selection: (0..count as u16).collect(),
            bytes,
            _reservation: reservation,
        })
    }
    pub fn len(&self) -> usize {
        self.selection.len()
    }
    pub fn is_empty(&self) -> bool {
        self.selection.is_empty()
    }
    pub fn columns(&self) -> &[Column] {
        &self.columns
    }
    pub fn selection(&self) -> &[u16] {
        &self.selection
    }
    pub fn ordinals(&self) -> &[u64] {
        &self.ordinals
    }
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    /// Consumer materialization is outside the execution budget.
    pub fn row(&self, index: usize) -> Row {
        let physical = self.selection[index] as usize;
        self.columns.iter().map(|c| c.value(physical)).collect()
    }
    pub fn ordinal(&self, index: usize) -> u64 {
        self.ordinals[self.selection[index] as usize]
    }
    pub fn to_rows(&self) -> Vec<Row> {
        (0..self.len()).map(|i| self.row(i)).collect()
    }
    /// In-place selection retains column buffers and their reservation.
    pub fn filter_scalar(
        mut self,
        mut predicate: impl FnMut(&Row) -> Result<bool>,
        budget: &Budget,
    ) -> Result<Self> {
        let mut kept = 0;
        for i in 0..self.len() {
            let _scratch = budget.reserve(self.bytes)?;
            let row = self.row(i);
            if predicate(&row)? {
                self.selection[kept] = self.selection[i];
                kept += 1;
            }
        }
        self.selection.truncate(kept);
        Ok(self)
    }
    /// Retain selected physical rows in their existing order without allocating.
    /// The callback only receives validated indices already in this batch.
    pub fn retain_selected(&mut self, mut keep: impl FnMut(usize) -> bool) {
        self.selection.retain(|&physical| keep(physical as usize));
    }
    pub fn limit(mut self, offset: usize, count: usize) -> Self {
        let start = offset.min(self.selection.len());
        let end = start.saturating_add(count).min(self.selection.len());
        self.selection.copy_within(start..end, 0);
        self.selection.truncate(end - start);
        self
    }
    /// A projection with statically bounded output size. General allocating
    /// expression callbacks deliberately do not bypass the budget contract.
    pub fn project(&self, offsets: &[usize], budget: &Budget, max_bytes: usize) -> Result<Self> {
        if offsets.iter().any(|&offset| offset >= self.columns.len()) {
            return Err(Error::new("projection column out of range"));
        }
        let _scratch = budget.reserve(self.bytes.saturating_mul(offsets.len().max(1)))?;
        let rows = (0..self.len())
            .map(|i| {
                let p = self.selection[i] as usize;
                offsets.iter().map(|&c| self.columns[c].value(p)).collect()
            })
            .collect();
        Self::from_rows(
            rows,
            (0..self.len()).map(|i| self.ordinal(i)).collect(),
            budget,
            max_bytes,
        )
    }
}
