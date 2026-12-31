-- Staging PostGIS schema (`*_next`) for historical power intervals ([vf, vt)).
-- Mirrors osm2pgsql's power_line, power_point, and power_polygon column types so
-- sql/04_history_tile_function.sql emits the exact same MVT wire schema as live.
-- Loaded UNLOGGED for maximum COPY speed, converted to LOGGED in 02_postload.sql,
-- and swapped atomically into live names by 03_swap.sql.
-- squawk-ignore-file prefer-bigint-over-int,ban-drop-table,ban-drop-view,ban-char-field

CREATE EXTENSION IF NOT EXISTS postgis;

DROP MATERIALIZED VIEW IF EXISTS power_line_history_lowzoom_next;
DROP MATERIALIZED VIEW IF EXISTS power_point_history_lowzoom_next;
DROP TABLE IF EXISTS power_line_history_next;
DROP TABLE IF EXISTS power_point_history_next;
DROP TABLE IF EXISTS power_polygon_history_next;

CREATE UNLOGGED TABLE IF NOT EXISTS power_line_history_next (
    osm_id            bigint NOT NULL,
    kind              text NOT NULL,
    line_subtype      text,
    location          text,
    layer             integer,
    construction      boolean NOT NULL,
    disused           boolean NOT NULL,
    normally_open     boolean NOT NULL,
    voltages          integer[],
    max_voltage       integer,
    frequency         text,
    is_dc             boolean NOT NULL,
    cables            text,
    circuits          text,
    name              text,
    ref               text,
    refs              jsonb,
    operator          text,
    operator_wikidata text,
    start_date        text,
    wikidata          text,
    wikipedia         text,
    website           text,
    vf                bigint NOT NULL,
    vt                bigint NOT NULL,
    geom              geometry(LineString, 3857) NOT NULL
);

CREATE UNLOGGED TABLE IF NOT EXISTS power_point_history_next (
    osm_type          char(1) NOT NULL,
    osm_id            bigint NOT NULL,
    kind              text NOT NULL,
    substation        text,
    compensator       text,
    switch            text,
    transformer       text,
    rating            text,
    location          text,
    construction      boolean NOT NULL,
    disused           boolean NOT NULL,
    normally_open     boolean NOT NULL,
    jumper            text,
    line_management   text,
    voltages          integer[],
    max_voltage       integer,
    frequency         text,
    is_dc             boolean NOT NULL,
    fuel              text,
    capacity          bigint,
    name              text,
    ref               text,
    refs              jsonb,
    operator          text,
    operator_wikidata text,
    start_date        text,
    wikidata          text,
    wikipedia         text,
    website           text,
    vf                bigint NOT NULL,
    vt                bigint NOT NULL,
    geom              geometry(Point, 3857) NOT NULL
);

-- Accepts Polygon (closed ways) and MultiLineString (multipolygon relation member ways)
-- during COPY; 02_postload.sql normalizes all rows to valid MultiPolygons via ST_BuildArea/ST_MakeValid.
CREATE UNLOGGED TABLE IF NOT EXISTS power_polygon_history_next (
    osm_type          char(1) NOT NULL,
    osm_id            bigint NOT NULL,
    kind              text NOT NULL,
    substation        text,
    fuel              text,
    construction      boolean NOT NULL,
    disused           boolean NOT NULL,
    vf                bigint NOT NULL,
    vt                bigint NOT NULL,
    geom              geometry(Geometry, 3857) NOT NULL
);
