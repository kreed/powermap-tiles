-- osm2pgsql v2 Flex configuration for powermap
-- Produces four tables in EPSG:3857 (plus relation-only power_circuit):
--   - power_line    (ways: transmission/distribution lines & cables)
--   - power_point   (nodes + polygon pole_of_inaccessibility labels + site centroids)
--   - power_polygon (closed ways & multipolygons: minimal fill attributes)
--   - power_circuit (relations: power=circuit and legacy route=power)

local power_line = osm2pgsql.define_table({
    name = 'power_line',
    ids = { type = 'way', id_column = 'osm_id' },
    columns = {
        { column = 'kind',           type = 'text', not_null = true },
        { column = 'line_subtype',   type = 'text' },
        { column = 'location',       type = 'text' },
        { column = 'layer',          type = 'int4' },
        { column = 'construction',   type = 'bool', not_null = true },
        { column = 'disused',        type = 'bool', not_null = true },
        { column = 'normally_open',  type = 'bool', not_null = true },
        { column = 'transmission_system', type = 'text' },
        { column = 'voltages',       sql_type = 'int4[]', not_null = true },
        { column = 'max_voltage',    type = 'int4' },
        { column = 'voltage_pretty', type = 'text' },
        { column = 'frequency',      type = 'text' },
        { column = 'is_dc',          type = 'bool', not_null = true },
        { column = 'cables',         type = 'text' },
        { column = 'circuits',       type = 'text' },
        { column = 'name',           type = 'text' },
        { column = 'ref',            type = 'text' },
        { column = 'refs',           type = 'jsonb' },
        { column = 'operator',       type = 'text' },
        { column = 'operator_wikidata', type = 'text' },
        { column = 'start_date',     type = 'text' },
        { column = 'wikidata',       type = 'text' },
        { column = 'wikipedia',      type = 'text' },
        { column = 'website',        type = 'text' },
        { column = 'geom',           type = 'linestring', projection = 3857, not_null = true },
    },
})

local power_point = osm2pgsql.define_table({
    name = 'power_point',
    ids = { type = 'any', type_column = 'osm_type', id_column = 'osm_id' },
    columns = {
        { column = 'kind',            type = 'text', not_null = true },
        { column = 'substation',      type = 'text' },
        { column = 'compensator',     type = 'text' },
        { column = 'switch',          type = 'text' },
        { column = 'transformer',     type = 'text' },
        { column = 'rating',          type = 'text' },
        { column = 'location',        type = 'text' },
        { column = 'construction',    type = 'bool', not_null = true },
        { column = 'disused',         type = 'bool', not_null = true },
        { column = 'normally_open',   type = 'bool', not_null = true },
        { column = 'jumper',          type = 'text' },
        { column = 'line_management', type = 'text' },
        { column = 'max_voltage',     type = 'int4' },
        { column = 'voltage_pretty',  type = 'text' },
        { column = 'frequency',       type = 'text' },
        { column = 'is_dc',           type = 'bool', not_null = true },
        { column = 'fuel',            type = 'text' },
        { column = 'capacity',        type = 'int8' },
        { column = 'capacity_pretty', type = 'text' },
        { column = 'name',            type = 'text' },
        { column = 'ref',             type = 'text' },
        { column = 'refs',            type = 'jsonb' },
        { column = 'operator',        type = 'text' },
        { column = 'operator_wikidata', type = 'text' },
        { column = 'start_date',      type = 'text' },
        { column = 'wikidata',        type = 'text' },
        { column = 'wikipedia',       type = 'text' },
        { column = 'website',         type = 'text' },
        { column = 'geom',            type = 'point', projection = 3857, not_null = true },
    },
})

local power_polygon = osm2pgsql.define_table({
    name = 'power_polygon',
    ids = { type = 'any', type_column = 'osm_type', id_column = 'osm_id' },
    columns = {
        { column = 'kind',         type = 'text', not_null = true },
        { column = 'substation',   type = 'text' },
        { column = 'fuel',         type = 'text' },
        { column = 'construction', type = 'bool', not_null = true },
        { column = 'disused',      type = 'bool', not_null = true },
        { column = 'geom',         type = 'multipolygon', projection = 3857, not_null = true },
    },
})

local power_circuit = osm2pgsql.define_table({
    name = 'power_circuit',
    ids = { type = 'relation', id_column = 'osm_id' },
    columns = {
        { column = 'kind',                type = 'text', not_null = true },
        { column = 'construction',        type = 'bool', not_null = true },
        { column = 'disused',             type = 'bool', not_null = true },
        { column = 'normally_open',       type = 'bool', not_null = true },
        { column = 'voltages',            sql_type = 'int4[]', not_null = true },
        { column = 'max_voltage',         type = 'int4' },
        { column = 'voltage_pretty',      type = 'text' },
        { column = 'frequency',           type = 'text' },
        { column = 'is_dc',               type = 'bool', not_null = true },
        { column = 'cables',              type = 'text' },
        { column = 'transmission_system', type = 'text' },
        { column = 'name',                type = 'text' },
        { column = 'ref',                 type = 'text' },
        { column = 'refs',                type = 'jsonb' },
        { column = 'operator',            type = 'text' },
        { column = 'operator_wikidata',   type = 'text' },
        { column = 'start_date',          type = 'text' },
        { column = 'wikidata',            type = 'text' },
        { column = 'wikipedia',           type = 'text' },
        { column = 'website',             type = 'text' },
        { column = 'way_ids',             sql_type = 'int8[]', not_null = true },
        { column = 'members',             type = 'jsonb' },
    },
})

local LINE_KINDS = {
    line = true,
    minor_line = true,
    cable = true,
    minor_cable = true,
    portal = true,
}

local AREA_KINDS = {
    substation = true,
    switchgear = true,
    plant = true,
    generator = true,
}

-- Equipment sometimes mapped as a closed-way / multipolygon building or pad
-- footprint; collapsed to a label point in `power_point` without a polygon row.
local FOOTPRINT_POINT_KINDS = {
    converter = true,
    compensator = true,
    transformer = true,
}

-- Substations are intentionally omitted from POINT_KINDS so only closed ways,
-- multipolygons (AREA_KINDS), and type=site relations (SITE_KINDS) are imported.
local POINT_KINDS = {
    switchgear = true,
    plant = true,
    generator = true,
    tower = true,
    pole = true,
    portal = true,
    switch = true,
    transformer = true,
    compensator = true,
    converter = true,
    connection = true,
    tap = true,
}

local SITE_KINDS = {
    plant = true,
    substation = true,
}

local function trim(s)
    if not s then
        return nil
    end
    local r = s:match('^%s*(.-)%s*$')
    if r == '' then
        return nil
    end
    return r
end

local function parse_layer(raw)
    local s = trim(raw)
    if not s or not s:match('^[+-]?%d+$') then
        return nil
    end
    local n = tonumber(s)
    if not n or n < -5 or n > 5 then
        return nil
    end
    return n
end

local function normalize_kind(raw)
    if not raw then
        return nil
    end
    if raw == 'sub_station' or raw == 'station' then
        return 'substation'
    end
    return raw
end

local function resolve_power(tags)
    local p = tags.power
    local kind, construction, disused
    if p == 'construction' then
        local target = normalize_kind(tags['construction:power'] or tags.construction)
        if target then
            kind, construction, disused = target, true, false
        end
    elseif p == 'disused' then
        local target = normalize_kind(tags['disused:power'] or tags.disused)
        if target then
            kind, construction, disused = target, false, true
        end
    elseif p then
        kind, construction, disused = normalize_kind(p), false, (trim(tags.disused) == 'yes')
    elseif tags['construction:power'] then
        kind, construction, disused = normalize_kind(tags['construction:power']), true, false
    elseif tags['disused:power'] then
        kind, construction, disused = normalize_kind(tags['disused:power']), false, true
    end

    if not kind then
        return nil, false, false
    end
    return kind, construction, disused
end

local function format_single_voltage(volts)
    if volts >= 1000 then
        local kv = volts / 1000.0
        local formatted = string.format('%.1f', kv):gsub('%.0$', '')
        return formatted .. ' kV'
    end
    return tostring(volts) .. ' V'
end

local function parse_voltages(raw, with_pg)
    if not raw then
        return nil, nil, with_pg and '{}' or nil
    end

    local seen = {}
    local list = {}
    for token in raw:gmatch('[^;/]+') do
        local cleaned = trim(token)
        if cleaned then
            local v = tonumber(cleaned)
            if v then
                v = math.floor(v)
                if v > 0 and v < 20000000 and not seen[v] then
                    seen[v] = true
                    list[#list + 1] = v
                end
            end
        end
    end

    if #list == 0 then
        return nil, nil, with_pg and '{}' or nil
    end

    table.sort(list, function(a, b) return a > b end)

    local pg_parts = with_pg and {} or nil
    local pretty_parts = {}
    for i = 1, #list do
        if pg_parts then
            pg_parts[i] = tostring(list[i])
        end
        pretty_parts[i] = format_single_voltage(list[i])
    end

    return list[1],
        table.concat(pretty_parts, '; '),
        pg_parts and ('{' .. table.concat(pg_parts, ',') .. '}') or nil
end

local function format_capacity(watts)
    if not watts then
        return nil
    end
    if watts >= 1000000000 then
        local gw = string.format('%.2f', watts / 1000000000.0):gsub('0+$', ''):gsub('%.$', '')
        return gw .. ' GW'
    elseif watts >= 1000000 then
        local mw = string.format('%.2f', watts / 1000000.0):gsub('0+$', ''):gsub('%.$', '')
        return mw .. ' MW'
    elseif watts >= 1000 then
        local kw = string.format('%.1f', watts / 1000.0):gsub('%.0$', '')
        return kw .. ' kW'
    end
    return tostring(watts) .. ' W'
end

local function parse_capacity(tags)
    local raw = tags['plant:output:electricity']
        or tags['generator:output:electricity']
        or tags.capacity
    if not raw then
        return nil, nil
    end

    local num, unit = raw:match('^%s*([0-9]+%.?[0-9]*)%s*([gGmMkK]?[wW])%s*$')
    if not num then
        return nil, nil
    end

    local value = tonumber(num)
    if not value or value <= 0 then
        return nil, nil
    end

    local mult = 1.0
    local u = unit:lower()
    if u == 'gw' then
        mult = 1e9
    elseif u == 'mw' then
        mult = 1e6
    elseif u == 'kw' then
        mult = 1e3
    end

    local watts = value * mult
    if not (watts > 0 and watts < 9e18) then
        return nil, nil
    end
    watts = math.floor(watts)
    return watts, format_capacity(watts)
end

local FUEL_ALIASES = {
    photovoltaic = 'solar',
    water = 'hydro', tidal = 'hydro', wave = 'hydro',
    fission = 'nuclear',
    natural_gas = 'gas', lng = 'gas', coal_gas = 'gas', landfill_gas = 'gas', methane = 'gas',
    lignite = 'coal', peat = 'coal',
    fuel_oil = 'oil', heavy_fuel_oil = 'oil', crude_oil = 'oil',
    gasoil = 'diesel',
    wood = 'biomass', biofuel = 'biomass', biomethane = 'biomass',
    biowaste = 'waste',
    battery_storage = 'battery', storage = 'battery', capacitor = 'battery',
}

local function parse_fuel(tags)
    local raw = tags['plant:source'] or tags['generator:source']
    if not raw then
        return nil
    end
    local primary = raw:match('^([^;,]+)')
    local trimmed = trim(primary)
    if not trimmed then
        return nil
    end
    local lower = trimmed:lower()
    return FUEL_ALIASES[lower] or lower
end

local function is_non_electric(kind, tags)
    if kind == 'generator' and tags['generator:output:electricity'] == 'no' then
        return true
    end
    if kind == 'plant' and tags['plant:output:electricity'] == 'no' then
        return true
    end
    return false
end

local function parse_operator(tags)
    local full = trim(tags.operator)
    local short = trim(tags['operator:short'])
    if short and (not full or (not full:find(';', 1, true) and not short:find(';', 1, true))) then
        return short
    end
    return full
end

local function extract_refs(tags)
    local refs = nil
    for k, v in pairs(tags) do
        local suffix = k:match('^ref:(.+)$')
        if suffix then
            local val = trim(v)
            if val then
                if not refs then
                    refs = {}
                end
                refs[suffix] = val
            end
        end
    end
    return refs
end

local function label_point_for_area(geom)
    -- osm2pgsql's pole_of_inaccessibility() only accepts a single Polygon and
    -- returns NULL on a MultiPolygon; fall back to area-weighted centroid()
    -- (consistent with type=site relations and centered across multi-parcel plants).
    local pt = geom:pole_of_inaccessibility()
    if pt and not pt:is_null() then
        return pt
    end

    pt = geom:centroid()
    if pt and not pt:is_null() then
        return pt
    end
    return nil
end

local function is_no_jumper(tags)
    local j = trim(tags.jumper)
    return j ~= nil and j:lower() == 'no'
end

local function parse_point_voltages(tags)
    local parts = {}
    for _, key in ipairs({ 'voltage', 'voltage:primary', 'voltage:secondary', 'voltage:tertiary' }) do
        local v = trim(tags[key])
        if v then
            parts[#parts + 1] = v
        end
    end
    if #parts == 0 then
        return nil, nil
    end
    return parse_voltages(table.concat(parts, ';'), false)
end

local function common_metadata(row, tags)
    row.name = trim(tags.name)
    row.ref = trim(tags.ref)
    row.refs = extract_refs(tags)
    row.operator = parse_operator(tags)
    row.operator_wikidata = trim(tags['operator:wikidata'])
    row.start_date = trim(tags.start_date)
    row.wikidata = trim(tags.wikidata)
    row.wikipedia = trim(tags.wikipedia)
    row.website = trim(tags.website)
    return row
end

local function build_point_row(kind, construction, disused, tags, geom)
    local max_voltage, voltage_pretty = parse_point_voltages(tags)
    local capacity, capacity_pretty = parse_capacity(tags)
    local frequency = trim(tags.frequency)

    return common_metadata({
        kind = kind,
        substation = trim(tags.substation),
        compensator = (kind == 'compensator') and trim(tags.compensator) or nil,
        switch = (kind == 'switch') and trim(tags.switch) or nil,
        transformer = (kind == 'transformer') and trim(tags.transformer) or nil,
        rating = (kind == 'transformer' or kind == 'compensator' or kind == 'converter')
            and trim(tags.rating)
            or nil,
        location = trim(tags.location),
        construction = construction,
        disused = disused,
        normally_open = (trim(tags.normally_open) == 'yes'),
        jumper = trim(tags.jumper),
        line_management = trim(tags.line_management),
        max_voltage = max_voltage,
        voltage_pretty = voltage_pretty,
        frequency = frequency,
        is_dc = (kind ~= 'portal' and frequency == '0'),
        fuel = parse_fuel(tags),
        capacity = capacity,
        capacity_pretty = capacity_pretty,
        geom = geom,
    }, tags)
end

local function insert_area(kind, construction, disused, tags, geom)
    if not geom or geom:is_null() then
        return
    end
    if AREA_KINDS[kind] then
        power_polygon:insert({
            kind = kind,
            substation = trim(tags.substation),
            fuel = parse_fuel(tags),
            construction = construction,
            disused = disused,
            geom = geom,
        })
    end
    local label_pt = label_point_for_area(geom)
    if label_pt then
        power_point:insert(build_point_row(kind, construction, disused, tags, label_pt))
    end
end

local function resolve_circuit(tags)
    local rel_type = trim(tags.type)
    if rel_type == 'power' then
        local kind, construction, disused = resolve_power(tags)
        if kind == 'circuit' then
            return 'circuit', construction, disused
        end
    elseif rel_type == 'route' then
        local r = trim(tags.route)
        if r == 'power' then
            return 'route', false, (trim(tags.disused) == 'yes')
        elseif r == 'construction' and trim(tags['construction:route'] or tags.construction) == 'power' then
            return 'route', true, false
        elseif r == 'disused' and trim(tags['disused:route'] or tags.disused) == 'power' then
            return 'route', false, true
        elseif trim(tags['construction:route']) == 'power' then
            return 'route', true, false
        elseif trim(tags['disused:route']) == 'power' then
            return 'route', false, true
        end
    end
    return nil, false, false
end

function osm2pgsql.process_node(object)
    local kind, construction, disused = resolve_power(object.tags)
    if not kind or not POINT_KINDS[kind] then
        -- Unjumpered dead-end / section-insulator breaks (jumper=no) act as
        -- electrical barriers even on power=insulator or bare nodes.
        if is_no_jumper(object.tags) then
            kind = 'insulator'
        else
            return
        end
    end
    if is_non_electric(kind, object.tags) then
        return
    end

    power_point:insert(build_point_row(kind, construction, disused, object.tags, object:as_point()))
end

function osm2pgsql.process_way(object)
    local kind, construction, disused = resolve_power(object.tags)
    if not kind then
        return
    end

    if LINE_KINDS[kind] then
        local max_voltage, voltage_pretty, voltages_pg = parse_voltages(object.tags.voltage, true)
        if kind == 'line' and max_voltage and max_voltage < 40000 then
            kind = 'minor_line'
        elseif kind == 'cable' and max_voltage and max_voltage < 40000 then
            kind = 'minor_cable'
        elseif kind == 'minor_line' and max_voltage and max_voltage >= 40000 then
            kind = 'line'
        elseif kind == 'minor_cable' and max_voltage and max_voltage >= 40000 then
            kind = 'cable'
        end

        local frequency = trim(object.tags.frequency)
        power_line:insert(common_metadata({
            kind = kind,
            line_subtype = trim(object.tags.line),
            location = trim(object.tags.location),
            layer = parse_layer(object.tags.layer),
            construction = construction,
            disused = disused,
            normally_open = (trim(object.tags.normally_open) == 'yes'),
            transmission_system = trim(object.tags.transmission_system),
            voltages = voltages_pg,
            max_voltage = max_voltage,
            voltage_pretty = voltage_pretty,
            frequency = frequency,
            is_dc = (kind ~= 'portal' and frequency == '0'),
            cables = trim(object.tags.cables),
            circuits = trim(object.tags.circuits),
            geom = object:as_linestring(),
        }, object.tags))
        return
    end

    if object.is_closed and (AREA_KINDS[kind] or FOOTPRINT_POINT_KINDS[kind]) then
        if is_non_electric(kind, object.tags) then
            return
        end
        insert_area(kind, construction, disused, object.tags, object:as_polygon())
    end
end

function osm2pgsql.select_relation_members(relation)
    if relation.tags.type ~= 'site' then
        return
    end
    local kind = resolve_power(relation.tags)
    if kind and SITE_KINDS[kind] then
        return {
            nodes = osm2pgsql.node_member_ids(relation),
            ways = osm2pgsql.way_member_ids(relation),
        }
    end
end

function osm2pgsql.process_relation(object)
    local circuit_kind, circuit_construction, circuit_disused = resolve_circuit(object.tags)
    if circuit_kind then
        local max_voltage, voltage_pretty, voltages_pg = parse_voltages(object.tags.voltage, true)
        local frequency = trim(object.tags.frequency)
        local way_id_parts = {}
        local members = {}
        for _, m in ipairs(object.members) do
            if m.type == 'w' then
                way_id_parts[#way_id_parts + 1] = tostring(m.ref)
            end
            local entry = { type = m.type, id = m.ref }
            local role = trim(m.role)
            if role then
                entry.role = role
            end
            members[#members + 1] = entry
        end

        power_circuit:insert(common_metadata({
            kind = circuit_kind,
            construction = circuit_construction,
            disused = circuit_disused,
            normally_open = (trim(object.tags.normally_open) == 'yes'),
            voltages = voltages_pg,
            max_voltage = max_voltage,
            voltage_pretty = voltage_pretty,
            frequency = frequency,
            is_dc = (frequency == '0'),
            cables = trim(object.tags.cables),
            transmission_system = trim(object.tags.transmission_system),
            way_ids = '{' .. table.concat(way_id_parts, ',') .. '}',
            members = (#members > 0) and members or nil,
        }, object.tags))
        return
    end

    local rel_type = object.tags.type
    local kind, construction, disused = resolve_power(object.tags)
    if not kind or is_non_electric(kind, object.tags) then
        return
    end

    if rel_type == 'multipolygon' and (AREA_KINDS[kind] or FOOTPRINT_POINT_KINDS[kind]) then
        insert_area(kind, construction, disused, object.tags, object:as_multipolygon())
    elseif rel_type == 'site' and SITE_KINDS[kind] then
        local gc = object:as_geometrycollection()
        if not gc or gc:is_null() then
            return
        end

        local centroid = gc:centroid()
        if centroid and not centroid:is_null() then
            power_point:insert(build_point_row(kind, construction, disused, object.tags, centroid))
        end
    end
end
