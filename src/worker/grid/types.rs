use std::collections::HashMap;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BarrierKind {
    Switch,
    JumperNo,
    Converter,
    OpaqueConverterYard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

    pub fn from_barrier(kind: BarrierKind) -> Self {
        match kind {
            BarrierKind::Switch => Self::InteriorSwitch,
            BarrierKind::JumperNo => Self::InteriorJumperNo,
            BarrierKind::Converter | BarrierKind::OpaqueConverterYard => Self::InteriorConverter,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubstationModeReason {
    InternalWiring,
    BarriersPresent,
    InternalWiringWithBarriers,
    NoInternalWiring,
}

impl SubstationModeReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InternalWiring => "internal_wiring",
            Self::BarriersPresent => "barriers_present",
            Self::InternalWiringWithBarriers => "internal_wiring_with_barriers",
            Self::NoInternalWiring => "no_internal_wiring",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CircuitLinkKind {
    // Conducting edges (couple same-domain circuits in Stage 2)
    SharedNode,
    SubstationEndpoint,
    UnmarkedCrossing,
    VoltageMismatch,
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
            Self::UnmarkedCrossing => "unmarked_crossing",
            Self::VoltageMismatch => "voltage_mismatch",
            Self::DcConverter => "dc_converter",
            Self::AsyncTie => "async_tie",
            Self::OpenTie => "open_tie",
            Self::FrequencyBarrier => "frequency_barrier",
        }
    }

    pub fn from_db_str(s: &str) -> Self {
        match s {
            "substation_endpoint" => Self::SubstationEndpoint,
            "unmarked_crossing" => Self::UnmarkedCrossing,
            "voltage_mismatch" => Self::VoltageMismatch,
            "dc_converter" => Self::DcConverter,
            "async_tie" => Self::AsyncTie,
            "open_tie" | "tie" => Self::OpenTie,
            "frequency_barrier" => Self::FrequencyBarrier,
            _ => Self::SharedNode,
        }
    }

    /// True for conducting edges that couple same-domain circuits in Stage 2
    /// (synchronous AC Union-Find + min-cut seams, and DC-to-DC corridor Union-Find).
    pub fn is_conducting(self) -> bool {
        matches!(
            self,
            Self::SharedNode
                | Self::SubstationEndpoint
                | Self::UnmarkedCrossing
                | Self::VoltageMismatch
        )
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
    pub is_dc: bool,
    pub normally_open: bool,
    pub is_switchable: bool,
    pub line_subtype: Option<String>,
    pub operator: Option<String>,
    pub length_km: f64,
    pub lat: f64,
    pub lon: f64,
    pub bbox: [f64; 4],
    pub nodes: Vec<i64>,
    /// Set when this way is an internal way (busbar/bay or covered >=40 kV way)
    /// belonging to a finely mapped substation.
    pub in_substation: Option<(char, i64)>,
    /// Spans where an otherwise external bulk AC way enters a `Detailed` substation
    /// polygon for 2+ consecutive vertices (candidate unsplit internal wiring).
    pub sub_spans: Vec<SubstationBoundarySpan>,
}

impl LineInput {
    /// True when the line's raw OSM tags mark it non-bridging for grid solving
    /// (`normally_open=yes` or `transmission_system=switchable`).
    pub fn is_non_bridging(&self) -> bool {
        self.normally_open || self.is_switchable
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
    pub has_internal_wiring: bool,
    pub has_barriers: bool,
    pub inferred_converter: bool,
    /// `(way_osm_id, is_start)` for bulk AC/DC line endpoints touching this substation
    /// (`None` matches all runs of a way in unit tests).
    pub way_ends: Vec<(i64, Option<bool>)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MappedRelationKind {
    Circuit,
    Route,
}

#[derive(Debug, Clone)]
pub struct MappedCircuitInput {
    pub osm_id: i64,
    pub rel_kind: MappedRelationKind,
    pub non_bridging: bool,
    pub non_bridging_reason: Option<NonBridgingReason>,
    pub max_voltage: Option<i32>,
    pub voltage_pretty: Option<String>,
    pub freq: LineFreq,
    pub frequency_raw: Option<String>,
    pub is_dc: bool,
    /// Expanded member way IDs (including 1 level of nested child circuit relations,
    /// excluding substation/plant/equipment roles).
    pub way_ids: Vec<i64>,
    /// Explicit substation members (`role IN ('substation', 'sub_station', 'endpoint')`).
    pub substation_refs: Vec<(char, i64)>,
    /// Pre-resolved substation names from `power_point` for explicit substation members
    /// (ensures substations without a physically touching bulk line still appear in `subs`).
    pub substation_names: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AnomalyKind {
    UnmarkedCrossing,
    VoltageMismatch,
    OperatorMismatch,
    UnsplitSubstationLine,
}

impl AnomalyKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::UnmarkedCrossing => "unmarked_crossing",
            Self::VoltageMismatch => "voltage_mismatch",
            Self::OperatorMismatch => "operator_mismatch",
            Self::UnsplitSubstationLine => "unsplit_substation_line",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CircuitAnomaly {
    pub node_id: i64,
    pub kind: AnomalyKind,
    pub incident_ways: Vec<i64>,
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
    pub mode_reason: Option<SubstationModeReason>,
    pub non_bridging: bool,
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
    pub is_dc: bool,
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
    /// Way-run indices (`(line_idx, run_idx)`) belonging to this circuit (populated for
    /// synthetic circuits & fine substation buses to enable local anomaly pinpointing).
    pub way_runs: Vec<(usize, usize)>,
    pub anomalies: Vec<CircuitAnomaly>,
}

impl SolvedCircuit {
    /// Whether this circuit participates in Stage 2 synchronous AC grid Union-Find.
    pub fn is_active_ac(&self) -> bool {
        if self.non_bridging || self.is_dc {
            return false;
        }
        if matches!(
            self.freq,
            LineFreq::Dc | LineFreq::Traction | LineFreq::Mixed
        ) {
            return false;
        }
        match self.kind {
            SolvedCircuitKind::MappedCircuit | SolvedCircuitKind::SyntheticCircuit => {
                self.max_voltage.is_none_or(|v| v >= CORE_MIN_VOLTAGE)
            }
            SolvedCircuitKind::SyntheticBusFine | SolvedCircuitKind::SyntheticBusCoarse => true,
        }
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
    /// For each substation `(osm_type, osm_id)`, the active circuit IDs touching it.
    pub substation_incident_circuits: HashMap<(char, i64), Vec<i64>>,
    pub freq_blocked_nodes: usize,
    pub freq_blocked_subs: usize,
    pub multi_circuit_ways: usize,
    pub open_circuit_ways: usize,
    pub circuit_partitioned_nodes: usize,
}
