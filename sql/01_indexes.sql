-- Sidecar tables & partial spatial indexes for powermap.
-- Idempotent: safe to re-run on worker startup after osm2pgsql Flex import.
-- Declarative bootstrap indexes run in multi-statement scripts before traffic:
-- squawk-ignore-file require-concurrent-index-creation

-- P1a synchronous grid membership sidecar (empty in P0; swapped atomically by powermap-worker grid pass)
CREATE TABLE IF NOT EXISTS power_grid_membership (
    -- osm_type char(1) matches osm2pgsql Flex's id type column
    -- squawk-ignore ban-char-field
    osm_type char(1) NOT NULL,
    osm_id   bigint NOT NULL,
    grid_id  text NOT NULL,
    grid_ids text[],
    PRIMARY KEY (osm_type, osm_id)
);

-- Sliced sub-linestrings for unsplit ways spanning interior electrical barriers
-- (e.g. normally_open switches, jumper=no dead-ends, converters) where the
-- solver partitioned the way across distinct synchronous grids.
CREATE TABLE IF NOT EXISTS power_grid_line_split (
    osm_id   bigint NOT NULL,
    part_idx bigint NOT NULL,
    grid_id  text,
    grid_ids text[],
    geom     geometry(LineString, 3857) NOT NULL,
    PRIMARY KEY (osm_id, part_idx)
);

CREATE TABLE IF NOT EXISTS power_grid_stats (
    grid_id     text PRIMARY KEY,
    name        text,
    -- matches osm2pgsql int4 columns
    -- squawk-ignore prefer-bigint-over-int
    way_count   integer NOT NULL,
    approx_km   double precision NOT NULL,
    -- squawk-ignore prefer-bigint-over-int
    max_voltage integer,
    updated_at  timestamptz NOT NULL DEFAULT now()
);

-- Partial GiST indexes matching Martin's zoom-tiered queries
CREATE INDEX IF NOT EXISTS power_line_40kv_idx
    ON power_line USING gist (geom)
    WHERE kind IN ('line', 'cable') AND (max_voltage >= 40000 OR is_dc);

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

CREATE INDEX IF NOT EXISTS power_polygon_geom_idx
    ON power_polygon USING gist (geom);

CREATE INDEX IF NOT EXISTS power_circuit_osm_id_idx
    ON power_circuit (osm_id);

CREATE INDEX IF NOT EXISTS power_circuit_way_ids_idx
    ON power_circuit USING gin (way_ids);
