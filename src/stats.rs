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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TableStats {
    pub rows: u64,
    pub indexes: BTreeMap<String, IndexStats>,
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

impl TableStats {
    pub(crate) fn encode(&self) -> String {
        let mut out = format!("v1\t{}\n", self.rows);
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
        if header.len() != 2 || header[0] != "v1" {
            return Err(Error::new("invalid table statistics header"));
        }
        let rows: u64 = header[1]
            .parse()
            .map_err(|_| Error::new("invalid table statistics row count"))?;
        let mut indexes = BTreeMap::new();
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
            if parts.len() < 4 || parts[0] != "IDX" || (parts.len() - 3) % 2 != 0 {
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
            for pair in parts[3..].chunks_exact(2) {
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
        Ok(Self { rows, indexes })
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
    let mut out = TableStats {
        rows,
        indexes: BTreeMap::new(),
    };
    for index in crate::v2::plan::index_definitions(catalog, table) {
        if index.keys.is_empty() {
            continue;
        }
        let key = index_key(index.name.as_deref(), &index.columns);
        let mut entries = 0u64;
        let mut present = vec![0u64; index.keys.len()];
        let mut distinct: Vec<BTreeSet<Vec<Value>>> = (0..index.keys.len())
            .map(|_| BTreeSet::new())
            .collect();
        for row in &table.rows {
            bindings.step(1)?;
            let Some(values) = crate::index::key_for_parts(
                table,
                &index.keys,
                index.where_clause.as_ref(),
                row,
            )?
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
