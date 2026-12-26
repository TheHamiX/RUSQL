//! Persisted table/index statistics for ANALYZE and the cost planner.
//!
//! Statistics are derived only from catalog rows and are invalidated on DDL and
//! DML rather than trusted after data changes. Prefix cardinalities are stored
//! per index key prefix so the planner can estimate equality selectivity
//! without loading table rows. Encoding is versioned, single-field text for
//! catalog storage and metadata keys.

use crate::catalog::{Catalog, Table};
use crate::error::{Error, Result};
use crate::params::Bindings;
use crate::Value;
use std::collections::{BTreeMap, BTreeSet};

/// Bounded deterministic sample kept for every indexed plain column. The
/// sketch is small enough for catalog storage while preserving duplicate
/// frequencies, range order and join overlap estimates.
pub(crate) const SAMPLE_SIZE: usize = 128;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableStats {
    pub rows: u64,
    pub indexes: BTreeMap<String, IndexStats>,
    pub columns: BTreeMap<String, ColumnStats>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexStats {
    pub entries: u64,
    pub prefixes: Vec<PrefixStats>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct PrefixStats {
    /// Indexed rows whose leading prefix has no NULL component.
    pub present: u64,
    /// Distinct normalized key prefixes among those rows.
    pub distinct: u64,
}

/// Bounded sampled sketch for one indexed column. `sample` is sorted by SQL
/// value order and keeps duplicates, so equality, range and join selectivity
/// can be estimated from the same allocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ColumnStats {
    /// Non-NULL rows observed for this column.
    pub present: u64,
    /// Estimated distinct non-NULL values (exact when every row is sampled).
    pub distinct: u64,
    pub sample: Vec<Value>,
}

impl ColumnStats {
    pub(crate) fn sample_count(&self, value: &Value) -> usize {
        self.sample.iter().filter(|sample| *sample == value).count()
    }

    /// Estimated matching rows for one normalized equality value.
    pub(crate) fn equality_rows(&self, value: &Value) -> Option<f64> {
        if self.present == 0 {
            return Some(0.0);
        }
        if self.sample.is_empty() {
            return None;
        }
        let count = self.sample_count(value);
        if count > 0 {
            return Some(self.present as f64 * count as f64 / self.sample.len() as f64);
        }
        if self.distinct > 0 {
            Some(self.present as f64 / self.distinct as f64)
        } else {
            Some(0.0)
        }
    }

    /// Estimated matching rows for a disjunction of normalized values.
    pub(crate) fn in_rows(&self, values: &[Value]) -> Option<f64> {
        if self.present == 0 {
            return Some(0.0);
        }
        if self.sample.is_empty() {
            return None;
        }
        if values.is_empty() {
            return Some(0.0);
        }
        let mut sample_matches = 0usize;
        for entry in &self.sample {
            if values.binary_search(entry).is_ok() {
                sample_matches += 1;
            }
        }
        if sample_matches > 0 {
            return Some(self.present as f64 * sample_matches as f64 / self.sample.len() as f64);
        }
        if self.distinct > 0 {
            let wanted = values.len() as f64;
            let fraction = (wanted / (self.distinct as f64).max(wanted)).min(1.0);
            Some(self.present as f64 * fraction)
        } else {
            Some(0.0)
        }
    }

    fn in_range(
        value: &Value,
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
    ) -> bool {
        if let Some((bound, inclusive)) = lower {
            let order = value.cmp(bound);
            if order.is_lt() || (order.is_eq() && !inclusive) {
                return false;
            }
        }
        if let Some((bound, inclusive)) = upper {
            let order = value.cmp(bound);
            if order.is_gt() || (order.is_eq() && !inclusive) {
                return false;
            }
        }
        true
    }

    /// Estimated matching rows inside normalized bounds.
    pub(crate) fn range_rows(
        &self,
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
    ) -> Option<f64> {
        if self.present == 0 {
            return Some(0.0);
        }
        if self.sample.is_empty() {
            return None;
        }
        let matches = self
            .sample
            .iter()
            .filter(|value| Self::in_range(*value, lower, upper))
            .count();
        Some(self.present as f64 * matches as f64 / self.sample.len() as f64)
    }

    /// Fraction of non-NULL rows inside normalized bounds, used after an
    /// equality prefix narrows the candidate rows.
    pub(crate) fn range_fraction(
        &self,
        lower: Option<(&Value, bool)>,
        upper: Option<(&Value, bool)>,
    ) -> Option<f64> {
        if self.sample.is_empty() {
            return None;
        }
        let matches = self
            .sample
            .iter()
            .filter(|value| Self::in_range(*value, lower, upper))
            .count();
        Some(matches as f64 / self.sample.len() as f64)
    }

    /// Probability that a random pair of non-NULL rows has equal values,
    /// computed by matching the sorted sampled frequency lists.
    pub(crate) fn equality_overlap(&self, other: &ColumnStats) -> Option<f64> {
        if self.sample.is_empty() || other.sample.is_empty() {
            return None;
        }
        let (mut left, mut right) = (0usize, 0usize);
        let mut equal_pairs = 0u128;
        while left < self.sample.len() && right < other.sample.len() {
            match self.sample[left].cmp(&other.sample[right]) {
                std::cmp::Ordering::Less => left += 1,
                std::cmp::Ordering::Greater => right += 1,
                std::cmp::Ordering::Equal => {
                    let value = &self.sample[left];
                    let mut left_run = 1usize;
                    while left + left_run < self.sample.len()
                        && &self.sample[left + left_run] == value
                    {
                        left_run += 1;
                    }
                    let mut right_run = 1usize;
                    while right + right_run < other.sample.len()
                        && &other.sample[right + right_run] == value
                    {
                        right_run += 1;
                    }
                    equal_pairs =
                        equal_pairs.saturating_add((left_run as u128) * (right_run as u128));
                    left += left_run;
                    right += right_run;
                }
            }
        }
        Some(equal_pairs as f64 / (self.sample.len() as f64 * other.sample.len() as f64))
    }
}

fn sample_distinct(sample: &[Value]) -> u64 {
    if sample.is_empty() {
        return 0;
    }
    let mut distinct = 1u64;
    for pair in sample.windows(2) {
        if pair[0] != pair[1] {
            distinct += 1;
        }
    }
    distinct
}

/// Deterministic bounded bottom-k sketch used while ANALYZE scans rows.
#[derive(Debug, Clone)]
pub(crate) struct ColumnSketch {
    present: u64,
    entries: Vec<(u64, Value)>,
}

fn splitmix64(mut value: u64) -> u64 {
    value = value.wrapping_add(0x9e37_79b9_7f4a_7c15);
    value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

impl ColumnSketch {
    pub(crate) fn new() -> Self {
        Self {
            present: 0,
            entries: Vec::new(),
        }
    }

    pub(crate) fn add(&mut self, value: Value) {
        if value.is_null() {
            return;
        }
        self.present = self.present.saturating_add(1);
        let rank = splitmix64(self.present ^ 0x6a09_e667_f3bc_c909);
        if self.entries.len() < SAMPLE_SIZE {
            self.entries.push((rank, value));
            return;
        }
        let mut worst = 0usize;
        for index in 1..self.entries.len() {
            if self.entries[index].0 > self.entries[worst].0 {
                worst = index;
            }
        }
        if rank < self.entries[worst].0 {
            self.entries[worst] = (rank, value);
        }
    }

    pub(crate) fn finish(mut self) -> ColumnStats {
        self.entries.sort_by(|left, right| left.1.cmp(&right.1));
        let sample: Vec<Value> = self.entries.into_iter().map(|(_, value)| value).collect();
        let sample_len = sample.len();
        let distinct_sample = sample_distinct(&sample);
        let distinct = if self.present <= sample_len as u64 {
            distinct_sample
        } else if sample_len == 0 {
            0
        } else {
            let scaled =
                (distinct_sample as u128).saturating_mul(self.present as u128) / sample_len as u128;
            u64::try_from(scaled).unwrap_or(u64::MAX).min(self.present)
        };
        ColumnStats {
            present: self.present,
            distinct,
            sample,
        }
    }
}

impl TableStats {
    pub(crate) fn encode(&self) -> String {
        let version = if self.columns.is_empty() { "v1" } else { "v2" };
        let mut out = format!("{version}\t{}\n", self.rows);
        for (name, column) in &self.columns {
            out.push_str("COL\t");
            out.push_str(&Value::Text(name.clone()).encode());
            out.push('\t');
            out.push_str(&column.present.to_string());
            out.push('\t');
            out.push_str(&column.distinct.to_string());
            for value in &column.sample {
                out.push('\t');
                out.push_str(&value.encode());
            }
            out.push('\n');
        }
        for (key, index) in &self.indexes {
            out.push_str("IDX\t");
            out.push_str(&Value::Text(key.clone()).encode());
            out.push('\t');
            out.push_str(&index.entries.to_string());
            for prefix in &index.prefixes {
                out.push('\t');
                out.push_str(&prefix.present.to_string());
                out.push('\t');
                out.push_str(&prefix.distinct.to_string());
            }
            out.push('\n');
        }
        out.push_str("END\n");
        out
    }

    pub(crate) fn decode(text: &str) -> Result<Self> {
        let mut lines = text.lines();
        let first = lines
            .next()
            .ok_or_else(|| Error::new("empty table statistics"))?;
        let header: Vec<&str> = first.split('\t').collect();
        if header.len() != 2 || !matches!(header[0], "v1" | "v2") {
            return Err(Error::new("invalid table statistics header"));
        }
        let version = header[0];
        let rows: u64 = header[1]
            .parse()
            .map_err(|_| Error::new("invalid table statistics row count"))?;
        let mut indexes = BTreeMap::new();
        let mut columns = BTreeMap::new();
        let mut ended = false;
        while let Some(line) = lines.next() {
            if line == "END" {
                ended = true;
                if lines.next().is_some() {
                    return Err(Error::new("trailing table statistics records"));
                }
                break;
            }
            let parts: Vec<&str> = line.split('\t').collect();
            if version == "v2" && parts.first() == Some(&"COL") {
                if parts.len() < 4 {
                    return Err(Error::new("invalid column statistics record"));
                }
                let name = match Value::decode(parts[1])? {
                    Value::Text(name) if !name.is_empty() => name.to_ascii_lowercase(),
                    _ => return Err(Error::new("invalid statistics column name")),
                };
                let present: u64 = parts[2]
                    .parse()
                    .map_err(|_| Error::new("invalid column statistics present count"))?;
                let distinct: u64 = parts[3]
                    .parse()
                    .map_err(|_| Error::new("invalid column statistics distinct count"))?;
                if present > rows
                    || distinct > present
                    || parts.len() - 4 > SAMPLE_SIZE
                    || parts.len() - 4 > present as usize
                {
                    return Err(Error::new("inconsistent column statistics counts"));
                }
                let mut sample = Vec::with_capacity(parts.len() - 4);
                for encoded in &parts[4..] {
                    let value = Value::decode(encoded)?;
                    if value.is_null() {
                        return Err(Error::new("null value in column statistics sample"));
                    }
                    if sample.last().is_some_and(|last: &Value| last > &value) {
                        return Err(Error::new("unordered column statistics sample"));
                    }
                    sample.push(value);
                }
                let distinct_sample = sample_distinct(&sample);
                if distinct_sample > distinct {
                    return Err(Error::new(
                        "column statistics sample exceeds distinct count",
                    ));
                }
                if columns
                    .insert(
                        name,
                        ColumnStats {
                            present,
                            distinct,
                            sample,
                        },
                    )
                    .is_some()
                {
                    return Err(Error::new("duplicate column statistics"));
                }
                continue;
            }
            if parts.len() < 4 || parts[0] != "IDX" || !(parts.len() - 3).is_multiple_of(2) {
                return Err(Error::new("invalid index statistics record"));
            }
            let key = match Value::decode(parts[1])? {
                Value::Text(key) if !key.is_empty() => key,
                _ => return Err(Error::new("invalid statistics index name")),
            };
            let entries: u64 = parts[2]
                .parse()
                .map_err(|_| Error::new("invalid index statistics entry count"))?;
            let mut prefixes = Vec::with_capacity((parts.len() - 3) / 2);
            for pair in parts[3..].as_chunks::<2>().0 {
                let present: u64 = pair[0]
                    .parse()
                    .map_err(|_| Error::new("invalid statistics prefix present count"))?;
                let distinct: u64 = pair[1]
                    .parse()
                    .map_err(|_| Error::new("invalid statistics prefix distinct count"))?;
                if present > entries
                    || distinct > present
                    || prefixes
                        .last()
                        .is_some_and(|last: &PrefixStats| present > last.present)
                {
                    return Err(Error::new("inconsistent index statistics prefix counts"));
                }
                prefixes.push(PrefixStats { present, distinct });
            }
            if indexes
                .insert(key, IndexStats { entries, prefixes })
                .is_some()
            {
                return Err(Error::new("duplicate index statistics"));
            }
        }
        if !ended {
            return Err(Error::new("unterminated table statistics"));
        }
        Ok(Self {
            rows,
            indexes,
            columns,
        })
    }
}

/// Stable stats key for a named index or a constraint-backed automatic index.
pub(crate) fn index_key(name: Option<&str>, columns: &[String]) -> String {
    match name {
        Some(name) => format!("index:{}", name.to_ascii_lowercase()),
        None => {
            let mut out = String::from("constraint:");
            for (position, column) in columns.iter().enumerate() {
                if position > 0 {
                    out.push('\u{1f}');
                }
                out.push_str(&column.to_ascii_lowercase());
            }
            out
        }
    }
}

/// Persisted table row count, or `None` when no fresh statistics exist.
pub(crate) fn table_rows(stats: Option<&TableStats>) -> Option<f64> {
    stats.map(|stats| stats.rows as f64)
}

/// Estimated rows for an equality probe on a leading index prefix, derived
/// from that prefix's persisted cardinality when available.
pub(crate) fn prefix_estimate(
    stats: Option<&TableStats>,
    index_key: &str,
    prefix: usize,
) -> Option<f64> {
    if prefix == 0 {
        return table_rows(stats);
    }
    let entry = stats?
        .indexes
        .get(index_key)?
        .prefixes
        .get(prefix.checked_sub(1)?)?;
    if entry.distinct == 0 {
        Some(0.0)
    } else {
        Some(entry.present as f64 / entry.distinct as f64)
    }
}

/// Persisted sampled sketch for one indexed plain column.
pub(crate) fn column_stats<'a>(
    stats: Option<&'a TableStats>,
    column: &str,
) -> Option<&'a ColumnStats> {
    stats?.columns.get(&column.to_ascii_lowercase())
}

/// Estimated fraction of row pairs from two tables that satisfy an equality
/// join between the named columns. Uses the sampled frequency sketches and
/// non-NULL fractions when fresh statistics are available.
pub(crate) fn join_selectivity(
    left: Option<&TableStats>,
    left_column: &str,
    right: Option<&TableStats>,
    right_column: &str,
) -> Option<f64> {
    let left_stats = left?;
    let right_stats = right?;
    if left_stats.rows == 0 || right_stats.rows == 0 {
        return Some(0.0);
    }
    let left_col = left_stats.columns.get(&left_column.to_ascii_lowercase())?;
    let right_col = right_stats
        .columns
        .get(&right_column.to_ascii_lowercase())?;
    if left_col.present == 0 || right_col.present == 0 {
        return Some(0.0);
    }
    let overlap = left_col.equality_overlap(right_col)?;
    let left_nonnull = left_col.present as f64 / left_stats.rows as f64;
    let right_nonnull = right_col.present as f64 / right_stats.rows as f64;
    Some((overlap * left_nonnull * right_nonnull).clamp(0.0, 1.0))
}

/// Resolve the main tables targeted by `ANALYZE` or `ANALYZE <table>`.
pub(crate) fn analyze_targets(catalog: &Catalog, table: Option<&str>) -> Result<Vec<String>> {
    match table {
        None => Ok(catalog.tables.keys().cloned().collect()),
        Some(name) => {
            let lower = name.to_ascii_lowercase();
            if let Some((schema, table)) = lower.split_once('.') {
                if schema == "temp" {
                    return Err(Error::new(format!(
                        "ANALYZE does not support temporary tables: {name}"
                    )));
                }
                if schema != "main" {
                    return Err(Error::new(format!(
                        "ANALYZE does not support attached tables: {name}"
                    )));
                }
                if catalog.tables.contains_key(table) {
                    return Ok(vec![table.to_string()]);
                }
                return Err(Error::new(format!("no such table: {name}")));
            }
            if catalog.tables.contains_key(&lower) {
                return Ok(vec![lower]);
            }
            if catalog.temp.tables.contains_key(&lower) {
                return Err(Error::new(format!(
                    "ANALYZE does not support temporary tables: {name}"
                )));
            }
            Err(Error::new(format!("no such table: {name}")))
        }
    }
}

/// Compute and store fresh statistics for one table or every main table.
/// Existing statistics for unaffected tables are retained only when fresh.
pub(crate) fn analyze_catalog(
    catalog: &mut Catalog,
    table: Option<&str>,
    bindings: &Bindings<'_>,
) -> Result<()> {
    let targets = analyze_targets(catalog, table)?;
    let mut computed = Vec::with_capacity(targets.len());
    for key in targets {
        let definition = catalog
            .tables
            .get(&key)
            .ok_or_else(|| Error::new(format!("no such table: {key}")))?;
        computed.push((key, table_stats(catalog, definition, bindings)?));
    }
    let known: BTreeSet<String> = catalog.tables.keys().cloned().collect();
    catalog.stats.retain(|key, _| known.contains(key));
    for (key, stats) in computed {
        catalog.stats.insert(key, stats);
    }
    Ok(())
}

fn table_stats(catalog: &Catalog, table: &Table, bindings: &Bindings<'_>) -> Result<TableStats> {
    let rows =
        u64::try_from(table.rows.len()).map_err(|_| Error::new("table row count overflow"))?;
    let definitions = crate::v2::plan::index_definitions(catalog, table);
    let mut specs: Vec<(String, usize, crate::ast::Collation)> = Vec::new();
    for index in &definitions {
        for key in &index.keys {
            if let crate::ast::Expr::Column { name, .. } = &key.expr {
                let lower = name.to_ascii_lowercase();
                if let Some(position) = table.column_index(name) {
                    if !specs.iter().any(|(existing, _, _)| *existing == lower) {
                        specs.push((lower, position, key.collation));
                    }
                }
            }
        }
    }
    let mut sketches: BTreeMap<String, ColumnSketch> = specs
        .iter()
        .map(|(name, _, _)| (name.clone(), ColumnSketch::new()))
        .collect();
    if !specs.is_empty() {
        for row in &table.rows {
            bindings.step(1)?;
            for (name, position, collation) in &specs {
                if let Some(value) = row.get(*position).filter(|value| !value.is_null()) {
                    sketches
                        .get_mut(name.as_str())
                        .expect("column sketch initialized")
                        .add(collation.normalize(value.clone()));
                }
            }
        }
    }
    let mut columns = BTreeMap::new();
    for (name, sketch) in sketches {
        columns.insert(name, sketch.finish());
    }
    let mut out = TableStats {
        rows,
        indexes: BTreeMap::new(),
        columns,
    };
    for index in definitions {
        if index.keys.is_empty() {
            continue;
        }
        let key = index_key(index.name.as_deref(), &index.columns);
        let mut entries = 0u64;
        let mut present = vec![0u64; index.keys.len()];
        let mut distinct: Vec<BTreeSet<Vec<Value>>> =
            (0..index.keys.len()).map(|_| BTreeSet::new()).collect();
        for row in &table.rows {
            bindings.step(1)?;
            let Some(values) =
                crate::index::key_for_parts(table, &index.keys, index.where_clause.as_ref(), row)?
            else {
                continue;
            };
            entries = entries
                .checked_add(1)
                .ok_or_else(|| Error::new("index statistics overflow"))?;
            for prefix in 1..=index.keys.len() {
                if values[..prefix].iter().any(Value::is_null) {
                    continue;
                }
                present[prefix - 1] = present[prefix - 1]
                    .checked_add(1)
                    .ok_or_else(|| Error::new("index statistics overflow"))?;
                distinct[prefix - 1].insert(values[..prefix].to_vec());
            }
        }
        let prefixes = present
            .into_iter()
            .zip(distinct)
            .map(|(present, distinct)| PrefixStats {
                present,
                distinct: u64::try_from(distinct.len()).unwrap_or(u64::MAX),
            })
            .collect();
        out.indexes.insert(key, IndexStats { entries, prefixes });
    }
    Ok(out)
}
