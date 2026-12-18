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
    /// CASE [operand] WHEN .. THEN .. [ELSE ..] END
    Case(Option<Box<Expr>>, Vec<(Expr, Expr)>, Option<Box<Expr>>),
    /// Subquery skalar: (SELECT ...)
    Subquery(Box<Select>),
    /// x [NOT] IN (SELECT ...)
    InSubquery(Box<Expr>, Box<Select>, bool),
    /// [NOT] EXISTS (SELECT ...)
    Exists(Box<Select>, bool),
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
            Expr::Case(op, whens, els) => {
                if let Some(o) = op {
                    o.visit(f);
                }
                for (w, t) in whens {
                    w.visit(f);
                    t.visit(f);
                }
                if let Some(e) = els {
                    e.visit(f);
                }
            }
            Expr::InSubquery(e, _, _) => e.visit(f),
            _ => {}
        }
    }

    pub fn has_subquery(&self) -> bool {
        let mut found = false;
        self.visit(&mut |x| {
            if matches!(x, Expr::Subquery(_) | Expr::InSubquery(..) | Expr::Exists(..)) {
                found = true;
            }
        });
        found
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
            Expr::Case(op, whens, els) => {
                if let Some(o) = op {
                    o.rewrite(f);
                }
                for (w, t) in whens {
                    w.rewrite(f);
                    t.rewrite(f);
                }
                if let Some(e) = els {
                    e.rewrite(f);
                }
            }
            Expr::InSubquery(e, _, _) => e.rewrite(f),
            _ => {}
        }
        f(self);
    }
}

/// Kunjungi ekspresi termasuk isi subquery di dalamnya.
pub fn walk_expr_deep(e: &mut Expr, f: &mut dyn FnMut(&mut Expr)) {
    e.rewrite(&mut |x| {
        match x {
            Expr::Subquery(s) | Expr::Exists(s, _) | Expr::InSubquery(_, s, _) => {
                s.for_each_expr_mut(f)
            }
            _ => {}
        }
        f(x);
    });
}

fn items_walk(items: &mut [SelectItem], f: &mut dyn FnMut(&mut Expr)) {
    for it in items {
        if let SelectItem::Expr(e, _) = it {
            walk_expr_deep(e, f);
        }
    }
}

impl Select {
    pub fn for_each_expr_mut(&mut self, f: &mut dyn FnMut(&mut Expr)) {
        for (_, c) in &mut self.ctes {
            c.for_each_expr_mut(f);
        }
        if let Some(sq) = self.from_ref.as_mut().and_then(|r| r.subquery.as_mut()) {
            sq.for_each_expr_mut(f);
        }
        for j in &mut self.joins {
            if let Some(sq) = &mut j.table.subquery {
                sq.for_each_expr_mut(f);
            }
            if let Some(on) = &mut j.on {
                walk_expr_deep(on, f);
            }
        }
        items_walk(&mut self.items, f);
        for e in self
            .filter
            .iter_mut()
            .chain(self.having.iter_mut())
            .chain(self.limit.iter_mut())
            .chain(self.offset.iter_mut())
        {
            walk_expr_deep(e, f);
        }
        for e in &mut self.group_by {
            walk_expr_deep(e, f);
        }
        for o in &mut self.order_by {
            walk_expr_deep(&mut o.expr, f);
        }
        for (_, _, sq) in &mut self.set_ops {
            sq.for_each_expr_mut(f);
        }
    }

    /// Query satu tabel sederhana (tanpa JOIN/subquery/CTE/set-op)?
    pub fn is_simple(&self) -> bool {
        self.joins.is_empty()
            && self.ctes.is_empty()
            && self.set_ops.is_empty()
            && self.from_ref.as_ref().map_or(true, |r| r.subquery.is_none())
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ConflictAction {
    Nothing,
    /// DO UPDATE SET ... [WHERE ...]; kolom baris baru dirujuk sebagai excluded.kolom
    Update(Vec<(String, Expr)>, Option<Expr>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct OnConflict {
    /// Kolom target konflik (None = constraint unik mana pun).
    pub target: Option<String>,
    pub action: ConflictAction,
}

pub fn is_aggregate_name(name: &str) -> bool {
    matches!(
        name,
        "count" | "sum" | "min" | "max" | "avg" | "count_distinct" | "sum_distinct" | "avg_distinct"
            | "min_distinct" | "max_distinct" | "string_agg" | "group_concat" | "bool_and"
            | "bool_or" | "every"
    )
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
    /// alias.*
    QualifiedWildcard(String),
    Expr(Expr, Option<String>),
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum JoinKind {
    Inner,
    Left,
    Right,
    Full,
    Cross,
}

/// Sumber data di FROM/JOIN: tabel bernama atau subquery (derived table).
#[derive(Debug, Clone, PartialEq)]
pub struct TableRef {
    pub name: String,
    pub alias: Option<String>,
    pub subquery: Option<Box<Select>>,
}

impl TableRef {
    pub fn visible_name(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.name)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Join {
    pub kind: JoinKind,
    pub table: TableRef,
    pub on: Option<Expr>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SetOp {
    Union,
    Intersect,
    Except,
}

#[derive(Debug, Clone, PartialEq)]
pub struct OrderItem {
    pub expr: Expr,
    pub desc: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Select {
    pub distinct: bool,
    pub items: Vec<SelectItem>,
    /// Nama tabel utama (untuk query satu tabel sederhana).
    pub from: Option<String>,
    /// Detail sumber utama bila memakai alias/subquery.
    pub from_ref: Option<TableRef>,
    pub joins: Vec<Join>,
    /// WITH nama AS (SELECT ...)
    pub ctes: Vec<(String, Select)>,
    /// UNION/INTERSECT/EXCEPT [ALL]
    pub set_ops: Vec<(SetOp, bool, Select)>,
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
        /// INSERT INTO t SELECT ...
        select: Option<Box<Select>>,
        on_conflict: Option<OnConflict>,
        returning: Vec<SelectItem>,
    },
    Select(Select),
    Update {
        table: String,
        assignments: Vec<(String, Expr)>,
        filter: Option<Expr>,
        returning: Vec<SelectItem>,
    },
    Delete {
        table: String,
        filter: Option<Expr>,
        returning: Vec<SelectItem>,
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
    /// SAVEPOINT nama
    Savepoint(String),
    /// RELEASE [SAVEPOINT] nama
    ReleaseSavepoint(String),
    /// ROLLBACK TO [SAVEPOINT] nama
    RollbackTo(String),
    CreateUser {
        name: String,
        /// Password teks biasa, atau verifier "SCRAM-SHA-256$..." (dari WAL).
        password: Option<String>,
        superuser: bool,
        if_not_exists: bool,
    },
    AlterUser {
        name: String,
        password: Option<String>,
        superuser: Option<bool>,
        rename: Option<String>,
    },
    DropUser {
        name: String,
        if_exists: bool,
    },
    /// GRANT/REVOKE hak akses tabel. `tables` kosong = semua tabel.
    Grant {
        privs: u8,
        tables: Vec<String>,
        user: String,
        revoke: bool,
    },
}

/// Bit hak akses tabel.
pub const PRIV_SELECT: u8 = 1;
pub const PRIV_INSERT: u8 = 2;
pub const PRIV_UPDATE: u8 = 4;
pub const PRIV_DELETE: u8 = 8;
pub const PRIV_ALL: u8 = 15;

pub fn priv_names(p: u8) -> String {
    if p == PRIV_ALL {
        return "ALL".into();
    }
    let mut v = Vec::new();
    for (b, n) in [(PRIV_SELECT, "SELECT"), (PRIV_INSERT, "INSERT"), (PRIV_UPDATE, "UPDATE"), (PRIV_DELETE, "DELETE")] {
        if p & b != 0 {
            v.push(n);
        }
    }
    v.join(", ")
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
        match self {
            Statement::Insert {
                rows,
                returning,
                select,
                on_conflict,
                ..
            } => {
                for r in rows {
                    for e in r {
                        walk_expr_deep(e, f);
                    }
                }
                items_walk(returning, f);
                if let Some(s) = select {
                    s.for_each_expr_mut(f);
                }
                if let Some(OnConflict { action: ConflictAction::Update(a, w), .. }) = on_conflict {
                    for (_, e) in a {
                        walk_expr_deep(e, f);
                    }
                    if let Some(w) = w {
                        walk_expr_deep(w, f);
                    }
                }
            }
            Statement::Select(s) => s.for_each_expr_mut(f),
            Statement::Update {
                assignments,
                filter,
                returning,
                ..
            } => {
                for (_, e) in assignments {
                    walk_expr_deep(e, f);
                }
                if let Some(e) = filter {
                    walk_expr_deep(e, f);
                }
                items_walk(returning, f);
            }
            Statement::Delete { filter, returning, .. } => {
                if let Some(e) = filter {
                    walk_expr_deep(e, f);
                }
                items_walk(returning, f);
            }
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
            Expr::Case(op, whens, els) => {
                write!(f, "(CASE")?;
                if let Some(o) = op {
                    write!(f, " {}", o)?;
                }
                for (w, t) in whens {
                    write!(f, " WHEN {} THEN {}", w, t)?;
                }
                if let Some(e) = els {
                    write!(f, " ELSE {}", e)?;
                }
                write!(f, " END)")
            }
            Expr::Subquery(_) => write!(f, "(SELECT ...)"),
            Expr::InSubquery(e, _, neg) => {
                write!(f, "({} {}IN (SELECT ...))", e, if *neg { "NOT " } else { "" })
            }
            Expr::Exists(_, neg) => write!(f, "({}EXISTS (SELECT ...))", if *neg { "NOT " } else { "" }),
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
            Statement::CreateUser { name, password, superuser, .. } => {
                write!(f, "CREATE USER {}", quote_ident(name))?;
                if let Some(p) = password {
                    write!(f, " WITH PASSWORD {}", quote_str(p))?;
                }
                if *superuser {
                    write!(f, " SUPERUSER")?;
                }
                Ok(())
            }
            Statement::AlterUser { name, password, superuser, rename } => {
                if let Some(r) = rename {
                    return write!(f, "ALTER USER {} RENAME TO {}", quote_ident(name), quote_ident(r));
                }
                write!(f, "ALTER USER {}", quote_ident(name))?;
                if let Some(p) = password {
                    write!(f, " WITH PASSWORD {}", quote_str(p))?;
                }
                match superuser {
                    Some(true) => write!(f, " SUPERUSER"),
                    Some(false) => write!(f, " NOSUPERUSER"),
                    None => Ok(()),
                }
            }
            Statement::DropUser { name, .. } => write!(f, "DROP USER {}", quote_ident(name)),
            Statement::Grant { privs, tables, user, revoke } => {
                let on = if tables.is_empty() {
                    "ALL TABLES IN SCHEMA public".to_string()
                } else {
                    tables.iter().map(|t| quote_ident(t)).collect::<Vec<_>>().join(", ")
                };
                if *revoke {
                    write!(f, "REVOKE {} ON {} FROM {}", priv_names(*privs), on, quote_ident(user))
                } else {
                    write!(f, "GRANT {} ON {} TO {}", priv_names(*privs), on, quote_ident(user))
                }
            }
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
                ..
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
            Statement::Delete { table, filter, .. } => {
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
