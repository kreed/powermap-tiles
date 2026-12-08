-- Add jsonb refs column for structured ref:* tags on existing deployments.
ALTER TABLE power_line ADD COLUMN IF NOT EXISTS refs jsonb;
ALTER TABLE power_point ADD COLUMN IF NOT EXISTS refs jsonb;
