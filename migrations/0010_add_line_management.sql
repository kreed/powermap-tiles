-- Preserve OSM line_management on power_point (e.g. line_management=cross on
-- shared crossing towers) so the synchronous grid solver keeps crossing lines
-- continuous without electrically bridging distinct lines at the crossing node.
ALTER TABLE power_point ADD COLUMN IF NOT EXISTS line_management text;
