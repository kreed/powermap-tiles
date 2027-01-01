-- Sidecar tables & partial spatial indexes for powermap.
-- Idempotent: safe to re-run on worker startup after osm2pgsql Flex import.
-- Declarative bootstrap indexes run in multi-statement scripts before traffic:
-- squawk-ignore-file require-concurrent-index-creation,ban-char-field,prefer-bigint-over-int

-- P1a synchronous grid membership sidecar (empty in P0; swapped atomically by powermap-worker grid pass)
CREATE TABLE IF NOT EXISTS power_grid_membership (
    osm_type char(1) NOT NULL,
    osm_id   bigint NOT NULL,
    grid_id  text NOT NULL,
    grid_ids text[],
    PRIMARY KEY (osm_type, osm_id)
);

-- Sliced sub-linestrings for unsplit ways spanning interior electrical barriers
-- (e.g. normally_open switches, jumper=no dead-ends, converters) where Stage 1
-- partitioned the way across distinct circuits or synchronous grids.
CREATE TABLE IF NOT EXISTS power_grid_line_split (
    osm_id      bigint NOT NULL,
    part_idx    bigint NOT NULL,
    grid_id     text,
    circuit_ids text,
    circuits    text,
    geom        geometry(LineString, 3857) NOT NULL,
    PRIMARY KEY (osm_id, part_idx)
);

CREATE TABLE IF NOT EXISTS power_grid_stats (
    grid_id         text PRIMARY KEY,
    name            text,
    way_count       integer NOT NULL,
    approx_km       double precision NOT NULL,
    max_voltage     integer,
    colliding_seeds text[],
    updated_at      timestamptz NOT NULL DEFAULT now()
);

-- Stage 1 electrical connectivity solver tables (mapped + synthetic circuits & substation buses)
CREATE TABLE IF NOT EXISTS power_solved_circuit (
    circuit_id          bigint PRIMARY KEY,
    kind                text NOT NULL,
    is_synthetic        boolean NOT NULL,
    non_bridging             boolean NOT NULL DEFAULT false,
    non_bridging_reason      text,
    non_bridging_via_node_id bigint,
    grid_id             text,
    substation_osm_type char(1),
    substation_osm_id   bigint,
    bus_index           integer,
    bus_count           integer,
    voltages            integer[],
    max_voltage         integer,
    frequency           text,
    is_dc               boolean NOT NULL DEFAULT false,
    length_km           double precision NOT NULL DEFAULT 0.0,
    effective_km        double precision NOT NULL DEFAULT 0.0,
    substation_names    text[],
    bbox                double precision[],
    notes               jsonb
);

CREATE INDEX IF NOT EXISTS power_solved_circuit_grid_idx
    ON power_solved_circuit (grid_id)
    WHERE grid_id IS NOT NULL;

CREATE INDEX IF NOT EXISTS power_solved_circuit_sub_idx
    ON power_solved_circuit (substation_osm_type, substation_osm_id)
    WHERE substation_osm_id IS NOT NULL;

CREATE TABLE IF NOT EXISTS power_solved_circuit_member (
    circuit_id  bigint NOT NULL,
    member_kind char(1) NOT NULL,
    osm_type    char(1) NOT NULL,
    osm_id      bigint NOT NULL,
    part_idx    bigint NOT NULL DEFAULT -1,
    PRIMARY KEY (circuit_id, member_kind, osm_type, osm_id, part_idx)
);

CREATE INDEX IF NOT EXISTS power_solved_circuit_member_lookup_idx
    ON power_solved_circuit_member (member_kind, osm_type, osm_id, part_idx);

CREATE TABLE IF NOT EXISTS power_solved_circuit_edge (
    circuit_a    bigint NOT NULL,
    circuit_b    bigint NOT NULL,
    link_kind    text NOT NULL,
    via_osm_type char(1),
    via_osm_id   bigint NOT NULL DEFAULT 0,
    via_lon      double precision,
    via_lat      double precision,
    is_intertie  boolean NOT NULL DEFAULT false,
    PRIMARY KEY (circuit_a, circuit_b, link_kind, via_osm_id)
);

CREATE INDEX IF NOT EXISTS power_solved_circuit_edge_b_idx
    ON power_solved_circuit_edge (circuit_b);

-- Stage 1 orthogonal substation provenance (role x detail + optional note)
CREATE TABLE IF NOT EXISTS power_solved_substation (
    osm_type char(1) NOT NULL,
    osm_id   bigint NOT NULL,
    role     text NOT NULL,
    detail   text NOT NULL,
    note     text,
    PRIMARY KEY (osm_type, osm_id)
);

-- Per-feature circuit IDs (`;123;456;`) and compact circuit JSON joined by
-- power_line_lowzoom and power_tile (regular table maintained by the solver).
CREATE TABLE IF NOT EXISTS power_circuit_summary (
    member_kind  char(1) NOT NULL,
    osm_type     char(1) NOT NULL,
    osm_id       bigint NOT NULL,
    circuit_ids  text NOT NULL,
    circuits     text NOT NULL,
    content_hash uuid,
    PRIMARY KEY (member_kind, osm_type, osm_id)
);

-- Partial GiST indexes matching Martin's zoom-tiered queries
CREATE INDEX IF NOT EXISTS power_line_40kv_idx
    ON power_line USING gist (geom)
    WHERE kind IN ('line', 'minor_line', 'cable', 'minor_cable') AND (max_voltage >= 40000 OR is_dc);

CREATE INDEX IF NOT EXISTS power_line_busbar_bay_idx
    ON power_line USING gist (geom)
    WHERE kind IN ('line', 'minor_line', 'cable', 'minor_cable')
      AND NOT is_dc AND NOT disused AND NOT construction
      AND COALESCE(line_subtype, '') IN ('busbar', 'bay');

CREATE INDEX IF NOT EXISTS power_line_geom_idx
    ON power_line USING gist (geom);

CREATE INDEX IF NOT EXISTS power_point_z5_idx
    ON power_point USING gist (geom)
    WHERE (kind = 'substation' AND (max_voltage >= 200000 OR is_dc))
       OR (kind = 'plant' AND capacity > 300000000);

CREATE INDEX IF NOT EXISTS power_point_z8_idx
    ON power_point USING gist (geom)
    WHERE (kind = 'substation' AND (max_voltage >= 40000 OR is_dc))
       OR (kind = 'plant' AND capacity > 30000000);

CREATE INDEX IF NOT EXISTS power_point_z10_cap_idx
    ON power_point USING gist (geom)
    WHERE kind IN ('substation', 'plant')
       OR (
           kind = 'generator'
           AND (
               capacity >= 100000
               OR fuel IN (
                   'nuclear', 'coal', 'gas', 'oil', 'geothermal',
                   'wind', 'hydro', 'biomass', 'biogas', 'waste', 'battery'
               )
           )
       );

CREATE INDEX IF NOT EXISTS power_point_geom_idx
    ON power_point USING gist (geom);

CREATE INDEX IF NOT EXISTS power_point_barriers_idx
    ON power_point USING gist (geom)
    WHERE kind = 'converter'
       OR (kind = 'transformer' AND lower(trim(COALESCE(transformer, ''))) = 'variable_frequency')
       OR (osm_type = 'N' AND ((normally_open AND kind = 'switch') OR lower(trim(COALESCE(jumper, ''))) = 'no'))
       OR (
           osm_type = 'N'
           AND line_management IS NOT NULL
           AND 'cross' = ANY(string_to_array(lower(replace(line_management, ' ', '')), ';'))
       );

CREATE INDEX IF NOT EXISTS power_point_equip_idx
    ON power_point USING gist (geom)
    WHERE kind IN ('switch', 'transformer', 'compensator')
      AND NOT disused AND NOT construction;

CREATE INDEX IF NOT EXISTS power_point_grid_attach_idx
    ON power_point USING gist (geom)
    WHERE kind IN ('substation', 'plant', 'generator')
      AND NOT disused AND NOT construction;

CREATE INDEX IF NOT EXISTS power_polygon_geom_idx
    ON power_polygon USING gist (geom);

CREATE INDEX IF NOT EXISTS power_polygon_substation_idx
    ON power_polygon USING gist (geom)
    WHERE kind = 'substation' AND NOT disused AND NOT construction;

CREATE INDEX IF NOT EXISTS power_polygon_plant_idx
    ON power_polygon USING gist (geom)
    WHERE kind = 'plant' AND NOT disused AND NOT construction;

-- Expression btree indexes for osm2pgsql `type = 'any'` tables (`osm_type char(1)`).
-- osm2pgsql's multi-row replication `DELETE ... USING (VALUES ('W', ...), ...)` types
-- the literal column as `text` (`(osm_type)::text = column1`), which cannot match the
-- leading `bpchar` column of osm2pgsql's `(osm_type, osm_id)` index and degrades into
-- a multi-descent B-tree skip scan. Indexing `((osm_type::text), osm_id)` puts both
-- predicates into `Index Cond` with zero false heap fetches.
CREATE INDEX IF NOT EXISTS power_point_osm_type_text_id_idx
    ON power_point ((osm_type::text), osm_id);

CREATE INDEX IF NOT EXISTS power_polygon_osm_type_text_id_idx
    ON power_polygon ((osm_type::text), osm_id);

CREATE INDEX IF NOT EXISTS power_circuit_osm_id_idx
    ON power_circuit (osm_id);

CREATE INDEX IF NOT EXISTS power_circuit_way_ids_idx
    ON power_circuit USING gin (way_ids);

CREATE INDEX IF NOT EXISTS power_circuit_rel_members_idx
    ON power_circuit USING gin (members jsonb_path_ops)
    WHERE members @> '[{"type": "r"}]'::jsonb;
