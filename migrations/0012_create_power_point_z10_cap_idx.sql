-- no-transaction
-- Replace power_point_z10_idx with a capacity-filtered partial GiST index matching
-- z10-z12 visibility rules so <100 kW / untagged rooftop solar generators stay out
-- of the z10-z12 index while >=100 kW solar generators remain indexed.
CREATE INDEX CONCURRENTLY IF NOT EXISTS power_point_z10_cap_idx
    ON power_point USING gist (geom)
    WHERE kind IN ('substation', 'plant')
       OR (
           kind = 'generator'
           AND (
               capacity >= 100000
               OR fuel IN (
                   'nuclear', 'coal', 'gas', 'oil', 'geothermal',
                   'wind', 'hydro', 'biomass', 'biogas', 'waste', 'battery'
               )
           )
       );
