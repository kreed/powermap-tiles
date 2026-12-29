-- Persist actionable circuit QA details from Stage 1 so the web UI can link
-- directly to offending OSM nodes without re-running spatial queries:
--   - open_via_node_id: interior barrier node that marked a mapped circuit open
--   - anomalies: capped JSON array of [{nid, k}] suspicious internal junctions

ALTER TABLE power_solved_circuit
    ADD COLUMN IF NOT EXISTS open_via_node_id bigint,
    ADD COLUMN IF NOT EXISTS anomalies jsonb;
