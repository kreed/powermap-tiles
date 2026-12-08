-- Add operator_wikidata column for operator:wikidata tags on existing deployments.
ALTER TABLE power_line ADD COLUMN IF NOT EXISTS operator_wikidata text;
ALTER TABLE power_point ADD COLUMN IF NOT EXISTS operator_wikidata text;
