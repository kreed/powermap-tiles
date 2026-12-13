-- Add normally_open boolean column for IEC 61970 normalOpen / OSM normally_open=yes
-- tagging on power=switch nodes and normally-open tie power=line ways.
ALTER TABLE power_line ADD COLUMN IF NOT EXISTS normally_open boolean NOT NULL DEFAULT false;
ALTER TABLE power_point ADD COLUMN IF NOT EXISTS normally_open boolean NOT NULL DEFAULT false;
