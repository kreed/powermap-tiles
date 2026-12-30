use super::seeds::{CORE_MIN_VOLTAGE, LineFreq};

/// Four-type atomic circuit classification produced by Stage 1:
/// - `MappedCircuit`: explicit OSM `power=circuit` / `route=power` relation
/// - `SyntheticCircuit`: inferred inter-substation circuit over unmapped ways
/// - `SyntheticBusFine`: electrical bus island inside a finely mapped substation
/// - `SyntheticBusCoarse`: implicit single bus bridging a coarsely mapped substation
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SolvedCircuitKind {
    MappedCircuit,
    SyntheticCircuit,
    SyntheticBusFine,
    SyntheticBusCoarse,
}

impl SolvedCircuitKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::MappedCircuit => "mapped_circuit",
            Self::SyntheticCircuit => "synthetic_circuit",
            Self::SyntheticBusFine => "synthetic_bus_fine",
            Self::SyntheticBusCoarse => "synthetic_bus_coarse",
        }
    }

    pub fn from_db_str(s: &str) -> Option<Self> {
        match s {
            "mapped_circuit" => Some(Self::MappedCircuit),
            "synthetic_circuit" => Some(Self::SyntheticCircuit),
            "synthetic_bus_fine" => Some(Self::SyntheticBusFine),
            "synthetic_bus_coarse" => Some(Self::SyntheticBusCoarse),
            _ => None,
        }
    }

    pub fn is_synthetic(self) -> bool {
        !matches!(self, Self::MappedCircuit)
    }

    pub fn is_substation_bus(self) -> bool {
        matches!(self, Self::SyntheticBusFine | Self::SyntheticBusCoarse)
    }

    /// Confidence tier for weighted min-cut seam detection.
    pub fn min_cut_weight(self, has_anomalies: bool) -> u32 {
        match self {
            Self::SyntheticBusCoarse => 1,
            Self::SyntheticCircuit if has_anomalies => 2,
            Self::SyntheticCircuit => 5,
            Self::MappedCircuit | Self::SyntheticBusFine => 20,
        }
    }
}

/// Namespace tag folded into FNV-1a synthetic circuit IDs so distinct
/// synthetic circuit classes never hash-collide on the same OSM anchor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum SyntheticIdTag {
    SyntheticCircuit = 1,
    FineBus = 2,
    CoarseBus = 3,
    OpenCircuit = 4,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BarrierKind {
    Switch,
    JumperNo,
    Converter,
    OpaqueConverterYard,
}

/// Reason a circuit or line is non-bridging for synchronous grid solving.
/// Variant order defines precedence when combining multiple ways (`TaggedOpen` > `TaggedSwitchable`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum NonBridgingReason {
    TaggedOpen,
    TaggedSwitchable,
    InteriorSwitch,
    InteriorJumperNo,
    InteriorConverter,
    FrequencyConflict,
}

impl NonBridgingReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::TaggedOpen => "tagged_open",
            Self::TaggedSwitchable => "tagged_switchable",
            Self::InteriorSwitch => "interior_switch",
            Self::InteriorJumperNo => "interior_jumper_no",
            Self::InteriorConverter => "interior_converter",
            Self::FrequencyConflict => "frequency_conflict",
        }
    }

    pub fn from_osm_tags(normally_open: bool, is_switchable: bool) -> Option<Self> {
        if normally_open {
            Some(Self::TaggedOpen)
        } else if is_switchable {
            Some(Self::TaggedSwitchable)
        } else {
            None
        }
    }

    pub fn from_barrier(kind: BarrierKind) -> Self {
        match kind {
            BarrierKind::Switch => Self::InteriorSwitch,
            BarrierKind::JumperNo => Self::InteriorJumperNo,
            BarrierKind::Converter | BarrierKind::OpaqueConverterYard => Self::InteriorConverter,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CircuitLinkKind {
    // Conducting edges (couple same-domain circuits in Stage 2)
    SharedNode,
    SubstationEndpoint,
    // Boundary / non-conducting edges (provenance & intertie classification)
    /// Asynchronous AC↔DC link across a converter node or converter substation.
    DcConverter,
    /// Asynchronous AC↔AC link across a back-to-back converter, VFT, or coarse
    /// converter yard.
    AsyncTie,
    /// Normally-open AC↔AC boundary across an open switch, `jumper=no`, or
    /// normally-open AC circuit.
    OpenTie,
    /// Frequency mismatch barrier (50 Hz vs 60 Hz) preventing synchronous coupling.
    FrequencyBarrier,
}

impl CircuitLinkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::SharedNode => "shared_node",
            Self::SubstationEndpoint => "substation_endpoint",
            Self::DcConverter => "dc_converter",
            Self::AsyncTie => "async_tie",
            Self::OpenTie => "open_tie",
            Self::FrequencyBarrier => "frequency_barrier",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "substation_endpoint" => Self::SubstationEndpoint,
            "dc_converter" => Self::DcConverter,
            "async_tie" => Self::AsyncTie,
            "open_tie" => Self::OpenTie,
            "frequency_barrier" => Self::FrequencyBarrier,
            _ => Self::SharedNode,
        }
    }

    /// True for conducting edges that couple same-domain circuits in Stage 2
    /// (synchronous AC Union-Find + min-cut seams, and DC-to-DC corridor Union-Find).
    pub fn is_conducting(self) -> bool {
        matches!(self, Self::SharedNode | Self::SubstationEndpoint)
    }

    /// True for non-conducting boundary edges (`dc_converter`, `async_tie`,
    /// `open_tie`, `frequency_barrier`).
    pub fn is_boundary(self) -> bool {
        !self.is_conducting()
    }
}

/// Physical OSM role of a substation (stable regardless of mapping detail).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubstationRole {
    /// Standard switching/transforming AC substation.
    Standard,
    /// HVDC / back-to-back / VFT converter station.
    Converter,
    /// Overhead-to-cable transition compound (passive pass-through for both AC and DC).
    Transition,
}

impl SubstationRole {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Converter => "converter",
            Self::Transition => "transition",
        }
    }
}

/// Level of OSM mapping detail governing how Stage 1 solves connectivity inside a substation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubstationDetail {
    /// Internal wiring and/or wired electrical barriers are mapped: follow OSM nodes only.
    Detailed,
    /// Polygon-only mapping without wired internal detail: apply role-specific fallback.
    Coarse,
}

impl SubstationDetail {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Detailed => "detailed",
            Self::Coarse => "coarse",
        }
    }
}

/// Optional provenance annotation on a solved substation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubstationSolverNote {
    InternalWiring,
    BarriersPresent,
    InternalWiringWithBarriers,
    FrequencyConflict,
    InferredConverter,
}

impl SubstationSolverNote {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InternalWiring => "internal_wiring",
            Self::BarriersPresent => "barriers_present",
            Self::InternalWiringWithBarriers => "internal_wiring_with_barriers",
            Self::FrequencyConflict => "frequency_conflict",
            Self::InferredConverter => "inferred_converter",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolvedSubstation {
    pub osm_type: char,
    pub osm_id: i64,
    pub role: SubstationRole,
    pub detail: SubstationDetail,
    pub note: Option<SubstationSolverNote>,
}

impl SolvedSubstation {
    /// True when this substation must stay ungridded in Stage 2 (opaque coarse
    /// converter yards and frequency-conflicted coarse substations).
    pub fn is_grid_excluded(&self) -> bool {
        (self.role == SubstationRole::Converter && self.detail == SubstationDetail::Coarse)
            || self.note == Some(SubstationSolverNote::FrequencyConflict)
    }
}

/// Contiguous 0-based inclusive vertex span `[start_idx..=end_idx]` of a
/// partially-inside bulk AC way that lies inside a `Detailed` substation polygon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SubstationBoundarySpan {
    pub sub_key: (char, i64),
    pub start_idx: usize,
    pub end_idx: usize,
    /// True when at least one interior vertex of the way within `[start_idx..=end_idx]`
    /// is a mapped `switch`, `transformer`, or `compensator` node.
    pub has_interior_equip: bool,
}

#[derive(Debug, Clone)]
pub struct LineInput {
    pub osm_id: i64,
    pub voltages: Vec<i32>,
    pub max_voltage: Option<i32>,
    pub voltage_pretty: Option<String>,
    pub freq: LineFreq,
    pub frequency_raw: Option<String>,
    pub non_bridging_reason: Option<NonBridgingReason>,
    pub length_km: f64,
    pub lat: f64,
    pub lon: f64,
    pub bbox: [f64; 4],
    pub nodes: Vec<i64>,
    /// Set when this way is an internal way (busbar/bay or covered >=40 kV way)
    /// belonging to a substation.
    pub in_substation: Option<(char, i64)>,
    /// Spans where an otherwise external bulk AC way enters a `Detailed` substation
    /// polygon for 2+ consecutive vertices (candidate unsplit internal wiring).
    pub sub_spans: Vec<SubstationBoundarySpan>,
}

impl LineInput {
    pub fn is_dc(&self) -> bool {
        self.freq == LineFreq::Dc
    }

    pub fn is_non_bridging(&self) -> bool {
        self.non_bridging_reason.is_some()
    }
}

#[derive(Debug, Clone)]
pub struct SubstationInput {
    pub osm_type: char,
    pub osm_id: i64,
    pub name: Option<String>,
    pub max_voltage: Option<i32>,
    pub voltage_pretty: Option<String>,
    pub lat: f64,
    pub lon: f64,
    pub bbox: [f64; 4],
    pub role: SubstationRole,
    pub detail: SubstationDetail,
    pub note: Option<SubstationSolverNote>,
    /// `(way_osm_id, is_start)` for bulk AC/DC line endpoints touching this substation
    /// (`None` matches all runs of a way in unit tests).
    pub way_ends: Vec<(i64, Option<bool>)>,
}

#[derive(Debug, Clone)]
pub struct MappedCircuitInput {
    pub osm_id: i64,
    pub non_bridging_reason: Option<NonBridgingReason>,
    pub max_voltage: Option<i32>,
    pub voltage_pretty: Option<String>,
    pub freq: LineFreq,
    pub frequency_raw: Option<String>,
    /// Expanded member way IDs (including 1 level of nested child circuit relations,
    /// excluding substation/plant/equipment roles).
    pub way_ids: Vec<i64>,
    /// Explicit substation members (`role IN ('substation', 'sub_station', 'endpoint')`).
    pub substation_refs: Vec<(char, i64)>,
    /// Pre-resolved substation names from `power_point` for explicit substation members
    /// (ensures substations without a physically touching bulk line still appear in `subs`).
    pub substation_names: Vec<String>,
}

impl MappedCircuitInput {
    pub fn is_dc(&self) -> bool {
        self.freq == LineFreq::Dc
    }

    pub fn is_non_bridging(&self) -> bool {
        self.non_bridging_reason.is_some()
    }
}

/// Recorded QA boundary split (`unsplit_substation_line`) where an unmapped bulk
/// AC way entered a `Detailed` substation polygon without being split at the fence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BoundarySplit {
    pub node_id: i64,
    pub way_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolvedCircuitMember {
    pub circuit_id: i64,
    /// `'L'` for a way (or split way part), `'S'` for a substation polygon.
    pub member_kind: char,
    pub osm_type: char,
    pub osm_id: i64,
    /// `-1` for a whole way or substation; `>= 0` for a split way part.
    pub part_idx: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SolvedCircuitEdge {
    pub circuit_a: i64,
    pub circuit_b: i64,
    pub link_kind: CircuitLinkKind,
    pub via_osm_type: Option<char>,
    pub via_osm_id: i64,
    pub weight: u32,
    pub is_intertie: bool,
}

#[derive(Debug, Clone)]
pub struct SolvedCircuit {
    pub circuit_id: i64,
    pub kind: SolvedCircuitKind,
    pub non_bridging_reason: Option<NonBridgingReason>,
    /// Interior barrier OSM node ID that marked a mapped circuit non-bridging (if any).
    pub non_bridging_via_node_id: Option<i64>,
    pub substation_osm_type: Option<char>,
    pub substation_osm_id: Option<i64>,
    pub bus_index: Option<i32>,
    pub bus_count: Option<i32>,
    pub max_voltage: Option<i32>,
    pub voltage_pretty: Option<String>,
    pub freq: LineFreq,
    pub frequency_raw: Option<String>,
    pub length_km: f64,
    /// Shared-pylon de-duplicated route length (km) contributed to `power_grid_stats`.
    pub effective_km: f64,
    pub lat: f64,
    pub lon: f64,
    pub bbox: [f64; 4],
    pub substation_names: Vec<String>,
    /// Canonical anchor way OSM ID (for unnamed `#<osm_id>` grid labels).
    pub anchor_osm_id: i64,
    pub anchor_is_split: bool,
    /// Distinct way OSM IDs owned by this circuit (used for grid stats & projection).
    pub way_ids: Vec<i64>,
    pub anomalies: Vec<BoundarySplit>,
}

impl SolvedCircuit {
    pub fn is_dc(&self) -> bool {
        self.freq == LineFreq::Dc
    }

    pub fn is_non_bridging(&self) -> bool {
        self.non_bridging_reason.is_some()
    }

    pub fn is_active_dc(&self) -> bool {
        self.is_dc() && !self.is_non_bridging()
    }

    /// Whether this circuit participates in Stage 2 synchronous AC grid Union-Find.
    pub fn is_active_ac(&self) -> bool {
        if self.is_non_bridging()
            || matches!(
                self.freq,
                LineFreq::Dc | LineFreq::Traction | LineFreq::Mixed
            )
        {
            return false;
        }
        self.kind.is_substation_bus() || self.max_voltage.is_none_or(|v| v >= CORE_MIN_VOLTAGE)
    }
}

/// One unblocked contiguous vertex slice `[start..end)` along a `LineInput`,
/// with exact 0-based inclusive geometry slice `[geom_start..=geom_end]` for
/// `power_grid_line_split` materialization.
#[derive(Debug, Clone)]
pub struct WayRun {
    pub line_idx: usize,
    pub run_idx: usize,
    pub start: usize,
    pub end: usize,
    pub geom_start: usize,
    pub geom_end: usize,
    pub is_start: bool,
    pub is_end: bool,
    pub in_substation: Option<(char, i64)>,
    pub circuit_id: Option<i64>,
}

#[derive(Debug, Clone)]
pub struct CircuitSolveOutput {
    pub circuits: Vec<SolvedCircuit>,
    pub members: Vec<SolvedCircuitMember>,
    pub edges: Vec<SolvedCircuitEdge>,
    pub substations: Vec<SolvedSubstation>,
    /// Per-line unblocked runs for unmapped ways split by interior barriers.
    pub line_runs: Vec<(usize, usize)>,
    pub line_run_range: Vec<(usize, usize)>,
    /// For each unmapped run index `0..run_circuits.len()`, the `circuit_id` that owns it.
    pub run_circuits: Vec<Option<i64>>,
    /// For each line index, the `circuit_id`s covering it when unsplit (mapped or synthetic).
    pub line_circuits: Vec<Vec<i64>>,
    pub freq_blocked_nodes: usize,
    pub freq_blocked_subs: usize,
    pub multi_circuit_ways: usize,
    pub open_circuit_ways: usize,
    pub circuit_partitioned_nodes: usize,
}
