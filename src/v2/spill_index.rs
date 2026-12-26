//! Bounded random access to immutable scratch rows and their fixed-width
//! positions. Window evaluation builds one index at a time per partition.
use super::*;
use std::cell::RefCell;

// Reposition relative to the logical cursor so nearby reads can reuse the
// buffered bytes. The file handle must close before its last lease on Windows.
struct Reader {
    reader: BufReader<File>,
    position: u64,
    _lease: Arc<Lease>,
}
impl Reader {
    fn open(lease: Arc<Lease>) -> Result<Self> {
        Ok(Self {
            reader: BufReader::new(File::open(&lease.file)?),
            position: 0,
            _lease: lease,
        })
    }
    fn seek(&mut self, position: u64) -> Result<()> {
        if self.position != position {
            let delta = i64::try_from(i128::from(position) - i128::from(self.position))
                .map_err(|_| Error::new("spill offset overflow"))?;
            self.reader.seek_relative(delta)?;
            self.position = position;
        }
        Ok(())
    }
}

pub(crate) struct Lookup<'a> {
    rows: &'a buffered::Relation,
    file: Option<RefCell<Reader>>,
}
impl<'a> Lookup<'a> {
    pub(crate) fn new(rows: &'a buffered::Relation) -> Result<Self> {
        let file = match rows {
            buffered::Relation::Memory(_) => None,
            buffered::Relation::File(file) => Some(RefCell::new(Reader::open(file.lease.clone())?)),
        };
        Ok(Self { rows, file })
    }
    /// Capture the next record's byte offset, or its in-memory slot.
    pub(crate) fn address(&self, iter: &buffered::RowIter) -> u64 {
        match (self.rows, iter) {
            (buffered::Relation::Memory(_), buffered::RowIter::Memory(_, index)) => *index as u64,
            (buffered::Relation::File(file), buffered::RowIter::File(cursor)) => {
                file.bytes - cursor.bytes_left
            }
            _ => unreachable!("iterator must belong to the indexed relation"),
        }
    }
    pub(crate) fn get(&self, address: u64) -> Result<Row> {
        match self.rows {
            buffered::Relation::Memory(rows) => {
                check_cancel(&rows.token)?;
                usize::try_from(address)
                    .ok()
                    .and_then(|i| rows.rows.get(i))
                    .cloned()
                    .ok_or_else(|| Error::new("invalid memory row address"))
            }
            buffered::Relation::File(file) => {
                check_cancel(&file.token)?;
                if address < MAGIC.len() as u64 || address >= file.bytes {
                    return Err(Error::new("invalid spill offset"));
                }
                let mut cursor = self.file.as_ref().unwrap().borrow_mut();
                cursor.seek(address)?;
                let mut left = file.bytes - address;
                let row = read_record(&mut cursor.reader, file.config.max_row_bytes, &mut left)?;
                cursor.position = file.bytes - left;
                Ok(row)
            }
        }
    }
}

// A fixed record has a byte offset or peer boundary, an original ordinal
// and a checksum. Avoid temporary files for ordinary small partitions.
const RECORD: usize = 20;
const INLINE_ENTRIES: usize = 1024;
#[derive(Default)]
pub(crate) struct IndexBuilder {
    small: Vec<(u64, u64)>,
    file: Option<(BufWriter<File>, Arc<Lease>)>,
    len: usize,
}
impl IndexBuilder {
    pub(crate) fn len(&self) -> usize {
        self.len
    }
    pub(crate) fn push(&mut self, a: u64, b: u64) -> Result<()> {
        if self.small.len() == INLINE_ENTRIES {
            let (lease, file) = temporary()?;
            let mut writer = BufWriter::new(file);
            for pair in std::mem::take(&mut self.small) {
                lease.charge(RECORD as u64)?;
                Self::write(&mut writer, pair)?;
            }
            self.file = Some((writer, lease));
        }
        if let Some((writer, lease)) = &mut self.file {
            lease.charge(RECORD as u64)?;
            Self::write(writer, (a, b))?;
        } else {
            self.small.push((a, b));
        }
        self.len = self
            .len
            .checked_add(1)
            .ok_or_else(|| Error::new("spill index count overflow"))?;
        Ok(())
    }
    fn write(writer: &mut BufWriter<File>, pair: (u64, u64)) -> Result<()> {
        let mut bytes = [0u8; RECORD];
        bytes[..8].copy_from_slice(&pair.0.to_le_bytes());
        bytes[8..16].copy_from_slice(&pair.1.to_le_bytes());
        let crc = checksum(&bytes[..16]);
        bytes[16..].copy_from_slice(&crc.to_le_bytes());
        writer.write_all(&bytes)?;
        Ok(())
    }
    pub(crate) fn finish(self) -> Result<Index> {
        let file = if let Some((mut writer, lease)) = self.file {
            writer.flush()?;
            drop(writer);
            Some(RefCell::new(Reader::open(lease)?))
        } else {
            None
        };
        Ok(Index {
            small: self.small,
            len: self.len,
            file,
        })
    }
}
pub(crate) struct Index {
    small: Vec<(u64, u64)>,
    file: Option<RefCell<Reader>>,
    len: usize,
}
impl Index {
    pub(crate) fn len(&self) -> usize {
        self.len
    }
    pub(crate) fn get(&self, position: usize) -> Result<(u64, u64)> {
        if position >= self.len {
            return Err(Error::new("invalid spill index position"));
        }
        let Some(file) = &self.file else {
            return Ok(self.small[position]);
        };
        let offset = (position as u64)
            .checked_mul(RECORD as u64)
            .ok_or_else(|| Error::new("spill index offset overflow"))?;
        let mut cursor = file.borrow_mut();
        cursor.seek(offset)?;
        let mut bytes = [0u8; RECORD];
        cursor.reader.read_exact(&mut bytes)?;
        cursor.position = offset + RECORD as u64;
        if checksum(&bytes[..16]) != u32::from_le_bytes(bytes[16..].try_into().unwrap()) {
            return Err(Error::new("spill index checksum mismatch"));
        }
        Ok((
            u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn scratch_index_seeks_in_both_directions_and_rejects_corruption() {
        for n in [0, 1, INLINE_ENTRIES, INLINE_ENTRIES + 1, 10241] {
            let mut index = IndexBuilder::default();
            for i in 0..n {
                index.push(i as u64 * 73, !(i as u64)).unwrap();
            }
            let index = index.finish().unwrap();
            assert!(index.get(n).is_err());
            for i in (0..n).rev().chain((0..n).step_by(97)) {
                assert_eq!(index.get(i).unwrap(), (i as u64 * 73, !(i as u64)));
            }
            if let Some(file) = &index.file {
                let path = file.borrow()._lease.file.clone();
                {
                    let mut writer = OpenOptions::new().write(true).open(&path).unwrap();
                    writer.write_all(&[69]).unwrap();
                }
                // Invalidate the read buffer before checking the damaged slot.
                let lease = file.borrow()._lease.clone();
                *file.borrow_mut() = Reader::open(lease).unwrap();
                assert!(index.get(0).unwrap_err().message.contains("checksum"));
                drop(index);
                assert!(!path.exists());
            }
        }
    }
}
