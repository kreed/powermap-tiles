-- Persist Stage 2 intertie classification on circuit boundary edges
-- (`tie` and `dc_converter` edges spanning distinct synchronous AC grids)
-- so queries and future tile layers can identify true inter-grid ties directly.

ALTER TABLE power_solved_circuit_edge
    ADD COLUMN IF NOT EXISTS is_intertie boolean NOT NULL DEFAULT false;
