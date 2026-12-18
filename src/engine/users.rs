//! User, password ter-hash (SCRAM-SHA-256 + mysql_native_password), dan hak akses tabel.

use super::*;
use crate::auth::Credentials;

#[derive(Clone, Debug)]
pub struct User {
    pub name: String,
    pub creds: Option<Credentials>,
    pub superuser: bool,
    /// hak akses per tabel; kunci "" = semua tabel
    pub grants: HashMap<String, u8>,
}

impl User {
    pub fn can(&self, table: &str, need: u8) -> bool {
        if self.superuser {
            return true;
        }
        let have = self.grants.get(table).copied().unwrap_or(0) | self.grants.get("").copied().unwrap_or(0);
        have & need == need
    }
}

fn creds_from(pw: &str) -> Credentials {
    if pw.starts_with("SCRAM-SHA-256$") {
        if let Some(c) = Credentials::decode(pw) {
            return c;
        }
    }
    Credentials::from_password(pw)
}

/// Kumpulkan (tabel, hak) yang dibutuhkan sebuah statement.
fn needs(stmt: &Statement, out: &mut Vec<(String, u8)>) {
    fn sel(s: &Select, out: &mut Vec<(String, u8)>, ctes: &mut Vec<String>) {
        for (n, q) in &s.ctes {
            sel(q, out, ctes);
            ctes.push(n.clone());
        }
        let add = |name: &str, out: &mut Vec<(String, u8)>| {
            if !name.is_empty() && !ctes.iter().any(|c| c == name) {
                out.push((name.to_string(), PRIV_SELECT));
            }
        };
        match &s.from_ref {
            Some(r) => match &r.subquery {
                Some(q) => sel(q, out, &mut ctes.clone()),
                None => add(&r.name, out),
            },
            None => {
                if let Some(f) = &s.from {
                    add(f, out);
                }
            }
        }
        for j in &s.joins {
            match &j.table.subquery {
                Some(q) => sel(q, out, &mut ctes.clone()),
                None => add(&j.table.name, out),
            }
        }
        for (_, _, q) in &s.set_ops {
            sel(q, out, &mut ctes.clone());
        }
        let mut c = s.clone();
        let mut subs = Vec::new();
        c.for_each_expr_mut(&mut |e| match e {
            Expr::Subquery(q) | Expr::Exists(q, _) | Expr::InSubquery(_, q, _) => subs.push((**q).clone()),
            _ => {}
        });
        for q in subs {
            sel(&q, out, &mut ctes.clone());
        }
    }
    fn expr_subs(stmt: &Statement, out: &mut Vec<(String, u8)>) {
        let mut c = stmt.clone();
        let mut subs = Vec::new();
        c.for_each_expr_mut(&mut |e| match e {
            Expr::Subquery(q) | Expr::Exists(q, _) | Expr::InSubquery(_, q, _) => subs.push((**q).clone()),
            _ => {}
        });
        for q in subs {
            sel(&q, out, &mut Vec::new());
        }
    }
    match stmt {
        Statement::Select(s) => sel(s, out, &mut Vec::new()),
        Statement::Insert { table, select, on_conflict, returning, .. } => {
            let mut p = PRIV_INSERT;
            if matches!(on_conflict, Some(OnConflict { action: ConflictAction::Update(..), .. })) {
                p |= PRIV_UPDATE;
            }
            if !returning.is_empty() {
                p |= PRIV_SELECT;
            }
            out.push((table.clone(), p));
            if let Some(q) = select {
                sel(q, out, &mut Vec::new());
            }
            expr_subs(stmt, out);
        }
        Statement::Update { table, filter, returning, .. } => {
            let mut p = PRIV_UPDATE;
            if filter.is_some() || !returning.is_empty() {
                p |= PRIV_SELECT;
            }
            out.push((table.clone(), p));
            expr_subs(stmt, out);
        }
        Statement::Delete { table, filter, returning } => {
            let mut p = PRIV_DELETE;
            if filter.is_some() || !returning.is_empty() {
                p |= PRIV_SELECT;
            }
            out.push((table.clone(), p));
            expr_subs(stmt, out);
        }
        Statement::Truncate(t) => out.push((t.clone(), PRIV_DELETE)),
        _ => {}
    }
}

impl Database {
    pub fn user(&self, name: &str) -> Option<&User> {
        self.users.get(name)
    }

    pub fn has_users(&self) -> bool {
        !self.users.is_empty()
    }

    pub fn user_names(&self) -> Vec<(String, bool)> {
        let mut v: Vec<(String, bool)> = self.users.values().map(|u| (u.name.clone(), u.superuser)).collect();
        v.sort();
        v
    }

    /// Versi data user/hak akses; berubah setiap ada CREATE/ALTER/DROP USER atau GRANT.
    pub fn auth_epoch(&self) -> u64 {
        self.auth_epoch
    }

    /// Periksa hak akses `user` untuk menjalankan `stmt`.
    /// `user = None` berarti mode tanpa autentikasi (hanya localhost) = superuser.
    pub fn check_access(&self, user: Option<&str>, stmt: &Statement) -> Result<(), DbError> {
        let Some(name) = user else { return Ok(()) };
        let u = self
            .users
            .get(name)
            .ok_or_else(|| DbError::new("28000", format!("user \"{}\" tidak ada lagi", name)))?;
        if u.superuser {
            return Ok(());
        }
        let denied = |what: String| DbError::new("42501", format!("akses ditolak: {}", what));
        match stmt {
            Statement::Select(_)
            | Statement::Insert { .. }
            | Statement::Update { .. }
            | Statement::Delete { .. }
            | Statement::Truncate(_) => {
                let mut need = Vec::new();
                needs(stmt, &mut need);
                for (t, p) in need {
                    if !u.can(&t, p) {
                        return Err(denied(format!("butuh hak {} pada tabel \"{}\"", priv_names(p), t)));
                    }
                }
                Ok(())
            }
            Statement::AlterUser { name: target, password, superuser: None, rename: None }
                if target == name && password.is_some() =>
            {
                Ok(()) // user boleh mengganti password sendiri
            }
            Statement::Begin
            | Statement::Commit
            | Statement::Rollback
            | Statement::Set
            | Statement::Show(_)
            | Statement::ShowTables
            | Statement::Catalog { .. }
            | Statement::Deallocate(_)
            | Statement::Savepoint(_)
            | Statement::ReleaseSavepoint(_)
            | Statement::RollbackTo(_) => Ok(()),
            _ => Err(denied("perintah ini hanya untuk superuser".into())),
        }
    }

    pub(super) fn exec_user_stmt(&mut self, tx: TxId, stmt: &Statement) -> Result<QueryResult, DbError> {
        // statement yang dicatat ke WAL memakai verifier, bukan password asli
        let logged: Statement;
        let tag;
        match stmt {
            Statement::CreateUser { name, password, superuser, if_not_exists } => {
                if self.users.contains_key(name) {
                    if *if_not_exists {
                        return Ok(QueryResult::command("CREATE ROLE"));
                    }
                    return Err(DbError::new("42710", format!("user \"{}\" sudah ada", name)));
                }
                if name.is_empty() || name.len() > 63 {
                    return Err(DbError::new("42602", "nama user tidak valid"));
                }
                let creds = password.as_deref().map(creds_from);
                logged = Statement::CreateUser {
                    name: name.clone(),
                    password: creds.as_ref().map(|c| c.encode()),
                    superuser: *superuser,
                    if_not_exists: false,
                };
                let old = self.users.clone();
                self.users.insert(
                    name.clone(),
                    User { name: name.clone(), creds, superuser: *superuser, grants: HashMap::new() },
                );
                self.log_ddl(tx, &logged, Undo::Users(old));
                tag = "CREATE ROLE";
            }
            Statement::AlterUser { name, password, superuser, rename } => {
                let old = self.users.clone();
                let u = self
                    .users
                    .get_mut(name)
                    .ok_or_else(|| DbError::new("42704", format!("user \"{}\" tidak ada", name)))?;
                let mut pw_enc = None;
                if let Some(p) = password {
                    let c = creds_from(p);
                    pw_enc = Some(c.encode());
                    u.creds = Some(c);
                }
                if let Some(s) = superuser {
                    u.superuser = *s;
                }
                if let Some(r) = rename {
                    if old.contains_key(r) {
                        return Err(DbError::new("42710", format!("user \"{}\" sudah ada", r)));
                    }
                    let mut u = self.users.remove(name).unwrap();
                    u.name = r.clone();
                    self.users.insert(r.clone(), u);
                }
                logged = Statement::AlterUser {
                    name: name.clone(),
                    password: pw_enc,
                    superuser: *superuser,
                    rename: rename.clone(),
                };
                self.log_ddl(tx, &logged, Undo::Users(old));
                tag = "ALTER ROLE";
            }
            Statement::DropUser { name, if_exists } => {
                if !self.users.contains_key(name) {
                    if *if_exists {
                        return Ok(QueryResult::command("DROP ROLE"));
                    }
                    return Err(DbError::new("42704", format!("user \"{}\" tidak ada", name)));
                }
                if self.users.get(name).map_or(false, |u| u.superuser)
                    && self.users.values().filter(|u| u.superuser).count() == 1
                {
                    return Err(DbError::new("55006", "tidak bisa menghapus superuser terakhir"));
                }
                let old = self.users.clone();
                self.users.remove(name);
                logged = stmt.clone();
                self.log_ddl(tx, &logged, Undo::Users(old));
                tag = "DROP ROLE";
            }
            Statement::Grant { privs, tables, user, revoke } => {
                for t in tables {
                    if !self.tables.contains_key(t) {
                        return Err(no_table(t));
                    }
                }
                let old = self.users.clone();
                let u = self
                    .users
                    .get_mut(user)
                    .ok_or_else(|| DbError::new("42704", format!("user \"{}\" tidak ada", user)))?;
                let keys: Vec<String> = if tables.is_empty() { vec![String::new()] } else { tables.clone() };
                for k in keys {
                    let e = u.grants.entry(k).or_insert(0);
                    if *revoke {
                        *e &= !*privs;
                    } else {
                        *e |= *privs;
                    }
                }
                if *revoke && tables.is_empty() {
                    for v in u.grants.values_mut() {
                        *v &= !*privs;
                    }
                }
                u.grants.retain(|_, v| *v != 0);
                logged = stmt.clone();
                self.log_ddl(tx, &logged, Undo::Users(old));
                tag = if *revoke { "REVOKE" } else { "GRANT" };
            }
            _ => unreachable!(),
        }
        self.auth_epoch += 1;
        Ok(QueryResult::command(tag))
    }

    /// Statement untuk menulis ulang user & hak akses saat CHECKPOINT.
    pub(super) fn user_snapshot(&self) -> Vec<Statement> {
        let mut out = Vec::new();
        let mut names: Vec<&String> = self.users.keys().collect();
        names.sort();
        for n in names {
            let u = &self.users[n];
            out.push(Statement::CreateUser {
                name: u.name.clone(),
                password: u.creds.as_ref().map(|c| c.encode()),
                superuser: u.superuser,
                if_not_exists: false,
            });
            let mut g: Vec<(&String, &u8)> = u.grants.iter().collect();
            g.sort();
            for (t, p) in g {
                out.push(Statement::Grant {
                    privs: *p,
                    tables: if t.is_empty() { vec![] } else { vec![t.clone()] },
                    user: u.name.clone(),
                    revoke: false,
                });
            }
        }
        out
    }

    /// Pastikan user admin dari opsi --user/--password ada dan password-nya sesuai.
    pub fn ensure_admin(&mut self, name: &str, password: &str) -> Result<(), DbError> {
        let ok = self
            .users
            .get(name)
            .map_or(false, |u| u.superuser && u.creds.as_ref().map_or(false, |c| c.check_plain(password)));
        if ok {
            return Ok(());
        }
        let stmt = if self.users.contains_key(name) {
            Statement::AlterUser {
                name: name.into(),
                password: Some(password.into()),
                superuser: Some(true),
                rename: None,
            }
        } else {
            Statement::CreateUser {
                name: name.into(),
                password: Some(password.into()),
                superuser: true,
                if_not_exists: false,
            }
        };
        self.execute(&stmt, 0)?;
        Ok(())
    }
}
