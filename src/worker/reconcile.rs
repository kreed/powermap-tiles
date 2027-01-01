//! Declarative schema fingerprint parser and online startup reconciler.
//!
//! Reads the single-source-of-truth definitions in `sql/` (`01_indexes.sql`,
//! `02_lowzoom.sql`, `06_grid_outbox.sql`, and `history/02_postload.sql`) and
//! reconciles drift on existing databases without manual one-off migrations:
//! - Helper functions (`00_helpers.sql`) and tile/outbox definitions (`03+`)
//! - Derived grid-solver sidecar tables (`schema_solver`)
//! - Low-zoom materialized views via `*_next` staging swap (`schema_mv:*`)
//! - Table indexes via `CREATE/DROP INDEX CONCURRENTLY` (`schema_idx:*`)

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use sqlx::{PgPool, Postgres, Row, pool::PoolConnection};
use tracing::{info, warn};

use super::db::{self, SessionAdvisoryLock};
use crate::meta;

const META_SOLVER_KEY: &str = "schema_solver";
const META_MV_PREFIX: &str = "schema_mv:";
const META_IDX_PREFIX: &str = "schema_idx:";
const PG_IDENT_MAX_BYTES: usize = 63;

// Matches `SYNC_ADVISORY_LOCK_KEY` in `history/sync.rs` and `sql/history/03_swap.sql`.
const HISTORY_SWAP_LOCK_KEY: i64 = 7_065_776_572_686_973;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReconcileSchemaReport {
    pub solver_reset: bool,
    pub matviews_rebuilt: Vec<String>,
    pub indexes_rebuilt: Vec<String>,
    pub indexes_dropped: Vec<String>,
}

#[derive(Debug, Clone)]
pub(crate) struct SolverTableSpec {
    pub name: String,
    pub create_sql: String,
}

#[derive(Debug, Clone)]
pub(crate) struct SolverSchemaSpec {
    pub tables: Vec<SolverTableSpec>,
    pub fingerprint: String,
}

#[derive(Debug, Clone)]
pub(crate) struct IndexSpec {
    pub name: String,
    pub table: String,
    pub unique: bool,
    pub tail_sql: String,
    pub fingerprint: String,
}

#[derive(Debug, Clone)]
pub(crate) struct MatviewSpec {
    pub name: String,
    pub requires_history: bool,
    pub query_sql: String,
    pub indexes: Vec<IndexSpec>,
    pub fingerprint: String,
}

#[derive(Debug, Clone)]
pub(crate) struct DeclarativeSpecs {
    pub solver: SolverSchemaSpec,
    pub matviews: Vec<MatviewSpec>,
    pub indexes: Vec<IndexSpec>,
}

/// Returns true for lowercase ASCII SQL identifiers safe to interpolate unquoted
/// into PostgreSQL DDL statements.
pub(crate) fn is_safe_sql_ident(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= PG_IDENT_MAX_BYTES
        && !s.as_bytes()[0].is_ascii_digit()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Build a deterministic staging identifier ending with `suffix` that always
/// fits PostgreSQL's 63-byte identifier limit and never equals `name`.
pub(crate) fn staging_ident(name: &str, suffix: &str) -> String {
    debug_assert!(!suffix.is_empty() && suffix.len() < 16);
    if name.len() + suffix.len() <= PG_IDENT_MAX_BYTES {
        return format!("{name}{suffix}");
    }
    let h = (fnv1a_128(name.as_bytes()) & 0xffff) as u16;
    let keep = PG_IDENT_MAX_BYTES - 5 - suffix.len();
    format!("{}_{h:04x}{suffix}", &name[..keep])
}

fn fnv1a_128(bytes: &[u8]) -> u128 {
    const OFFSET_BASIS: u128 = 0x6c62272e07bb014262b821756295c58d;
    const PRIME: u128 = 0x0000000001000000000000000000013b;
    let mut hash = OFFSET_BASIS;
    for &b in bytes {
        hash ^= u128::from(b);
        hash = hash.wrapping_mul(PRIME);
    }
    hash
}

fn parse_dollar_quote_tag(bytes: &[u8], start: usize) -> Option<usize> {
    if start >= bytes.len() || bytes[start] != b'$' {
        return None;
    }
    let mut i = start + 1;
    if i < bytes.len() && bytes[i] == b'$' {
        return Some(i + 1);
    }
    if i >= bytes.len() || !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
        return None;
    }
    i += 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
        i += 1;
    }
    if i < bytes.len() && bytes[i] == b'$' {
        Some(i + 1)
    } else {
        None
    }
}

fn scan_quoted_end(bytes: &[u8], start: usize, quote: u8) -> usize {
    let mut i = start + 1;
    while i < bytes.len() {
        if bytes[i] == quote {
            if i + 1 < bytes.len() && bytes[i + 1] == quote {
                i += 2;
                continue;
            }
            return i + 1;
        }
        i += 1;
    }
    bytes.len()
}

fn scan_block_comment_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start + 2;
    let mut depth = 1usize;
    while i + 1 < bytes.len() && depth > 0 {
        if bytes[i] == b'/' && bytes[i + 1] == b'*' {
            depth += 1;
            i += 2;
        } else if bytes[i] == b'*' && bytes[i + 1] == b'/' {
            depth -= 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    if depth > 0 { bytes.len() } else { i }
}

fn scan_dollar_quote_end(bytes: &[u8], start: usize, tag_end: usize) -> usize {
    let tag = &bytes[start..tag_end];
    let mut i = tag_end;
    while i + tag.len() <= bytes.len() {
        if &bytes[i..i + tag.len()] == tag {
            return i + tag.len();
        }
        i += 1;
    }
    bytes.len()
}

/// Split SQL source into top-level statements while respecting `'...'`, `"..."`,
/// `$$...$$` / `$tag$...$tag$` literals, `--` line comments, and nested `/* ... */`
/// block comments.
pub(crate) fn split_sql_statements(sql: &str) -> Vec<String> {
    let bytes = sql.as_bytes();
    let mut stmts = Vec::new();
    let mut cur = String::new();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            let end = scan_quoted_end(bytes, i, bytes[i]);
            cur.push_str(&sql[i..end]);
            i = end;
            continue;
        }
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            cur.push(' ');
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i = scan_block_comment_end(bytes, i);
            cur.push(' ');
            continue;
        }
        if bytes[i] == b'$'
            && let Some(tag_end) = parse_dollar_quote_tag(bytes, i)
        {
            let end = scan_dollar_quote_end(bytes, i, tag_end);
            cur.push_str(&sql[i..end]);
            i = end;
            continue;
        }
        if bytes[i] == b';' {
            let trimmed = cur.trim();
            if !trimmed.is_empty() {
                stmts.push(trimmed.to_owned());
            }
            cur.clear();
            i += 1;
            continue;
        }
        let ch = sql[i..].chars().next().unwrap();
        cur.push(ch);
        i += ch.len_utf8();
    }

    let trimmed = cur.trim();
    if !trimmed.is_empty() {
        stmts.push(trimmed.to_owned());
    }
    stmts
}

/// Canonicalize a SQL fragment by stripping comments and normalizing whitespace
/// & keyword casing outside string/identifier/dollar-quoted literals.
pub(crate) fn canonicalize_sql(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(sql.len());
    let mut i = 0;
    let mut pending_space = false;

    let flush_space = |out: &mut Vec<u8>, next_byte: Option<u8>, pending: &mut bool| {
        if *pending {
            let suppress = out.is_empty()
                || matches!(out.last().copied(), Some(b'(' | b')' | b','))
                || matches!(next_byte, Some(b'(' | b')' | b','));
            if !suppress {
                out.push(b' ');
            }
            *pending = false;
        }
    };

    while i < bytes.len() {
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            let end = scan_quoted_end(bytes, i, bytes[i]);
            flush_space(&mut out, Some(bytes[i]), &mut pending_space);
            out.extend_from_slice(&bytes[i..end]);
            i = end;
            continue;
        }
        if bytes[i] == b'-' && i + 1 < bytes.len() && bytes[i + 1] == b'-' {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if bytes[i] == b'/' && i + 1 < bytes.len() && bytes[i + 1] == b'*' {
            i = scan_block_comment_end(bytes, i);
            if !out.is_empty() {
                pending_space = true;
            }
            continue;
        }
        if bytes[i] == b'$'
            && let Some(tag_end) = parse_dollar_quote_tag(bytes, i)
        {
            let end = scan_dollar_quote_end(bytes, i, tag_end);
            flush_space(&mut out, Some(b'$'), &mut pending_space);
            out.extend_from_slice(&bytes[i..end]);
            i = end;
            continue;
        }
        if bytes[i].is_ascii_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
            i += 1;
            continue;
        }
        let b = bytes[i];
        flush_space(&mut out, Some(b), &mut pending_space);
        out.push(if b < 0x80 { b.to_ascii_lowercase() } else { b });
        i += 1;
    }

    String::from_utf8(out).expect("canonicalize_sql preserves valid UTF-8")
}

pub(crate) fn fingerprint_sql(sql: &str) -> String {
    let canonical = canonicalize_sql(sql);
    let hash = fnv1a_128(canonical.as_bytes());
    format!("{hash:032x}")
}

fn rewrite_history_next_ident(ident: &str) -> Option<String> {
    let lower = ident.to_ascii_lowercase();
    match lower.as_str() {
        "power_line_history_lowzoom_next" => Some("power_line_history_lowzoom".to_owned()),
        "power_point_history_lowzoom_next" => Some("power_point_history_lowzoom".to_owned()),
        "power_line_history_next" => Some("power_line_history".to_owned()),
        "power_point_history_next" => Some("power_point_history".to_owned()),
        "power_polygon_history_next" => Some("power_polygon_history".to_owned()),
        _ => {
            for prefix in [
                "power_line_history_lowzoom_next_",
                "power_point_history_lowzoom_next_",
                "power_line_history_next_",
                "power_point_history_next_",
                "power_polygon_history_next_",
            ] {
                if let Some(rest) = lower.strip_prefix(prefix) {
                    let base = prefix.strip_suffix("_next_").unwrap();
                    return Some(format!("{base}_{rest}"));
                }
            }
            None
        }
    }
}

fn rewrite_history_next_identifiers(sql: &str) -> String {
    let bytes = sql.as_bytes();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'\'' || bytes[i] == b'"' {
            let end = scan_quoted_end(bytes, i, bytes[i]);
            out.push_str(&sql[i..end]);
            i = end;
            continue;
        }
        if bytes[i] == b'$'
            && let Some(tag_end) = parse_dollar_quote_tag(bytes, i)
        {
            let end = scan_dollar_quote_end(bytes, i, tag_end);
            out.push_str(&sql[i..end]);
            i = end;
            continue;
        }
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let mut end = i + 1;
            while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
                end += 1;
            }
            let ident = &sql[i..end];
            if let Some(rewritten) = rewrite_history_next_ident(ident) {
                out.push_str(&rewritten);
            } else {
                out.push_str(ident);
            }
            i = end;
            continue;
        }
        let ch = sql[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn next_word(s: &str) -> Option<(String, &str)> {
    let trimmed = s.trim_start();
    if trimmed.is_empty() {
        return None;
    }
    let bytes = trimmed.as_bytes();
    let mut end = 0;
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_') {
        end += 1;
    }
    if end == 0 {
        return None;
    }
    Some((trimmed[..end].to_ascii_lowercase(), &trimmed[end..]))
}

fn strip_kw<'a>(s: &'a str, expected: &str) -> Option<&'a str> {
    let (word, rest) = next_word(s)?;
    (word == expected).then_some(rest)
}

fn strip_if_not_exists(s: &str) -> &str {
    if let Some(r1) = strip_kw(s, "if")
        && let Some(r2) = strip_kw(r1, "not")
        && let Some(r3) = strip_kw(r2, "exists")
    {
        return r3;
    }
    s
}

fn parse_create_table(stmt: &str) -> Result<Option<SolverTableSpec>> {
    let Some(rest) = strip_kw(stmt, "create") else {
        return Ok(None);
    };
    let Some(rest) = strip_kw(rest, "table") else {
        return Ok(None);
    };
    let rest = strip_if_not_exists(rest);
    let (name, _) = next_word(rest).context("expected table name in CREATE TABLE")?;
    if !is_safe_sql_ident(&name) {
        bail!("unsafe SQL table identifier `{name}`");
    }
    Ok(Some(SolverTableSpec {
        name,
        create_sql: stmt.trim().to_owned(),
    }))
}

fn parse_create_index(stmt: &str) -> Result<Option<IndexSpec>> {
    let Some(mut rest) = strip_kw(stmt, "create") else {
        return Ok(None);
    };
    let unique = if let Some(after_unique) = strip_kw(rest, "unique") {
        rest = after_unique;
        true
    } else {
        false
    };
    let Some(mut rest) = strip_kw(rest, "index") else {
        return Ok(None);
    };
    if let Some(after_conc) = strip_kw(rest, "concurrently") {
        rest = after_conc;
    }
    rest = strip_if_not_exists(rest);
    let (name, after_name) = next_word(rest).context("expected index name in CREATE INDEX")?;
    let after_on = strip_kw(after_name, "on").context("expected ON in CREATE INDEX")?;
    let after_only = strip_kw(after_on, "only").unwrap_or(after_on);
    let (table, tail) = next_word(after_only).context("expected table name in CREATE INDEX")?;
    let tail_sql = tail.trim();
    if tail_sql.is_empty() {
        bail!("expected index definition tail for index `{name}` on `{table}`");
    }
    if !is_safe_sql_ident(&name) || !is_safe_sql_ident(&table) {
        bail!("unsafe SQL index identifiers `{name}` / `{table}`");
    }
    let canonical_def = format!(
        "CREATE {}INDEX {name} ON {table} {tail_sql}",
        if unique { "UNIQUE " } else { "" }
    );
    let fingerprint = fingerprint_sql(&canonical_def);
    Ok(Some(IndexSpec {
        name,
        table,
        unique,
        tail_sql: tail_sql.to_owned(),
        fingerprint,
    }))
}

struct ParsedMatview {
    name: String,
    query_sql: String,
}

fn parse_create_matview(stmt: &str) -> Result<Option<ParsedMatview>> {
    let Some(rest) = strip_kw(stmt, "create") else {
        return Ok(None);
    };
    let Some(rest) = strip_kw(rest, "materialized") else {
        return Ok(None);
    };
    let Some(rest) = strip_kw(rest, "view") else {
        return Ok(None);
    };
    let rest = strip_if_not_exists(rest);
    let (name, after_name) =
        next_word(rest).context("expected view name in CREATE MATERIALIZED VIEW")?;
    if !is_safe_sql_ident(&name) {
        bail!("unsafe SQL materialized view identifier `{name}`");
    }
    let query_sql = strip_kw(after_name, "as")
        .with_context(|| format!("expected AS in CREATE MATERIALIZED VIEW {name}"))?
        .trim()
        .to_owned();
    if query_sql.is_empty() {
        bail!("empty query in CREATE MATERIALIZED VIEW {name}");
    }
    Ok(Some(ParsedMatview { name, query_sql }))
}

fn format_index_ddl(unique: bool, index_name: &str, target: &str, tail_sql: &str) -> String {
    format!(
        "CREATE {}INDEX {index_name} ON {target} {tail_sql}",
        if unique { "UNIQUE " } else { "" }
    )
}

fn compute_matview_fingerprint(mv_name: &str, query_sql: &str, indexes: &[IndexSpec]) -> String {
    let mut combined = format!("CREATE MATERIALIZED VIEW {mv_name} AS {query_sql}");
    for idx in indexes {
        let _ = write!(
            combined,
            ";\n{}",
            format_index_ddl(idx.unique, &idx.name, &idx.table, &idx.tail_sql)
        );
    }
    fingerprint_sql(&combined)
}

fn read_sql(path: &Path) -> Result<String> {
    fs::read_to_string(path).with_context(|| format!("reading SQL file {}", path.display()))
}

impl DeclarativeSpecs {
    pub(crate) fn load(sql_dir: &Path) -> Result<Self> {
        let mut solver_tables = Vec::new();
        let mut indexes = Vec::new();
        let mut matviews: Vec<MatviewSpec> = Vec::new();

        // 1. Live indexes + solver sidecar tables (`01_indexes.sql`)
        let indexes_sql = read_sql(&sql_dir.join("01_indexes.sql"))?;
        for stmt in split_sql_statements(&indexes_sql) {
            if let Some(tbl) = parse_create_table(&stmt)? {
                solver_tables.push(tbl);
            } else if let Some(idx) = parse_create_index(&stmt)? {
                indexes.push(idx);
            } else {
                bail!("unexpected statement in 01_indexes.sql: {stmt}");
            }
        }

        // 2. Grid dirty outbox (`06_grid_outbox.sql`) — derived solver queue; safe to reset.
        // Intentionally do NOT track `power_history_dirty` from `05_history_outbox.sql`.
        let grid_outbox_sql = read_sql(&sql_dir.join("06_grid_outbox.sql"))?;
        for stmt in split_sql_statements(&grid_outbox_sql) {
            if let Some(tbl) = parse_create_table(&stmt)? {
                solver_tables.push(tbl);
            }
        }

        // 3. Live low-zoom materialized view (`02_lowzoom.sql`)
        let lowzoom_sql = read_sql(&sql_dir.join("02_lowzoom.sql"))?;
        let mut lowzoom_mv_idx: HashMap<String, usize> = HashMap::new();
        for stmt in split_sql_statements(&lowzoom_sql) {
            if let Some(mv) = parse_create_matview(&stmt)? {
                let pos = matviews.len();
                lowzoom_mv_idx.insert(mv.name.clone(), pos);
                matviews.push(MatviewSpec {
                    name: mv.name,
                    requires_history: false,
                    query_sql: mv.query_sql,
                    indexes: Vec::new(),
                    fingerprint: String::new(),
                });
            } else if let Some(idx) = parse_create_index(&stmt)? {
                let &pos = lowzoom_mv_idx.get(&idx.table).with_context(|| {
                    format!(
                        "index `{}` in 02_lowzoom.sql targets unknown view `{}`",
                        idx.name, idx.table
                    )
                })?;
                matviews[pos].indexes.push(idx);
            } else {
                bail!("unexpected statement in 02_lowzoom.sql: {stmt}");
            }
        }

        // 4. History table indexes & history low-zoom materialized views (`history/02_postload.sql`)
        let postload_sql = read_sql(&sql_dir.join("history").join("02_postload.sql"))?;
        let mut hist_mv_idx: HashMap<String, usize> = HashMap::new();
        for raw_stmt in split_sql_statements(&postload_sql) {
            let stmt = rewrite_history_next_identifiers(&raw_stmt);
            if let Some(mv) = parse_create_matview(&stmt)? {
                let pos = matviews.len();
                hist_mv_idx.insert(mv.name.clone(), pos);
                matviews.push(MatviewSpec {
                    name: mv.name,
                    requires_history: true,
                    query_sql: mv.query_sql,
                    indexes: Vec::new(),
                    fingerprint: String::new(),
                });
            } else if let Some(idx) = parse_create_index(&stmt)? {
                if let Some(&pos) = hist_mv_idx.get(&idx.table) {
                    matviews[pos].indexes.push(idx);
                } else if idx.table.ends_with("_history") {
                    indexes.push(idx);
                } else {
                    bail!(
                        "unexpected index target `{}` for `{}` in history/02_postload.sql",
                        idx.table,
                        idx.name
                    );
                }
            }
        }

        for mv in &mut matviews {
            mv.fingerprint = compute_matview_fingerprint(&mv.name, &mv.query_sql, &mv.indexes);
        }

        let combined_solver_sql = solver_tables
            .iter()
            .map(|t| t.create_sql.as_str())
            .collect::<Vec<_>>()
            .join(";\n");
        let solver_fingerprint = fingerprint_sql(&combined_solver_sql);

        Ok(Self {
            solver: SolverSchemaSpec {
                tables: solver_tables,
                fingerprint: solver_fingerprint,
            },
            matviews,
            indexes,
        })
    }
}

async fn pg_public_index_validity(pool: &PgPool) -> Result<HashMap<String, bool>> {
    let rows: Vec<(String, bool)> = sqlx::query_as(
        "SELECT c.relname, i.indisvalid
         FROM pg_index i
         JOIN pg_class c ON c.oid = i.indexrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'public'
           AND c.relkind IN ('i', 'I')",
    )
    .fetch_all(pool)
    .await
    .context("querying public pg_index validity")?;
    Ok(rows.into_iter().collect())
}

async fn public_relation_exists(pool: &PgPool, relname: &str) -> Result<bool> {
    if !is_safe_sql_ident(relname) {
        bail!("unsafe SQL relation name `{relname}`");
    }
    sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL")
        .bind(format!("public.{relname}"))
        .fetch_one(pool)
        .await
        .with_context(|| format!("checking existence of public.{relname}"))
}

async fn record_spec_fingerprints(
    pool: &PgPool,
    specs: &DeclarativeSpecs,
    include_non_history: bool,
) -> Result<()> {
    let history_exists = crate::history::sync::history_tables_exist(pool).await?;

    if include_non_history {
        meta::set_value(pool, META_SOLVER_KEY, &specs.solver.fingerprint).await?;
    }

    for mv in &specs.matviews {
        if mv.requires_history {
            if !history_exists {
                continue;
            }
        } else if !include_non_history {
            continue;
        }
        if public_relation_exists(pool, &mv.name).await? {
            meta::set_value(
                pool,
                &format!("{META_MV_PREFIX}{}", mv.name),
                &mv.fingerprint,
            )
            .await?;
        }
    }

    for idx in &specs.indexes {
        let is_history_idx = idx.table.ends_with("_history");
        if is_history_idx {
            if !history_exists {
                continue;
            }
        } else if !include_non_history {
            continue;
        }
        if public_relation_exists(pool, &idx.table).await? {
            meta::set_value(
                pool,
                &format!("{META_IDX_PREFIX}{}", idx.name),
                &idx.fingerprint,
            )
            .await?;
        }
    }

    Ok(())
}

/// Record declarative schema fingerprints (`schema_solver`, `schema_mv:*`,
/// `schema_idx:*`) after a fresh database bootstrap (`apply_sql_dir`).
pub async fn record_declarative_fingerprints(pool: &PgPool, sql_dir: &Path) -> Result<()> {
    let specs = DeclarativeSpecs::load(sql_dir)?;
    record_spec_fingerprints(pool, &specs, true).await
}

/// Record historical archive index and low-zoom matview fingerprints after
/// standalone `history load` / `history build` swaps live history tables in.
pub async fn record_history_declarative_fingerprints(pool: &PgPool, sql_dir: &Path) -> Result<()> {
    let specs = DeclarativeSpecs::load(sql_dir)?;
    record_spec_fingerprints(pool, &specs, false).await
}

async fn reconcile_solver_sidecars(pool: &PgPool, solver: &SolverSchemaSpec) -> Result<bool> {
    let recorded = meta::get_value(pool, META_SOLVER_KEY).await?;
    let mut all_present = true;
    for tbl in &solver.tables {
        if !public_relation_exists(pool, &tbl.name).await? {
            all_present = false;
            break;
        }
    }

    if recorded.as_deref() == Some(solver.fingerprint.as_str()) && all_present {
        return Ok(false);
    }

    let should_reset = recorded.is_some();
    if should_reset {
        let mut lock = SessionAdvisoryLock::acquire(
            pool,
            crate::worker::grid::GRID_SOLVE_ADVISORY_LOCK_KEY,
            "grid solver",
        )
        .await?;

        let work_res: Result<()> = async {
            warn!(
                prev = recorded.as_deref().unwrap_or("<missing>"),
                next = %solver.fingerprint,
                all_present,
                "derived grid-solver schema changed; dropping and recreating solver sidecar tables"
            );
            sqlx::raw_sql("DROP MATERIALIZED VIEW IF EXISTS power_line_lowzoom;")
                .execute(&mut **lock.conn_mut())
                .await
                .context("dropping power_line_lowzoom before solver table reset")?;
            for tbl in &solver.tables {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                    "DROP TABLE IF EXISTS {};",
                    tbl.name
                )))
                .execute(&mut **lock.conn_mut())
                .await
                .with_context(|| format!("dropping derived solver table {}", tbl.name))?;
            }
            for tbl in &solver.tables {
                sqlx::raw_sql(sqlx::AssertSqlSafe(tbl.create_sql.clone()))
                    .execute(&mut **lock.conn_mut())
                    .await
                    .with_context(|| format!("creating derived solver table {}", tbl.name))?;
            }
            Ok(())
        }
        .await;

        lock.release().await;
        work_res?;
    } else {
        info!(
            fingerprint = %solver.fingerprint,
            "recording initial derived grid-solver schema fingerprint"
        );
        for tbl in &solver.tables {
            sqlx::raw_sql(sqlx::AssertSqlSafe(tbl.create_sql.clone()))
                .execute(pool)
                .await
                .with_context(|| format!("ensuring derived solver table {}", tbl.name))?;
        }
    }

    meta::set_value(pool, META_SOLVER_KEY, &solver.fingerprint).await?;
    Ok(should_reset)
}

async fn acquire_unbounded_ddl_conn(pool: &PgPool) -> Result<PoolConnection<Postgres>> {
    let mut conn = pool
        .acquire()
        .await
        .context("acquiring dedicated connection for declarative schema DDL")?;
    sqlx::raw_sql("SET statement_timeout = 0;")
        .execute(&mut *conn)
        .await
        .context("disabling statement_timeout on declarative DDL connection")?;
    Ok(conn)
}

async fn reconcile_matviews(
    pool: &PgPool,
    matviews: &[MatviewSpec],
    pg_indexes: &HashMap<String, bool>,
) -> Result<Vec<String>> {
    let history_exists = crate::history::sync::history_tables_exist(pool).await?;
    let mut rebuilt = Vec::new();
    let mut ddl_conn: Option<PoolConnection<Postgres>> = None;

    for mv in matviews {
        if mv.requires_history && !history_exists {
            continue;
        }
        let meta_key = format!("{META_MV_PREFIX}{}", mv.name);
        let exists = public_relation_exists(pool, &mv.name).await?;
        let indexes_valid = mv
            .indexes
            .iter()
            .all(|idx| pg_indexes.get(&idx.name).copied() == Some(true));
        let recorded = meta::get_value(pool, &meta_key).await?;

        if exists && indexes_valid && recorded.as_deref() == Some(mv.fingerprint.as_str()) {
            continue;
        }

        let conn = match ddl_conn.as_mut() {
            Some(c) => c,
            None => ddl_conn.insert(acquire_unbounded_ddl_conn(pool).await?),
        };

        let t0 = Instant::now();
        let staging_view = staging_ident(&mv.name, "__next");
        info!(
            matview = %mv.name,
            staging = %staging_view,
            "rebuilding materialized view via staging swap"
        );

        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP MATERIALIZED VIEW IF EXISTS {staging_view};"
        )))
        .execute(&mut **conn)
        .await
        .with_context(|| format!("dropping leftover staging matview {staging_view}"))?;

        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "CREATE MATERIALIZED VIEW {staging_view} AS {};",
            mv.query_sql
        )))
        .execute(&mut **conn)
        .await
        .with_context(|| format!("building staging matview {staging_view}"))?;

        let mut staging_indexes = Vec::with_capacity(mv.indexes.len());
        for idx in &mv.indexes {
            let staging_idx = staging_ident(&idx.name, "__next");
            let create_idx =
                format_index_ddl(idx.unique, &staging_idx, &staging_view, &idx.tail_sql);
            sqlx::raw_sql(sqlx::AssertSqlSafe(create_idx))
                .execute(&mut **conn)
                .await
                .with_context(|| format!("creating staging matview index {staging_idx}"))?;
            staging_indexes.push((idx.name.as_str(), staging_idx));
        }

        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("ANALYZE {staging_view};")))
            .execute(&mut **conn)
            .await
            .with_context(|| format!("analyzing staging matview {staging_view}"))?;

        sqlx::raw_sql("BEGIN;")
            .execute(&mut **conn)
            .await
            .context("beginning matview swap transaction")?;

        let swap_res: Result<()> = async {
            if mv.requires_history {
                sqlx::query("SELECT pg_advisory_xact_lock($1)")
                    .bind(HISTORY_SWAP_LOCK_KEY)
                    .execute(&mut **conn)
                    .await
                    .context("acquiring history swap lock for matview swap")?;
            }
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "DROP MATERIALIZED VIEW IF EXISTS {};",
                mv.name
            )))
            .execute(&mut **conn)
            .await
            .with_context(|| format!("dropping old matview {}", mv.name))?;

            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "ALTER MATERIALIZED VIEW {staging_view} RENAME TO {};",
                mv.name
            )))
            .execute(&mut **conn)
            .await
            .with_context(|| format!("renaming {staging_view} -> {}", mv.name))?;

            for (live_idx, staging_idx) in &staging_indexes {
                sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                    "ALTER INDEX {staging_idx} RENAME TO {live_idx};"
                )))
                .execute(&mut **conn)
                .await
                .with_context(|| format!("renaming {staging_idx} -> {live_idx}"))?;
            }
            Ok(())
        }
        .await;

        if let Err(err) = swap_res {
            let _ = sqlx::raw_sql("ROLLBACK;").execute(&mut **conn).await;
            return Err(err);
        }
        sqlx::raw_sql("COMMIT;")
            .execute(&mut **conn)
            .await
            .with_context(|| format!("committing swap for matview {}", mv.name))?;

        meta::set_value(pool, &meta_key, &mv.fingerprint).await?;
        if mv.name == "power_line_history_lowzoom" {
            meta::set_timestamp(pool, "history_lowzoom_refreshed_at").await?;
        } else if mv.name == "power_point_history_lowzoom" {
            meta::set_timestamp(pool, "history_point_lowzoom_refreshed_at").await?;
        }

        info!(
            matview = %mv.name,
            elapsed_ms = t0.elapsed().as_millis(),
            "materialized view swap complete"
        );
        rebuilt.push(mv.name.clone());
    }

    Ok(rebuilt)
}

async fn apply_repeatable_sql_files(pool: &PgPool, sql_dir: &Path) -> Result<()> {
    for path in db::list_sql_files(sql_dir)? {
        let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        if matches!(name, "00_helpers.sql" | "01_indexes.sql" | "02_lowzoom.sql") {
            continue;
        }
        db::apply_sql_file(pool, &path).await?;
    }
    Ok(())
}

async fn reconcile_indexes(
    pool: &PgPool,
    indexes: &[IndexSpec],
    pg_indexes: &HashMap<String, bool>,
) -> Result<(Vec<String>, Vec<String>)> {
    let recorded_list = meta::list_by_prefix(pool, META_IDX_PREFIX).await?;
    let recorded_map: HashMap<&str, &str> = recorded_list
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();

    let mut table_exists_cache: HashMap<&str, bool> = HashMap::new();
    let mut ddl_conn: Option<PoolConnection<Postgres>> = None;
    let mut rebuilt = Vec::new();
    let mut dropped = Vec::new();

    for idx in indexes {
        let tbl_exists = if let Some(&cached) = table_exists_cache.get(idx.table.as_str()) {
            cached
        } else {
            let exists = public_relation_exists(pool, &idx.table).await?;
            table_exists_cache.insert(idx.table.as_str(), exists);
            exists
        };
        if !tbl_exists {
            continue;
        }

        let meta_key = format!("{META_IDX_PREFIX}{}", idx.name);
        let valid_in_pg = pg_indexes.get(&idx.name).copied() == Some(true);
        let fingerprint_matches =
            recorded_map.get(meta_key.as_str()).copied() == Some(idx.fingerprint.as_str());

        if valid_in_pg && fingerprint_matches {
            continue;
        }

        let conn = match ddl_conn.as_mut() {
            Some(c) => c,
            None => ddl_conn.insert(acquire_unbounded_ddl_conn(pool).await?),
        };

        let t0 = Instant::now();
        let tmp_name = staging_ident(&idx.name, "__next");
        info!(
            index = %idx.name,
            table = %idx.table,
            staging = %tmp_name,
            valid_in_pg,
            "reconciling index via CONCURRENTLY build & swap"
        );

        // Each CONCURRENTLY statement must run as its own single-statement simple
        // query outside any explicit or implicit transaction block.
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP INDEX CONCURRENTLY IF EXISTS {tmp_name};"
        )))
        .execute(&mut **conn)
        .await
        .with_context(|| format!("dropping leftover staging index {tmp_name}"))?;

        let create_tmp = format!(
            "CREATE {}INDEX CONCURRENTLY {tmp_name} ON {} {};",
            if idx.unique { "UNIQUE " } else { "" },
            idx.table,
            idx.tail_sql
        );
        sqlx::raw_sql(sqlx::AssertSqlSafe(create_tmp))
            .execute(&mut **conn)
            .await
            .with_context(|| format!("building staging index {tmp_name} concurrently"))?;

        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP INDEX CONCURRENTLY IF EXISTS {};",
            idx.name
        )))
        .execute(&mut **conn)
        .await
        .with_context(|| format!("dropping previous index {} concurrently", idx.name))?;

        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "ALTER INDEX {tmp_name} RENAME TO {};",
            idx.name
        )))
        .execute(&mut **conn)
        .await
        .with_context(|| format!("renaming {tmp_name} -> {}", idx.name))?;

        meta::set_value(pool, &meta_key, &idx.fingerprint).await?;
        info!(
            index = %idx.name,
            elapsed_ms = t0.elapsed().as_millis(),
            "concurrent index reconcile complete"
        );
        rebuilt.push(idx.name.clone());
    }

    let declared_names: HashSet<&str> = indexes.iter().map(|i| i.name.as_str()).collect();
    for (meta_key, _) in &recorded_list {
        let Some(old_name) = meta_key.strip_prefix(META_IDX_PREFIX) else {
            continue;
        };
        if declared_names.contains(old_name) {
            continue;
        }
        if !is_safe_sql_ident(old_name) {
            bail!("refusing to drop unsafe recorded index identifier `{old_name}`");
        }
        let conn = match ddl_conn.as_mut() {
            Some(c) => c,
            None => ddl_conn.insert(acquire_unbounded_ddl_conn(pool).await?),
        };
        info!(index = %old_name, "dropping removed declarative index concurrently");
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP INDEX CONCURRENTLY IF EXISTS {old_name};"
        )))
        .execute(&mut **conn)
        .await
        .with_context(|| format!("dropping removed index {old_name} concurrently"))?;
        meta::delete_key(pool, meta_key).await?;
        dropped.push(old_name.to_owned());
    }

    Ok((rebuilt, dropped))
}

/// Reconcile declarative schema artifacts from `sql/` on an already-bootstrapped
/// database after `apply_migrations`:
/// 1. `00_helpers.sql`
/// 2. Derived solver sidecar tables (`schema_solver`)
/// 3. Low-zoom materialized views (`schema_mv:*`)
/// 4. Tile functions & outbox triggers (`03+`)
/// 5. Concurrent table index reconcile/drop (`schema_idx:*`)
pub async fn reconcile_declarative_schema(
    pool: &PgPool,
    sql_dir: &Path,
) -> Result<ReconcileSchemaReport> {
    let specs = DeclarativeSpecs::load(sql_dir)?;

    db::apply_sql_file(pool, &sql_dir.join("00_helpers.sql")).await?;
    let solver_reset = reconcile_solver_sidecars(pool, &specs.solver).await?;
    let pg_indexes = pg_public_index_validity(pool).await?;
    let matviews_rebuilt = reconcile_matviews(pool, &specs.matviews, &pg_indexes).await?;
    apply_repeatable_sql_files(pool, sql_dir).await?;
    let (indexes_rebuilt, indexes_dropped) =
        reconcile_indexes(pool, &specs.indexes, &pg_indexes).await?;

    Ok(ReconcileSchemaReport {
        solver_reset,
        matviews_rebuilt,
        indexes_rebuilt,
        indexes_dropped,
    })
}

/// Return true if all solver sidecars have rows or at least whether all solver
/// tables exist (used by diagnostics/tests).
pub async fn pg_index_is_valid(pool: &PgPool, index_name: &str) -> Result<bool> {
    if !is_safe_sql_ident(index_name) {
        bail!("unsafe index name `{index_name}`");
    }
    let row = sqlx::query(
        "SELECT i.indisvalid
         FROM pg_index i
         JOIN pg_class c ON c.oid = i.indexrelid
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'public' AND c.relname = $1",
    )
    .bind(index_name)
    .fetch_optional(pool)
    .await
    .with_context(|| format!("checking validity of index {index_name}"))?;
    Ok(row.map(|r| r.get::<bool, _>(0)).unwrap_or(false))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn repo_sql_dir() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("sql")
    }

    #[test]
    fn loads_all_declarative_specs_from_repo_sql_dir() {
        let specs = DeclarativeSpecs::load(&repo_sql_dir()).expect("parse sql/ declarative specs");

        let solver_names: Vec<&str> = specs
            .solver
            .tables
            .iter()
            .map(|t| t.name.as_str())
            .collect();
        assert_eq!(
            solver_names,
            vec![
                "power_grid_membership",
                "power_grid_line_split",
                "power_grid_stats",
                "power_solved_circuit",
                "power_solved_circuit_member",
                "power_solved_circuit_edge",
                "power_solved_substation",
                "power_circuit_summary",
                "power_grid_dirty",
            ]
        );
        assert!(!solver_names.contains(&"power_history_dirty"));

        let mv_names: Vec<(&str, usize, bool)> = specs
            .matviews
            .iter()
            .map(|m| (m.name.as_str(), m.indexes.len(), m.requires_history))
            .collect();
        assert_eq!(
            mv_names,
            vec![
                ("power_line_lowzoom", 3, false),
                ("power_line_history_lowzoom", 3, true),
                ("power_point_history_lowzoom", 3, true),
            ]
        );

        // 22 live indexes from 01_indexes.sql + 9 history table indexes from history/02_postload.sql
        assert_eq!(specs.indexes.len(), 31);
        assert_eq!(
            specs
                .indexes
                .iter()
                .filter(|i| i.table.ends_with("_history"))
                .count(),
            9
        );
    }

    #[test]
    fn history_postload_specs_match_swap_script() {
        let sql_dir = repo_sql_dir();
        let specs = DeclarativeSpecs::load(&sql_dir).expect("parse sql/ declarative specs");
        let swap_sql = fs::read_to_string(sql_dir.join("history").join("03_swap.sql"))
            .expect("read 03_swap.sql");

        let mut swap_mvs: HashSet<String> = HashSet::new();
        let mut swap_idxs: HashSet<String> = HashSet::new();
        for stmt in split_sql_statements(&swap_sql) {
            if let Some(rest) = strip_kw(&stmt, "alter") {
                if let Some(mv_rest) =
                    strip_kw(rest, "materialized").and_then(|r| strip_kw(r, "view"))
                    && let Some((_, after_src)) = next_word(mv_rest)
                    && let Some(after_rename) = strip_kw(after_src, "rename")
                    && let Some(after_to) = strip_kw(after_rename, "to")
                    && let Some((dst, _)) = next_word(after_to)
                {
                    swap_mvs.insert(dst);
                } else if let Some(idx_rest) = strip_kw(rest, "index")
                    && let Some((_, after_src)) = next_word(idx_rest)
                    && let Some(after_rename) = strip_kw(after_src, "rename")
                    && let Some(after_to) = strip_kw(after_rename, "to")
                    && let Some((dst, _)) = next_word(after_to)
                {
                    swap_idxs.insert(dst);
                }
            }
        }

        let spec_mvs: HashSet<String> = specs
            .matviews
            .iter()
            .filter(|m| m.requires_history)
            .map(|m| m.name.clone())
            .collect();
        assert_eq!(spec_mvs, swap_mvs);

        let mut spec_hist_idxs: HashSet<String> = specs
            .indexes
            .iter()
            .filter(|i| i.table.ends_with("_history"))
            .map(|i| i.name.clone())
            .collect();
        for mv in specs.matviews.iter().filter(|m| m.requires_history) {
            for idx in &mv.indexes {
                spec_hist_idxs.insert(idx.name.clone());
            }
        }
        assert_eq!(spec_hist_idxs, swap_idxs);
    }

    #[test]
    fn sql_fingerprints_ignore_comments_and_whitespace_but_detect_semantic_edits() {
        let a = "
            -- leading comment
            CREATE INDEX power_line_40kv_idx
                ON power_line USING gist ( geom )
                /* block /* nested */ comment */
                WHERE kind IN ('line', 'minor_line') AND max_voltage >= 40000;
        ";
        let b = "create index power_line_40kv_idx on power_line using gist(geom) where kind in('line','minor_line') and max_voltage >= 40000;";
        assert_eq!(fingerprint_sql(a), fingerprint_sql(b));

        // String literal casing must remain significant ('W' vs 'w').
        assert_ne!(
            fingerprint_sql("SELECT * FROM power_point WHERE osm_type = 'W'"),
            fingerprint_sql("SELECT * FROM power_point WHERE osm_type = 'w'")
        );

        // Predicate changes alter the fingerprint.
        let c = "CREATE INDEX power_line_40kv_idx ON power_line USING gist (geom) WHERE max_voltage >= 110000;";
        assert_ne!(fingerprint_sql(a), fingerprint_sql(c));

        // Dollar-quoted blocks & strings keep internal semicolons intact when splitting.
        let stmts = split_sql_statements(
            "CREATE FUNCTION f() RETURNS text AS $fn$ BEGIN RETURN 'a;b'; END; $fn$; SELECT 1; -- trailing",
        );
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].contains("'a;b'"));
    }

    #[test]
    fn staging_ident_respects_postgres_63_byte_limit() {
        assert_eq!(
            staging_ident("power_line_40kv_idx", "__next"),
            "power_line_40kv_idx__next"
        );

        let long_a = "power_very_long_descriptive_partial_gist_index_name_variant_aa1";
        let long_b = "power_very_long_descriptive_partial_gist_index_name_variant_aa2";
        assert_eq!(long_a.len(), 63);
        let stg_a = staging_ident(long_a, "__next");
        let stg_b = staging_ident(long_b, "__next");
        assert!(stg_a.len() <= PG_IDENT_MAX_BYTES);
        assert!(stg_b.len() <= PG_IDENT_MAX_BYTES);
        assert!(stg_a.ends_with("__next"));
        assert!(stg_b.ends_with("__next"));
        assert_ne!(stg_a, long_a);
        assert_ne!(stg_a, stg_b);
        assert!(is_safe_sql_ident(&stg_a));
    }
}
