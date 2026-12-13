-- Add OSM start_date (power_line, power_point), location (power_point), and the
-- power_circuit relation table (modern power=circuit + legacy route=power).
-- Also alter existing history tables if already loaded so power_history_tile stays
-- compatible before the next history rebuild.
-- squawk-ignore-file prefer-bigint-over-int

ALTER TABLE power_line ADD COLUMN IF NOT EXISTS start_date text;
ALTER TABLE power_point ADD COLUMN IF NOT EXISTS location text;
ALTER TABLE power_point ADD COLUMN IF NOT EXISTS start_date text;

CREATE TABLE IF NOT EXISTS power_circuit (
    osm_id              bigint NOT NULL,
    kind                text NOT NULL,
    construction        boolean NOT NULL,
    disused             boolean NOT NULL,
    normally_open       boolean NOT NULL,
    voltages            integer[] NOT NULL,
    max_voltage         integer,
    voltage_pretty      text,
    frequency           text,
    is_dc               boolean NOT NULL,
    cables              text,
    transmission_system text,
    name                text,
    ref                 text,
    refs                jsonb,
    operator            text,
    operator_wikidata   text,
    start_date          text,
    wikidata            text,
    wikipedia           text,
    website             text,
    way_ids             bigint[] NOT NULL,
    members             jsonb
);

DO $$
BEGIN
    IF to_regclass('public.power_line_history') IS NOT NULL THEN
        ALTER TABLE power_line_history ADD COLUMN IF NOT EXISTS start_date text;
    END IF;
    IF to_regclass('public.power_point_history') IS NOT NULL THEN
        ALTER TABLE power_point_history ADD COLUMN IF NOT EXISTS location text;
        ALTER TABLE power_point_history ADD COLUMN IF NOT EXISTS start_date text;
    END IF;
END
$$;
