-- squawk-ignore-file ban-drop-column
-- Rename anomalies -> notes and drop unused mode_reason / anomaly_count.
DO $$
BEGIN
    IF EXISTS (
        SELECT 1 FROM information_schema.columns
        WHERE table_schema = 'public'
          AND table_name = 'power_solved_circuit'
          AND column_name = 'anomalies'
    ) THEN
        ALTER TABLE power_solved_circuit RENAME COLUMN anomalies TO notes;
    END IF;
END $$;

ALTER TABLE IF EXISTS power_solved_circuit
    DROP COLUMN IF EXISTS anomaly_count,
    DROP COLUMN IF EXISTS mode_reason;
