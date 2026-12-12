//! Bounded byte-page I/O for storage snapshots. The catalog remains in memory;
//! this pager provides random-access reads and a bounded LRU of disk pages.
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};

use crate::{Error, Result};

pub(crate) const PAGE_SIZE: usize = 4096;

pub(crate) struct Pager {
    file: File,
    length: u64,
    capacity: usize,
    clock: u64,
    cache: BTreeMap<u64, (u64, Vec<u8>)>,
}

impl Pager {
    pub(crate) fn new(file: File, max_bytes: u64, capacity: usize) -> Result<Self> {
        let metadata = file.metadata()?;
        if !metadata.is_file() {
            return Err(Error::new("database must be a regular file"));
        }
        if metadata.len() > max_bytes {
            return Err(Error::new("storage input exceeds byte limit"));
        }
        Ok(Self {
            file,
            length: metadata.len(),
            capacity: capacity.max(1),
            clock: 0,
            cache: BTreeMap::new(),
        })
    }

    pub(crate) fn page(&mut self, number: u64) -> Result<&[u8]> {
        let offset = number
            .checked_mul(PAGE_SIZE as u64)
            .filter(|offset| *offset < self.length)
            .ok_or_else(|| Error::new("page outside database file"))?;
        self.clock = self.clock.wrapping_add(1);
        if !self.cache.contains_key(&number) {
            if self.cache.len() == self.capacity {
                let victim = self
                    .cache
                    .iter()
                    .min_by_key(|(_, (clock, _))| clock)
                    .map(|(&number, _)| number)
                    .expect("nonempty page cache");
                self.cache.remove(&victim);
            }
            let count = (self.length - offset).min(PAGE_SIZE as u64) as usize;
            let mut bytes = vec![0; count];
            self.file.seek(SeekFrom::Start(offset))?;
            self.file.read_exact(&mut bytes)?;
            self.cache.insert(number, (self.clock, bytes));
        }
        let (stamp, bytes) = self.cache.get_mut(&number).expect("loaded page");
        *stamp = self.clock;
        Ok(bytes)
    }

    pub(crate) fn read_all(mut self) -> Result<Vec<u8>> {
        let length = usize::try_from(self.length)
            .map_err(|_| Error::new("database exceeds addressable memory"))?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(length)
            .map_err(|_| Error::new("unable to allocate storage input"))?;
        for page in 0..self.length.div_ceil(PAGE_SIZE as u64) {
            bytes.extend_from_slice(self.page(page)?);
        }
        if self.file.metadata()?.len() != self.length {
            return Err(Error::new("database changed while reading"));
        }
        Ok(bytes)
    }
}

pub(crate) fn write_pages(writer: &mut impl Write, bytes: &[u8]) -> std::io::Result<()> {
    for page in bytes.chunks(PAGE_SIZE) {
        writer.write_all(page)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn fixture(data: &[u8]) -> (std::path::PathBuf, File) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "rusql_pager_{}_{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::write(&path, data).unwrap();
        let file = File::open(&path).unwrap();
        (path, file)
    }

    #[test]
    fn random_pages_round_trip_with_bounded_cache_and_short_last_page() {
        let data: Vec<u8> = (0..(PAGE_SIZE * 3 + 17)).map(|n| (n % 251) as u8).collect();
        let (path, file) = fixture(&data);
        let mut pager = Pager::new(file, data.len() as u64, 2).unwrap();
        assert_eq!(pager.page(3).unwrap(), &data[PAGE_SIZE * 3..]);
        assert_eq!(pager.page(0).unwrap(), &data[..PAGE_SIZE]);
        assert_eq!(pager.page(2).unwrap(), &data[PAGE_SIZE * 2..PAGE_SIZE * 3]);
        assert_eq!(pager.cache.len(), 2);
        assert!(pager.page(u64::MAX).is_err());
        assert!(pager.page(4).is_err());
        assert_eq!(pager.read_all().unwrap(), data);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn oversized_and_truncated_inputs_are_errors_and_empty_input_is_valid_io() {
        let (path, file) = fixture(&[7; PAGE_SIZE + 1]);
        assert!(Pager::new(file, PAGE_SIZE as u64, 1).is_err());
        let pager = Pager::new(File::open(&path).unwrap(), u64::MAX, 1).unwrap();
        std::fs::write(&path, []).unwrap();
        assert!(pager.read_all().is_err());
        assert!(Pager::new(File::open(&path).unwrap(), 0, 1)
            .unwrap()
            .read_all()
            .unwrap()
            .is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn page_writer_handles_short_writes_and_propagates_write_zero() {
        struct Short(Vec<u8>, bool);
        impl Write for Short {
            fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
                if self.1 {
                    return Ok(0);
                }
                let count = data.len().min(3);
                self.0.extend_from_slice(&data[..count]);
                Ok(count)
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let mut writer = Short(Vec::new(), false);
        let bytes = vec![42; PAGE_SIZE * 2 + 9];
        write_pages(&mut writer, &bytes).unwrap();
        assert_eq!(writer.0, bytes);
        writer.1 = true;
        assert!(write_pages(&mut writer, &[1]).is_err());
    }
}
