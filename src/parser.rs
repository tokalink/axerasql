//! Parser: mengubah token menjadi AST (recursive descent).

use crate::ast::*;
use crate::lexer::{tokenize, Token};
use crate::value::{DataType, Value};

pub fn parse_sql(sql: &str) -> Result<Vec<Statement>, String> {
    parse_tokens(tokenize(sql)?)
}

/// Parse SQL dialek MySQL (escape backslash, `?` placeholder, backtick).
pub fn parse_sql_mysql(sql: &str) -> Result<Vec<Statement>, String> {
    parse_tokens(crate::lexer::tokenize_dialect(sql, true)?)
}

fn parse_tokens(tokens: Vec<Token>) -> Result<Vec<Statement>, String> {
    let mut p = Parser { tokens, pos: 0 };
    let mut stmts = Vec::new();
    loop {
        while p.eat(&Token::Semicolon) {}
        if p.at_end() {
            break;
        }
        stmts.push(p.parse_statement()?);
        if !p.at_end() && !p.eat(&Token::Semicolon) {
            return Err(format!("syntax error di dekat {}", p.peek_desc()));
        }
    }
    Ok(stmts)
}

const RESERVED: &[&str] = &[
    "from",
    "where",
    "group",
    "order",
    "limit",
    "offset",
    "having",
    "as",
    "on",
    "join",
    "union",
    "returning",
    "values",
    "set",
    "and",
    "or",
    "not",
    "by",
    "asc",
    "desc",
    "is",
    "in",
    "like",
    "null",
    "select",
    "inner",
    "left",
    "right",
    "full",
    "cross",
    "outer",
    "natural",
    "using",
    "intersect",
    "except",
    "window",
    "fetch",
    "for",
    "then",
    "when",
    "else",
    "end",
    "into",
    "lateral",
];

struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn at_end(&self) -> bool {
        self.pos >= self.tokens.len()
    }
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }
    fn peek_at(&self, off: usize) -> Option<&Token> {
        self.tokens.get(self.pos + off)
    }
    fn peek_desc(&self) -> String {
        match self.peek() {
            None => "akhir query".into(),
            Some(Token::Ident(s)) => format!("\"{}\"", s),
            Some(t) => format!("{:?}", t),
        }
    }
    fn next(&mut self) -> Option<Token> {
        let t = self.tokens.get(self.pos).cloned();
        self.pos += 1;
        t
    }
    fn eat(&mut self, t: &Token) -> bool {
        if self.peek() == Some(t) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn expect(&mut self, t: &Token) -> Result<(), String> {
        if self.eat(t) {
            Ok(())
        } else {
            Err(format!(
                "syntax error: diharapkan {:?}, ditemukan {}",
                t,
                self.peek_desc()
            ))
        }
    }
    fn is_kw(&self, kw: &str) -> bool {
        matches!(self.peek(), Some(Token::Ident(s)) if s == kw)
    }
    fn eat_kw(&mut self, kw: &str) -> bool {
        if self.is_kw(kw) {
            self.pos += 1;
            true
        } else {
            false
        }
    }
    fn expect_kw(&mut self, kw: &str) -> Result<(), String> {
        if self.eat_kw(kw) {
            Ok(())
        } else {
            Err(format!(
                "syntax error: diharapkan {}, ditemukan {}",
                kw.to_uppercase(),
                self.peek_desc()
            ))
        }
    }
    fn parse_ident(&mut self) -> Result<String, String> {
        match self.next() {
            Some(Token::Ident(s)) | Some(Token::QuotedIdent(s)) => Ok(s),
            _ => {
                self.pos -= 1;
                Err(format!(
                    "syntax error: diharapkan nama, ditemukan {}",
                    self.peek_desc()
                ))
            }
        }
    }
    /// Nama tabel, boleh "schema.tabel" (schema diabaikan).
    fn parse_table_name(&mut self) -> Result<String, String> {
        let mut name = self.parse_ident()?;
        while self.eat(&Token::Dot) {
            name = self.parse_ident()?;
        }
        Ok(name)
    }

    fn parse_statement(&mut self) -> Result<Statement, String> {
        let kw = match self.peek() {
            Some(Token::Ident(s)) => s.clone(),
            Some(Token::LParen) => return Ok(Statement::Select(self.parse_select()?)),
            _ => return Err(format!("syntax error di dekat {}", self.peek_desc())),
        };
        match kw.as_str() {
            "select" | "with" | "values" => Ok(Statement::Select(self.parse_select()?)),
            "create" => self.parse_create(),
            "drop" => self.parse_drop(),
            "insert" | "replace" => self.parse_insert(),
            "update" => self.parse_update(),
            "delete" => self.parse_delete(),
            "alter" if matches!(self.peek_at(1), Some(Token::Ident(w)) if w == "user" || w == "role") => {
                self.parse_alter_user()
            }
            "alter" => self.parse_alter(),
            "grant" | "revoke" => self.parse_grant(),
            "truncate" => {
                self.pos += 1;
                self.eat_kw("table");
                let t = self.parse_table_name()?;
                self.skip_rest();
                Ok(Statement::Truncate(t))
            }
            "begin" | "start" => {
                self.pos += 1;
                self.eat_kw("transaction");
                self.eat_kw("work");
                self.skip_rest();
                Ok(Statement::Begin)
            }
            "savepoint" => {
                self.pos += 1;
                let n = self.parse_ident()?;
                Ok(Statement::Savepoint(n))
            }
            "release" => {
                self.pos += 1;
                self.eat_kw("savepoint");
                let n = self.parse_ident()?;
                Ok(Statement::ReleaseSavepoint(n))
            }
            "commit" | "end" => {
                self.pos += 1;
                self.skip_rest();
                Ok(Statement::Commit)
            }
            "rollback" | "abort" => {
                self.pos += 1;
                self.eat_kw("work");
                self.eat_kw("transaction");
                if self.eat_kw("to") {
                    self.eat_kw("savepoint");
                    let n = self.parse_ident()?;
                    return Ok(Statement::RollbackTo(n));
                }
                self.skip_rest();
                Ok(Statement::Rollback)
            }
            "set" | "reset" | "discard" => {
                self.skip_rest();
                Ok(Statement::Set)
            }
            "show" => {
                self.pos += 1;
                if self.eat_kw("tables") {
                    return Ok(Statement::ShowTables);
                }
                let mut parts = Vec::new();
                while let Some(t) = self.peek() {
                    match t {
                        Token::Ident(s) | Token::QuotedIdent(s) => parts.push(s.to_lowercase()),
                        Token::Dot => parts.push(".".into()),
                        Token::Semicolon => break,
                        _ => {}
                    }
                    self.pos += 1;
                }
                let name = parts.join(" ").replace(" . ", ".");
                if name.is_empty() {
                    return Err("SHOW butuh nama parameter".into());
                }
                Ok(Statement::Show(name))
            }
            "checkpoint" => {
                self.pos += 1;
                Ok(Statement::Checkpoint)
            }
            "deallocate" => {
                self.pos += 1;
                self.eat_kw("prepare");
                if self.eat_kw("all") {
                    Ok(Statement::Deallocate(None))
                } else {
                    Ok(Statement::Deallocate(Some(self.parse_ident()?)))
                }
            }
            _ => Err(format!("perintah tidak dikenal: {}", kw.to_uppercase())),
        }
    }

    /// Lewati satu grup bertanda kurung (seimbang), mis. prefix index `(10)`.
    fn skip_parens(&mut self) -> Result<(), String> {
        self.expect(&Token::LParen)?;
        let mut depth = 1;
        while depth > 0 {
            match self.next() {
                Some(Token::LParen) => depth += 1,
                Some(Token::RParen) => depth -= 1,
                Some(_) => {}
                None => return Err("syntax error: kurung tidak ditutup".into()),
            }
        }
        Ok(())
    }

    fn skip_rest(&mut self) {
        while let Some(t) = self.peek() {
            if *t == Token::Semicolon {
                break;
            }
            self.pos += 1;
        }
    }

    fn parse_if_not_exists(&mut self) -> Result<bool, String> {
        if self.eat_kw("if") {
            self.expect_kw("not")?;
            self.expect_kw("exists")?;
            Ok(true)
        } else {
            Ok(false)
        }
    }

    fn parse_user_options(
        &mut self,
        password: &mut Option<String>,
        superuser: &mut Option<bool>,
    ) -> Result<(), String> {
        self.eat_kw("with");
        loop {
            if self.eat_kw("password") || (self.eat_kw("identified") && self.expect_kw("by").is_ok()) {
                match self.next() {
                    Some(Token::Str(p)) => *password = Some(p),
                    Some(Token::Ident(n)) if n == "null" => *password = None,
                    _ => return Err("PASSWORD harus berupa string".into()),
                }
            } else if self.eat_kw("encrypted") {
                continue;
            } else if self.eat_kw("superuser") {
                *superuser = Some(true);
            } else if self.eat_kw("nosuperuser") {
                *superuser = Some(false);
            } else if let Some(Token::Ident(w)) = self.peek() {
                // LOGIN, CREATEDB, INHERIT, dll.: diterima & diabaikan
                if matches!(w.as_str(), "login" | "nologin" | "createdb" | "nocreatedb" | "createrole" | "nocreaterole" | "inherit" | "noinherit" | "replication" | "noreplication" | "bypassrls" | "nobypassrls") {
                    self.pos += 1;
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        Ok(())
    }

    /// Nama user; gaya MySQL 'user'@'host' (host diabaikan).
    fn parse_user_name(&mut self) -> Result<String, String> {
        let name = match self.next() {
            Some(Token::Str(s)) => s,
            Some(Token::Ident(s)) | Some(Token::QuotedIdent(s)) => s,
            _ => return Err("nama user tidak valid".into()),
        };
        if let Some(Token::Ident(at)) = self.peek() {
            if at.starts_with('@') {
                self.pos += 1;
            }
        }
        Ok(name)
    }

    fn parse_alter_user(&mut self) -> Result<Statement, String> {
        self.expect_kw("alter")?;
        self.next();
        let name = self.parse_user_name()?;
        if self.eat_kw("rename") {
            self.expect_kw("to")?;
            let r = self.parse_ident()?;
            return Ok(Statement::AlterUser { name, password: None, superuser: None, rename: Some(r) });
        }
        let (mut password, mut superuser) = (None, None);
        self.parse_user_options(&mut password, &mut superuser)?;
        Ok(Statement::AlterUser { name, password, superuser, rename: None })
    }

    fn parse_grant(&mut self) -> Result<Statement, String> {
        let revoke = matches!(self.next(), Some(Token::Ident(w)) if w == "revoke");
        let mut privs = 0u8;
        loop {
            let w = self.parse_ident()?;
            privs |= match w.as_str() {
                "all" => {
                    self.eat_kw("privileges");
                    PRIV_ALL
                }
                "select" => PRIV_SELECT,
                "insert" => PRIV_INSERT,
                "update" => PRIV_UPDATE,
                "delete" | "truncate" => PRIV_DELETE,
                "references" | "trigger" | "usage" => 0,
                other => return Err(format!("hak akses tidak dikenal: {}", other)),
            };
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect_kw("on")?;
        let mut tables = Vec::new();
        if self.eat_kw("all") {
            self.expect_kw("tables")?;
            if self.eat_kw("in") {
                self.expect_kw("schema")?;
                self.parse_ident()?;
            }
        } else {
            self.eat_kw("table");
            loop {
                // MySQL: db.* atau *.*
                if self.eat(&Token::Star) {
                    if self.eat(&Token::Dot) {
                        self.eat(&Token::Star);
                    }
                    tables.clear();
                    break;
                }
                let first = self.parse_ident()?;
                if self.eat(&Token::Dot) {
                    if self.eat(&Token::Star) {
                        tables.clear();
                        break;
                    }
                    tables.push(self.parse_ident()?);
                } else {
                    tables.push(first);
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        if revoke {
            self.expect_kw("from")?;
        } else {
            self.expect_kw("to")?;
        }
        let user = self.parse_user_name()?;
        self.skip_rest();
        Ok(Statement::Grant { privs, tables, user, revoke })
    }

    fn parse_create(&mut self) -> Result<Statement, String> {
        self.expect_kw("create")?;
        if self.eat_kw("user") || self.eat_kw("role") {
            let if_not_exists = self.parse_if_not_exists()?;
            let name = self.parse_user_name()?;
            let (mut password, mut superuser) = (None, None);
            self.parse_user_options(&mut password, &mut superuser)?;
            return Ok(Statement::CreateUser { name, password, superuser: superuser.unwrap_or(false), if_not_exists });
        }
        if self.is_kw("database") || self.is_kw("schema") {
            return Err(
                "AxeraSQL tahap ini baru punya satu database (axerasql) dan schema public; buat tabel langsung di sana".into(),
            );
        }
        let or_replace = if self.eat_kw("or") {
            self.expect_kw("replace")?;
            true
        } else {
            false
        };
        // MySQL: ALGORITHM=.. DEFINER=.. SQL SECURITY ..
        loop {
            if self.eat_kw("algorithm") || self.eat_kw("definer") {
                self.eat(&Token::Eq);
                self.pos += 1;
                if matches!(self.peek(), Some(Token::Ident(s)) if s.starts_with('@')) {
                    self.pos += 1;
                }
            } else if self.eat_kw("sql") {
                self.expect_kw("security")?;
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.eat_kw("view") {
            let name = self.parse_table_name()?;
            let mut columns = Vec::new();
            if self.eat(&Token::LParen) {
                loop {
                    columns.push(self.parse_ident()?);
                    if !self.eat(&Token::Comma) {
                        break;
                    }
                }
                self.expect(&Token::RParen)?;
            }
            self.expect_kw("as")?;
            let query = self.parse_select()?;
            if self.eat_kw("with") {
                self.skip_rest(); // WITH CHECK OPTION: diabaikan
            }
            return Ok(Statement::CreateView { name, columns, query: Box::new(query), or_replace });
        }
        if or_replace {
            return Err("OR REPLACE hanya untuk VIEW".into());
        }
        let unique = self.eat_kw("unique");
        if unique && !self.is_kw("index") {
            return Err("syntax error: diharapkan INDEX setelah UNIQUE".into());
        }
        if self.eat_kw("index") {
            self.eat_kw("concurrently");
            let if_not_exists = self.parse_if_not_exists()?;
            let name = if self.is_kw("on") { None } else { Some(self.parse_ident()?) };
            self.expect_kw("on")?;
            let table = self.parse_table_name()?;
            if self.eat_kw("using") {
                self.parse_ident()?; // btree/hash: diabaikan
            }
            self.expect(&Token::LParen)?;
            let mut columns = Vec::new();
            loop {
                columns.push(self.parse_ident()?);
                // ASC/DESC dan panjang prefix MySQL col(10) diabaikan
                if matches!(self.peek(), Some(Token::LParen)) {
                    self.skip_parens()?;
                }
                if !self.eat_kw("asc") {
                    self.eat_kw("desc");
                }
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            self.expect(&Token::RParen)?;
            let name = name.unwrap_or_else(|| format!("{}_{}_idx", table, columns.join("_")));
            return Ok(Statement::CreateIndex {
                name,
                table,
                columns,
                if_not_exists,
                unique,
            });
        }
        self.expect_kw("table")?;
        let if_not_exists = self.parse_if_not_exists()?;
        let name = self.parse_table_name()?;
        self.expect(&Token::LParen)?;
        let mut columns: Vec<ColumnDef> = Vec::new();
        let mut checks: Vec<(String, Expr)> = Vec::new();
        let mut keys: Vec<KeyDef> = Vec::new();
        loop {
            let cname = if self.eat_kw("constraint") { Some(self.parse_ident()?) } else { None };
            if self.is_kw("primary") || self.is_kw("unique") || self.is_kw("foreign") || self.is_kw("check")
                || (self.is_kw("key") || self.is_kw("index")) && cname.is_none()
            {
                match self.parse_table_constraint()? {
                    TableConstraint::PrimaryKey(cols) if cols.len() > 1 => {
                        for c in &cols {
                            find_col(&mut columns, c)?.not_null = true;
                        }
                        keys.push(KeyDef { name: cname, columns: cols, kind: KeyKind::Primary });
                    }
                    TableConstraint::PrimaryKey(cols) => {
                        let c = find_col(&mut columns, &cols[0])?;
                        c.primary_key = true;
                        c.not_null = true;
                    }
                    TableConstraint::Unique(kn, cols) if cols.len() > 1 || cname.is_some() || kn.is_some() => {
                        for c in &cols {
                            find_col(&mut columns, c)?;
                        }
                        keys.push(KeyDef { name: cname.or(kn), columns: cols, kind: KeyKind::Unique });
                    }
                    TableConstraint::Unique(_, cols) => find_col(&mut columns, &cols[0])?.unique = true,
                    TableConstraint::Check(e) => {
                        let n = cname.unwrap_or_else(|| format!("{}_check{}", name, checks.len() + 1));
                        checks.push((n, e));
                    }
                    TableConstraint::ForeignKey(col, t, pc, acts) => {
                        let c = find_col(&mut columns, &col)?;
                        c.references = Some((t, pc));
                        c.fk_actions = acts;
                    }
                    TableConstraint::Index(n, cols) => {
                        for c in &cols {
                            find_col(&mut columns, c)?;
                        }
                        keys.push(KeyDef { name: n, columns: cols, kind: KeyKind::Index });
                    }
                }
            } else {
                let cname = self.parse_ident()?;
                let (dtype, auto_increment) = self.parse_type()?;
                let mut col = ColumnDef::new(cname, dtype);
                col.auto_increment = auto_increment;
                self.parse_column_options(&mut col)?;
                columns.push(col);
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        self.skip_table_options();
        let npk = columns.iter().filter(|c| c.primary_key).count()
            + keys.iter().filter(|k| k.kind == KeyKind::Primary).count();
        if npk > 1 {
            return Err("hanya boleh satu PRIMARY KEY".into());
        }
        Ok(Statement::CreateTable {
            name,
            columns,
            checks,
            keys,
            if_not_exists,
        })
    }

    /// Opsi tabel gaya MySQL (ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 ...) diabaikan.
    fn skip_table_options(&mut self) {
        while let Some(t) = self.peek() {
            if *t == Token::Semicolon {
                break;
            }
            self.pos += 1;
        }
    }

    fn parse_column_options(&mut self, col: &mut ColumnDef) -> Result<(), String> {
        loop {
            if self.eat_kw("constraint") {
                self.parse_ident()?;
            }
            if self.eat_kw("not") {
                self.expect_kw("null")?;
                col.not_null = true;
            } else if self.eat_kw("null") {
            } else if self.eat_kw("primary") {
                self.expect_kw("key")?;
                col.primary_key = true;
                col.not_null = true;
            } else if self.eat_kw("unique") {
                self.eat_kw("key");
                col.unique = true;
            } else if self.eat_kw("default") {
                col.default = Some(self.parse_unary()?);
            } else if self.eat_kw("check") {
                self.expect(&Token::LParen)?;
                col.check = Some(self.parse_expr()?);
                self.expect(&Token::RParen)?;
            } else if self.eat_kw("references") {
                let t = self.parse_table_name()?;
                let pc = if self.eat(&Token::LParen) {
                    let c = self.parse_ident()?;
                    self.expect(&Token::RParen)?;
                    Some(c)
                } else {
                    None
                };
                col.fk_actions = self.parse_fk_actions()?;
                col.references = Some((t, pc));
            } else if self.eat_kw("auto_increment") || self.eat_kw("autoincrement") {
                col.auto_increment = true;
            } else if self.eat_kw("generated") {
                // GENERATED {ALWAYS|BY DEFAULT} AS IDENTITY
                if !self.eat_kw("always") {
                    self.expect_kw("by")?;
                    self.expect_kw("default")?;
                }
                self.expect_kw("as")?;
                self.expect_kw("identity")?;
                col.auto_increment = true;
            } else if self.eat_kw("comment") || self.eat_kw("collate") {
                self.next();
            } else if self.eat_kw("on") {
                // MySQL: ON UPDATE CURRENT_TIMESTAMP
                self.expect_kw("update")?;
                self.parse_unary()?;
            } else if self.eat_kw("unsigned") || self.eat_kw("signed") || self.eat_kw("zerofill") {
            } else if self.eat_kw("character") {
                self.expect_kw("set")?;
                self.next();
            } else if self.eat_kw("charset") {
                self.next();
            } else {
                break;
            }
        }
        Ok(())
    }

    /// ON DELETE/UPDATE {RESTRICT|NO ACTION|CASCADE|SET NULL|SET DEFAULT}
    fn parse_fk_actions(&mut self) -> Result<FkActions, String> {
        let mut acts: FkActions = Default::default();
        while self.is_kw("on") || self.is_kw("match") || self.is_kw("deferrable") || self.is_kw("initially") {
            if self.eat_kw("match") || self.eat_kw("initially") {
                self.next();
                continue;
            }
            if self.eat_kw("deferrable") {
                continue;
            }
            self.expect_kw("on")?;
            let i = if self.eat_kw("delete") {
                0
            } else {
                self.expect_kw("update")?;
                1
            };
            acts[i] = if self.eat_kw("restrict") {
                FkAction::Restrict
            } else if self.eat_kw("no") {
                self.expect_kw("action")?;
                FkAction::NoAction
            } else if self.eat_kw("cascade") {
                FkAction::Cascade
            } else {
                self.expect_kw("set")?;
                if self.eat_kw("null") {
                    FkAction::SetNull
                } else {
                    self.expect_kw("default")?;
                    FkAction::SetDefault
                }
            };
        }
        Ok(acts)
    }

    fn parse_ident_list(&mut self) -> Result<Vec<String>, String> {
        self.expect(&Token::LParen)?;
        let mut cols = vec![self.parse_ident()?];
        while self.eat(&Token::Comma) {
            cols.push(self.parse_ident()?);
        }
        self.expect(&Token::RParen)?;
        Ok(cols)
    }

    /// Daftar kolom key: (a, b DESC, c(10)) -> [a, b, c]
    fn parse_key_cols(&mut self) -> Result<Vec<String>, String> {
        self.expect(&Token::LParen)?;
        let mut cols = Vec::new();
        loop {
            cols.push(self.parse_ident()?);
            if matches!(self.peek(), Some(Token::LParen)) {
                self.skip_parens()?;
            }
            if !self.eat_kw("asc") {
                self.eat_kw("desc");
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        self.expect(&Token::RParen)?;
        Ok(cols)
    }

    fn parse_table_constraint(&mut self) -> Result<TableConstraint, String> {
        if self.eat_kw("primary") {
            self.expect_kw("key")?;
            return Ok(TableConstraint::PrimaryKey(self.parse_key_cols()?));
        }
        if self.eat_kw("unique") {
            if !self.eat_kw("key") {
                self.eat_kw("index");
            }
            let kn = if !matches!(self.peek(), Some(Token::LParen)) { Some(self.parse_ident()?) } else { None };
            return Ok(TableConstraint::Unique(kn, self.parse_key_cols()?));
        }
        if self.eat_kw("check") {
            self.expect(&Token::LParen)?;
            let e = self.parse_expr()?;
            self.expect(&Token::RParen)?;
            return Ok(TableConstraint::Check(e));
        }
        if self.eat_kw("foreign") {
            self.expect_kw("key")?;
            let cols = self.parse_ident_list()?;
            if cols.len() != 1 {
                return Err("FOREIGN KEY multi-kolom belum didukung".into());
            }
            self.expect_kw("references")?;
            let t = self.parse_table_name()?;
            let pc = if matches!(self.peek(), Some(Token::LParen)) {
                let p = self.parse_ident_list()?;
                Some(p[0].clone())
            } else {
                None
            };
            let acts = self.parse_fk_actions()?;
            return Ok(TableConstraint::ForeignKey(cols[0].clone(), t, pc, acts));
        }
        // MySQL: KEY idx (col, ...) / INDEX idx (col, ...) di dalam CREATE TABLE
        if self.eat_kw("key") || self.eat_kw("index") {
            let name = if !matches!(self.peek(), Some(Token::LParen)) { Some(self.parse_ident()?) } else { None };
            let cols = self.parse_key_cols()?;
            return Ok(TableConstraint::Index(name, cols));
        }
        Err(format!("syntax error di dekat {}", self.peek_desc()))
    }

    fn parse_alter(&mut self) -> Result<Statement, String> {
        self.expect_kw("alter")?;
        self.expect_kw("table")?;
        let _ = self.parse_if_exists_kw();
        self.eat_kw("only");
        let table = self.parse_table_name()?;
        let action = if self.eat_kw("add") {
            if self.eat_kw("constraint") {
                let n = self.parse_ident()?;
                self.alter_add_constraint(Some(n))?
            } else if self.is_kw("check") || self.is_kw("unique") || self.is_kw("foreign") || self.is_kw("primary") {
                self.alter_add_constraint(None)?
            } else {
                self.eat_kw("column");
                let ine = self.parse_if_not_exists()?;
                let cname = self.parse_ident()?;
                let (dtype, ai) = self.parse_type()?;
                let mut col = ColumnDef::new(cname, dtype);
                col.auto_increment = ai;
                self.parse_column_options(&mut col)?;
                AlterAction::AddColumn(col, ine)
            }
        } else if self.eat_kw("drop") {
            if self.eat_kw("constraint") {
                let ie = self.parse_if_exists_kw();
                AlterAction::DropConstraint(self.parse_ident()?, ie)
            } else {
                self.eat_kw("column");
                let ie = self.parse_if_exists_kw();
                let c = self.parse_ident()?;
                self.eat_kw("cascade");
                self.eat_kw("restrict");
                AlterAction::DropColumn(c, ie)
            }
        } else if self.eat_kw("rename") {
            if self.eat_kw("to") {
                AlterAction::RenameTable(self.parse_table_name()?)
            } else {
                self.eat_kw("column");
                let a = self.parse_ident()?;
                self.expect_kw("to")?;
                AlterAction::RenameColumn(a, self.parse_ident()?)
            }
        } else if self.eat_kw("alter") || self.eat_kw("modify") {
            self.eat_kw("column");
            let c = self.parse_ident()?;
            if self.eat_kw("set") {
                if self.eat_kw("default") {
                    AlterAction::SetDefault(c, Some(self.parse_unary()?))
                } else if self.eat_kw("not") {
                    self.expect_kw("null")?;
                    AlterAction::SetNotNull(c, true)
                } else {
                    self.expect_kw("data")?;
                    self.expect_kw("type")?;
                    AlterAction::AlterType(c, self.parse_type()?.0)
                }
            } else if self.eat_kw("drop") {
                if self.eat_kw("default") {
                    AlterAction::SetDefault(c, None)
                } else {
                    self.expect_kw("not")?;
                    self.expect_kw("null")?;
                    AlterAction::SetNotNull(c, false)
                }
            } else {
                self.eat_kw("type");
                let t = self.parse_type()?.0;
                if self.eat_kw("using") {
                    self.parse_expr()?;
                }
                AlterAction::AlterType(c, t)
            }
        } else {
            return Err(format!("ALTER TABLE: aksi tidak dikenal di dekat {}", self.peek_desc()));
        };
        Ok(Statement::AlterTable { table, action })
    }

    fn alter_add_constraint(&mut self, name: Option<String>) -> Result<AlterAction, String> {
        Ok(match self.parse_table_constraint()? {
            TableConstraint::Check(e) => AlterAction::AddCheck(name, e),
            TableConstraint::Unique(kn, c) => AlterAction::AddUnique(name.or(kn), c),
            TableConstraint::PrimaryKey(c) => AlterAction::AddUnique(name, c),
            TableConstraint::ForeignKey(c, t, pc, acts) => AlterAction::AddForeignKey(c, t, pc, acts),
            _ => return Err("constraint ini belum didukung di ALTER TABLE".into()),
        })
    }

    fn parse_if_exists_kw(&mut self) -> bool {
        if self.is_kw("if") && matches!(self.peek_at(1), Some(Token::Ident(s)) if s == "exists") {
            self.pos += 2;
            true
        } else {
            false
        }
    }

    /// Mengembalikan (tipe, auto_increment).
    fn parse_type(&mut self) -> Result<(DataType, bool), String> {
        let name = self.parse_ident()?;
        let mut args: Vec<i64> = Vec::new();
        let mut r = match name.as_str() {
            "int" | "integer" | "bigint" | "smallint" | "int2" | "int4" | "int8" | "tinyint"
            | "mediumint" => (DataType::Int, false),
            "serial" | "bigserial" | "smallserial" | "serial4" | "serial8" => (DataType::Int, true),
            "float" | "real" | "float4" | "float8" => (DataType::Float, false),
            "numeric" | "decimal" | "dec" | "number" => {
                (DataType::Decimal(crate::decimal::FREE), false)
            }
            "money" => (DataType::Decimal(2), false),
            "double" => {
                self.eat_kw("precision");
                (DataType::Float, false)
            }
            "text" | "varchar" | "char" | "character" | "string" | "uuid" | "json" | "jsonb"
            | "nvarchar" | "nchar" | "longtext" | "mediumtext" | "tinytext" | "bpchar" | "name"
            | "enum" | "time" | "timetz" | "bytea" | "blob" | "longblob" => {
                self.eat_kw("varying");
                (DataType::Text, false)
            }
            "bool" | "boolean" | "bit" => (DataType::Bool, false),
            "date" => (DataType::Date, false),
            "timestamp" | "timestamptz" | "datetime" => (DataType::Timestamp, false),
            "interval" => (DataType::Interval, false),
            "regclass" | "oid" | "regtype" | "regproc" => (DataType::Int, false),
            other => return Err(format!("tipe data tidak dikenal: {}", other)),
        };
        // panjang/presisi seperti VARCHAR(255) atau NUMERIC(10,2)
        if self.eat(&Token::LParen) {
            loop {
                match self.next() {
                    Some(Token::RParen) => break,
                    Some(Token::Number(n)) => args.push(n.parse().unwrap_or(0)),
                    Some(_) => {}
                    None => return Err("tanda kurung tipe tidak ditutup".into()),
                }
            }
        }
        if let DataType::Decimal(_) = r.0 {
            if let Some(p) = args.first() {
                let scale = args.get(1).copied().unwrap_or(0);
                if !(1..=38).contains(p) || scale < 0 || scale > *p || scale > crate::decimal::MAX_SCALE as i64 {
                    return Err(format!("presisi NUMERIC({},{}) tidak valid (maks 38)", p, scale));
                }
                r.0 = DataType::Decimal(scale as u8);
            }
        }
        if r.0 == DataType::Timestamp || name == "time" || name == "timetz" {
            // WITH/WITHOUT TIME ZONE
            if self.is_kw("with") || self.is_kw("without") {
                self.pos += 1;
                self.expect_kw("time")?;
                self.expect_kw("zone")?;
            }
        }
        if self.eat_kw("unsigned") {}
        if self.eat_kw("auto_increment") {
            return Ok((r.0, true));
        }
        Ok(r)
    }

    fn parse_drop(&mut self) -> Result<Statement, String> {
        self.expect_kw("drop")?;
        if self.eat_kw("user") || self.eat_kw("role") {
            let if_exists = self.parse_if_exists_kw();
            let name = self.parse_user_name()?;
            return Ok(Statement::DropUser { name, if_exists });
        }
        if self.eat_kw("view") {
            let if_exists = if self.eat_kw("if") {
                self.expect_kw("exists")?;
                true
            } else {
                false
            };
            let name = self.parse_table_name()?;
            self.skip_rest();
            return Ok(Statement::DropView { name, if_exists });
        }
        let is_index = if self.eat_kw("index") {
            true
        } else {
            self.expect_kw("table")?;
            false
        };
        let if_exists = if self.eat_kw("if") {
            self.expect_kw("exists")?;
            true
        } else {
            false
        };
        let name = self.parse_table_name()?;
        Ok(if is_index {
            Statement::DropIndex { name, if_exists }
        } else {
            Statement::DropTable { name, if_exists }
        })
    }

    fn parse_insert(&mut self) -> Result<Statement, String> {
        let replace = self.eat_kw("replace");
        if !replace {
            self.expect_kw("insert")?;
        }
        let ignore = self.eat_kw("ignore");
        self.eat_kw("into");
        let table = self.parse_table_name()?;
        let columns = if self.eat(&Token::LParen) {
            let mut cols = vec![self.parse_ident()?];
            while self.eat(&Token::Comma) {
                cols.push(self.parse_ident()?);
            }
            self.expect(&Token::RParen)?;
            Some(cols)
        } else {
            None
        };
        let mut rows = Vec::new();
        let mut select = None;
        if self.eat_kw("default") {
            self.expect_kw("values")?;
            rows.push(vec![]);
        } else if self.is_kw("select") || self.is_kw("with") || matches!(self.peek(), Some(Token::LParen)) {
            select = Some(Box::new(self.parse_select()?));
        } else if self.eat_kw("set") {
            // MySQL: INSERT INTO t SET a = 1, b = 2
            let mut cols = Vec::new();
            let mut row = Vec::new();
            loop {
                cols.push(self.parse_ident()?);
                self.expect(&Token::Eq)?;
                row.push(self.parse_expr()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            rows.push(row);
            return self.finish_insert(table, Some(cols), rows, None, replace, ignore);
        } else {
            if !self.eat_kw("value") {
                self.expect_kw("values")?;
            }
            loop {
                self.expect(&Token::LParen)?;
                let mut row = Vec::new();
                if !matches!(self.peek(), Some(Token::RParen)) {
                    row.push(self.parse_expr()?);
                    while self.eat(&Token::Comma) {
                        row.push(self.parse_expr()?);
                    }
                }
                self.expect(&Token::RParen)?;
                rows.push(row);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        let columns = if columns.is_none() && rows.len() == 1 && rows[0].is_empty() { Some(vec![]) } else { columns };
        self.finish_insert(table, columns, rows, select, replace, ignore)
    }

    fn finish_insert(
        &mut self,
        table: String,
        columns: Option<Vec<String>>,
        rows: Vec<Vec<Expr>>,
        select: Option<Box<Select>>,
        replace: bool,
        ignore: bool,
    ) -> Result<Statement, String> {
        let mut on_conflict = if replace {
            Some(OnConflict { target: None, action: ConflictAction::Update(vec![], None) })
        } else if ignore {
            Some(OnConflict { target: None, action: ConflictAction::Nothing })
        } else {
            None
        };
        if self.is_kw("on") && matches!(self.peek_at(1), Some(Token::Ident(w)) if w == "conflict") {
            self.pos += 2;
            let target = if matches!(self.peek(), Some(Token::LParen)) {
                Some(self.parse_key_cols()?)
            } else if self.eat_kw("on") {
                self.expect_kw("constraint")?;
                self.parse_ident()?;
                None
            } else {
                None
            };
            self.expect_kw("do")?;
            let action = if self.eat_kw("nothing") {
                ConflictAction::Nothing
            } else {
                self.expect_kw("update")?;
                self.expect_kw("set")?;
                let assigns = self.parse_assignments()?;
                let w = if self.eat_kw("where") { Some(self.parse_expr()?) } else { None };
                ConflictAction::Update(assigns, w)
            };
            on_conflict = Some(OnConflict { target, action });
        } else if self.is_kw("on") && matches!(self.peek_at(1), Some(Token::Ident(w)) if w == "duplicate") {
            self.pos += 2;
            self.expect_kw("key")?;
            self.expect_kw("update")?;
            let mut assigns = self.parse_assignments()?;
            for (_, e) in &mut assigns {
                e.rewrite(&mut |x| {
                    if let Expr::Function(n, args) = x {
                        if n == "values" && args.len() == 1 {
                            if let Expr::Column(c) = &args[0] {
                                *x = Expr::Column(format!("excluded.{}", c));
                            }
                        }
                    }
                });
            }
            on_conflict = Some(OnConflict { target: None, action: ConflictAction::Update(assigns, None) });
        }
        let returning = if self.eat_kw("returning") {
            self.parse_select_items()?
        } else {
            vec![]
        };
        Ok(Statement::Insert {
            table,
            columns,
            rows,
            select,
            on_conflict,
            returning,
        })
    }

    fn parse_assignments(&mut self) -> Result<Vec<(String, Expr)>, String> {
        let mut out = Vec::new();
        loop {
            let mut col = self.parse_ident()?;
            while self.eat(&Token::Dot) {
                col = self.parse_ident()?;
            }
            self.expect(&Token::Eq)?;
            out.push((col, self.parse_expr()?));
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(out)
    }

    fn parse_update(&mut self) -> Result<Statement, String> {
        self.expect_kw("update")?;
        let table = self.parse_table_name()?;
        self.skip_alias();
        self.expect_kw("set")?;
        let assignments = self.parse_assignments()?;
        let filter = if self.eat_kw("where") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = if self.eat_kw("returning") { self.parse_select_items()? } else { vec![] };
        Ok(Statement::Update {
            table,
            assignments,
            filter,
            returning,
        })
    }

    fn skip_alias(&mut self) {
        if self.eat_kw("as") {
            self.next();
        } else if let Some(Token::Ident(s)) = self.peek() {
            if !RESERVED.contains(&s.as_str()) && s != "set" {
                self.pos += 1;
            }
        }
    }

    fn parse_delete(&mut self) -> Result<Statement, String> {
        self.expect_kw("delete")?;
        self.expect_kw("from")?;
        let table = self.parse_table_name()?;
        self.skip_alias();
        let filter = if self.eat_kw("where") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let returning = if self.eat_kw("returning") { self.parse_select_items()? } else { vec![] };
        Ok(Statement::Delete { table, filter, returning })
    }

    fn parse_select_items(&mut self) -> Result<Vec<SelectItem>, String> {
        let mut items = Vec::new();
        loop {
            if self.eat(&Token::Star) {
                items.push(SelectItem::Wildcard);
            } else if matches!(self.peek(), Some(Token::Ident(_)) | Some(Token::QuotedIdent(_)))
                && self.peek_at(1) == Some(&Token::Dot)
                && self.peek_at(2) == Some(&Token::Star)
            {
                let q = self.parse_ident()?;
                self.pos += 2;
                items.push(SelectItem::QualifiedWildcard(q));
            } else {
                let e = self.parse_expr()?;
                let alias = if self.eat_kw("as") {
                    Some(self.parse_ident()?)
                } else {
                    match self.peek() {
                        Some(Token::Ident(s)) if !RESERVED.contains(&s.as_str()) => {
                            Some(self.parse_ident()?)
                        }
                        Some(Token::QuotedIdent(_)) => Some(self.parse_ident()?),
                        _ => None,
                    }
                };
                items.push(SelectItem::Expr(e, alias));
            }
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        Ok(items)
    }

    fn parse_select(&mut self) -> Result<Select, String> {
        // WITH cte AS (SELECT ...), ...
        let mut ctes = Vec::new();
        if self.eat_kw("with") {
            self.eat_kw("recursive");
            loop {
                let name = self.parse_ident()?;
                if matches!(self.peek(), Some(Token::LParen)) {
                    return Err("daftar kolom pada WITH belum didukung; pakai alias di SELECT".into());
                }
                self.expect_kw("as")?;
                self.eat_kw("materialized");
                self.expect(&Token::LParen)?;
                let q = self.parse_select()?;
                self.expect(&Token::RParen)?;
                ctes.push((name, q));
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        let mut sel = self.parse_select_core()?;
        // UNION / INTERSECT / EXCEPT
        loop {
            let op = if self.eat_kw("union") {
                SetOp::Union
            } else if self.eat_kw("intersect") {
                SetOp::Intersect
            } else if self.eat_kw("except") || self.eat_kw("minus") {
                SetOp::Except
            } else {
                break;
            };
            let all = self.eat_kw("all");
            if !all {
                self.eat_kw("distinct");
            }
            let rhs = self.parse_select_core()?;
            sel.set_ops.push((op, all, rhs));
        }
        self.parse_order_limit(&mut sel)?;
        sel.ctes = ctes;
        Ok(sel)
    }

    fn parse_order_limit(&mut self, sel: &mut Select) -> Result<(), String> {
        if self.eat_kw("order") {
            self.expect_kw("by")?;
            loop {
                let expr = self.parse_expr()?;
                let desc = if self.eat_kw("desc") {
                    true
                } else {
                    self.eat_kw("asc");
                    false
                };
                if self.eat_kw("nulls") {
                    if !self.eat_kw("last") {
                        self.expect_kw("first")?;
                    }
                }
                sel.order_by.push(OrderItem { expr, desc });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        loop {
            if self.eat_kw("limit") {
                if self.eat_kw("all") {
                    continue;
                }
                let first = self.parse_expr()?;
                if self.eat(&Token::Comma) {
                    // MySQL: LIMIT offset, jumlah
                    sel.offset = Some(first);
                    sel.limit = Some(self.parse_expr()?);
                } else {
                    sel.limit = Some(first);
                }
            } else if self.eat_kw("offset") {
                sel.offset = Some(self.parse_expr()?);
                if !self.eat_kw("rows") {
                    self.eat_kw("row");
                }
            } else if self.eat_kw("fetch") {
                // FETCH FIRST n ROWS ONLY
                if !self.eat_kw("first") {
                    self.expect_kw("next")?;
                }
                sel.limit = Some(if self.is_kw("row") || self.is_kw("rows") {
                    Expr::Literal(Value::Int(1))
                } else {
                    self.parse_expr()?
                });
                if !self.eat_kw("rows") {
                    self.eat_kw("row");
                }
                self.expect_kw("only")?;
            } else if self.eat_kw("for") {
                // FOR UPDATE / FOR SHARE: penguncian baris terjadi otomatis saat menulis
                while let Some(Token::Ident(w)) = self.peek() {
                    if matches!(w.as_str(), "update" | "share" | "no" | "key" | "nowait" | "skip" | "locked" | "of") {
                        self.pos += 1;
                    } else {
                        break;
                    }
                }
            } else {
                break;
            }
        }
        Ok(())
    }

    fn parse_table_ref(&mut self) -> Result<TableRef, String> {
        let (name, subquery) = if self.eat(&Token::LParen) {
            let q = self.parse_select()?;
            self.expect(&Token::RParen)?;
            (String::new(), Some(Box::new(q)))
        } else {
            (self.parse_table_name()?, None)
        };
        let alias = if self.eat_kw("as") {
            Some(self.parse_ident()?)
        } else {
            match self.peek() {
                Some(Token::Ident(s)) if !RESERVED.contains(&s.as_str()) => Some(self.parse_ident()?),
                Some(Token::QuotedIdent(_)) => Some(self.parse_ident()?),
                _ => None,
            }
        };
        if subquery.is_some() && alias.is_none() {
            return Err("subquery di FROM harus punya alias".into());
        }
        let name = if subquery.is_some() { alias.clone().unwrap() } else { name };
        Ok(TableRef { name, alias, subquery })
    }

    fn parse_select_core(&mut self) -> Result<Select, String> {
        if self.eat(&Token::LParen) {
            let s = self.parse_select()?;
            self.expect(&Token::RParen)?;
            return Ok(s);
        }
        if self.eat_kw("values") {
            // VALUES (1,'a'), (2,'b')  ->  SELECT ... UNION ALL SELECT ...
            let mut rows = Vec::new();
            loop {
                self.expect(&Token::LParen)?;
                let mut r = vec![self.parse_expr()?];
                while self.eat(&Token::Comma) {
                    r.push(self.parse_expr()?);
                }
                self.expect(&Token::RParen)?;
                rows.push(r);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
            let mk = |r: Vec<Expr>| {
                let mut s = empty_select();
                s.items = r
                    .into_iter()
                    .enumerate()
                    .map(|(i, e)| SelectItem::Expr(e, Some(format!("column{}", i + 1))))
                    .collect();
                s
            };
            let mut it = rows.into_iter();
            let mut first = mk(it.next().unwrap());
            for r in it {
                first.set_ops.push((SetOp::Union, true, mk(r)));
            }
            return Ok(first);
        }
        self.expect_kw("select")?;
        let mut sel = empty_select();
        if self.eat_kw("distinct") {
            if self.eat_kw("on") {
                return Err("DISTINCT ON belum didukung".into());
            }
            sel.distinct = true;
        } else {
            self.eat_kw("all");
        }
        sel.items = self.parse_select_items()?;
        if self.eat_kw("into") {
            return Err("SELECT INTO belum didukung; pakai CREATE TABLE lalu INSERT ... SELECT".into());
        }
        if self.eat_kw("from") {
            let first = self.parse_table_ref()?;
            sel.from = Some(first.name.clone());
            sel.from_ref = Some(first);
            loop {
                let kind = if self.eat(&Token::Comma) {
                    JoinKind::Cross
                } else if self.eat_kw("cross") {
                    self.expect_kw("join")?;
                    JoinKind::Cross
                } else if self.eat_kw("join") {
                    JoinKind::Inner
                } else if self.eat_kw("inner") {
                    self.expect_kw("join")?;
                    JoinKind::Inner
                } else if self.is_kw("left") || self.is_kw("right") || self.is_kw("full") {
                    let k = match self.next() {
                        Some(Token::Ident(w)) if w == "left" => JoinKind::Left,
                        Some(Token::Ident(w)) if w == "right" => JoinKind::Right,
                        _ => JoinKind::Full,
                    };
                    self.eat_kw("outer");
                    self.expect_kw("join")?;
                    k
                } else if self.is_kw("natural") {
                    return Err("NATURAL JOIN belum didukung; pakai JOIN ... ON".into());
                } else {
                    break;
                };
                let table = self.parse_table_ref()?;
                let on = if kind == JoinKind::Cross {
                    None
                } else if self.eat_kw("on") {
                    Some(self.parse_expr()?)
                } else if self.eat_kw("using") {
                    let cols = self.parse_ident_list()?;
                    let left = sel.from_ref.as_ref().unwrap().visible_name().to_string();
                    let right = table.visible_name().to_string();
                    let mut cond: Option<Expr> = None;
                    for c in cols {
                        let eq = Expr::Binary(
                            Box::new(Expr::Column(format!("{}.{}", left, c))),
                            BinOp::Eq,
                            Box::new(Expr::Column(format!("{}.{}", right, c))),
                        );
                        cond = Some(match cond {
                            None => eq,
                            Some(p) => Expr::Binary(Box::new(p), BinOp::And, Box::new(eq)),
                        });
                    }
                    cond
                } else {
                    return Err("JOIN butuh ON atau USING".into());
                };
                sel.joins.push(Join { kind, table, on });
            }
            if sel.joins.is_empty() && sel.from_ref.as_ref().map_or(false, |r| r.subquery.is_none() && r.alias.is_none()) {
                sel.from_ref = None;
            }
        }
        if self.eat_kw("where") {
            sel.filter = Some(self.parse_expr()?);
        }
        if self.eat_kw("group") {
            self.expect_kw("by")?;
            loop {
                sel.group_by.push(self.parse_expr()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        if self.eat_kw("having") {
            sel.having = Some(self.parse_expr()?);
        }
        Ok(sel)
    }

    // ---------------- ekspresi (urut dari prioritas terendah) ----------------

    pub fn parse_expr(&mut self) -> Result<Expr, String> {
        self.parse_or()
    }

    fn parse_or(&mut self) -> Result<Expr, String> {
        let mut l = self.parse_and()?;
        while self.eat_kw("or") {
            let r = self.parse_and()?;
            l = Expr::Binary(Box::new(l), BinOp::Or, Box::new(r));
        }
        Ok(l)
    }

    fn parse_and(&mut self) -> Result<Expr, String> {
        let mut l = self.parse_not()?;
        while self.eat_kw("and") {
            let r = self.parse_not()?;
            l = Expr::Binary(Box::new(l), BinOp::And, Box::new(r));
        }
        Ok(l)
    }

    fn parse_not(&mut self) -> Result<Expr, String> {
        if self.eat_kw("not") {
            Ok(Expr::Not(Box::new(self.parse_not()?)))
        } else {
            self.parse_cmp()
        }
    }

    fn parse_cmp(&mut self) -> Result<Expr, String> {
        let l = self.parse_add()?;
        let op = match self.peek() {
            Some(Token::Eq) => Some(BinOp::Eq),
            Some(Token::Neq) => Some(BinOp::Neq),
            Some(Token::Lt) => Some(BinOp::Lt),
            Some(Token::Le) => Some(BinOp::Le),
            Some(Token::Gt) => Some(BinOp::Gt),
            Some(Token::Ge) => Some(BinOp::Ge),
            _ => None,
        };
        if let Some(op) = op {
            self.pos += 1;
            let r = self.parse_add()?;
            return Ok(Expr::Binary(Box::new(l), op, Box::new(r)));
        }
        if self.eat_kw("is") {
            let neg = self.eat_kw("not");
            if self.eat_kw("true") || self.eat_kw("false") {
                let want = matches!(&self.tokens[self.pos - 1], Token::Ident(w) if w == "true");
                // x IS TRUE  ==  coalesce(x = true, false)
                let e = Expr::Function(
                    "coalesce".into(),
                    vec![
                        Expr::Binary(Box::new(l), BinOp::Eq, Box::new(Expr::Literal(Value::Bool(want)))),
                        Expr::Literal(Value::Bool(false)),
                    ],
                );
                return Ok(if neg { Expr::Not(Box::new(e)) } else { e });
            }
            if self.eat_kw("distinct") {
                self.expect_kw("from")?;
                let r = self.parse_add()?;
                let e = Expr::Function("__distinct_from".into(), vec![l, r]);
                return Ok(if neg { Expr::Not(Box::new(e)) } else { e });
            }
            self.expect_kw("null")?;
            return Ok(Expr::IsNull(Box::new(l), neg));
        }
        let neg = if self.is_kw("not")
            && matches!(self.peek_at(1), Some(Token::Ident(s)) if s == "in" || s == "like" || s == "ilike" || s == "between")
        {
            self.pos += 1;
            true
        } else {
            false
        };
        if self.eat_kw("in") {
            self.expect(&Token::LParen)?;
            if self.is_kw("select") || self.is_kw("with") {
                let q = self.parse_select()?;
                self.expect(&Token::RParen)?;
                return Ok(Expr::InSubquery(Box::new(l), Box::new(q), neg));
            }
            let mut list = vec![self.parse_expr()?];
            while self.eat(&Token::Comma) {
                list.push(self.parse_expr()?);
            }
            self.expect(&Token::RParen)?;
            return Ok(Expr::InList(Box::new(l), list, neg));
        }
        if self.eat_kw("like") {
            let r = self.parse_add()?;
            return Ok(Expr::Like(Box::new(l), Box::new(r), neg));
        }
        if self.eat_kw("ilike") {
            let r = self.parse_add()?;
            let lower = |e| Expr::Function("lower".into(), vec![e]);
            return Ok(Expr::Like(Box::new(lower(l)), Box::new(lower(r)), neg));
        }
        if self.eat_kw("between") {
            let lo = self.parse_add()?;
            self.expect_kw("and")?;
            let hi = self.parse_add()?;
            let e = Expr::Binary(
                Box::new(Expr::Binary(Box::new(l.clone()), BinOp::Ge, Box::new(lo))),
                BinOp::And,
                Box::new(Expr::Binary(Box::new(l), BinOp::Le, Box::new(hi))),
            );
            return Ok(if neg { Expr::Not(Box::new(e)) } else { e });
        }
        if neg {
            return Err("syntax error setelah NOT".into());
        }
        Ok(l)
    }

    fn parse_add(&mut self) -> Result<Expr, String> {
        let mut l = self.parse_mul()?;
        loop {
            let op = match self.peek() {
                Some(Token::Plus) => BinOp::Add,
                Some(Token::Minus) => BinOp::Sub,
                Some(Token::Concat) => BinOp::Concat,
                _ => break,
            };
            self.pos += 1;
            let r = self.parse_mul()?;
            l = Expr::Binary(Box::new(l), op, Box::new(r));
        }
        Ok(l)
    }

    fn parse_mul(&mut self) -> Result<Expr, String> {
        let mut l = self.parse_unary()?;
        loop {
            let op = match self.peek() {
                Some(Token::Star) => BinOp::Mul,
                Some(Token::Slash) => BinOp::Div,
                Some(Token::Percent) => BinOp::Mod,
                _ => break,
            };
            self.pos += 1;
            let r = self.parse_unary()?;
            l = Expr::Binary(Box::new(l), op, Box::new(r));
        }
        Ok(l)
    }

    fn parse_unary(&mut self) -> Result<Expr, String> {
        if self.eat(&Token::Minus) {
            let e = self.parse_unary()?;
            return Ok(match e {
                Expr::Literal(Value::Int(i)) => Expr::Literal(Value::Int(-i)),
                Expr::Literal(Value::Float(f)) => Expr::Literal(Value::Float(-f)),
                Expr::Literal(Value::Decimal(d)) if d.m != i128::MIN => {
                    Expr::Literal(Value::Decimal(crate::decimal::Dec::new(-d.m, d.s)))
                }
                e => Expr::Neg(Box::new(e)),
            });
        }
        if self.eat(&Token::Plus) {
            return self.parse_unary();
        }
        let mut e = self.parse_primary()?;
        while self.eat(&Token::DoubleColon) {
            let (t, _) = self.parse_type()?;
            e = Expr::Cast(Box::new(e), t);
        }
        Ok(e)
    }

    fn parse_primary(&mut self) -> Result<Expr, String> {
        match self.next() {
            Some(Token::Number(s)) => {
                if !s.contains('.') && !s.contains('e') && !s.contains('E') {
                    if let Ok(i) = s.parse::<i64>() {
                        return Ok(Expr::Literal(Value::Int(i)));
                    }
                }
                if !s.contains('e') && !s.contains('E') {
                    if let Some(d) = crate::decimal::Dec::parse(&s) {
                        return Ok(Expr::Literal(Value::Decimal(d)));
                    }
                }
                s.parse::<f64>()
                    .map(|f| Expr::Literal(Value::Float(f)))
                    .map_err(|_| format!("angka tidak valid: {}", s))
            }
            Some(Token::Str(s)) => Ok(Expr::Literal(Value::Text(s))),
            Some(Token::Param(n)) => Ok(Expr::Param(n)),
            Some(Token::LParen) => {
                if self.is_kw("select") || self.is_kw("with") || self.is_kw("values") {
                    let q = self.parse_select()?;
                    self.expect(&Token::RParen)?;
                    return Ok(Expr::Subquery(Box::new(q)));
                }
                let e = self.parse_expr()?;
                if self.eat(&Token::Comma) {
                    return Err("row value (a, b) belum didukung".into());
                }
                self.expect(&Token::RParen)?;
                Ok(e)
            }
            Some(Token::QuotedIdent(s)) => self.finish_column(s),
            Some(Token::Ident(s)) if s.starts_with('@') => {
                // @@variabel_sistem / @variabel_user (MySQL)
                if let Some(v) = s.strip_prefix("@@") {
                    let v = v
                        .trim_start_matches("session.")
                        .trim_start_matches("global.")
                        .trim_start_matches("local.");
                    Ok(Expr::Function("__sysvar".into(), vec![Expr::Literal(Value::Text(v.into()))]))
                } else {
                    Ok(Expr::Function("__uservar".into(), vec![Expr::Literal(Value::Text(s[1..].into()))]))
                }
            }
            Some(Token::Ident(s)) => match s.as_str() {
                "true" => Ok(Expr::Literal(Value::Bool(true))),
                "false" => Ok(Expr::Literal(Value::Bool(false))),
                "null" => Ok(Expr::Literal(Value::Null)),
                "default" if self.peek() != Some(&Token::LParen) => {
                    Ok(Expr::Function("default".into(), vec![]))
                }
                "current_user" | "session_user" | "user" | "current_role" | "current_schema"
                | "current_catalog"
                    if self.peek() != Some(&Token::LParen) =>
                {
                    Ok(Expr::Function(s, vec![]))
                }
                "date" | "timestamp" | "timestamptz" | "interval" | "numeric" | "decimal"
                    if matches!(self.peek(), Some(Token::Str(_))) =>
                {
                    // literal bertipe: DATE '2024-01-01', INTERVAL '1 day'
                    self.pos -= 1;
                    let (t, _) = self.parse_type()?;
                    let Some(Token::Str(v)) = self.next() else { unreachable!() };
                    let mut lit = Expr::Cast(Box::new(Expr::Literal(Value::Text(v))), t);
                    if t == DataType::Interval {
                        // INTERVAL '3' DAY
                        if let Some(Token::Ident(u)) = self.peek().cloned() {
                            if matches!(u.as_str(), "year" | "month" | "day" | "hour" | "minute" | "second" | "week") {
                                self.pos += 1;
                                if let Expr::Cast(inner, _) = &lit {
                                    if let Expr::Literal(Value::Text(n)) = &**inner {
                                        lit = Expr::Cast(Box::new(Expr::Literal(Value::Text(format!("{} {}", n, u)))), t);
                                    }
                                }
                            }
                        }
                    }
                    Ok(lit)
                }
                "current_date" | "current_timestamp" | "localtimestamp" | "current_time" | "localtime"
                    if self.peek() != Some(&Token::LParen) =>
                {
                    Ok(Expr::Function(s, vec![]))
                }
                "case" => {
                    let operand = if self.is_kw("when") { None } else { Some(Box::new(self.parse_expr()?)) };
                    let mut whens = Vec::new();
                    while self.eat_kw("when") {
                        let w = self.parse_expr()?;
                        self.expect_kw("then")?;
                        let t = self.parse_expr()?;
                        whens.push((w, t));
                    }
                    if whens.is_empty() {
                        return Err("CASE butuh minimal satu WHEN".into());
                    }
                    let els = if self.eat_kw("else") { Some(Box::new(self.parse_expr()?)) } else { None };
                    self.expect_kw("end")?;
                    Ok(Expr::Case(operand, whens, els))
                }
                "exists" if self.peek() == Some(&Token::LParen) => {
                    self.pos += 1;
                    let q = self.parse_select()?;
                    self.expect(&Token::RParen)?;
                    Ok(Expr::Exists(Box::new(q), false))
                }
                "extract" if self.peek() == Some(&Token::LParen) => {
                    // EXTRACT(field FROM expr)
                    self.pos += 1;
                    let field = match self.next() {
                        Some(Token::Ident(f)) | Some(Token::Str(f)) | Some(Token::QuotedIdent(f)) => f.to_ascii_lowercase(),
                        _ => return Err("EXTRACT butuh nama field".into()),
                    };
                    self.expect_kw("from")?;
                    let e = self.parse_expr()?;
                    self.expect(&Token::RParen)?;
                    Ok(Expr::Function("date_part".into(), vec![Expr::Literal(Value::Text(field)), e]))
                }
                "cast" => {
                    self.expect(&Token::LParen)?;
                    let e = self.parse_expr()?;
                    self.expect_kw("as")?;
                    let (t, _) = self.parse_type()?;
                    self.expect(&Token::RParen)?;
                    Ok(Expr::Cast(Box::new(e), t))
                }
                _ if self.peek() == Some(&Token::LParen) => {
                    self.pos += 1;
                    if s == "count" && self.eat(&Token::Star) {
                        self.expect(&Token::RParen)?;
                        return self.maybe_over("count_star".into(), vec![], Expr::CountStar);
                    }
                    if crate::ast::is_aggregate_name(&s) && self.eat_kw("distinct") {
                        let e = self.parse_expr()?;
                        self.expect(&Token::RParen)?;
                        return Ok(Expr::Function(format!("{}_distinct", s), vec![e]));
                    }
                    if (s == "trim" || s == "btrim") && (self.is_kw("both") || self.is_kw("leading") || self.is_kw("trailing")) {
                        let mode = match self.next() { Some(Token::Ident(m)) => m, _ => unreachable!() };
                        let chars = if self.is_kw("from") { None } else { Some(self.parse_expr()?) };
                        self.expect_kw("from")?;
                        let e = self.parse_expr()?;
                        self.expect(&Token::RParen)?;
                        let f = match mode.as_str() { "leading" => "ltrim", "trailing" => "rtrim", _ => "btrim" };
                        let mut args = vec![e];
                        args.extend(chars);
                        return Ok(Expr::Function(f.into(), args));
                    }
                    if s == "substring" && !matches!(self.peek(), Some(Token::RParen)) {
                        // SUBSTRING(x FROM a FOR b)
                        let save = self.pos;
                        let e = self.parse_expr()?;
                        if self.eat_kw("from") {
                            let a = self.parse_expr()?;
                            let mut args = vec![e, a];
                            if self.eat_kw("for") {
                                args.push(self.parse_expr()?);
                            }
                            self.expect(&Token::RParen)?;
                            return Ok(Expr::Function(s, args));
                        }
                        self.pos = save;
                    }
                    if s == "position" {
                        // POSITION(sub IN str)
                        let save = self.pos;
                        if let Ok(sub) = self.parse_add() {
                            if self.eat_kw("in") {
                                let st = self.parse_expr()?;
                                self.expect(&Token::RParen)?;
                                return Ok(Expr::Function("strpos".into(), vec![st, sub]));
                            }
                        }
                        self.pos = save;
                    }
                    let mut args = Vec::new();
                    if !self.eat(&Token::RParen) {
                        loop {
                            args.push(self.parse_expr()?);
                            if !self.eat(&Token::Comma) {
                                break;
                            }
                        }
                        self.expect(&Token::RParen)?;
                    }
                    let plain = Expr::Function(s.clone(), args.clone());
                    self.maybe_over(s, args, plain)
                }
                _ if RESERVED.contains(&s.as_str()) => {
                    Err(format!("syntax error di dekat \"{}\"", s))
                }
                _ => self.finish_column(s),
            },
            _ => {
                self.pos -= 1;
                Err(format!("syntax error di dekat {}", self.peek_desc()))
            }
        }
    }

    /// `f(args) OVER (PARTITION BY .. ORDER BY .. [frame])` -> Function("__window", ..).
    /// Susunan argumen: [nama, frame, n_arg, arg.., n_partisi, partisi.., n_order, (expr, desc)..]
    /// frame: 0 = default (RANGE s/d baris sebaya), 1 = ROWS s/d baris ini, 2 = seluruh partisi.
    fn maybe_over(&mut self, name: String, args: Vec<Expr>, plain: Expr) -> Result<Expr, String> {
        if !self.eat_kw("over") {
            return Ok(plain);
        }
        self.expect(&Token::LParen)?;
        let mut parts = Vec::new();
        if self.eat_kw("partition") {
            self.expect_kw("by")?;
            loop {
                parts.push(self.parse_expr()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        let mut order = Vec::new();
        if self.eat_kw("order") {
            self.expect_kw("by")?;
            loop {
                let e = self.parse_expr()?;
                let desc = if self.eat_kw("desc") {
                    true
                } else {
                    self.eat_kw("asc");
                    false
                };
                if self.eat_kw("nulls") {
                    if !(self.eat_kw("first") || self.eat_kw("last")) {
                        return Err("NULLS butuh FIRST atau LAST".into());
                    }
                }
                order.push((e, desc));
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        let mut frame = 0i64;
        if self.is_kw("rows") || self.is_kw("range") {
            let rows = self.eat_kw("rows");
            if !rows {
                self.eat_kw("range");
            }
            let mut words = Vec::new();
            while let Some(Token::Ident(w)) = self.peek().cloned() {
                words.push(w);
                self.pos += 1;
            }
            let w = words.join(" ");
            frame = match w.as_str() {
                "unbounded preceding" | "between unbounded preceding and current row" => {
                    if rows { 1 } else { 0 }
                }
                "between unbounded preceding and unbounded following" => 2,
                _ => return Err(format!("frame window \"{}\" belum didukung", w)),
            };
        }
        self.expect(&Token::RParen)?;
        let mut a = vec![
            Expr::Literal(Value::Text(name)),
            Expr::Literal(Value::Int(frame)),
            Expr::Literal(Value::Int(args.len() as i64)),
        ];
        a.extend(args);
        a.push(Expr::Literal(Value::Int(parts.len() as i64)));
        a.extend(parts);
        a.push(Expr::Literal(Value::Int(order.len() as i64)));
        for (e, d) in order {
            a.push(e);
            a.push(Expr::Literal(Value::Bool(d)));
        }
        Ok(Expr::Function("__window".into(), a))
    }

    /// Kolom, mendukung "tabel.kolom" (prefix tabel diabaikan).
    /// Kolom, boleh berkualifikasi "tabel.kolom" (prefix schema dibuang).
    fn finish_column(&mut self, first: String) -> Result<Expr, String> {
        let mut parts = vec![first];
        while self.eat(&Token::Dot) {
            parts.push(self.parse_ident()?);
        }
        let n = parts.len();
        Ok(Expr::Column(if n >= 2 {
            format!("{}.{}", parts[n - 2], parts[n - 1])
        } else {
            parts.pop().unwrap()
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip_insert() {
        let s = parse_sql("INSERT INTO t (a, b) VALUES (1, 'x''y'), (-2, NULL)").unwrap();
        let sql = s[0].to_string();
        let s2 = parse_sql(&sql).unwrap();
        assert_eq!(s, s2);
    }

    #[test]
    fn select_roundtrip() {
        for q in [
            "SELECT DISTINCT a, count(*) AS n FROM t WHERE a > 1 AND b LIKE 'x%' GROUP BY a HAVING count(*) > 2 ORDER BY n DESC LIMIT 10 OFFSET 2",
            "WITH x AS (SELECT id FROM t) SELECT t.*, u.nama FROM t AS t LEFT JOIN u ON t.uid = u.id WHERE t.id IN (SELECT id FROM x) AND EXISTS (SELECT 1 FROM u WHERE u.id = 3)",
            "SELECT id, sum(jml) OVER (PARTITION BY akun ORDER BY tgl DESC) AS s, row_number() OVER (ORDER BY id) FROM m",
            "SELECT a FROM t UNION ALL SELECT b FROM u",
            "SELECT (SELECT max(id) FROM u), count(DISTINCT a), CASE WHEN a = 1 THEN 'x' ELSE 'y' END FROM (SELECT * FROM t) AS d CROSS JOIN v",
        ] {
            let s1 = parse_sql(q).unwrap();
            let Statement::Select(sel) = &s1[0] else { panic!() };
            let text = sel.to_string();
            let s2 = parse_sql(&text).unwrap_or_else(|e| panic!("{}: {}", text, e));
            assert_eq!(s1, s2, "{}", text);
        }
    }

    #[test]
    fn select_full() {
        let s = parse_sql("select a, count(*) as n from t where a > 1 and b like 'x%' group by a order by n desc limit 10 offset 2").unwrap();
        assert!(matches!(&s[0], Statement::Select(_)));
    }
}

enum TableConstraint {
    PrimaryKey(Vec<String>),
    Unique(Option<String>, Vec<String>),
    Check(Expr),
    ForeignKey(String, String, Option<String>, FkActions),
    Index(Option<String>, Vec<String>),
}

fn find_col<'a>(cols: &'a mut [ColumnDef], name: &str) -> Result<&'a mut ColumnDef, String> {
    cols.iter_mut()
        .find(|c| c.name == name)
        .ok_or_else(|| format!("kolom \"{}\" tidak ada", name))
}

pub fn empty_select() -> Select {
    Select {
        distinct: false,
        items: Vec::new(),
        from: None,
        from_ref: None,
        joins: Vec::new(),
        ctes: Vec::new(),
        set_ops: Vec::new(),
        filter: None,
        group_by: Vec::new(),
        having: None,
        order_by: Vec::new(),
        limit: None,
        offset: None,
    }
}
