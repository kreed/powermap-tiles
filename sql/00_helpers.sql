-- Shared inlineable SQL helpers used by both live (03_tile_function.sql)
-- and historical (history/03_tile_function.sql) MVT tile functions.

-- Mutually exclusive substation voltage code for styling:
--   -1 = HVDC, 0 = untagged or <20 kV, >=20000 = AC voltage in Volts, NULL = non-substation.
CREATE OR REPLACE FUNCTION power_substation_voltage(
    kind text,
    max_voltage integer,
    is_dc boolean
)
RETURNS integer
LANGUAGE sql
IMMUTABLE
PARALLEL SAFE
AS $$
    SELECT CASE
        WHEN kind <> 'substation' THEN NULL
        WHEN COALESCE(is_dc, false) THEN -1
        WHEN max_voltage >= 20000 THEN max_voltage
        ELSE 0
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
        WHEN 'oil'        THEN  10000000::bigint
        WHEN 'geothermal' THEN  10000000::bigint
        WHEN 'wind'       THEN   2000000::bigint
        WHEN 'hydro'      THEN    500000::bigint
        WHEN 'biomass'    THEN    500000::bigint
        WHEN 'biogas'     THEN    500000::bigint
        WHEN 'waste'      THEN    500000::bigint
        WHEN 'battery'    THEN    100000::bigint
        ELSE 0::bigint
    END;
$$;
