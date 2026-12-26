//! Read-only consistency checks against one immutable, authoritative root.
//! Free pages, previous generations and temporary migration keys may coexist
//! with live data. They are not part of the current SQL index inventory.
use super::versions;
use super::*;
use std::collections::BTreeMap;

impl Snapshot {
    pub(super) fn verify_storage(&self, b: &Bindings<'_>, quick: bool) -> crate::Result<()> {
        let state = &self.state;
        let catalog = &state.catalog;
        let marker = self.pages.get(&layout_marker()).map_err(sql_error)?;
        if !matches!(marker.as_deref(), None | Some(b"2" | b"3" | INDEX_LAYOUT)) {
            return Err(sql_error("unknown disk index layout marker"));
        }
        if !quick && marker.as_deref() != Some(INDEX_LAYOUT) && json_dependent_schema(catalog) {
            return Err(sql_error(
                "legacy JSON expressions require a disk index upgrade on the first write",
            ));
        }
        let mut tables = BTreeMap::new();
        for (name, table) in &catalog.tables {
            b.step(1)?;
            table.validate_schema()?;
            let identity = state
                .identities
                .get(name)
                .ok_or_else(|| sql_error("missing table identity"))?;
            let tid = identity.id;
            let indexes = super::super::plan::index_definitions(catalog, table);
            if tid.0 == 0
                || tid.0 > state.next_table
                || identity.columns.len() != table.columns.len()
                || tables.insert(tid, (table, indexes)).is_some()
            {
                return Err(sql_error(format!("invalid table identity for '{name}'")));
            }
        }
        if tables.len() != state.identities.len() {
            return Err(sql_error("orphan table identity"));
        }
        let versioned = self.versioned()?;
        let sequence = self.pages.commit_seq();
        let mut expected = 0u64;
        let mut actual = 0u64;
        let mut previous = None;
        // All live entries are walked, even for an empty schema. The cursor
        // checks page checksums, snapshot frontiers and overflow references.
        for item in self.pages.scan(None, None) {
            b.step(1)?;
            let (stored, bytes) = item.map_err(sql_error)?;
            if previous.as_ref().is_some_and(|p| p >= &stored) {
                return Err(sql_error("invalid key order across disk pages"));
            }
            match stored.as_slice() {
                [Value::Integer(DATA), table_id, row_id] => {
                    let tid = TableId(id(table_id)?);
                    let rid = RowId(id(row_id)?);
                    let (table, indexes) = tables
                        .get(&tid)
                        .ok_or_else(|| sql_error("row references unknown table"))?;
                    if rid.0 == 0 || rid.0 > state.next_row {
                        return Err(sql_error("invalid disk row identity"));
                    }
                    let row = if versioned {
                        versions::validate_record(&bytes, sequence, |payload| {
                            decode_row(payload)?;
                            Ok(())
                        })?;
                        versions::decode_row_value(Some(&bytes), true, sequence)?
                    } else {
                        Some(decode_row(&bytes)?)
                    };
                    let Some(row) = row else {
                        previous = Some(stored);
                        continue;
                    };
                    table.validate_row(&row)?;
                    if !quick {
                        for (ordinal, index) in indexes.iter().enumerate() {
                            b.step(1)?;
                            let Some(values) = crate::index::key_for_parts(
                                table,
                                &index.keys,
                                index.where_clause.as_ref(),
                                &row,
                            )?
                            else {
                                continue;
                            };
                            let (key, digested) = if marker.is_none() {
                                (legacy_index_key(tid, ordinal, rid, &values), false)
                            } else {
                                index_key(tid, ordinal, rid, &values)
                            };
                            let present = match self.pages.get(&key).map_err(sql_error)? {
                                Some(raw) if versioned => {
                                    versions::index_live(&raw, true, sequence)?
                                }
                                Some(_) => true,
                                None => false,
                            };
                            if !present {
                                return Err(sql_error(format!(
                                    "missing index entry on '{}' for row {}",
                                    table.name, rid.0
                                )));
                            }
                            if digested
                                && self
                                    .pages
                                    .get(&index_flag_key(tid, ordinal))
                                    .map_err(sql_error)?
                                    .as_deref()
                                    != Some(&[1])
                            {
                                return Err(sql_error(format!(
                                    "missing index digest marker on '{}'",
                                    table.name
                                )));
                            }
                            expected += 1;
                        }
                    }
                }
                [Value::Integer(DATA), ..] => return Err(sql_error("invalid disk row key")),
                [Value::Integer(INDEX), ..] if !quick => {
                    if versioned {
                        versions::validate_record(&bytes, sequence, |payload| {
                            if !payload.is_empty() {
                                return Err(sql_error("invalid disk index payload"));
                            }
                            Ok(())
                        })
                        .map_err(|e| {
                            sql_error(format!("invalid disk index version: {}", e.message))
                        })?;
                        if versions::index_live(&bytes, true, sequence)? {
                            actual += 1;
                        }
                    } else {
                        if !bytes.is_empty() {
                            return Err(sql_error("invalid disk index payload"));
                        }
                        actual += 1;
                    }
                }
                _ => {}
            }
            previous = Some(stored);
        }
        // Every expected (table,ordinal,normalized key,rowid) was probed.
        // Distinct full keys plus the exact count exclude extra entries too.
        if !quick {
            if actual != expected {
                return Err(sql_error(format!(
                    "disk index count mismatch: expected {expected}, found {actual}"
                )));
            }
            validate(self, b, self.spill, false).map_err(sql_error)?;
        }
        Ok(())
    }
}
