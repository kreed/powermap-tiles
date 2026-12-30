-- Shared inlineable SQL helpers used by both live (03_tile_function.sql)
-- and historical (04_history_tile_function.sql) MVT tile functions.
--
-- All helpers are LANGUAGE sql IMMUTABLE so PostgreSQL inlines them at plan
-- time with zero call overhead while partial-index predicates stay literal in
-- each caller's WHERE clause.

-- Web Mercator meters per visual reference unit (1/4096 of a tile) used for
-- low-zoom line length cutoffs and simplification tolerances.
CREATE OR REPLACE FUNCTION power_mvt_unit(z integer)
RETURNS double precision
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT 40075016.68557849 / (4096.0 * (1 << z));
$$;

-- Line simplification tolerance (Web Mercator meters) by zoom tier.
-- At z11-z13, a 5 cm tolerance drops collinear intermediate vertices along straight
-- spans/busbars. At z14 (maxzoom, where power-junction dots and substation equipment
-- render), vertices are preserved verbatim so shared junction dots, inline switches,
-- and branching bays always quantize to the exact same MVT grid coordinate.
CREATE OR REPLACE FUNCTION power_line_simplify_tol(
    z integer,
    mvt_unit double precision
)
RETURNS double precision
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT CASE
        WHEN z <= 4  THEN 2.0 * mvt_unit
        WHEN z <= 7  THEN 1.5 * mvt_unit
        WHEN z <= 10 THEN mvt_unit
        WHEN z <= 13 THEN 0.05
        ELSE 0.0
    END;
$$;

-- Line MVT tile-clipping buffer (in 8192-extent units) by zoom tier.
CREATE OR REPLACE FUNCTION power_line_buffer(z integer)
RETURNS integer
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT CASE
        WHEN z <= 7  THEN 32
        WHEN z <= 11 THEN 64
        ELSE 128
    END;
$$;

-- Fallback generator capacity (Watts) when OSM omits generator:output:electricity at z10-z13.
CREATE OR REPLACE FUNCTION power_default_generator_capacity(fuel text)
RETURNS bigint
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT CASE fuel
        WHEN 'nuclear'    THEN 500000000::bigint
        WHEN 'coal'       THEN 100000000::bigint
        WHEN 'gas'        THEN  50000000::bigint
        WHEN 'oil'        THEN  50000000::bigint
        WHEN 'geothermal' THEN  50000000::bigint
        WHEN 'wind'       THEN   2000000::bigint
        WHEN 'hydro'      THEN    500000::bigint
        WHEN 'biomass'    THEN    500000::bigint
        WHEN 'biogas'     THEN    500000::bigint
        WHEN 'waste'      THEN    500000::bigint
        WHEN 'battery'    THEN    100000::bigint
        ELSE 0::bigint
    END;
$$;

-- True when a substation=* tag (possibly semicolon-delimited, e.g.
-- `transmission;converter` or `traction;converter`) contains any of `kinds`.
CREATE OR REPLACE FUNCTION power_substation_has_any(
    substation text,
    kinds text[]
)
RETURNS boolean
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT substation IS NOT NULL
        AND string_to_array(lower(replace(substation, ' ', '')), ';') && kinds;
$$;

-- True when a substation should be deferred to z12+ (minor_distribution, traction,
-- transition, or tagged voltage < 40 kV). Unknown-voltage substations stay visible at z10-z11.
CREATE OR REPLACE FUNCTION power_substation_is_minor(
    substation text,
    max_voltage integer
)
RETURNS boolean
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT COALESCE(substation, '') IN ('minor_distribution', 'traction', 'transition')
        OR COALESCE(max_voltage < 40000, false);
$$;

-- True when a substation represents an HVDC facility for tile coloring.
-- Matches explicit DC frequency (`0` or semicolon-delimited `0;50`/`60;0`) and HVDC converter
-- substations (`substation=converter` or semicolon-delimited `transmission;converter`), while
-- excluding railway traction substations (including `traction;converter`) and AC-to-AC railway
-- frequency converters (`16.7`/`25` Hz).
CREATE OR REPLACE FUNCTION power_substation_is_hvdc(
    substation text,
    frequency text,
    is_dc boolean
)
RETURNS boolean
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT NOT power_substation_has_any(substation, ARRAY['traction'])
        AND (
            COALESCE(is_dc, false)
            OR (
                frequency IS NOT NULL
                AND '0' = ANY(string_to_array(replace(frequency, ' ', ''), ';'))
            )
            OR (
                power_substation_has_any(substation, ARRAY['converter'])
                AND NOT (
                    frequency IS NOT NULL
                    AND string_to_array(replace(frequency, ' ', ''), ';') && ARRAY['16.7', '25']
                )
            )
        );
$$;

-- Shared z10-z14 point visibility rules across substations, plants, generators,
-- and line/substation equipment.
CREATE OR REPLACE FUNCTION power_point_visible_z10(
    z integer,
    kind text,
    substation text,
    max_voltage integer,
    fuel text,
    capacity bigint
)
RETURNS boolean
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT
        (kind = 'substation' AND (z >= 12 OR NOT power_substation_is_minor(substation, max_voltage)))
        OR (kind = 'plant' AND (
            z >= 12
            OR (z = 11 AND capacity IS NOT NULL)
            OR (z = 10 AND capacity > 30000000)
        ))
        OR (kind = 'generator' AND (
            z >= 14
            OR COALESCE(capacity, power_default_generator_capacity(fuel))
                >= CASE WHEN z < 12 THEN 1000000 ELSE 100000 END
        ))
        OR (z >= 13 AND kind IN ('tower', 'converter'))
        OR (z >= 14 AND kind IN ('pole', 'portal', 'switch', 'transformer', 'compensator'));
$$;

-- Shared z11-z14 polygon visibility rules (major substations/plants at z11+,
-- minor_distribution/traction/transition/<40 kV substations at z12+, generator/switchgear polygons at z13+).
CREATE OR REPLACE FUNCTION power_polygon_visible(
    z integer,
    kind text,
    substation text,
    max_voltage integer
)
RETURNS boolean
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT kind = 'plant'
        OR (kind = 'substation' AND (z >= 12 OR NOT power_substation_is_minor(substation, max_voltage)))
        OR (z >= 13 AND kind IN ('generator', 'switchgear'));
$$;

-- Polygon MVT tile-clipping buffer in 8192-extent units (solar arrays keep 64 for fill-outline-color).
CREATE OR REPLACE FUNCTION power_polygon_buffer(kind text)
RETURNS integer
LANGUAGE sql
IMMUTABLE
STRICT
PARALLEL SAFE
AS $$
    SELECT CASE WHEN kind = 'generator' THEN 64 ELSE 4 END;
$$;

-- Orientation (integer degrees clockwise from North, normalized to [0, 179]) of
-- a power line at the closest point to `pt`, measured over +/- 5 Mercator meters
-- along `line_geom`. Returns NULL if `line_geom` is degenerate.
CREATE OR REPLACE FUNCTION power_line_azimuth_at(
    line_geom geometry,
    pt geometry
)
RETURNS integer
LANGUAGE sql
IMMUTABLE
STRICT
PARALLEL SAFE
AS $$
    SELECT ((round(degrees(ST_Azimuth(
        ST_LineInterpolatePoint(line_geom, GREATEST(0.0, frac - delta)),
        ST_LineInterpolatePoint(line_geom, LEAST(1.0, frac + delta))
    )))::integer % 180) + 180) % 180
    FROM (
        SELECT
            ST_LineLocatePoint(line_geom, pt) AS frac,
            LEAST(0.5, 5.0 / NULLIF(ST_Length(line_geom), 0.0)) AS delta
    ) s
    WHERE s.delta IS NOT NULL;
$$;

-- Structural vertical z-tier for a power line way:
--   -1 = underground (cables or location=underground)
--    0 = yard-level buswork (busbars and bays)
--    1 = overhead conductors (default for line/minor_line)
--    2 = multi-level elevated flyovers (explicit layer >= 2)
-- Returns NULL for portal gantries, which span tiers structurally.
CREATE OR REPLACE FUNCTION power_line_z_tier(
    kind text,
    line_subtype text,
    location text,
    layer integer
)
RETURNS integer
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT CASE
        WHEN kind = 'portal' THEN NULL
        WHEN kind IN ('cable', 'minor_cable')
          OR COALESCE(location, '') = 'underground'
            THEN -1
        WHEN line_subtype IN ('busbar', 'bay')
            THEN 0
        WHEN COALESCE(layer, 0) >= 2
            THEN 2
        ELSE 1
    END;
$$;

-- Format a multi-element text[] as ';a;b;' (NULL when empty or single-element).
CREATE OR REPLACE FUNCTION power_join_multi(vals text[])
RETURNS text
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT CASE
        WHEN vals IS NOT NULL AND cardinality(vals) > 1
        THEN ';' || array_to_string(vals, ';') || ';'
    END;
$$;
