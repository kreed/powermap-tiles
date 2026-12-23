use std::fmt::Write as _;
use std::io::Read as _;

use anyhow::{Context, Result, bail};
use clap::ValueEnum;
use sqlx::postgres::{PgRow, PgValueFormat};
use sqlx::{Column, PgPool, Row, TypeInfo, ValueRef};

const PG_EPOCH_UNIX_DAYS: i64 = 10_957; // 2000-01-01 minus 1970-01-01
const MICROS_PER_DAY: i64 = 86_400_000_000;
const MAX_TABLE_BINARY_PREVIEW_BYTES: usize = 64;

#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputFormat {
    /// Aligned ASCII table
    Table,
    /// Tab-separated values with header row
    Tsv,
    /// JSON array of row objects
    Json,
}

#[derive(Debug, Clone)]
pub struct QueryOpts {
    pub sql: String,
    pub timeout_secs: u64,
    pub max_rows: usize,
    pub format: OutputFormat,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CellValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(String),
    Text(String),
}

impl CellValue {
    fn as_display(&self) -> String {
        match self {
            Self::Null => "NULL".to_owned(),
            Self::Bool(b) => b.to_string(),
            Self::Int(n) => n.to_string(),
            Self::Float(s) | Self::Text(s) => s.clone(),
        }
    }

    fn as_tsv(&self) -> String {
        match self {
            Self::Null => String::new(),
            Self::Bool(b) => b.to_string(),
            Self::Int(n) => n.to_string(),
            Self::Float(s) | Self::Text(s) => s
                .replace('\\', "\\\\")
                .replace('\t', "\\t")
                .replace('\n', "\\n")
                .replace('\r', "\\r"),
        }
    }

    fn write_json(&self, out: &mut String) {
        match self {
            Self::Null => out.push_str("null"),
            Self::Bool(b) => {
                let _ = write!(out, "{b}");
            }
            Self::Int(n) => {
                let _ = write!(out, "{n}");
            }
            Self::Float(s) => {
                if s.parse::<f64>().is_ok_and(|f| f.is_finite()) {
                    out.push_str(s);
                } else {
                    write_json_string(out, s);
                }
            }
            Self::Text(s) => write_json_string(out, s),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<CellValue>>,
    pub total_rows: usize,
    pub truncated: bool,
}

pub fn resolve_sql_input(sql_arg: Option<String>) -> Result<String> {
    let sql = match sql_arg {
        Some(s) if s != "-" => s,
        _ => {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .context("failed to read SQL query from stdin")?;
            buf
        }
    };
    let trimmed = sql.trim();
    if trimmed.is_empty() {
        bail!("SQL query is empty");
    }
    Ok(trimmed.to_owned())
}

/// Execute a single SQL statement strictly inside a PostgreSQL `READ ONLY` transaction.
///
/// Safety guarantees enforced by PostgreSQL itself:
/// 1. `BEGIN TRANSACTION ISOLATION LEVEL READ COMMITTED READ ONLY` puts the
///    transaction in read-only mode.
/// 2. `SELECT set_config('statement_timeout', $1, true), count(*) FROM pg_class WHERE false`
///    applies the local statement timeout AND acquires a catalog snapshot, locking the
///    transaction against `SET TRANSACTION READ WRITE` or `set_config('transaction_read_only', ...)`.
/// 3. The user query is executed via PostgreSQL's extended query protocol (`sqlx::query`,
///    not `raw_sql`), which rejects multi-statement inputs (`;`) at the wire-protocol parser.
/// 4. The transaction is always rolled back (never committed).
pub async fn execute_readonly_query(pool: &PgPool, opts: &QueryOpts) -> Result<QueryResult> {
    let mut conn = pool
        .acquire()
        .await
        .context("failed to acquire database connection")?;

    sqlx::query("BEGIN TRANSACTION ISOLATION LEVEL READ COMMITTED READ ONLY")
        .persistent(false)
        .execute(&mut *conn)
        .await
        .context("failed to start READ ONLY transaction")?;

    let timeout_ms = opts.timeout_secs.saturating_mul(1000).to_string();
    let setup_res = sqlx::query(
        "SELECT set_config('statement_timeout', $1, true), count(*) FROM pg_class WHERE false",
    )
    .bind(&timeout_ms)
    .persistent(false)
    .execute(&mut *conn)
    .await;
    if let Err(err) = setup_res {
        let _ = sqlx::query("ROLLBACK")
            .persistent(false)
            .execute(&mut *conn)
            .await;
        return Err(err).context("failed to configure READ ONLY query session");
    }

    let query_res = sqlx::query(sqlx::AssertSqlSafe(opts.sql.as_str()))
        .persistent(false)
        .fetch_all(&mut *conn)
        .await;

    let _ = sqlx::query("ROLLBACK")
        .persistent(false)
        .execute(&mut *conn)
        .await;

    let pg_rows = query_res.context("read-only query failed")?;
    let total_rows = pg_rows.len();
    let truncated = opts.max_rows > 0 && total_rows > opts.max_rows;
    let take_rows = if truncated { opts.max_rows } else { total_rows };

    let columns: Vec<String> = pg_rows
        .first()
        .map(|row| {
            row.columns()
                .iter()
                .map(|c| c.name().to_owned())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    let mut rows = Vec::with_capacity(take_rows);
    for pg_row in pg_rows.iter().take(take_rows) {
        let mut cells = Vec::with_capacity(columns.len());
        for idx in 0..columns.len() {
            cells.push(decode_cell(pg_row, idx, opts.format == OutputFormat::Table));
        }
        rows.push(cells);
    }

    Ok(QueryResult {
        columns,
        rows,
        total_rows,
        truncated,
    })
}

pub async fn run_query(pool: &PgPool, opts: &QueryOpts) -> Result<()> {
    let result = execute_readonly_query(pool, opts).await?;
    let output = match opts.format {
        OutputFormat::Table => format_table(&result),
        OutputFormat::Tsv => format_tsv(&result),
        OutputFormat::Json => format_json(&result),
    };
    print!("{output}");
    if result.truncated {
        eprintln!(
            "(showing {} of {} rows; pass --max-rows 0 for all)",
            result.rows.len(),
            result.total_rows
        );
    }
    Ok(())
}

fn decode_cell(row: &PgRow, idx: usize, preview_binary: bool) -> CellValue {
    let Ok(raw) = row.try_get_raw(idx) else {
        return CellValue::Null;
    };
    if raw.is_null() {
        return CellValue::Null;
    }

    if raw.format() == PgValueFormat::Text {
        return match raw.as_str() {
            Ok(s) => CellValue::Text(s.to_owned()),
            Err(_) => CellValue::Text("<invalid utf-8>".to_owned()),
        };
    }

    let type_name = raw.type_info().name().to_ascii_uppercase();
    let Ok(bytes) = raw.as_bytes() else {
        return CellValue::Null;
    };

    match type_name.as_str() {
        "BOOL" => row
            .try_get::<bool, _>(idx)
            .map(CellValue::Bool)
            .unwrap_or_else(|_| CellValue::Text(format_hex(bytes, preview_binary))),
        "INT2" => row
            .try_get::<i16, _>(idx)
            .map(|n| CellValue::Int(i64::from(n)))
            .unwrap_or_else(|_| CellValue::Text(format_hex(bytes, preview_binary))),
        "INT4" => row
            .try_get::<i32, _>(idx)
            .map(|n| CellValue::Int(i64::from(n)))
            .unwrap_or_else(|_| CellValue::Text(format_hex(bytes, preview_binary))),
        "INT8" => row
            .try_get::<i64, _>(idx)
            .map(CellValue::Int)
            .unwrap_or_else(|_| CellValue::Text(format_hex(bytes, preview_binary))),
        "OID" if bytes.len() == 4 => {
            let n = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            CellValue::Int(i64::from(n))
        }
        "FLOAT4" => row
            .try_get::<f32, _>(idx)
            .map(|n| CellValue::Float(n.to_string()))
            .unwrap_or_else(|_| CellValue::Text(format_hex(bytes, preview_binary))),
        "FLOAT8" => row
            .try_get::<f64, _>(idx)
            .map(|n| CellValue::Float(n.to_string()))
            .unwrap_or_else(|_| CellValue::Text(format_hex(bytes, preview_binary))),
        "TEXT" | "VARCHAR" | "BPCHAR" | "NAME" | "UNKNOWN" | "XML" | "JSON" | "CITEXT" => {
            match std::str::from_utf8(bytes) {
                Ok(s) => CellValue::Text(s.to_owned()),
                Err(_) => CellValue::Text(format_hex(bytes, preview_binary)),
            }
        }
        "JSONB" => match bytes
            .strip_prefix(&[1])
            .and_then(|b| std::str::from_utf8(b).ok())
        {
            Some(s) => CellValue::Text(s.to_owned()),
            None => CellValue::Text(format_hex(bytes, preview_binary)),
        },
        "UUID" if bytes.len() == 16 => CellValue::Text(format_uuid(bytes)),
        "NUMERIC" => decode_pg_numeric(bytes)
            .map(CellValue::Text)
            .unwrap_or_else(|| CellValue::Text(format_hex(bytes, preview_binary))),
        "DATE" if bytes.len() == 4 => {
            let days = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
            CellValue::Text(format_pg_date(days))
        }
        "TIMESTAMP" | "TIMESTAMPTZ" if bytes.len() == 8 => {
            let micros = i64::from_be_bytes([
                bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
            ]);
            CellValue::Text(format_pg_timestamp(micros, type_name == "TIMESTAMPTZ"))
        }
        "TEXT[]" | "VARCHAR[]" | "NAME[]" => row
            .try_get::<Vec<Option<String>>, _>(idx)
            .map(|v| CellValue::Text(format_array(&v)))
            .unwrap_or_else(|_| CellValue::Text(format_hex(bytes, preview_binary))),
        "INT4[]" => row
            .try_get::<Vec<Option<i32>>, _>(idx)
            .map(|v| CellValue::Text(format_array(&v)))
            .unwrap_or_else(|_| CellValue::Text(format_hex(bytes, preview_binary))),
        "INT8[]" => row
            .try_get::<Vec<Option<i64>>, _>(idx)
            .map(|v| CellValue::Text(format_array(&v)))
            .unwrap_or_else(|_| CellValue::Text(format_hex(bytes, preview_binary))),
        "FLOAT8[]" => row
            .try_get::<Vec<Option<f64>>, _>(idx)
            .map(|v| CellValue::Text(format_array(&v)))
            .unwrap_or_else(|_| CellValue::Text(format_hex(bytes, preview_binary))),
        "BOOL[]" => row
            .try_get::<Vec<Option<bool>>, _>(idx)
            .map(|v| CellValue::Text(format_array(&v)))
            .unwrap_or_else(|_| CellValue::Text(format_hex(bytes, preview_binary))),
        _ => CellValue::Text(format_hex(bytes, preview_binary)),
    }
}

fn format_array<T: ToString>(items: &[Option<T>]) -> String {
    let mut out = String::from("{");
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        match item {
            Some(v) => out.push_str(&v.to_string()),
            None => out.push_str("NULL"),
        }
    }
    out.push('}');
    out
}

fn format_hex(bytes: &[u8], preview: bool) -> String {
    let limit = if preview {
        bytes.len().min(MAX_TABLE_BINARY_PREVIEW_BYTES)
    } else {
        bytes.len()
    };
    let mut out = String::with_capacity(2 + limit * 2 + 24);
    out.push_str("\\x");
    for b in &bytes[..limit] {
        let _ = write!(out, "{b:02x}");
    }
    if limit < bytes.len() {
        let _ = write!(out, "... ({} bytes)", bytes.len());
    }
    out
}

fn format_uuid(b: &[u8]) -> String {
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15]
    )
}

/// Decode PostgreSQL's binary `numeric` wire representation (base-10000 digits).
fn decode_pg_numeric(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 8 {
        return None;
    }
    let ndigits = u16::from_be_bytes([bytes[0], bytes[1]]) as usize;
    let weight = i16::from_be_bytes([bytes[2], bytes[3]]) as i32;
    let sign = u16::from_be_bytes([bytes[4], bytes[5]]);
    let dscale = u16::from_be_bytes([bytes[6], bytes[7]]) as usize;

    match sign {
        0xC000 => return Some("NaN".to_owned()),
        0xD000 => return Some("Infinity".to_owned()),
        0xF000 => return Some("-Infinity".to_owned()),
        0x0000 | 0x4000 => {}
        _ => return None,
    }

    if bytes.len() < 8 + ndigits * 2 {
        return None;
    }
    let mut digits = Vec::with_capacity(ndigits);
    for i in 0..ndigits {
        let off = 8 + i * 2;
        digits.push(u16::from_be_bytes([bytes[off], bytes[off + 1]]));
    }

    let mut out = String::new();
    if sign == 0x4000 {
        out.push('-');
    }

    if ndigits == 0 || weight < 0 {
        out.push('0');
    } else {
        for p in (0..=weight).rev() {
            let k = (weight - p) as usize;
            let val = digits.get(k).copied().unwrap_or(0);
            if p == weight {
                let _ = write!(out, "{val}");
            } else {
                let _ = write!(out, "{val:04}");
            }
        }
    }

    if dscale > 0 {
        out.push('.');
        let groups = dscale.div_ceil(4);
        let mut frac = String::with_capacity(groups * 4);
        for g in 1..=groups {
            let p = -(g as i32);
            let k = weight - p;
            let val = if k >= 0 {
                digits.get(k as usize).copied().unwrap_or(0)
            } else {
                0
            };
            let _ = write!(frac, "{val:04}");
        }
        out.push_str(&frac[..dscale]);
    }

    Some(out)
}

fn civil_from_unix_days(days_since_unix_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_unix_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m as u32, d as u32)
}

fn format_pg_date(pg_days: i32) -> String {
    if pg_days == i32::MAX {
        return "infinity".to_owned();
    }
    if pg_days == i32::MIN {
        return "-infinity".to_owned();
    }
    let (y, m, d) = civil_from_unix_days(i64::from(pg_days) + PG_EPOCH_UNIX_DAYS);
    format!("{y:04}-{m:02}-{d:02}")
}

fn format_pg_timestamp(pg_micros: i64, with_tz: bool) -> String {
    if pg_micros == i64::MAX {
        return "infinity".to_owned();
    }
    if pg_micros == i64::MIN {
        return "-infinity".to_owned();
    }
    let days = pg_micros.div_euclid(MICROS_PER_DAY);
    let rem_micros = pg_micros.rem_euclid(MICROS_PER_DAY) as u64;
    let secs = rem_micros / 1_000_000;
    let frac = rem_micros % 1_000_000;
    let hour = secs / 3_600;
    let min = (secs % 3_600) / 60;
    let sec = secs % 60;
    let (y, m, d) = civil_from_unix_days(days + PG_EPOCH_UNIX_DAYS);

    let mut out = format!("{y:04}-{m:02}-{d:02} {hour:02}:{min:02}:{sec:02}");
    if frac > 0 {
        let frac_str = format!("{frac:06}");
        let trimmed = frac_str.trim_end_matches('0');
        let _ = write!(out, ".{trimmed}");
    }
    if with_tz {
        out.push_str("+00");
    }
    out
}

pub fn format_table(result: &QueryResult) -> String {
    if result.columns.is_empty() {
        return "(0 rows)\n".to_owned();
    }

    let display_rows: Vec<Vec<String>> = result
        .rows
        .iter()
        .map(|row| row.iter().map(CellValue::as_display).collect())
        .collect();

    let mut widths: Vec<usize> = result.columns.iter().map(|c| c.chars().count()).collect();
    for row in &display_rows {
        for (i, cell) in row.iter().enumerate() {
            let max_line = cell
                .lines()
                .map(|line| line.chars().count())
                .max()
                .unwrap_or(0);
            widths[i] = widths[i].max(max_line);
        }
    }

    let mut out = String::new();
    for (i, col) in result.columns.iter().enumerate() {
        if i > 0 {
            out.push_str(" | ");
        }
        let _ = write!(out, "{col:<width$}", width = widths[i]);
    }
    out.push('\n');

    for (i, &w) in widths.iter().enumerate() {
        if i > 0 {
            out.push_str("-+-");
        }
        for _ in 0..w {
            out.push('-');
        }
    }
    out.push('\n');

    for row in &display_rows {
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                out.push_str(" | ");
            }
            let flat = cell.replace('\n', "\\n");
            let _ = write!(out, "{flat:<width$}", width = widths[i]);
        }
        out.push('\n');
    }

    let suffix = if result.rows.len() == 1 {
        "row"
    } else {
        "rows"
    };
    let _ = writeln!(out, "({} {suffix})", result.rows.len());
    out
}

pub fn format_tsv(result: &QueryResult) -> String {
    if result.columns.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    for (i, col) in result.columns.iter().enumerate() {
        if i > 0 {
            out.push('\t');
        }
        out.push_str(col);
    }
    out.push('\n');
    for row in &result.rows {
        for (i, cell) in row.iter().enumerate() {
            if i > 0 {
                out.push('\t');
            }
            out.push_str(&cell.as_tsv());
        }
        out.push('\n');
    }
    out
}

fn write_json_string(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

pub fn format_json(result: &QueryResult) -> String {
    let mut out = String::from("[\n");
    for (row_idx, row) in result.rows.iter().enumerate() {
        if row_idx > 0 {
            out.push_str(",\n");
        }
        out.push_str("  {");
        for (col_idx, (col, cell)) in result.columns.iter().zip(row.iter()).enumerate() {
            if col_idx > 0 {
                out.push_str(", ");
            }
            write_json_string(&mut out, col);
            out.push_str(": ");
            cell.write_json(&mut out);
        }
        out.push('}');
    }
    if !result.rows.is_empty() {
        out.push('\n');
    }
    out.push_str("]\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_pg_numeric(weight: i16, sign: u16, dscale: u16, digits: &[u16]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&(digits.len() as u16).to_be_bytes());
        buf.extend_from_slice(&weight.to_be_bytes());
        buf.extend_from_slice(&sign.to_be_bytes());
        buf.extend_from_slice(&dscale.to_be_bytes());
        for d in digits {
            buf.extend_from_slice(&d.to_be_bytes());
        }
        buf
    }

    #[test]
    fn decodes_pg_numeric_wire_format() {
        assert_eq!(
            decode_pg_numeric(&encode_pg_numeric(0, 0, 0, &[])),
            Some("0".to_owned())
        );
        assert_eq!(
            decode_pg_numeric(&encode_pg_numeric(0, 0, 2, &[])),
            Some("0.00".to_owned())
        );
        assert_eq!(
            decode_pg_numeric(&encode_pg_numeric(1, 0, 0, &[12, 3456])),
            Some("123456".to_owned())
        );
        assert_eq!(
            decode_pg_numeric(&encode_pg_numeric(1, 0, 0, &[12])),
            Some("120000".to_owned())
        );
        assert_eq!(
            decode_pg_numeric(&encode_pg_numeric(0, 0x4000, 2, &[12, 3000])),
            Some("-12.30".to_owned())
        );
        assert_eq!(
            decode_pg_numeric(&encode_pg_numeric(-1, 0, 3, &[50])),
            Some("0.005".to_owned())
        );
        assert_eq!(
            decode_pg_numeric(&encode_pg_numeric(-2, 0, 6, &[500])),
            Some("0.000005".to_owned())
        );
        assert_eq!(
            decode_pg_numeric(&encode_pg_numeric(0, 0xC000, 0, &[])),
            Some("NaN".to_owned())
        );
    }

    #[test]
    fn formats_pg_dates_and_timestamps() {
        assert_eq!(format_pg_date(0), "2000-01-01");
        assert_eq!(format_pg_date(-10_957), "1970-01-01");
        assert_eq!(format_pg_date(8_825), "2024-02-29");
        assert_eq!(format_pg_timestamp(0, true), "2000-01-01 00:00:00+00");
        assert_eq!(
            format_pg_timestamp(3_661_500_000, false),
            "2000-01-01 01:01:01.5"
        );
        assert_eq!(
            format_pg_timestamp(-1_000_000, true),
            "1999-12-31 23:59:59+00"
        );
    }

    #[test]
    fn formats_table_tsv_and_json() {
        let res = QueryResult {
            columns: vec!["id".to_owned(), "name".to_owned(), "active".to_owned()],
            rows: vec![
                vec![
                    CellValue::Int(42),
                    CellValue::Text("Sub \"A\"".to_owned()),
                    CellValue::Bool(true),
                ],
                vec![CellValue::Int(7), CellValue::Null, CellValue::Bool(false)],
            ],
            total_rows: 2,
            truncated: false,
        };

        let table = format_table(&res);
        assert!(table.contains("id | name    | active"));
        assert!(table.contains("42 | Sub \"A\" | true"));
        assert!(table.contains("7  | NULL    | false"));
        assert!(table.contains("(2 rows)"));

        let tsv = format_tsv(&res);
        assert_eq!(tsv, "id\tname\tactive\n42\tSub \"A\"\ttrue\n7\t\tfalse\n");

        let json = format_json(&res);
        assert!(json.contains("\"id\": 42, \"name\": \"Sub \\\"A\\\"\", \"active\": true"));
        assert!(json.contains("\"id\": 7, \"name\": null, \"active\": false"));
    }
}
