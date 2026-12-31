use super::*;

fn make_line(osm_id: i64, max_voltage: Option<i32>, nodes: &[i64]) -> LineInput {
    LineInput {
        osm_id,
        voltages: max_voltage.into_iter().collect(),
        max_voltage,
        voltage_pretty: max_voltage.map(format_voltage_pretty),
        freq: LineFreq::Hz60,
        frequency_raw: Some("60".to_owned()),
        non_bridging_reason: None,
        length_km: 15.0,
        lat: 30.65,
        lon: -97.70,
        bbox: [-97.8, 30.6, -97.6, 30.7],
        nodes: nodes.to_vec(),
        in_substation: None,
        sub_spans: Vec::new(),
    }
}

fn make_mapped(osm_id: i64, max_voltage: Option<i32>, way_ids: Vec<i64>) -> MappedCircuitInput {
    MappedCircuitInput {
        osm_id,
        non_bridging_reason: None,
        max_voltage,
        voltage_pretty: max_voltage.map(format_voltage_pretty),
        freq: LineFreq::Hz60,
        frequency_raw: Some("60".to_owned()),
        way_ids,
        substation_refs: vec![],
        substation_names: vec![],
    }
}

#[test]
fn synthetic_ids_are_negative_deterministic_and_js_safe() {
    let a = synthetic_circuit_id(SyntheticIdTag::SyntheticCircuit, 'W', 123_456_789, 0);
    let b = synthetic_circuit_id(SyntheticIdTag::SyntheticCircuit, 'W', 123_456_789, 0);
    let c = synthetic_circuit_id(SyntheticIdTag::SyntheticCircuit, 'W', 123_456_789, 1);
    let d = synthetic_circuit_id(SyntheticIdTag::CoarseBus, 'W', 123_456_789, 0);
    assert_eq!(a, b);
    assert_ne!(a, c);
    assert_ne!(a, d);
    assert!(a < 0 && c < 0 && d < 0);
    let max_safe = (1_i64 << 53) - 1;
    assert!(a.abs() <= max_safe);
    assert!(c.abs() <= max_safe);
    assert!(d.abs() <= max_safe);
}

#[test]
fn mapped_circuit_interior_barrier_marks_whole_circuit_open_while_endpoint_barrier_keeps_it_closed()
{
    let lines = vec![
        make_line(10, Some(345_000), &[1, 900, 2]),
        make_line(20, Some(345_000), &[10, 11]),
        make_line(21, Some(345_000), &[11, 901]),
        make_line(22, Some(345_000), &[901, 12]),
    ];
    let blocked = HashMap::from([(900, BarrierKind::Switch), (901, BarrierKind::Switch)]);
    let mapped = vec![
        make_mapped(1001, Some(345_000), vec![10]),
        make_mapped(1002, Some(345_000), vec![20, 21]),
    ];

    let out = solve_circuits(&lines, &blocked, &HashSet::new(), &[], &mapped);
    let c1001 = out.circuits.iter().find(|c| c.circuit_id == 1001).unwrap();
    assert!(c1001.is_non_bridging());
    assert_eq!(
        c1001.non_bridging_reason,
        Some(NonBridgingReason::InteriorSwitch)
    );
    assert!(!c1001.is_active_ac());

    let c1002 = out.circuits.iter().find(|c| c.circuit_id == 1002).unwrap();
    assert!(!c1002.is_non_bridging());
    assert_eq!(c1002.non_bridging_reason, None);
    assert!(c1002.is_active_ac());
    assert!(
        out.edges.iter().all(|e| !e.link_kind.is_conducting()),
        "endpoint switch must block conducting AC edges"
    );
    assert!(
        out.edges
            .iter()
            .any(|e| e.link_kind == CircuitLinkKind::OpenTie && e.via_osm_id == 901),
        "open switch 901 should emit a non-conducting OpenTie edge"
    );
}

#[test]
fn mapped_circuit_with_osm_gap_and_endpoint_switch_or_terminal_opaque_converter_stays_closed() {
    // 1. Pre-existing OSM gap (node 11 != node 20) + endpoint switch at node 901:
    //    must NOT falsely blame endpoint switch 901 as an interior barrier.
    let lines = vec![
        make_line(1, Some(230_000), &[10, 11]),
        make_line(2, Some(230_000), &[20, 901]),
        // 2. Mapped AC way terminating inside an opaque converter yard (nodes 30, 31 are
        //    OpaqueConverterYard): terminal suffix must NOT mark the circuit open.
        make_line(3, Some(230_000), &[28, 29, 30, 31]),
        // 3. Mapped AC way passing *through* an opaque converter yard (unblocked on both sides):
        //    MUST be marked non_bridging (InteriorConverter).
        make_line(4, Some(230_000), &[40, 41, 42, 43]),
    ];
    let blocked = HashMap::from([
        (901, BarrierKind::Switch),
        (30, BarrierKind::OpaqueConverterYard),
        (31, BarrierKind::OpaqueConverterYard),
        (41, BarrierKind::OpaqueConverterYard),
        (42, BarrierKind::OpaqueConverterYard),
    ]);
    let mapped = vec![
        make_mapped(2001, Some(230_000), vec![1, 2]),
        make_mapped(2002, Some(230_000), vec![3]),
        make_mapped(2003, Some(230_000), vec![4]),
    ];

    let out = solve_circuits(&lines, &blocked, &HashSet::new(), &[], &mapped);
    let c2001 = out.circuits.iter().find(|c| c.circuit_id == 2001).unwrap();
    assert!(
        c2001.is_active_ac(),
        "endpoint switch on gapped mapped circuit must not falsely mark it non_bridging"
    );
    let c2002 = out.circuits.iter().find(|c| c.circuit_id == 2002).unwrap();
    assert!(
        c2002.is_active_ac(),
        "terminal OpaqueConverterYard suffix must not mark mapped AC circuit open"
    );
    let c2003 = out.circuits.iter().find(|c| c.circuit_id == 2003).unwrap();
    assert!(c2003.is_non_bridging());
    assert_eq!(
        c2003.non_bridging_reason,
        Some(NonBridgingReason::InteriorConverter)
    );
}

#[test]
fn mapped_circuit_without_relation_voltage_takes_max_across_member_ways() {
    let lines = vec![
        make_line(10, Some(115_000), &[1, 2]),
        make_line(11, Some(345_000), &[2, 3]),
        make_line(12, Some(230_000), &[3, 4]),
    ];
    let mapped = vec![make_mapped(3001, None, vec![10, 11, 12])];

    let out = solve_circuits(&lines, &HashMap::new(), &HashSet::new(), &[], &mapped);
    let c = out.circuits.iter().find(|c| c.circuit_id == 3001).unwrap();
    assert_eq!(c.max_voltage, Some(345_000));
    assert_eq!(c.voltage_pretty.as_deref(), Some("345 kV; 230 kV; 115 kV"));
}

#[test]
fn fine_substation_splits_busbar_at_open_breaker_into_two_buses_and_coarse_substation_bridges() {
    let mut busbar = make_line(100, None, &[10, 11, 900, 12, 13]);
    busbar.in_substation = Some(('W', 5000));

    let lines = vec![
        busbar,
        make_line(101, Some(138_000), &[1, 10]),
        make_line(102, Some(138_000), &[13, 2]),
        make_line(201, Some(230_000), &[20, 21]),
        make_line(202, Some(230_000), &[22, 23]),
    ];
    let blocked = HashMap::from([(900, BarrierKind::Switch)]);
    let subs = vec![
        SubstationInput {
            osm_type: 'W',
            osm_id: 5000,
            name: Some("Fine Yard".to_owned()),
            max_voltage: Some(138_000),
            voltage_pretty: Some("138 kV".to_owned()),
            lat: 30.65,
            lon: -97.70,
            bbox: [-97.71, 30.64, -97.69, 30.66],
            role: SubstationRole::Standard,
            detail: SubstationDetail::Detailed,
            note: Some(SubstationSolverNote::InternalWiringWithBarriers),
            way_ends: vec![(101, Some(false)), (102, Some(true))],
        },
        SubstationInput {
            osm_type: 'W',
            osm_id: 6000,
            name: Some("Coarse Yard".to_owned()),
            max_voltage: Some(230_000),
            voltage_pretty: Some("230 kV".to_owned()),
            lat: 30.70,
            lon: -97.60,
            bbox: [-97.61, 30.69, -97.59, 30.71],
            role: SubstationRole::Standard,
            detail: SubstationDetail::Coarse,
            note: None,
            way_ends: vec![(201, Some(false)), (202, Some(true))],
        },
    ];

    let out = solve_circuits(&lines, &blocked, &HashSet::new(), &subs, &[]);

    let fine_buses: Vec<&SolvedCircuit> = out
        .circuits
        .iter()
        .filter(|c| c.kind == SolvedCircuitKind::InternalPathDetailed)
        .collect();
    assert_eq!(fine_buses.len(), 2);
    assert_eq!(fine_buses[0].bus_index, Some(1));
    assert_eq!(fine_buses[0].bus_count, Some(2));
    assert_eq!(fine_buses[1].bus_index, Some(2));
    assert_eq!(fine_buses[1].bus_count, Some(2));

    let s5000 = out.substations.iter().find(|s| s.osm_id == 5000).unwrap();
    assert_eq!(
        s5000.note,
        Some(SubstationSolverNote::InternalWiringWithBarriers)
    );

    let coarse_buses: Vec<&SolvedCircuit> = out
        .circuits
        .iter()
        .filter(|c| c.kind == SolvedCircuitKind::InternalPathCoarse)
        .collect();
    assert_eq!(coarse_buses.len(), 1);
    let coarse_edges: Vec<&SolvedCircuitEdge> = out
        .edges
        .iter()
        .filter(|e| {
            e.link_kind == CircuitLinkKind::SubstationEndpoint
                && (e.circuit_a == coarse_buses[0].circuit_id
                    || e.circuit_b == coarse_buses[0].circuit_id)
        })
        .collect();
    assert_eq!(coarse_edges.len(), 2);
    let mut coarse_vias: Vec<(Option<char>, i64)> = coarse_edges
        .iter()
        .map(|e| (e.via_osm_type, e.via_osm_id))
        .collect();
    coarse_vias.sort_unstable();
    assert_eq!(coarse_vias, vec![(Some('N'), 21), (Some('N'), 22)]);
}

#[test]
fn coarse_substation_suppresses_redundant_shared_node_bypass_edge() {
    let lines = vec![
        make_line(1, Some(230_000), &[10, 50]),
        make_line(2, Some(230_000), &[50, 20]),
    ];
    let subs = vec![SubstationInput {
        osm_type: 'W',
        osm_id: 7000,
        name: Some("Hub Sub".to_owned()),
        max_voltage: Some(230_000),
        voltage_pretty: Some("230 kV".to_owned()),
        lat: 30.65,
        lon: -97.70,
        bbox: [-97.71, 30.64, -97.69, 30.66],
        role: SubstationRole::Standard,
        detail: SubstationDetail::Coarse,
        note: None,
        way_ends: vec![(1, Some(false)), (2, Some(true))],
    }];

    let out = solve_circuits(&lines, &HashMap::new(), &HashSet::new(), &subs, &[]);
    assert_eq!(
        out.circuits
            .iter()
            .filter(|c| c.kind == SolvedCircuitKind::SyntheticCircuit)
            .count(),
        2
    );
    assert_eq!(
        out.circuits
            .iter()
            .filter(|c| c.kind == SolvedCircuitKind::InternalPathCoarse)
            .count(),
        1
    );
    assert!(
        out.edges
            .iter()
            .all(|e| e.link_kind == CircuitLinkKind::SubstationEndpoint),
        "expected only SubstationEndpoint edges through coarse bus, got {:?}",
        out.edges
    );
    assert_eq!(out.edges.len(), 2);
}

#[test]
fn covered_internal_way_inside_coarse_substation_is_absorbed_with_consistent_members_and_km() {
    let mut internal_loop = make_line(1393, Some(345_000), &[11, 20, 12]);
    internal_loop.in_substation = Some(('W', 5179));
    internal_loop.length_km = 0.4;
    let ext_345 = make_line(6110, Some(345_000), &[10, 20, 30]);
    let ext_230 = make_line(5179, Some(230_000), &[40, 10]);

    let subs = vec![SubstationInput {
        osm_type: 'W',
        osm_id: 5179,
        name: Some("Transformer Yard".to_owned()),
        max_voltage: Some(345_000),
        voltage_pretty: Some("345 kV; 230 kV".to_owned()),
        lat: 45.66,
        lon: -122.655,
        bbox: [-122.656, 45.659, -122.655, 45.660],
        role: SubstationRole::Standard,
        detail: SubstationDetail::Coarse,
        note: None,
        way_ends: vec![
            (6110, Some(true)),
            (5179, Some(false)),
            (1393, Some(true)),
            (1393, Some(false)),
        ],
    }];

    let out = solve_circuits(
        &[internal_loop, ext_345, ext_230],
        &HashMap::new(),
        &HashSet::new(),
        &subs,
        &[],
    );

    let ext_links: Vec<&SolvedCircuit> = out
        .circuits
        .iter()
        .filter(|c| c.kind == SolvedCircuitKind::SyntheticCircuit)
        .collect();
    assert_eq!(ext_links.len(), 2);
    assert!(ext_links.iter().all(|c| !c.way_ids.contains(&1393)));

    let coarse = out
        .circuits
        .iter()
        .find(|c| c.kind == SolvedCircuitKind::InternalPathCoarse)
        .expect("expected coarse bus");
    assert_eq!(coarse.way_ids, vec![1393]);
    assert!((coarse.length_km - 0.4).abs() < 1e-6);
    assert!((coarse.effective_km - 0.4).abs() < 1e-6);
    // Way 1393 must appear exactly ONCE in `out.members` (no duplicate `'L'` rows).
    let l_members: Vec<&SolvedCircuitMember> = out
        .members
        .iter()
        .filter(|m| m.member_kind == 'L' && m.osm_id == 1393)
        .collect();
    assert_eq!(l_members.len(), 1);
    assert_eq!(l_members[0].circuit_id, coarse.circuit_id);
    assert_eq!(l_members[0].part_idx, -1);

    assert!(
        out.edges
            .iter()
            .all(|e| e.link_kind == CircuitLinkKind::SubstationEndpoint),
        "expected only SubstationEndpoint edges, got {:?}",
        out.edges
    );
    assert_eq!(out.edges.len(), 2);
}

#[test]
fn fine_bus_and_synthetic_circuit_report_all_distinct_voltages_descending() {
    let mut bus_345 = make_line(100, Some(345_000), &[10, 11]);
    bus_345.in_substation = Some(('R', 9001));

    let mut bay_multi = make_line(101, Some(230_000), &[11, 12]);
    bay_multi.voltages = vec![230_000, 115_000];
    bay_multi.in_substation = Some(('R', 9001));

    let mut ext_a = make_line(201, Some(230_000), &[20, 21]);
    ext_a.voltages = vec![230_000];
    let mut ext_b = make_line(202, Some(115_000), &[21, 22]);
    ext_b.voltages = vec![115_000];

    let subs = vec![SubstationInput {
        osm_type: 'R',
        osm_id: 9001,
        name: Some("Multi-Voltage Sub".to_owned()),
        max_voltage: Some(345_000),
        voltage_pretty: Some("345 kV; 230 kV; 115 kV".to_owned()),
        lat: 47.92,
        lon: -122.10,
        bbox: [-122.11, 47.91, -122.09, 47.93],
        role: SubstationRole::Standard,
        detail: SubstationDetail::Detailed,
        note: Some(SubstationSolverNote::InternalWiring),
        way_ends: vec![],
    }];

    let out = solve_circuits(
        &[bus_345, bay_multi, ext_a, ext_b],
        &HashMap::new(),
        &HashSet::new(),
        &subs,
        &[],
    );

    let bus = out
        .circuits
        .iter()
        .find(|c| c.kind == SolvedCircuitKind::InternalPathDetailed)
        .expect("expected 1 fine bus");
    assert_eq!(bus.max_voltage, Some(345_000));
    assert_eq!(
        bus.voltage_pretty.as_deref(),
        Some("345 kV; 230 kV; 115 kV")
    );

    let ext = out
        .circuits
        .iter()
        .find(|c| c.kind == SolvedCircuitKind::SyntheticCircuit)
        .expect("expected 1 synthetic circuit");
    assert_eq!(ext.max_voltage, Some(230_000));
    assert_eq!(ext.voltage_pretty.as_deref(), Some("230 kV; 115 kV"));
}

#[test]
fn emits_substation_provenance_frequency_barriers_open_synthetic_circuits_and_no_dc_transition_bridging()
 {
    let mut l50 = make_line(1, Some(500_000), &[10, 11]);
    l50.freq = LineFreq::Hz50;
    l50.frequency_raw = Some("50".to_owned());

    let mut l60 = make_line(2, Some(500_000), &[11, 12]);
    l60.freq = LineFreq::Hz60;
    l60.frequency_raw = Some("60".to_owned());

    let mut open_tie = make_line(3, Some(500_000), &[12, 13]);
    open_tie.non_bridging_reason = Some(NonBridgingReason::TaggedOpen);

    let l60_b = make_line(4, Some(500_000), &[13, 14]);

    let mut dc_a = make_line(5, Some(500_000), &[100, 101]);
    dc_a.freq = LineFreq::Dc;
    let mut dc_b = make_line(6, Some(500_000), &[102, 103]);
    dc_b.freq = LineFreq::Dc;

    let subs = vec![
        SubstationInput {
            osm_type: 'W',
            osm_id: 7001,
            name: Some("50/60 Border".to_owned()),
            max_voltage: Some(500_000),
            voltage_pretty: Some("500 kV".to_owned()),
            lat: 35.0,
            lon: 138.0,
            bbox: [137.9, 34.9, 138.1, 35.1],
            role: SubstationRole::Standard,
            detail: SubstationDetail::Coarse,
            note: None,
            way_ends: vec![(1, Some(false)), (2, Some(true))],
        },
        SubstationInput {
            osm_type: 'W',
            osm_id: 7002,
            name: Some("Cable Transition".to_owned()),
            max_voltage: Some(500_000),
            voltage_pretty: Some("500 kV".to_owned()),
            lat: 45.0,
            lon: -72.0,
            bbox: [-72.1, 44.9, -71.9, 45.1],
            role: SubstationRole::Transition,
            detail: SubstationDetail::Coarse,
            note: None,
            way_ends: vec![(5, Some(false)), (6, Some(true))],
        },
    ];

    let out = solve_circuits(
        &[l50, l60, open_tie, l60_b, dc_a, dc_b],
        &HashMap::new(),
        &HashSet::new(),
        &subs,
        &[],
    );

    let s7001 = out
        .substations
        .iter()
        .find(|s| s.osm_id == 7001)
        .expect("expected SolvedSubstation for 50/60 border");
    assert_eq!(s7001.role, SubstationRole::Standard);
    assert_eq!(s7001.detail, SubstationDetail::Coarse);
    assert_eq!(s7001.note, Some(SubstationSolverNote::FrequencyConflict));

    let s7002 = out
        .substations
        .iter()
        .find(|s| s.osm_id == 7002)
        .expect("expected SolvedSubstation for transition");
    assert_eq!(s7002.role, SubstationRole::Transition);
    assert_eq!(s7002.detail, SubstationDetail::Coarse);
    assert_eq!(s7002.note, None);

    assert!(
        out.edges
            .iter()
            .any(|e| e.link_kind == CircuitLinkKind::FrequencyBarrier && e.via_osm_id == 7001),
        "coarse 50/60 Hz substation must emit FrequencyBarrier edge"
    );
    assert!(
        out.edges
            .iter()
            .any(|e| e.link_kind == CircuitLinkKind::FrequencyBarrier && e.via_osm_id == 11),
        "shared 50/60 Hz node must emit FrequencyBarrier edge"
    );

    let open_c = out
        .circuits
        .iter()
        .find(|c| c.way_ids == vec![3])
        .expect("expected open synthetic circuit for normally_open way 3");
    assert!(open_c.is_non_bridging());
    assert_eq!(
        open_c.non_bridging_reason,
        Some(NonBridgingReason::TaggedOpen)
    );
    assert_eq!(
        out.edges
            .iter()
            .filter(|e| e.link_kind == CircuitLinkKind::OpenTie
                && (e.circuit_a == open_c.circuit_id || e.circuit_b == open_c.circuit_id))
            .count(),
        2,
        "open synthetic circuit must emit OpenTie edges on both ends"
    );

    assert!(
        !out.edges.iter().any(|e| e.via_osm_id == 7002),
        "Transition substation must be pass-through only (no spatial DC bridging)"
    );
}

#[test]
fn mapped_circuit_propagates_single_circuit_open_and_switchable_ways_without_opening_shared_pylons()
{
    let mut open_way = make_line(10, Some(69_000), &[1, 2]);
    open_way.non_bridging_reason = Some(NonBridgingReason::TaggedOpen);

    let mut switchable_way = make_line(20, Some(345_000), &[3, 4]);
    switchable_way.non_bridging_reason = Some(NonBridgingReason::TaggedSwitchable);

    let mut shared_open = make_line(30, Some(230_000), &[5, 6]);
    shared_open.non_bridging_reason = Some(NonBridgingReason::TaggedOpen);

    let mapped = vec![
        make_mapped(8756002, Some(69_000), vec![10]),
        make_mapped(13038634, Some(345_000), vec![20]),
        make_mapped(99001, Some(230_000), vec![30]),
        make_mapped(99002, Some(230_000), vec![30]),
    ];

    let out = solve_circuits(
        &[open_way, switchable_way, shared_open],
        &HashMap::new(),
        &HashSet::new(),
        &[],
        &mapped,
    );

    let c_open = out
        .circuits
        .iter()
        .find(|c| c.circuit_id == 8756002)
        .unwrap();
    assert!(c_open.is_non_bridging());
    assert_eq!(
        c_open.non_bridging_reason,
        Some(NonBridgingReason::TaggedOpen)
    );
    assert!(!c_open.is_active_ac());

    let c_sw = out
        .circuits
        .iter()
        .find(|c| c.circuit_id == 13038634)
        .unwrap();
    assert!(c_sw.is_non_bridging());
    assert_eq!(
        c_sw.non_bridging_reason,
        Some(NonBridgingReason::TaggedSwitchable)
    );
    assert!(!c_sw.is_active_ac());

    assert!(
        out.circuits
            .iter()
            .find(|c| c.circuit_id == 99001)
            .unwrap()
            .is_active_ac()
    );
    assert!(
        out.circuits
            .iter()
            .find(|c| c.circuit_id == 99002)
            .unwrap()
            .is_active_ac()
    );
}

#[test]
fn unsplit_line_entering_detailed_substation_splits_and_records_boundary_split() {
    let sub_key = ('W', 51799304);
    let mut unsplit = make_line(101, Some(230_000), &[1, 2, 3, 4, 5, 6]);
    unsplit.length_km = 10.0;
    unsplit.sub_spans = vec![SubstationBoundarySpan {
        sub_key,
        start_idx: 2,
        end_idx: 5,
        has_interior_equip: true,
    }];

    let mut covered_bay = make_line(102, Some(230_000), &[4, 7]);
    covered_bay.in_substation = Some(sub_key);

    let mut normal_in = make_line(103, Some(230_000), &[10, 11, 7]);
    normal_in.sub_spans = vec![SubstationBoundarySpan {
        sub_key,
        start_idx: 1,
        end_idx: 2,
        has_interior_equip: false,
    }];

    let mut flyover = make_line(104, Some(230_000), &[20, 21, 22, 23]);
    flyover.sub_spans = vec![SubstationBoundarySpan {
        sub_key,
        start_idx: 1,
        end_idx: 2,
        has_interior_equip: false,
    }];

    let sub = SubstationInput {
        osm_type: 'W',
        osm_id: 51799304,
        name: Some("Ross Substation".to_owned()),
        max_voltage: Some(230_000),
        voltage_pretty: Some("230 kV".to_owned()),
        lat: 45.66,
        lon: -122.66,
        bbox: [-122.67, 45.65, -122.65, 45.67],
        role: SubstationRole::Standard,
        detail: SubstationDetail::Detailed,
        note: Some(SubstationSolverNote::InternalWiring),
        way_ends: vec![(101, Some(false)), (103, Some(false))],
    };

    let out = solve_circuits(
        &[unsplit, covered_bay, normal_in, flyover],
        &HashMap::new(),
        &HashSet::new(),
        &[sub],
        &[],
    );

    let (rs, re) = out.line_run_range[0];
    assert_eq!(re - rs, 2);
    assert_eq!(&out.line_runs[rs..re], &[(0, 2), (2, 5)]);

    let sections: Vec<&SolvedCircuit> = out
        .circuits
        .iter()
        .filter(|c| c.kind == SolvedCircuitKind::InternalPathDetailed)
        .collect();
    assert_eq!(sections.len(), 1);
    assert!(sections[0].notes.contains(&CircuitNote {
        kind: CircuitNoteKind::BoundarySplit,
        node_id: 3,
        way_id: 101
    }));

    let ext_cid = out.run_circuits[rs].expect("external run circuit");
    let ext_c = out
        .circuits
        .iter()
        .find(|c| c.circuit_id == ext_cid)
        .unwrap();
    assert_eq!(ext_c.kind, SolvedCircuitKind::SyntheticCircuit);
    assert!(
        ext_c
            .substation_names
            .contains(&"Ross Substation".to_owned())
    );
    assert!(ext_c.notes.contains(&CircuitNote {
        kind: CircuitNoteKind::BoundarySplit,
        node_id: 3,
        way_id: 101
    }));

    assert_eq!(out.line_run_range[2].1 - out.line_run_range[2].0, 1);
    assert_eq!(out.line_run_range[3].1 - out.line_run_range[3].0, 1);
}

#[test]
fn corouted_mapped_ac_and_dc_pylon_emits_edges_for_both_domains() {
    // Way 50 carries BOTH mapped AC circuit 101 AND mapped DC circuit 102 (hybrid AC/DC pylon).
    // Way 51 continues AC circuit 103 from node 2; way 52 continues DC circuit 104 from node 2.
    let hybrid_way = make_line(50, Some(380_000), &[1, 2]);
    let ac_cont = make_line(51, Some(380_000), &[2, 3]);
    let mut dc_cont = make_line(52, Some(380_000), &[2, 4]);
    dc_cont.freq = LineFreq::Dc;

    let mut dc_mapped_102 = make_mapped(102, Some(380_000), vec![50]);
    dc_mapped_102.freq = LineFreq::Dc;
    let mut dc_mapped_104 = make_mapped(104, Some(380_000), vec![52]);
    dc_mapped_104.freq = LineFreq::Dc;

    let mapped = vec![
        make_mapped(101, Some(380_000), vec![50]),
        dc_mapped_102,
        make_mapped(103, Some(380_000), vec![51]),
        dc_mapped_104,
    ];

    let out = solve_circuits(
        &[hybrid_way, ac_cont, dc_cont],
        &HashMap::new(),
        &HashSet::new(),
        &[],
        &mapped,
    );
    assert!(
        out.edges
            .iter()
            .any(|e| e.circuit_a == 101 && e.circuit_b == 103 && e.link_kind.is_conducting()),
        "hybrid pylon AC circuit 101 must link to AC circuit 103: {:?}",
        out.edges
    );
    assert!(
        out.edges
            .iter()
            .any(|e| e.circuit_a == 102 && e.circuit_b == 104 && e.link_kind.is_conducting()),
        "hybrid pylon DC circuit 102 must link to DC circuit 104: {:?}",
        out.edges
    );
}

#[test]
fn detailed_converter_station_does_not_emit_cartesian_polygon_dc_converter_edges() {
    // Detailed converter station has 2 isolated AC buses (bus A wired to converter node 900,
    // bus B completely unrelated) and DC way 300 wired to converter node 900.
    // Pass 7 must only emit the node-level DcConverter edge (DC <-> bus A), NOT a polygon-level
    // DcConverter edge to unrelated bus B!
    let mut bus_a = make_line(100, Some(345_000), &[10, 900]);
    bus_a.in_substation = Some(('W', 8000));

    let mut bus_b = make_line(101, Some(345_000), &[20, 21]);
    bus_b.in_substation = Some(('W', 8000));

    let mut dc_way = make_line(300, Some(500_000), &[900, 30]);
    dc_way.freq = LineFreq::Dc;

    let blocked = HashMap::from([(900, BarrierKind::Converter)]);
    let sub = SubstationInput {
        osm_type: 'W',
        osm_id: 8000,
        name: Some("Detailed Converter".to_owned()),
        max_voltage: Some(500_000),
        voltage_pretty: Some("500 kV".to_owned()),
        lat: 45.0,
        lon: -73.0,
        bbox: [-73.1, 44.9, -72.9, 45.1],
        role: SubstationRole::Converter,
        detail: SubstationDetail::Detailed,
        note: Some(SubstationSolverNote::InternalWiringWithBarriers),
        way_ends: vec![(300, Some(true))],
    };

    let out = solve_circuits(
        &[bus_a, bus_b, dc_way],
        &blocked,
        &HashSet::new(),
        &[sub],
        &[],
    );
    let dc_edges: Vec<&SolvedCircuitEdge> = out
        .edges
        .iter()
        .filter(|e| e.link_kind == CircuitLinkKind::DcConverter)
        .collect();
    assert_eq!(
        dc_edges.len(),
        1,
        "expected only 1 exact node-level DcConverter edge, got {dc_edges:?}"
    );
    assert_eq!(dc_edges[0].via_osm_type, Some('N'));
    assert_eq!(dc_edges[0].via_osm_id, 900);
}

#[test]
fn shared_node_star_hub_prefers_mapped_circuit_over_negative_synthetic_id() {
    // Two positive MappedCircuits (1001, 1002) and one negative SyntheticCircuit (way 30)
    // meet at shared node 50. The hub must be MappedCircuit 1001 (not the negative synthetic ID),
    // so 1001<->1002 gets a direct edge.
    let lines = vec![
        make_line(10, Some(345_000), &[1, 50]),
        make_line(20, Some(345_000), &[2, 50]),
        make_line(30, Some(345_000), &[3, 50]),
    ];
    let mapped = vec![
        make_mapped(1001, Some(345_000), vec![10]),
        make_mapped(1002, Some(345_000), vec![20]),
    ];

    let out = solve_circuits(&lines, &HashMap::new(), &HashSet::new(), &[], &mapped);
    let syn_cid = out
        .circuits
        .iter()
        .find(|c| c.kind == SolvedCircuitKind::SyntheticCircuit)
        .unwrap()
        .circuit_id;
    assert!(syn_cid < 0);

    assert!(
        out.edges
            .iter()
            .any(|e| e.circuit_a == 1001 && e.circuit_b == 1002 && e.via_osm_id == 50),
        "mapped circuits 1001 and 1002 must connect directly via hub 1001"
    );
    assert!(
        out.edges
            .iter()
            .any(|e| e.circuit_a == syn_cid && e.circuit_b == 1001 && e.via_osm_id == 50),
        "synthetic circuit must attach to mapped hub 1001"
    );
    assert!(
        !out.edges
            .iter()
            .any(|e| e.circuit_a == syn_cid && e.circuit_b == 1002),
        "synthetic circuit must not act as hub bridging mapped circuits"
    );
}

#[test]
fn coarse_substation_frequency_conflict_does_not_drop_covered_internal_ways() {
    // Coarse substation W7010 has a 50 Hz external line, a 60 Hz external line,
    // AND a covered 50 Hz internal way 300. Skipping the coarse bus due to frequency
    // conflict must still emit a SyntheticCircuit for way 300 (never orphan it).
    let mut l50 = make_line(100, Some(500_000), &[1, 10]);
    l50.freq = LineFreq::Hz50;
    l50.frequency_raw = Some("50".to_owned());

    let mut l60 = make_line(200, Some(500_000), &[20, 2]);
    l60.freq = LineFreq::Hz60;
    l60.frequency_raw = Some("60".to_owned());

    let mut covered_50 = make_line(300, Some(500_000), &[10, 11]);
    covered_50.freq = LineFreq::Hz50;
    covered_50.frequency_raw = Some("50".to_owned());
    covered_50.in_substation = Some(('W', 7010));

    let subs = vec![SubstationInput {
        osm_type: 'W',
        osm_id: 7010,
        name: Some("Border Coarse Sub".to_owned()),
        max_voltage: Some(500_000),
        voltage_pretty: Some("500 kV".to_owned()),
        lat: 35.0,
        lon: 138.0,
        bbox: [137.9, 34.9, 138.1, 35.1],
        role: SubstationRole::Standard,
        detail: SubstationDetail::Coarse,
        note: None,
        way_ends: vec![(100, Some(false)), (200, Some(true))],
    }];

    let out = solve_circuits(
        &[l50, l60, covered_50],
        &HashMap::new(),
        &HashSet::new(),
        &subs,
        &[],
    );
    assert_eq!(out.freq_blocked_subs, 1);
    let c300 = out
        .circuits
        .iter()
        .find(|c| c.way_ids.contains(&300))
        .expect("covered way 300 inside freq-conflicted coarse substation must not vanish");
    assert_eq!(c300.kind, SolvedCircuitKind::SyntheticCircuit);
    assert_eq!(c300.freq, LineFreq::Hz50);
    assert!(
        out.members
            .iter()
            .any(|m| m.member_kind == 'L' && m.osm_id == 300 && m.circuit_id == c300.circuit_id)
    );
}

#[test]
fn endpoint_substation_names_include_placeholder_only_for_multi_substation_circuits() {
    let lines = vec![
        make_line(1, Some(230_000), &[10, 11]), // Columbia <-> unnamed
        make_line(2, Some(230_000), &[20, 21]), // unnamed <-> unnamed
        make_line(3, Some(230_000), &[30, 31]), // 1 unnamed stub
        make_line(4, Some(230_000), &[40, 41]), // mapped: Columbia <-> unnamed
    ];
    let mk_sub =
        |id: i64, name: Option<&str>, way_ends: Vec<(i64, Option<bool>)>| SubstationInput {
            osm_type: 'W',
            osm_id: id,
            name: name.map(str::to_owned),
            max_voltage: Some(230_000),
            voltage_pretty: Some("230 kV".to_owned()),
            lat: 45.0,
            lon: -122.0,
            bbox: [-122.1, 44.9, -121.9, 45.1],
            role: SubstationRole::Standard,
            detail: SubstationDetail::Coarse,
            note: None,
            way_ends,
        };
    let subs = vec![
        mk_sub(100, Some("Columbia Substation"), vec![(1, Some(true))]),
        mk_sub(101, None, vec![(1, Some(false))]),
        mk_sub(102, None, vec![(2, Some(true))]),
        mk_sub(103, None, vec![(2, Some(false))]),
        mk_sub(104, None, vec![(3, Some(true))]),
    ];
    let mut mapped_4 = make_mapped(9001, Some(230_000), vec![4]);
    mapped_4.substation_refs = vec![('W', 100), ('W', 101)];
    mapped_4.substation_names = vec!["Columbia Substation".to_owned()];

    let out = solve_circuits(&lines, &HashMap::new(), &HashSet::new(), &subs, &[mapped_4]);
    let names_for = |wid: i64| -> &[String] {
        &out.circuits
            .iter()
            .find(|c| c.way_ids == vec![wid])
            .unwrap()
            .substation_names
    };
    assert_eq!(names_for(1), &["Columbia Substation", "Substation"]);
    assert_eq!(names_for(2), &["Substation", "Substation"]);
    assert!(names_for(3).is_empty());
    assert_eq!(names_for(4), &["Columbia Substation", "Substation"]);
    // Unnamed coarse bus keeps substation_names empty.
    let unnamed_bus = out
        .circuits
        .iter()
        .find(|c| c.substation_osm_id == Some(101))
        .unwrap();
    assert!(unnamed_bus.substation_names.is_empty());

    // 3+ substation collapsing rules for giant tapped circuits.
    let s = |v: &[&str]| v.iter().map(|&x| x.to_owned()).collect::<Vec<_>>();
    assert_eq!(
        collect_endpoint_substation_names(s(&[]), 2, 2),
        s(&["Substation", "Substation"])
    );
    assert_eq!(
        collect_endpoint_substation_names(s(&[]), 3, 3),
        s(&["3 substations"])
    );
    assert_eq!(
        collect_endpoint_substation_names(s(&["Beta", "Alpha"]), 3, 1),
        s(&["Alpha", "Beta", "Substation"])
    );
    assert_eq!(
        collect_endpoint_substation_names(s(&["Beta", "Alpha"]), 5, 3),
        s(&["Alpha", "Beta", "3 unnamed substations"])
    );
}

#[test]
fn pass5_never_attaches_neighbor_substation_internal_path_as_member() {
    // Statcom substation (W100) owns internal busbar way 10. Nearby yard (W200)
    // owns internal busbar way 20, and way 10 also appears in W200.way_ends
    // (simulating a wide spatial buffer catching an adjacent yard's busbar).
    let mut w10 = make_line(10, Some(138_000), &[1, 2]);
    w10.in_substation = Some(('W', 100));
    let mut w20 = make_line(20, Some(138_000), &[3, 4]);
    w20.in_substation = Some(('W', 200));

    let subs = vec![
        SubstationInput {
            osm_type: 'W',
            osm_id: 100,
            name: Some("Statcom Yard".to_owned()),
            max_voltage: Some(138_000),
            voltage_pretty: Some("138 kV".to_owned()),
            lat: 27.5687,
            lon: -99.5086,
            bbox: [-99.509, 27.568, -99.508, 27.569],
            role: SubstationRole::Standard,
            detail: SubstationDetail::Detailed,
            note: Some(SubstationSolverNote::InternalWiring),
            way_ends: vec![(10, Some(true))],
        },
        SubstationInput {
            osm_type: 'W',
            osm_id: 200,
            name: Some("VFT South Yard".to_owned()),
            max_voltage: Some(138_000),
            voltage_pretty: Some("138 kV".to_owned()),
            lat: 27.5698,
            lon: -99.5095,
            bbox: [-99.510, 27.569, -99.509, 27.571],
            role: SubstationRole::Converter,
            detail: SubstationDetail::Detailed,
            note: Some(SubstationSolverNote::InternalWiringWithBarriers),
            way_ends: vec![(20, Some(true)), (10, Some(true))],
        },
    ];

    let out = solve_circuits(&[w10, w20], &HashMap::new(), &HashSet::new(), &subs, &[]);
    let statcom_bus = out
        .circuits
        .iter()
        .find(|c| c.substation_osm_id == Some(100))
        .expect("Statcom internal path");
    let vft_members: Vec<i64> = out
        .members
        .iter()
        .filter(|m| m.member_kind == 'S' && m.osm_id == 200)
        .map(|m| m.circuit_id)
        .collect();
    assert!(
        !vft_members.contains(&statcom_bus.circuit_id),
        "VFT South Yard must not attach Statcom's internal path as an 'S' member"
    );
}
