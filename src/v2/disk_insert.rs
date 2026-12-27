//! Combine successive single-row statements on a private transaction root.
//! Every SQL check happens before adding a row. Materialize at each visibility
//! boundary, so snapshots never share mutable state with a later statement.
use super::versions;
use super::*;

/// The plan is local to a run of inserts. A schema change, savepoint, or
/// other statement first takes a snapshot and invalidates it, even when a
/// capacity flush has already emptied the batch.
#[derive(Default)]
pub(super) struct InsertBuffer {
    batch: PageBatch,
    plan: Option<InsertPlan>,
}

struct InsertPlan {
    name: String,
    columns: Vec<String>,
    positions: Vec<usize>,
    tid: TableId,
    rowid: Option<usize>,
    auto: Option<usize>,
    auto_base: i64,
    indexes: Vec<super::super::plan::IndexInfo>,
    unique: Vec<crate::conflict::UniqueKey>,
    key_indexes: Vec<usize>,
}

impl Transaction {
    pub(super) fn flush_inserts(&self) -> Result<()> {
        let mut buffer = self
            .inserts
            .lock()
            .map_err(|_| Error::new(ErrorKind::NotCommitted, "insert buffer poisoned"))?;
        buffer.plan = None;
        buffer.batch.flush_shared(&self.rows)?;
        Ok(())
    }

    pub(super) fn stage_insert(
        &mut self,
        s: &Statement,
        b: &Bindings<'_>,
        options: &Options,
    ) -> Result<Option<i64>> {
        let Statement::Insert {
            table,
            columns,
            rows,
            or_conflict: None,
            on_conflict: None,
            returning,
        } = s
        else {
            return Ok(None);
        };
        let [exprs] = rows.as_slice() else {
            return Ok(None);
        };
        let catalog = &self.state.catalog;
        if self.recheck
            || !returning.is_empty()
            || table.contains('.')
            || !isolated_writes(catalog)
            || !exprs
                .iter()
                .all(|e| matches!(e, Expr::Parameter(_) | Expr::Literal(_)))
        {
            return Ok(None);
        }
        let enforce = b.foreign_keys() && !b.defer_constraints();
        // Do not assume a catalog loaded from another connection (or one
        // that disabled enforcement) has no prior violations.
        if enforce && !self.references_checked && definitions_have_foreign_keys(catalog) {
            return Ok(None);
        }
        let name = table.to_ascii_lowercase();
        let Some(definition) = catalog.tables.get(&name) else {
            return Ok(None);
        };
        let Some(versioning) = self.versioning()? else {
            return Ok(None);
        };
        let mut buffer = self
            .inserts
            .lock()
            .map_err(|_| Error::new(ErrorKind::NotCommitted, "insert buffer poisoned"))?;
        let InsertBuffer { batch, plan } = &mut *buffer;
        batch.ensure_valid()?;
        if plan
            .as_ref()
            .is_none_or(|p| p.name != name || p.columns != *columns)
        {
            if self.rows.get(&layout_marker())?.as_deref() != Some(INDEX_LAYOUT) {
                return Ok(None);
            }
            let unique = crate::conflict::unique_keys_in(catalog, definition, false)?;
            let tid = table_id(&self.state, &name)?;
            let auto = definition.columns.iter().position(|c| c.autoincrement);
            // The current index supplies the initial maximum. Later inserts
            // in this buffer advance it without repeating the tree seek.
            let auto_base = if auto.is_some() {
                autoincrement_base(self, definition, tid)?
            } else {
                0
            };
            *plan = Some(InsertPlan {
                positions: insert_positions(definition, columns)?,
                tid,
                rowid: definition.integer_primary_key(),
                auto,
                auto_base,
                indexes: super::super::plan::index_definitions(catalog, definition),
                key_indexes: conflict_index_numbers(catalog, definition, &unique)?,
                unique,
                columns: columns.clone(),
                name,
            });
        }
        let plan = plan.as_mut().expect("plan initialized");
        let mut auto_base = plan.auto_base;
        let mut row = insert_values(definition, &plan.positions, exprs, b)?;
        assign_autoincrement(&mut row, plan.auto, auto_base)?;
        crate::conflict::check_row_in(catalog, definition, &row, b, false)?;
        if !plan.unique.is_empty() {
            // Use the ordinary full-value comparison for partial, collated
            // and digested keys, including a match still in the insert buffer.
            let matches = disk_conflicts(
                self,
                definition,
                plan.tid,
                &plan.unique,
                &plan.key_indexes,
                &row,
                None,
                Some(batch),
                b,
            )?;
            if let Some((i, _, _)) = matches.first() {
                return Err(crate::conflict::unique_error(&plan.unique[*i]).into());
            }
        }
        if enforce {
            for check in crate::constraints::foreign::references(catalog, definition, false, true)?
            {
                let present = check.staged(&row, definition, |parent, index, key| {
                    if !exact_components(key) {
                        return Ok(None);
                    }
                    b.step(1)?;
                    let prefix = index_prefix(table_id(&self.state, parent)?, index, key);
                    if batch.contains_prefix(&prefix) {
                        return Ok(Some(true));
                    }
                    let mut end = prefix.clone();
                    end.extend([number(u64::MAX), Value::Null]);
                    for item in self.rows.scan_transient(Some(prefix), Some(end)) {
                        let (_stored, value) = item.map_err(sql_error)?;
                        if versions::index_live(&value, true, versioning.seq)? {
                            return Ok(Some(true));
                        }
                    }
                    Ok(Some(false))
                })?;
                match present {
                    None => return Ok(None),
                    Some(false) => {
                        return Err(sql_error(format!(
                            "foreign key constraint failed on table '{table}'"
                        ))
                        .into())
                    }
                    Some(true) => {}
                }
            }
        }
        let next_row = self
            .ids
            .allocate_row()
            .ok_or_else(|| sql_error("identity space exhausted"))?;
        let rid = RowId(next_row);
        let next_row = self.state.next_row.max(next_row);
        let rowid = match plan.rowid.and_then(|i| row.get(i)) {
            Some(Value::Integer(n)) => *n,
            _ => rid.0 as i64,
        };
        let encoded = encode_row(&row, options.pager_options.max_value_bytes)?;
        // No statement savepoint on this path. Evaluate every expression and
        // check separator sizes before staging even the first entry. Only an
        // I/O failure (which fences the transaction) can then interrupt a row.
        let mut entries = Vec::with_capacity(plan.indexes.len());
        for (i, index) in plan.indexes.iter().enumerate() {
            if let Some(parts) = crate::index::key_for_parts(
                definition,
                &index.keys,
                index.where_clause.as_ref(),
                &row,
            )? {
                let (key, digested) = index_key(plan.tid, i, rid, &parts);
                if !crate::storage::pager::key_fits(&key) {
                    return Err(sql_error("index key does not fit a page").into());
                }
                let value = versions::write_record(
                    &mut self.rows,
                    &key,
                    Some(versions::EMPTY),
                    versioning,
                )?
                .ok_or_else(|| sql_error("disk index version disappeared"))?;
                entries.push((key, value));
                if digested {
                    entries.push((index_flag_key(plan.tid, i), vec![1]));
                }
            }
        }
        b.step(0)?;
        let key = row_key(plan.tid, rid);
        let value =
            versions::write_record(&mut self.rows, &key, Some(encoded.as_slice()), versioning)?
                .ok_or_else(|| sql_error("disk row version disappeared"))?;
        batch.put(&mut self.rows, key, value)?;
        for (key, value) in entries {
            batch.put(&mut self.rows, key, value)?;
        }
        let auto = plan.auto;
        commit_autoincrement(&row, auto, &mut auto_base);
        plan.auto_base = auto_base;
        drop(buffer);
        self.state.next_row = next_row;
        self.references_checked &= enforce;
        if auto.is_some() {
            store_autoincrement(self, table, auto_base);
        }
        if !self.state.catalog.stats.is_empty() {
            self.state.catalog.invalidate_stats_for_dml(table);
            super::super::write_batch::sync_stats(&self.state.catalog, &mut self.state.metadata);
        }
        Ok(Some(rowid))
    }
}

pub(super) fn insert_positions(table: &Table, columns: &[String]) -> crate::Result<Vec<usize>> {
    if columns.is_empty() {
        return Ok((0..table.columns.len()).collect());
    }
    let positions = resolve_columns(&table.columns, columns)?;
    if positions
        .iter()
        .enumerate()
        .any(|(i, p)| positions[..i].contains(p))
    {
        return Err(sql_error("duplicate INSERT target column"));
    }
    Ok(positions)
}

pub(super) fn insert_values(
    table: &Table,
    positions: &[usize],
    exprs: &[Expr],
    b: &Bindings<'_>,
) -> crate::Result<Row> {
    b.step(1)?;
    if exprs.len() != positions.len() {
        return Err(sql_error("INSERT column/value count mismatch"));
    }
    let mut row = table
        .columns
        .iter()
        .map(|c| c.default.clone().unwrap_or(Value::Null))
        .collect::<Row>();
    let scope = crate::eval::Scope::default();
    for (&i, e) in positions.iter().zip(exprs) {
        crate::validate::expression(e, &scope, false, b)?;
        row[i] = eval_expr_bound(e, &scope, None, b)?.coerce_to(table.columns[i].data_type)?;
    }
    Ok(row)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn staged_indexes_rebind_after_ddl_and_do_not_retain_partial_edits() {
        let scratch = TemporaryStore::new().unwrap();
        let mut db = Database::open(&scratch.0).unwrap();
        db.execute_batch("CREATE TABLE t(k INT PRIMARY KEY,s TEXT, ok INT, CHECK(ok >= 0)); BEGIN")
            .unwrap();
        let stmt = db.prepare("INSERT INTO t VALUES(?1,?2,?3)").unwrap();
        let add = |db: &mut Database, id, text: &str, ok| {
            db.execute_prepared(
                &stmt,
                &[
                    Value::Integer(id),
                    Value::Text(text.into()),
                    Value::Integer(ok),
                ],
            )
        };
        let name = "LONGvalue".repeat(40);
        add(&mut db, 1, &name, 1).unwrap();
        db.execute_sql("CREATE UNIQUE INDEX filtered ON t(lower(s)) WHERE ok>0")
            .unwrap();
        assert!(add(&mut db, 2, &name.to_lowercase(), 1).is_err());
        add(&mut db, 2, &name, 0).unwrap();
        assert!(add(&mut db, 3, "check failed", -1).is_err());
        add(&mut db, 3, "valid", 1).unwrap();
        db.execute_sql("CREATE INDEX derived ON t(json_extract(s,'$.k')) WHERE ok=2")
            .unwrap();
        assert!(add(&mut db, 4, "malformed", 2).is_err());
        add(&mut db, 4, r#"{"k":42}"#, 2).unwrap();
        db.execute_sql("DROP INDEX filtered").unwrap();
        add(&mut db, 5, &name, 1).unwrap();
        db.commit().unwrap();
        let rows = db
            .query("SELECT k FROM t WHERE ok=2 AND json_extract(s,'$.k')=42")
            .unwrap()
            .collect::<crate::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(rows, vec![vec![Value::Integer(4)]]);
        assert_eq!(
            db.query("PRAGMA integrity_check")
                .unwrap()
                .next()
                .unwrap()
                .unwrap(),
            vec![Value::Text("ok".into())]
        );
    }

    #[test]
    fn oversized_secondary_key_fails_before_any_part_of_a_row_is_staged() {
        let scratch = TemporaryStore::new().unwrap();
        let mut db = Database::open(&scratch.0).unwrap();
        let names = (0..64).map(|i| format!("s{i}")).collect::<Vec<_>>();
        let columns = names
            .iter()
            .map(|name| format!("{name} TEXT"))
            .collect::<Vec<_>>()
            .join(",");
        db.execute_batch(&format!("CREATE TABLE t(k INTEGER PRIMARY KEY,{columns}); CREATE INDEX wide ON t({}); BEGIN; INSERT INTO t(k) VALUES(1)",names.join(","))).unwrap();
        let values = vec!["'1234567890123456789012345678901'"; 64].join(",");
        let err = db
            .execute_sql(&format!("INSERT INTO t VALUES(2,{values})"))
            .unwrap_err();
        assert!(err.to_string().contains("index key does not fit"), "{err}");
        db.execute_batch("INSERT INTO t(k) VALUES(2); COMMIT")
            .unwrap();
        assert_eq!(db.query("SELECT k FROM t").unwrap().count(), 2);
        assert_eq!(
            db.query("PRAGMA integrity_check")
                .unwrap()
                .next()
                .unwrap()
                .unwrap(),
            vec![Value::Text("ok".into())]
        );
    }

    #[test]
    fn implicit_pager_failure_releases_writer_for_bulk_and_sql() {
        for bulk in [true, false] {
            let scratch = TemporaryStore::new().unwrap();
            let mut db = Database::open(&scratch.0).unwrap();
            db.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY)")
                .unwrap();
            let mut peer = db.connect().unwrap();
            db.shared
                .lock()
                .unwrap()
                .store
                .set_page_observer(Some(Arc::new(|barrier| {
                    if barrier == crate::storage::pager::PagerBarrier::BeforePageWrite {
                        Err(std::io::Error::other("implicit page write failure"))
                    } else {
                        Ok(())
                    }
                })))
                .unwrap();
            let result = if bulk {
                db.bulk_insert("t", &[], [Ok(vec![Value::Integer(1)])])
                    .map(|_| ())
            } else {
                db.execute_batch("INSERT INTO t VALUES(1)")
            };
            assert!(result.is_err());
            assert!(!db.in_transaction(), "bulk={bulk}");
            assert_eq!(db.query("SELECT id FROM t").unwrap().count(), 0);
            assert!(db.shared.lock().unwrap().writers.is_empty());
            // I/O failures fence the store for all connections until reopen.
            // A leaked write lease would return Busy before reaching the fence.
            assert_eq!(peer.begin().unwrap_err().kind, ErrorKind::OutcomeUnknown);
            drop((db, peer));
            let mut reopened = Database::open(&scratch.0).unwrap();
            assert_eq!(reopened.query("SELECT id FROM t").unwrap().count(), 0);
            reopened.execute_batch("INSERT INTO t VALUES(2)").unwrap();
            assert_eq!(reopened.query("SELECT id FROM t").unwrap().count(), 1);
        }
    }

    #[test]
    fn failed_flush_fences_all_further_reads_and_writes_until_rollback() {
        let scratch = TemporaryStore::new().unwrap();
        let mut db = Database::open(&scratch.0).unwrap();
        db.execute_batch("CREATE TABLE t(id INTEGER PRIMARY KEY); BEGIN; INSERT INTO t VALUES(1)")
            .unwrap();
        db.shared
            .lock()
            .unwrap()
            .store
            .set_page_observer(Some(Arc::new(|barrier| {
                if barrier == crate::storage::pager::PagerBarrier::BeforePageWrite {
                    Err(std::io::Error::other("injected failure"))
                } else {
                    Ok(())
                }
            })))
            .unwrap();
        assert!(db.snapshot().is_err());
        assert!(
            db.snapshot().is_err(),
            "a failed flush must not expose a stale private root"
        );
        assert!(db.execute_batch("INSERT INTO t VALUES(2)").is_err());
        assert!(db.commit().is_err());
        db.rollback().unwrap();
        drop(db);
        let db = Database::open(&scratch.0).unwrap();
        assert_eq!(db.query("SELECT id FROM t").unwrap().count(), 0);
    }
}
