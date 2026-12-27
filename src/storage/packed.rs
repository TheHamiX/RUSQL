//! Binary encoding shared by shadow-tree keys and individual SQL rows.
//! Lengths use canonical unsigned LEB128. Numeric storage types stay distinct.
use super::{StorageError, StorageErrorKind, StorageResult};
use crate::Value;

fn corrupt(message: &str) -> StorageError {
    StorageError::new(StorageErrorKind::Corruption, message)
}

pub(crate) fn number(out: &mut Vec<u8>, mut value: u64) {
    while value >= 128 {
        out.push(value as u8 | 128);
        value >>= 7;
    }
    out.push(value as u8);
}

pub(crate) fn values(out: &mut Vec<u8>, row: &[Value], max: usize) -> StorageResult<()> {
    let limit = || StorageError::new(StorageErrorKind::Limit, "packed record exceeds byte limit");
    number(out, row.len() as u64);
    for value in row {
        match value {
            Value::Null => out.push(0),
            Value::Integer(n) => {
                out.push(1);
                number(out, ((n << 1) ^ (n >> 63)) as u64);
            }
            Value::Real(n) => {
                out.push(2);
                out.extend_from_slice(&n.to_bits().to_le_bytes());
            }
            // Common big-endian disk identifiers remain typed as blobs.
            Value::Blob(b) if b.len() == 8 && b[0] == 0 => {
                out.push(7);
                number(out, u64::from_be_bytes(b.as_slice().try_into().unwrap()));
            }
            Value::Text(_) | Value::Blob(_) => {
                let (tag, bytes) = match value {
                    Value::Text(text) => (3, text.as_bytes()),
                    Value::Blob(b) => (4, b.as_slice()),
                    _ => unreachable!(),
                };
                out.push(tag);
                number(out, bytes.len() as u64);
                if bytes.len() > max.saturating_sub(out.len()) {
                    return Err(limit());
                }
                out.extend_from_slice(bytes);
            }
            Value::Boolean(b) => out.push(5 + u8::from(*b)),
        }
        if out.len() > max {
            return Err(limit());
        }
    }
    if out.len() > max {
        return Err(limit());
    }
    Ok(())
}

pub(crate) struct Reader<'a>(pub(crate) &'a [u8]);
impl<'a> Reader<'a> {
    pub(crate) fn take(&mut self, len: usize) -> StorageResult<&'a [u8]> {
        let (head, tail) = self
            .0
            .split_at_checked(len)
            .ok_or_else(|| corrupt("truncated packed record"))?;
        self.0 = tail;
        Ok(head)
    }
    pub(crate) fn number(&mut self) -> StorageResult<u64> {
        let mut value = 0;
        for shift in (0..64).step_by(7) {
            let byte = self.take(1)?[0];
            if (shift == 63 && byte > 1) || (shift > 0 && byte == 0) {
                return Err(corrupt("invalid packed integer"));
            }
            value |= u64::from(byte & 127) << shift;
            if byte < 128 {
                return Ok(value);
            }
        }
        Err(corrupt("packed integer overflow"))
    }
    fn count(&mut self) -> StorageResult<usize> {
        usize::try_from(self.number()?)
            .ok()
            .filter(|&n| n <= self.0.len())
            .ok_or_else(|| corrupt("invalid packed length"))
    }
    pub(crate) fn values(&mut self) -> StorageResult<Vec<Value>> {
        let mut values = Vec::new();
        self.values_into(&mut values)?;
        Ok(values)
    }
    /// Decode values into an existing row buffer so repeated row decoding can
    /// reuse its allocation instead of allocating a new vector per row.
    pub(crate) fn values_into(&mut self, values: &mut Vec<Value>) -> StorageResult<()> {
        values.clear();
        let count = self.count()?;
        values.reserve(count.min(256));
        for _ in 0..count {
            values.push(match self.take(1)?[0] {
                0 => Value::Null,
                1 => {
                    let n = self.number()?;
                    Value::Integer(((n >> 1) as i64) ^ -((n & 1) as i64))
                }
                2 => Value::Real(f64::from_le_bytes(self.take(8)?.try_into().unwrap())),
                3 => {
                    let n = self.count()?;
                    let text = std::str::from_utf8(self.take(n)?)
                        .map_err(|_| corrupt("invalid packed UTF-8"))?;
                    Value::Text(text.to_owned())
                }
                4 => {
                    let n = self.count()?;
                    Value::Blob(self.take(n)?.to_vec())
                }
                5 => Value::Boolean(false),
                6 => Value::Boolean(true),
                7 => Value::Blob(self.number()?.to_be_bytes().to_vec()),
                _ => return Err(corrupt("unknown packed value tag")),
            });
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_numbers_and_invalid_sequences() {
        for n in [0, 127, 128, 16383, 16384, 1 << 63, u64::MAX] {
            let mut bytes = Vec::new();
            number(&mut bytes, n);
            for i in 0..bytes.len() {
                assert!(Reader(&bytes[..i]).number().is_err());
            }
            assert_eq!(Reader(&bytes).number().unwrap(), n);
        }
        for bytes in [&[128, 0][..], &[255; 10], &[128; 11]] {
            assert!(Reader(bytes).number().is_err());
        }
        for bytes in [&[1, 255][..], &[1, 3, 1, 255], &[1, 4, 128], &[2, 0]] {
            assert!(Reader(bytes).values().is_err());
        }
    }

    #[test]
    fn values_into_reuses_the_row_buffer_capacity() {
        let row = vec![
            Value::Integer(1),
            Value::Text("abc".into()),
            Value::Null,
            Value::Blob(vec![1, 2, 3]),
            Value::Real(1.5),
            Value::Boolean(true),
        ];
        let mut bytes = Vec::new();
        values(&mut bytes, &row, 1024).unwrap();
        let mut buffer = Vec::new();
        Reader(&bytes).values_into(&mut buffer).unwrap();
        assert_eq!(buffer, row);
        let capacity = buffer.capacity();
        Reader(&bytes).values_into(&mut buffer).unwrap();
        assert_eq!(buffer, row);
        assert_eq!(buffer.capacity(), capacity);
    }
}
