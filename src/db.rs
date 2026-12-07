//! Database facade: transactions, autocommit and persistence.

use std::path::{Path, PathBuf};

use crate::ast::Statement;
use crate::catalog::Catalog;
use crate::error::{Error, Result};
use crate::exec::{self, QueryResult};
use crate::parser;

pub struct Database {
    catalog: Catalog,
    path: Option<PathBuf>,
    tx: Option<Catalog>,
    tx_dirty: bool,
}

impl Default for Database {
    fn default() -> Self {
        Database::new()
    }
}

impl Database {
    /// In-memory database.
    pub fn new() -> Self {
        Database {
            catalog: Catalog::default(),
            path: None,
            tx: None,
            tx_dirty: false,
        }
    }

    /// Open (or create) a database file.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let p = path.as_ref().to_path_buf();
        let catalog = if p.exists() {
            Catalog::load_from(&p)?
        } else {
            Catalog::default()
        };
        Ok(Database {
            catalog,
            path: Some(p),
            tx: None,
            tx_dirty: false,
        })
    }

    pub fn in_transaction(&self) -> bool {
        self.tx.is_some()
    }

    /// Persist the committed catalog to the current file (if any).
    pub fn save(&self) -> Result<()> {
        if let Some(p) = &self.path {
            self.catalog.save_to(p)?;
        }
        Ok(())
    }

    /// Save to a new path and make it the current database file.
    pub fn save_as(&mut self, path: impl AsRef<Path>) -> Result<()> {
        let p = path.as_ref().to_path_buf();
        self.catalog.save_to(&p)?;
        self.path = Some(p);
        Ok(())
    }

    /// Parse and run one or more semicolon-separated statements.
    pub fn execute_sql(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        let statements = parser::parse_statements(sql)?;
        let mut out = Vec::with_capacity(statements.len());
        for s in statements {
            out.push(self.execute(s)?);
        }
        Ok(out)
    }

    /// Execute a batch atomically, saving once. Transaction-control statements
    /// are rejected. Within an existing transaction this acts as a savepoint:
    /// failure restores the state from before the batch.
    pub fn execute_atomic(&mut self, sql: &str) -> Result<Vec<QueryResult>> {
        let statements = parser::parse_statements(sql)?;
        if statements.iter().any(|s| {
            matches!(
                s,
                Statement::Begin | Statement::Commit | Statement::Rollback
            )
        }) {
            return Err(Error::new(
                "transaction control is not allowed in an atomic batch",
            ));
        }
        let writes = statements
            .iter()
            .any(|s| !matches!(s, Statement::Select(_)));
        if !writes {
            return statements
                .into_iter()
                .map(|s| exec::execute_stmt(self.current_mut(), s))
                .collect();
        }
        let mut staged = self.current().clone();
        let mut results = Vec::with_capacity(statements.len());
        for statement in statements {
            results.push(exec::execute_stmt(&mut staged, statement)?);
        }
        if self.tx.is_some() {
            self.tx = Some(staged);
            self.tx_dirty = true;
        } else {
            if let Some(path) = &self.path {
                staged.save_to(path)?;
            }
            self.catalog = staged;
        }
        Ok(results)
    }

    fn current(&self) -> &Catalog {
        self.tx.as_ref().unwrap_or(&self.catalog)
    }

    fn current_mut(&mut self) -> &mut Catalog {
        match &mut self.tx {
            Some(t) => t,
            None => &mut self.catalog,
        }
    }

    pub fn begin(&mut self) -> Result<()> {
        if self.tx.is_some() {
            return Err(Error::new("a transaction is already in progress"));
        }
        self.tx = Some(self.catalog.clone());
        self.tx_dirty = false;
        Ok(())
    }

    /// Commit only after persistence succeeds. A failed write leaves the
    /// transaction active so the caller can retry or roll it back.
    pub fn commit(&mut self) -> Result<()> {
        let tx = self
            .tx
            .as_ref()
            .ok_or_else(|| Error::new("no transaction in progress"))?;
        if self.tx_dirty {
            if let Some(p) = &self.path {
                tx.save_to(p)?;
            }
        }
        self.catalog = self.tx.take().expect("transaction checked above");
        self.tx_dirty = false;
        Ok(())
    }

    pub fn rollback(&mut self) -> Result<()> {
        if self.tx.take().is_none() {
            return Err(Error::new("no transaction in progress"));
        }
        self.tx_dirty = false;
        Ok(())
    }

    pub fn execute(&mut self, stmt: Statement) -> Result<QueryResult> {
        match stmt {
            Statement::Begin => {
                self.begin()?;
                Ok(QueryResult::command("BEGIN"))
            }
            Statement::Commit => {
                self.commit()?;
                Ok(QueryResult::command("COMMIT"))
            }
            Statement::Rollback => {
                self.rollback()?;
                Ok(QueryResult::command("ROLLBACK"))
            }
            other => {
                let writes = !matches!(other, Statement::Select(_));
                // Stage file-backed autocommit writes. If execution or saving
                // fails, the committed in-memory catalog stays unchanged.
                if writes && self.tx.is_none() {
                    if let Some(path) = &self.path {
                        let mut staged = self.catalog.clone();
                        let result = exec::execute_stmt(&mut staged, other)?;
                        staged.save_to(path)?;
                        self.catalog = staged;
                        return Ok(result);
                    }
                }
                let result = exec::execute_stmt(self.current_mut(), other)?;
                if writes && self.tx.is_some() {
                    self.tx_dirty = true;
                }
                Ok(result)
            }
        }
    }

    pub fn table_names(&self) -> Vec<String> {
        self.current().tables.keys().cloned().collect()
    }

    pub fn schema_text(&self) -> String {
        let mut s = String::new();
        for t in self.current().tables.values() {
            s.push_str(&format!("CREATE TABLE {} (\n", quote_ident(&t.name)));
            for (i, c) in t.columns.iter().enumerate() {
                s.push_str(&format!(
                    "  {} {}",
                    quote_ident(&c.name),
                    c.data_type.name()
                ));
                if c.primary_key {
                    s.push_str(" PRIMARY KEY");
                }
                if c.not_null && !c.primary_key {
                    s.push_str(" NOT NULL");
                }
                if c.unique {
                    s.push_str(" UNIQUE");
                }
                if let Some(value) = &c.default {
                    s.push_str(" DEFAULT ");
                    s.push_str(&sql_literal(value));
                }
                if i + 1 < t.columns.len() {
                    s.push(',');
                }
                s.push('\n');
            }
            s.push_str(");\n");
            // CREATE TABLE regenerates canonical constraint indexes. A valid
            // catalog may instead use custom backing indexes, so reproduce its
            // exact definitions and remove any regenerated extras.
            let automatic: std::collections::BTreeMap<_, _> = t
                .columns
                .iter()
                .filter(|c| c.unique || c.primary_key)
                .map(|c| (format!("{}_{}_uniq", t.name, c.name), c.name.clone()))
                .collect();
            let conflicts: Vec<_> = automatic
                .iter()
                .filter(|(name, column)| {
                    t.indexes.get(*name).is_some_and(|idx| {
                        !idx.unique
                            || idx.columns.len() != 1
                            || !idx.columns[0].eq_ignore_ascii_case(column)
                    })
                })
                .collect();
            let mut temporary = Vec::new();
            for (_, column) in &conflicts {
                let mut suffix = temporary.len();
                let name = loop {
                    let candidate = format!("__rusql_schema_{suffix}");
                    if !t.indexes.contains_key(&candidate)
                        && !automatic.contains_key(&candidate)
                        && !temporary.contains(&candidate)
                    {
                        break candidate;
                    }
                    suffix += 1;
                };
                s.push_str(&format!(
                    "CREATE UNIQUE INDEX {} ON {} ({});\n",
                    quote_ident(&name),
                    quote_ident(&t.name),
                    quote_ident(column)
                ));
                temporary.push(name);
            }
            for (name, _) in &conflicts {
                s.push_str(&format!(
                    "DROP INDEX {} ON {};\n",
                    quote_ident(name),
                    quote_ident(&t.name)
                ));
            }
            for index in t.indexes.values() {
                s.push_str(&format!(
                    "CREATE {}INDEX IF NOT EXISTS {} ON {} ({});\n",
                    if index.unique { "UNIQUE " } else { "" },
                    quote_ident(&index.name),
                    quote_ident(&t.name),
                    index
                        .columns
                        .iter()
                        .map(|c| quote_ident(c))
                        .collect::<Vec<_>>()
                        .join(", ")
                ));
            }
            for name in automatic
                .keys()
                .filter(|name| !t.indexes.contains_key(*name))
                .chain(temporary.iter())
            {
                s.push_str(&format!(
                    "DROP INDEX {} ON {};\n",
                    quote_ident(name),
                    quote_ident(&t.name)
                ));
            }
        }
        s
    }
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn sql_literal(value: &crate::value::Value) -> String {
    use crate::value::Value;
    match value {
        Value::Text(text) => format!("'{}'", text.replace('\'', "''")),
        Value::Real(real) if real.is_finite() && real.fract() == 0.0 => format!("{real:.1}"),
        Value::Real(real) if !real.is_finite() => format!("'{real}'"),
        _ => value.to_display(),
    }
}
