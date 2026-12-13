-- Preserve OSM transmission_system (e.g. ERCOT, SPP, switchable, ERCOT;SPP) so the
-- synchronous grid solver can treat switchable bays as non-bridging and block
-- split-tower nodes on multi-system (semicolon-separated) shared-pylon lines.
ALTER TABLE power_line ADD COLUMN IF NOT EXISTS transmission_system text;
