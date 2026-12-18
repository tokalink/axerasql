//! Parser: mengubah token menjadi AST (recursive descent).

use crate::ast::*;
use crate::lexer::{tokenize, Token};
use crate::value::{DataType, Value};

pub fn parse_sql(sql: &str) -> Result<Vec<Statement>, String> {
    let tokens = tokenize(sql)?;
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
            "select" => Ok(Statement::Select(self.parse_select()?)),
            "create" => self.parse_create(),
            "drop" => self.parse_drop(),
            "insert" => self.parse_insert(),
            "update" => self.parse_update(),
            "delete" => self.parse_delete(),
            "alter" => self.parse_alter(),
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
            "commit" | "end" => {
                self.pos += 1;
                self.skip_rest();
                Ok(Statement::Commit)
            }
            "rollback" | "abort" => {
                self.pos += 1;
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

    fn parse_create(&mut self) -> Result<Statement, String> {
        self.expect_kw("create")?;
        if self.is_kw("database") || self.is_kw("schema") {
            return Err(
                "AxeraSQL tahap ini baru punya satu database (axerasql) dan schema public; buat tabel langsung di sana".into(),
            );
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
            let column = self.parse_ident()?;
            let name = name.unwrap_or_else(|| format!("{}_{}_idx", table, column));
            if self.eat(&Token::Comma) {
                return Err("index multi-kolom belum didukung".into());
            }
            self.expect(&Token::RParen)?;
            return Ok(Statement::CreateIndex {
                name,
                table,
                column,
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
        loop {
            let cname = if self.eat_kw("constraint") { Some(self.parse_ident()?) } else { None };
            if self.is_kw("primary") || self.is_kw("unique") || self.is_kw("foreign") || self.is_kw("check")
                || (self.is_kw("key") || self.is_kw("index")) && cname.is_none()
            {
                match self.parse_table_constraint()? {
                    TableConstraint::PrimaryKey(cols) | TableConstraint::Unique(cols) if cols.len() > 1 => {
                        return Err("PRIMARY KEY/UNIQUE multi-kolom belum didukung; pakai satu kolom".into())
                    }
                    TableConstraint::PrimaryKey(cols) => {
                        let c = find_col(&mut columns, &cols[0])?;
                        c.primary_key = true;
                        c.not_null = true;
                    }
                    TableConstraint::Unique(cols) => find_col(&mut columns, &cols[0])?.unique = true,
                    TableConstraint::Check(e) => {
                        let n = cname.unwrap_or_else(|| format!("{}_check{}", name, checks.len() + 1));
                        checks.push((n, e));
                    }
                    TableConstraint::ForeignKey(col, t, pc) => {
                        find_col(&mut columns, &col)?.references = Some((t, pc))
                    }
                    TableConstraint::Index => {}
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
        if columns.iter().filter(|c| c.primary_key).count() > 1 {
            return Err("hanya boleh satu PRIMARY KEY".into());
        }
        Ok(Statement::CreateTable {
            name,
            columns,
            checks,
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
                self.skip_fk_actions()?;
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
    fn skip_fk_actions(&mut self) -> Result<(), String> {
        while self.is_kw("on") || self.is_kw("match") || self.is_kw("deferrable") || self.is_kw("initially") {
            if self.eat_kw("match") || self.eat_kw("initially") {
                self.next();
                continue;
            }
            if self.eat_kw("deferrable") {
                continue;
            }
            self.expect_kw("on")?;
            if !self.eat_kw("delete") {
                self.expect_kw("update")?;
            }
            if self.eat_kw("restrict") {
            } else if self.eat_kw("no") {
                self.expect_kw("action")?;
            } else if self.is_kw("cascade") || self.is_kw("set") {
                return Err("ON DELETE/UPDATE CASCADE/SET NULL belum didukung (hanya RESTRICT / NO ACTION)".into());
            }
        }
        Ok(())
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

    fn parse_table_constraint(&mut self) -> Result<TableConstraint, String> {
        if self.eat_kw("primary") {
            self.expect_kw("key")?;
            return Ok(TableConstraint::PrimaryKey(self.parse_ident_list()?));
        }
        if self.eat_kw("unique") {
            if !self.eat_kw("key") {
                self.eat_kw("index");
            }
            if !matches!(self.peek(), Some(Token::LParen)) {
                self.parse_ident()?; // nama index MySQL
            }
            return Ok(TableConstraint::Unique(self.parse_ident_list()?));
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
            self.skip_fk_actions()?;
            return Ok(TableConstraint::ForeignKey(cols[0].clone(), t, pc));
        }
        // MySQL: KEY idx (col) / INDEX idx (col) di dalam CREATE TABLE -> diabaikan
        if self.eat_kw("key") || self.eat_kw("index") {
            if !matches!(self.peek(), Some(Token::LParen)) {
                self.parse_ident()?;
            }
            self.parse_ident_list()?;
            return Ok(TableConstraint::Index);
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
            TableConstraint::Unique(c) | TableConstraint::PrimaryKey(c) if c.len() == 1 => {
                AlterAction::AddUnique(name, c[0].clone())
            }
            TableConstraint::ForeignKey(c, t, pc) => AlterAction::AddForeignKey(c, t, pc),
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
        self.expect_kw("insert")?;
        self.expect_kw("into")?;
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
        if self.eat_kw("default") {
            self.expect_kw("values")?;
            return Ok(Statement::Insert {
                table,
                columns: Some(vec![]),
                rows: vec![vec![]],
                returning: if self.eat_kw("returning") { self.parse_select_items()? } else { vec![] },
            });
        }
        if !self.eat_kw("value") {
            self.expect_kw("values")?;
        }
        loop {
            self.expect(&Token::LParen)?;
            let mut row = vec![self.parse_expr()?];
            while self.eat(&Token::Comma) {
                row.push(self.parse_expr()?);
            }
            self.expect(&Token::RParen)?;
            rows.push(row);
            if !self.eat(&Token::Comma) {
                break;
            }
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
            returning,
        })
    }

    fn parse_update(&mut self) -> Result<Statement, String> {
        self.expect_kw("update")?;
        let table = self.parse_table_name()?;
        self.expect_kw("set")?;
        let mut assignments = Vec::new();
        loop {
            let col = self.parse_ident()?;
            self.expect(&Token::Eq)?;
            assignments.push((col, self.parse_expr()?));
            if !self.eat(&Token::Comma) {
                break;
            }
        }
        let filter = if self.eat_kw("where") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Statement::Update {
            table,
            assignments,
            filter,
        })
    }

    fn parse_delete(&mut self) -> Result<Statement, String> {
        self.expect_kw("delete")?;
        self.expect_kw("from")?;
        let table = self.parse_table_name()?;
        let filter = if self.eat_kw("where") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        Ok(Statement::Delete { table, filter })
    }

    fn parse_select_items(&mut self) -> Result<Vec<SelectItem>, String> {
        let mut items = Vec::new();
        loop {
            if self.eat(&Token::Star) {
                items.push(SelectItem::Wildcard);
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
        if self.eat(&Token::LParen) {
            let s = self.parse_select()?;
            self.expect(&Token::RParen)?;
            return Ok(s);
        }
        self.expect_kw("select")?;
        let items = self.parse_select_items()?;
        let from = if self.eat_kw("from") {
            let t = self.parse_table_name()?;
            // alias tabel (FROM users u) diterima tapi diabaikan
            if self.eat_kw("as") {
                self.parse_ident()?;
            } else if let Some(Token::Ident(s)) = self.peek() {
                if !RESERVED.contains(&s.as_str()) {
                    self.pos += 1;
                }
            }
            if self.is_kw("join") || self.is_kw("inner") || self.is_kw("left") {
                return Err("JOIN belum didukung (direncanakan di tahap 3)".into());
            }
            Some(t)
        } else {
            None
        };
        let filter = if self.eat_kw("where") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let mut group_by = Vec::new();
        if self.eat_kw("group") {
            self.expect_kw("by")?;
            loop {
                group_by.push(self.parse_expr()?);
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        let having = if self.eat_kw("having") {
            Some(self.parse_expr()?)
        } else {
            None
        };
        let mut order_by = Vec::new();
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
                order_by.push(OrderItem { expr, desc });
                if !self.eat(&Token::Comma) {
                    break;
                }
            }
        }
        let mut limit = None;
        let mut offset = None;
        loop {
            if self.eat_kw("limit") {
                if self.eat_kw("all") {
                    continue;
                }
                limit = Some(self.parse_expr()?);
            } else if self.eat_kw("offset") {
                offset = Some(self.parse_expr()?);
                self.eat_kw("rows");
            } else {
                break;
            }
        }
        Ok(Select {
            items,
            from,
            filter,
            group_by,
            having,
            order_by,
            limit,
            offset,
        })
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
                let e = self.parse_expr()?;
                self.expect(&Token::RParen)?;
                Ok(e)
            }
            Some(Token::QuotedIdent(s)) => self.finish_column(s),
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
                        return Ok(Expr::CountStar);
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
                    Ok(Expr::Function(s, args))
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

    /// Kolom, mendukung "tabel.kolom" (prefix tabel diabaikan).
    fn finish_column(&mut self, first: String) -> Result<Expr, String> {
        let mut name = first;
        while self.eat(&Token::Dot) {
            name = self.parse_ident()?;
        }
        Ok(Expr::Column(name))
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
    fn select_full() {
        let s = parse_sql("select a, count(*) as n from t where a > 1 and b like 'x%' group by a order by n desc limit 10 offset 2").unwrap();
        assert!(matches!(&s[0], Statement::Select(_)));
    }
}

enum TableConstraint {
    PrimaryKey(Vec<String>),
    Unique(Vec<String>),
    Check(Expr),
    ForeignKey(String, String, Option<String>),
    Index,
}

fn find_col<'a>(cols: &'a mut [ColumnDef], name: &str) -> Result<&'a mut ColumnDef, String> {
    cols.iter_mut()
        .find(|c| c.name == name)
        .ok_or_else(|| format!("kolom \"{}\" tidak ada", name))
}
