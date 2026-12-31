use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::time::Instant;

use anyhow::{Context, Result};
use sqlx::{Acquire, AssertSqlSafe};
use tracing::info;

use super::fetch::{
    ACTIVE_LINE_PRED, NON_LINE_CIRCUIT_MEMBER_ROLES, SWITCHABLE_PRED, expanded_circuit_ways_sql,
};
use super::seeds::CORE_MIN_VOLTAGE;
use super::solve::{GridMembership, GridStatRow, LineSplitPart, Stage2Output};
use super::types::*;

/// Maximum number of connected neighbor edges projected per circuit into
/// `power_circuit_summary.circuits` / `power_grid_line_split.circuits` MVT JSON.
pub(crate) const MAX_SUMMARY_EDGES: usize = 25;

/// Maximum number of provenance notes serialized into `power_solved_circuit.notes`.
pub(crate) const MAX_PERSISTED_NOTES: usize = 15;

const SOLVED_CIRCUIT_NON_PK_COLS: &[&str] = &[
    "kind",
    "is_synthetic",
    "non_bridging",
    "non_bridging_reason",
    "non_bridging_via_node_id",
    "grid_id",
    "substation_osm_type",
    "substation_osm_id",
    "bus_index",
    "bus_count",
    "max_voltage",
    "voltages",
    "frequency",
    "is_dc",
    "length_km",
    "effective_km",
    "substation_names",
    "bbox",
    "notes",
];

fn qualified_cols(prefix: &str, cols: &[&str]) -> String {
    cols.iter()
        .map(|c| format!("{prefix}.{c}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn set_assignments(src: &str, cols: &[&str]) -> String {
    cols.iter()
        .map(|c| format!("{c} = {src}.{c}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn solved_circuit_all_cols() -> String {
    format!("circuit_id, {}", SOLVED_CIRCUIT_NON_PK_COLS.join(", "))
}

/// Shared staging DDL for split-line raw + materialized geometry tables.
pub(crate) fn create_split_staging_tables_sql(raw: &str, stage: &str) -> String {
    format!(
        "CREATE TEMP TABLE {raw} (
             osm_id bigint NOT NULL, part_idx bigint NOT NULL,
             v_start integer NOT NULL, v_end integer NOT NULL,
             expected_npoints integer NOT NULL,
             grid_id text, circuit_id bigint
         );
         CREATE TEMP TABLE {stage} (
             osm_id bigint NOT NULL, part_idx bigint NOT NULL,
             grid_id text, circuit_ids text, circuits text,
             geom geometry(LineString, 3857) NOT NULL,
             PRIMARY KEY (osm_id, part_idx)
         );"
    )
}

/// Shared staging DDL for grid stats table.
pub(crate) fn create_stats_staging_table_sql(stats: &str) -> String {
    format!(
        "CREATE TEMP TABLE {stats} (
             grid_id text PRIMARY KEY, name text, way_count integer NOT NULL,
             approx_km double precision NOT NULL, max_voltage integer,
             colliding_seeds text[]
         );"
    )
}

/// Shared staging DDL for per-circuit aggregated neighbor edges.
pub(crate) fn create_edges_agg_table_sql(table: &str, on_commit_drop: bool) -> String {
    let suffix = if on_commit_drop {
        " ON COMMIT DROP"
    } else {
        ""
    };
    format!(
        "CREATE TEMP TABLE {table} (
             circuit_id bigint PRIMARY KEY,
             edge_count integer NOT NULL,
             edges jsonb NOT NULL
         ){suffix};"
    )
}

/// Single source of truth for building the compact circuit JSONB object stored
/// in `power_circuit_summary.circuits` and `power_grid_line_split.circuits`
/// (referencing aliases `sc`, `pc`, and `ce`).
pub(crate) fn solved_circuit_jsonb_expr() -> String {
    format!(
        "jsonb_strip_nulls(jsonb_build_object(
            'id', sc.circuit_id,
            'k', sc.kind,
            'g', sc.grid_id,
            'bi', sc.bus_index,
            'bc', sc.bus_count,
            'nbr', sc.non_bridging_reason,
            'nbnid', sc.non_bridging_via_node_id,
            'notes', sc.notes,
            'ec', CASE WHEN ce.edge_count > {MAX_SUMMARY_EDGES} THEN ce.edge_count END,
            'edges', ce.edges,
            'name', pc.name,
            'ref', pc.ref,
            'refs', pc.refs,
            'vs', CASE
                WHEN cardinality(COALESCE(NULLIF(pc.voltages, '{{}}'::integer[]), sc.voltages)) > 1
                THEN to_jsonb(COALESCE(NULLIF(pc.voltages, '{{}}'::integer[]), sc.voltages))
            END,
            'mv', COALESCE(pc.max_voltage, sc.max_voltage),
            'freq', COALESCE(pc.frequency, sc.frequency),
            'dc', NULLIF(sc.is_dc, false),
            'cables', pc.cables,
            'op', pc.operator,
            'op_wd', pc.operator_wikidata,
            'start', pc.start_date,
            'nb', NULLIF(sc.non_bridging, false),
            'const', NULLIF(COALESCE(pc.construction, false), false),
            'disused', NULLIF(COALESCE(pc.disused, false), false),
            'km', NULLIF(sc.length_km, 0.0),
            'subs', CASE
                WHEN sc.substation_names IS NOT NULL AND cardinality(sc.substation_names) > 0
                THEN to_jsonb(sc.substation_names)
            END,
            'wd', pc.wikidata,
            'wp', pc.wikipedia,
            'web', pc.website,
            'bbox', CASE
                WHEN sc.bbox IS NOT NULL AND cardinality(sc.bbox) = 4
                THEN jsonb_build_array(
                    round(sc.bbox[1]::numeric, 5), round(sc.bbox[2]::numeric, 5),
                    round(sc.bbox[3]::numeric, 5), round(sc.bbox[4]::numeric, 5)
                )
            END
        ))"
    )
}

/// Shared correlated subquery computing `power_grid_line_split.circuits` for row alias `sp`.
pub(crate) fn split_circuits_subquery_sql(
    member_table: &str,
    circuit_table: &str,
    edges_table: &str,
) -> String {
    let jsonb_expr = solved_circuit_jsonb_expr();
    format!(
        "SELECT jsonb_agg({jsonb_expr} ORDER BY sc.circuit_id)::text
         FROM {member_table} m
         JOIN {circuit_table} sc ON sc.circuit_id = m.circuit_id
         LEFT JOIN power_circuit pc ON NOT sc.is_synthetic AND pc.osm_id = sc.circuit_id
         LEFT JOIN {edges_table} ce ON ce.circuit_id = sc.circuit_id
         WHERE m.member_kind = 'L' AND m.osm_type = 'W'
           AND m.osm_id = sp.osm_id AND m.part_idx = sp.part_idx"
    )
}

/// Shared tuple-comparison `IS DISTINCT FROM` upsert SQL for `power_solved_circuit`,
/// covering every non-PK column so unchanged rows are never rewritten.
pub(crate) fn upsert_solved_circuit_sql(source_table: &str) -> String {
    let all_cols = solved_circuit_all_cols();
    let set_cols = set_assignments("EXCLUDED", SOLVED_CIRCUIT_NON_PK_COLS);
    let lhs = qualified_cols("power_solved_circuit", SOLVED_CIRCUIT_NON_PK_COLS);
    let rhs = qualified_cols("EXCLUDED", SOLVED_CIRCUIT_NON_PK_COLS);
    format!(
        "INSERT INTO power_solved_circuit ({all_cols})
         SELECT {all_cols} FROM {source_table}
         ON CONFLICT (circuit_id) DO UPDATE
         SET {set_cols}
         WHERE ({lhs}) IS DISTINCT FROM ({rhs})"
    )
}

fn merge_solved_circuit_sql(source_table: &str) -> String {
    let all_cols = solved_circuit_all_cols();
    let s_all = format!(
        "s.circuit_id, {}",
        qualified_cols("s", SOLVED_CIRCUIT_NON_PK_COLS)
    );
    let set_cols = set_assignments("s", SOLVED_CIRCUIT_NON_PK_COLS);
    let lhs = qualified_cols("c", SOLVED_CIRCUIT_NON_PK_COLS);
    let rhs = qualified_cols("s", SOLVED_CIRCUIT_NON_PK_COLS);
    format!(
        "MERGE INTO power_solved_circuit c
         USING {source_table} s
         ON c.circuit_id = s.circuit_id
         WHEN MATCHED AND ({lhs}) IS DISTINCT FROM ({rhs})
             THEN UPDATE SET {set_cols}
         WHEN NOT MATCHED BY TARGET THEN INSERT ({all_cols}) VALUES ({s_all})
         WHEN NOT MATCHED BY SOURCE THEN DELETE"
    )
}

/// Shared diff-upsert SQL for `power_grid_stats` from a staging table.
pub(crate) fn diff_upsert_grid_stats_sql(stage_table: &str) -> String {
    format!(
        "DELETE FROM power_grid_stats st
         WHERE NOT EXISTS (SELECT 1 FROM {stage_table} s WHERE s.grid_id = st.grid_id);
         INSERT INTO power_grid_stats (
             grid_id, name, way_count, approx_km, max_voltage, colliding_seeds, updated_at
         )
         SELECT grid_id, name, way_count, approx_km, max_voltage, colliding_seeds, now()
         FROM {stage_table}
         ON CONFLICT (grid_id) DO UPDATE
         SET name = EXCLUDED.name, way_count = EXCLUDED.way_count, approx_km = EXCLUDED.approx_km,
             max_voltage = EXCLUDED.max_voltage, colliding_seeds = EXCLUDED.colliding_seeds,
             updated_at = now()
         WHERE (
             power_grid_stats.name, power_grid_stats.way_count, power_grid_stats.approx_km,
             power_grid_stats.max_voltage, power_grid_stats.colliding_seeds
         ) IS DISTINCT FROM (
             EXCLUDED.name, EXCLUDED.way_count, EXCLUDED.approx_km,
             EXCLUDED.max_voltage, EXCLUDED.colliding_seeds
         )"
    )
}

/// Build a `SELECT (circuit_id, edge_count, edges)` query aggregating up to
/// `MAX_SUMMARY_EDGES` connected neighbors per circuit.
pub(crate) fn circuit_edges_agg_select_sql(
    circuit_table: &str,
    edge_table: &str,
    scope_table: Option<&str>,
) -> String {
    let (filter_a, filter_b) = match scope_table {
        Some(t) => (
            format!("WHERE EXISTS (SELECT 1 FROM {t} s WHERE s.circuit_id = e.circuit_a)"),
            format!("WHERE EXISTS (SELECT 1 FROM {t} s WHERE s.circuit_id = e.circuit_b)"),
        ),
        None => (String::new(), String::new()),
    };
    format!(
        "WITH circuit_edges_dir AS (
             SELECT e.circuit_a AS circuit_id, e.circuit_b AS peer_id,
                    e.link_kind, e.via_osm_type, e.via_osm_id, e.via_lon, e.via_lat, e.is_intertie
             FROM {edge_table} e
             {filter_a}
             UNION ALL
             SELECT e.circuit_b AS circuit_id, e.circuit_a AS peer_id,
                    e.link_kind, e.via_osm_type, e.via_osm_id, e.via_lon, e.via_lat, e.is_intertie
             FROM {edge_table} e
             {filter_b}
         ),
         circuit_edges_dedup AS (
             SELECT
                 circuit_id,
                 peer_id,
                 link_kind,
                 bool_or(is_intertie) AS is_intertie,
                 count(*)::integer AS link_count,
                 (array_agg(via_osm_type ORDER BY via_osm_id))[1] AS via_osm_type,
                 min(via_osm_id) AS via_osm_id,
                 (
                     SELECT jsonb_agg(jsonb_build_array(lon5, lat5) ORDER BY first_ord)
                     FROM (
                         SELECT
                             round(u.x_lon::numeric, 5) AS lon5,
                             round(u.x_lat::numeric, 5) AS lat5,
                             min(u.ord) AS first_ord
                         FROM unnest(
                             array_agg(via_lon ORDER BY via_osm_id)
                                 FILTER (WHERE via_lon IS NOT NULL AND via_lat IS NOT NULL),
                             array_agg(via_lat ORDER BY via_osm_id)
                                 FILTER (WHERE via_lon IS NOT NULL AND via_lat IS NOT NULL)
                         ) WITH ORDINALITY AS u(x_lon, x_lat, ord)
                         GROUP BY 1, 2
                         ORDER BY 3
                         LIMIT 12
                     ) sub
                 ) AS pts
             FROM circuit_edges_dir
             GROUP BY circuit_id, peer_id, link_kind
         ),
         circuit_edges_ranked AS (
             SELECT
                 d.circuit_id,
                 count(*) OVER (PARTITION BY d.circuit_id)::integer AS edge_count,
                 row_number() OVER (
                     PARTITION BY d.circuit_id
                     ORDER BY
                         d.is_intertie DESC,
                         COALESCE(npc.max_voltage, nsc.max_voltage) DESC NULLS LAST,
                         (nsc.circuit_id < 0) ASC,
                         COALESCE(nsc.length_km, 0.0) DESC,
                         d.peer_id,
                         d.link_kind,
                         d.via_osm_id
                 ) AS rn,
                 jsonb_strip_nulls(jsonb_build_object(
                     'id', nsc.circuit_id,
                     'k', nsc.kind,
                     'l', COALESCE(
                         npc.name,
                         npc.ref,
                         CASE
                             WHEN nsc.substation_names IS NOT NULL AND cardinality(nsc.substation_names) = 2
                             THEN array_to_string(nsc.substation_names, ' ↔ ')
                             WHEN nsc.substation_names IS NOT NULL AND cardinality(nsc.substation_names) > 0
                             THEN array_to_string(nsc.substation_names, ', ')
                         END
                     ),
                     'mv', COALESCE(npc.max_voltage, nsc.max_voltage),
                     'dc', NULLIF(nsc.is_dc, false),
                     'km', NULLIF(nsc.length_km, 0.0),
                     'g', nsc.grid_id,
                     'bi', CASE WHEN nsc.bus_count > 1 THEN nsc.bus_index END,
                     'bc', CASE WHEN nsc.bus_count > 1 THEN nsc.bus_count END,
                     'st', NULLIF(btrim(nsc.substation_osm_type::text), ''),
                     'sid', nsc.substation_osm_id,
                     'lk', d.link_kind,
                     'n', CASE WHEN d.link_count > 1 THEN d.link_count END,
                     'it', NULLIF(d.is_intertie, false),
                     'ur', CASE
                         WHEN spc.osm_id IS NOT NULL
                          AND nsc.substation_osm_id IS NOT NULL
                          AND NOT EXISTS (
                              SELECT 1
                              FROM jsonb_array_elements(COALESCE(spc.members, '[]'::jsonb)) AS rm
                              WHERE rm->>'type' = lower(btrim(nsc.substation_osm_type::text))
                                AND (rm->>'id')::bigint = nsc.substation_osm_id
                                AND COALESCE(lower(trim(rm->>'role')), '') NOT IN ('historic', 'disused', 'abandoned', 'proposed', 'construction')
                          )
                             THEN true
                         WHEN ssc.substation_osm_id IS NOT NULL
                          AND npc.osm_id IS NOT NULL
                          AND NOT EXISTS (
                              SELECT 1
                              FROM jsonb_array_elements(COALESCE(npc.members, '[]'::jsonb)) AS rm
                              WHERE rm->>'type' = lower(btrim(ssc.substation_osm_type::text))
                                AND (rm->>'id')::bigint = ssc.substation_osm_id
                                AND COALESCE(lower(trim(rm->>'role')), '') NOT IN ('historic', 'disused', 'abandoned', 'proposed', 'construction')
                          )
                             THEN true
                     END,
                     'vid', NULLIF(d.via_osm_id, 0),
                     'pts', d.pts,
                     'bbox', CASE
                         WHEN nsc.bbox IS NOT NULL AND cardinality(nsc.bbox) = 4
                         THEN jsonb_build_array(
                             round(nsc.bbox[1]::numeric, 5), round(nsc.bbox[2]::numeric, 5),
                             round(nsc.bbox[3]::numeric, 5), round(nsc.bbox[4]::numeric, 5)
                         )
                     END
                 )) AS edge_obj
             FROM circuit_edges_dedup d
             JOIN {circuit_table} ssc ON ssc.circuit_id = d.circuit_id
             LEFT JOIN power_circuit spc ON NOT ssc.is_synthetic AND spc.osm_id = ssc.circuit_id
             JOIN {circuit_table} nsc ON nsc.circuit_id = d.peer_id
             LEFT JOIN power_circuit npc ON NOT nsc.is_synthetic AND npc.osm_id = nsc.circuit_id
         )
         SELECT
             circuit_id,
             max(edge_count)::integer AS edge_count,
             jsonb_agg(edge_obj ORDER BY rn) AS edges
         FROM circuit_edges_ranked
         WHERE rn <= {MAX_SUMMARY_EDGES}
         GROUP BY circuit_id"
    )
}

pub(crate) use crate::copy_escape;

pub(crate) fn copy_escape_text_array(items: &[String]) -> String {
    let mut array_lit = String::from("{");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            array_lit.push(',');
        }
        array_lit.push('"');
        for c in item.chars() {
            match c {
                '\\' => array_lit.push_str("\\\\"),
                '"' => array_lit.push_str("\\\""),
                _ => array_lit.push(c),
            }
        }
        array_lit.push('"');
    }
    array_lit.push('}');
    copy_escape(&array_lit)
}

pub(crate) fn copy_f64_array(items: &[f64]) -> String {
    let mut out = String::from("{");
    for (i, v) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{v:.5}");
    }
    out.push('}');
    out
}

fn copy_i32_array(items: &[i32]) -> String {
    let mut out = String::from("{");
    for (i, v) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        let _ = write!(out, "{v}");
    }
    out.push('}');
    out
}

struct TsvBuf {
    buf: String,
    at_row_start: bool,
}

impl TsvBuf {
    fn with_capacity(cap: usize) -> Self {
        Self {
            buf: String::with_capacity(cap),
            at_row_start: true,
        }
    }

    fn sep(&mut self) {
        if self.at_row_start {
            self.at_row_start = false;
        } else {
            self.buf.push('\t');
        }
    }

    fn raw(&mut self, v: impl std::fmt::Display) -> &mut Self {
        self.sep();
        let _ = write!(self.buf, "{v}");
        self
    }

    fn opt_raw(&mut self, v: Option<impl std::fmt::Display>) -> &mut Self {
        self.sep();
        match v {
            Some(val) => {
                let _ = write!(self.buf, "{val}");
            }
            None => self.buf.push_str("\\N"),
        }
        self
    }

    fn bool_col(&mut self, v: bool) -> &mut Self {
        self.sep();
        self.buf.push(if v { 't' } else { 'f' });
        self
    }

    fn str_col(&mut self, s: &str) -> &mut Self {
        self.sep();
        self.buf.push_str(&copy_escape(s));
        self
    }

    fn opt_str(&mut self, s: Option<&str>) -> &mut Self {
        self.sep();
        match s {
            Some(val) => self.buf.push_str(&copy_escape(val)),
            None => self.buf.push_str("\\N"),
        }
        self
    }

    fn opt_text_array(&mut self, arr: Option<&[String]>) -> &mut Self {
        self.sep();
        match arr {
            Some(items) if !items.is_empty() => self.buf.push_str(&copy_escape_text_array(items)),
            _ => self.buf.push_str("\\N"),
        }
        self
    }

    fn f64_array(&mut self, items: &[f64]) -> &mut Self {
        self.sep();
        self.buf.push_str(&copy_f64_array(items));
        self
    }

    fn int_array(&mut self, items: &[i32]) -> &mut Self {
        self.sep();
        if items.is_empty() {
            self.buf.push_str("\\N");
        } else {
            self.buf.push_str(&copy_i32_array(items));
        }
        self
    }

    fn end_row(&mut self) {
        self.buf.push('\n');
        self.at_row_start = true;
    }

    async fn copy_into(
        self,
        conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
        table: &str,
        columns: &str,
    ) -> Result<()> {
        if self.buf.is_empty() {
            return Ok(());
        }
        let copy_sql = format!("COPY {table} ({columns}) FROM STDIN WITH (FORMAT text)");
        let mut copy = conn
            .copy_in_raw(&copy_sql)
            .await
            .with_context(|| format!("starting COPY into {table}"))?;
        copy.send(self.buf.as_bytes()).await?;
        copy.finish().await?;
        Ok(())
    }
}

fn format_notes_json(notes: &[CircuitNote]) -> Option<String> {
    if notes.is_empty() {
        return None;
    }
    let mut seen: HashSet<(CircuitNoteKind, i64)> = HashSet::new();
    let mut out = String::from("[");
    let mut count = 0usize;
    for n in notes {
        if n.node_id <= 0 || !seen.insert((n.kind, n.node_id)) {
            continue;
        }
        if count > 0 {
            out.push(',');
        }
        let _ = write!(out, "{{\"k\":\"{}\",\"nid\":{}", n.kind.as_str(), n.node_id);
        if n.way_id > 0 {
            let _ = write!(out, ",\"w\":{}", n.way_id);
        }
        out.push('}');
        count += 1;
        if count >= MAX_PERSISTED_NOTES {
            break;
        }
    }
    if count == 0 {
        return None;
    }
    out.push(']');
    Some(out)
}

pub(crate) async fn copy_solved_circuits<'a>(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    table: &str,
    circuits: impl IntoIterator<Item = &'a SolvedCircuit>,
    mut grid_id_for: impl FnMut(&SolvedCircuit) -> Option<&'a str>,
) -> Result<()> {
    let mut tsv = TsvBuf::with_capacity(1024);
    for c in circuits {
        let notes_json = format_notes_json(&c.notes);
        tsv.raw(c.circuit_id)
            .raw(c.kind.as_str())
            .bool_col(c.kind.is_synthetic())
            .bool_col(c.is_non_bridging())
            .opt_raw(c.non_bridging_reason.map(|r| r.as_str()))
            .opt_raw(c.non_bridging_via_node_id)
            .opt_str(grid_id_for(c))
            .opt_raw(c.substation_osm_type)
            .opt_raw(c.substation_osm_id)
            .opt_raw(c.bus_index)
            .opt_raw(c.bus_count)
            .opt_raw(c.max_voltage)
            .int_array(&c.voltages)
            .opt_str(c.frequency_raw.as_deref())
            .bool_col(c.is_dc())
            .raw(format_args!("{:.1}", c.length_km))
            .raw(format_args!("{:.3}", c.effective_km))
            .opt_text_array(Some(c.substation_names.as_slice()))
            .f64_array(&c.bbox)
            .opt_str(notes_json.as_deref())
            .end_row();
    }
    let cols = solved_circuit_all_cols();
    tsv.copy_into(conn, table, &cols).await
}

pub(crate) async fn copy_solved_substations<'a>(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    table: &str,
    substations: impl IntoIterator<Item = &'a SolvedSubstation>,
) -> Result<()> {
    let mut seen: HashSet<(char, i64)> = HashSet::new();
    let mut tsv = TsvBuf::with_capacity(1024);
    for s in substations {
        if seen.insert((s.osm_type, s.osm_id)) {
            tsv.raw(s.osm_type)
                .raw(s.osm_id)
                .raw(s.role.as_str())
                .raw(s.detail.as_str())
                .opt_raw(s.note.map(|n| n.as_str()))
                .end_row();
        }
    }
    tsv.copy_into(conn, table, "osm_type, osm_id, role, detail, note")
        .await
}

pub(crate) async fn copy_solved_circuit_members<'a>(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    table: &str,
    members: impl IntoIterator<Item = &'a SolvedCircuitMember>,
) -> Result<()> {
    let mut seen: HashSet<(i64, char, char, i64, i64)> = HashSet::new();
    let mut tsv = TsvBuf::with_capacity(1024);
    for m in members {
        if seen.insert((
            m.circuit_id,
            m.member_kind,
            m.osm_type,
            m.osm_id,
            m.part_idx,
        )) {
            tsv.raw(m.circuit_id)
                .raw(m.member_kind)
                .raw(m.osm_type)
                .raw(m.osm_id)
                .raw(m.part_idx)
                .end_row();
        }
    }
    tsv.copy_into(
        conn,
        table,
        "circuit_id, member_kind, osm_type, osm_id, part_idx",
    )
    .await
}

/// Resolve exact WGS84 coordinates for edge junctions (`via_lon`, `via_lat`)
/// and circuit provenance notes (`notes[*].pt`) via PK lookups against
/// `power_line` (using exact 1-based vertex positions already known in Rust
/// memory), falling back to `power_point` / `power_polygon` only when needed.
pub(crate) async fn enrich_stage1_coordinates<'a>(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    circuit_table: &str,
    edge_table: &str,
    lines: &[LineInput],
    circuits: impl IntoIterator<Item = &'a SolvedCircuit>,
    edges: impl IntoIterator<Item = &'a SolvedCircuitEdge>,
) -> Result<()> {
    let mut wanted_nodes: HashMap<i64, Option<(i64, i32, i32)>> = HashMap::new();
    for e in edges {
        if e.via_osm_type == Some('N') && e.via_osm_id > 0 {
            wanted_nodes.entry(e.via_osm_id).or_insert(None);
        }
    }
    for c in circuits {
        let mut seen_in_circuit: HashSet<(CircuitNoteKind, i64)> = HashSet::new();
        for n in &c.notes {
            if n.node_id > 0 && seen_in_circuit.insert((n.kind, n.node_id)) {
                wanted_nodes.entry(n.node_id).or_insert(None);
                if seen_in_circuit.len() >= MAX_PERSISTED_NOTES {
                    break;
                }
            }
        }
    }

    let mut missing = wanted_nodes.len();
    if missing > 0 {
        'lines_loop: for l in lines {
            let Ok(npts) = i32::try_from(l.nodes.len()) else {
                continue;
            };
            for (pos, &nid) in l.nodes.iter().enumerate() {
                if let Some(slot) = wanted_nodes.get_mut(&nid)
                    && slot.is_none()
                {
                    *slot = Some((l.osm_id, (pos + 1) as i32, npts));
                    missing -= 1;
                    if missing == 0 {
                        break 'lines_loop;
                    }
                }
            }
        }
    }

    sqlx::raw_sql(
        "DROP TABLE IF EXISTS tmp_node_way_hints, tmp_node_coords;
         CREATE TEMP TABLE tmp_node_way_hints (
             nid bigint PRIMARY KEY,
             way_id bigint,
             pt_idx integer,
             expected_npoints integer
         );
         CREATE TEMP TABLE tmp_node_coords (
             nid bigint PRIMARY KEY,
             lon double precision NOT NULL,
             lat double precision NOT NULL
         );",
    )
    .execute(&mut **conn)
    .await
    .context("creating node coordinate enrichment temp tables")?;

    if !wanted_nodes.is_empty() {
        let mut tsv = TsvBuf::with_capacity(wanted_nodes.len() * 32);
        for (nid, hint) in &wanted_nodes {
            let (way_id, pt_idx, expected_npts) = match *hint {
                Some((w, p, n)) => (Some(w), Some(p), Some(n)),
                None => (None, None, None),
            };
            tsv.raw(nid)
                .opt_raw(way_id)
                .opt_raw(pt_idx)
                .opt_raw(expected_npts)
                .end_row();
        }
        tsv.copy_into(
            conn,
            "tmp_node_way_hints",
            "nid, way_id, pt_idx, expected_npoints",
        )
        .await?;

        let resolve_nodes_sql = "INSERT INTO tmp_node_coords (nid, lon, lat)
             SELECT nid,
                    ST_X(ST_Transform(geom_3857, 4326)),
                    ST_Y(ST_Transform(geom_3857, 4326))
             FROM (
                 SELECT DISTINCT ON (h.nid)
                        h.nid,
                        CASE
                            WHEN l.geom IS NOT NULL AND h.pt_idx IS NOT NULL
                             AND ST_NPoints(l.geom) = h.expected_npoints
                            THEN ST_PointN(l.geom, h.pt_idx)
                            ELSE pt.geom
                        END AS geom_3857
                 FROM tmp_node_way_hints h
                 LEFT JOIN power_line l ON h.way_id IS NOT NULL AND l.osm_id = h.way_id
                 LEFT JOIN power_point pt
                   ON (l.geom IS NULL OR h.pt_idx IS NULL OR ST_NPoints(l.geom) <> h.expected_npoints)
                  AND pt.osm_type = 'N' AND pt.osm_id = h.nid
                 ORDER BY h.nid
             ) q
             WHERE geom_3857 IS NOT NULL
             ON CONFLICT (nid) DO NOTHING;";
        sqlx::raw_sql(resolve_nodes_sql)
            .execute(&mut **conn)
            .await
            .context("resolving node WGS84 coordinates for edges and boundary splits")?;
    }

    let node_updates_sql = if wanted_nodes.is_empty() {
        String::new()
    } else {
        format!(
            "UPDATE {edge_table} e
             SET via_lon = nc.lon,
                 via_lat = nc.lat
             FROM tmp_node_coords nc
             WHERE e.via_osm_type = 'N' AND nc.nid = e.via_osm_id;

             UPDATE {circuit_table} c
             SET notes = (
                 SELECT jsonb_agg(
                     CASE
                         WHEN nc.lon IS NOT NULL THEN
                             elem || jsonb_build_object(
                                 'pt', jsonb_build_array(round(nc.lon::numeric, 5), round(nc.lat::numeric, 5))
                             )
                         ELSE elem
                     END
                     ORDER BY ord
                 )
                 FROM jsonb_array_elements(c.notes) WITH ORDINALITY AS t(elem, ord)
                 LEFT JOIN tmp_node_coords nc ON nc.nid = (elem->>'nid')::bigint
             )
             WHERE c.notes IS NOT NULL;"
        )
    };

    let enrich_sql = format!(
        "{node_updates_sql}
         UPDATE {edge_table} e
         SET via_lon = ST_X(ST_Transform(src.g, 4326)),
             via_lat = ST_Y(ST_Transform(src.g, 4326))
         FROM (
             SELECT d.via_osm_type, d.via_osm_id,
                    COALESCE(
                        ST_PointOnSurface(poly.geom),
                        ST_PointOnSurface(ln.geom)
                    ) AS g
             FROM (
                 SELECT DISTINCT via_osm_type, via_osm_id
                 FROM {edge_table}
                 WHERE via_osm_type IN ('W', 'R') AND via_osm_id > 0
             ) d
             LEFT JOIN power_polygon poly
               ON poly.osm_type = d.via_osm_type AND poly.osm_id = d.via_osm_id
             LEFT JOIN power_line ln
               ON poly.geom IS NULL AND d.via_osm_type = 'W' AND ln.osm_id = d.via_osm_id
         ) src
         WHERE e.via_osm_type = src.via_osm_type
           AND e.via_osm_id = src.via_osm_id
           AND src.g IS NOT NULL;

         DROP TABLE IF EXISTS tmp_node_way_hints, tmp_node_coords;"
    );
    sqlx::raw_sql(AssertSqlSafe(enrich_sql))
        .execute(&mut **conn)
        .await
        .context("enriching edge junction coordinates and boundary split points")?;

    Ok(())
}

pub(crate) async fn copy_solved_circuit_edges<'a>(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    table: &str,
    edges: impl IntoIterator<Item = &'a SolvedCircuitEdge>,
    mut is_intertie_for: impl FnMut(&SolvedCircuitEdge) -> bool,
) -> Result<()> {
    let mut tsv = TsvBuf::with_capacity(1024);
    for e in edges {
        tsv.raw(e.circuit_a)
            .raw(e.circuit_b)
            .raw(e.link_kind.as_str())
            .opt_raw(e.via_osm_type)
            .raw(e.via_osm_id)
            .bool_col(is_intertie_for(e))
            .end_row();
    }
    tsv.copy_into(
        conn,
        table,
        "circuit_a, circuit_b, link_kind, via_osm_type, via_osm_id, is_intertie",
    )
    .await
}

pub(crate) async fn copy_grid_memberships(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    table: &str,
    memberships: &[GridMembership],
) -> Result<()> {
    let mut tsv = TsvBuf::with_capacity(memberships.len() * 28);
    for m in memberships {
        tsv.raw(m.osm_type)
            .raw(m.osm_id)
            .str_col(&m.grid_id)
            .opt_text_array(m.grid_ids.as_deref())
            .end_row();
    }
    tsv.copy_into(conn, table, "osm_type, osm_id, grid_id, grid_ids")
        .await
}

pub(crate) async fn copy_and_materialize_split_lines(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    raw_table: &str,
    stage_table: &str,
    splits: &[LineSplitPart],
) -> Result<()> {
    if splits.is_empty() {
        return Ok(());
    }
    let mut tsv = TsvBuf::with_capacity(splits.len() * 56);
    for sp in splits {
        tsv.raw(sp.osm_id)
            .raw(sp.part_idx)
            .raw(sp.v_start)
            .raw(sp.v_end)
            .raw(sp.expected_npoints)
            .opt_str(sp.grid_id.as_deref())
            .opt_raw(sp.circuit_id)
            .end_row();
    }
    tsv.copy_into(
        conn,
        raw_table,
        "osm_id, part_idx, v_start, v_end, expected_npoints, grid_id, circuit_id",
    )
    .await?;

    let mat_sql = format!(
        "INSERT INTO {stage_table} (osm_id, part_idx, grid_id, circuit_ids, geom)
         SELECT
             r.osm_id,
             r.part_idx,
             r.grid_id,
             CASE WHEN r.circuit_id IS NOT NULL THEN ';' || r.circuit_id::text || ';' END,
             ST_MakeLine(ARRAY(
                 SELECT ST_PointN(l.geom, gs)
                 FROM generate_series(r.v_start, r.v_end) AS gs
             ))
         FROM {raw_table} r
         JOIN power_line l ON l.osm_id = r.osm_id
         WHERE ST_NPoints(l.geom) = r.expected_npoints
           AND r.v_start >= 1 AND r.v_end > r.v_start AND r.v_end <= ST_NPoints(l.geom);"
    );
    sqlx::raw_sql(AssertSqlSafe(mat_sql))
        .execute(&mut **conn)
        .await
        .context("materializing split line geometries")?;
    Ok(())
}

pub(crate) async fn copy_grid_stats(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    table: &str,
    stats: &[GridStatRow],
) -> Result<()> {
    let mut tsv = TsvBuf::with_capacity(stats.len() * 80);
    for s in stats {
        tsv.str_col(&s.grid_id)
            .opt_str(s.name.as_deref())
            .raw(s.way_count)
            .raw(format_args!("{:.1}", s.approx_km))
            .opt_raw(s.max_voltage)
            .opt_text_array(s.colliding_seeds.as_deref())
            .end_row();
    }
    tsv.copy_into(
        conn,
        table,
        "grid_id, name, way_count, approx_km, max_voltage, colliding_seeds",
    )
    .await
}

const DROP_FULL_STAGE_TABLES_SQL: &str = "\
    DROP TABLE IF EXISTS tmp_labeled_line_endpoints,
                         power_solved_circuit_stage, power_solved_circuit_member_stage,
                         power_solved_circuit_edge_stage, power_solved_substation_stage,
                         power_grid_membership_stage,
                         power_grid_line_split_raw, power_grid_line_split_stage,
                         power_grid_stats_stage, power_circuit_summary_stage;";

pub(crate) struct FullCommitCounts {
    pub staged_members: i64,
    pub staged_multi_grid_members: i64,
    pub staged_split_ways: i64,
    pub staged_split_parts: i64,
}

/// Stage all Stage 1 + Stage 2 tables, run secondary spatial child-feature
/// attachments (<40 kV stubs, plants, transition substations, points), build
/// `power_circuit_summary_stage`, and atomically diff-upsert into production tables.
pub(crate) async fn stage_and_commit_full_solve(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    solve_started_at: &str,
    lines: &[LineInput],
    circuit_out: &CircuitSolveOutput,
    stage2: &Stage2Output,
) -> Result<FullCommitCounts> {
    let total_start = Instant::now();
    let split_ddl =
        create_split_staging_tables_sql("power_grid_line_split_raw", "power_grid_line_split_stage");
    let stats_ddl = create_stats_staging_table_sql("power_grid_stats_stage");
    let create_sql = format!(
        "{DROP_FULL_STAGE_TABLES_SQL}
         CREATE TEMP TABLE power_solved_circuit_stage (LIKE power_solved_circuit INCLUDING DEFAULTS);
         ALTER TABLE power_solved_circuit_stage ADD PRIMARY KEY (circuit_id);
         CREATE TEMP TABLE power_solved_circuit_member_stage (LIKE power_solved_circuit_member);
         ALTER TABLE power_solved_circuit_member_stage ADD PRIMARY KEY (circuit_id, member_kind, osm_type, osm_id, part_idx);
         CREATE TEMP TABLE power_solved_circuit_edge_stage (LIKE power_solved_circuit_edge);
         ALTER TABLE power_solved_circuit_edge_stage ADD PRIMARY KEY (circuit_a, circuit_b, link_kind, via_osm_id);
         CREATE TEMP TABLE power_solved_substation_stage (LIKE power_solved_substation);
         ALTER TABLE power_solved_substation_stage ADD PRIMARY KEY (osm_type, osm_id);
         CREATE TEMP TABLE power_grid_membership_stage (
             osm_type char(1) NOT NULL, osm_id bigint NOT NULL,
             grid_id text NOT NULL, grid_ids text[],
             PRIMARY KEY (osm_type, osm_id)
         );
         {split_ddl}
         {stats_ddl}
         CREATE TEMP TABLE power_circuit_summary_stage (
             member_kind char(1) NOT NULL, osm_type char(1) NOT NULL, osm_id bigint NOT NULL,
             circuit_ids text NOT NULL, circuits text NOT NULL,
             content_hash uuid NOT NULL
         );"
    );
    sqlx::raw_sql(AssertSqlSafe(create_sql))
        .execute(&mut **conn)
        .await
        .context("creating temp staging tables")?;

    let t = Instant::now();
    copy_solved_circuits(
        conn,
        "power_solved_circuit_stage",
        &circuit_out.circuits,
        |c| {
            stage2
                .circuit_grid_ids
                .get(&c.circuit_id)
                .map(String::as_str)
        },
    )
    .await?;
    copy_solved_circuit_members(
        conn,
        "power_solved_circuit_member_stage",
        circuit_out
            .members
            .iter()
            .chain(stage2.split_members.iter()),
    )
    .await?;
    copy_solved_circuit_edges(
        conn,
        "power_solved_circuit_edge_stage",
        &circuit_out.edges,
        |e| {
            stage2
                .intertie_edges
                .contains(&(e.circuit_a, e.circuit_b, e.link_kind, e.via_osm_id))
        },
    )
    .await?;
    copy_solved_substations(
        conn,
        "power_solved_substation_stage",
        &circuit_out.substations,
    )
    .await?;
    let copy_stage1_ms = t.elapsed().as_millis();

    let t = Instant::now();
    enrich_stage1_coordinates(
        conn,
        "power_solved_circuit_stage",
        "power_solved_circuit_edge_stage",
        lines,
        &circuit_out.circuits,
        &circuit_out.edges,
    )
    .await?;
    let enrich_coords_ms = t.elapsed().as_millis();

    let t = Instant::now();
    copy_grid_memberships(conn, "power_grid_membership_stage", &stage2.memberships).await?;
    copy_and_materialize_split_lines(
        conn,
        "power_grid_line_split_raw",
        "power_grid_line_split_stage",
        &stage2.line_splits,
    )
    .await?;
    copy_grid_stats(conn, "power_grid_stats_stage", &stage2.stats).await?;
    let copy_stage2_ms = t.elapsed().as_millis();

    let s3 = run_stage3_feature_inheritance(conn).await?;
    let sum = build_full_circuit_summary_stage(conn).await?;

    let staged_members: i64 =
        sqlx::query_scalar("SELECT count(*) FROM power_grid_membership_stage")
            .fetch_one(&mut **conn)
            .await?;
    let staged_multi_grid_members: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM power_grid_membership_stage WHERE grid_ids IS NOT NULL",
    )
    .fetch_one(&mut **conn)
    .await?;
    let staged_split_parts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM power_grid_line_split_stage")
            .fetch_one(&mut **conn)
            .await?;
    let staged_split_ways: i64 =
        sqlx::query_scalar("SELECT count(DISTINCT osm_id) FROM power_grid_line_split_stage")
            .fetch_one(&mut **conn)
            .await?;

    let (commit_swap_ms, analyze_ms) =
        commit_full_stage_transaction(conn, solve_started_at).await?;

    info!(
        copy_stage1_ms,
        enrich_coords_ms,
        copy_stage2_ms,
        stage3_lowv_ms = s3.lowv_ms,
        stage3_endpoints_ms = s3.endpoints_ms,
        stage3_plants_ms = s3.plants_ms,
        stage3_trans_ms = s3.trans_ms,
        stage3_points_ms = s3.points_ms,
        edges_agg_ms = sum.edges_agg_ms,
        summary_build_ms = sum.summary_build_ms,
        split_json_ms = sum.split_json_ms,
        commit_swap_ms,
        analyze_ms,
        total_ms = total_start.elapsed().as_millis(),
        "Full solve persist phase breakdown"
    );

    Ok(FullCommitCounts {
        staged_members,
        staged_multi_grid_members,
        staged_split_ways,
        staged_split_parts,
    })
}

struct Stage3Timings {
    lowv_ms: u128,
    endpoints_ms: u128,
    plants_ms: u128,
    trans_ms: u128,
    points_ms: u128,
}

struct SummaryTimings {
    edges_agg_ms: u128,
    summary_build_ms: u128,
    split_json_ms: u128,
}

fn stage3_lowv_insert_sql(membership_table: &str, split_table: &str, cand_filter: &str) -> String {
    format!(
        "INSERT INTO {membership_table} (osm_type, osm_id, grid_id)
         SELECT 'W', l.osm_id, min(m.grid_id)
         FROM {membership_table} m
         JOIN power_polygon s
           ON s.osm_type = m.osm_type AND s.osm_id = m.osm_id
          AND s.kind = 'substation' AND NOT s.disused AND NOT s.construction
         JOIN power_line l
           ON {ACTIVE_LINE_PRED} AND NOT l.is_dc
          AND NOT l.normally_open AND NOT ({SWITCHABLE_PRED})
          AND (l.max_voltage IS NULL OR l.max_voltage < $1)
          {cand_filter}
          AND ST_DWithin(s.geom, l.geom, 15)
          AND (ST_DWithin(s.geom, ST_StartPoint(l.geom), 15) OR ST_DWithin(s.geom, ST_EndPoint(l.geom), 15))
         WHERE m.grid_ids IS NULL
           AND NOT EXISTS (SELECT 1 FROM {membership_table} ex WHERE ex.osm_type = 'W' AND ex.osm_id = l.osm_id)
           AND NOT EXISTS (SELECT 1 FROM {split_table} sp WHERE sp.osm_id = l.osm_id)
         GROUP BY l.osm_id
         HAVING count(DISTINCT m.grid_id) = 1
         ON CONFLICT (osm_type, osm_id) DO NOTHING"
    )
}

fn stage3_endpoints_select_sql(
    membership_table: &str,
    split_table: &str,
    line_scope_filter: &str,
    split_scope_filter: &str,
) -> String {
    format!(
        "WITH labeled_geoms AS (
             SELECT unnest(COALESCE(m.grid_ids, ARRAY[m.grid_id])) AS grid_id, l.geom
             FROM {membership_table} m
             JOIN power_line l ON m.osm_type = 'W' AND l.osm_id = m.osm_id
             WHERE {ACTIVE_LINE_PRED}
               AND NOT l.normally_open AND NOT ({SWITCHABLE_PRED})
               {line_scope_filter}
             UNION ALL
             SELECT sp.grid_id, sp.geom
             FROM {split_table} sp
             WHERE sp.grid_id IS NOT NULL
               {split_scope_filter}
         ),
         raw_pts AS (
             SELECT grid_id, ST_StartPoint(geom) AS pt FROM labeled_geoms
             UNION ALL
             SELECT grid_id, ST_EndPoint(geom) AS pt FROM labeled_geoms
         )
         SELECT DISTINCT ON (grid_id, ST_X(pt), ST_Y(pt)) grid_id, pt
         FROM raw_pts
         WHERE pt IS NOT NULL
         ORDER BY grid_id, ST_X(pt), ST_Y(pt)"
    )
}

fn stage3_plants_insert_sql(
    membership_table: &str,
    endpoints_table: &str,
    cand_filter: &str,
) -> String {
    format!(
        "INSERT INTO {membership_table} (osm_type, osm_id, grid_id, grid_ids)
         SELECT osm_type, osm_id, grids[1], CASE WHEN cardinality(grids) > 1 THEN grids END
         FROM (
             SELECT p.osm_type, p.osm_id, array_agg(DISTINCT e.grid_id ORDER BY e.grid_id) AS grids
             FROM {endpoints_table} e
             JOIN power_polygon p
               ON p.kind = 'plant' AND NOT p.disused AND NOT p.construction AND ST_DWithin(p.geom, e.pt, 50)
              {cand_filter}
             GROUP BY p.osm_type, p.osm_id
         ) q
         ON CONFLICT (osm_type, osm_id) DO NOTHING"
    )
}

fn stage3_transitions_insert_sql(
    membership_table: &str,
    endpoints_table: &str,
    cand_filter: &str,
) -> String {
    format!(
        "INSERT INTO {membership_table} (osm_type, osm_id, grid_id, grid_ids)
         SELECT osm_type, osm_id, grids[1], CASE WHEN cardinality(grids) > 1 THEN grids END
         FROM (
             SELECT p.osm_type, p.osm_id, array_agg(DISTINCT e.grid_id ORDER BY e.grid_id) AS grids
             FROM {endpoints_table} e
             JOIN power_polygon p
               ON p.kind = 'substation'
              AND power_substation_has_any(p.substation, ARRAY['transition'])
              AND NOT p.disused AND NOT p.construction AND ST_DWithin(p.geom, e.pt, 15)
              {cand_filter}
             GROUP BY p.osm_type, p.osm_id
         ) q
         ON CONFLICT (osm_type, osm_id) DO NOTHING"
    )
}

fn stage3_points_insert_sql(
    membership_table: &str,
    substation_table: &str,
    endpoints_table: &str,
    cand_filter: &str,
) -> String {
    format!(
        "INSERT INTO {membership_table} (osm_type, osm_id, grid_id, grid_ids)
         SELECT q.osm_type, q.osm_id, q.grids[1], CASE WHEN cardinality(q.grids) > 1 THEN q.grids END
         FROM (
             SELECT pt.osm_type, pt.osm_id, array_agg(DISTINCT e.grid_id ORDER BY e.grid_id) AS grids
             FROM {endpoints_table} e
             CROSS JOIN LATERAL (
                 SELECT p.osm_type, p.osm_id
                 FROM power_point p
                 WHERE p.kind IN ('substation', 'plant', 'generator')
                   AND NOT p.disused AND NOT p.construction
                   AND NOT power_substation_has_any(p.substation, ARRAY['converter', 'traction'])
                   AND ST_DWithin(p.geom, e.pt, 30)
                   {cand_filter}
                 OFFSET 0
             ) pt
             GROUP BY pt.osm_type, pt.osm_id
         ) q
         WHERE NOT EXISTS (
             SELECT 1 FROM {membership_table} ex
             WHERE ex.osm_type = q.osm_type AND ex.osm_id = q.osm_id
         )
           AND NOT EXISTS (
             SELECT 1 FROM {substation_table} ss
             WHERE ss.osm_type = q.osm_type AND ss.osm_id = q.osm_id
               AND (ss.role = 'converter' OR ss.note = 'frequency_conflict')
         )
         ON CONFLICT (osm_type, osm_id) DO NOTHING"
    )
}

/// Reconcile Stage 3 inherited memberships (`<40 kV` stubs, `plant` polygons,
/// `transition` substations, and `substation`/`plant`/`generator` label points)
/// within the spatial focus neighborhood inside an existing write transaction.
pub(crate) async fn reconcile_scoped_stage3(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    focus_ways_table: &str,
    focus_subs_table: &str,
    extra_dirty_table: Option<&str>,
) -> Result<()> {
    sqlx::raw_sql(
        "DROP TABLE IF EXISTS tmp_s3_focus_geoms, tmp_s3_cand_keys, tmp_s3_cand_geoms, tmp_s3_endpoints;
         CREATE TEMP TABLE tmp_s3_focus_geoms (
             geom geometry(Geometry, 3857) NOT NULL
         ) ON COMMIT DROP;",
    )
    .execute(&mut **tx)
    .await
    .context("creating scoped Stage 3 focus geometry table")?;

    let extra_geom_union = extra_dirty_table
        .map(|dt| format!("UNION ALL SELECT geom FROM {dt} WHERE geom IS NOT NULL"))
        .unwrap_or_default();
    let focus_sql = format!(
        "INSERT INTO tmp_s3_focus_geoms (geom)
         SELECT l.geom
         FROM {focus_ways_table} fw
         JOIN power_line l ON l.osm_id = fw.osm_id
         UNION ALL
         SELECT p.geom
         FROM {focus_subs_table} fs
         JOIN power_polygon p ON p.osm_type = fs.osm_type AND p.osm_id = fs.osm_id
         {extra_geom_union};
         CREATE INDEX ON tmp_s3_focus_geoms USING gist (geom);"
    );
    sqlx::raw_sql(AssertSqlSafe(focus_sql))
        .execute(&mut **tx)
        .await
        .context("populating scoped Stage 3 focus geometries")?;

    let extra_dirty_keys_union = extra_dirty_table
        .map(|dt| {
            format!(
                "UNION
                 SELECT osm_type, osm_id FROM {dt} WHERE table_kind IN ('L', 'P', 'G')"
            )
        })
        .unwrap_or_default();
    let cand_keys_sql = format!(
        "CREATE TEMP TABLE tmp_s3_cand_keys (
             osm_type char(1) NOT NULL,
             osm_id bigint NOT NULL,
             PRIMARY KEY (osm_type, osm_id)
         ) ON COMMIT DROP;
         INSERT INTO tmp_s3_cand_keys (osm_type, osm_id)
         SELECT 'W'::char(1), l.osm_id
         FROM tmp_s3_focus_geoms fg
         JOIN power_line l
           ON ST_DWithin(l.geom, fg.geom, 15)
          AND l.kind IN ('line', 'minor_line', 'cable', 'minor_cable')
          AND NOT l.is_dc
          AND (l.max_voltage IS NULL OR l.max_voltage < $1)
         UNION
         SELECT p.osm_type, p.osm_id
         FROM tmp_s3_focus_geoms fg
         JOIN power_polygon p
           ON (
               (p.kind = 'plant' AND ST_DWithin(p.geom, fg.geom, 50))
               OR (
                   p.kind = 'substation'
                   AND power_substation_has_any(p.substation, ARRAY['transition'])
                   AND ST_DWithin(p.geom, fg.geom, 15)
               )
           )
         UNION
         SELECT pt.osm_type, pt.osm_id
         FROM tmp_s3_focus_geoms fg
         JOIN power_point pt
           ON pt.kind IN ('substation', 'plant', 'generator')
          AND ST_DWithin(pt.geom, fg.geom, 30)
         {extra_dirty_keys_union}
         ON CONFLICT DO NOTHING;

         DELETE FROM tmp_s3_cand_keys k
         WHERE EXISTS (
             SELECT 1 FROM power_solved_circuit_member m
             WHERE m.member_kind IN ('L', 'S')
               AND m.osm_type = k.osm_type
               AND m.osm_id = k.osm_id
         );
         DELETE FROM tmp_s3_cand_keys k
         WHERE k.osm_type = 'W'
           AND EXISTS (SELECT 1 FROM power_grid_line_split sp WHERE sp.osm_id = k.osm_id);"
    );
    sqlx::query(AssertSqlSafe(cand_keys_sql))
        .bind(CORE_MIN_VOLTAGE)
        .execute(&mut **tx)
        .await
        .context("collecting scoped Stage 3 candidate features")?;

    let has_cands: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM tmp_s3_cand_keys)")
        .fetch_one(&mut **tx)
        .await
        .context("checking scoped Stage 3 candidate keys")?;
    if !has_cands {
        return Ok(());
    }

    sqlx::raw_sql(
        "DELETE FROM power_grid_membership m
         USING tmp_s3_cand_keys k
         WHERE m.osm_type = k.osm_type AND m.osm_id = k.osm_id;",
    )
    .execute(&mut **tx)
    .await
    .context("deleting stale scoped Stage 3 memberships")?;

    let cand_way_filter = "AND EXISTS (SELECT 1 FROM tmp_s3_cand_keys k WHERE k.osm_type = 'W' AND k.osm_id = l.osm_id)";
    let lowv_sql = stage3_lowv_insert_sql(
        "power_grid_membership",
        "power_grid_line_split",
        cand_way_filter,
    );
    sqlx::query(AssertSqlSafe(lowv_sql))
        .bind(CORE_MIN_VOLTAGE)
        .execute(&mut **tx)
        .await
        .context("reconciling scoped <40 kV stubs")?;

    let endpoints_select = stage3_endpoints_select_sql(
        "power_grid_membership",
        "power_grid_line_split",
        "AND EXISTS (SELECT 1 FROM tmp_s3_cand_geoms cg WHERE ST_DWithin(l.geom, cg.geom, 50))",
        "AND EXISTS (SELECT 1 FROM tmp_s3_cand_geoms cg WHERE ST_DWithin(sp.geom, cg.geom, 50))",
    );
    let endpoints_sql = format!(
        "CREATE TEMP TABLE tmp_s3_cand_geoms (
             geom geometry(Geometry, 3857) NOT NULL
         ) ON COMMIT DROP;
         INSERT INTO tmp_s3_cand_geoms (geom)
         SELECT l.geom
         FROM tmp_s3_cand_keys k
         JOIN power_line l ON k.osm_type = 'W' AND l.osm_id = k.osm_id
         UNION ALL
         SELECT p.geom
         FROM tmp_s3_cand_keys k
         JOIN power_polygon p ON p.osm_type = k.osm_type AND p.osm_id = k.osm_id
         UNION ALL
         SELECT pt.geom
         FROM tmp_s3_cand_keys k
         JOIN power_point pt ON pt.osm_type = k.osm_type AND pt.osm_id = k.osm_id;
         CREATE INDEX ON tmp_s3_cand_geoms USING gist (geom);

         CREATE TEMP TABLE tmp_s3_endpoints ON COMMIT DROP AS
         {endpoints_select};
         CREATE INDEX ON tmp_s3_endpoints USING gist (pt);
         ANALYZE tmp_s3_endpoints;"
    );
    sqlx::raw_sql(AssertSqlSafe(endpoints_sql))
        .execute(&mut **tx)
        .await
        .context("materializing scoped Stage 3 endpoints")?;

    let cand_poly_or_point_filter = "AND EXISTS (SELECT 1 FROM tmp_s3_cand_keys k WHERE k.osm_type = p.osm_type AND k.osm_id = p.osm_id)";
    let plants_sql = stage3_plants_insert_sql(
        "power_grid_membership",
        "tmp_s3_endpoints",
        cand_poly_or_point_filter,
    );
    let trans_sql = stage3_transitions_insert_sql(
        "power_grid_membership",
        "tmp_s3_endpoints",
        cand_poly_or_point_filter,
    );
    let points_sql = stage3_points_insert_sql(
        "power_grid_membership",
        "power_solved_substation",
        "tmp_s3_endpoints",
        cand_poly_or_point_filter,
    );
    let attach_sql = format!("{plants_sql};\n{trans_sql};\n{points_sql};");
    sqlx::raw_sql(AssertSqlSafe(attach_sql))
        .execute(&mut **tx)
        .await
        .context("attaching scoped Stage 3 polygons and points")?;

    Ok(())
}

async fn exec_tx_with_work_mem(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    sql: impl sqlx::SqlSafeStr,
    ctx: &str,
) -> Result<()> {
    let mut tx = conn.begin().await.with_context(|| format!("begin {ctx}"))?;
    sqlx::raw_sql("SET LOCAL work_mem = '256MB'")
        .execute(&mut *tx)
        .await
        .with_context(|| format!("setting work_mem for {ctx}"))?;
    sqlx::raw_sql(sql)
        .execute(&mut *tx)
        .await
        .with_context(|| ctx.to_owned())?;
    tx.commit().await.with_context(|| format!("commit {ctx}"))?;
    Ok(())
}

/// Stage 3: Feature Inheritance (UX convenience for the Grid Filter).
async fn run_stage3_feature_inheritance(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
) -> Result<Stage3Timings> {
    sqlx::raw_sql(
        "ANALYZE power_solved_circuit_stage;
         ANALYZE power_solved_circuit_member_stage;
         ANALYZE power_grid_membership_stage;
         ANALYZE power_grid_line_split_stage;
         ANALYZE power_grid_stats_stage;",
    )
    .execute(&mut **conn)
    .await
    .context("analyzing grid staging tables")?;

    let t = Instant::now();
    let lowv_sql = stage3_lowv_insert_sql(
        "power_grid_membership_stage",
        "power_grid_line_split_stage",
        "",
    );
    sqlx::query(AssertSqlSafe(lowv_sql))
        .bind(CORE_MIN_VOLTAGE)
        .execute(&mut **conn)
        .await
        .context("attaching secondary <40 kV lines to grids")?;
    let lowv_ms = t.elapsed().as_millis();

    let t = Instant::now();
    let endpoints_select = stage3_endpoints_select_sql(
        "power_grid_membership_stage",
        "power_grid_line_split_stage",
        "",
        "",
    );
    let endpoints_sql = format!(
        "DROP TABLE IF EXISTS tmp_labeled_line_endpoints;
         CREATE TEMP TABLE tmp_labeled_line_endpoints AS
         {endpoints_select};"
    );
    exec_tx_with_work_mem(
        conn,
        AssertSqlSafe(endpoints_sql),
        "materializing tmp_labeled_line_endpoints",
    )
    .await?;
    sqlx::raw_sql(
        "CREATE INDEX ON tmp_labeled_line_endpoints USING gist (pt);
         ANALYZE tmp_labeled_line_endpoints;",
    )
    .execute(&mut **conn)
    .await
    .context("indexing tmp_labeled_line_endpoints")?;
    let endpoints_ms = t.elapsed().as_millis();

    let t = Instant::now();
    let plants_sql = stage3_plants_insert_sql(
        "power_grid_membership_stage",
        "tmp_labeled_line_endpoints",
        "",
    );
    sqlx::raw_sql(AssertSqlSafe(plants_sql))
        .execute(&mut **conn)
        .await
        .context("attaching secondary plant polygons")?;
    let plants_ms = t.elapsed().as_millis();

    let t = Instant::now();
    let trans_sql = stage3_transitions_insert_sql(
        "power_grid_membership_stage",
        "tmp_labeled_line_endpoints",
        "",
    );
    sqlx::raw_sql(AssertSqlSafe(trans_sql))
        .execute(&mut **conn)
        .await
        .context("attaching secondary transition substations")?;
    let trans_ms = t.elapsed().as_millis();

    let t = Instant::now();
    let points_sql = stage3_points_insert_sql(
        "power_grid_membership_stage",
        "power_solved_substation_stage",
        "tmp_labeled_line_endpoints",
        "",
    );
    exec_tx_with_work_mem(
        conn,
        AssertSqlSafe(points_sql),
        "attaching secondary point features",
    )
    .await?;
    let points_ms = t.elapsed().as_millis();

    Ok(Stage3Timings {
        lowv_ms,
        endpoints_ms,
        plants_ms,
        trans_ms,
        points_ms,
    })
}

/// Shared SQL builder for `power_circuit_summary` rows (including both solved
/// Stage 1 circuits and inactive `disused`/`construction` mapped circuits) used
/// identically by full solves, Stage 1 delta passes, and fast Stage 2 passes.
pub(crate) fn circuit_summary_insert_sql(
    target_table: &str,
    circuit_table: &str,
    member_table: &str,
    edges_table: &str,
    scope_keys_table: Option<&str>,
    on_conflict_upsert: bool,
) -> String {
    let (solved_links_sql, inactive_scope_pushdown, inactive_links_filter) = match scope_keys_table {
        Some(tk) => (
            format!(
                "SELECT m.member_kind, m.osm_type, m.osm_id, m.circuit_id
                 FROM {tk} tk
                 JOIN {member_table} m
                   ON m.member_kind = tk.member_kind AND m.osm_type = tk.osm_type
                  AND m.osm_id = tk.osm_id AND m.part_idx = -1"
            ),
            format!(
                "AND (
                     c.way_ids && ARRAY(SELECT osm_id FROM {tk} WHERE member_kind = 'L' AND osm_type = 'W')
                     OR (
                         c.members @> '[{{\"type\": \"r\"}}]'::jsonb
                         AND EXISTS (
                             SELECT 1
                             FROM jsonb_array_elements(c.members) AS m_rel
                             JOIN power_circuit child ON child.osm_id = (m_rel->>'id')::bigint
                             WHERE m_rel->>'type' = 'r'
                               AND COALESCE(lower(trim(m_rel->>'role')), '') NOT IN ({NON_LINE_CIRCUIT_MEMBER_ROLES})
                               AND child.way_ids && ARRAY(SELECT osm_id FROM {tk} WHERE member_kind = 'L' AND osm_type = 'W')
                         )
                     )
                     OR EXISTS (
                         SELECT 1
                         FROM jsonb_array_elements(COALESCE(c.members, '[]'::jsonb)) AS m2
                         JOIN {tk} tk2
                           ON tk2.member_kind = 'S'
                          AND tk2.osm_type = (CASE m2->>'type' WHEN 'w' THEN 'W' ELSE 'R' END)::char(1)
                          AND tk2.osm_id = (m2->>'id')::bigint
                         WHERE m2->>'type' IN ('w', 'r')
                           AND COALESCE(lower(trim(m2->>'role')), '') IN ('substation', 'sub_station', 'endpoint')
                     )
                 )"
            ),
            format!(
                "JOIN {tk} tk
                   ON tk.member_kind = il.member_kind AND tk.osm_type = il.osm_type
                  AND tk.osm_id = il.osm_id"
            ),
        ),
        None => (
            format!(
                "SELECT member_kind, osm_type, osm_id, circuit_id
                 FROM {member_table} WHERE part_idx = -1"
            ),
            String::new(),
            String::new(),
        ),
    };
    let solved_info_filter = match scope_keys_table {
        Some(_) => "WHERE sc.circuit_id IN (SELECT DISTINCT circuit_id FROM solved_links)",
        None => "",
    };
    let inactive_agg_filter = match scope_keys_table {
        Some(_) => "WHERE iw.circuit_id IN (SELECT DISTINCT circuit_id FROM inactive_links)",
        None => "",
    };
    let conflict_clause = if on_conflict_upsert {
        "ON CONFLICT (member_kind, osm_type, osm_id) DO UPDATE
         SET circuit_ids = EXCLUDED.circuit_ids,
             circuits = EXCLUDED.circuits,
             content_hash = EXCLUDED.content_hash
         WHERE power_circuit_summary.content_hash IS DISTINCT FROM EXCLUDED.content_hash"
    } else {
        ""
    };
    let solved_jsonb_expr = solved_circuit_jsonb_expr();
    let inactive_expanded_ways_sql = expanded_circuit_ways_sql(
        &format!(
            "WHERE (c.disused OR c.construction)
               AND NOT EXISTS (SELECT 1 FROM {circuit_table} sc WHERE sc.circuit_id = c.osm_id)
               {inactive_scope_pushdown}"
        ),
        NON_LINE_CIRCUIT_MEMBER_ROLES,
    );

    format!(
        "WITH solved_links AS MATERIALIZED (
             {solved_links_sql}
         ),
         solved_info AS MATERIALIZED (
             SELECT sc.circuit_id, sc.max_voltage, pc.name, ({solved_jsonb_expr})::text AS info_text
             FROM {circuit_table} sc
             LEFT JOIN power_circuit pc ON NOT sc.is_synthetic AND pc.osm_id = sc.circuit_id
             LEFT JOIN {edges_table} ce ON ce.circuit_id = sc.circuit_id
             {solved_info_filter}
         ),
         inactive_ways AS MATERIALIZED (
             SELECT circuit_id, way_id
             FROM ({inactive_expanded_ways_sql}) ew
         ),
         inactive_sub_links AS (
             SELECT
                 'S'::char(1) AS member_kind,
                 (CASE m->>'type' WHEN 'w' THEN 'W' ELSE 'R' END)::char(1) AS osm_type,
                 (m->>'id')::bigint AS osm_id,
                 c.osm_id AS circuit_id
             FROM power_circuit c
             CROSS JOIN LATERAL jsonb_array_elements(COALESCE(c.members, '[]'::jsonb)) AS m
             WHERE (c.disused OR c.construction)
               AND NOT EXISTS (SELECT 1 FROM {circuit_table} sc WHERE sc.circuit_id = c.osm_id)
               {inactive_scope_pushdown}
               AND m->>'type' IN ('w', 'r')
               AND COALESCE(lower(trim(m->>'role')), '') IN ('substation', 'sub_station', 'endpoint')
         ),
         inactive_links_raw AS (
             SELECT 'L'::char(1) AS member_kind, 'W'::char(1) AS osm_type, way_id AS osm_id, circuit_id
             FROM inactive_ways
             UNION
             SELECT member_kind, osm_type, osm_id, circuit_id
             FROM inactive_sub_links
         ),
         inactive_links AS MATERIALIZED (
             SELECT il.member_kind, il.osm_type, il.osm_id, il.circuit_id
             FROM inactive_links_raw il
             {inactive_links_filter}
         ),
         inactive_line_agg AS (
             SELECT
                 iw.circuit_id,
                 ST_Extent(l.geom)::geometry AS env,
                 round((sum(ST_Length(ST_Transform(l.geom, 4326)::geography)) / 1000.0)::numeric, 1)::double precision AS length_km
             FROM inactive_ways iw
             JOIN power_line l ON l.osm_id = iw.way_id
             {inactive_agg_filter}
             GROUP BY iw.circuit_id
         ),
         inactive_info AS MATERIALIZED (
             SELECT
                 c.osm_id AS circuit_id,
                 c.max_voltage,
                 c.name,
                 jsonb_strip_nulls(jsonb_build_object(
                     'id', c.osm_id, 'k', 'mapped_circuit',
                     'name', c.name, 'ref', c.ref, 'refs', c.refs,
                     'vs', CASE
                         WHEN cardinality(c.voltages) > 1 THEN to_jsonb(c.voltages)
                     END,
                     'mv', c.max_voltage, 'freq', c.frequency,
                     'dc', NULLIF(c.is_dc, false), 'cables', c.cables,
                     'op', c.operator, 'op_wd', c.operator_wikidata, 'start', c.start_date,
                     'nb', NULLIF(c.normally_open, false),
                     'const', NULLIF(c.construction, false),
                     'disused', NULLIF(c.disused, false),
                     'km', NULLIF(COALESCE(la.length_km, 0.0), 0.0),
                     'wd', c.wikidata, 'wp', c.wikipedia, 'web', c.website,
                     'bbox', CASE
                         WHEN la.env IS NOT NULL THEN jsonb_build_array(
                             round(ST_XMin(ST_Transform(ST_SetSRID(la.env, 3857), 4326))::numeric, 5),
                             round(ST_YMin(ST_Transform(ST_SetSRID(la.env, 3857), 4326))::numeric, 5),
                             round(ST_XMax(ST_Transform(ST_SetSRID(la.env, 3857), 4326))::numeric, 5),
                             round(ST_YMax(ST_Transform(ST_SetSRID(la.env, 3857), 4326))::numeric, 5)
                         )
                     END
                 ))::text AS info_text
             FROM power_circuit c
             JOIN inactive_line_agg la ON la.circuit_id = c.osm_id
         ),
         all_info AS (
             SELECT circuit_id, max_voltage, name, info_text FROM solved_info
             UNION ALL
             SELECT circuit_id, max_voltage, name, info_text FROM inactive_info
         ),
         whole_links AS (
             SELECT member_kind, osm_type, osm_id, circuit_id FROM solved_links
             UNION
             SELECT member_kind, osm_type, osm_id, circuit_id FROM inactive_links
         ),
         aggregated AS (
             SELECT
                 wl.member_kind,
                 wl.osm_type,
                 wl.osm_id,
                 ';' || string_agg(ai.circuit_id::text, ';' ORDER BY ai.circuit_id) || ';' AS circuit_ids,
                 '[' || string_agg(
                     CASE
                         WHEN wpc.osm_id IS NOT NULL
                          AND NOT EXISTS (
                              SELECT 1
                              FROM jsonb_array_elements(COALESCE(wpc.members, '[]'::jsonb)) AS rm
                              WHERE rm->>'type' = lower(btrim(wl.osm_type::text))
                                AND (rm->>'id')::bigint = wl.osm_id
                                AND COALESCE(lower(trim(rm->>'role')), '') NOT IN ('historic', 'disused', 'abandoned', 'proposed', 'construction')
                          )
                         THEN left(ai.info_text, length(ai.info_text) - 1) || ',\"ur\":true}}'
                         ELSE ai.info_text
                     END,
                     ','
                     ORDER BY ai.max_voltage DESC NULLS LAST, (ai.circuit_id < 0) ASC, ai.name NULLS LAST, ai.circuit_id
                 ) || ']' AS circuits
             FROM whole_links wl
             JOIN all_info ai ON ai.circuit_id = wl.circuit_id
             LEFT JOIN power_circuit wpc
               ON wl.member_kind = 'S' AND wl.circuit_id > 0 AND wpc.osm_id = wl.circuit_id
             GROUP BY wl.member_kind, wl.osm_type, wl.osm_id
         )
         INSERT INTO {target_table} (member_kind, osm_type, osm_id, circuit_ids, circuits, content_hash)
         SELECT
             member_kind,
             osm_type,
             osm_id,
             circuit_ids,
             circuits,
             md5(circuit_ids || E'\\x1f' || circuits)::uuid
         FROM aggregated
         {conflict_clause}"
    )
}

async fn build_full_circuit_summary_stage(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
) -> Result<SummaryTimings> {
    let edges_ddl = create_edges_agg_table_sql("tmp_circuit_edges_stage", false);
    let edges_select = circuit_edges_agg_select_sql(
        "power_solved_circuit_stage",
        "power_solved_circuit_edge_stage",
        None,
    );
    let summary_insert = circuit_summary_insert_sql(
        "power_circuit_summary_stage",
        "power_solved_circuit_stage",
        "power_solved_circuit_member_stage",
        "tmp_circuit_edges_stage",
        None,
        false,
    );
    let solved_jsonb_expr = solved_circuit_jsonb_expr();

    let t = Instant::now();
    let edges_sql = format!(
        "DROP TABLE IF EXISTS tmp_circuit_edges_stage;
         {edges_ddl}
         INSERT INTO tmp_circuit_edges_stage (circuit_id, edge_count, edges)
         {edges_select};"
    );
    exec_tx_with_work_mem(
        conn,
        AssertSqlSafe(edges_sql),
        "aggregating circuit neighbor edges for summary",
    )
    .await?;
    let edges_agg_ms = t.elapsed().as_millis();

    let t = Instant::now();
    exec_tx_with_work_mem(
        conn,
        AssertSqlSafe(summary_insert),
        "building power_circuit_summary_stage",
    )
    .await?;
    let summary_build_ms = t.elapsed().as_millis();

    let t = Instant::now();
    let split_sql = format!(
        "UPDATE power_grid_line_split_stage sp
         SET circuits = sub.circuits
         FROM (
             SELECT m.osm_id, m.part_idx,
                    jsonb_agg({solved_jsonb_expr} ORDER BY sc.circuit_id)::text AS circuits
             FROM power_solved_circuit_member_stage m
             JOIN power_solved_circuit_stage sc ON sc.circuit_id = m.circuit_id
             LEFT JOIN power_circuit pc ON NOT sc.is_synthetic AND pc.osm_id = sc.circuit_id
             LEFT JOIN tmp_circuit_edges_stage ce ON ce.circuit_id = sc.circuit_id
             WHERE m.member_kind = 'L' AND m.part_idx >= 0
             GROUP BY m.osm_id, m.part_idx
         ) sub
         WHERE sp.osm_id = sub.osm_id AND sp.part_idx = sub.part_idx;
         DROP TABLE IF EXISTS tmp_circuit_edges_stage;"
    );
    sqlx::raw_sql(AssertSqlSafe(split_sql))
        .execute(&mut **conn)
        .await
        .context("populating split-part circuit metadata")?;
    let split_json_ms = t.elapsed().as_millis();

    Ok(SummaryTimings {
        edges_agg_ms,
        summary_build_ms,
        split_json_ms,
    })
}

async fn commit_full_stage_transaction(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    solve_started_at: &str,
) -> Result<(u128, u128)> {
    let swap_start = Instant::now();
    let has_dirty_table: bool =
        sqlx::query_scalar("SELECT to_regclass('public.power_grid_dirty') IS NOT NULL")
            .fetch_one(&mut **conn)
            .await
            .unwrap_or(false);

    sqlx::raw_sql(
        "ANALYZE power_solved_circuit_edge_stage;
         ANALYZE power_solved_substation_stage;
         ANALYZE power_grid_membership_stage;
         ANALYZE power_grid_line_split_stage;
         ANALYZE power_circuit_summary_stage;",
    )
    .execute(&mut **conn)
    .await
    .context("analyzing full staging tables before commit")?;

    let merge_circuits = merge_solved_circuit_sql("power_solved_circuit_stage");
    let upsert_stats = diff_upsert_grid_stats_sql("power_grid_stats_stage");

    let swap_sql = format!(
        "{merge_circuits};

         MERGE INTO power_solved_circuit_member m
         USING power_solved_circuit_member_stage s
         ON m.circuit_id = s.circuit_id
            AND m.member_kind = s.member_kind
            AND m.osm_type = s.osm_type
            AND m.osm_id = s.osm_id
            AND m.part_idx = s.part_idx
         WHEN NOT MATCHED BY TARGET THEN INSERT (circuit_id, member_kind, osm_type, osm_id, part_idx)
             VALUES (s.circuit_id, s.member_kind, s.osm_type, s.osm_id, s.part_idx)
         WHEN NOT MATCHED BY SOURCE THEN DELETE;

         MERGE INTO power_solved_circuit_edge e
         USING power_solved_circuit_edge_stage s
         ON e.circuit_a = s.circuit_a
            AND e.circuit_b = s.circuit_b
            AND e.link_kind = s.link_kind
            AND e.via_osm_id = s.via_osm_id
         WHEN MATCHED AND (
             e.via_osm_type, e.via_lon, e.via_lat, e.is_intertie
         ) IS DISTINCT FROM (
             s.via_osm_type, s.via_lon, s.via_lat, s.is_intertie
         ) THEN UPDATE SET
             via_osm_type = s.via_osm_type,
             via_lon = s.via_lon,
             via_lat = s.via_lat,
             is_intertie = s.is_intertie
         WHEN NOT MATCHED BY TARGET THEN INSERT (
             circuit_a, circuit_b, link_kind, via_osm_type, via_osm_id, via_lon, via_lat, is_intertie
         ) VALUES (
             s.circuit_a, s.circuit_b, s.link_kind, s.via_osm_type, s.via_osm_id, s.via_lon, s.via_lat, s.is_intertie
         )
         WHEN NOT MATCHED BY SOURCE THEN DELETE;

         MERGE INTO power_solved_substation st
         USING power_solved_substation_stage s
         ON st.osm_type = s.osm_type AND st.osm_id = s.osm_id
         WHEN MATCHED AND (st.role, st.detail, st.note) IS DISTINCT FROM (s.role, s.detail, s.note)
             THEN UPDATE SET role = s.role, detail = s.detail, note = s.note
         WHEN NOT MATCHED BY TARGET THEN INSERT (osm_type, osm_id, role, detail, note)
             VALUES (s.osm_type, s.osm_id, s.role, s.detail, s.note)
         WHEN NOT MATCHED BY SOURCE THEN DELETE;

         MERGE INTO power_grid_membership m
         USING power_grid_membership_stage s
         ON m.osm_type = s.osm_type AND m.osm_id = s.osm_id
         WHEN MATCHED AND (m.grid_id IS DISTINCT FROM s.grid_id OR m.grid_ids IS DISTINCT FROM s.grid_ids)
             THEN UPDATE SET grid_id = s.grid_id, grid_ids = s.grid_ids
         WHEN NOT MATCHED BY TARGET THEN INSERT (osm_type, osm_id, grid_id, grid_ids)
             VALUES (s.osm_type, s.osm_id, s.grid_id, s.grid_ids)
         WHEN NOT MATCHED BY SOURCE THEN DELETE;

         MERGE INTO power_grid_line_split sp
         USING power_grid_line_split_stage s
         ON sp.osm_id = s.osm_id AND sp.part_idx = s.part_idx
         WHEN MATCHED AND (
             (sp.grid_id, sp.circuit_ids, sp.circuits)
                 IS DISTINCT FROM (s.grid_id, s.circuit_ids, s.circuits)
             OR NOT ST_OrderingEquals(sp.geom, s.geom)
         ) THEN UPDATE SET
             grid_id = s.grid_id,
             circuit_ids = s.circuit_ids, circuits = s.circuits,
             geom = s.geom
         WHEN NOT MATCHED BY TARGET THEN INSERT (osm_id, part_idx, grid_id, circuit_ids, circuits, geom)
             VALUES (s.osm_id, s.part_idx, s.grid_id, s.circuit_ids, s.circuits, s.geom)
         WHEN NOT MATCHED BY SOURCE THEN DELETE;

         {upsert_stats};

         MERGE INTO power_circuit_summary cs
         USING power_circuit_summary_stage s
         ON cs.member_kind = s.member_kind AND cs.osm_type = s.osm_type AND cs.osm_id = s.osm_id
         WHEN MATCHED AND cs.content_hash IS DISTINCT FROM s.content_hash
             THEN UPDATE SET
                 circuit_ids = s.circuit_ids,
                 circuits = s.circuits,
                 content_hash = s.content_hash
         WHEN NOT MATCHED BY TARGET THEN INSERT (member_kind, osm_type, osm_id, circuit_ids, circuits, content_hash)
             VALUES (s.member_kind, s.osm_type, s.osm_id, s.circuit_ids, s.circuits, s.content_hash)
         WHEN NOT MATCHED BY SOURCE THEN DELETE;"
    );

    {
        let mut tx = conn
            .begin()
            .await
            .context("begin full grid solve transaction")?;
        sqlx::raw_sql("SET LOCAL work_mem = '256MB'")
            .execute(&mut *tx)
            .await
            .context("setting work_mem for full grid solve swap")?;
        sqlx::raw_sql(AssertSqlSafe(swap_sql))
            .execute(&mut *tx)
            .await
            .context("swapping solved circuits, grid membership, and stats")?;

        if has_dirty_table {
            sqlx::query("DELETE FROM power_grid_dirty WHERE dirty_at <= $1::timestamptz")
                .bind(solve_started_at)
                .execute(&mut *tx)
                .await
                .context("draining processed power_grid_dirty rows")?;
        }

        tx.commit()
            .await
            .context("committing full grid solve transaction")?;
    }
    let commit_swap_ms = swap_start.elapsed().as_millis();

    let analyze_start = Instant::now();
    let cleanup_sql = format!(
        "{DROP_FULL_STAGE_TABLES_SQL}
         ANALYZE power_solved_circuit;
         ANALYZE power_solved_circuit_member;
         ANALYZE power_solved_circuit_edge;
         ANALYZE power_solved_substation;
         ANALYZE power_grid_membership;
         ANALYZE power_grid_line_split;
         ANALYZE power_grid_stats;
         ANALYZE power_circuit_summary;"
    );
    sqlx::raw_sql(AssertSqlSafe(cleanup_sql))
        .execute(&mut **conn)
        .await
        .context("cleaning up temp tables and analyzing grid tables")?;
    let analyze_ms = analyze_start.elapsed().as_millis();

    Ok((commit_swap_ms, analyze_ms))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn copy_escape_text_array_escapes_quotes_and_backslashes() {
        assert_eq!(
            copy_escape_text_array(&["Eastern".to_owned(), "WECC".to_owned()]),
            "{\"Eastern\",\"WECC\"}"
        );
        assert_eq!(
            copy_escape_text_array(&["A\"B".to_owned(), "C\\D".to_owned()]),
            "{\"A\\\\\"B\",\"C\\\\\\\\D\"}"
        );
    }

    #[test]
    fn summary_json_emits_notes_and_omits_dropped_fields() {
        let solved = solved_circuit_jsonb_expr();
        assert!(solved.contains("'notes'"));
        assert!(solved.contains("'vs'"));
        assert!(!solved.contains("'anoms'"));
        assert!(!solved.contains("'splits'"));
        assert!(!solved.contains("'mr'"));
        assert!(!solved.contains("'syn'"));
        assert!(!solved.contains("'anom',"));
        assert_eq!(
            format_notes_json(&[CircuitNote {
                kind: CircuitNoteKind::BoundarySplit,
                node_id: 3,
                way_id: 101
            }]),
            Some(r#"[{"k":"boundary_split","nid":3,"w":101}]"#.to_owned())
        );

        let summary = circuit_summary_insert_sql(
            "power_circuit_summary",
            "power_solved_circuit",
            "power_solved_circuit_member",
            "tmp_edges",
            None,
            false,
        );
        assert!(summary.contains("'nb', NULLIF(c.normally_open, false)"));
        assert!(!summary.contains("'open', NULLIF(c.normally_open, false)"));
        assert!(summary.contains(r#","ur":true}"#));
        assert!(summary.contains("JOIN power_circuit child ON child.osm_id = dm.mid"));

        let edges_sql =
            circuit_edges_agg_select_sql("power_solved_circuit", "power_solved_circuit_edge", None);
        assert!(edges_sql.contains("'ur', CASE"));

        let scoped_summary = circuit_summary_insert_sql(
            "power_circuit_summary",
            "power_solved_circuit",
            "power_solved_circuit_member",
            "tmp_edges",
            Some("tmp_scope_keys"),
            true,
        );
        assert!(scoped_summary.contains("c.members @> '[{\"type\": \"r\"}]'::jsonb"));
        assert!(scoped_summary.contains("tmp_scope_keys"));
    }
}
