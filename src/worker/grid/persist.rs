use std::collections::HashSet;
use std::fmt::Write as _;

use anyhow::{Context, Result};
use sqlx::{AssertSqlSafe, Row};

use super::circuits::{CircuitSolveOutput, SolvedCircuit, SolvedCircuitEdge, SolvedCircuitMember};
use super::fetch::CircuitGraphData;
use super::seeds::CORE_MIN_VOLTAGE;
use super::solve::{
    GridMembership, GridStatRow, HvdcLine, LineSplitPart, PersistedSeamRow, Stage2Output,
    resolve_intra_grid_hvdc,
};

/// Maximum number of connected neighbor edges projected per circuit into
/// `power_circuit_summary.circuits` / `power_grid_line_split.circuits` MVT JSON.
pub(crate) const MAX_SUMMARY_EDGES: usize = 25;

/// Maximum number of internal anomalies serialized into `power_solved_circuit.anomalies`.
pub(crate) const MAX_PERSISTED_ANOMALIES: usize = 15;

/// Single source of truth for building the compact circuit JSONB object stored
/// in `power_circuit_summary.circuits` (referencing aliases `sc`, `pc`, and `ce`).
pub(crate) const SOLVED_CIRCUIT_JSONB_EXPR: &str = "jsonb_strip_nulls(jsonb_build_object(
    'id', sc.circuit_id,
    'k', sc.kind,
    'syn', NULLIF(sc.is_synthetic, false),
    'g', sc.grid_id,
    'mr', sc.mode_reason,
    'bi', sc.bus_index,
    'bc', sc.bus_count,
    'or', sc.open_reason,
    'onid', sc.open_via_node_id,
    'anom', NULLIF(sc.anomaly_count, 0),
    'anoms', sc.anomalies,
    'ec', CASE WHEN ce.edge_count > 25 THEN ce.edge_count END,
    'edges', ce.edges,
    'name', pc.name,
    'ref', pc.ref,
    'refs', pc.refs,
    'v', COALESCE(pc.voltage_pretty, sc.voltage_pretty),
    'mv', COALESCE(pc.max_voltage, sc.max_voltage),
    'freq', COALESCE(pc.frequency, sc.frequency),
    'dc', NULLIF(sc.is_dc, false),
    'cables', pc.cables,
    'op', pc.operator,
    'op_wd', pc.operator_wikidata,
    'start', pc.start_date,
    'open', NULLIF(sc.normally_open, false),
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
))";

/// Single source of truth for building the compact per-part circuit JSONB object
/// stored in `power_grid_line_split.circuits` (referencing aliases `sc` and `ce`).
pub(crate) const SPLIT_CIRCUIT_JSONB_EXPR: &str = "jsonb_strip_nulls(jsonb_build_object(
    'id', sc.circuit_id,
    'k', sc.kind,
    'syn', NULLIF(sc.is_synthetic, false),
    'g', sc.grid_id,
    'mr', sc.mode_reason,
    'bi', sc.bus_index,
    'bc', sc.bus_count,
    'ec', CASE WHEN ce.edge_count > 25 THEN ce.edge_count END,
    'edges', ce.edges,
    'v', sc.voltage_pretty,
    'mv', sc.max_voltage,
    'km', NULLIF(sc.length_km, 0.0),
    'subs', CASE
        WHEN sc.substation_names IS NOT NULL AND cardinality(sc.substation_names) > 0
        THEN to_jsonb(sc.substation_names)
    END,
    'bbox', CASE
        WHEN sc.bbox IS NOT NULL AND cardinality(sc.bbox) = 4
        THEN jsonb_build_array(
            round(sc.bbox[1]::numeric, 5), round(sc.bbox[2]::numeric, 5),
            round(sc.bbox[3]::numeric, 5), round(sc.bbox[4]::numeric, 5)
        )
    END
))";

/// Build a `SELECT (circuit_id, edge_count, edges)` query aggregating up to
/// `MAX_SUMMARY_EDGES` connected neighbors per circuit (prioritizing suspicious
/// link kinds, then higher-voltage neighbors). When `scope_table` is provided
/// (with column `circuit_id`), restricts aggregation to circuits in that table.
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
                    e.link_kind, e.via_osm_type, e.via_osm_id
             FROM {edge_table} e
             {filter_a}
             UNION ALL
             SELECT e.circuit_b AS circuit_id, e.circuit_a AS peer_id,
                    e.link_kind, e.via_osm_type, e.via_osm_id
             FROM {edge_table} e
             {filter_b}
         ),
         circuit_edges_ranked AS (
             SELECT
                 d.circuit_id,
                 count(*) OVER (PARTITION BY d.circuit_id)::integer AS edge_count,
                 row_number() OVER (
                     PARTITION BY d.circuit_id
                     ORDER BY
                         (d.link_kind IN ('unmarked_crossing', 'voltage_mismatch')) DESC,
                         COALESCE(npc.max_voltage, nsc.max_voltage) DESC NULLS LAST,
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
                             WHEN nsc.substation_names IS NOT NULL AND cardinality(nsc.substation_names) > 0
                             THEN array_to_string(nsc.substation_names, ' ↔ ')
                         END
                     ),
                     'v', COALESCE(npc.voltage_pretty, nsc.voltage_pretty),
                     'mv', COALESCE(npc.max_voltage, nsc.max_voltage),
                     'g', nsc.grid_id,
                     'bi', CASE WHEN nsc.bus_count > 1 THEN nsc.bus_index END,
                     'bc', CASE WHEN nsc.bus_count > 1 THEN nsc.bus_count END,
                     'st', NULLIF(btrim(nsc.substation_osm_type::text), ''),
                     'sid', nsc.substation_osm_id,
                     'lk', d.link_kind,
                     'vt', NULLIF(btrim(d.via_osm_type::text), ''),
                     'vid', NULLIF(d.via_osm_id, 0),
                     'bbox', CASE
                         WHEN nsc.bbox IS NOT NULL AND cardinality(nsc.bbox) = 4
                         THEN jsonb_build_array(
                             round(nsc.bbox[1]::numeric, 5), round(nsc.bbox[2]::numeric, 5),
                             round(nsc.bbox[3]::numeric, 5), round(nsc.bbox[4]::numeric, 5)
                         )
                     END
                 )) AS edge_obj
             FROM circuit_edges_dir d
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

pub(crate) fn copy_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\t' => out.push_str("\\t"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out
}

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

fn format_anomalies_json(anomalies: &[super::types::CircuitAnomaly]) -> Option<String> {
    if anomalies.is_empty() {
        return None;
    }
    let mut seen: HashSet<i64> = HashSet::new();
    let mut out = String::from("[");
    let mut count = 0usize;
    for a in anomalies {
        if a.node_id <= 0 || !seen.insert(a.node_id) {
            continue;
        }
        if count > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{{\"nid\":{},\"k\":\"{}\"}}",
            a.node_id,
            a.kind.as_str()
        );
        count += 1;
        if count >= MAX_PERSISTED_ANOMALIES {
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
        let anoms_json = format_anomalies_json(&c.anomalies);
        tsv.raw(c.circuit_id)
            .raw(c.kind.as_str())
            .bool_col(c.kind.is_synthetic())
            .opt_raw(c.mode_reason.map(|mr| mr.as_str()))
            .bool_col(c.normally_open)
            .opt_raw(c.open_reason.map(|or| or.as_str()))
            .opt_raw(c.open_via_node_id)
            .opt_str(grid_id_for(c))
            .opt_raw(c.substation_osm_type)
            .opt_raw(c.substation_osm_id)
            .opt_raw(c.bus_index)
            .opt_raw(c.bus_count)
            .opt_raw(c.max_voltage)
            .opt_str(c.voltage_pretty.as_deref())
            .opt_str(c.frequency_raw.as_deref())
            .bool_col(c.is_dc)
            .raw(format_args!("{:.1}", c.length_km))
            .opt_text_array(Some(c.substation_names.as_slice()))
            .f64_array(&c.bbox)
            .raw(c.anomalies.len())
            .opt_str(anoms_json.as_deref())
            .end_row();
    }
    tsv.copy_into(
        conn,
        table,
        "circuit_id, kind, is_synthetic, mode_reason, normally_open, open_reason, \
         open_via_node_id, grid_id, substation_osm_type, substation_osm_id, bus_index, bus_count, \
         max_voltage, voltage_pretty, frequency, is_dc, length_km, \
         substation_names, bbox, anomaly_count, anomalies",
    )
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

pub(crate) async fn copy_solved_circuit_edges<'a>(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    table: &str,
    edges: impl IntoIterator<Item = &'a SolvedCircuitEdge>,
) -> Result<()> {
    let mut tsv = TsvBuf::with_capacity(1024);
    for e in edges {
        tsv.raw(e.circuit_a)
            .raw(e.circuit_b)
            .raw(e.link_kind.as_str())
            .opt_raw(e.via_osm_type)
            .raw(e.via_osm_id)
            .raw(e.weight)
            .end_row();
    }
    tsv.copy_into(
        conn,
        table,
        "circuit_a, circuit_b, link_kind, via_osm_type, via_osm_id, weight",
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
            .opt_text_array(sp.grid_ids.as_deref())
            .opt_raw(sp.circuit_id)
            .end_row();
    }
    tsv.copy_into(
        conn,
        raw_table,
        "osm_id, part_idx, v_start, v_end, expected_npoints, grid_id, grid_ids, circuit_id",
    )
    .await?;

    let mat_sql = format!(
        "INSERT INTO {stage_table} (osm_id, part_idx, grid_id, grid_ids, circuit_ids, geom)
         SELECT
             r.osm_id,
             r.part_idx,
             r.grid_id,
             r.grid_ids,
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
            .opt_str(s.seams_json.as_deref())
            .end_row();
    }
    tsv.copy_into(
        conn,
        table,
        "grid_id, name, way_count, approx_km, max_voltage, colliding_seeds, seams",
    )
    .await
}

pub(crate) async fn copy_seams_raw(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    table: &str,
    seams: &[PersistedSeamRow],
) -> Result<()> {
    let mut tsv = TsvBuf::with_capacity(seams.len() * 96);
    for row in seams {
        tsv.str_col(&row.seed_a)
            .str_col(&row.seed_b)
            .raw(row.corridor_idx)
            .raw(row.hop_idx)
            .str_col(&row.element_kind)
            .opt_raw(row.circuit_id)
            .opt_raw(row.osm_type)
            .opt_raw(row.osm_id)
            .str_col(&row.reason)
            .opt_str(row.label.as_deref())
            .raw(format_args!("{:.6}", row.lat))
            .raw(format_args!("{:.6}", row.lon))
            .f64_array(&row.bbox)
            .end_row();
    }
    tsv.copy_into(
        conn,
        table,
        "seed_a, seed_b, corridor_idx, hop_idx, element_kind, circuit_id, \
         osm_type, osm_id, reason, label, lat, lon, bbox",
    )
    .await
}

pub(crate) fn seams_materialize_select_sql(raw_table: &str) -> String {
    format!(
        "SELECT
             r.seed_a, r.seed_b, r.corridor_idx, r.hop_idx, r.element_kind, r.circuit_id,
             r.osm_type, r.osm_id, r.reason, r.label,
             COALESCE(
                 poly.geom,
                 pt.geom,
                 ln.geom,
                 ST_Transform(ST_SetSRID(ST_MakePoint(r.lon, r.lat), 4326), 3857)
             ) AS geom,
             r.bbox
         FROM {raw_table} r
         LEFT JOIN power_polygon poly
           ON r.element_kind IN ('bus_coarse', 'bus_fine')
          AND poly.osm_type = r.osm_type AND poly.osm_id = r.osm_id
         LEFT JOIN power_point pt
           ON r.element_kind = 'node' AND pt.osm_type = 'N' AND pt.osm_id = r.osm_id
         LEFT JOIN power_line ln
           ON r.element_kind = 'circuit' AND r.osm_type = 'W' AND ln.osm_id = r.osm_id"
    )
}

pub(crate) struct FullCommitCounts {
    pub staged_members: i64,
    pub staged_multi_grid_members: i64,
    pub staged_split_ways: i64,
    pub staged_split_parts: i64,
    pub hvdc_tagged: usize,
}

/// Stage all Stage 1 + Stage 2 tables, run secondary attachments (<40 kV,
/// plants, transition substations, points, intra-grid HVDC), build
/// `power_circuit_summary_stage`, and atomically diff-upsert into production tables.
pub(crate) async fn stage_and_commit_full_solve(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    solve_started_at: &str,
    graph: &CircuitGraphData,
    circuit_out: &CircuitSolveOutput,
    stage2: &Stage2Output,
) -> Result<FullCommitCounts> {
    sqlx::raw_sql(
        "DROP TABLE IF EXISTS power_solved_circuit_stage, power_solved_circuit_member_stage,
                              power_solved_circuit_edge_stage, power_grid_membership_stage,
                              power_grid_line_split_raw, power_grid_line_split_stage,
                              power_grid_stats_stage, power_grid_seams_raw,
                              power_grid_seams_stage, power_circuit_summary_stage;
         CREATE TEMP TABLE power_solved_circuit_stage (LIKE power_solved_circuit INCLUDING DEFAULTS);
         ALTER TABLE power_solved_circuit_stage ADD PRIMARY KEY (circuit_id);
         CREATE TEMP TABLE power_solved_circuit_member_stage (LIKE power_solved_circuit_member);
         ALTER TABLE power_solved_circuit_member_stage ADD PRIMARY KEY (circuit_id, member_kind, osm_type, osm_id, part_idx);
         CREATE TEMP TABLE power_solved_circuit_edge_stage (LIKE power_solved_circuit_edge);
         ALTER TABLE power_solved_circuit_edge_stage ADD PRIMARY KEY (circuit_a, circuit_b, link_kind, via_osm_id);
         CREATE TEMP TABLE power_grid_membership_stage (
             osm_type char(1) NOT NULL, osm_id bigint NOT NULL,
             grid_id text NOT NULL, grid_ids text[],
             PRIMARY KEY (osm_type, osm_id)
         );
         CREATE TEMP TABLE power_grid_line_split_raw (
             osm_id bigint NOT NULL, part_idx bigint NOT NULL,
             v_start integer NOT NULL, v_end integer NOT NULL,
             expected_npoints integer NOT NULL,
             grid_id text, grid_ids text[], circuit_id bigint
         );
         CREATE TEMP TABLE power_grid_line_split_stage (
             osm_id bigint NOT NULL, part_idx bigint NOT NULL,
             grid_id text, grid_ids text[], circuit_ids text, circuits text,
             geom geometry(LineString, 3857) NOT NULL,
             PRIMARY KEY (osm_id, part_idx)
         );
         CREATE TEMP TABLE power_grid_stats_stage (
             grid_id text PRIMARY KEY, name text, way_count integer NOT NULL,
             approx_km double precision NOT NULL, max_voltage integer,
             colliding_seeds text[], seams jsonb
         );
         CREATE TEMP TABLE power_grid_seams_raw (
             seed_a text NOT NULL, seed_b text NOT NULL,
             corridor_idx integer NOT NULL, hop_idx integer NOT NULL,
             element_kind text NOT NULL, circuit_id bigint,
             osm_type char(1), osm_id bigint,
             reason text NOT NULL, label text,
             lat double precision NOT NULL, lon double precision NOT NULL,
             bbox double precision[]
         );
         CREATE TEMP TABLE power_grid_seams_stage (LIKE power_grid_seams);
         ALTER TABLE power_grid_seams_stage ADD PRIMARY KEY (seed_a, seed_b, corridor_idx, hop_idx);
         CREATE TEMP TABLE power_circuit_summary_stage (
             member_kind char(1) NOT NULL, osm_type char(1) NOT NULL, osm_id bigint NOT NULL,
             circuit_ids text NOT NULL, circuits text NOT NULL,
             PRIMARY KEY (member_kind, osm_type, osm_id)
         );",
    )
    .execute(&mut **conn)
    .await
    .context("creating temp staging tables")?;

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
    copy_solved_circuit_edges(conn, "power_solved_circuit_edge_stage", &circuit_out.edges).await?;
    copy_grid_memberships(conn, "power_grid_membership_stage", &stage2.memberships).await?;
    copy_and_materialize_split_lines(
        conn,
        "power_grid_line_split_raw",
        "power_grid_line_split_stage",
        &stage2.line_splits,
    )
    .await?;
    copy_grid_stats(conn, "power_grid_stats_stage", &stage2.stats).await?;

    if !stage2.seams.is_empty() {
        copy_seams_raw(conn, "power_grid_seams_raw", &stage2.seams).await?;
        let seams_sql = format!(
            "INSERT INTO power_grid_seams_stage (
                 seed_a, seed_b, corridor_idx, hop_idx, element_kind, circuit_id,
                 osm_type, osm_id, reason, label, geom, bbox
             ) {};",
            seams_materialize_select_sql("power_grid_seams_raw")
        );
        sqlx::raw_sql(AssertSqlSafe(seams_sql))
            .execute(&mut **conn)
            .await
            .context("materializing power_grid_seams_stage geometries")?;
    }

    let hvdc_tagged = run_secondary_attachments(conn, graph).await?;
    build_full_circuit_summary_stage(conn).await?;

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

    commit_full_stage_transaction(conn, solve_started_at).await?;

    Ok(FullCommitCounts {
        staged_members,
        staged_multi_grid_members,
        staged_split_ways,
        staged_split_parts,
        hvdc_tagged,
    })
}

async fn run_secondary_attachments(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    graph: &CircuitGraphData,
) -> Result<usize> {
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

    sqlx::query(
        "INSERT INTO power_grid_membership_stage (osm_type, osm_id, grid_id)
         SELECT 'W', l.osm_id, min(m.grid_id)
         FROM power_grid_membership_stage m
         JOIN power_polygon s
           ON s.osm_type = m.osm_type AND s.osm_id = m.osm_id
          AND s.kind = 'substation' AND NOT s.disused AND NOT s.construction
         JOIN power_line l
           ON l.kind IN ('line', 'cable')
          AND NOT l.is_dc AND NOT l.disused AND NOT l.construction AND NOT l.normally_open
          AND (l.max_voltage IS NULL OR l.max_voltage < $1)
          AND ST_DWithin(s.geom, l.geom, 15)
          AND (ST_DWithin(s.geom, ST_StartPoint(l.geom), 15) OR ST_DWithin(s.geom, ST_EndPoint(l.geom), 15))
         WHERE m.grid_ids IS NULL
           AND NOT EXISTS (SELECT 1 FROM power_grid_membership_stage ex WHERE ex.osm_type = 'W' AND ex.osm_id = l.osm_id)
           AND NOT EXISTS (SELECT 1 FROM power_grid_line_split_stage sp WHERE sp.osm_id = l.osm_id)
         GROUP BY l.osm_id
         HAVING count(DISTINCT m.grid_id) = 1
         ON CONFLICT (osm_type, osm_id) DO NOTHING",
    )
    .bind(CORE_MIN_VOLTAGE)
    .execute(&mut **conn)
    .await
    .context("attaching secondary <40 kV lines to grids")?;

    sqlx::raw_sql(
        "DROP TABLE IF EXISTS tmp_labeled_line_endpoints;
         CREATE TEMP TABLE tmp_labeled_line_endpoints AS
         WITH labeled_geoms AS (
             SELECT unnest(COALESCE(m.grid_ids, ARRAY[m.grid_id])) AS grid_id, l.geom
             FROM power_grid_membership_stage m
             JOIN power_line l ON m.osm_type = 'W' AND l.osm_id = m.osm_id
             WHERE l.kind IN ('line', 'cable')
               AND NOT l.is_dc AND NOT l.disused AND NOT l.construction AND NOT l.normally_open
             UNION ALL
             SELECT unnest(COALESCE(sp.grid_ids, ARRAY[sp.grid_id])) AS grid_id, sp.geom
             FROM power_grid_line_split_stage sp
             WHERE sp.grid_id IS NOT NULL
         )
         SELECT grid_id, ST_StartPoint(geom) AS pt FROM labeled_geoms
         UNION ALL
         SELECT grid_id, ST_EndPoint(geom) AS pt FROM labeled_geoms;
         CREATE INDEX ON tmp_labeled_line_endpoints USING gist (pt);
         ANALYZE tmp_labeled_line_endpoints;

         INSERT INTO power_grid_membership_stage (osm_type, osm_id, grid_id, grid_ids)
         SELECT osm_type, osm_id, grids[1], CASE WHEN cardinality(grids) > 1 THEN grids END
         FROM (
             SELECT p.osm_type, p.osm_id, array_agg(DISTINCT e.grid_id ORDER BY e.grid_id) AS grids
             FROM tmp_labeled_line_endpoints e
             JOIN power_polygon p
               ON p.kind = 'plant' AND NOT p.disused AND NOT p.construction AND ST_DWithin(p.geom, e.pt, 50)
             GROUP BY p.osm_type, p.osm_id
         ) q
         ON CONFLICT (osm_type, osm_id) DO NOTHING;

         INSERT INTO power_grid_membership_stage (osm_type, osm_id, grid_id, grid_ids)
         SELECT osm_type, osm_id, grids[1], CASE WHEN cardinality(grids) > 1 THEN grids END
         FROM (
             SELECT p.osm_type, p.osm_id, array_agg(DISTINCT e.grid_id ORDER BY e.grid_id) AS grids
             FROM tmp_labeled_line_endpoints e
             JOIN power_polygon p
               ON p.kind = 'substation'
              AND power_substation_has_any(p.substation, ARRAY['transition'])
              AND NOT p.disused AND NOT p.construction AND ST_DWithin(p.geom, e.pt, 15)
             GROUP BY p.osm_type, p.osm_id
         ) q
         ON CONFLICT (osm_type, osm_id) DO NOTHING;

         INSERT INTO power_grid_membership_stage (osm_type, osm_id, grid_id, grid_ids)
         SELECT osm_type, osm_id, grids[1], CASE WHEN cardinality(grids) > 1 THEN grids END
         FROM (
             SELECT pt.osm_type, pt.osm_id, array_agg(DISTINCT e.grid_id ORDER BY e.grid_id) AS grids
             FROM tmp_labeled_line_endpoints e
             JOIN power_point pt
               ON pt.kind IN ('substation', 'plant', 'generator')
              AND NOT pt.disused AND NOT pt.construction
              AND NOT power_substation_has_any(pt.substation, ARRAY['converter', 'traction'])
              AND ST_DWithin(pt.geom, e.pt, 30)
             WHERE NOT EXISTS (
                 SELECT 1 FROM power_grid_membership_stage ex
                 WHERE ex.osm_type = pt.osm_type AND ex.osm_id = pt.osm_id
             )
             GROUP BY pt.osm_type, pt.osm_id
         ) q
         ON CONFLICT (osm_type, osm_id) DO NOTHING;",
    )
    .execute(&mut **conn)
    .await
    .context("attaching secondary plants, transition substations, and point features")?;

    // Post-solve intra-grid HVDC tagging
    let (nodes_expr, slim_join) = if graph.has_slim_ways {
        (
            "w.nodes AS nodes",
            "LEFT JOIN planet_osm_ways w ON w.id = l.osm_id",
        )
    } else {
        (
            "ARRAY[
                 ((round(ST_X(ST_StartPoint(l.geom)) / 5.0)::bigint) << 32)
                     | (round(ST_Y(ST_StartPoint(l.geom)) / 5.0)::bigint & x'ffffffff'::bigint),
                 ((round(ST_X(ST_EndPoint(l.geom)) / 5.0)::bigint) << 32)
                     | (round(ST_Y(ST_EndPoint(l.geom)) / 5.0)::bigint & x'ffffffff'::bigint)
             ] AS nodes",
            "",
        )
    };
    let hvdc_sql = format!(
        "WITH dc_lines AS MATERIALIZED (
             SELECT l.osm_id, ST_StartPoint(l.geom) AS start_pt, ST_EndPoint(l.geom) AS end_pt, {nodes_expr}
             FROM power_line l
             {slim_join}
             WHERE l.kind IN ('line', 'cable') AND l.is_dc
               AND NOT l.disused AND NOT l.construction AND NOT l.normally_open
               AND l.max_voltage >= $1
         ),
         dc_pts AS MATERIALIZED (
             SELECT osm_id, true AS is_start, start_pt AS pt FROM dc_lines
             UNION ALL
             SELECT osm_id, false AS is_start, end_pt AS pt FROM dc_lines
         ),
         dc_subs AS MATERIALIZED (
             SELECT DISTINCT d.osm_id, d.is_start, poly.osm_type AS sub_type, poly.osm_id AS sub_id, poly.geom AS sub_geom
             FROM dc_pts d
             JOIN power_polygon poly
               ON poly.kind = 'substation' AND NOT poly.disused AND NOT poly.construction
              AND NOT power_substation_has_any(poly.substation, ARRAY['traction', 'transition'])
              AND ST_DWithin(poly.geom, d.pt, 30)
         ),
         sub_grids AS MATERIALIZED (
             SELECT s.sub_type, s.sub_id, array_agg(DISTINCT e.grid_id ORDER BY e.grid_id) AS grids
             FROM (SELECT DISTINCT sub_type, sub_id, sub_geom FROM dc_subs) s
             JOIN tmp_labeled_line_endpoints e ON ST_DWithin(s.sub_geom, e.pt, 30)
             GROUP BY s.sub_type, s.sub_id
         ),
         pt_sub_grids AS MATERIALIZED (
             SELECT ds.osm_id, ds.is_start, array_agg(DISTINCT g ORDER BY g) AS grids
             FROM dc_subs ds
             JOIN sub_grids sg ON sg.sub_type = ds.sub_type AND sg.sub_id = ds.sub_id
             CROSS JOIN LATERAL unnest(sg.grids) AS g
             GROUP BY ds.osm_id, ds.is_start
         ),
         pt_direct_grids AS (
             SELECT d.osm_id, d.is_start, array_agg(DISTINCT e.grid_id ORDER BY e.grid_id) AS grids
             FROM dc_pts d
             JOIN tmp_labeled_line_endpoints e ON ST_DWithin(d.pt, e.pt, 50)
             WHERE NOT EXISTS (SELECT 1 FROM pt_sub_grids psg WHERE psg.osm_id = d.osm_id AND psg.is_start = d.is_start)
             GROUP BY d.osm_id, d.is_start
         ),
         pt_grids AS (
             SELECT osm_id, is_start, grids FROM pt_sub_grids
             UNION ALL
             SELECT osm_id, is_start, grids FROM pt_direct_grids
         ),
         pt_transitions AS (
             SELECT DISTINCT ON (d.osm_id, d.is_start)
                 d.osm_id, d.is_start, poly.osm_type::text AS trans_type, poly.osm_id AS trans_id
             FROM dc_pts d
             JOIN power_polygon poly
               ON poly.kind = 'substation' AND NOT poly.disused AND NOT poly.construction
              AND power_substation_has_any(poly.substation, ARRAY['transition'])
              AND ST_DWithin(poly.geom, d.pt, 30)
             ORDER BY d.osm_id, d.is_start, ST_Distance(poly.geom, d.pt)
         )
         SELECT
             dl.osm_id, dl.nodes,
             COALESCE(sg.grids, ARRAY[]::text[]) AS start_grids,
             COALESCE(eg.grids, ARRAY[]::text[]) AS end_grids,
             st.trans_type AS start_trans_type, st.trans_id AS start_trans_id,
             et.trans_type AS end_trans_type, et.trans_id AS end_trans_id
         FROM dc_lines dl
         LEFT JOIN pt_grids sg ON sg.osm_id = dl.osm_id AND sg.is_start
         LEFT JOIN pt_grids eg ON eg.osm_id = dl.osm_id AND NOT eg.is_start
         LEFT JOIN pt_transitions st ON st.osm_id = dl.osm_id AND st.is_start
         LEFT JOIN pt_transitions et ON et.osm_id = dl.osm_id AND NOT et.is_start"
    );

    let hvdc_rows = sqlx::query(AssertSqlSafe(hvdc_sql))
        .bind(CORE_MIN_VOLTAGE)
        .fetch_all(&mut **conn)
        .await
        .context("fetching HVDC corridors for post-solve grid tagging")?;

    let parse_tr = |t: Option<String>, id: Option<i64>| Some((t?.chars().next()?, id?));
    let hvdc_lines: Vec<HvdcLine> = hvdc_rows
        .into_iter()
        .map(|r| HvdcLine {
            osm_id: r.get("osm_id"),
            nodes: r.get::<Option<Vec<i64>>, _>("nodes").unwrap_or_default(),
            start_grids: r.get("start_grids"),
            end_grids: r.get("end_grids"),
            start_transition: parse_tr(r.get("start_trans_type"), r.get("start_trans_id")),
            end_transition: parse_tr(r.get("end_trans_type"), r.get("end_trans_id")),
        })
        .collect();

    let hvdc_assignments =
        resolve_intra_grid_hvdc(&hvdc_lines, &graph.dc_blocked_nodes, &graph.crossing_nodes);
    let hvdc_tagged = hvdc_assignments.len();
    if !hvdc_assignments.is_empty() {
        let hvdc_ids: Vec<i64> = hvdc_assignments.iter().map(|(id, _)| *id).collect();
        let hvdc_grids: Vec<String> = hvdc_assignments.into_iter().map(|(_, g)| g).collect();
        sqlx::query(
            "INSERT INTO power_grid_membership_stage (osm_type, osm_id, grid_id)
             SELECT 'W', u.osm_id, u.grid_id
             FROM unnest($1::bigint[], $2::text[]) AS u(osm_id, grid_id)
             ON CONFLICT (osm_type, osm_id) DO NOTHING",
        )
        .bind(&hvdc_ids)
        .bind(&hvdc_grids)
        .execute(&mut **conn)
        .await
        .context("staging intra-grid HVDC line memberships")?;
    }
    Ok(hvdc_tagged)
}

async fn build_full_circuit_summary_stage(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
) -> Result<()> {
    let edges_select = circuit_edges_agg_select_sql(
        "power_solved_circuit_stage",
        "power_solved_circuit_edge_stage",
        None,
    );
    let sql = format!(
        "DROP TABLE IF EXISTS tmp_circuit_edges_stage;
         CREATE TEMP TABLE tmp_circuit_edges_stage (
             circuit_id bigint PRIMARY KEY,
             edge_count integer NOT NULL,
             edges jsonb NOT NULL
         );
         INSERT INTO tmp_circuit_edges_stage (circuit_id, edge_count, edges)
         {edges_select};

         WITH solved_info AS (
             SELECT sc.circuit_id, sc.max_voltage, pc.name, {SOLVED_CIRCUIT_JSONB_EXPR} AS info
             FROM power_solved_circuit_stage sc
             LEFT JOIN power_circuit pc ON NOT sc.is_synthetic AND pc.osm_id = sc.circuit_id
             LEFT JOIN tmp_circuit_edges_stage ce ON ce.circuit_id = sc.circuit_id
         ),
         inactive_direct AS (
             SELECT c.osm_id AS circuit_id, m->>'type' AS mtype, (m->>'id')::bigint AS mid, COALESCE(m->>'role', '') AS role
             FROM power_circuit c
             CROSS JOIN LATERAL jsonb_array_elements(COALESCE(c.members, '[]'::jsonb)) AS m
             WHERE (c.disused OR c.construction)
               AND NOT EXISTS (SELECT 1 FROM power_solved_circuit_stage sc WHERE sc.circuit_id = c.osm_id)
         ),
         inactive_ways AS (
             SELECT circuit_id, mid AS way_id
             FROM inactive_direct
             WHERE mtype = 'w' AND role NOT IN ('substation', 'sub_station', 'endpoint')
         ),
         inactive_line_agg AS (
             SELECT
                 iw.circuit_id,
                 ST_Extent(l.geom)::geometry AS env,
                 round((sum(ST_Length(ST_Transform(l.geom, 4326)::geography)) / 1000.0)::numeric, 1)::double precision AS length_km
             FROM inactive_ways iw
             JOIN power_line l ON l.osm_id = iw.way_id
             GROUP BY iw.circuit_id
         ),
         inactive_info AS (
             SELECT
                 c.osm_id AS circuit_id,
                 c.max_voltage,
                 c.name,
                 jsonb_strip_nulls(jsonb_build_object(
                     'id', c.osm_id, 'k', 'mapped_circuit',
                     'name', c.name, 'ref', c.ref, 'refs', c.refs,
                     'v', c.voltage_pretty, 'mv', c.max_voltage, 'freq', c.frequency,
                     'dc', NULLIF(c.is_dc, false), 'cables', c.cables,
                     'op', c.operator, 'op_wd', c.operator_wikidata, 'start', c.start_date,
                     'open', NULLIF(c.normally_open, false),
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
                 )) AS info
             FROM power_circuit c
             JOIN inactive_line_agg la ON la.circuit_id = c.osm_id
         ),
         all_info AS (
             SELECT circuit_id, max_voltage, name, info FROM solved_info
             UNION ALL
             SELECT circuit_id, max_voltage, name, info FROM inactive_info
         ),
         whole_links AS (
             SELECT member_kind, osm_type, osm_id, circuit_id
             FROM power_solved_circuit_member_stage WHERE part_idx = -1
             UNION
             SELECT 'L'::char(1), 'W'::char(1), way_id, circuit_id FROM inactive_ways
             UNION
             SELECT 'S'::char(1), CASE mtype WHEN 'w' THEN 'W'::char(1) ELSE 'R'::char(1) END, mid, circuit_id
             FROM inactive_direct
             WHERE mtype IN ('w', 'r') AND role IN ('substation', 'sub_station', 'endpoint')
         )
         INSERT INTO power_circuit_summary_stage (member_kind, osm_type, osm_id, circuit_ids, circuits)
         SELECT
             wl.member_kind, wl.osm_type, wl.osm_id,
             ';' || string_agg(ai.circuit_id::text, ';' ORDER BY ai.circuit_id) || ';',
             jsonb_agg(ai.info ORDER BY (ai.circuit_id < 0) ASC, ai.max_voltage DESC NULLS LAST, ai.name NULLS LAST, ai.circuit_id)::text
         FROM whole_links wl
         JOIN all_info ai ON ai.circuit_id = wl.circuit_id
         GROUP BY wl.member_kind, wl.osm_type, wl.osm_id;

         UPDATE power_grid_line_split_stage sp
         SET circuits = sub.circuits
         FROM (
             SELECT m.osm_id, m.part_idx,
                    jsonb_agg({SPLIT_CIRCUIT_JSONB_EXPR} ORDER BY sc.circuit_id)::text AS circuits
             FROM power_solved_circuit_member_stage m
             JOIN power_solved_circuit_stage sc ON sc.circuit_id = m.circuit_id
             LEFT JOIN tmp_circuit_edges_stage ce ON ce.circuit_id = sc.circuit_id
             WHERE m.member_kind = 'L' AND m.part_idx >= 0
             GROUP BY m.osm_id, m.part_idx
         ) sub
         WHERE sp.osm_id = sub.osm_id AND sp.part_idx = sub.part_idx;
         DROP TABLE IF EXISTS tmp_circuit_edges_stage;"
    );
    sqlx::raw_sql(AssertSqlSafe(sql))
        .execute(&mut **conn)
        .await
        .context("building power_circuit_summary_stage and split-part circuit metadata")?;
    Ok(())
}

async fn commit_full_stage_transaction(
    conn: &mut sqlx::pool::PoolConnection<sqlx::Postgres>,
    solve_started_at: &str,
) -> Result<()> {
    sqlx::raw_sql(
        "BEGIN;
         DELETE FROM power_solved_circuit c
         WHERE NOT EXISTS (SELECT 1 FROM power_solved_circuit_stage s WHERE s.circuit_id = c.circuit_id);
         INSERT INTO power_solved_circuit (
             circuit_id, kind, is_synthetic, mode_reason, normally_open, open_reason,
             open_via_node_id, grid_id, substation_osm_type, substation_osm_id, bus_index, bus_count,
             max_voltage, voltage_pretty, frequency, is_dc, length_km,
             substation_names, bbox, anomaly_count, anomalies
         )
         SELECT
             circuit_id, kind, is_synthetic, mode_reason, normally_open, open_reason,
             open_via_node_id, grid_id, substation_osm_type, substation_osm_id, bus_index, bus_count,
             max_voltage, voltage_pretty, frequency, is_dc, length_km,
             substation_names, bbox, anomaly_count, anomalies
         FROM power_solved_circuit_stage
         ON CONFLICT (circuit_id) DO UPDATE
         SET kind = EXCLUDED.kind, is_synthetic = EXCLUDED.is_synthetic,
             mode_reason = EXCLUDED.mode_reason, normally_open = EXCLUDED.normally_open,
             open_reason = EXCLUDED.open_reason, open_via_node_id = EXCLUDED.open_via_node_id,
             grid_id = EXCLUDED.grid_id,
             substation_osm_type = EXCLUDED.substation_osm_type,
             substation_osm_id = EXCLUDED.substation_osm_id,
             bus_index = EXCLUDED.bus_index, bus_count = EXCLUDED.bus_count,
             max_voltage = EXCLUDED.max_voltage, voltage_pretty = EXCLUDED.voltage_pretty,
             frequency = EXCLUDED.frequency, is_dc = EXCLUDED.is_dc,
             length_km = EXCLUDED.length_km, substation_names = EXCLUDED.substation_names,
             bbox = EXCLUDED.bbox, anomaly_count = EXCLUDED.anomaly_count,
             anomalies = EXCLUDED.anomalies
         WHERE power_solved_circuit.kind IS DISTINCT FROM EXCLUDED.kind
            OR power_solved_circuit.mode_reason IS DISTINCT FROM EXCLUDED.mode_reason
            OR power_solved_circuit.normally_open IS DISTINCT FROM EXCLUDED.normally_open
            OR power_solved_circuit.open_reason IS DISTINCT FROM EXCLUDED.open_reason
            OR power_solved_circuit.open_via_node_id IS DISTINCT FROM EXCLUDED.open_via_node_id
            OR power_solved_circuit.grid_id IS DISTINCT FROM EXCLUDED.grid_id
            OR power_solved_circuit.bus_index IS DISTINCT FROM EXCLUDED.bus_index
            OR power_solved_circuit.bus_count IS DISTINCT FROM EXCLUDED.bus_count
            OR power_solved_circuit.max_voltage IS DISTINCT FROM EXCLUDED.max_voltage
            OR power_solved_circuit.length_km IS DISTINCT FROM EXCLUDED.length_km
            OR power_solved_circuit.substation_names IS DISTINCT FROM EXCLUDED.substation_names
            OR power_solved_circuit.bbox IS DISTINCT FROM EXCLUDED.bbox
            OR power_solved_circuit.anomaly_count IS DISTINCT FROM EXCLUDED.anomaly_count
            OR power_solved_circuit.anomalies IS DISTINCT FROM EXCLUDED.anomalies;

         DELETE FROM power_solved_circuit_member m
         WHERE NOT EXISTS (
             SELECT 1 FROM power_solved_circuit_member_stage s
             WHERE s.circuit_id = m.circuit_id AND s.member_kind = m.member_kind
               AND s.osm_type = m.osm_type AND s.osm_id = m.osm_id AND s.part_idx = m.part_idx
         );
         INSERT INTO power_solved_circuit_member (circuit_id, member_kind, osm_type, osm_id, part_idx)
         SELECT circuit_id, member_kind, osm_type, osm_id, part_idx
         FROM power_solved_circuit_member_stage
         ON CONFLICT (circuit_id, member_kind, osm_type, osm_id, part_idx) DO NOTHING;

         DELETE FROM power_solved_circuit_edge e
         WHERE NOT EXISTS (
             SELECT 1 FROM power_solved_circuit_edge_stage s
             WHERE s.circuit_a = e.circuit_a AND s.circuit_b = e.circuit_b
               AND s.link_kind = e.link_kind AND s.via_osm_id = e.via_osm_id
         );
         INSERT INTO power_solved_circuit_edge (circuit_a, circuit_b, link_kind, via_osm_type, via_osm_id, weight)
         SELECT circuit_a, circuit_b, link_kind, via_osm_type, via_osm_id, weight
         FROM power_solved_circuit_edge_stage
         ON CONFLICT (circuit_a, circuit_b, link_kind, via_osm_id) DO UPDATE
         SET via_osm_type = EXCLUDED.via_osm_type, weight = EXCLUDED.weight
         WHERE power_solved_circuit_edge.via_osm_type IS DISTINCT FROM EXCLUDED.via_osm_type
            OR power_solved_circuit_edge.weight IS DISTINCT FROM EXCLUDED.weight;

         DELETE FROM power_grid_membership m
         WHERE NOT EXISTS (
             SELECT 1 FROM power_grid_membership_stage s
             WHERE s.osm_type = m.osm_type AND s.osm_id = m.osm_id
         );
         INSERT INTO power_grid_membership (osm_type, osm_id, grid_id, grid_ids)
         SELECT osm_type, osm_id, grid_id, grid_ids FROM power_grid_membership_stage
         ON CONFLICT (osm_type, osm_id) DO UPDATE
         SET grid_id = EXCLUDED.grid_id, grid_ids = EXCLUDED.grid_ids
         WHERE power_grid_membership.grid_id IS DISTINCT FROM EXCLUDED.grid_id
            OR power_grid_membership.grid_ids IS DISTINCT FROM EXCLUDED.grid_ids;

         DELETE FROM power_grid_line_split sp
         WHERE NOT EXISTS (
             SELECT 1 FROM power_grid_line_split_stage s
             WHERE s.osm_id = sp.osm_id AND s.part_idx = sp.part_idx
         );
         INSERT INTO power_grid_line_split (osm_id, part_idx, grid_id, grid_ids, circuit_ids, circuits, geom)
         SELECT osm_id, part_idx, grid_id, grid_ids, circuit_ids, circuits, geom
         FROM power_grid_line_split_stage
         ON CONFLICT (osm_id, part_idx) DO UPDATE
         SET grid_id = EXCLUDED.grid_id, grid_ids = EXCLUDED.grid_ids,
             circuit_ids = EXCLUDED.circuit_ids, circuits = EXCLUDED.circuits,
             geom = EXCLUDED.geom
         WHERE power_grid_line_split.grid_id IS DISTINCT FROM EXCLUDED.grid_id
            OR power_grid_line_split.grid_ids IS DISTINCT FROM EXCLUDED.grid_ids
            OR power_grid_line_split.circuit_ids IS DISTINCT FROM EXCLUDED.circuit_ids
            OR power_grid_line_split.circuits IS DISTINCT FROM EXCLUDED.circuits
            OR NOT ST_OrderingEquals(power_grid_line_split.geom, EXCLUDED.geom);

         DELETE FROM power_grid_stats st
         WHERE NOT EXISTS (SELECT 1 FROM power_grid_stats_stage s WHERE s.grid_id = st.grid_id);
         INSERT INTO power_grid_stats (
             grid_id, name, way_count, approx_km, max_voltage, colliding_seeds, seams, updated_at
         )
         SELECT grid_id, name, way_count, approx_km, max_voltage, colliding_seeds, seams, now()
         FROM power_grid_stats_stage
         ON CONFLICT (grid_id) DO UPDATE
         SET name = EXCLUDED.name, way_count = EXCLUDED.way_count, approx_km = EXCLUDED.approx_km,
             max_voltage = EXCLUDED.max_voltage, colliding_seeds = EXCLUDED.colliding_seeds,
             seams = EXCLUDED.seams, updated_at = now();

         DELETE FROM power_grid_seams sm
         WHERE NOT EXISTS (
             SELECT 1 FROM power_grid_seams_stage s
             WHERE s.seed_a = sm.seed_a AND s.seed_b = sm.seed_b
               AND s.corridor_idx = sm.corridor_idx AND s.hop_idx = sm.hop_idx
         );
         INSERT INTO power_grid_seams (
             seed_a, seed_b, corridor_idx, hop_idx, element_kind, circuit_id,
             osm_type, osm_id, reason, label, geom, bbox
         )
         SELECT
             seed_a, seed_b, corridor_idx, hop_idx, element_kind, circuit_id,
             osm_type, osm_id, reason, label, geom, bbox
         FROM power_grid_seams_stage
         ON CONFLICT (seed_a, seed_b, corridor_idx, hop_idx) DO UPDATE
         SET element_kind = EXCLUDED.element_kind, circuit_id = EXCLUDED.circuit_id,
             osm_type = EXCLUDED.osm_type, osm_id = EXCLUDED.osm_id,
             reason = EXCLUDED.reason, label = EXCLUDED.label,
             geom = EXCLUDED.geom, bbox = EXCLUDED.bbox;

         DELETE FROM power_circuit_summary cs
         WHERE NOT EXISTS (
             SELECT 1 FROM power_circuit_summary_stage s
             WHERE s.member_kind = cs.member_kind AND s.osm_type = cs.osm_type AND s.osm_id = cs.osm_id
         );
         INSERT INTO power_circuit_summary (member_kind, osm_type, osm_id, circuit_ids, circuits)
         SELECT member_kind, osm_type, osm_id, circuit_ids, circuits
         FROM power_circuit_summary_stage
         ON CONFLICT (member_kind, osm_type, osm_id) DO UPDATE
         SET circuit_ids = EXCLUDED.circuit_ids, circuits = EXCLUDED.circuits
         WHERE power_circuit_summary.circuit_ids IS DISTINCT FROM EXCLUDED.circuit_ids
            OR power_circuit_summary.circuits IS DISTINCT FROM EXCLUDED.circuits;
         COMMIT;",
    )
    .execute(&mut **conn)
    .await
    .context("swapping solved circuits, grid membership, seams, and stats")?;

    if sqlx::query_scalar::<_, bool>("SELECT to_regclass('public.power_grid_dirty') IS NOT NULL")
        .fetch_one(&mut **conn)
        .await
        .unwrap_or(false)
    {
        sqlx::query("DELETE FROM power_grid_dirty WHERE dirty_at <= $1::timestamptz")
            .bind(solve_started_at)
            .execute(&mut **conn)
            .await
            .context("draining processed power_grid_dirty rows")?;
    }

    sqlx::raw_sql(
        "DROP TABLE IF EXISTS tmp_barrier_pts, tmp_conv_barrier_nodes,
                              tmp_conv_polys, tmp_dc_subs, tmp_fine_subs,
                              tmp_labeled_line_endpoints,
                              power_solved_circuit_stage, power_solved_circuit_member_stage,
                              power_solved_circuit_edge_stage, power_grid_membership_stage,
                              power_grid_line_split_raw, power_grid_line_split_stage,
                              power_grid_stats_stage, power_grid_seams_raw,
                              power_grid_seams_stage, power_circuit_summary_stage;
         ANALYZE power_solved_circuit;
         ANALYZE power_solved_circuit_member;
         ANALYZE power_solved_circuit_edge;
         ANALYZE power_grid_membership;
         ANALYZE power_grid_line_split;
         ANALYZE power_grid_stats;
         ANALYZE power_grid_seams;
         ANALYZE power_circuit_summary;",
    )
    .execute(&mut **conn)
    .await
    .context("cleaning up temp tables and analyzing grid tables")?;

    Ok(())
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
}
