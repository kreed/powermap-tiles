-- Post-COPY geometry normalization, polygon label refinement, partial spatial indexes,
-- low-zoom materialized view, and LOGGED conversion on `*_next` staging tables.
-- Mirrors sql/01_indexes.sql and sql/02_lowzoom.sql.
-- squawk-ignore-file require-concurrent-index-creation,prefer-robust-stmts

CREATE OR REPLACE FUNCTION power_safe_build_area(g geometry)
RETURNS geometry
LANGUAGE plpgsql
IMMUTABLE
STRICT
PARALLEL SAFE
AS $$
BEGIN
    RETURN COALESCE(
        ST_Multi(ST_BuildArea(ST_UnaryUnion(g))),
        ST_GeomFromText('MULTIPOLYGON EMPTY', 3857)
    );
EXCEPTION WHEN OTHERS THEN
    RETURN ST_GeomFromText('MULTIPOLYGON EMPTY', 3857);
END;
$$;

-- Assemble multipolygon relation member ways into MultiPolygons via ST_BuildArea,
-- and repair any self-intersecting closed-way rings before spatial indexing.
UPDATE power_polygon_history_next
SET geom = power_safe_build_area(geom)
WHERE GeometryType(geom) = 'MULTILINESTRING';

UPDATE power_polygon_history_next
SET geom = COALESCE(
    ST_Multi(ST_CollectionExtract(ST_MakeValid(geom), 3)),
    ST_GeomFromText('MULTIPOLYGON EMPTY', 3857)
)
WHERE GeometryType(geom) IN ('POLYGON', 'MULTIPOLYGON')
  AND NOT ST_IsValid(geom);

DELETE FROM power_polygon_history_next
WHERE ST_IsEmpty(geom)
   OR GeometryType(geom) NOT IN ('POLYGON', 'MULTIPOLYGON');

-- Partial btree index for polygon->point metadata joins & label refinement
-- (excludes high-volume node tower/pole/transformer equipment rows).
CREATE INDEX power_point_history_next_area_join_idx
    ON power_point_history_next (osm_type, osm_id, vf, vt)
    WHERE osm_type IN ('W', 'R')
      AND kind IN (
          'substation', 'plant', 'generator', 'switchgear',
          'converter', 'compensator', 'transformer'
      );

-- Refine label points for area polygons using ST_PointOnSurface
-- (single polygons) / ST_Centroid (multi-parcel MultiPolygons), matching flex/power.lua.
UPDATE power_point_history_next p
SET geom = CASE
    WHEN ST_NumGeometries(poly.geom) = 1 THEN ST_PointOnSurface(poly.geom)
    ELSE ST_Centroid(poly.geom)
END
FROM power_polygon_history_next poly
WHERE p.osm_type IN ('W', 'R')
  AND p.kind IN (
      'substation', 'plant', 'generator', 'switchgear',
      'converter', 'compensator', 'transformer'
  )
  AND poly.kind IN (
      'substation', 'plant', 'generator', 'switchgear',
      'converter', 'compensator', 'transformer'
  )
  AND p.osm_type = poly.osm_type
  AND p.osm_id = poly.osm_id
  AND p.vf = poly.vf
  AND p.vt = poly.vt;

-- Spatial indexes matching power_history_tile's zoom-tiered queries
CREATE INDEX power_line_history_next_40kv_idx
    ON power_line_history_next USING gist (geom)
    WHERE kind IN ('line', 'minor_line', 'cable', 'minor_cable')
      AND (max_voltage >= 40000 OR is_dc);

CREATE INDEX power_line_history_next_geom_idx
    ON power_line_history_next USING gist (geom);

CREATE INDEX power_line_history_next_open_idx
    ON power_line_history_next (osm_id)
    WHERE vt = 4102444800;

-- Keeps z10-z12 point queries isolated from equipment & <100 kW rooftop solar nodes
CREATE INDEX power_point_history_next_major_idx
    ON power_point_history_next USING gist (geom)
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

CREATE INDEX power_point_history_next_geom_idx
    ON power_point_history_next USING gist (geom);

CREATE INDEX power_point_history_next_open_idx
    ON power_point_history_next (osm_type, osm_id)
    WHERE vt = 4102444800;

CREATE INDEX power_polygon_history_next_geom_idx
    ON power_polygon_history_next USING gist (geom);

CREATE INDEX power_polygon_history_next_open_idx
    ON power_polygon_history_next (osm_type, osm_id)
    WHERE vt = 4102444800;

-- Spatially cluster history tables on their GiST geometry indexes while still
-- UNLOGGED (zero WAL) so cold tile scans read contiguous regional heap pages.
CLUSTER power_line_history_next USING power_line_history_next_geom_idx;
CLUSTER power_point_history_next USING power_point_history_next_geom_idx;
CLUSTER power_polygon_history_next USING power_polygon_history_next_geom_idx;

-- Generalized z0-z7 transmission (>=40 kV + DC) corridors grouped by visual
-- attributes + [vf, vt) so adjacent ways from the same day merge via
-- ST_LineMerge before simplification and subdivision.
CREATE MATERIALIZED VIEW power_line_history_lowzoom_next AS
WITH merged AS (
    SELECT
        l.kind,
        l.max_voltage,
        l.is_dc,
        l.construction,
        l.vf,
        l.vt,
        (ST_Dump(ST_LineMerge(ST_Collect(l.geom)))).geom AS geom
    FROM power_line_history_next l
    WHERE l.kind IN ('line', 'minor_line', 'cable', 'minor_cable')
      AND (l.max_voltage >= 40000 OR l.is_dc)
      AND NOT l.disused
    GROUP BY
        l.kind,
        l.max_voltage,
        l.is_dc,
        l.construction,
        l.vf,
        l.vt,
        floor(ST_X(ST_StartPoint(l.geom)) / 500000),
        floor(ST_Y(ST_StartPoint(l.geom)) / 500000)
),
subdivided AS (
    SELECT
        kind,
        max_voltage,
        is_dc,
        construction,
        vf,
        vt,
        ST_Length(geom) AS line_length,
        ST_Subdivide(
            ST_SimplifyPreserveTopology(geom, 250),
            256
        ) AS geom
    FROM merged
    WHERE geom IS NOT NULL AND NOT ST_IsEmpty(geom)
),
hashed AS (
    SELECT
        md5(
            convert_to(
                kind || '|' || COALESCE(max_voltage::text, '') || '|' || is_dc::text || '|'
                || construction::text || '|' || vf::text || '|' || vt::text || '|',
                'UTF8'
            ) || ST_AsBinary(geom)
        )::uuid AS id,
        kind,
        max_voltage,
        is_dc,
        construction,
        vf,
        vt,
        line_length,
        geom
    FROM subdivided
    WHERE geom IS NOT NULL AND NOT ST_IsEmpty(geom)
)
SELECT DISTINCT ON (id)
    id,
    kind,
    max_voltage,
    is_dc,
    construction,
    vf,
    vt,
    line_length,
    geom
FROM hashed
ORDER BY id, line_length DESC;

CREATE UNIQUE INDEX power_line_history_lowzoom_next_uidx
    ON power_line_history_lowzoom_next (id);

CREATE INDEX power_line_history_lowzoom_next_z0_idx
    ON power_line_history_lowzoom_next USING gist (geom)
    WHERE max_voltage >= 200000 OR is_dc;

CREATE INDEX power_line_history_lowzoom_next_z5_idx
    ON power_line_history_lowzoom_next USING gist (geom);

-- Compact z5-z9 major substation & plant view isolating low-zoom point tiles
-- from the high-volume pole/tower heap in power_point_history.
CREATE MATERIALIZED VIEW power_point_history_lowzoom_next AS
WITH deduped AS (
    SELECT DISTINCT ON (p.osm_type, p.osm_id, p.vf)
        p.osm_type,
        p.osm_id,
        p.kind,
        p.substation,
        p.location,
        p.construction,
        p.disused,
        p.voltages,
        p.max_voltage,
        p.frequency,
        p.is_dc,
        p.fuel,
        p.capacity,
        p.name,
        p.ref,
        p.refs,
        p.operator,
        p.operator_wikidata,
        p.start_date,
        p.wikidata,
        p.wikipedia,
        p.website,
        p.vf,
        p.vt,
        p.geom
    FROM power_point_history_next p
    WHERE (p.kind = 'substation' AND (p.max_voltage >= 40000 OR p.is_dc))
       OR (p.kind = 'plant' AND NOT p.disused AND p.capacity > 30000000)
    ORDER BY p.osm_type, p.osm_id, p.vf, p.vt DESC
)
SELECT *
FROM deduped
ORDER BY geom;

CREATE UNIQUE INDEX power_point_history_lowzoom_next_uidx
    ON power_point_history_lowzoom_next (osm_type, osm_id, vf);

CREATE INDEX power_point_history_lowzoom_next_z5_idx
    ON power_point_history_lowzoom_next USING gist (geom)
    WHERE (kind = 'substation' AND (max_voltage >= 200000 OR is_dc))
       OR (kind = 'plant' AND NOT disused AND capacity > 300000000);

CREATE INDEX power_point_history_lowzoom_next_z8_idx
    ON power_point_history_lowzoom_next USING gist (geom);

-- Persist tables across Postgres restarts/upgrades before swapping live.
ALTER TABLE power_line_history_next SET LOGGED;
ALTER TABLE power_point_history_next SET LOGGED;
ALTER TABLE power_polygon_history_next SET LOGGED;

ANALYZE power_line_history_next;
ANALYZE power_point_history_next;
ANALYZE power_polygon_history_next;
ANALYZE power_line_history_lowzoom_next;
ANALYZE power_point_history_lowzoom_next;
