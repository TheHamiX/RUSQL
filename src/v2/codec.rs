//! Versioned logical redo encoding. Lengths are checked against remaining input
//! before allocation; WAL framing/checksums are supplied by storage::wal.
use super::{
    write_batch::{Identity, State, TableSchema},
    ColumnId, Error, ErrorKind, Result, RowId, TableId, WriteBatch,
};
use crate::{catalog::Catalog, Row, Value};

struct Encoder {
    bytes: Vec<u8>,
    max: usize,
}
impl Encoder {
    fn raw(&mut self, bytes: &[u8]) -> Result<()> {
        if bytes.len() > self.max.saturating_sub(self.bytes.len()) {
            return Err(Error::new(
                ErrorKind::ResourceLimit,
                "WAL payload byte limit exceeded",
            ));
        }
        self.bytes.extend_from_slice(bytes);
        Ok(())
    }
    fn number(&mut self, n: u64) -> Result<()> {
        self.raw(&n.to_le_bytes())
    }
    fn byte(&mut self, n: u8) -> Result<()> {
        self.raw(&[n])
    }
    fn blob(&mut self, bytes: &[u8]) -> Result<()> {
        self.number(bytes.len() as u64)?;
        self.raw(bytes)
    }
    fn value(&mut self, value: &Value) -> Result<()> {
        match value {
            Value::Null => self.byte(0),
            Value::Integer(n) => {
                self.byte(1)?;
                self.raw(&n.to_le_bytes())
            }
            Value::Real(n) => {
                self.byte(2)?;
                self.raw(&n.to_bits().to_le_bytes())
            }
            Value::Text(s) => {
                self.byte(3)?;
                self.blob(s.as_bytes())
            }
            Value::Blob(b) => {
                self.byte(4)?;
                self.blob(b)
            }
            Value::Boolean(b) => {
                self.byte(5)?;
                self.byte(u8::from(*b))
            }
        }
    }
}
struct Decoder<'a> {
    bytes: &'a [u8],
}
impl<'a> Decoder<'a> {
    fn raw(&mut self, n: usize) -> Result<&'a [u8]> {
        if n > self.bytes.len() {
            return Err(corrupt("truncated logical record"));
        }
        let (head, tail) = self.bytes.split_at(n);
        self.bytes = tail;
        Ok(head)
    }
    fn number(&mut self) -> Result<u64> {
        Ok(u64::from_le_bytes(
            self.raw(8)?.try_into().expect("eight bytes"),
        ))
    }
    fn count(&mut self) -> Result<usize> {
        let count = usize::try_from(self.number()?).map_err(|_| corrupt("length out of range"))?;
        // Every sequence element below occupies at least one encoded byte.
        if count > self.bytes.len() {
            return Err(corrupt("length exceeds logical record"));
        }
        Ok(count)
    }
    fn byte(&mut self) -> Result<u8> {
        Ok(self.raw(1)?[0])
    }
    fn blob(&mut self) -> Result<&'a [u8]> {
        let n = self.count()?;
        self.raw(n)
    }
    fn string(&mut self) -> Result<String> {
        String::from_utf8(self.blob()?.to_vec()).map_err(|_| corrupt("invalid UTF-8"))
    }
    fn value(&mut self) -> Result<Value> {
        match self.byte()? {
            0 => Ok(Value::Null),
            1 => Ok(Value::Integer(i64::from_le_bytes(
                self.raw(8)?.try_into().expect("eight bytes"),
            ))),
            2 => Ok(Value::Real(f64::from_bits(self.number()?))),
            3 => Ok(Value::Text(self.string()?)),
            4 => Ok(Value::Blob(self.blob()?.to_vec())),
            5 => match self.byte()? {
                0 => Ok(Value::Boolean(false)),
                1 => Ok(Value::Boolean(true)),
                _ => Err(corrupt("invalid boolean")),
            },
            _ => Err(corrupt("unknown value type")),
        }
    }
}
fn corrupt(message: &str) -> Error {
    Error::new(ErrorKind::Corruption, message)
}

pub(crate) fn encode(batch: &WriteBatch, max: usize) -> Result<Vec<u8>> {
    let mut out = Encoder {
        bytes: Vec::new(),
        max,
    };
    out.raw(b"R2B1")?;
    for n in [
        batch.schema_version,
        batch.next_table,
        batch.next_column,
        batch.next_row,
    ] {
        out.number(n)?;
    }
    match &batch.schema {
        None => out.byte(0)?,
        Some(schemas) => {
            out.byte(1)?;
            out.number(schemas.len() as u64)?;
            for schema in schemas {
                out.number(schema.identity.id.0)?;
                out.number(schema.identity.columns.len() as u64)?;
                for id in &schema.identity.columns {
                    out.number(id.0)?;
                }
                // The legacy schema codec preserves quoted names, defaults,
                // declared types and index definitions. No data rows go here.
                let mut cat = Catalog::default();
                cat.tables
                    .insert(schema.table.name.clone(), schema.table.clone());
                out.blob(cat.to_storage_string().as_bytes())?;
            }
        }
    }
    out.number(batch.deletes.len() as u64)?;
    for (table, row) in &batch.deletes {
        out.number(table.0)?;
        out.number(row.0)?;
    }
    out.number(batch.puts.len() as u64)?;
    for (table, row, values) in &batch.puts {
        out.number(table.0)?;
        out.number(row.0)?;
        out.number(values.len() as u64)?;
        for value in values {
            out.value(value)?;
        }
    }
    out.number(batch.metadata.len() as u64)?;
    for (key, value) in &batch.metadata {
        out.blob(key.as_bytes())?;
        match value {
            Some(value) => {
                out.byte(1)?;
                out.blob(value)?;
            }
            None => out.byte(0)?,
        }
    }
    Ok(out.bytes)
}
pub(crate) fn decode(bytes: &[u8]) -> Result<WriteBatch> {
    let mut input = Decoder { bytes };
    if input.raw(4)? != b"R2B1" {
        return Err(corrupt("unsupported logical record version"));
    }
    let mut batch = WriteBatch {
        schema_version: input.number()?,
        next_table: input.number()?,
        next_column: input.number()?,
        next_row: input.number()?,
        ..WriteBatch::default()
    };
    batch.schema = match input.byte()? {
        0 => None,
        1 => {
            let n = input.count()?;
            let mut schemas = Vec::new();
            for _ in 0..n {
                let id = TableId(input.number()?);
                let n = input.count()?;
                let mut columns = Vec::new();
                for _ in 0..n {
                    columns.push(ColumnId(input.number()?));
                }
                let text = input.string()?;
                let cat = Catalog::from_storage_string(&text)
                    .map_err(|e| Error::new(ErrorKind::Corruption, e.message))?;
                if cat.tables.len() != 1 {
                    return Err(corrupt("schema record needs one table"));
                }
                let table = cat.tables.into_values().next().expect("one table");
                if !table.rows.is_empty() {
                    return Err(corrupt("data in schema record"));
                }
                schemas.push(TableSchema {
                    table,
                    identity: Identity {
                        id,
                        columns,
                        rows: Vec::new(),
                    },
                });
            }
            Some(schemas)
        }
        _ => return Err(corrupt("invalid schema flag")),
    };
    let n = input.count()?;
    for _ in 0..n {
        batch
            .deletes
            .push((TableId(input.number()?), RowId(input.number()?)));
    }
    let n = input.count()?;
    for _ in 0..n {
        let table = TableId(input.number()?);
        let row = RowId(input.number()?);
        let n = input.count()?;
        let mut values: Row = Vec::new();
        for _ in 0..n {
            values.push(input.value()?);
        }
        batch.puts.push((table, row, values));
    }
    let n = input.count()?;
    for _ in 0..n {
        let key = input.string()?;
        let value = match input.byte()? {
            0 => None,
            1 => Some(input.blob()?.to_vec()),
            _ => return Err(corrupt("invalid metadata flag")),
        };
        batch.metadata.push((key, value));
    }
    if !input.bytes.is_empty() {
        return Err(corrupt("trailing logical record bytes"));
    }
    Ok(batch)
}
pub(crate) fn checkpoint(state: &State, last_tx: u64, max: usize) -> Result<Vec<u8>> {
    let batch = WriteBatch::between(&State::default(), state);
    let mut batch = batch;
    batch.schema = Some(state.schemas());
    let data = encode(&batch, max.saturating_sub(20))?;
    let mut out = Encoder {
        bytes: Vec::new(),
        max,
    };
    out.raw(b"R2S1")?;
    out.number(state.commit_seq)?;
    out.number(last_tx)?;
    out.raw(&data)?;
    Ok(out.bytes)
}
pub(crate) fn recover_checkpoint(bytes: &[u8]) -> Result<(State, u64)> {
    let mut input = Decoder { bytes };
    if input.raw(4)? != b"R2S1" {
        return Err(corrupt("unsupported snapshot version"));
    }
    let seq = input.number()?;
    let tx = input.number()?;
    let mut state = State::default();
    state.apply(decode(input.bytes)?)?;
    state.commit_seq = seq;
    Ok((state, tx))
}
