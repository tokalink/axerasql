//! AST (Abstract Syntax Tree) hasil parsing SQL, plus konversi balik ke SQL
//! (dipakai oleh write-ahead log).

use crate::value::{float_to_text, DataType, Value};
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BinOp {
    Eq,
    Neq,
    Lt,
    Le,
    Gt,
    Ge,
    And,
    Or,
    Add,
    Sub,
    Mul,
    Div,
    Mod,
    Concat,
}

impl BinOp {
    pub fn is_comparison(self) -> bool {
        matches!(
            self,
            BinOp::Eq | BinOp::Neq | BinOp::Lt | BinOp::Le | BinOp::Gt | BinOp::Ge
        )
    }
    pub fn sql(self) -> &'static str {
        match self {
            BinOp::Eq => "=",
            BinOp::Neq => "<>",
            BinOp::Lt => "<",
            BinOp::Le => "<=",
            BinOp::Gt => ">",
            BinOp::Ge => ">=",
            BinOp::And => "AND",
            BinOp::Or => "OR",
            BinOp::Add => "+",
            BinOp::Sub => "-",
            BinOp::Mul => "*",
            BinOp::Div => "/",
            BinOp::Mod => "%",
            BinOp::Concat => "||",
        }
    }
    /// Operator kebalikan saat posisi operand ditukar (5 < x  ==>  x > 5).
    pub fn flip(self) -> BinOp {
        match self {
            BinOp::Lt => BinOp::Gt,
            BinOp::Le => BinOp::Ge,
            BinOp::Gt => BinOp::Lt,
            BinOp::Ge => BinOp::Le,
            o => o,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Expr {
    Literal(Value),
    Column(String),
    /// Kolom yang sudah di-resolve ke posisi (dipakai internal oleh executor).
    ColumnIdx(usize),
    Param(usize),
    Binary(Box<Expr>, BinOp, Box<Expr>),
    Neg(Box<Expr>),
    Not(Box<Expr>),
    IsNull(Box<Expr>, bool),
    InList(Box<Expr>, Vec<Expr>, bool),
    Like(Box<Expr>, Box<Expr>, bool),
    Function(String, Vec<Expr>),
    CountStar,
    Cast(Box<Expr>, DataType),
}

impl Expr {
    /// Kunjungi setiap node (pre-order).
    pub fn visit(&self, f: &mut dyn FnMut(&Expr)) {
        f(self);
        match self {
            Expr::Binary(l, _, r) | Expr::Like(l, r, _) => {
                l.visit(f);
                r.visit(f);
            }
            Expr::Neg(e) | Expr::Not(e) | Expr::IsNull(e, _) | Expr::Cast(e, _) => e.visit(f),
            Expr::InList(e, list, _) => {
                e.visit(f);
                for x in list {
                    x.visit(f);
                }
            }
            Expr::Function(_, args) => {
                for x in args {
                    x.visit(f);
                }
            }
            _ => {}
        }
    }

    /// Ubah setiap node (post-order).
    pub fn rewrite(&mut self, f: &mut dyn FnMut(&mut Expr)) {
        match self {
            Expr::Binary(l, _, r) | Expr::Like(l, r, _) => {
                l.rewrite(f);
                r.rewrite(f);
            }
            Expr::Neg(e) | Expr::Not(e) | Expr::IsNull(e, _) | Expr::Cast(e, _) => e.rewrite(f),
            Expr::InList(e, list, _) => {
                e.rewrite(f);
                for x in list {
                    x.rewrite(f);
                }
            }
            Expr::Function(_, args) => {
                for x in args {
                    x.rewrite(f);
                }
            }
            _ => {}
        }
        f(self);
    }
}

pub fn is_aggregate_name(name: &str) -> bool {
    matches!(name, "count" | "sum" | "min" | "max" | "avg")
}

#[derive(Debug, Clone, PartialEq)]
pub struct ColumnDef {
    pub name: String,
    pub dtype: DataType,
    pub not_null: bool,
    pub primary_key: bool,
    pub auto_increment: bool,
    pub unique: bool,
    pub default: Option<Expr>,
    pub check: Option<Expr>,
    /// FOREIGN KEY: (tabel induk, kolom induk; None = primary key induk)
    pub references: Option<(String, Option<String>)>,
}

impl ColumnDef {
    pub fn new(name: String, dtype: DataType) -> ColumnDef {
        ColumnDef {
            name,
            dtype,
            not_null: false,
            primary_key: false,
            auto_increment: false,
            unique: false,
            default: None,
            check: None,
            references: None,
        }
    }
}

impl fmt::Display for ColumnDef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let c = self;
        let ty = if c.auto_increment { "BIGSERIAL".to_string() } else { c.dtype.sql_name() };
        write!(f, "{} {}", quote_ident(&c.name), ty)?;
        if c.not_null && !c.primary_key {
            write!(f, " NOT NULL")?;
        }
        if c.primary_key {
            write!(f, " PRIMARY KEY")?;
        }
        if c.unique {
            write!(f, " UNIQUE")?;
        }
        if let Some(d) = &c.default {
            write!(f, " DEFAULT {}", d)?;
        }
        if let Some(ch) = &c.check {
            write!(f, " CHECK ({})", ch)?;
        }
        if let Some((t, col)) = &c.references {
            write!(f, " REFERENCES {}", quote_ident(t))?;
            if let Some(col) = col {
                write!(f, " ({})", quote_ident(col))?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum AlterAction {
    AddColumn(ColumnDef, bool),
    DropColumn(String, bool),
    RenameColumn(String, String),
    RenameTable(String),
    SetDefault(String, Option<Expr>),
    SetNotNull(String, bool),
    AlterType(String, DataType),
    AddCheck(Option<String>, Expr),
    AddUnique(Option<String>, String),
    AddForeignKey(String, String, Option<String>),
    DropConstraint(String, bool),
}

#[derive(Debug, Clone, PartialEq)]
pub enum SelectItem {
    Wildcard,
    Expr(Expr, Option<String>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderItem {
    pub expr: Expr,
    pub desc: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    pub items: Vec<SelectItem>,
    pub from: Option<String>,
    pub filter: Option<Expr>,
    pub group_by: Vec<Expr>,
    pub having: Option<Expr>,
    pub order_by: Vec<OrderItem>,
    pub limit: Option<Expr>,
    pub offset: Option<Expr>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    CreateTable {
        name: String,
        columns: Vec<ColumnDef>,
        /// CHECK tingkat tabel: (nama constraint, ekspresi)
        checks: Vec<(String, Expr)>,
        if_not_exists: bool,
    },
    DropTable {
        name: String,
        if_exists: bool,
    },
    CreateIndex {
        name: String,
        table: String,
        column: String,
        if_not_exists: bool,
        unique: bool,
    },
    AlterTable {
        table: String,
        action: AlterAction,
    },
    Truncate(String),
    DropIndex {
        name: String,
        if_exists: bool,
    },
    Insert {
        table: String,
        columns: Option<Vec<String>>,
        rows: Vec<Vec<Expr>>,
        returning: Vec<SelectItem>,
    },
    Select(Select),
    Update {
        table: String,
        assignments: Vec<(String, Expr)>,
        filter: Option<Expr>,
    },
    Delete {
        table: String,
        filter: Option<Expr>,
    },
    Begin,
    Commit,
    Rollback,
    Set,
    ShowTables,
    /// SHOW <parameter>, mis. SHOW search_path
    Show(String),
    /// Query katalog (pg_catalog / information_schema) yang belum didukung penuh:
    /// dijawab dengan hasil kosong berkolom ini agar tool GUI tidak error.
    Catalog {
        sql: String,
        columns: Vec<String>,
    },
    Checkpoint,
    Deallocate(Option<String>),
}

impl Statement {
    pub fn is_read_only(&self) -> bool {
        matches!(
            self,
            Statement::Select(_)
                | Statement::Set
                | Statement::ShowTables
                | Statement::Show(_)
                | Statement::Catalog { .. }
                | Statement::Deallocate(_)
        )
    }

    pub fn for_each_expr_mut(&mut self, f: &mut dyn FnMut(&mut Expr)) {
        let items_mut = |items: &mut Vec<SelectItem>, f: &mut dyn FnMut(&mut Expr)| {
            for it in items {
                if let SelectItem::Expr(e, _) = it {
                    e.rewrite(f);
                }
            }
        };
        match self {
            Statement::Insert {
                rows, returning, ..
            } => {
                for r in rows {
                    for e in r {
                        e.rewrite(f);
                    }
                }
                items_mut(returning, f);
            }
            Statement::Select(s) => {
                items_mut(&mut s.items, f);
                for e in s
                    .filter
                    .iter_mut()
                    .chain(s.limit.iter_mut())
                    .chain(s.offset.iter_mut())
                {
                    e.rewrite(f);
                }
                for e in &mut s.group_by {
                    e.rewrite(f);
                }
                for o in &mut s.order_by {
                    o.expr.rewrite(f);
                }
            }
            Statement::Update {
                assignments,
                filter,
                ..
            } => {
                for (_, e) in assignments {
                    e.rewrite(f);
                }
                if let Some(e) = filter {
                    e.rewrite(f);
                }
            }
            Statement::Delete {
                filter: Some(e), ..
            } => e.rewrite(f),
            _ => {}
        }
    }

    /// Jumlah parameter ($n) tertinggi yang dipakai.
    pub fn max_param(&self) -> usize {
        let mut max = 0;
        let mut c = self.clone();
        c.for_each_expr_mut(&mut |e| {
            if let Expr::Param(n) = e {
                max = max.max(*n);
            }
        });
        max
    }

    /// Ganti $n dengan nilai literal (aman dari SQL injection karena di level AST).
    pub fn bind_params(&self, params: &[Value]) -> Result<Statement, String> {
        let mut s = self.clone();
        let mut err = None;
        s.for_each_expr_mut(&mut |e| {
            if let Expr::Param(n) = e {
                match params.get(*n - 1) {
                    Some(v) => *e = Expr::Literal(v.clone()),
                    None => err = Some(format!("parameter ${} tidak diberikan", n)),
                }
            }
        });
        match err {
            Some(e) => Err(e),
            None => Ok(s),
        }
    }
}

// ---------------------------------------------------------------------------
// Konversi kembali ke SQL
// ---------------------------------------------------------------------------

pub fn quote_ident(s: &str) -> String {
    format!("\"{}\"", s.replace('"', "\"\""))
}

pub fn quote_str(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

impl fmt::Display for Expr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Expr::Literal(v) => match v {
                Value::Null => write!(f, "NULL"),
                Value::Int(i) if *i < 0 => write!(f, "({})", i),
                Value::Int(i) => write!(f, "{}", i),
                Value::Float(x) if x.is_finite() => {
                    if *x < 0.0 {
                        write!(f, "({:?})", x)
                    } else {
                        write!(f, "{:?}", x)
                    }
                }
                Value::Float(x) => write!(
                    f,
                    "CAST({} AS DOUBLE PRECISION)",
                    quote_str(&float_to_text(*x))
                ),
                Value::Text(s) => write!(f, "{}", quote_str(s)),
                Value::Bool(b) => write!(f, "{}", if *b { "TRUE" } else { "FALSE" }),
                Value::Decimal(d) if d.m < 0 => write!(f, "({})", d),
                Value::Decimal(d) if d.s == 0 => write!(f, "CAST('{}' AS NUMERIC)", d),
                Value::Decimal(d) => write!(f, "{}", d),
                Value::Date(_) => write!(f, "CAST({} AS DATE)", quote_str(&v.to_text().unwrap())),
                Value::Timestamp(_) => {
                    write!(f, "CAST({} AS TIMESTAMP)", quote_str(&v.to_text().unwrap()))
                }
                Value::Interval(_) => {
                    write!(f, "CAST({} AS INTERVAL)", quote_str(&v.to_text().unwrap()))
                }
            },
            Expr::Column(c) => write!(f, "{}", quote_ident(c)),
            Expr::ColumnIdx(i) => write!(f, "#{}", i),
            Expr::Param(n) => write!(f, "${}", n),
            Expr::Binary(l, op, r) => write!(f, "({} {} {})", l, op.sql(), r),
            Expr::Neg(e) => write!(f, "(- {})", e),
            Expr::Not(e) => write!(f, "(NOT {})", e),
            Expr::IsNull(e, neg) => write!(f, "({} IS {}NULL)", e, if *neg { "NOT " } else { "" }),
            Expr::InList(e, list, neg) => {
                write!(f, "({} {}IN (", e, if *neg { "NOT " } else { "" })?;
                for (i, x) in list.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", x)?;
                }
                write!(f, "))")
            }
            Expr::Like(l, r, neg) => {
                write!(f, "({} {}LIKE {})", l, if *neg { "NOT " } else { "" }, r)
            }
            Expr::Function(name, args) => {
                write!(f, "{}(", name)?;
                for (i, x) in args.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", x)?;
                }
                write!(f, ")")
            }
            Expr::CountStar => write!(f, "count(*)"),
            Expr::Cast(e, t) => write!(f, "CAST({} AS {})", e, t.sql_name()),
        }
    }
}

impl fmt::Display for Statement {
    /// Hanya statement yang mengubah data yang perlu dikonversi (untuk WAL).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Statement::CreateTable { name, columns, checks, .. } => {
                write!(f, "CREATE TABLE {} (", quote_ident(name))?;
                for (i, c) in columns.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", c)?;
                }
                for (n, e) in checks {
                    write!(f, ", CONSTRAINT {} CHECK ({})", quote_ident(n), e)?;
                }
                write!(f, ")")
            }
            Statement::Truncate(t) => write!(f, "TRUNCATE {}", quote_ident(t)),
            Statement::AlterTable { table, action } => {
                write!(f, "ALTER TABLE {} ", quote_ident(table))?;
                match action {
                    AlterAction::AddColumn(c, _) => write!(f, "ADD COLUMN {}", c),
                    AlterAction::DropColumn(c, _) => write!(f, "DROP COLUMN {}", quote_ident(c)),
                    AlterAction::RenameColumn(a, b) => {
                        write!(f, "RENAME COLUMN {} TO {}", quote_ident(a), quote_ident(b))
                    }
                    AlterAction::RenameTable(n) => write!(f, "RENAME TO {}", quote_ident(n)),
                    AlterAction::SetDefault(c, Some(e)) => {
                        write!(f, "ALTER COLUMN {} SET DEFAULT {}", quote_ident(c), e)
                    }
                    AlterAction::SetDefault(c, None) => {
                        write!(f, "ALTER COLUMN {} DROP DEFAULT", quote_ident(c))
                    }
                    AlterAction::SetNotNull(c, nn) => write!(
                        f,
                        "ALTER COLUMN {} {} NOT NULL",
                        quote_ident(c),
                        if *nn { "SET" } else { "DROP" }
                    ),
                    AlterAction::AlterType(c, t) => {
                        write!(f, "ALTER COLUMN {} TYPE {}", quote_ident(c), t.sql_name())
                    }
                    AlterAction::AddCheck(n, e) => match n {
                        Some(n) => write!(f, "ADD CONSTRAINT {} CHECK ({})", quote_ident(n), e),
                        None => write!(f, "ADD CHECK ({})", e),
                    },
                    AlterAction::AddUnique(n, c) => match n {
                        Some(n) => write!(f, "ADD CONSTRAINT {} UNIQUE ({})", quote_ident(n), quote_ident(c)),
                        None => write!(f, "ADD UNIQUE ({})", quote_ident(c)),
                    },
                    AlterAction::AddForeignKey(c, t, pc) => {
                        write!(f, "ADD FOREIGN KEY ({}) REFERENCES {}", quote_ident(c), quote_ident(t))?;
                        if let Some(pc) = pc {
                            write!(f, " ({})", quote_ident(pc))?;
                        }
                        Ok(())
                    }
                    AlterAction::DropConstraint(n, _) => {
                        write!(f, "DROP CONSTRAINT {}", quote_ident(n))
                    }
                }
            }
            Statement::DropTable { name, .. } => write!(f, "DROP TABLE {}", quote_ident(name)),
            Statement::CreateIndex {
                name,
                table,
                column,
                unique,
                if_not_exists,
            } => write!(
                f,
                "CREATE {}INDEX {}{} ON {} ({})",
                if *unique { "UNIQUE " } else { "" },
                if *if_not_exists { "IF NOT EXISTS " } else { "" },
                quote_ident(name),
                quote_ident(table),
                quote_ident(column)
            ),
            Statement::DropIndex { name, .. } => write!(f, "DROP INDEX {}", quote_ident(name)),
            Statement::Insert {
                table,
                columns,
                rows,
                ..
            } => {
                write!(f, "INSERT INTO {}", quote_ident(table))?;
                if let Some(cols) = columns {
                    let c: Vec<String> = cols.iter().map(|c| quote_ident(c)).collect();
                    write!(f, " ({})", c.join(", "))?;
                }
                write!(f, " VALUES ")?;
                for (i, r) in rows.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    let vals: Vec<String> = r.iter().map(|e| e.to_string()).collect();
                    write!(f, "({})", vals.join(", "))?;
                }
                Ok(())
            }
            Statement::Update {
                table,
                assignments,
                filter,
            } => {
                write!(f, "UPDATE {} SET ", quote_ident(table))?;
                let a: Vec<String> = assignments
                    .iter()
                    .map(|(c, e)| format!("{} = {}", quote_ident(c), e))
                    .collect();
                write!(f, "{}", a.join(", "))?;
                if let Some(w) = filter {
                    write!(f, " WHERE {}", w)?;
                }
                Ok(())
            }
            Statement::Delete { table, filter } => {
                write!(f, "DELETE FROM {}", quote_ident(table))?;
                if let Some(w) = filter {
                    write!(f, " WHERE {}", w)?;
                }
                Ok(())
            }
            other => write!(f, "/* {:?} */", other),
        }
    }
}
