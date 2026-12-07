-- Sidecar tables, schema migrations & partial spatial indexes for powermap.
-- Idempotent: safe to re-run on worker startup after osm2pgsql Flex import.

-- Schema migrations for existing deployments (metadata-only, no table rewrite)
ALTER TABLE power_line ADD COLUMN IF NOT EXISTS refs jsonb;
ALTER TABLE power_point ADD COLUMN IF NOT EXISTS refs jsonb;

-- P1a synchronous grid membership sidecar (empty in P0; swapped atomically by powermap-worker grid pass)
CREATE TABLE IF NOT EXISTS power_grid_membership (
    osm_type char(1) NOT NULL,
    osm_id   bigint NOT NULL,
    grid_id  text NOT NULL,
    PRIMARY KEY (osm_type, osm_id)
);

CREATE TABLE IF NOT EXISTS power_grid_stats (
    grid_id     text PRIMARY KEY,
    name        text,
    way_count   integer NOT NULL,
    approx_km   double precision NOT NULL,
    max_voltage integer,
    updated_at  timestamptz NOT NULL DEFAULT now()
);

-- Partial GiST indexes matching Martin's zoom-tiered queries
CREATE INDEX IF NOT EXISTS power_line_40kv_idx
    ON power_line USING gist (geom)
    WHERE kind IN ('line', 'cable') AND (max_voltage >= 40000 OR is_dc);

CREATE INDEX IF NOT EXISTS power_line_geom_idx
    ON power_line USING gist (geom);

CREATE INDEX IF NOT EXISTS power_point_major_idx
    ON power_point USING gist (geom)
    WHERE kind IN ('substation', 'plant');

CREATE INDEX IF NOT EXISTS power_point_gen_idx
    ON power_point USING gist (geom)
    WHERE kind = 'generator';

CREATE INDEX IF NOT EXISTS power_point_geom_idx
    ON power_point USING gist (geom);

CREATE INDEX IF NOT EXISTS power_poly_geom_idx
    ON power_polygon USING gist (geom);
