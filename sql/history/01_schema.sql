-- Ephemeral PostGIS schema for historical power intervals ([vf, vt)).
-- Mirrors osm2pgsql's power_line and power_point column types so
-- history/03_tile_function.sql emits the exact same MVT wire schema as live.
-- squawk-ignore-file prefer-bigint-over-int,ban-drop-table,ban-drop-view

CREATE EXTENSION IF NOT EXISTS postgis;

DROP MATERIALIZED VIEW IF EXISTS power_line_history_lowzoom;
DROP TABLE IF EXISTS power_line_history;
DROP TABLE IF EXISTS power_point_history;

CREATE UNLOGGED TABLE IF NOT EXISTS power_line_history (
    kind         text NOT NULL,
    construction boolean NOT NULL,
    disused      boolean NOT NULL,
    max_voltage  integer,
    is_dc        boolean NOT NULL,
    vf           bigint NOT NULL,
    vt           bigint NOT NULL,
    geom         geometry(LineString, 3857) NOT NULL
);

CREATE UNLOGGED TABLE IF NOT EXISTS power_point_history (
    kind         text NOT NULL,
    substation   text,
    construction boolean NOT NULL,
    disused      boolean NOT NULL,
    max_voltage  integer,
    is_dc        boolean NOT NULL,
    fuel         text,
    capacity     bigint,
    vf           bigint NOT NULL,
    vt           bigint NOT NULL,
    geom         geometry(Point, 3857) NOT NULL
);
