-- squawk-ignore-file renaming-column
-- Separate raw OSM tags (`power_point.jumper`, `power_line.normally_open`) from
-- solver non-bridging state (`power_solved_circuit.non_bridging*`).

ALTER TABLE power_point
    ADD COLUMN IF NOT EXISTS jumper text;

-- Backfill non-switch points where `jumper=no` was previously folded into `normally_open`.
UPDATE power_point
SET jumper = 'no', normally_open = false
WHERE normally_open
  AND kind <> 'switch'
  AND jumper IS NULL;

-- Backfill switchable lines where `transmission_system=switchable` was previously
-- folded into `normally_open`.
UPDATE power_line
SET normally_open = false
WHERE normally_open
  AND lower(trim(COALESCE(transmission_system, ''))) = 'switchable';

DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM information_schema.columns
        WHERE table_schema = 'public'
          AND table_name = 'power_solved_circuit'
          AND column_name = 'normally_open'
    ) THEN
        ALTER TABLE power_solved_circuit RENAME COLUMN normally_open TO non_bridging;
    END IF;
    IF EXISTS (
        SELECT 1 FROM information_schema.columns
        WHERE table_schema = 'public'
          AND table_name = 'power_solved_circuit'
          AND column_name = 'open_reason'
    ) THEN
        ALTER TABLE power_solved_circuit RENAME COLUMN open_reason TO non_bridging_reason;
    END IF;
    IF EXISTS (
        SELECT 1 FROM information_schema.columns
        WHERE table_schema = 'public'
          AND table_name = 'power_solved_circuit'
          AND column_name = 'open_via_node_id'
    ) THEN
        ALTER TABLE power_solved_circuit RENAME COLUMN open_via_node_id TO non_bridging_via_node_id;
    END IF;
END $$;
