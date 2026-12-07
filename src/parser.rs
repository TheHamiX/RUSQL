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

pub(crate) fn parse_with_metadata(
    sql: &str,
) -> Result<Vec<(Statement, crate::params::ParameterMetadata)>> {
    let tokens = tokenize(sql)?;
    let mut p = Parser {
        tokens,
        pos: 0,
        nesting: 0,
        parameters: Default::default(),
    };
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

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
    nesting: usize,
    parameters: crate::params::ParameterMetadata,
}

impl Parser {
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
            Ok(Statement::Select(Box::new(self.parse_select()?)))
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
        } else if self.match_word("rollback") {
            self.match_word("transaction");
            Ok(Statement::Rollback)
        } else {
            Err(Error::new(format!(
                "unexpected token {}",
                describe(self.peek())
            )))
        }
    }

    fn parse_create(&mut self) -> Result<Statement> {
        if self.match_word("table") {
            let if_not_exists = self.parse_if_not_exists()?;
            let name = self.parse_ident()?;
            self.expect_symbol(Sym::LParen)?;
            let mut columns = Vec::new();
            loop {
                columns.push(self.parse_column_def()?);
                if !self.match_symbol(Sym::Comma) {
                    break;
                }
            }
            self.expect_symbol(Sym::RParen)?;
            Ok(Statement::CreateTable {
                name,
                if_not_exists,
                columns,
            })
        } else {
            let unique = self.match_word("unique");
            self.expect_word("index")?;
            let if_not_exists = self.parse_if_not_exists()?;
            let name = self.parse_ident()?;
            self.expect_word("on")?;
            let table = self.parse_ident()?;
            self.expect_symbol(Sym::LParen)?;
            let mut columns = vec![self.parse_ident()?];
            while self.match_symbol(Sym::Comma) {
                columns.push(self.parse_ident()?);
            }
            self.expect_symbol(Sym::RParen)?;
            Ok(Statement::CreateIndex {
                name,
                table,
                columns,
                unique,
                if_not_exists,
            })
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

    fn parse_column_def(&mut self) -> Result<ColumnDef> {
        let name = self.parse_ident()?;
        let data_type = self.parse_data_type()?;
        let mut def = ColumnDef {
            name,
            data_type,
            not_null: false,
            primary_key: false,
            unique: false,
            default: None,
        };
        loop {
            if self.match_word("not") {
                self.expect_word("null")?;
                def.not_null = true;
            } else if self.match_word("primary") {
                self.expect_word("key")?;
                def.primary_key = true;
                def.not_null = true;
            } else if self.match_word("unique") {
                def.unique = true;
            } else if self.match_word("default") {
                let expr = self.parse_expr()?;
                let value = const_value(&expr)
                    .ok_or_else(|| Error::new("DEFAULT must be a constant value"))?;
                def.default = Some(value);
            } else if self.match_word("null") {
                // explicit nullable: nothing to do
            } else {
                break;
            }
        }
        Ok(def)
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
            return Err(Error::new(
                "type parameters (length, precision or scale) are not supported",
            ));
        }
        Ok(dt)
    }

    fn parse_drop(&mut self) -> Result<Statement> {
        let index = if self.match_word("table") {
            false
        } else if self.match_word("index") {
            true
        } else {
            return Err(Error::new(format!(
                "expected 'table' or 'index', found {}",
                describe(self.peek())
            )));
        };
        let if_exists = if self.match_word("if") {
            self.expect_word("exists")?;
            true
        } else {
            false
        };
        let name = self.parse_ident()?;
        if index {
            let table = if self.match_word("on") {
                Some(self.parse_ident()?)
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
        let name = self.parse_ident()?;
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
            self.match_word("column");
            AlterTableAction::AddColumn(self.parse_column_def()?)
        } else if self.match_word("drop") {
            self.match_word("column");
            AlterTableAction::DropColumn(self.parse_ident()?)
        } else {
            return Err(Error::new(format!(
                "expected 'rename', 'add' or 'drop' after ALTER TABLE, found {}",
                describe(self.peek())
            )));
        };
        Ok(Statement::AlterTable { name, action })
    }

    fn parse_insert(&mut self) -> Result<Statement> {
        self.expect_word("into")?;
        let table = self.parse_ident()?;
        let mut columns = Vec::new();
        if self.match_symbol(Sym::LParen) {
            columns.push(self.parse_ident()?);
            while self.match_symbol(Sym::Comma) {
                columns.push(self.parse_ident()?);
            }
            self.expect_symbol(Sym::RParen)?;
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
        Ok(Statement::Insert {
            table,
            columns,
            rows,
        })
    }

    fn parse_update(&mut self) -> Result<Statement> {
        let table = self.parse_ident()?;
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
        let where_clause = if self.match_word("where") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Statement::Update {
            table,
            assignments,
            where_clause,
        })
    }

    fn parse_delete(&mut self) -> Result<Statement> {
        self.expect_word("from")?;
        let table = self.parse_ident()?;
        let where_clause = if self.match_word("where") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Statement::Delete {
            table,
            where_clause,
        })
    }

    fn parse_select(&mut self) -> Result<Select> {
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
        Ok(Select {
            distinct,
            projections,
            from,
            where_clause,
            group_by,
            having,
            order_by,
            limit,
            offset,
        })
    }

    fn parse_select_item(&mut self) -> Result<SelectItem> {
        if self.match_symbol(Sym::Star) {
            return Ok(SelectItem::Star);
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
        let name = self.parse_ident()?;
        let alias = self.parse_optional_alias()?;
        let mut joins = Vec::new();
        loop {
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
            } else {
                break;
            };
            let table = self.parse_ident()?;
            let alias = self.parse_optional_alias()?;
            let on = if kind == JoinKind::Cross {
                None
            } else {
                self.expect_word("on")?;
                Some(self.parse_expr()?)
            };
            joins.push(Join {
                kind,
                table,
                alias,
                on,
            });
        }
        Ok(TableRef { name, alias, joins })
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
                Expr::Unary { expr, .. } | Expr::IsNull { expr, .. } | Expr::Cast { expr, .. } => {
                    push(expr.as_ref())
                }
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
                Expr::Like { expr, pattern, .. } => {
                    push(expr.as_ref());
                    push(pattern.as_ref());
                }
                Expr::InList { expr, list, .. } => {
                    push(expr.as_ref());
                    for item in list {
                        push(item);
                    }
                }
                Expr::Function { args, .. } => {
                    for arg in args {
                        push(arg);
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
        let mut left = self.parse_add()?;
        loop {
            if self.match_word("is") {
                let negated = self.match_word("not");
                self.expect_word("null")?;
                left = Self::checked_expr(Expr::IsNull {
                    expr: Box::new(left),
                    negated,
                })?;
                continue;
            }
            let mut negated = false;
            if self.peek_word("not") {
                let follows = match self.peek_n(1) {
                    Some(Token::Word(w)) => {
                        let l = w.to_ascii_lowercase();
                        l == "between" || l == "in" || l == "like"
                    }
                    _ => false,
                };
                if follows {
                    self.match_word("not");
                    negated = true;
                }
            }
            if self.match_word("between") {
                let low = self.parse_add()?;
                self.expect_word("and")?;
                let high = self.parse_add()?;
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
                let pattern = self.parse_add()?;
                left = Self::checked_expr(Expr::Like {
                    expr: Box::new(left),
                    pattern: Box::new(pattern),
                    negated,
                })?;
                continue;
            }
            if let Some(op) = self.parse_cmp_op() {
                let right = self.parse_add()?;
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

    fn parse_add(&mut self) -> Result<Expr> {
        let mut left = self.parse_mul()?;
        loop {
            let op = if self.match_symbol(Sym::Plus) {
                BinaryOp::Add
            } else if self.match_symbol(Sym::Minus) {
                BinaryOp::Sub
            } else if self.match_symbol(Sym::Concat) {
                BinaryOp::Concat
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
        let mut left = self.parse_unary()?;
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
        } else if self.match_symbol(Sym::Plus) {
            self.nested(Self::parse_unary)
        } else {
            self.parse_primary()
        }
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
        Ok(Expr::Function {
            name,
            args,
            distinct,
        })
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
            | "unique"
            | "primary"
            | "key"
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
