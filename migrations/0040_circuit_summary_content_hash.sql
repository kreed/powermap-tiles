-- Store a 16-byte content hash on power_circuit_summary so full-solve MERGE
-- skips de-TOASTing 2+ GB of unchanged circuit JSON blobs.
ALTER TABLE power_circuit_summary
    ADD COLUMN IF NOT EXISTS content_hash uuid;
