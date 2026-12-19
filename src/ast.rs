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
    /// Keanggotaan himpunan hash hasil subquery (dibentuk executor, tidak pernah disimpan).
    InSet(Box<Expr>, std::sync::Arc<KeySet>, bool),
}

/// Himpunan kunci untuk `Expr::InSet`.
#[derive(Debug, PartialEq)]
pub struct KeySet {
    pub keys: std::collections::HashSet<crate::value::Key>,
    /// subquery menghasilkan NULL (semantik IN: hasil NULL bila tidak ketemu)
    pub has_null: bool,
    /// semantik EXISTS: NULL di kiri = tidak ada pasangan (false), bukan NULL
    pub exists: bool,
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
            Expr::Neg(e) | Expr::Not(e) | Expr::IsNull(e, _) | Expr::Cast(e, _) | Expr::InSet(e, _, _) => e.visit(f),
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
            Expr::Neg(e) | Expr::Not(e) | Expr::IsNull(e, _) | Expr::Cast(e, _) | Expr::InSet(e, _, _) => e.rewrite(f),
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
    pub target: Option<Vec<String>>,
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

/// Aksi FOREIGN KEY saat baris induk dihapus/diubah.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FkAction {
    #[default]
    NoAction,
    Restrict,
    Cascade,
    SetNull,
    SetDefault,
}

impl FkAction {
    pub fn sql(self) -> &'static str {
        match self {
            FkAction::NoAction => "NO ACTION",
            FkAction::Restrict => "RESTRICT",
            FkAction::Cascade => "CASCADE",
            FkAction::SetNull => "SET NULL",
            FkAction::SetDefault => "SET DEFAULT",
        }
    }
}

/// [ON DELETE, ON UPDATE]
pub type FkActions = [FkAction; 2];

/// Teks " ON DELETE x ON UPDATE y" (hanya yang bukan NO ACTION).
pub fn fk_actions_sql(a: &FkActions) -> String {
    let mut s = String::new();
    if a[0] != FkAction::NoAction {
        s.push_str(" ON DELETE ");
        s.push_str(a[0].sql());
    }
    if a[1] != FkAction::NoAction {
        s.push_str(" ON UPDATE ");
        s.push_str(a[1].sql());
    }
    s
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
    pub fk_actions: FkActions,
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
            fk_actions: Default::default(),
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
            write!(f, "{}", fk_actions_sql(&c.fk_actions))?;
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
    AddUnique(Option<String>, Vec<String>),
    AddForeignKey(String, String, Option<String>, FkActions),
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

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum KeyKind {
    Primary,
    Unique,
    Index,
}

#[derive(Debug, Clone, PartialEq)]
pub struct KeyDef {
    pub name: Option<String>,
    pub columns: Vec<String>,
    pub kind: KeyKind,
}

impl fmt::Display for KeyDef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cols: Vec<String> = self.columns.iter().map(|c| quote_ident(c)).collect();
        if let (Some(n), true) = (&self.name, self.kind != KeyKind::Index) {
            write!(f, "CONSTRAINT {} ", quote_ident(n))?;
        }
        match self.kind {
            KeyKind::Primary => write!(f, "PRIMARY KEY ({})", cols.join(", ")),
            KeyKind::Unique => write!(f, "UNIQUE ({})", cols.join(", ")),
            KeyKind::Index => match &self.name {
                Some(n) => write!(f, "INDEX {} ({})", quote_ident(n), cols.join(", ")),
                None => write!(f, "INDEX ({})", cols.join(", ")),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Statement {
    CreateTable {
        name: String,
        columns: Vec<ColumnDef>,
        /// CHECK tingkat tabel: (nama constraint, ekspresi)
        checks: Vec<(String, Expr)>,
        /// PRIMARY KEY/UNIQUE/INDEX tingkat tabel (multi-kolom atau bernama)
        keys: Vec<KeyDef>,
        if_not_exists: bool,
    },
    DropTable {
        name: String,
        if_exists: bool,
    },
    CreateView {
        name: String,
        columns: Vec<String>,
        query: Box<Select>,
        or_replace: bool,
    },
    DropView {
        name: String,
        if_exists: bool,
    },
    CreateIndex {
        name: String,
        table: String,
        columns: Vec<String>,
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
            Expr::InSet(e, s, neg) => {
                write!(f, "({} {}IN (/* {} nilai */))", e, if *neg { "NOT " } else { "" }, s.keys.len())
            }
            Expr::Function(name, args) if name == "__window" => fmt_window(f, args),
            Expr::Function(name, args) if name == "__sysvar" || name == "__uservar" => {
                let v = match args.first() {
                    Some(Expr::Literal(Value::Text(v))) => v.as_str(),
                    _ => "",
                };
                write!(f, "{}{}", if name == "__sysvar" { "@@" } else { "@" }, v)
            }
            Expr::Function(name, args) if name == "__distinct_from" && args.len() == 2 => {
                write!(f, "({} IS DISTINCT FROM {})", args[0], args[1])
            }
            Expr::Function(name, args) if name == "default" && args.is_empty() => write!(f, "DEFAULT"),
            Expr::Function(name, args) if name.ends_with("_distinct") && args.len() == 1 => {
                write!(f, "{}(DISTINCT {})", name.trim_end_matches("_distinct"), args[0])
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
            Expr::Subquery(q) => write!(f, "({})", q),
            Expr::InSubquery(e, q, neg) => {
                write!(f, "({} {}IN ({}))", e, if *neg { "NOT " } else { "" }, q)
            }
            Expr::Exists(q, neg) => write!(f, "({}EXISTS ({}))", if *neg { "NOT " } else { "" }, q),
        }
    }
}

fn fmt_window(f: &mut fmt::Formatter<'_>, a: &[Expr]) -> fmt::Result {
    let int = |e: Option<&Expr>| match e {
        Some(Expr::Literal(Value::Int(n))) => *n as usize,
        _ => 0,
    };
    let name = match a.first() {
        Some(Expr::Literal(Value::Text(n))) => n.as_str(),
        _ => "?",
    };
    let frame = int(a.get(1));
    let na = int(a.get(2));
    let mut p = 3;
    if name == "count_star" {
        write!(f, "count(*)")?;
    } else {
        write!(f, "{}(", name)?;
        for (i, x) in a[p..p + na].iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{}", x)?;
        }
        write!(f, ")")?;
    }
    p += na;
    let np = int(a.get(p));
    p += 1;
    write!(f, " OVER (")?;
    if np > 0 {
        write!(f, "PARTITION BY ")?;
        for (i, x) in a[p..p + np].iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{}", x)?;
        }
    }
    p += np;
    let no = int(a.get(p));
    p += 1;
    if no > 0 {
        write!(f, "{}ORDER BY ", if np > 0 { " " } else { "" })?;
        for k in 0..no {
            if k > 0 {
                write!(f, ", ")?;
            }
            write!(f, "{}", a[p + 2 * k])?;
            if matches!(a.get(p + 2 * k + 1), Some(Expr::Literal(Value::Bool(true)))) {
                write!(f, " DESC")?;
            }
        }
    }
    match frame {
        1 => write!(f, " ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW")?,
        2 => write!(f, " ROWS BETWEEN UNBOUNDED PRECEDING AND UNBOUNDED FOLLOWING")?,
        _ => {}
    }
    write!(f, ")")
}

impl fmt::Display for TableRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.subquery {
            Some(q) => write!(f, "({})", q)?,
            None => write!(f, "{}", quote_ident(&self.name))?,
        }
        if let Some(a) = &self.alias {
            write!(f, " AS {}", quote_ident(a))?;
        }
        Ok(())
    }
}

impl fmt::Display for Select {
    /// SQL lengkap (dipakai untuk definisi VIEW).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.ctes.is_empty() {
            write!(f, "WITH ")?;
            for (i, (n, q)) in self.ctes.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                write!(f, "{} AS ({})", quote_ident(n), q)?;
            }
            write!(f, " ")?;
        }
        write!(f, "SELECT ")?;
        if self.distinct {
            write!(f, "DISTINCT ")?;
        }
        for (i, it) in self.items.iter().enumerate() {
            if i > 0 {
                write!(f, ", ")?;
            }
            match it {
                SelectItem::Wildcard => write!(f, "*")?,
                SelectItem::QualifiedWildcard(q) => write!(f, "{}.*", quote_ident(q))?,
                SelectItem::Expr(e, None) => write!(f, "{}", e)?,
                SelectItem::Expr(e, Some(a)) => write!(f, "{} AS {}", e, quote_ident(a))?,
            }
        }
        match (&self.from_ref, &self.from) {
            (Some(r), _) => write!(f, " FROM {}", r)?,
            (None, Some(t)) => write!(f, " FROM {}", quote_ident(t))?,
            _ => {}
        }
        for j in &self.joins {
            let k = match j.kind {
                JoinKind::Inner => "INNER JOIN",
                JoinKind::Left => "LEFT JOIN",
                JoinKind::Right => "RIGHT JOIN",
                JoinKind::Full => "FULL JOIN",
                JoinKind::Cross => "CROSS JOIN",
            };
            write!(f, " {} {}", k, j.table)?;
            if let Some(on) = &j.on {
                write!(f, " ON {}", on)?;
            } else if j.kind != JoinKind::Cross {
                write!(f, " ON TRUE")?;
            }
        }
        if let Some(w) = &self.filter {
            write!(f, " WHERE {}", w)?;
        }
        if !self.group_by.is_empty() {
            write!(f, " GROUP BY ")?;
            for (i, g) in self.group_by.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                write!(f, "{}", g)?;
            }
        }
        if let Some(h) = &self.having {
            write!(f, " HAVING {}", h)?;
        }
        for (op, all, q) in &self.set_ops {
            let o = match op {
                SetOp::Union => "UNION",
                SetOp::Intersect => "INTERSECT",
                SetOp::Except => "EXCEPT",
            };
            write!(f, " {}{} {}", o, if *all { " ALL" } else { "" }, q)?;
        }
        if !self.order_by.is_empty() {
            write!(f, " ORDER BY ")?;
            for (i, o) in self.order_by.iter().enumerate() {
                if i > 0 {
                    write!(f, ", ")?;
                }
                write!(f, "{}{}", o.expr, if o.desc { " DESC" } else { "" })?;
            }
        }
        if let Some(l) = &self.limit {
            write!(f, " LIMIT {}", l)?;
        }
        if let Some(o) = &self.offset {
            write!(f, " OFFSET {}", o)?;
        }
        Ok(())
    }
}

impl fmt::Display for Statement {
    /// Hanya statement yang mengubah data yang perlu dikonversi (untuk WAL).
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Statement::CreateTable { name, columns, checks, keys, .. } => {
                write!(f, "CREATE TABLE {} (", quote_ident(name))?;
                for (i, c) in columns.iter().enumerate() {
                    if i > 0 {
                        write!(f, ", ")?;
                    }
                    write!(f, "{}", c)?;
                }
                for k in keys {
                    write!(f, ", {}", k)?;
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
                    AlterAction::AddUnique(n, c) => {
                        let c = c.iter().map(|x| quote_ident(x)).collect::<Vec<_>>().join(", ");
                        match n {
                            Some(n) => write!(f, "ADD CONSTRAINT {} UNIQUE ({})", quote_ident(n), c),
                            None => write!(f, "ADD UNIQUE ({})", c),
                        }
                    }
                    AlterAction::AddForeignKey(c, t, pc, acts) => {
                        write!(f, "ADD FOREIGN KEY ({}) REFERENCES {}", quote_ident(c), quote_ident(t))?;
                        if let Some(pc) = pc {
                            write!(f, " ({})", quote_ident(pc))?;
                        }
                        write!(f, "{}", fk_actions_sql(acts))
                    }
                    AlterAction::DropConstraint(n, _) => {
                        write!(f, "DROP CONSTRAINT {}", quote_ident(n))
                    }
                }
            }
            Statement::DropTable { name, .. } => write!(f, "DROP TABLE {}", quote_ident(name)),
            Statement::CreateView { name, columns, query, or_replace } => {
                write!(f, "CREATE {}VIEW {}", if *or_replace { "OR REPLACE " } else { "" }, quote_ident(name))?;
                if !columns.is_empty() {
                    let c: Vec<String> = columns.iter().map(|c| quote_ident(c)).collect();
                    write!(f, " ({})", c.join(", "))?;
                }
                write!(f, " AS {}", query)
            }
            Statement::DropView { name, if_exists } => {
                write!(f, "DROP VIEW {}{}", if *if_exists { "IF EXISTS " } else { "" }, quote_ident(name))
            }
            Statement::CreateIndex {
                name,
                table,
                columns,
                unique,
                if_not_exists,
            } => write!(
                f,
                "CREATE {}INDEX {}{} ON {} ({})",
                if *unique { "UNIQUE " } else { "" },
                if *if_not_exists { "IF NOT EXISTS " } else { "" },
                quote_ident(name),
                quote_ident(table),
                columns.iter().map(|c| quote_ident(c)).collect::<Vec<_>>().join(", ")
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
