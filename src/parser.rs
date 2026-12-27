//! Recursive-descent parser producing `ast::Statement` values.

use crate::ast::*;
use crate::error::{Error, Result};
use crate::lexer::{sym_str, tokenize, Sym, Token};
use crate::value::{DataType, Value};

pub fn parse_statements(sql: &str) -> Result<Vec<Statement>> {
    Ok(parse_with_metadata(sql)?
        .into_iter()
        .map(|(s, _)| s)
        .collect())
}

/// Parse one standalone expression, used for persisted expression indexes.
pub(crate) fn parse_expression(sql: &str) -> Result<Expr> {
    let mut p = Parser::new(sql)?;
    let expr = p.nested(|parser| parser.parse_expr())?;
    if !p.at_end() {
        return Err(Error::new(format!(
            "unexpected {} after expression",
            describe(p.peek())
        )));
    }
    Ok(expr)
}

pub(crate) fn parse_with_metadata(
    sql: &str,
) -> Result<Vec<(Statement, crate::params::ParameterMetadata)>> {
    let mut p = Parser::new(sql)?;
    let mut out = Vec::new();
    loop {
        while p.match_symbol(Sym::Semicolon) {}
        if p.at_end() {
            break;
        }
        let statement = p.parse_statement()?;
        out.push((statement, std::mem::take(&mut p.parameters)));
        if !p.at_end() && !matches!(p.peek(), Token::Symbol(Sym::Semicolon)) {
            return Err(Error::new(format!(
                "expected ';' between statements, found {}",
                describe(p.peek())
            )));
        }
    }
    Ok(out)
}

/// SQLite stores table options and index directions in sqlite_schema.
/// Import translates a single definition into ordinary RUSQL DDL. These
/// physical options do not change how native CREATE statements are parsed.
pub(crate) fn parse_sqlite_definition(sql: &str) -> Result<(Statement, bool)> {
    let mut p = Parser::new(sql)?;
    p.sqlite_schema = true;
    let statement = p.parse_statement()?;
    let mut without_rowid = false;
    if matches!(
        statement,
        Statement::CreateTable { .. } | Statement::CreateConstrainedTable { .. }
    ) {
        let mut strict = false;
        loop {
            if !without_rowid && p.match_word("without") {
                p.expect_word("rowid")?;
                without_rowid = true;
            } else if !strict && p.match_word("strict") {
                strict = true;
            } else if strict || without_rowid {
                return Err(Error::new("invalid SQLite table option"));
            } else {
                break;
            }
            if !p.match_symbol(Sym::Comma) {
                break;
            }
        }
    }
    p.match_symbol(Sym::Semicolon);
    if !p.at_end() {
        return Err(Error::new(format!(
            "unexpected {} after SQLite definition",
            describe(p.peek())
        )));
    }
    Ok((statement, without_rowid))
}

type ParsedSource = (String, Option<Vec<Expr>>, Option<String>);

struct Parser {
    sqlite_schema: bool,
    tokens: Vec<Token>,
    pos: usize,
    nesting: usize,
    derived: Vec<Vec<CommonTableExpr>>,
    parameters: crate::params::ParameterMetadata,
}

impl Parser {
    fn new(sql: &str) -> Result<Self> {
        Ok(Self {
            sqlite_schema: false,
            tokens: tokenize(sql)?,
            pos: 0,
            nesting: 0,
            derived: Vec::new(),
            parameters: Default::default(),
        })
    }

    fn sqlite_key_direction(&mut self) {
        if self.sqlite_schema && !self.match_word("asc") {
            self.match_word("desc");
        }
    }

    fn peek(&self) -> &Token {
        let last = self.tokens.len().saturating_sub(1);
        &self.tokens[self.pos.min(last)]
    }

    fn peek_n(&self, n: usize) -> Option<&Token> {
        self.tokens.get(self.pos + n)
    }

    fn advance(&mut self) -> Token {
        let t = self.peek().clone();
        if !matches!(t, Token::Eof) {
            self.pos += 1;
        }
        t
    }

    fn at_end(&self) -> bool {
        matches!(self.peek(), Token::Eof)
    }

    fn peek_word(&self, kw: &str) -> bool {
        matches!(self.peek(), Token::Word(w) if w.eq_ignore_ascii_case(kw))
    }

    fn match_word(&mut self, kw: &str) -> bool {
        let hit = self.peek_word(kw);
        if hit {
            self.pos += 1;
        }
        hit
    }

    fn expect_word(&mut self, kw: &str) -> Result<()> {
        if self.match_word(kw) {
            Ok(())
        } else {
            Err(Error::new(format!(
                "expected '{kw}', found {}",
                describe(self.peek())
            )))
        }
    }

    fn match_symbol(&mut self, s: Sym) -> bool {
        let hit = matches!(self.peek(), Token::Symbol(x) if *x == s);
        if hit {
            self.pos += 1;
        }
        hit
    }

    fn expect_symbol(&mut self, s: Sym) -> Result<()> {
        if self.match_symbol(s) {
            Ok(())
        } else {
            Err(Error::new(format!(
                "expected '{}', found {}",
                sym_str(s),
                describe(self.peek())
            )))
        }
    }

    fn parse_ident(&mut self) -> Result<String> {
        match self.advance() {
            Token::Word(w) if !is_reserved(&w) => Ok(w.to_ascii_lowercase()),
            Token::QuotedIdent(w) => Ok(w.to_ascii_lowercase()),
            other => Err(Error::new(format!(
                "expected identifier, found {}",
                describe(&other)
            ))),
        }
    }

    fn parse_statement(&mut self) -> Result<Statement> {
        if self.match_word("create") {
            self.parse_create()
        } else if self.match_word("drop") {
            self.parse_drop()
        } else if self.match_word("alter") {
            self.parse_alter()
        } else if self.match_word("insert") {
            self.parse_insert()
        } else if self.match_word("select") {
            self.parse_select_statement()
        } else if self.match_word("with") {
            self.nested(Self::parse_with)
        } else if self.match_word("values") {
            self.nested(Self::parse_values_statement)
        } else if self.match_word("pragma") {
            self.parse_pragma()
        } else if self.match_word("analyze") {
            let table = if self.at_end() || matches!(self.peek(), Token::Symbol(Sym::Semicolon)) {
                None
            } else {
                Some(self.parse_table_name()?)
            };
            Ok(Statement::Analyze { table })
        } else if self.match_word("explain") {
            let query_plan = if self.match_word("query") {
                self.expect_word("plan")?;
                true
            } else {
                false
            };
            if self.at_end() {
                return Err(Error::new("EXPLAIN requires a statement"));
            }
            let statement = self.nested(Self::parse_statement)?;
            if matches!(statement, Statement::Explain { .. }) {
                return Err(Error::new("nested EXPLAIN is not supported"));
            }
            Ok(Statement::Explain {
                query_plan,
                statement: Box::new(statement),
            })
        } else if self.match_word("attach") {
            self.match_word("database");
            let path = match self.advance() {
                Token::Str(path) => path,
                other => {
                    return Err(Error::new(format!(
                        "ATTACH requires a string file name, found {}",
                        describe(&other)
                    )))
                }
            };
            self.expect_word("as")?;
            Ok(Statement::Attach {
                path,
                name: self.parse_ident()?,
            })
        } else if self.match_word("detach") {
            self.match_word("database");
            Ok(Statement::Detach {
                name: self.parse_ident()?,
            })
        } else if self.match_word("update") {
            self.parse_update()
        } else if self.match_word("delete") {
            self.parse_delete()
        } else if self.match_word("begin") {
            self.match_word("transaction");
            Ok(Statement::Begin)
        } else if self.match_word("start") {
            self.expect_word("transaction")?;
            Ok(Statement::Begin)
        } else if self.match_word("commit") || self.match_word("end") {
            self.match_word("transaction");
            Ok(Statement::Commit)
        } else if self.match_word("savepoint") {
            Ok(Statement::Savepoint(self.parse_ident()?))
        } else if self.match_word("release") {
            self.match_word("savepoint");
            Ok(Statement::ReleaseSavepoint(self.parse_ident()?))
        } else if self.match_word("rollback") {
            self.match_word("transaction");
            if self.match_word("to") {
                self.match_word("savepoint");
                Ok(Statement::RollbackTo(self.parse_ident()?))
            } else {
                Ok(Statement::Rollback)
            }
        } else {
            Err(Error::new(format!(
                "unexpected token {}",
                describe(self.peek())
            )))
        }
    }

    fn parse_pragma(&mut self) -> Result<Statement> {
        let name = match self.advance() {
            Token::Word(w) | Token::QuotedIdent(w) => w.to_ascii_lowercase(),
            other => {
                return Err(Error::new(format!(
                    "expected pragma name, found {}",
                    describe(&other)
                )))
            }
        };
        let argument = if self.match_symbol(Sym::LParen) {
            let value = self.parse_pragma_value()?;
            self.expect_symbol(Sym::RParen)?;
            Some(value)
        } else if self.match_symbol(Sym::Eq) {
            Some(self.parse_pragma_value()?)
        } else {
            None
        };
        Ok(Statement::Pragma { name, argument })
    }

    fn parse_pragma_value(&mut self) -> Result<Value> {
        let sign = if self.match_symbol(Sym::Minus) {
            Some(true)
        } else if self.match_symbol(Sym::Plus) {
            Some(false)
        } else {
            None
        };
        if let Some(negative) = sign {
            return match self.advance() {
                Token::Int(n) if negative => Ok(Value::Integer(
                    n.checked_neg()
                        .ok_or_else(|| Error::new("pragma value out of range"))?,
                )),
                Token::Int(n) => Ok(Value::Integer(n)),
                Token::MinIntegerMagnitude if negative => Ok(Value::Integer(i64::MIN)),
                Token::Real(f) => Ok(Value::Real(if negative { -f } else { f })),
                other => Err(Error::new(format!(
                    "expected pragma value, found {}",
                    describe(&other)
                ))),
            };
        }
        match self.advance() {
            Token::Int(n) => Ok(Value::Integer(n)),
            Token::MinIntegerMagnitude => Err(Error::new(
                "integer out of range: 9223372036854775808 (only valid after unary minus)",
            )),
            Token::Real(f) => Ok(Value::Real(f)),
            Token::Str(s) => Ok(Value::Text(s)),
            Token::QuotedIdent(s) => Ok(Value::Text(s)),
            Token::Word(w) => {
                let lower = w.to_ascii_lowercase();
                Ok(match lower.as_str() {
                    "on" | "true" => Value::Boolean(true),
                    "off" | "false" => Value::Boolean(false),
                    "null" => Value::Null,
                    _ => Value::Text(w),
                })
            }
            other => Err(Error::new(format!(
                "expected pragma value, found {}",
                describe(&other)
            ))),
        }
    }

    fn parse_create_trigger(&mut self) -> Result<Statement> {
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_ident()?;
        let timing = if self.match_word("instead") {
            self.expect_word("of")?;
            TriggerTiming::InsteadOf
        } else if self.match_word("after") {
            TriggerTiming::After
        } else {
            self.match_word("before");
            TriggerTiming::Before
        };
        let event = if self.match_word("insert") {
            TriggerEvent::Insert
        } else if self.match_word("delete") {
            TriggerEvent::Delete
        } else if self.match_word("update") {
            let mut columns = Vec::new();
            if self.match_word("of") {
                columns.push(self.parse_ident()?);
                while self.match_symbol(Sym::Comma) {
                    columns.push(self.parse_ident()?);
                }
            }
            TriggerEvent::Update(columns)
        } else {
            return Err(Error::new(format!(
                "expected INSERT, UPDATE or DELETE in trigger, found {}",
                describe(self.peek())
            )));
        };
        self.expect_word("on")?;
        let table = self.parse_table_name()?;
        if self.match_word("for") {
            self.expect_word("each")?;
            self.expect_word("row")?;
        }
        let when = if self.match_word("when") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        self.expect_word("begin")?;
        let mut body = Vec::new();
        loop {
            while self.match_symbol(Sym::Semicolon) {}
            if self.match_word("end") {
                break;
            }
            if self.at_end() {
                return Err(Error::new("expected END to close trigger body"));
            }
            body.push(self.nested(Self::parse_statement)?);
            if !self.match_symbol(Sym::Semicolon) && !self.peek_word("end") {
                return Err(Error::new("expected ';' between trigger statements"));
            }
        }
        if body.is_empty() {
            return Err(Error::new("trigger body needs at least one statement"));
        }
        if body.iter().any(crate::returning::has_returning) {
            return Err(Error::new("RETURNING is not supported in triggers"));
        }
        Ok(Statement::CreateTrigger {
            name,
            if_not_exists,
            timing,
            event,
            table,
            when,
            body,
        })
    }

    fn parse_create(&mut self) -> Result<Statement> {
        let temporary = self.match_word("temp") || self.match_word("temporary");
        if temporary {
            self.expect_word("table")?;
            return self.parse_create_table(true);
        }
        if self.match_word("trigger") {
            return self.parse_create_trigger();
        }
        if self.match_word("view") {
            let if_not_exists = self.parse_if_not_exists()?;
            let name = self.parse_ident()?;
            let mut columns = Vec::new();
            if self.match_symbol(Sym::LParen) {
                columns.push(self.parse_ident()?);
                while self.match_symbol(Sym::Comma) {
                    columns.push(self.parse_ident()?);
                }
                self.expect_symbol(Sym::RParen)?;
                if columns
                    .iter()
                    .enumerate()
                    .any(|(i, c)| columns[..i].iter().any(|o| o.eq_ignore_ascii_case(c)))
                {
                    return Err(Error::new("duplicate column in view column list"));
                }
                for column in &mut columns {
                    *column = column.to_ascii_lowercase();
                }
            }
            self.expect_word("as")?;
            let query = self.nested(Self::parse_query)?;
            return Ok(Statement::CreateView {
                name,
                if_not_exists,
                columns,
                query: Box::new(query),
            });
        }
        if self.match_word("table") {
            return self.parse_create_table(false);
        }
        let unique = self.match_word("unique");
        self.expect_word("index")?;
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_ident()?;
        self.expect_word("on")?;
        let table = self.parse_table_name()?;
        self.expect_symbol(Sym::LParen)?;
        let mut keys = Vec::new();
        let mut columns = Vec::new();
        loop {
            let expr = self.nested(Self::parse_expr)?;
            if let Expr::Column { table: None, name } = &expr {
                columns.push(name.clone());
            }
            keys.push(expr);
            self.sqlite_key_direction();
            if !self.match_symbol(Sym::Comma) {
                break;
            }
        }
        self.expect_symbol(Sym::RParen)?;
        let where_clause = if self.match_word("where") {
            Some(self.nested(Self::parse_expr)?)
        } else {
            None
        };
        Ok(Statement::CreateIndex {
            name,
            table,
            columns,
            keys,
            where_clause,
            unique,
            if_not_exists,
        })
    }

    fn create_table_name(&self, name: String, temporary: bool) -> Result<(String, bool)> {
        let Some((schema, table)) = name.split_once('.') else {
            return Ok((name, temporary));
        };
        if schema.eq_ignore_ascii_case("temp") {
            return Ok((format!("temp.{table}"), true));
        }
        if schema.eq_ignore_ascii_case("main") {
            if temporary {
                return Err(Error::new("TEMP table cannot be created in main"));
            }
            return Ok((format!("main.{table}"), false));
        }
        Err(Error::new(format!(
            "cannot create a table in database '{schema}'"
        )))
    }

    fn parse_create_table(&mut self, temporary: bool) -> Result<Statement> {
        let if_not_exists = self.parse_if_not_exists()?;
        let raw_name = self.parse_table_name()?;
        let (name, temporary) = self.create_table_name(raw_name, temporary)?;
        if self.match_word("as") {
            let query = Box::new(self.nested(Self::parse_query)?);
            return Ok(Statement::CreateTableAs {
                name,
                if_not_exists,
                temporary,
                query,
            });
        }
        self.expect_symbol(Sym::LParen)?;
        let mut columns = Vec::new();
        let mut constraints = Vec::new();
        loop {
            if self.starts_table_constraint() {
                constraints.push(self.parse_table_constraint()?);
            } else {
                let (column, extra) = self.parse_constrained_column()?;
                columns.push(column);
                constraints.extend(extra);
            }
            if !self.match_symbol(Sym::Comma) {
                break;
            }
        }
        self.expect_symbol(Sym::RParen)?;
        if !self.sqlite_schema {
            let mut without_rowid = false;
            let mut strict = false;
            loop {
                if !without_rowid && self.match_word("without") {
                    self.expect_word("rowid")?;
                    without_rowid = true;
                } else if !strict && self.match_word("strict") {
                    strict = true;
                } else {
                    break;
                }
                if !self.match_symbol(Sym::Comma) {
                    break;
                }
            }
            if without_rowid {
                let has_pk = columns.iter().any(|column| column.primary_key)
                    || constraints.iter().any(Self::has_primary_key);
                if !has_pk {
                    return Err(Error::new("WITHOUT ROWID requires a PRIMARY KEY"));
                }
                if columns.iter().any(|column| column.autoincrement) {
                    return Err(Error::new(
                        "AUTOINCREMENT is not allowed on WITHOUT ROWID tables",
                    ));
                }
            }
            let _ = strict;
        }
        if constraints.is_empty() {
            Ok(Statement::CreateTable {
                name,
                if_not_exists,
                columns,
                temporary,
            })
        } else {
            Ok(Statement::CreateConstrainedTable {
                name,
                if_not_exists,
                columns,
                constraints,
                temporary,
            })
        }
    }

    fn has_primary_key(constraint: &TableConstraint) -> bool {
        match constraint {
            TableConstraint::PrimaryKey { .. } => true,
            TableConstraint::Named { constraint, .. } => Self::has_primary_key(constraint),
            _ => false,
        }
    }

    fn parse_if_not_exists(&mut self) -> Result<bool> {
        if self.match_word("if") {
            self.expect_word("not")?;
            self.expect_word("exists")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn starts_table_constraint(&self) -> bool {
        ["constraint", "primary", "unique", "check", "foreign"]
            .iter()
            .any(|word| self.peek_word(word))
    }

    fn parse_constraint_columns(&mut self, key: bool) -> Result<Vec<String>> {
        self.expect_symbol(Sym::LParen)?;
        let mut columns = Vec::new();
        loop {
            columns.push(self.parse_ident()?);
            if key {
                self.sqlite_key_direction();
            }
            if !self.match_symbol(Sym::Comma) {
                break;
            }
        }
        self.expect_symbol(Sym::RParen)?;
        Ok(columns)
    }

    fn parse_reference(&mut self, columns: Vec<String>) -> Result<TableConstraint> {
        let referenced_table = self.parse_ident()?;
        let referenced_columns = if matches!(self.peek(), Token::Symbol(Sym::LParen)) {
            self.parse_constraint_columns(false)?
        } else {
            Vec::new()
        };
        let mut on_delete = ForeignKeyAction::NoAction;
        let mut on_update = ForeignKeyAction::NoAction;
        let (mut deleted, mut updated) = (false, false);
        while self.match_word("on") {
            let action = if self.match_word("delete") {
                if deleted {
                    return Err(Error::new("duplicate ON DELETE"));
                }
                deleted = true;
                &mut on_delete
            } else {
                self.expect_word("update")?;
                if updated {
                    return Err(Error::new("duplicate ON UPDATE"));
                }
                updated = true;
                &mut on_update
            };
            *action = if self.match_word("cascade") {
                ForeignKeyAction::Cascade
            } else if self.match_word("restrict") {
                ForeignKeyAction::Restrict
            } else if self.match_word("set") {
                if self.match_word("null") {
                    ForeignKeyAction::SetNull
                } else {
                    self.expect_word("default")?;
                    ForeignKeyAction::SetDefault
                }
            } else {
                self.expect_word("no")?;
                self.expect_word("action")?;
                ForeignKeyAction::NoAction
            };
        }
        Ok(TableConstraint::ForeignKey {
            columns,
            referenced_table,
            referenced_columns,
            on_delete,
            on_update,
        })
    }

    fn parse_table_constraint(&mut self) -> Result<TableConstraint> {
        let name = if self.match_word("constraint") {
            Some(self.parse_ident()?)
        } else {
            None
        };
        let constraint = if self.match_word("primary") {
            self.expect_word("key")?;
            TableConstraint::PrimaryKey {
                columns: self.parse_constraint_columns(true)?,
            }
        } else if self.match_word("unique") {
            TableConstraint::Unique {
                columns: self.parse_constraint_columns(true)?,
            }
        } else if self.match_word("check") {
            self.expect_symbol(Sym::LParen)?;
            let expr = self.parse_expr()?;
            self.expect_symbol(Sym::RParen)?;
            TableConstraint::Check { expr }
        } else {
            self.expect_word("foreign")?;
            self.expect_word("key")?;
            let columns = self.parse_constraint_columns(false)?;
            self.expect_word("references")?;
            self.parse_reference(columns)?
        };
        Ok(if let Some(name) = name {
            TableConstraint::Named {
                name,
                constraint: Box::new(constraint),
            }
        } else {
            constraint
        })
    }

    fn parse_constrained_column(&mut self) -> Result<(ColumnDef, Vec<TableConstraint>)> {
        let name = self.parse_ident()?;
        let data_type = self.parse_data_type()?;
        let mut def = ColumnDef {
            name,
            data_type,
            not_null: false,
            primary_key: false,
            unique: false,
            default: None,
            autoincrement: false,
            collation: None,
            hidden: false,
        };
        let mut constraints = Vec::new();
        loop {
            let name = if self.match_word("constraint") {
                Some(self.parse_ident()?)
            } else {
                None
            };
            let constraint = if self.match_word("check") {
                self.expect_symbol(Sym::LParen)?;
                let expr = self.parse_expr()?;
                self.expect_symbol(Sym::RParen)?;
                Some(TableConstraint::Check { expr })
            } else if self.match_word("references") {
                Some(self.parse_reference(vec![def.name.clone()])?)
            } else if self.match_word("primary") {
                self.expect_word("key")?;
                self.sqlite_key_direction();
                if name.is_some() {
                    Some(TableConstraint::PrimaryKey {
                        columns: vec![def.name.clone()],
                    })
                } else {
                    if def.primary_key {
                        return Err(Error::new("duplicate PRIMARY KEY"));
                    }
                    def.primary_key = true;
                    def.not_null = true;
                    None
                }
            } else if self.match_word("unique") {
                if name.is_some() {
                    Some(TableConstraint::Unique {
                        columns: vec![def.name.clone()],
                    })
                } else {
                    def.unique = true;
                    None
                }
            } else if name.is_some() {
                return Err(Error::new(
                    "named column constraint requires PRIMARY KEY, UNIQUE, CHECK or REFERENCES",
                ));
            } else if self.match_word("not") {
                self.expect_word("null")?;
                def.not_null = true;
                None
            } else if self.match_word("default") {
                let expr = self.parse_expr()?;
                def.default = Some(
                    const_value(&expr)
                        .ok_or_else(|| Error::new("DEFAULT must be a constant value"))?,
                );
                None
            } else if self.match_word("null") {
                None
            } else if self.match_word("collate") {
                if def.collation.is_some() {
                    return Err(Error::new("COLLATE specified more than once"));
                }
                let name = self.parse_ident()?;
                def.collation = Some(
                    Collation::from_name(&name)
                        .ok_or_else(|| Error::new(format!("unknown collation: {name}")))?,
                );
                None
            } else if self.match_word("autoincrement") {
                if !def.primary_key || def.data_type != DataType::Integer {
                    return Err(Error::new(
                        "AUTOINCREMENT is only allowed on an INTEGER PRIMARY KEY column",
                    ));
                }
                if def.autoincrement {
                    return Err(Error::new("duplicate AUTOINCREMENT"));
                }
                def.autoincrement = true;
                None
            } else {
                break;
            };
            if let Some(constraint) = constraint {
                constraints.push(if let Some(name) = name {
                    TableConstraint::Named {
                        name,
                        constraint: Box::new(constraint),
                    }
                } else {
                    constraint
                });
            }
        }
        Ok((def, constraints))
    }

    fn parse_data_type(&mut self) -> Result<DataType> {
        let word = match self.advance() {
            Token::Word(w) => w,
            other => {
                return Err(Error::new(format!(
                    "expected type, found {}",
                    describe(&other)
                )))
            }
        };
        let dt = DataType::from_name(&word)
            .ok_or_else(|| Error::new(format!("unknown data type: {word}")))?;
        if self.match_symbol(Sym::LParen) {
            // Length/precision/scale are accepted for syntax compatibility and
            // ignored: values keep their declared storage type only.
            match self.advance() {
                Token::Int(n) if n >= 0 => {}
                Token::Int(_) => {
                    return Err(Error::new("type parameter must be a non-negative integer"))
                }
                other => {
                    return Err(Error::new(format!(
                        "type parameter must be a non-negative integer, found {}",
                        describe(&other)
                    )))
                }
            }
            if self.match_symbol(Sym::Comma) {
                match self.advance() {
                    Token::Int(n) if n >= 0 => {}
                    Token::Int(_) => {
                        return Err(Error::new("type parameter must be a non-negative integer"))
                    }
                    other => {
                        return Err(Error::new(format!(
                            "type parameter must be a non-negative integer, found {}",
                            describe(&other)
                        )))
                    }
                }
            }
            self.expect_symbol(Sym::RParen)?;
        }
        Ok(dt)
    }

    fn parse_drop(&mut self) -> Result<Statement> {
        let mut view = false;
        let mut index = false;
        let mut trigger = false;
        if self.match_word("table") {
        } else if self.match_word("index") {
            index = true;
        } else if self.match_word("view") {
            view = true;
        } else if self.match_word("trigger") {
            trigger = true;
        } else {
            return Err(Error::new(format!(
                "expected 'table', 'view', 'trigger' or 'index', found {}",
                describe(self.peek())
            )));
        };
        let if_exists = if self.match_word("if") {
            self.expect_word("exists")?;
            true
        } else {
            false
        };
        let name = if trigger || view {
            self.parse_ident()?
        } else {
            self.parse_table_name()?
        };
        if trigger {
            Ok(Statement::DropTrigger { name, if_exists })
        } else if view {
            Ok(Statement::DropView { name, if_exists })
        } else if index {
            let table = if self.match_word("on") {
                Some(self.parse_table_name()?)
            } else {
                None
            };
            Ok(Statement::DropIndex {
                name,
                table,
                if_exists,
            })
        } else {
            Ok(Statement::DropTable { name, if_exists })
        }
    }

    fn parse_alter(&mut self) -> Result<Statement> {
        self.expect_word("table")?;
        let name = self.parse_table_name()?;
        let action = if self.match_word("rename") {
            if self.match_word("to") {
                AlterTableAction::RenameTo(self.parse_ident()?)
            } else {
                self.match_word("column");
                let old_name = self.parse_ident()?;
                self.expect_word("to")?;
                let new_name = self.parse_ident()?;
                AlterTableAction::RenameColumn { old_name, new_name }
            }
        } else if self.match_word("add") {
            if self.starts_table_constraint() {
                AlterTableAction::AddConstraint(self.parse_table_constraint()?)
            } else {
                self.match_word("column");
                let (column, constraints) = self.parse_constrained_column()?;
                if constraints.is_empty() {
                    AlterTableAction::AddColumn(column)
                } else {
                    AlterTableAction::AddConstrainedColumn {
                        column,
                        constraints,
                    }
                }
            }
        } else if self.match_word("drop") {
            if self.match_word("constraint") {
                AlterTableAction::DropConstraint(self.parse_ident()?)
            } else {
                self.match_word("column");
                AlterTableAction::DropColumn(self.parse_ident()?)
            }
        } else {
            return Err(Error::new(format!(
                "expected 'rename', 'add' or 'drop' after ALTER TABLE, found {}",
                describe(self.peek())
            )));
        };
        Ok(Statement::AlterTable { name, action })
    }

    fn parse_insert(&mut self) -> Result<Statement> {
        let or_conflict = if self.match_word("or") {
            let algorithm = match self.advance() {
                Token::Word(word) => match word.to_ascii_lowercase().as_str() {
                    "rollback" => ConflictAlgorithm::Rollback,
                    "abort" => ConflictAlgorithm::Abort,
                    "fail" => ConflictAlgorithm::Fail,
                    "ignore" => ConflictAlgorithm::Ignore,
                    "replace" => ConflictAlgorithm::Replace,
                    _ => {
                        return Err(Error::new(format!(
                            "unknown INSERT conflict algorithm: {word}"
                        )))
                    }
                },
                other => {
                    return Err(Error::new(format!(
                        "expected INSERT conflict algorithm, found {}",
                        describe(&other)
                    )))
                }
            };
            Some(algorithm)
        } else {
            None
        };
        self.expect_word("into")?;
        let table = self.parse_table_name()?;
        let mut columns = Vec::new();
        if self.match_symbol(Sym::LParen) {
            columns.push(self.parse_ident()?);
            while self.match_symbol(Sym::Comma) {
                columns.push(self.parse_ident()?);
            }
            self.expect_symbol(Sym::RParen)?;
        }
        if self.peek_word("select") || self.peek_word("with") {
            let query = Box::new(self.parse_query()?);
            let on_conflict = self.parse_on_conflict()?;
            let returning = self.parse_returning()?;
            return Ok(Statement::InsertSelect {
                table,
                columns,
                query,
                or_conflict,
                on_conflict,
                returning,
            });
        }
        self.expect_word("values")?;
        let mut rows = Vec::new();
        loop {
            self.expect_symbol(Sym::LParen)?;
            let mut vals = vec![self.parse_expr()?];
            while self.match_symbol(Sym::Comma) {
                vals.push(self.parse_expr()?);
            }
            self.expect_symbol(Sym::RParen)?;
            rows.push(vals);
            if !self.match_symbol(Sym::Comma) {
                break;
            }
        }
        let on_conflict = self.parse_on_conflict()?;
        let returning = self.parse_returning()?;
        Ok(Statement::Insert {
            table,
            columns,
            rows,
            or_conflict,
            on_conflict,
            returning,
        })
    }

    fn parse_returning(&mut self) -> Result<Vec<SelectItem>> {
        if !self.match_word("returning") {
            return Ok(Vec::new());
        }
        if self.at_end()
            || matches!(self.peek(), Token::Symbol(Sym::Semicolon))
            || self.peek_word("end")
        {
            return Err(Error::new("RETURNING requires at least one result column"));
        }
        let mut items = Vec::new();
        loop {
            items.push(self.parse_select_item()?);
            if !self.match_symbol(Sym::Comma) {
                break;
            }
        }
        Ok(items)
    }

    fn parse_on_conflict(&mut self) -> Result<Option<OnConflict>> {
        if !self.peek_word("on")
            || !matches!(self.peek_n(1), Some(Token::Word(word)) if word.eq_ignore_ascii_case("conflict"))
        {
            return Ok(None);
        }
        self.pos += 2;
        let mut target = Vec::new();
        let mut parenthesized = false;
        if self.match_symbol(Sym::LParen) {
            parenthesized = true;
            if matches!(self.peek(), Token::Symbol(Sym::RParen)) {
                return Err(Error::new(
                    "ON CONFLICT target requires at least one column",
                ));
            }
            loop {
                let is_column = matches!(
                    self.peek(),
                    Token::Word(word) if !is_reserved(word)
                ) || matches!(self.peek(), Token::QuotedIdent(_));
                if !is_column {
                    return Err(Error::new(format!(
                        "ON CONFLICT target requires column names, found {}",
                        describe(self.peek())
                    )));
                }
                let column = self.parse_ident()?;
                if self.match_word("collate") {
                    let _ = self.parse_ident()?;
                    return Err(Error::new("COLLATE in ON CONFLICT target is not supported"));
                }
                if self.peek_word("asc") || self.peek_word("desc") {
                    return Err(Error::new("ordered ON CONFLICT targets are not supported"));
                }
                match self.peek() {
                    Token::Symbol(Sym::Comma) | Token::Symbol(Sym::RParen) => {}
                    other => {
                        return Err(Error::new(format!(
                            "unsupported ON CONFLICT target expression near {}",
                            describe(other)
                        )))
                    }
                }
                target.push(column);
                if !self.match_symbol(Sym::Comma) {
                    break;
                }
            }
            self.expect_symbol(Sym::RParen)?;
        }
        if self.peek_word("where") {
            return Err(Error::new(
                "partial-index ON CONFLICT targets are not supported",
            ));
        }
        if !parenthesized && target.is_empty() && self.peek_word("where") {
            return Err(Error::new(
                "partial-index ON CONFLICT targets are not supported",
            ));
        }
        self.expect_word("do")?;
        let action = if self.match_word("nothing") {
            OnConflictAction::Nothing
        } else if self.match_word("update") {
            if target.is_empty() {
                return Err(Error::new(
                    "ON CONFLICT DO UPDATE requires a conflict target",
                ));
            }
            self.expect_word("set")?;
            let mut assignments = Vec::new();
            loop {
                let column = self.parse_ident()?;
                if assignments
                    .iter()
                    .any(|(existing, _): &(String, Expr)| existing.eq_ignore_ascii_case(&column))
                {
                    return Err(Error::new(format!(
                        "duplicate assignment to column: {column}"
                    )));
                }
                self.expect_symbol(Sym::Eq)?;
                let expr = self.parse_expr()?;
                assignments.push((column, expr));
                if !self.match_symbol(Sym::Comma) {
                    break;
                }
            }
            let where_clause = if self.match_word("where") {
                Some(self.parse_expr()?)
            } else {
                None
            };
            OnConflictAction::Update {
                assignments,
                where_clause,
            }
        } else {
            return Err(Error::new(format!(
                "expected NOTHING or UPDATE after ON CONFLICT DO, found {}",
                describe(self.peek())
            )));
        };
        Ok(Some(OnConflict { target, action }))
    }

    fn parse_update(&mut self) -> Result<Statement> {
        let table = self.parse_table_name()?;
        let alias = self.parse_optional_alias()?;
        self.expect_word("set")?;
        let mut assignments: Vec<(String, Expr)> = Vec::new();
        loop {
            let col = self.parse_ident()?;
            if assignments.iter().any(|(existing, _)| existing == &col) {
                return Err(Error::new(format!("duplicate assignment to column: {col}")));
            }
            self.expect_symbol(Sym::Eq)?;
            let expr = self.parse_expr()?;
            assignments.push((col, expr));
            if !self.match_symbol(Sym::Comma) {
                break;
            }
        }
        let mut from = None;
        let mut derived = Vec::new();
        if self.match_word("from") {
            self.derived.push(Vec::new());
            let parsed = self.parse_table_ref();
            let ctes = self.derived.pop().expect("UPDATE derived frame exists");
            let parsed = parsed?;
            from = Some(parsed);
            derived = ctes;
        }
        let where_clause = if self.match_word("where") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let (order_by, limit, offset) = self.parse_select_tail()?;
        let returning = self.parse_returning()?;
        let update = Statement::Update {
            table,
            alias,
            assignments,
            from,
            where_clause,
            order_by,
            limit,
            offset,
            returning,
        };
        Ok(if derived.is_empty() {
            update
        } else {
            Statement::With {
                ctes: derived,
                body: Box::new(update),
            }
        })
    }

    fn parse_delete(&mut self) -> Result<Statement> {
        self.expect_word("from")?;
        let table = self.parse_table_name()?;
        let where_clause = if self.match_word("where") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let (order_by, limit, offset) = self.parse_select_tail()?;
        let returning = self.parse_returning()?;
        Ok(Statement::Delete {
            table,
            where_clause,
            order_by,
            limit,
            offset,
            returning,
        })
    }

    fn parse_values_rows(&mut self) -> Result<Vec<Vec<Expr>>> {
        let mut rows = Vec::new();
        loop {
            self.expect_symbol(Sym::LParen)?;
            let mut vals = vec![self.parse_expr()?];
            while self.match_symbol(Sym::Comma) {
                vals.push(self.parse_expr()?);
            }
            self.expect_symbol(Sym::RParen)?;
            rows.push(vals);
            if !self.match_symbol(Sym::Comma) {
                break;
            }
        }
        Ok(rows)
    }

    fn parse_values_statement(&mut self) -> Result<Statement> {
        let rows = self.parse_values_rows()?;
        let (order_by, limit, offset) = self.parse_select_tail()?;
        Ok(Statement::Values {
            rows,
            order_by,
            limit,
            offset,
        })
    }

    fn parse_select_statement(&mut self) -> Result<Statement> {
        self.derived.push(Vec::new());
        let body = self.parse_select_body()?;
        let ctes = self.derived.pop().expect("SELECT source frame exists");
        Ok(if ctes.is_empty() {
            body
        } else {
            Statement::With {
                ctes,
                body: Box::new(body),
            }
        })
    }

    fn parse_query(&mut self) -> Result<Statement> {
        if self.match_word("with") {
            self.nested(Self::parse_with)
        } else if self.match_word("values") {
            self.nested(Self::parse_values_statement)
        } else {
            self.expect_word("select")?;
            self.nested(Self::parse_select_statement)
        }
    }

    fn parse_with(&mut self) -> Result<Statement> {
        let recursive = self.match_word("recursive");
        let mut ctes = Vec::new();
        loop {
            let name = self.parse_ident()?;
            let mut columns = Vec::new();
            if self.match_symbol(Sym::LParen) {
                columns.push(self.parse_ident()?);
                while self.match_symbol(Sym::Comma) {
                    columns.push(self.parse_ident()?);
                }
                self.expect_symbol(Sym::RParen)?;
            }
            self.expect_word("as")?;
            self.expect_symbol(Sym::LParen)?;
            let query = Box::new(self.parse_query()?);
            self.expect_symbol(Sym::RParen)?;
            ctes.push(CommonTableExpr {
                name,
                columns,
                query,
            });
            if !self.match_symbol(Sym::Comma) {
                break;
            }
        }
        let body = Box::new(if self.match_word("insert") {
            self.parse_insert()?
        } else if self.match_word("update") {
            self.parse_update()?
        } else if self.match_word("delete") {
            self.parse_delete()?
        } else if self.match_word("values") {
            self.nested(Self::parse_values_statement)?
        } else {
            self.parse_query()?
        });
        Ok(if recursive {
            Statement::WithRecursive { ctes, body }
        } else {
            Statement::With { ctes, body }
        })
    }

    fn parse_select_body(&mut self) -> Result<Statement> {
        let mut operands = vec![self.parse_select_core()?];
        let mut operators = Vec::new();
        loop {
            let operator = if self.match_word("union") {
                if self.match_word("all") {
                    CompoundOperator::UnionAll
                } else {
                    CompoundOperator::Union
                }
            } else if self.match_word("intersect") {
                if self.match_word("all") {
                    CompoundOperator::IntersectAll
                } else if self.match_word("distinct") {
                    return Err(Error::new("INTERSECT DISTINCT is not supported"));
                } else {
                    CompoundOperator::Intersect
                }
            } else if self.match_word("except") {
                if self.match_word("all") {
                    CompoundOperator::ExceptAll
                } else if self.match_word("distinct") {
                    return Err(Error::new("EXCEPT DISTINCT is not supported"));
                } else {
                    CompoundOperator::Except
                }
            } else {
                break;
            };
            operators.push(operator);
            if self.peek_word("with") {
                return Err(Error::new("parenthesized compound arms are not supported"));
            }
            self.expect_word("select")?;
            operands.push(self.parse_select_core()?);
        }
        let (order_by, limit, offset) = self.parse_select_tail()?;
        if operators.is_empty() {
            let mut select = operands.pop().expect("first SELECT exists");
            select.order_by = order_by;
            select.limit = limit;
            select.offset = offset;
            Ok(Statement::Select(Box::new(select)))
        } else {
            Ok(Statement::CompoundSelect(Box::new(CompoundSelect {
                operands,
                operators,
                order_by,
                limit,
                offset,
            })))
        }
    }

    fn parse_select_core(&mut self) -> Result<Select> {
        let distinct = self.match_word("distinct");
        let mut projections = vec![self.parse_select_item()?];
        while self.match_symbol(Sym::Comma) {
            projections.push(self.parse_select_item()?);
        }
        let from = if self.match_word("from") {
            Some(self.parse_table_ref()?)
        } else {
            None
        };
        let where_clause = if self.match_word("where") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let mut group_by = Vec::new();
        if self.match_word("group") {
            self.expect_word("by")?;
            group_by.push(self.parse_expr()?);
            while self.match_symbol(Sym::Comma) {
                group_by.push(self.parse_expr()?);
            }
        }
        let having = if self.match_word("having") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Select {
            distinct,
            projections,
            from,
            where_clause,
            group_by,
            having,
            order_by: Vec::new(),
            limit: None,
            offset: None,
        })
    }

    fn parse_select_tail(&mut self) -> Result<(Vec<OrderBy>, Option<Expr>, Option<Expr>)> {
        let mut order_by = Vec::new();
        if self.match_word("order") {
            self.expect_word("by")?;
            loop {
                let expr = self.parse_expr()?;
                let desc = if self.match_word("desc") {
                    true
                } else {
                    self.match_word("asc");
                    false
                };
                order_by.push(OrderBy { expr, desc });
                if !self.match_symbol(Sym::Comma) {
                    break;
                }
            }
        }
        let mut limit = None;
        let mut offset = None;
        if self.match_word("limit") {
            let first = self.parse_expr()?;
            if self.match_symbol(Sym::Comma) {
                offset = Some(first);
                limit = Some(self.parse_expr()?);
            } else {
                limit = Some(first);
                if self.match_word("offset") {
                    offset = Some(self.parse_expr()?);
                }
            }
        }
        Ok((order_by, limit, offset))
    }

    fn parse_select_item(&mut self) -> Result<SelectItem> {
        if self.match_symbol(Sym::Star) {
            return Ok(SelectItem::Star);
        }
        if matches!(self.peek(), Token::Word(_) | Token::QuotedIdent(_))
            && matches!(self.peek_n(1), Some(Token::Symbol(Sym::Dot)))
            && matches!(self.peek_n(2), Some(Token::Word(_) | Token::QuotedIdent(_)))
            && matches!(self.peek_n(3), Some(Token::Symbol(Sym::Dot)))
            && matches!(self.peek_n(4), Some(Token::Symbol(Sym::Star)))
        {
            let schema = self.parse_ident()?;
            self.expect_symbol(Sym::Dot)?;
            let table = self.parse_ident()?;
            self.expect_symbol(Sym::Dot)?;
            self.expect_symbol(Sym::Star)?;
            return Ok(SelectItem::QualifiedStar(format!("{schema}.{table}")));
        }
        if matches!(self.peek(), Token::Word(_) | Token::QuotedIdent(_))
            && matches!(self.peek_n(1), Some(Token::Symbol(Sym::Dot)))
            && matches!(self.peek_n(2), Some(Token::Symbol(Sym::Star)))
        {
            let t = self.parse_ident()?;
            self.expect_symbol(Sym::Dot)?;
            self.expect_symbol(Sym::Star)?;
            return Ok(SelectItem::QualifiedStar(t));
        }
        let expr = self.parse_expr()?;
        let alias = self.parse_optional_alias()?;
        Ok(SelectItem::Expr { expr, alias })
    }

    fn parse_optional_alias(&mut self) -> Result<Option<String>> {
        if self.match_word("as") {
            return Ok(Some(self.parse_ident()?));
        }
        match self.peek() {
            Token::Word(w) if !is_reserved(w) => Ok(Some(self.parse_ident()?)),
            Token::QuotedIdent(_) => Ok(Some(self.parse_ident()?)),
            _ => Ok(None),
        }
    }

    fn parse_table_ref(&mut self) -> Result<TableRef> {
        let (name, arguments, alias) = self.parse_source()?;
        let mut joins = Vec::new();
        loop {
            let natural = self.match_word("natural");
            let kind = if self.match_word("inner") {
                self.expect_word("join")?;
                JoinKind::Inner
            } else if self.match_word("left") {
                self.match_word("outer");
                self.expect_word("join")?;
                JoinKind::Left
            } else if self.match_word("cross") {
                self.expect_word("join")?;
                JoinKind::Cross
            } else if self.match_word("join") {
                JoinKind::Inner
            } else if !natural && self.match_symbol(Sym::Comma) {
                JoinKind::Cross
            } else if natural {
                return Err(Error::new(format!(
                    "expected JOIN after NATURAL, found {}",
                    describe(self.peek())
                )));
            } else {
                break;
            };
            if natural && kind == JoinKind::Cross {
                return Err(Error::new("NATURAL CROSS JOIN is not supported"));
            }
            let (table, arguments, alias) = self.parse_source()?;
            let mut on = None;
            let mut using = Vec::new();
            if natural {
                // The condition is derived from the shared column names.
            } else if self.match_word("using") {
                if kind == JoinKind::Cross {
                    return Err(Error::new("CROSS JOIN cannot use USING"));
                }
                self.expect_symbol(Sym::LParen)?;
                using.push(self.parse_ident()?);
                while self.match_symbol(Sym::Comma) {
                    using.push(self.parse_ident()?);
                }
                self.expect_symbol(Sym::RParen)?;
                if using
                    .iter()
                    .enumerate()
                    .any(|(i, c)| using[..i].iter().any(|o| o.eq_ignore_ascii_case(c)))
                {
                    return Err(Error::new("duplicate column in USING clause"));
                }
            } else if kind == JoinKind::Cross || (arguments.is_some() && !self.peek_word("on")) {
                // A table-valued function can be correlated by its arguments alone.
            } else {
                self.expect_word("on")?;
                on = Some(self.parse_expr()?);
            };
            joins.push(Join {
                kind,
                table,
                arguments,
                alias,
                on,
                natural,
                using,
            });
        }
        Ok(TableRef {
            name,
            arguments,
            alias,
            joins,
        })
    }

    fn parse_table_name(&mut self) -> Result<String> {
        let mut name = self.parse_ident()?;
        if self.match_symbol(Sym::Dot) {
            let table = self.parse_ident()?;
            name = format!("{name}.{table}");
        }
        Ok(name)
    }

    fn parse_source(&mut self) -> Result<ParsedSource> {
        if !self.match_symbol(Sym::LParen) {
            let mut name = self.parse_ident()?;
            if self.match_symbol(Sym::Dot) {
                let table = self.parse_table_name()?;
                name = format!("{name}.{table}");
            }
            let arguments = if self.match_symbol(Sym::LParen) {
                let mut arguments = Vec::new();
                if !self.match_symbol(Sym::RParen) {
                    loop {
                        arguments.push(self.parse_expr()?);
                        if !self.match_symbol(Sym::Comma) {
                            break;
                        }
                    }
                    self.expect_symbol(Sym::RParen)?;
                }
                crate::json::table::schema(&name, &arguments)?;
                Some(arguments)
            } else {
                None
            };
            return Ok((name, arguments, self.parse_optional_alias()?));
        }
        let start = self.pos;
        let query = Box::new(self.parse_query()?);
        self.expect_symbol(Sym::RParen)?;
        let alias = self
            .parse_optional_alias()?
            .ok_or_else(|| Error::new("derived table requires an alias"))?;
        let mut name = format!("__rusql_derived_{start}");
        while self.tokens.iter().any(|token| matches!(token, Token::Word(word) | Token::QuotedIdent(word) if word.eq_ignore_ascii_case(&name))) {
            name.push('_');
        }
        self.derived
            .last_mut()
            .ok_or_else(|| Error::new("derived source outside SELECT"))?
            .push(CommonTableExpr {
                name: name.clone(),
                columns: Vec::new(),
                query: Box::new(Statement::Derived(query)),
            });
        Ok((name, None, Some(alias)))
    }

    // ----- expressions -----

    fn parse_expr(&mut self) -> Result<Expr> {
        let expr = self.nested(Self::parse_or)?;
        Self::checked_expr(expr)
    }

    /// Bound recursive parsing before descending; limit AST depth separately
    /// because a long chain of binary operators is built by an iterative loop.
    fn nested<T>(&mut self, parse: impl FnOnce(&mut Self) -> Result<T>) -> Result<T> {
        if self.nesting >= 64 {
            return Err(Error::new("expression nesting exceeds the limit of 64"));
        }
        self.nesting += 1;
        let result = parse(self);
        self.nesting -= 1;
        result
    }

    fn checked_expr(expr: Expr) -> Result<Expr> {
        let mut pending = vec![(&expr, 1usize)];
        while let Some((node, depth)) = pending.pop() {
            if depth > 128 {
                return Err(Error::new("expression depth exceeds the limit of 128"));
            }
            let mut push = |child| pending.push((child, depth + 1));
            match node {
                Expr::Unary { expr, .. }
                | Expr::IsNull { expr, .. }
                | Expr::Cast { expr, .. }
                | Expr::Collate { expr, .. } => push(expr.as_ref()),
                Expr::Binary { left, right, .. } => {
                    push(left.as_ref());
                    push(right.as_ref());
                }
                Expr::Between {
                    expr, low, high, ..
                } => {
                    push(expr.as_ref());
                    push(low.as_ref());
                    push(high.as_ref());
                }
                Expr::Like { expr, pattern, .. } | Expr::Glob { expr, pattern, .. } => {
                    push(expr.as_ref());
                    push(pattern.as_ref());
                }
                Expr::Is { left, right, .. } => {
                    push(left.as_ref());
                    push(right.as_ref());
                }
                Expr::InList { expr, list, .. } => {
                    push(expr.as_ref());
                    for item in list {
                        push(item);
                    }
                }
                Expr::InSubquery { expr, .. } => push(expr.as_ref()),
                Expr::ScalarSubquery(_) | Expr::Exists(_) => {}
                Expr::Function { args, filter, .. } => {
                    for arg in args {
                        push(arg);
                    }
                    if let Some(filter) = filter {
                        push(filter);
                    }
                }
                Expr::Window(window) => {
                    for arg in &window.args {
                        push(arg);
                    }
                    if let Some(filter) = &window.filter {
                        push(filter);
                    }
                    for expr in &window.partition_by {
                        push(expr);
                    }
                    for order in &window.order_by {
                        push(&order.expr);
                    }
                }
                Expr::Case {
                    operand,
                    branches,
                    else_expr,
                } => {
                    if let Some(operand) = operand {
                        push(operand.as_ref());
                    }
                    for (condition, value) in branches {
                        push(condition);
                        push(value);
                    }
                    if let Some(other) = else_expr {
                        push(other.as_ref());
                    }
                }
                Expr::Parameter(_) | Expr::Literal(_) | Expr::Column { .. } | Expr::Star => {}
            }
        }
        Ok(expr)
    }

    fn parse_or(&mut self) -> Result<Expr> {
        let mut left = self.parse_and()?;
        while self.match_word("or") {
            let right = self.parse_and()?;
            left = Self::checked_expr(Expr::Binary {
                left: Box::new(left),
                op: BinaryOp::Or,
                right: Box::new(right),
            })?;
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr> {
        let mut left = self.parse_not()?;
        while self.match_word("and") {
            let right = self.parse_not()?;
            left = Self::checked_expr(Expr::Binary {
                left: Box::new(left),
                op: BinaryOp::And,
                right: Box::new(right),
            })?;
        }
        Ok(left)
    }

    fn parse_not(&mut self) -> Result<Expr> {
        if self.match_word("not") {
            let expr = self.nested(Self::parse_not)?;
            Ok(Expr::Unary {
                op: UnaryOp::Not,
                expr: Box::new(expr),
            })
        } else {
            self.parse_comparison()
        }
    }

    fn parse_comparison(&mut self) -> Result<Expr> {
        let mut left = self.parse_bitwise()?;
        loop {
            if self.match_word("is") {
                let negated = self.match_word("not");
                if self.match_word("null") {
                    left = Self::checked_expr(Expr::IsNull {
                        expr: Box::new(left),
                        negated,
                    })?;
                } else {
                    let right = self.parse_bitwise()?;
                    left = Self::checked_expr(Expr::Is {
                        left: Box::new(left),
                        right: Box::new(right),
                        negated,
                    })?;
                }
                continue;
            }
            let mut negated = false;
            if self.peek_word("not") {
                let follows = match self.peek_n(1) {
                    Some(Token::Word(w)) => {
                        let l = w.to_ascii_lowercase();
                        l == "between" || l == "in" || l == "like" || l == "glob"
                    }
                    _ => false,
                };
                if follows {
                    self.match_word("not");
                    negated = true;
                }
            }
            if self.match_word("between") {
                let low = self.parse_bitwise()?;
                self.expect_word("and")?;
                let high = self.parse_bitwise()?;
                left = Self::checked_expr(Expr::Between {
                    expr: Box::new(left),
                    low: Box::new(low),
                    high: Box::new(high),
                    negated,
                })?;
                continue;
            }
            if self.match_word("in") {
                self.expect_symbol(Sym::LParen)?;
                if self.peek_word("select") || self.peek_word("with") {
                    let query = Box::new(self.parse_query()?);
                    self.expect_symbol(Sym::RParen)?;
                    left = Self::checked_expr(Expr::InSubquery {
                        expr: Box::new(left),
                        query,
                        negated,
                    })?;
                    continue;
                }
                let mut list = Vec::new();
                if !matches!(self.peek(), Token::Symbol(Sym::RParen)) {
                    list.push(self.parse_expr()?);
                    while self.match_symbol(Sym::Comma) {
                        list.push(self.parse_expr()?);
                    }
                }
                self.expect_symbol(Sym::RParen)?;
                left = Self::checked_expr(Expr::InList {
                    expr: Box::new(left),
                    list,
                    negated,
                })?;
                continue;
            }
            if self.match_word("like") {
                let pattern = self.parse_bitwise()?;
                left = Self::checked_expr(Expr::Like {
                    expr: Box::new(left),
                    pattern: Box::new(pattern),
                    negated,
                })?;
                continue;
            }
            if self.match_word("glob") {
                let pattern = self.parse_bitwise()?;
                left = Self::checked_expr(Expr::Glob {
                    expr: Box::new(left),
                    pattern: Box::new(pattern),
                    negated,
                })?;
                continue;
            }
            if let Some(op) = self.parse_cmp_op() {
                let right = self.parse_bitwise()?;
                left = Self::checked_expr(Expr::Binary {
                    left: Box::new(left),
                    op,
                    right: Box::new(right),
                })?;
                continue;
            }
            break;
        }
        Ok(left)
    }

    fn parse_cmp_op(&mut self) -> Option<BinaryOp> {
        let op = match self.peek() {
            Token::Symbol(Sym::Eq) => Some(BinaryOp::Eq),
            Token::Symbol(Sym::Neq) => Some(BinaryOp::Neq),
            Token::Symbol(Sym::Lt) => Some(BinaryOp::Lt),
            Token::Symbol(Sym::LtEq) => Some(BinaryOp::LtEq),
            Token::Symbol(Sym::Gt) => Some(BinaryOp::Gt),
            Token::Symbol(Sym::GtEq) => Some(BinaryOp::GtEq),
            _ => None,
        };
        if op.is_some() {
            self.pos += 1;
        }
        op
    }

    fn parse_bitwise(&mut self) -> Result<Expr> {
        let mut left = self.parse_add()?;
        loop {
            let op = if self.match_symbol(Sym::Amp) {
                BinaryOp::BitAnd
            } else if self.match_symbol(Sym::Pipe) {
                BinaryOp::BitOr
            } else if self.match_symbol(Sym::Shl) {
                BinaryOp::Shl
            } else if self.match_symbol(Sym::Shr) {
                BinaryOp::Shr
            } else {
                break;
            };
            let right = self.parse_add()?;
            left = Self::checked_expr(Expr::Binary {
                left: Box::new(left),
                op,
                right: Box::new(right),
            })?;
        }
        Ok(left)
    }

    fn parse_add(&mut self) -> Result<Expr> {
        let mut left = self.parse_mul()?;
        loop {
            let op = if self.match_symbol(Sym::Plus) {
                BinaryOp::Add
            } else if self.match_symbol(Sym::Minus) {
                BinaryOp::Sub
            } else {
                break;
            };
            let right = self.parse_mul()?;
            left = Self::checked_expr(Expr::Binary {
                left: Box::new(left),
                op,
                right: Box::new(right),
            })?;
        }
        Ok(left)
    }

    fn parse_mul(&mut self) -> Result<Expr> {
        let mut left = self.parse_concat()?;
        loop {
            let op = if self.match_symbol(Sym::Star) {
                BinaryOp::Mul
            } else if self.match_symbol(Sym::Slash) {
                BinaryOp::Div
            } else if self.match_symbol(Sym::Percent) {
                BinaryOp::Mod
            } else {
                break;
            };
            let right = self.parse_concat()?;
            left = Self::checked_expr(Expr::Binary {
                left: Box::new(left),
                op,
                right: Box::new(right),
            })?;
        }
        Ok(left)
    }

    fn parse_concat(&mut self) -> Result<Expr> {
        let mut left = self.parse_unary()?;
        loop {
            let op = if self.match_symbol(Sym::Concat) {
                BinaryOp::Concat
            } else if self.match_symbol(Sym::JsonArrowText) {
                BinaryOp::JsonArrowText
            } else if self.match_symbol(Sym::JsonArrow) {
                BinaryOp::JsonArrow
            } else {
                break;
            };
            let right = self.parse_unary()?;
            left = Self::checked_expr(Expr::Binary {
                left: Box::new(left),
                op,
                right: Box::new(right),
            })?;
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr> {
        if self.match_symbol(Sym::Minus) {
            if matches!(self.peek(), Token::MinIntegerMagnitude) {
                self.advance();
                return Ok(Expr::Literal(Value::Integer(i64::MIN)));
            }
            let expr = self.nested(Self::parse_unary)?;
            Ok(Expr::Unary {
                op: UnaryOp::Neg,
                expr: Box::new(expr),
            })
        } else if self.match_symbol(Sym::Tilde) {
            let expr = self.nested(Self::parse_unary)?;
            Ok(Expr::Unary {
                op: UnaryOp::BitNot,
                expr: Box::new(expr),
            })
        } else if self.match_symbol(Sym::Plus) {
            self.nested(Self::parse_unary)
        } else {
            self.parse_collate()
        }
    }

    fn parse_collate(&mut self) -> Result<Expr> {
        let mut expr = self.parse_primary()?;
        while self.match_word("collate") {
            let name = self.parse_ident()?;
            let collation = Collation::from_name(&name)
                .ok_or_else(|| Error::new(format!("unknown collation: {name}")))?;
            expr = Expr::Collate {
                expr: Box::new(expr),
                collation,
            };
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr> {
        match self.peek().clone() {
            Token::MinIntegerMagnitude => Err(Error::new(
                "integer out of range: 9223372036854775808 (only valid after unary minus)",
            )),
            Token::Int(i) => {
                self.pos += 1;
                Ok(Expr::Literal(Value::Integer(i)))
            }
            Token::Real(f) => {
                self.pos += 1;
                Ok(Expr::Literal(Value::Real(f)))
            }
            Token::Parameter(spelling) => {
                self.advance();
                let slot = self.parameters.allocate(&spelling)?;
                Ok(Expr::Parameter(Parameter { slot, spelling }))
            }
            Token::Blob(bytes) => {
                self.pos += 1;
                Ok(Expr::Literal(Value::Blob(bytes)))
            }
            Token::Str(s) => {
                self.pos += 1;
                Ok(Expr::Literal(Value::Text(s)))
            }
            Token::Symbol(Sym::LParen) => {
                self.pos += 1;
                if self.peek_word("select") || self.peek_word("with") {
                    let query = Box::new(self.parse_query()?);
                    self.expect_symbol(Sym::RParen)?;
                    return Ok(Expr::ScalarSubquery(query));
                }
                let expr = self.parse_expr()?;
                self.expect_symbol(Sym::RParen)?;
                Ok(expr)
            }
            Token::QuotedIdent(name) => {
                self.pos += 1;
                let name = name.to_ascii_lowercase();
                if self.match_symbol(Sym::Dot) {
                    let col = self.parse_ident()?;
                    Ok(Expr::Column {
                        table: Some(name),
                        name: col,
                    })
                } else {
                    Ok(Expr::Column { table: None, name })
                }
            }
            Token::Word(word) => {
                self.pos += 1;
                self.parse_word_expr(word.to_ascii_lowercase())
            }
            other => Err(Error::new(format!("unexpected token {}", describe(&other)))),
        }
    }

    fn parse_word_expr(&mut self, word: String) -> Result<Expr> {
        match word.as_str() {
            "exists" => {
                self.expect_symbol(Sym::LParen)?;
                let query = Box::new(self.parse_query()?);
                self.expect_symbol(Sym::RParen)?;
                return Ok(Expr::Exists(query));
            }
            "null" => return Ok(Expr::Literal(Value::Null)),
            "true" => return Ok(Expr::Literal(Value::Boolean(true))),
            "false" => return Ok(Expr::Literal(Value::Boolean(false))),
            "case" => return self.parse_case(),
            "cast" if matches!(self.peek(), Token::Symbol(Sym::LParen)) => {
                return self.parse_cast()
            }
            _ => {}
        }
        if matches!(self.peek(), Token::Symbol(Sym::LParen)) {
            return self.parse_function(word);
        }
        if self.match_symbol(Sym::Dot) {
            let col = self.parse_ident()?;
            if self.match_symbol(Sym::Dot) {
                let name = self.parse_ident()?;
                return Ok(Expr::Column {
                    table: Some(format!("{word}.{col}")),
                    name,
                });
            }
            return Ok(Expr::Column {
                table: Some(word),
                name: col,
            });
        }
        Ok(Expr::Column {
            table: None,
            name: word,
        })
    }

    fn parse_function(&mut self, name: String) -> Result<Expr> {
        self.expect_symbol(Sym::LParen)?;
        let mut distinct = false;
        let mut args = Vec::new();
        if self.match_symbol(Sym::Star) {
            args.push(Expr::Star);
        } else if !matches!(self.peek(), Token::Symbol(Sym::RParen)) {
            if self.match_word("distinct") {
                distinct = true;
            }
            args.push(self.parse_expr()?);
            while self.match_symbol(Sym::Comma) {
                args.push(self.parse_expr()?);
            }
        }
        self.expect_symbol(Sym::RParen)?;
        let mut filter = None;
        if self.match_word("filter") {
            self.expect_symbol(Sym::LParen)?;
            self.expect_word("where")?;
            filter = Some(Box::new(self.parse_expr()?));
            self.expect_symbol(Sym::RParen)?;
        }
        if self.match_word("over") {
            return self.parse_window(name, args, distinct, filter);
        }
        Ok(Expr::Function {
            name,
            args,
            distinct,
            filter,
        })
    }

    fn parse_window(
        &mut self,
        name: String,
        args: Vec<Expr>,
        distinct: bool,
        filter: Option<Box<Expr>>,
    ) -> Result<Expr> {
        self.expect_symbol(Sym::LParen)?;
        let mut partition_by = Vec::new();
        if self.match_word("partition") {
            self.expect_word("by")?;
            partition_by.push(self.parse_expr()?);
            while self.match_symbol(Sym::Comma) {
                partition_by.push(self.parse_expr()?);
            }
        }
        let mut order_by = Vec::new();
        if self.match_word("order") {
            self.expect_word("by")?;
            loop {
                let expr = self.parse_expr()?;
                let desc = if self.match_word("desc") {
                    true
                } else {
                    self.match_word("asc");
                    false
                };
                order_by.push(OrderBy { expr, desc });
                if !self.match_symbol(Sym::Comma) {
                    break;
                }
            }
        }
        let mut frame = None;
        if self.peek_word("rows") || self.peek_word("range") || self.peek_word("groups") {
            let units = if self.match_word("rows") {
                WindowFrameUnits::Rows
            } else if self.match_word("range") {
                WindowFrameUnits::Range
            } else {
                self.match_word("groups");
                WindowFrameUnits::Groups
            };
            let (start, end) = if self.match_word("between") {
                let start = self.parse_window_bound()?;
                self.expect_word("and")?;
                let end = self.parse_window_bound()?;
                (start, end)
            } else {
                let start = self.parse_window_bound()?;
                (start, WindowFrameBound::CurrentRow)
            };
            let exclude = if self.match_word("exclude") {
                if self.match_word("no") {
                    self.expect_word("others")?;
                    WindowFrameExclude::NoOthers
                } else if self.match_word("current") {
                    self.expect_word("row")?;
                    WindowFrameExclude::CurrentRow
                } else if self.match_word("group") {
                    WindowFrameExclude::Group
                } else if self.match_word("ties") {
                    WindowFrameExclude::Ties
                } else {
                    return Err(Error::new(
                        "expected NO OTHERS, CURRENT ROW, GROUP or TIES after EXCLUDE",
                    ));
                }
            } else {
                WindowFrameExclude::NoOthers
            };
            frame = Some(WindowFrame {
                units,
                start,
                end,
                exclude,
            });
        }
        self.expect_symbol(Sym::RParen)?;
        Ok(Expr::Window(Box::new(WindowExpr {
            name,
            args,
            distinct,
            filter,
            partition_by,
            order_by,
            frame,
        })))
    }

    fn parse_window_bound(&mut self) -> Result<WindowFrameBound> {
        if self.match_word("unbounded") {
            if self.match_word("preceding") {
                return Ok(WindowFrameBound::UnboundedPreceding);
            }
            if self.match_word("following") {
                return Ok(WindowFrameBound::UnboundedFollowing);
            }
            return Err(Error::new(
                "expected PRECEDING or FOLLOWING after UNBOUNDED",
            ));
        }
        if self.match_word("current") {
            self.expect_word("row")?;
            return Ok(WindowFrameBound::CurrentRow);
        }
        match self.peek().clone() {
            Token::Int(n) if n >= 0 => {
                self.pos += 1;
                if self.match_word("preceding") {
                    Ok(WindowFrameBound::Preceding(n))
                } else if self.match_word("following") {
                    Ok(WindowFrameBound::Following(n))
                } else {
                    Err(Error::new(
                        "expected PRECEDING or FOLLOWING after window frame offset",
                    ))
                }
            }
            Token::Int(_) => Err(Error::new(
                "window frame offset must be a non-negative integer",
            )),
            other => Err(Error::new(format!(
                "expected window frame bound, found {}",
                describe(&other)
            ))),
        }
    }

    fn parse_cast(&mut self) -> Result<Expr> {
        self.expect_symbol(Sym::LParen)?;
        let expr = self.parse_expr()?;
        self.expect_word("as")?;
        let to = self.parse_data_type()?;
        self.expect_symbol(Sym::RParen)?;
        Ok(Expr::Cast {
            expr: Box::new(expr),
            to,
        })
    }

    fn parse_case(&mut self) -> Result<Expr> {
        let operand = if self.peek_word("when") {
            None
        } else {
            Some(Box::new(self.parse_expr()?))
        };
        let mut branches = Vec::new();
        while self.match_word("when") {
            let cond = self.parse_expr()?;
            self.expect_word("then")?;
            let result = self.parse_expr()?;
            branches.push((cond, result));
        }
        if branches.is_empty() {
            return Err(Error::new("CASE requires at least one WHEN branch"));
        }
        let else_expr = if self.match_word("else") {
            Some(Box::new(self.parse_expr()?))
        } else {
            None
        };
        self.expect_word("end")?;
        Ok(Expr::Case {
            operand,
            branches,
            else_expr,
        })
    }
}

fn const_value(expr: &Expr) -> Option<Value> {
    match expr {
        Expr::Literal(v) => Some(v.clone()),
        Expr::Unary {
            op: UnaryOp::Neg,
            expr,
        } => match const_value(expr)? {
            Value::Integer(i) => i.checked_neg().map(Value::Integer),
            Value::Real(f) => Some(Value::Real(-f)),
            _ => None,
        },
        _ => None,
    }
}

fn is_reserved(word: &str) -> bool {
    matches!(
        word.to_ascii_lowercase().as_str(),
        "from"
            | "with"
            | "recursive"
            | "select"
            | "create"
            | "drop"
            | "insert"
            | "update"
            | "delete"
            | "begin"
            | "commit"
            | "rollback"
            | "start"
            | "transaction"
            | "table"
            | "index"
            | "constraint"
            | "check"
            | "foreign"
            | "references"
            | "cascade"
            | "restrict"
            | "deferrable"
            | "initially"
            | "unique"
            | "primary"
            | "not"
            | "null"
            | "true"
            | "false"
            | "distinct"
            | "case"
            | "cast"
            | "where"
            | "group"
            | "having"
            | "order"
            | "limit"
            | "offset"
            | "join"
            | "inner"
            | "left"
            | "right"
            | "full"
            | "cross"
            | "natural"
            | "using"
            | "autoincrement"
            | "on"
            | "as"
            | "union"
            | "intersect"
            | "except"
            | "and"
            | "or"
            | "set"
            | "values"
            | "into"
            | "when"
            | "then"
            | "else"
            | "end"
            | "asc"
            | "desc"
            | "by"
            | "returning"
    )
}

pub fn describe(t: &Token) -> String {
    match t {
        Token::Word(w) => format!("'{w}'"),
        Token::QuotedIdent(w) => format!("\"{w}\""),
        Token::Int(i) => i.to_string(),
        Token::MinIntegerMagnitude => "9223372036854775808".to_string(),
        Token::Real(f) => f.to_string(),
        Token::Parameter(s) => s.clone(),
        Token::Blob(bytes) => Value::Blob(bytes.clone()).to_display(),
        Token::Str(s) => format!("'{s}'"),
        Token::Symbol(s) => format!("'{}'", sym_str(*s)),
        Token::Eof => "end of input".to_string(),
    }
}
