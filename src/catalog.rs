//! Katalog tiruan PostgreSQL (pg_catalog / information_schema) untuk tool GUI
//! seperti Navicat, DBeaver, pgAdmin.
//!
//! Query katalog dari tool GUI biasanya rumit (JOIN, fungsi sistem). Daripada
//! menjalankannya apa adanya, AxeraSQL mengenali tabel katalog utama yang
//! di-query lalu mengisi setiap kolom output berdasarkan NAMA kolomnya
//! (mis. `relname`, `table_name`, `attname`). Kolom yang tidak dikenal = NULL.

use crate::engine::{Database, QueryResult, Table};
use crate::lexer::{tokenize, Token};
use crate::value::{DataType, Value};

pub const DB_NAME: &str = "axerasql";
/// Nama user admin bawaan AxeraSQL.
pub const AXERA_REPLICATION_COLS: &[&str] = &[
    "standby", "state", "mode", "sent_lsn", "acked_lsn", "primary_lsn", "lag_records", "last_ack_ms", "connected_since",
];
pub const DEFAULT_ADMIN: &str = "axera";

std::thread_local! {
    static SESSION_USER: std::cell::RefCell<Option<String>> = const { std::cell::RefCell::new(None) };
}

/// Catat user sesi yang sedang dijalankan thread ini (untuk current_user).
pub fn set_session_user(u: Option<&str>) {
    SESSION_USER.with(|c| {
        let mut c = c.borrow_mut();
        if c.as_deref() != u {
            *c = u.map(str::to_string);
        }
    });
}

pub fn session_user() -> String {
    SESSION_USER.with(|c| c.borrow().clone()).unwrap_or_else(|| DEFAULT_ADMIN.to_string())
}
const NS_PUBLIC: i64 = 2200;
const TABLE_OID_BASE: i64 = 16384;

fn type_info(t: DataType) -> (i64, &'static str, String, i64) {
    // (oid, typname, nama SQL, typlen)
    let (typname, sqlname) = t.pg_name();
    (t.pg_oid() as i64, typname, sqlname, t.pg_len() as i64)
}

fn text(s: &str) -> Value {
    Value::Text(s.to_string())
}

/// Tabel katalog utama yang di-query (setelah FROM pertama di level teratas).
fn main_source(tokens: &[Token]) -> String {
    let mut depth = 0i32;
    let mut i = 0;
    let mut seen_select = false;
    while i < tokens.len() {
        match &tokens[i] {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            Token::Ident(s) if s == "select" && depth == 0 => seen_select = true,
            Token::Ident(s) if s == "from" && depth == 0 && seen_select => {
                let mut j = i + 1;
                let mut name = String::new();
                while j < tokens.len() {
                    match &tokens[j] {
                        Token::Ident(s) | Token::QuotedIdent(s) => {
                            name = s.to_lowercase();
                            if matches!(tokens.get(j + 1), Some(Token::Dot)) {
                                j += 2;
                                continue;
                            }
                        }
                        _ => {}
                    }
                    break;
                }
                return name;
            }
            _ => {}
        }
        i += 1;
    }
    String::new()
}

/// Angka-angka (oid) dan string literal di dalam query, dipakai untuk menyaring baris.
fn literals(tokens: &[Token]) -> (Vec<i64>, Vec<String>) {
    let mut nums = Vec::new();
    let mut strs = Vec::new();
    for t in tokens {
        match t {
            Token::Number(n) => {
                if let Ok(v) = n.parse() {
                    nums.push(v);
                }
            }
            Token::Str(s) => {
                if let Ok(v) = s.parse() {
                    nums.push(v);
                }
                strs.push(s.clone())
            }
            _ => {}
        }
    }
    (nums, strs)
}

/// Tokenize yang toleran: operator khusus PostgreSQL (~, !~, @>, dll) diganti spasi.
pub fn lenient_tokens(sql: &str) -> Vec<Token> {
    if let Ok(t) = tokenize(sql) {
        return t;
    }
    let cleaned: String = sql
        .chars()
        .map(|c| {
            if matches!(
                c,
                '~' | '!' | '@' | '#' | '^' | '&' | '?' | '[' | ']' | '{' | '}' | '`' | '\\'
            ) {
                ' '
            } else {
                c
            }
        })
        .collect();
    tokenize(&cleaned).unwrap_or_default()
}

pub fn answer(db: &Database, sql: &str, cols: &[String]) -> QueryResult {
    let tokens = lenient_tokens(sql);
    let lower = sql.to_lowercase();
    let source = main_source(&tokens);
    let star: Vec<String>;
    let select_star = tokens
        .windows(2)
        .any(|w| w[0] == Token::Ident("select".into()) && w[1] == Token::Star);
    let cols = if source == "axera_replication" && select_star {
        star = AXERA_REPLICATION_COLS.iter().map(|s| s.to_string()).collect();
        &star[..]
    } else {
        cols
    };
    let (nums, strs) = literals(&tokens);
    let tables: Vec<&Table> = db.all_tables();

    // Saring tabel bila query menyebut oid atau nama tabel tertentu.
    let pick_tables = || -> Vec<&Table> {
        let by_oid: Vec<&Table> = tables
            .iter()
            .copied()
            .filter(|t| nums.contains(&(TABLE_OID_BASE + t.table_id() as i64)))
            .collect();
        if !by_oid.is_empty() {
            return by_oid;
        }
        let by_name: Vec<&Table> = tables
            .iter()
            .copied()
            .filter(|t| strs.iter().any(|s| *s == t.name))
            .collect();
        if !by_name.is_empty() {
            return by_name;
        }
        tables.clone()
    };

    let mut rows: Vec<Vec<Value>> = Vec::new();
    let mut emit = |f: &dyn Fn(&str) -> Value| {
        rows.push(cols.iter().map(|c| f(c.to_lowercase().as_str())).collect());
    };

    // Query yang menggabungkan pg_class dengan katalog relasi lain (index, pewarisan,
    // constraint, trigger, dll) tidak punya padanan di AxeraSQL -> hasil kosong.
    const RELATED: &[&str] = &[
        "pg_inherits",
        "pg_index",
        "pg_constraint",
        "pg_trigger",
        "pg_policy",
        "pg_publication",
        "pg_statistic_ext",
        "pg_rewrite",
        "pg_partitioned_table",
        "pg_sequence",
        "pg_depend",
        "pg_foreign_table",
    ];
    let related = RELATED.iter().any(|r| lower.contains(r));
    let source = if related && matches!(source.as_str(), "pg_class" | "pg_attribute") {
        String::new()
    } else {
        source
    };

    match source.as_str() {
        "pg_database" => emit(&|c| match c {
            "oid" => Value::Int(1),
            "datname" | "databasename" | "name" => text(DB_NAME),
            "datistemplate" => Value::Bool(false),
            "datallowconn" => Value::Bool(true),
            "databaseowner" | "owner" | "rolname" | "datdba" => text(DEFAULT_ADMIN),
            "datcollate" | "datctype" => text("C"),
            "datconnlimit" => Value::Int(-1),
            "spcname" | "tablespace" => text("pg_default"),
            "encoding" => Value::Int(6),
            "encodingname" | "pg_encoding_to_char" => text("UTF8"),
            _ => Value::Null,
        }),
        "pg_tablespace" => emit(&|c| match c {
            "oid" => Value::Int(1663),
            "spcname" | "name" => text("pg_default"),
            "spcowner" | "owner" => text(DEFAULT_ADMIN),
            _ => Value::Null,
        }),
        "pg_roles" | "pg_user" | "pg_authid" | "pg_shadow" => emit(&|c| match c {
            "oid" | "usesysid" => Value::Int(10),
            "rolname" | "usename" | "name" => text(DEFAULT_ADMIN),
            "rolsuper" | "usesuper" | "rolinherit" | "rolcreaterole" | "rolcreatedb"
            | "rolcanlogin" | "usecreatedb" => Value::Bool(true),
            "rolconnlimit" => Value::Int(-1),
            _ => Value::Null,
        }),
        "pg_namespace" | "schemata" => {
            // hanya schema public yang berisi tabel pengguna
            let compact = lower.replace(' ', "");
            let only_system =
                compact.contains("='pg_catalog'") || compact.contains("='information_schema'");
            if !only_system || compact.contains("'public'") {
                emit(&|c| match c {
                    "oid" | "nspoid" => Value::Int(NS_PUBLIC),
                    "nspname" | "schemaname" | "schema_name" | "name" => text("public"),
                    "nspowner" | "owner" | "schema_owner" | "rolname" => text(DEFAULT_ADMIN),
                    "catalog_name" => text(DB_NAME),
                    _ => Value::Null,
                });
            }
        }
        "pg_class" | "pg_tables" | "tables" | "pg_stat_user_tables" | "pg_statio_user_tables" => {
            // relkind: hanya tabel biasa ('r') yang kita punya
            let where_part = lower
                .split(" where ")
                .skip(1)
                .collect::<Vec<_>>()
                .join(" where ");
            let wants_tables = !where_part.contains("relkind") || where_part.contains("'r'");
            let views_only =
                source == "tables" && lower.contains("'view'") && !lower.contains("'base table'");
            if wants_tables && !views_only {
                for t in pick_tables() {
                    let oid = TABLE_OID_BASE + t.table_id() as i64;
                    let n = t.row_count() as i64;
                    let has_index = t.has_any_index();
                    emit(&|c| match c {
                        "oid" | "relid" | "tableoid" | "table_oid" => Value::Int(oid),
                        "relname" | "tablename" | "table_name" | "name" => text(&t.name),
                        "relnamespace" => Value::Int(NS_PUBLIC),
                        "nspname" | "schemaname" | "table_schema" | "schema" => text("public"),
                        "table_catalog" => text(DB_NAME),
                        "relkind" => text("r"),
                        "type" => text("table"),
                        "table_type" => text("BASE TABLE"),
                        "relowner" | "owner" | "tableowner" | "rolname" => text(DEFAULT_ADMIN),
                        "reltuples" | "n_live_tup" | "rows" | "row_count" => Value::Int(n),
                        "relhasindex" | "hasindexes" => Value::Bool(has_index),
                        "relpersistence" => text("p"),
                        "relnatts" => Value::Int(t.columns.len() as i64),
                        "is_insertable_into" => text("YES"),
                        "relhaspkey" => Value::Bool(t.columns.iter().any(|c| c.primary_key)),
                        "hasrules" | "hastriggers" | "relhasrules" | "relhastriggers"
                        | "relhasoids" | "relispartition" | "relrowsecurity" => Value::Bool(false),
                        "spcname" | "tablespace" => text("pg_default"),
                        _ => Value::Null,
                    });
                }
            }
        }
        "pg_attribute" | "columns" => {
            for t in pick_tables() {
                let oid = TABLE_OID_BASE + t.table_id() as i64;
                for (i, col) in t.columns.iter().enumerate() {
                    let (toid, typname, sqlname, typlen) = type_info(col.dtype);
                    let serial = col.auto_increment;
                    emit(&|c| match c {
                        "attrelid" | "relid" | "oid" | "table_oid" => Value::Int(oid),
                        "relname" | "table_name" | "tablename" => text(&t.name),
                        "nspname" | "table_schema" | "schemaname" => text("public"),
                        "table_catalog" => text(DB_NAME),
                        "attname" | "column_name" | "name" | "field" => text(&col.name),
                        "attnum" | "ordinal_position" | "position" => Value::Int(i as i64 + 1),
                        "atttypid" | "typid" | "type_oid" => Value::Int(toid),
                        "typname" | "udt_name" => text(typname),
                        "data_type" | "format_type" | "type" | "typename" | "full_type" => {
                            text(&sqlname)
                        }
                        "attlen" | "typlen" => Value::Int(typlen),
                        "atttypmod" | "typmod" => Value::Int(col.dtype.pg_typmod() as i64),
                        "attnotnull" | "notnull" => Value::Bool(col.not_null),
                        "is_nullable" => text(if col.not_null { "NO" } else { "YES" }),
                        "atthasdef" | "hasdefault" => Value::Bool(serial || col.default.is_some()),
                        "column_default" | "adsrc" | "default_value" | "defaultvalue"
                        | "pg_get_expr" => {
                            if serial {
                                text(&format!("nextval('{}_{}_seq'::regclass)", t.name, col.name))
                            } else if let Some(d) = &col.default {
                                text(&d.to_string())
                            } else {
                                Value::Null
                            }
                        }
                        "attisdropped" | "attislocal_false" => Value::Bool(false),
                        "attislocal" => Value::Bool(true),
                        "attidentity" | "attgenerated" => text(""),
                        "is_identity" | "is_generated" => text("NO"),
                        "is_updatable" => text("YES"),
                        "isprimarykey" | "is_primary_key" | "primarykey" => {
                            Value::Bool(col.primary_key)
                        }
                        _ => Value::Null,
                    });
                }
            }
        }
        "pg_type" => {
            for t in [
                DataType::Int,
                DataType::Float,
                DataType::Text,
                DataType::Bool,
                DataType::Decimal(crate::decimal::FREE),
                DataType::Date,
                DataType::Timestamp,
                DataType::Interval,
            ] {
                let (oid, typname, _, typlen) = type_info(t);
                emit(&|c| match c {
                    "oid" => Value::Int(oid),
                    "typname" | "name" => text(typname),
                    "typlen" => Value::Int(typlen),
                    "typnamespace" => Value::Int(11),
                    "nspname" => text("pg_catalog"),
                    "typtype" => text("b"),
                    _ => Value::Null,
                });
            }
        }
        "axera_replication" => {
            if let Some(h) = crate::repl::hub() {
                let sync_n = h.cfg.sync_replicas;
                let mut reps = h.replicas();
                reps.sort_by(|a, b| b.acked.cmp(&a.acked));
                let lsn_now = h.current_lsn();
                for (i, r) in reps.iter().enumerate() {
                    emit(&|c| match c {
                        "standby" | "addr" => text(&r.addr),
                        "state" => text(if r.catching_up { "catchup" } else { "streaming" }),
                        "sent_lsn" => Value::Int(r.sent as i64),
                        "acked_lsn" => Value::Int(r.acked as i64),
                        "primary_lsn" => Value::Int(lsn_now as i64),
                        "lag_records" => Value::Int(lsn_now.saturating_sub(r.acked) as i64),
                        "last_ack_ms" => Value::Int(r.last_ack.elapsed().as_millis() as i64),
                        "mode" | "sync_state" => text(if sync_n == 0 { "async" } else if i < sync_n { "sync" } else { "potential" }),
                        "connected_since" => Value::Int(r.since as i64),
                        _ => Value::Null,
                    });
                }
            }
        }
        // nama kompatibilitas untuk tool pemantau gaya PostgreSQL
        "pg_stat_replication" => {
            if let Some(h) = crate::repl::hub() {
                let sync_n = h.cfg.sync_replicas;
                let mut reps = h.replicas();
                reps.sort_by(|a, b| b.acked.cmp(&a.acked));
                for (i, r) in reps.iter().enumerate() {
                    let lsn_now = h.current_lsn();
                    emit(&|c| match c {
                        "pid" => Value::Int(i as i64 + 1),
                        "usename" => text("replication"),
                        "application_name" => text("axerasql-standby"),
                        "client_addr" | "client_hostname" => text(r.addr.rsplit_once(':').map_or(&r.addr, |x| x.0)),
                        "client_port" => Value::Int(r.addr.rsplit_once(':').and_then(|x| x.1.parse().ok()).unwrap_or(0)),
                        "state" => text(if r.catching_up { "catchup" } else { "streaming" }),
                        "sent_lsn" => text(&crate::repl::fmt_lsn(r.sent)),
                        "write_lsn" | "flush_lsn" | "replay_lsn" => text(&crate::repl::fmt_lsn(r.acked)),
                        "lag_records" => Value::Int(lsn_now.saturating_sub(r.acked) as i64),
                        "reply_time" => Value::Int(r.last_ack.elapsed().as_millis() as i64),
                        "sync_priority" => Value::Int(if sync_n > 0 { 1 } else { 0 }),
                        "sync_state" => text(if sync_n == 0 { "async" } else if i < sync_n { "sync" } else { "potential" }),
                        "backend_start" => Value::Int(r.since as i64),
                        _ => Value::Null,
                    });
                }
            }
        }
        "" => emit(&|c| match c {
            "pg_is_in_recovery" | "axera_is_standby" => Value::Bool(crate::repl::is_standby()),
            _ => Value::Null,
        }),
        _ => {}
    }

    // tipe kolom mengikuti nilai (agar boolean dikirim sebagai 't'/'f', angka sebagai angka)
    let types: Vec<DataType> = (0..cols.len())
        .map(|i| {
            rows.iter()
                .find_map(|r| r[i].dtype())
                .unwrap_or(DataType::Text)
        })
        .collect();
    QueryResult {
        columns: Some(cols.iter().cloned().zip(types).collect()),
        tag: format!("SELECT {}", rows.len()),
        rows,
    }
}
