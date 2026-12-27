//! Abstract syntax tree for the SQL dialect.

use crate::value::{DataType, Value};

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    CreateTable {
        name: String,
        if_not_exists: bool,
        columns: Vec<ColumnDef>,
        temporary: bool,
    },
    CreateConstrainedTable {
        name: String,
        if_not_exists: bool,
        columns: Vec<ColumnDef>,
        constraints: Vec<TableConstraint>,
        temporary: bool,
    },
    /// `CREATE [TEMP] TABLE name AS SELECT ...`.
    CreateTableAs {
        name: String,
        if_not_exists: bool,
        temporary: bool,
        query: Box<Statement>,
    },
    DropTable {
        name: String,
        if_exists: bool,
    },
    CreateView {
        name: String,
        if_not_exists: bool,
        columns: Vec<String>,
        query: Box<Statement>,
    },
    DropView {
        name: String,
        if_exists: bool,
    },
    /// Introspection or setter statement such as `PRAGMA table_info(t)` or `PRAGMA foreign_keys = OFF`.
    Pragma {
        name: String,
        argument: Option<Value>,
    },
    /// `ANALYZE [table]`: compute and persist table/index statistics.
    Analyze {
        table: Option<String>,
    },
    /// `EXPLAIN [QUERY PLAN] statement`: describe the chosen access path.
    Explain {
        query_plan: bool,
        statement: Box<Statement>,
    },
    CreateTrigger {
        name: String,
        if_not_exists: bool,
        timing: TriggerTiming,
        event: TriggerEvent,
        table: String,
        when: Option<Expr>,
        body: Vec<Statement>,
    },
    DropTrigger {
        name: String,
        if_exists: bool,
    },
    Attach {
        path: String,
        name: String,
    },
    Detach {
        name: String,
    },
    CreateIndex {
        name: String,
        table: String,
        /// Plain column names when the indexed keys are simple columns.
        columns: Vec<String>,
        /// Indexed expressions, in key order (empty for legacy AST callers).
        keys: Vec<Expr>,
        /// Optional partial-index predicate.
        where_clause: Option<Expr>,
        unique: bool,
        if_not_exists: bool,
    },
    DropIndex {
        name: String,
        table: Option<String>,
        if_exists: bool,
    },
    AlterTable {
        name: String,
        action: AlterTableAction,
    },
    Insert {
        table: String,
        columns: Vec<String>,
        rows: Vec<Vec<Expr>>,
        or_conflict: Option<ConflictAlgorithm>,
        on_conflict: Option<OnConflict>,
        returning: Vec<SelectItem>,
    },
    InsertSelect {
        table: String,
        columns: Vec<String>,
        query: Box<Statement>,
        or_conflict: Option<ConflictAlgorithm>,
        on_conflict: Option<OnConflict>,
        returning: Vec<SelectItem>,
    },
    Select(Box<Select>),
    CompoundSelect(Box<CompoundSelect>),
    /// A nonlateral derived source: retain lexical tables but hide outer rows.
    /// Used inside generated WITH definitions without changing CTE struct literals.
    Derived(Box<Statement>),
    /// Nonrecursive lexical query definitions. Derived sources are represented
    /// as definitions with generated, collision-free internal names and a
    /// `Derived` query wrapper.
    With {
        ctes: Vec<CommonTableExpr>,
        body: Box<Statement>,
    },
    /// WITH RECURSIVE: a CTE whose compound body references itself iterates
    /// from its base arm until no new rows are produced.
    WithRecursive {
        ctes: Vec<CommonTableExpr>,
        body: Box<Statement>,
    },
    Update {
        table: String,
        alias: Option<String>,
        assignments: Vec<(String, Expr)>,
        from: Option<TableRef>,
        where_clause: Option<Expr>,
        order_by: Vec<OrderBy>,
        limit: Option<Expr>,
        offset: Option<Expr>,
        returning: Vec<SelectItem>,
    },
    Delete {
        table: String,
        where_clause: Option<Expr>,
        order_by: Vec<OrderBy>,
        limit: Option<Expr>,
        offset: Option<Expr>,
        returning: Vec<SelectItem>,
    },
    /// Standalone VALUES list, usable as a query or derived table source.
    Values {
        rows: Vec<Vec<Expr>>,
        order_by: Vec<OrderBy>,
        limit: Option<Expr>,
        offset: Option<Expr>,
    },
    Begin,
    Commit,
    Rollback,
    Savepoint(String),
    ReleaseSavepoint(String),
    RollbackTo(String),
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterTableAction {
    RenameTo(String),
    RenameColumn {
        old_name: String,
        new_name: String,
    },
    AddColumn(ColumnDef),
    DropColumn(String),
    AddConstrainedColumn {
        column: ColumnDef,
        constraints: Vec<TableConstraint>,
    },
    AddConstraint(TableConstraint),
    DropConstraint(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Collation {
    #[default]
    Binary,
    NoCase,
    RTrim,
}
impl Collation {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "binary" => Some(Self::Binary),
            "nocase" => Some(Self::NoCase),
            "rtrim" => Some(Self::RTrim),
            _ => None,
        }
    }
    pub fn name(self) -> &'static str {
        match self {
            Self::Binary => "BINARY",
            Self::NoCase => "NOCASE",
            Self::RTrim => "RTRIM",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub data_type: DataType,
    pub not_null: bool,
    pub primary_key: bool,
    pub unique: bool,
    pub default: Option<Value>,
    /// `INTEGER PRIMARY KEY AUTOINCREMENT`: omitted/NULL keys take a fresh
    /// counter value that is never reused.
    pub autoincrement: bool,
    /// Optional declared column collation (`None` means default BINARY).
    pub collation: Option<Collation>,
    /// Hidden virtual-table column, excluded from `*` expansion but addressable
    /// by name (used by JSON table-valued functions).
    pub hidden: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictAlgorithm {
    Rollback,
    Abort,
    Fail,
    Ignore,
    Replace,
}

#[derive(Debug, Clone, PartialEq)]
pub enum OnConflictAction {
    Nothing,
    Update {
        assignments: Vec<(String, Expr)>,
        where_clause: Option<Expr>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct OnConflict {
    /// Empty when the clause has no parenthesized target (`DO NOTHING`).
    pub target: Vec<String>,
    pub action: OnConflictAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForeignKeyAction {
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

#[derive(Debug, Clone, PartialEq)]
pub enum TableConstraint {
    PrimaryKey {
        columns: Vec<String>,
    },
    Unique {
        columns: Vec<String>,
    },
    Check {
        expr: Expr,
    },
    ForeignKey {
        columns: Vec<String>,
        referenced_table: String,
        referenced_columns: Vec<String>,
        on_delete: ForeignKeyAction,
        on_update: ForeignKeyAction,
    },
    Named {
        name: String,
        constraint: Box<TableConstraint>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    pub distinct: bool,
    pub projections: Vec<SelectItem>,
    pub from: Option<TableRef>,
    pub where_clause: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderBy>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
}

/// Flat, left-to-right UNION chain with one global result tail.
#[derive(Debug, Clone, PartialEq)]
pub struct CompoundSelect {
    pub operands: Vec<Select>,
    pub operators: Vec<CompoundOperator>,
    pub order_by: Vec<OrderBy>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CommonTableExpr {
    pub name: String,
    pub columns: Vec<String>,
    pub query: Box<Statement>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CompoundOperator {
    Union,
    UnionAll,
    Intersect,
    IntersectAll,
    Except,
    ExceptAll,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Star,
    QualifiedStar(String),
    Expr { expr: Expr, alias: Option<String> },
}

#[derive(Debug, Clone, PartialEq)]
pub struct TableRef {
    pub name: String,
    /// Table-valued function arguments. None refers to a named relation.
    pub arguments: Option<Vec<Expr>>,
    pub alias: Option<String>,
    pub joins: Vec<Join>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JoinKind {
    Inner,
    Left,
    Cross,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    pub kind: JoinKind,
    pub table: String,
    /// Function arguments can refer to columns to the left of this join.
    pub arguments: Option<Vec<Expr>>,
    pub alias: Option<String>,
    pub on: Option<Expr>,
    pub natural: bool,
    pub using: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderBy {
    pub expr: Expr,
    pub desc: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnaryOp {
    Neg,
    Not,
    /// `~expr`: bitwise NOT on a 64-bit signed integer.
    BitNot,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BinaryOp {
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Concat,
    JsonArrow,
    JsonArrowText,
    Eq,
    Neq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
    /// Bitwise AND (`&`).
    BitAnd,
    /// Bitwise OR (`|`).
    BitOr,
    /// Left shift (`<<`).
    Shl,
    /// Arithmetic right shift (`>>`).
    Shr,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    ScalarSubquery(Box<Statement>),
    Exists(Box<Statement>),
    InSubquery {
        expr: Box<Expr>,
        query: Box<Statement>,
        negated: bool,
    },
    Parameter(Parameter),
    Literal(Value),
    Column {
        table: Option<String>,
        name: String,
    },
    Star,
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        left: Box<Expr>,
        op: BinaryOp,
        right: Box<Expr>,
    },
    Function {
        name: String,
        args: Vec<Expr>,
        distinct: bool,
        /// Optional `FILTER (WHERE expr)` clause on aggregates.
        filter: Option<Box<Expr>>,
    },
    Window(Box<WindowExpr>),
    IsNull {
        expr: Box<Expr>,
        negated: bool,
    },
    Between {
        expr: Box<Expr>,
        low: Box<Expr>,
        high: Box<Expr>,
        negated: bool,
    },
    InList {
        expr: Box<Expr>,
        list: Vec<Expr>,
        negated: bool,
    },
    Like {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        negated: bool,
    },
    /// Case-sensitive `GLOB` / `NOT GLOB` wildcard match.
    Glob {
        expr: Box<Expr>,
        pattern: Box<Expr>,
        negated: bool,
    },
    /// Null-safe equality `left IS [NOT] right` (values, not only NULL).
    Is {
        left: Box<Expr>,
        right: Box<Expr>,
        negated: bool,
    },
    Case {
        operand: Option<Box<Expr>>,
        branches: Vec<(Expr, Expr)>,
        else_expr: Option<Box<Expr>>,
    },
    Cast {
        expr: Box<Expr>,
        to: DataType,
    },
    /// Postfix `COLLATE name`: changes comparison/order collation only.
    Collate {
        expr: Box<Expr>,
        collation: Collation,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerTiming {
    Before,
    After,
    InsteadOf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TriggerEvent {
    Insert,
    /// Empty columns list matches every column.
    Update(Vec<String>),
    Delete,
}

/// A window function call with its OVER clause.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowExpr {
    pub name: String,
    pub args: Vec<Expr>,
    pub distinct: bool,
    pub filter: Option<Box<Expr>>,
    pub partition_by: Vec<Expr>,
    pub order_by: Vec<OrderBy>,
    pub frame: Option<WindowFrame>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowFrameUnits {
    Rows,
    Range,
    Groups,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowFrameExclude {
    NoOthers,
    CurrentRow,
    Group,
    Ties,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowFrameBound {
    UnboundedPreceding,
    Preceding(i64),
    CurrentRow,
    Following(i64),
    UnboundedFollowing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowFrame {
    pub units: WindowFrameUnits,
    pub start: WindowFrameBound,
    pub end: WindowFrameBound,
    pub exclude: WindowFrameExclude,
}

/// A canonical one-based slot, with occurrence spelling retained for labels.
#[derive(Debug, Clone)]
pub struct Parameter {
    pub slot: usize,
    pub spelling: String,
}
impl PartialEq for Parameter {
    fn eq(&self, other: &Self) -> bool {
        self.slot == other.slot
    }
}
