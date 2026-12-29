#![cfg(feature = "e2e")]

use std::collections::HashMap;
use std::f64::consts::PI;

use mvt_reader::Reader;
use mvt_reader::feature::Value;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};

// Center of tests/fixtures/synthetic.osm
const FIXTURE_LAT: f64 = 49.612;
const FIXTURE_LON: f64 = 6.132;

async fn connect() -> PgPool {
    let url = std::env::var("E2E_DATABASE_URL")
        .or_else(|_| std::env::var("DATABASE_URL"))
        .expect("E2E_DATABASE_URL or DATABASE_URL must be set for E2E tests");
    PgPoolOptions::new()
        .max_connections(4)
        .connect(&url)
        .await
        .expect("failed to connect to E2E PostGIS database")
}

fn tile_coords(lat: f64, lon: f64, z: i32) -> (i32, i32) {
    let n = (1_u64 << z) as f64;
    let x = ((lon + 180.0) / 360.0 * n).floor() as i32;
    let lat_rad = lat.to_radians();
    let y = ((1.0 - (lat_rad.tan() + 1.0 / lat_rad.cos()).ln() / PI) / 2.0 * n).floor() as i32;
    (x, y)
}

async fn fetch_tile(pool: &PgPool, z: i32, x: i32, y: i32) -> Vec<u8> {
    sqlx::query_scalar("SELECT power_tile($1, $2, $3)")
        .bind(z)
        .bind(x)
        .bind(y)
        .fetch_one(pool)
        .await
        .unwrap_or_else(|e| panic!("power_tile({z}, {x}, {y}) failed: {e}"))
}

fn layer_features(mvt: &[u8], layer_name: &str) -> Vec<HashMap<String, Value>> {
    if mvt.is_empty() {
        return Vec::new();
    }
    let reader = Reader::new(mvt.to_vec()).expect("invalid MVT protobuf");
    let names = reader.get_layer_names().expect("failed to read MVT layers");
    let Some(idx) = names.iter().position(|n| n == layer_name) else {
        return Vec::new();
    };
    reader
        .get_features(idx)
        .expect("failed to decode MVT features")
        .into_iter()
        .filter_map(|f| f.properties)
        .collect()
}

fn as_int(val: Option<&Value>) -> Option<i64> {
    match val {
        Some(Value::Int(v)) => Some(*v),
        Some(Value::SInt(v)) => Some(*v),
        Some(Value::UInt(v)) => i64::try_from(*v).ok(),
        _ => None,
    }
}

fn has_int(features: &[HashMap<String, Value>], key: &str, expected: i64) -> bool {
    features
        .iter()
        .any(|props| as_int(props.get(key)) == Some(expected))
}

fn has_str(features: &[HashMap<String, Value>], key: &str, expected: &str) -> bool {
    features
        .iter()
        .any(|props| matches!(props.get(key), Some(Value::String(v)) if v == expected))
}

fn has_bool(features: &[HashMap<String, Value>], key: &str, expected: bool) -> bool {
    features
        .iter()
        .any(|props| matches!(props.get(key), Some(Value::Bool(v)) if *v == expected))
}

#[tokio::test]
async fn sqlx_migrations_succeeded() {
    let pool = connect().await;
    let row = sqlx::query(
        "SELECT count(*) AS total, count(*) FILTER (WHERE NOT success) AS failed \
         FROM _sqlx_migrations",
    )
    .fetch_one(&pool)
    .await
    .expect("query _sqlx_migrations");

    let total: i64 = row.get("total");
    let failed: i64 = row.get("failed");
    assert!(total >= 2, "expected >= 2 migrations, got {total}");
    assert_eq!(failed, 0, "expected 0 failed migrations, got {failed}");
}

#[tokio::test]
async fn lowzoom_materialized_view_populated_and_refreshable() {
    let pool = connect().await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM power_line_lowzoom")
        .fetch_one(&pool)
        .await
        .expect("count power_line_lowzoom");
    assert!(
        count >= 4,
        "expected >= 4 lowzoom rows (400kV, 115kV, 500kV DC, 40kV), got {count}"
    );

    sqlx::raw_sql("REFRESH MATERIALIZED VIEW CONCURRENTLY power_line_lowzoom;")
        .execute(&pool)
        .await
        .expect("concurrent lowzoom refresh should succeed");
}

#[tokio::test]
async fn every_polygon_has_matching_label_point() {
    let pool = connect().await;
    let total: i64 = sqlx::query_scalar("SELECT count(*) FROM power_polygon")
        .fetch_one(&pool)
        .await
        .expect("count power_polygon");
    assert!(
        total >= 3,
        "expected at least 3 fixture polygons (MultiPolygon plant + closed-way substations), got {total}"
    );

    let orphans: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM power_polygon poly \
         WHERE NOT EXISTS ( \
             SELECT 1 FROM power_point p \
             WHERE p.osm_type = poly.osm_type AND p.osm_id = poly.osm_id \
         )",
    )
    .fetch_one(&pool)
    .await
    .expect("count orphan polygons");
    assert_eq!(
        orphans, 0,
        "every power_polygon must have a matching power_point row"
    );
}

#[tokio::test]
async fn multipolygon_plant_has_centroid_and_metadata() {
    let pool = connect().await;
    let row = sqlx::query(
        "SELECT kind, name, capacity, capacity_pretty, fuel, operator, start_date, \
                refs->>'US:EIA' AS eia_ref, \
                ST_X(ST_Transform(geom, 4326)) AS lon, \
                ST_Y(ST_Transform(geom, 4326)) AS lat \
         FROM power_point \
         WHERE osm_type = 'R' AND osm_id = 1001",
    )
    .fetch_one(&pool)
    .await
    .expect("MultiPolygon plant R1001 must exist in power_point");

    assert_eq!(row.get::<String, _>("kind"), "plant");
    assert_eq!(row.get::<String, _>("name"), "Horizon Solar Fixture");
    assert_eq!(row.get::<i64, _>("capacity"), 200_000_000);
    assert_eq!(row.get::<String, _>("capacity_pretty"), "200 MW");
    assert_eq!(row.get::<String, _>("fuel"), "solar");
    assert_eq!(row.get::<String, _>("operator"), "Test Power LLC");
    assert_eq!(row.get::<String, _>("start_date"), "2021");
    assert_eq!(row.get::<String, _>("eia_ref"), "65308");

    let lon: f64 = row.get("lon");
    let lat: f64 = row.get("lat");
    assert!(
        (6.127..=6.131).contains(&lon) && (49.607..=49.612).contains(&lat),
        "expected centroid centered among the 3 parcels, got ({lat}, {lon})"
    );
}

#[tokio::test]
async fn site_relation_and_closed_way_substation_imported() {
    let pool = connect().await;

    let site = sqlx::query(
        "SELECT kind, name, capacity, fuel FROM power_point WHERE osm_type = 'R' AND osm_id = 1002",
    )
    .fetch_one(&pool)
    .await
    .expect("type=site plant R1002 must exist in power_point");
    assert_eq!(site.get::<String, _>("kind"), "plant");
    assert_eq!(site.get::<String, _>("name"), "Test Site Plant");
    assert_eq!(site.get::<i64, _>("capacity"), 500_000_000);
    assert_eq!(site.get::<String, _>("fuel"), "wind");

    let sub = sqlx::query(
        "SELECT kind, name, max_voltage, location, start_date \
         FROM power_point WHERE osm_type = 'W' AND osm_id = 2009",
    )
    .fetch_one(&pool)
    .await
    .expect("closed-way substation W2009 must exist in power_point");
    assert_eq!(sub.get::<String, _>("kind"), "substation");
    assert_eq!(sub.get::<String, _>("name"), "Test 230kV Substation");
    assert_eq!(sub.get::<i32, _>("max_voltage"), 230_000);
    assert_eq!(sub.get::<String, _>("location"), "indoor");
    assert_eq!(sub.get::<String, _>("start_date"), "2012-06");

    let node_sub_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM power_point WHERE osm_type = 'N' AND kind = 'substation'",
    )
    .fetch_one(&pool)
    .await
    .expect("count node substations in power_point");
    assert_eq!(
        node_sub_count, 0,
        "bare power=substation nodes (e.g. N506) must not be imported into power_point"
    );
}

#[tokio::test]
async fn circuits_and_metadata_projected_into_tiles() {
    let pool = connect().await;

    let circuit = sqlx::query(
        "SELECT kind, name, max_voltage, operator, transmission_system, start_date, \
                normally_open, way_ids, jsonb_array_length(members) AS member_count, \
                members->1->>'role' AS second_member_role \
         FROM power_circuit WHERE osm_id = 1003",
    )
    .fetch_one(&pool)
    .await
    .expect("modern power=circuit relation 1003 must exist in power_circuit");
    assert_eq!(circuit.get::<String, _>("kind"), "circuit");
    assert_eq!(circuit.get::<String, _>("name"), "Test 400kV Circuit 1");
    assert_eq!(circuit.get::<i32, _>("max_voltage"), 400_000);
    assert_eq!(circuit.get::<String, _>("operator"), "Test Grid Co");
    assert_eq!(
        circuit.get::<String, _>("transmission_system"),
        "Continental-Europe"
    );
    assert_eq!(circuit.get::<String, _>("start_date"), "1985");
    assert!(!circuit.get::<bool, _>("normally_open"));
    assert_eq!(circuit.get::<Vec<i64>, _>("way_ids"), vec![2001, 2009]);
    assert_eq!(circuit.get::<i32, _>("member_count"), 2);
    assert_eq!(circuit.get::<String, _>("second_member_role"), "substation");

    let route = sqlx::query(
        "SELECT kind, name, max_voltage, normally_open, way_ids FROM power_circuit WHERE osm_id = 1004",
    )
    .fetch_one(&pool)
    .await
    .expect("legacy route=power relation 1004 must exist in power_circuit");
    assert_eq!(route.get::<String, _>("kind"), "route");
    assert_eq!(route.get::<String, _>("name"), "Legacy 115kV Route");
    assert_eq!(route.get::<i32, _>("max_voltage"), 115_000);
    assert!(route.get::<bool, _>("normally_open"));
    assert_eq!(route.get::<Vec<i64>, _>("way_ids"), vec![2029]);

    // Verify start_date & point location flow through MVT tiles
    let (x12, y12) = tile_coords(FIXTURE_LAT, FIXTURE_LON, 12);
    let mvt = fetch_tile(&pool, 12, x12, y12).await;
    let lines = layer_features(&mvt, "power-line");
    let points = layer_features(&mvt, "power-point");
    let polys = layer_features(&mvt, "power-polygon");
    assert!(
        has_str(&lines, "start_date", "1985"),
        "z12 power-line missing start_date"
    );
    assert!(
        has_str(&points, "location", "indoor"),
        "z12 power-point missing location"
    );
    assert!(
        has_str(&points, "start_date", "2012-06"),
        "z12 power-point missing start_date"
    );
    assert!(
        has_str(&polys, "location", "indoor"),
        "z12 power-polygon missing location"
    );
    assert!(
        has_str(&polys, "start_date", "2021"),
        "z12 power-polygon missing start_date"
    );
}

#[tokio::test]
async fn out_of_range_zooms_return_empty() {
    let pool = connect().await;
    assert!(fetch_tile(&pool, -1, 0, 0).await.is_empty());
    assert!(fetch_tile(&pool, 15, 0, 0).await.is_empty());
}

#[tokio::test]
async fn power_tile_zoom_tiers_and_lowzoom_to_raw_continuity() {
    let pool = connect().await;

    // z0 & z4: bulk transmission (>= 200kV + HVDC) only (no 115kV or 40kV yet)
    for (z, x, y) in [
        (0, 0, 0),
        (
            4,
            tile_coords(FIXTURE_LAT, FIXTURE_LON, 4).0,
            tile_coords(FIXTURE_LAT, FIXTURE_LON, 4).1,
        ),
    ] {
        let mvt = fetch_tile(&pool, z, x, y).await;
        let lines = layer_features(&mvt, "power-line");
        assert!(
            has_int(&lines, "max_voltage", 400_000),
            "z{z} missing 400kV"
        );
        assert!(has_bool(&lines, "is_dc", true), "z{z} missing DC");
        assert!(
            !has_int(&lines, "max_voltage", 115_000),
            "z{z} should not include 115kV"
        );
        assert!(
            !has_int(&lines, "max_voltage", 40_000),
            "z{z} should not include 40kV"
        );
    }

    // z5 & z7: sub-transmission (>= 40kV + HVDC) via power_line_lowzoom; z5 adds major substations/plants (>300 MW)
    let (x5, y5) = tile_coords(FIXTURE_LAT, FIXTURE_LON, 5);
    let mvt_z5 = fetch_tile(&pool, 5, x5, y5).await;
    let lines_z5 = layer_features(&mvt_z5, "power-line");
    assert!(has_int(&lines_z5, "max_voltage", 400_000));
    assert!(has_int(&lines_z5, "max_voltage", 115_000));
    assert!(has_int(&lines_z5, "max_voltage", 69_000));
    assert!(has_int(&lines_z5, "max_voltage", 66_000));
    assert!(has_int(&lines_z5, "max_voltage", 40_000));
    assert!(has_bool(&lines_z5, "is_dc", true));
    let pts_z5 = layer_features(&mvt_z5, "power-point");
    assert!(has_str(&pts_z5, "name", "Test 230kV Substation"));
    assert!(has_str(&pts_z5, "name", "Test Site Plant"));
    assert!(!has_str(&pts_z5, "name", "Horizon Solar Fixture"));
    assert!(!has_str(&pts_z5, "name", "Test Traction Substation"));
    assert!(!has_str(
        &pts_z5,
        "name",
        "Test Minor Distribution Substation"
    ));

    let (x7, y7) = tile_coords(FIXTURE_LAT, FIXTURE_LON, 7);
    let mvt_z7 = fetch_tile(&pool, 7, x7, y7).await;
    let lines_z7 = layer_features(&mvt_z7, "power-line");
    assert!(has_int(&lines_z7, "max_voltage", 400_000));
    assert!(has_int(&lines_z7, "max_voltage", 115_000));
    assert!(has_int(&lines_z7, "max_voltage", 69_000));
    assert!(has_int(&lines_z7, "max_voltage", 66_000));
    assert!(has_int(&lines_z7, "max_voltage", 40_000));
    assert!(has_bool(&lines_z7, "is_dc", true));
    let pts_z7 = layer_features(&mvt_z7, "power-point");
    assert!(!has_str(&pts_z7, "name", "Test Traction Substation"));

    // z8: full-metadata power_line (>= 40kV + DC) seamlessly continues from z7, plus >30 MW plants
    let (x8, y8) = tile_coords(FIXTURE_LAT, FIXTURE_LON, 8);
    let mvt_z8 = fetch_tile(&pool, 8, x8, y8).await;
    let lines_z8 = layer_features(&mvt_z8, "power-line");
    assert!(has_str(&lines_z8, "name", "Test 400kV Line"));
    assert!(has_str(&lines_z8, "name", "Test 115kV Line"));
    assert!(has_str(&lines_z8, "name", "Test HVDC Cable"));
    assert!(has_str(&lines_z8, "name", "Test 40kV Line"));
    assert!(
        lines_z8.iter().any(|f| {
            matches!(f.get("name"), Some(Value::String(s)) if s == "Test 69kV Promoted Minor Line")
                && matches!(f.get("kind"), Some(Value::String(s)) if s == "line")
        }),
        "z8 should emit >=40kV minor_line promoted to kind=line"
    );
    assert!(
        lines_z8.iter().any(|f| {
            matches!(f.get("name"), Some(Value::String(s)) if s == "Test 66kV Promoted Minor Cable")
                && matches!(f.get("kind"), Some(Value::String(s)) if s == "cable")
        }),
        "z8 should emit >=40kV minor_cable promoted to kind=cable"
    );
    assert!(!has_str(&lines_z8, "name", "Test 20kV Minor Line"));
    let pts_z8 = layer_features(&mvt_z8, "power-point");
    assert!(has_str(&pts_z8, "name", "Horizon Solar Fixture"));
    assert!(!has_str(&pts_z8, "name", "Test Traction Substation"));
    assert!(!has_str(
        &pts_z8,
        "name",
        "Test Minor Distribution Substation"
    ));
    assert!(!has_str(
        &pts_z8,
        "name",
        "Test 20kV Distribution Substation"
    ));

    // z10: traction, minor_distribution, and <40kV substations remain hidden
    let (x10, y10) = tile_coords(FIXTURE_LAT, FIXTURE_LON, 10);
    let mvt_z10 = fetch_tile(&pool, 10, x10, y10).await;
    let pts_z10 = layer_features(&mvt_z10, "power-point");
    assert!(has_str(&pts_z10, "name", "Test 230kV Substation"));
    assert!(!has_str(&pts_z10, "name", "Test Traction Substation"));
    assert!(!has_str(
        &pts_z10,
        "name",
        "Test Minor Distribution Substation"
    ));
    assert!(!has_str(
        &pts_z10,
        "name",
        "Test 20kV Distribution Substation"
    ));

    // z11: power-polygon and power-polygon-outline layers appear with joined metadata
    // (traction, minor_distribution, and <40kV substations stay hidden in both points and polygons until z12)
    let (x11, y11) = tile_coords(FIXTURE_LAT, FIXTURE_LON, 11);
    let mvt_z11 = fetch_tile(&pool, 11, x11, y11).await;
    let pts_z11 = layer_features(&mvt_z11, "power-point");
    assert!(!has_str(&pts_z11, "name", "Test Traction Substation"));
    assert!(!has_str(
        &pts_z11,
        "name",
        "Test Minor Distribution Substation"
    ));
    assert!(!has_str(
        &pts_z11,
        "name",
        "Test 20kV Distribution Substation"
    ));
    let polys_z11 = layer_features(&mvt_z11, "power-polygon");
    assert!(has_str(&polys_z11, "name", "Horizon Solar Fixture"));
    assert!(has_str(&polys_z11, "name", "Test 230kV Substation"));
    assert!(has_int(&polys_z11, "max_voltage", 230_000));
    assert!(!has_str(&polys_z11, "name", "Test Traction Substation"));
    assert!(!has_str(
        &polys_z11,
        "name",
        "Test Minor Distribution Substation"
    ));
    assert!(!has_str(
        &polys_z11,
        "name",
        "Test 20kV Distribution Substation"
    ));
    let outlines_z11 = layer_features(&mvt_z11, "power-polygon-outline");
    assert!(has_str(&outlines_z11, "outline_kind", "substation"));
    assert!(has_int(&outlines_z11, "outline_max_voltage", 230_000));
    assert!(has_str(&outlines_z11, "outline_kind", "plant"));
    assert!(
        pts_z11.iter().any(|f| {
            matches!(f.get("name"), Some(Value::String(s)) if s == "Test HVDC Converter Station")
                && matches!(f.get("is_hvdc"), Some(Value::Bool(true)))
                && matches!(f.get("is_dc"), Some(Value::Bool(false)))
        }),
        "z11 power-point should emit is_hvdc=true (and preserve is_dc=false) for mixed-frequency HVDC converter substation"
    );
    assert!(
        pts_z11.iter().any(|f| {
            matches!(f.get("name"), Some(Value::String(s)) if s == "Test Semicolon Converter Station")
                && matches!(f.get("is_hvdc"), Some(Value::Bool(true)))
        }),
        "z11 power-point should emit is_hvdc=true for semicolon-tagged substation=transmission;converter"
    );
    assert!(
        polys_z11.iter().any(|f| {
            matches!(f.get("name"), Some(Value::String(s)) if s == "Test HVDC Converter Station")
                && matches!(f.get("is_hvdc"), Some(Value::Bool(true)))
                && matches!(f.get("is_dc"), Some(Value::Bool(false)))
        }),
        "z11 power-polygon should emit is_hvdc=true (and preserve is_dc=false) for mixed-frequency HVDC converter substation"
    );
    assert!(
        polys_z11.iter().any(|f| {
            matches!(f.get("name"), Some(Value::String(s)) if s == "Test Semicolon Converter Station")
                && matches!(f.get("is_hvdc"), Some(Value::Bool(true)))
        }),
        "z11 power-polygon should emit is_hvdc=true for semicolon-tagged substation=transmission;converter"
    );
    assert!(
        outlines_z11.iter().any(|f| {
            matches!(f.get("outline_kind"), Some(Value::String(s)) if s == "substation")
                && matches!(
                    f.get("outline_max_voltage"),
                    Some(Value::Int(500_000) | Value::SInt(500_000) | Value::UInt(500_000))
                )
                && matches!(f.get("outline_is_hvdc"), Some(Value::Bool(true)))
        }),
        "z11 power-polygon-outline should emit outline_is_hvdc=true for HVDC converter substation"
    );

    // z12: minor_line, traction, minor_distribution, and <40kV substations appear
    let (x12, y12) = tile_coords(FIXTURE_LAT, FIXTURE_LON, 12);
    let mvt_z12 = fetch_tile(&pool, 12, x12, y12).await;
    let lines_z12 = layer_features(&mvt_z12, "power-line");
    assert!(has_str(&lines_z12, "name", "Test 20kV Minor Line"));
    let pts_z12 = layer_features(&mvt_z12, "power-point");
    assert!(has_str(&pts_z12, "name", "Test Traction Substation"));
    assert!(
        pts_z12.iter().any(|f| {
            matches!(f.get("name"), Some(Value::String(s)) if s == "Test Traction Substation")
                && matches!(f.get("is_hvdc"), Some(Value::Bool(false)))
        }),
        "traction substations must not emit is_hvdc=true (should not style as HVDC)"
    );
    assert!(has_str(
        &pts_z12,
        "name",
        "Test Minor Distribution Substation"
    ));
    assert!(has_str(
        &pts_z12,
        "name",
        "Test 20kV Distribution Substation"
    ));
    let polys_z12 = layer_features(&mvt_z12, "power-polygon");
    assert!(has_str(&polys_z12, "name", "Test Traction Substation"));
    assert!(has_str(
        &polys_z12,
        "name",
        "Test Minor Distribution Substation"
    ));
    assert!(has_str(
        &polys_z12,
        "name",
        "Test 20kV Distribution Substation"
    ));

    // Transition substation (way 2075, 115 kV at 49.771, 6.261): hidden at z8/z10/z11, visible at z12
    for z in [8, 10, 11] {
        let (tx, ty) = tile_coords(49.771, 6.261, z);
        let tmvt = fetch_tile(&pool, z, tx, ty).await;
        assert!(!has_str(
            &layer_features(&tmvt, "power-point"),
            "name",
            "Test Cable Transition Station"
        ));
        if z >= 11 {
            assert!(!has_str(
                &layer_features(&tmvt, "power-polygon"),
                "name",
                "Test Cable Transition Station"
            ));
        }
    }
    let (tx12, ty12) = tile_coords(49.771, 6.261, 12);
    let tmvt_z12 = fetch_tile(&pool, 12, tx12, ty12).await;
    assert!(has_str(
        &layer_features(&tmvt_z12, "power-point"),
        "name",
        "Test Cable Transition Station"
    ));
    assert!(has_str(
        &layer_features(&tmvt_z12, "power-polygon"),
        "name",
        "Test Cable Transition Station"
    ));

    // z13: tower appears, pole & way-portal still hidden; switchgear areas render (points stay hidden)
    let (x13, y13) = tile_coords(FIXTURE_LAT, FIXTURE_LON, 13);
    let mvt_z13 = fetch_tile(&pool, 13, x13, y13).await;
    let lines_z13 = layer_features(&mvt_z13, "power-line");
    assert!(!has_str(&lines_z13, "kind", "portal"));
    let pts_z13 = layer_features(&mvt_z13, "power-point");
    assert!(has_str(&pts_z13, "kind", "tower"));
    assert!(!has_str(&pts_z13, "kind", "pole"));
    assert!(!has_str(&pts_z13, "kind", "portal_post"));
    assert!(!has_str(&pts_z13, "kind", "switchgear"));
    assert!(layer_features(&mvt_z13, "power-junction").is_empty());
    let polys_z13 = layer_features(&mvt_z13, "power-polygon");
    assert!(has_str(&polys_z13, "kind", "switchgear"));
    assert!(has_str(&polys_z13, "name", "Test GIS Hall"));
    let outlines_z13 = layer_features(&mvt_z13, "power-polygon-outline");
    assert!(has_str(&outlines_z13, "outline_kind", "switchgear"));

    // z14: pole, equipment metadata (compensator, switch, transformer, rating, primary/secondary voltages),
    // and way-portals (+ portal_post endpoints) appear; switchgear points stay hidden.
    let (x14, y14) = tile_coords(FIXTURE_LAT, FIXTURE_LON, 14);
    let mvt_z14 = fetch_tile(&pool, 14, x14, y14).await;
    let lines_z14 = layer_features(&mvt_z14, "power-line");
    assert!(has_str(&lines_z14, "kind", "portal"));
    let pts_z14 = layer_features(&mvt_z14, "power-point");
    assert!(has_str(&pts_z14, "kind", "pole"));
    assert!(has_str(&pts_z14, "kind", "portal_post"));
    let junction_pts = layer_features(&mvt_z14, "power-junction");
    assert!(
        junction_pts.iter().any(|f| {
            matches!(f.get("on_busbar"), Some(Value::Bool(true)))
                && as_int(f.get("max_voltage")) == Some(20_000)
        }),
        "z14 power-junction should emit a busbar junction dot (on_busbar=true) for T-junction node 1125"
    );
    assert!(
        junction_pts.iter().any(|f| {
            !matches!(f.get("on_busbar"), Some(Value::Bool(true)))
                && as_int(f.get("max_voltage")) == Some(20_000)
        }),
        "z14 power-junction should emit a non-busbar junction dot for bay T-junction node 1130"
    );
    assert_eq!(
        junction_pts
            .iter()
            .filter(|f| as_int(f.get("max_voltage")) == Some(20_000))
            .count(),
        2,
        "only connected junctions 1125 and 1130 should emit 20 kV dots (non-connecting crossing 2100 must not)"
    );
    assert!(has_str(&pts_z14, "compensator", "synchronous_condenser"));
    assert!(has_str(&pts_z14, "compensator", "statcom"));
    assert!(has_str(&pts_z14, "switch", "circuit_breaker"));
    assert!(
        pts_z14.iter().any(|f| {
            matches!(f.get("kind"), Some(Value::String(s)) if s == "switch")
                && as_int(f.get("angle")) == Some(90)
        }),
        "z14 power-point should emit angle=90 for circuit breaker 1106 on East-West bay 2090"
    );
    assert!(
        !pts_z14.iter().any(|f| {
            matches!(f.get("kind"), Some(Value::String(s)) if s == "converter" || s == "substation")
                && f.contains_key("angle")
        }),
        "converter and substation points must not emit angle"
    );
    assert!(
        pts_z14.iter().any(|f| {
            matches!(f.get("kind"), Some(Value::String(s)) if s == "transformer")
                && matches!(f.get("transformer"), Some(Value::String(s)) if s == "main")
                && matches!(f.get("rating"), Some(Value::String(s)) if s == "150 MVA")
                && matches!(f.get("voltage_pretty"), Some(Value::String(s)) if s == "230 kV; 115 kV")
                && as_int(f.get("angle")) == Some(90)
        }),
        "z14 power-point should emit transformer subtype, rating, primary/secondary voltage_pretty, and angle=90"
    );
    assert!(
        pts_z14.iter().any(|f| {
            matches!(f.get("kind"), Some(Value::String(s)) if s == "portal")
                && as_int(f.get("angle")) == Some(90)
        }),
        "z14 power-point should align portal 1112 to East-West busbar 2090 (angle=90) over angled outgoing line 2092"
    );
    let (px14, py14) = tile_coords(49.702, 6.260, 14);
    let portal_pts = layer_features(&fetch_tile(&pool, 14, px14, py14).await, "power-point");
    assert!(
        portal_pts.iter().any(|f| {
            matches!(f.get("kind"), Some(Value::String(s)) if s == "portal")
                && matches!(as_int(f.get("angle")), Some(a) if (0..180).contains(&a))
        }),
        "z14 power-point should emit line-aligned angle [0, 180) for portal node 962 on ways 2039/2040"
    );
    assert!(!has_str(&pts_z14, "kind", "switchgear"));
    let sg_node_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM power_point WHERE osm_type = 'N' AND osm_id = 1093 AND kind = 'switchgear'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        sg_node_count, 1,
        "switchgear node N1093 must be imported into power_point"
    );
}

#[tokio::test]
async fn synchronous_grids_populate_ac_lines_and_exclude_hvdc() {
    let pool = connect().await;

    let vft_kind: Option<String> =
        sqlx::query_scalar("SELECT kind FROM power_point WHERE osm_type = 'N' AND osm_id = 503")
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(
        vft_kind.as_deref(),
        Some("converter"),
        "transformer=variable_frequency must be normalized to converter"
    );

    let grid_400: Option<String> = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2001",
    )
    .fetch_optional(&pool)
    .await
    .expect("query power_grid_membership for way 2001");
    let grid_400 = grid_400.expect("400kV AC way 2001 should have a grid_id");

    let grid_115: Option<String> = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2002",
    )
    .fetch_optional(&pool)
    .await
    .expect("query power_grid_membership for way 2002");
    let grid_115 = grid_115.expect("115kV AC way 2002 should have a grid_id");
    assert_ne!(
        grid_400, grid_115,
        "normally_open switch/line and disused=yes line must keep way 2001 and way 2002 isolated"
    );

    let switch_open: Option<bool> = sqlx::query_scalar(
        "SELECT normally_open FROM power_point WHERE osm_type = 'N' AND osm_id = 504",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(
        switch_open,
        Some(true),
        "node 504 switch should be normally_open"
    );

    let grid_open_tie: Option<String> = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2010",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert!(
        grid_open_tie.is_none(),
        "normally_open=yes line 2010 must not be assigned a grid_id"
    );

    let grid_disused_tie: Option<String> = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2011",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert!(
        grid_disused_tie.is_none(),
        "disused=yes line 2011 must not be assigned a grid_id"
    );

    let switchable_open: Option<bool> =
        sqlx::query_scalar("SELECT normally_open FROM power_line WHERE osm_id = 2014")
            .fetch_optional(&pool)
            .await
            .unwrap();
    assert_eq!(
        switchable_open,
        Some(true),
        "transmission_system=switchable busbar 2014 should be marked normally_open"
    );

    let mut expected_dual = vec![grid_400.clone(), grid_115.clone()];
    expected_dual.sort();
    let expected_dual_mvt = format!(";{};{};", expected_dual[0], expected_dual[1]);

    let grid_split_way: Option<String> = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2015",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert!(
        grid_split_way.is_none(),
        "way 2015 split across interior normally_open switch 505 must live in power_grid_line_split, not power_grid_membership"
    );
    let split_parts: Vec<(i64, Option<String>, Option<Vec<String>>)> = sqlx::query_as(
        "SELECT part_idx, grid_id, grid_ids FROM power_grid_line_split \
         WHERE osm_id = 2015 ORDER BY part_idx",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        split_parts,
        vec![
            (0, Some(grid_400.clone()), None),
            (1, Some(grid_115.clone()), None),
        ],
        "way 2015 should emit two split parts matching grid_400 and grid_115"
    );

    let sub_2016: Option<(String, Option<Vec<String>>)> = sqlx::query_as(
        "SELECT grid_id, grid_ids FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2016",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(
        sub_2016,
        Some((expected_dual[0].clone(), Some(expected_dual.clone()))),
        "detailed dual-grid substation 2016 must keep way 2018 & 2019 isolated while reporting both grids"
    );

    let grid_69_hop2: Option<String> = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2025",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(
        grid_69_hop2.as_deref(),
        Some(grid_400.as_str()),
        "69 kV line 2025 bridged across 69 kV-only substation 2024 should inherit grid_400"
    );

    let cross_lm: Option<String> = sqlx::query_scalar(
        "SELECT line_management FROM power_point WHERE osm_type = 'N' AND osm_id = 901",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(
        cross_lm.as_deref(),
        Some("cross"),
        "node 901 should preserve line_management=cross"
    );
    let grid_cross_a: Option<String> = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2026",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    let grid_cross_a_cont: Option<String> = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2028",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    let grid_cross_b: Option<String> = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2027",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(grid_cross_a.as_deref(), Some(grid_400.as_str()));
    assert_eq!(
        grid_cross_a_cont.as_deref(),
        Some(grid_400.as_str()),
        "line_management=cross tower 901 must keep way 2026 continuous to way 2028"
    );
    assert_eq!(
        grid_cross_b.as_deref(),
        Some(grid_115.as_str()),
        "line_management=cross tower 901 must not merge crossing way 2027 into grid_400"
    );

    // Circuit-relation normally_open tie (way 2029 via relation 1004) must stay neutral
    let grid_open_circuit_tie: Option<String> = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2029",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert!(
        grid_open_circuit_tie.is_none(),
        "normally_open=yes circuit relation 1004 must keep tie way 2029 neutral and non-bridging"
    );

    // Multi-circuit shared pylon (way 2030 in circuits 1005 & 1006) emits both
    // synchronous grids via grid_ids while keeping each circuit isolated & continuous.
    let shared_pylon: Option<(String, Option<Vec<String>>)> = sqlx::query_as(
        "SELECT grid_id, grid_ids FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2030",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(
        shared_pylon,
        Some((expected_dual[0].clone(), Some(expected_dual.clone()))),
        "dual-grid multi-circuit shared pylon way 2030 should report both grids via grid_ids"
    );
    for (wid, expected, label) in [
        (2031_i64, grid_400.as_str(), "circuit 1005 entry leg"),
        (2032_i64, grid_400.as_str(), "circuit 1005 exit leg"),
        (2033_i64, grid_115.as_str(), "circuit 1006 entry leg"),
        (2034_i64, grid_115.as_str(), "circuit 1006 exit leg"),
    ] {
        let g: Option<String> = sqlx::query_scalar(
            "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = $1",
        )
        .bind(wid)
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert_eq!(
            g.as_deref(),
            Some(expected),
            "{label} (way {wid}) should preserve continuity across shared pylon 2030"
        );
    }

    // Unjumpered dead-end breaks (jumper=no) on power=insulator (960), bare node (961),
    // and power=portal (962) must isolate meeting lines; ordinary power=insulator (963)
    // without jumper=no must remain electrically continuous and absent from power_point.
    for (nid, expected_kind) in [
        (960_i64, "insulator"),
        (961_i64, "insulator"),
        (962_i64, "portal"),
    ] {
        let row = sqlx::query(
            "SELECT kind, normally_open FROM power_point WHERE osm_type = 'N' AND osm_id = $1",
        )
        .bind(nid)
        .fetch_optional(&pool)
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("jumper=no node {nid} must exist in power_point"));
        assert_eq!(row.get::<String, _>("kind"), expected_kind);
        assert!(
            row.get::<bool, _>("normally_open"),
            "jumper=no node {nid} should set normally_open=true"
        );
    }
    let plain_insulator_exists: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM power_point WHERE osm_type = 'N' AND osm_id = 963)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        !plain_insulator_exists,
        "ordinary power=insulator 963 without jumper=no should not be imported into power_point"
    );
    for (wid, expected, label) in [
        (
            2035_i64,
            grid_400.as_str(),
            "insulator jumper=no east busbar",
        ),
        (
            2036_i64,
            grid_115.as_str(),
            "insulator jumper=no west busbar",
        ),
        (2037_i64, grid_400.as_str(), "bare jumper=no east busbar"),
        (2038_i64, grid_115.as_str(), "bare jumper=no west busbar"),
        (2039_i64, grid_400.as_str(), "portal jumper=no east line"),
        (2040_i64, grid_115.as_str(), "portal jumper=no west line"),
        (2041_i64, grid_400.as_str(), "live insulator entry line"),
        (2042_i64, grid_400.as_str(), "live insulator exit line"),
        (
            2044_i64,
            grid_400.as_str(),
            "detailed converter yard internal AC busbar",
        ),
        (
            2046_i64,
            grid_400.as_str(),
            "radial 69kV line fed from detailed converter yard busbar",
        ),
        (
            2047_i64,
            grid_400.as_str(),
            "detailed converter node grid_400 side",
        ),
        (
            2048_i64,
            grid_115.as_str(),
            "detailed converter node grid_115 side",
        ),
        (
            2049_i64,
            grid_115.as_str(),
            "detailed converter yard grid_115 feed",
        ),
        (
            2052_i64,
            grid_400.as_str(),
            "converter building yard internal AC busbar",
        ),
        (
            2054_i64,
            grid_400.as_str(),
            "radial 69kV line fed from converter building yard busbar",
        ),
        (
            2055_i64,
            grid_115.as_str(),
            "converter building yard grid_115 busbar",
        ),
        (
            2056_i64,
            grid_115.as_str(),
            "converter building yard grid_115 feed",
        ),
        (
            2072_i64,
            grid_400.as_str(),
            "radial 138kV line bridged across coarse yard with untagged internal line & exterior loopback",
        ),
        (
            2073_i64,
            grid_400.as_str(),
            "untagged internal line attached to bridged coarse yard",
        ),
        (
            2074_i64,
            grid_400.as_str(),
            "exterior 138kV loopback bridged across coarse yard",
        ),
    ] {
        let g: Option<String> = sqlx::query_scalar(
            "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = $1",
        )
        .bind(wid)
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert_eq!(
            g.as_deref(),
            Some(expected),
            "{label} (way {wid}) got unexpected grid_id"
        );
    }

    let sub_2070: Option<(String, Option<Vec<String>>)> = sqlx::query_as(
        "SELECT grid_id, grid_ids FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2070",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(
        sub_2070,
        Some((grid_400.clone(), None)),
        "coarse substation 2070 with untagged internal line & exterior loopback must report a single grid"
    );

    // Transition substation 2075 must stay non-bridging (2076/2077 on grid_400, 2078 on grid_115)
    // while still receiving grid_id/grid_ids in the non-bridging secondary attachment pass.
    for (wid, expected, label) in [
        (
            2076_i64,
            grid_400.as_str(),
            "transition station grid_400 overhead",
        ),
        (
            2077_i64,
            grid_400.as_str(),
            "transition station grid_400 cable",
        ),
        (
            2078_i64,
            grid_115.as_str(),
            "transition station grid_115 line",
        ),
    ] {
        let g: Option<String> = sqlx::query_scalar(
            "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = $1",
        )
        .bind(wid)
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert_eq!(
            g.as_deref(),
            Some(expected),
            "{label} (way {wid}) got unexpected grid_id"
        );
    }
    let sub_2075: Option<(String, Option<Vec<String>>)> = sqlx::query_as(
        "SELECT grid_id, grid_ids FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2075",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(
        sub_2075,
        Some((expected_dual[0].clone(), Some(expected_dual.clone()))),
        "substation=transition 2075 should be labeled with both touching AC grids without bridging them"
    );

    // Detailed substation 2079 (with internal busbar 2080 fed by grid_400 way 2081) must
    // ignore unrelated grid_115 way 2082 terminating ~10 m outside its south fence.
    let sub_2079: Option<(String, Option<Vec<String>>)> = sqlx::query_as(
        "SELECT grid_id, grid_ids FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2079",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(
        sub_2079,
        Some((grid_400.clone(), None)),
        "detailed substation 2079 must only inherit grids from endpoints inside its polygon"
    );
    let grid_2082: Option<String> = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2082",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(
        grid_2082.as_deref(),
        Some(grid_115.as_str()),
        "exterior disconnected line 2082 must stay on grid_115"
    );

    // Semicolon-tagged converter substation 2095 (`substation=transmission;converter`,
    // modeling Poste de l'Outaouais) must act as an opaque converter barrier and keep
    // AC feeds 2096 (grid_400) and 2097 (grid_115) isolated without merging grids.
    let grid_2096: Option<String> = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2096",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    let grid_2097: Option<String> = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2097",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(
        grid_2096.as_deref(),
        Some(grid_400.as_str()),
        "315 kV feed 2096 into transmission;converter substation 2095 must stay on grid_400"
    );
    assert_eq!(
        grid_2097.as_deref(),
        Some(grid_115.as_str()),
        "230 kV feed 2097 into transmission;converter substation 2095 must stay on grid_115"
    );

    let grid_dc: Option<String> = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2003",
    )
    .fetch_optional(&pool)
    .await
    .expect("query power_grid_membership for HVDC way 2003");
    assert!(
        grid_dc.is_none(),
        "unconnected HVDC way 2003 must not have a grid_id"
    );

    // Post-solve intra-grid HVDC tagging: ways 2066+2067 connect Converter A (grid_400)
    // to Converter B (grid_400), so both receive grid_400; way 2068 connects Converter B
    // (grid_400) to Converter C (grid_115), so it stays untagged and does not merge grids.
    for (wid, expected, label) in [
        (
            2066_i64,
            Some(grid_400.as_str()),
            "intra-grid HVDC overhead",
        ),
        (2067_i64, Some(grid_400.as_str()), "intra-grid HVDC cable"),
        (2068_i64, None, "inter-grid HVDC tie"),
    ] {
        let g: Option<String> = sqlx::query_scalar(
            "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = $1",
        )
        .bind(wid)
        .fetch_optional(&pool)
        .await
        .unwrap();
        assert_eq!(
            g.as_deref(),
            expected,
            "{label} (way {wid}) got unexpected grid_id"
        );
    }

    let stats_count: i64 = sqlx::query_scalar("SELECT count(*) FROM power_grid_stats")
        .fetch_one(&pool)
        .await
        .expect("count power_grid_stats");
    assert!(stats_count >= 1, "expected >= 1 row in power_grid_stats");

    let (grid_400_km, grid_400_name): (i32, Option<String>) = sqlx::query_as(
        "SELECT round(approx_km)::integer, name FROM power_grid_stats WHERE grid_id = $1",
    )
    .bind(&grid_400)
    .fetch_one(&pool)
    .await
    .expect("query power_grid_stats for grid_400");
    assert!(
        grid_400_km > 0,
        "expected positive approx_km for {grid_400}, got {grid_400_km}"
    );

    // Verify grid_id, grid_km/grid_name, multi-grid grid_ids, and split line features
    // flow through lowzoom (z0/z7), raw line (z8), and polygon/outline (z11) MVT tiles.
    let mvt_z0 = fetch_tile(&pool, 0, 0, 0).await;
    let lines_z0 = layer_features(&mvt_z0, "power-line");
    assert!(
        has_str(&lines_z0, "grid_id", &grid_400),
        "z0 lowzoom MVT missing grid_id {grid_400}"
    );
    assert!(
        has_int(&lines_z0, "grid_km", i64::from(grid_400_km)),
        "z0 lowzoom MVT missing grid_km {grid_400_km} for {grid_400}"
    );
    if let Some(ref expected_name) = grid_400_name {
        assert!(
            has_str(&lines_z0, "grid_name", expected_name),
            "z0 lowzoom MVT missing grid_name {expected_name} for {grid_400}"
        );
    }

    let (x7, y7) = tile_coords(49.660, 6.195, 7);
    let mvt_z7 = fetch_tile(&pool, 7, x7, y7).await;
    let lines_z7 = layer_features(&mvt_z7, "power-line");
    assert!(
        has_str(&lines_z7, "grid_ids", &expected_dual_mvt),
        "z7 lowzoom MVT missing multi-grid grid_ids {expected_dual_mvt} for shared pylon way 2030"
    );

    let (x8, y8) = tile_coords(FIXTURE_LAT, FIXTURE_LON, 8);
    let mvt_z8 = fetch_tile(&pool, 8, x8, y8).await;
    let lines_z8 = layer_features(&mvt_z8, "power-line");
    assert!(
        has_str(&lines_z8, "grid_id", &grid_400),
        "z8 raw MVT missing grid_id {grid_400}"
    );
    let way_2001_z8 = lines_z8
        .iter()
        .find(|props| {
            matches!(
                props.get("osm_id"),
                Some(Value::Int(2001) | Value::SInt(2001) | Value::UInt(2001))
            )
        })
        .expect("z8 raw MVT missing way 2001");
    assert!(
        !way_2001_z8.contains_key("grid_ids"),
        "single-grid way 2001 should omit grid_ids property in MVT"
    );
    assert!(
        matches!(
            way_2001_z8.get("grid_km"),
            Some(Value::Int(v) | Value::SInt(v)) if *v == i64::from(grid_400_km)
        ) || matches!(
            way_2001_z8.get("grid_km"),
            Some(Value::UInt(v)) if i64::try_from(*v).ok() == Some(i64::from(grid_400_km))
        ),
        "z8 raw MVT way 2001 missing expected grid_km {grid_400_km}: {:?}",
        way_2001_z8.get("grid_km")
    );
    assert_eq!(
        way_2001_z8.get("grid_name"),
        grid_400_name
            .as_ref()
            .map(|n| Value::String(n.clone()))
            .as_ref(),
        "z8 raw MVT way 2001 grid_name mismatch"
    );
    let way_2030_z8 = lines_z8
        .iter()
        .find(|props| {
            matches!(
                props.get("osm_id"),
                Some(Value::Int(2030) | Value::SInt(2030) | Value::UInt(2030))
            )
        })
        .expect("z8 raw MVT missing multi-circuit shared pylon way 2030");
    assert_eq!(
        way_2030_z8.get("grid_ids"),
        Some(&Value::String(expected_dual_mvt.clone())),
        "z8 raw MVT way 2030 missing expected pre-delimited grid_ids"
    );

    let (x8_split, y8_split) = tile_coords(49.505, 6.015, 8);
    let mvt_z8_split = fetch_tile(&pool, 8, x8_split, y8_split).await;
    let lines_z8_split = layer_features(&mvt_z8_split, "power-line");
    let split_feats_z8: Vec<_> = lines_z8_split
        .iter()
        .filter(|props| {
            matches!(
                props.get("osm_id"),
                Some(Value::Int(2015) | Value::SInt(2015) | Value::UInt(2015))
            )
        })
        .collect();
    let mut split_grids_z8: Vec<&str> = split_feats_z8
        .iter()
        .filter_map(|props| match props.get("grid_id") {
            Some(Value::String(s)) => Some(s.as_str()),
            _ => None,
        })
        .collect();
    split_grids_z8.sort();
    assert_eq!(
        split_grids_z8,
        vec![expected_dual[0].as_str(), expected_dual[1].as_str()],
        "z8 raw MVT should emit 2 split features for way 2015 matching both grids"
    );
    assert!(
        split_feats_z8.iter().all(|props| {
            matches!(props.get("circuit_ids"), Some(Value::String(s)) if s.starts_with(';') && s.ends_with(';'))
                && matches!(props.get("circuit_rels"), Some(Value::String(s)) if s.contains("\"k\":"))
        }),
        "z8 split features for way 2015 should emit per-part circuit_ids and circuit_rels"
    );

    let (x11_sub, y11_sub) = tile_coords(49.712, 6.312, 11);
    let mvt_z11_sub = fetch_tile(&pool, 11, x11_sub, y11_sub).await;
    let polys_z11_sub = layer_features(&mvt_z11_sub, "power-polygon");
    assert!(
        has_str(&polys_z11_sub, "grid_ids", &expected_dual_mvt),
        "z11 power-polygon missing grid_ids {expected_dual_mvt} for dual-grid substation 2016"
    );
    let outlines_z11_sub = layer_features(&mvt_z11_sub, "power-polygon-outline");
    assert!(
        has_str(&outlines_z11_sub, "grid_ids", &expected_dual_mvt),
        "z11 power-polygon-outline missing grid_ids {expected_dual_mvt} for dual-grid substation 2016"
    );
}

#[tokio::test]
async fn grid_dirty_outbox_triggers_classification_and_advisory_lock() {
    use powermap::worker::grid_outbox::{classify_dirty_outbox, pending_high_signal_count};
    use powermap::worker::grids::{GRID_SOLVE_ADVISORY_LOCK_KEY, try_compute_and_store_grids};

    let pool = connect().await;

    // Look up existing fixture grid_ids for way 2001 (400 kV grid) and way 2033 (115 kV grid).
    let grid_400: String = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2001",
    )
    .fetch_one(&pool)
    .await
    .expect("fixture way 2001 must have a grid_id");
    let grid_115: String = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2033",
    )
    .fetch_one(&pool)
    .await
    .expect("fixture way 2033 must have a grid_id");
    assert_ne!(
        grid_400, grid_115,
        "fixture ways 2001 and 2033 must be on distinct grids"
    );

    sqlx::query("DELETE FROM power_grid_dirty")
        .execute(&pool)
        .await
        .expect("clear power_grid_dirty");

    // 1. Noise rejection: <40 kV line, minor_line, non-barrier tower, and pure metadata UPDATE
    //    must not enqueue rows into power_grid_dirty.
    sqlx::query(
        "INSERT INTO power_line (
             osm_id, kind, construction, disused, normally_open, voltages, max_voltage, is_dc, geom
         )
         SELECT 990001, 'line', false, false, false, ARRAY[20000], 20000, false, geom
         FROM power_line WHERE osm_id = 2001",
    )
    .execute(&pool)
    .await
    .expect("insert <40 kV line");

    sqlx::query(
        "INSERT INTO power_line (
             osm_id, kind, construction, disused, normally_open, voltages, max_voltage, is_dc, geom
         )
         SELECT 990002, 'minor_line', false, false, false, ARRAY[110000], 110000, false, geom
         FROM power_line WHERE osm_id = 2001",
    )
    .execute(&pool)
    .await
    .expect("insert minor_line");

    sqlx::query(
        "INSERT INTO power_point (
             osm_type, osm_id, kind, construction, disused, normally_open, is_dc, geom
         ) VALUES (
             'N', 990004, 'tower', false, false, false, false,
             ST_Transform(ST_SetSRID(ST_MakePoint(6.13, 49.61), 4326), 3857)
         )",
    )
    .execute(&pool)
    .await
    .expect("insert non-barrier tower");

    let dirty_after_noise: i64 = sqlx::query_scalar("SELECT count(*) FROM power_grid_dirty")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        dirty_after_noise, 0,
        "noise inserts (<40 kV, minor_line, plain tower) must not enqueue into power_grid_dirty"
    );

    // Insert a >=40 kV line touching the isolated grid_400 stub (way 2025), clear outbox,
    // then verify pure metadata UPDATE is ignored.
    sqlx::query(
        "INSERT INTO power_line (
             osm_id, kind, construction, disused, normally_open, voltages, max_voltage, is_dc, geom
         )
         SELECT
             990010,
             'line',
             false,
             false,
             false,
             ARRAY[230000],
             230000,
             false,
             ST_MakeLine(ST_EndPoint(geom), ST_Translate(ST_EndPoint(geom), -100, -100))
         FROM power_line WHERE osm_id = 2025",
    )
    .execute(&pool)
    .await
    .expect("insert 230 kV test line");
    sqlx::query("DELETE FROM power_grid_dirty")
        .execute(&pool)
        .await
        .unwrap();

    sqlx::query("UPDATE power_line SET name = 'Metadata Only Rename' WHERE osm_id = 990010")
        .execute(&pool)
        .await
        .expect("metadata-only update on 230 kV line");
    let dirty_after_meta: i64 = sqlx::query_scalar("SELECT count(*) FROM power_grid_dirty")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        dirty_after_meta, 0,
        "metadata-only UPDATE on power_line must not enqueue into power_grid_dirty"
    );

    // 2. Rule 2: Barrier / split primitives immediately enqueue as is_barrier=true, high_signal=true.
    sqlx::query(
        "INSERT INTO power_point (
             osm_type, osm_id, kind, construction, disused, normally_open, line_management, is_dc, geom
         ) VALUES
             ('N', 990005, 'switch', false, false, true, NULL, false,
              ST_Transform(ST_SetSRID(ST_MakePoint(0.01, 0.01), 4326), 3857)),
             ('N', 990006, 'converter', false, false, false, NULL, false,
              ST_Transform(ST_SetSRID(ST_MakePoint(0.02, 0.01), 4326), 3857)),
             ('N', 990007, 'tower', false, false, false, 'cross', false,
              ST_Transform(ST_SetSRID(ST_MakePoint(0.03, 0.01), 4326), 3857))",
    )
    .execute(&pool)
    .await
    .expect("insert barrier points");

    sqlx::query(
        "INSERT INTO power_line (
             osm_id, kind, construction, disused, normally_open, voltages, max_voltage, is_dc, geom
         )
         SELECT 990008, 'line', false, false, true, ARRAY[20000], 20000, false, geom
         FROM power_line WHERE osm_id = 2001",
    )
    .execute(&pool)
    .await
    .expect("insert normally_open line");

    let barrier_summary = classify_dirty_outbox(&pool)
        .await
        .expect("classify barrier outbox");
    assert_eq!(barrier_summary.evaluated, 0);
    assert_eq!(barrier_summary.pending_high_signal, 4);
    assert_eq!(barrier_summary.pending_barriers, 4);

    // 3. Rule 1a (spatial): Single-grid >=40 kV edit is pruned; unlabeled >=40 kV line near a grid is promoted.
    sqlx::query("DELETE FROM power_grid_dirty")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO power_grid_membership (osm_type, osm_id, grid_id) VALUES ('W', 990010, $1)",
    )
    .bind(&grid_400)
    .execute(&pool)
    .await
    .expect("label 990010 on grid_400");

    sqlx::query("UPDATE power_line SET max_voltage = 220000 WHERE osm_id = 990010")
        .execute(&pool)
        .await
        .expect("single-grid voltage update on 990010");
    let single_grid_summary = classify_dirty_outbox(&pool)
        .await
        .expect("classify single-grid line edit");
    assert_eq!(single_grid_summary.evaluated, 1);
    assert_eq!(single_grid_summary.promoted, 0);
    assert_eq!(single_grid_summary.pruned, 1);
    assert_eq!(single_grid_summary.pending_high_signal, 0);

    // Remove grid membership so 990010 becomes a newly added unlabeled >=40 kV line touching
    // only grid_400 (way 2025): single-grid unlabeled additions must also be pruned so routine
    // single-grid mapping does not trigger accelerated solves.
    sqlx::query("DELETE FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 990010")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("UPDATE power_line SET max_voltage = 230000 WHERE osm_id = 990010")
        .execute(&pool)
        .await
        .expect("unlabeled bulk line update on 990010");
    let unlabeled_single_grid_summary = classify_dirty_outbox(&pool)
        .await
        .expect("classify unlabeled bulk line touching only grid_400");
    assert_eq!(unlabeled_single_grid_summary.evaluated, 1);
    assert_eq!(unlabeled_single_grid_summary.promoted, 0);
    assert_eq!(unlabeled_single_grid_summary.pruned, 1);
    assert_eq!(unlabeled_single_grid_summary.pending_high_signal, 0);
    assert_eq!(unlabeled_single_grid_summary.pending_barriers, 0);

    // 3b. Topological mid-air crossing rejection: a line anchored to single-grid node 807
    //     (way 2025, grid_400) whose geometry crosses grid_115 (way 2002) in mid-span without
    //     sharing a node in planet_osm_ways must be pruned, while sharing node 112 with way 2002
    //     must promote it.
    sqlx::query("DELETE FROM power_line WHERE osm_id = 990010")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM power_grid_dirty")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO power_line (
             osm_id, kind, construction, disused, normally_open, voltages, max_voltage, is_dc, geom
         )
         SELECT
             990014,
             'line',
             false,
             false,
             false,
             ARRAY[400000],
             400000,
             false,
             ST_MakeLine(ARRAY[
                 ST_EndPoint(a.geom),
                 ST_LineInterpolatePoint(b.geom, 0.5),
                 ST_Translate(ST_LineInterpolatePoint(b.geom, 0.5), 1000, 0)
             ])
         FROM power_line a, power_line b
         WHERE a.osm_id = 2025 AND b.osm_id = 2002",
    )
    .execute(&pool)
    .await
    .expect("insert crossing line 990014");
    sqlx::query(
        "INSERT INTO power_grid_membership (osm_type, osm_id, grid_id) VALUES ('W', 990014, $1)",
    )
    .bind(&grid_400)
    .execute(&pool)
    .await
    .expect("label 990014 on grid_400");
    sqlx::query(
        "INSERT INTO planet_osm_ways (id, nodes, tags)
         VALUES (990014, ARRAY[807::bigint, 999999::bigint], '{}'::jsonb)",
    )
    .execute(&pool)
    .await
    .expect("insert slim nodes for 990014");
    sqlx::query("DELETE FROM power_grid_dirty")
        .execute(&pool)
        .await
        .unwrap();

    sqlx::query("UPDATE power_line SET max_voltage = 380000 WHERE osm_id = 990014")
        .execute(&pool)
        .await
        .expect("update crossing line 990014 without shared node on grid_115");
    let crossing_summary = classify_dirty_outbox(&pool)
        .await
        .expect("classify mid-air crossing edit");
    assert_eq!(crossing_summary.evaluated, 1);
    assert_eq!(crossing_summary.promoted, 0);
    assert_eq!(crossing_summary.pruned, 1);
    assert_eq!(crossing_summary.pending_high_signal, 0);

    sqlx::query(
        "UPDATE planet_osm_ways SET nodes = ARRAY[807::bigint, 112::bigint] WHERE id = 990014",
    )
    .execute(&pool)
    .await
    .expect("connect 990014 to way 2002 node 112");
    sqlx::query("UPDATE power_line SET max_voltage = 400000 WHERE osm_id = 990014")
        .execute(&pool)
        .await
        .expect("update 990014 after sharing node with grid_115");
    let shared_node_summary = classify_dirty_outbox(&pool)
        .await
        .expect("classify shared-node cross-grid edit");
    assert_eq!(shared_node_summary.evaluated, 1);
    assert_eq!(shared_node_summary.promoted, 1);
    assert_eq!(shared_node_summary.pending_high_signal, 1);

    // 4. Rule 1b (circuits): Single-grid circuit is pruned; multi-grid circuit is promoted.
    sqlx::query("DELETE FROM power_grid_dirty")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO power_circuit (
             osm_id, kind, construction, disused, normally_open, voltages, max_voltage, is_dc, way_ids
         ) VALUES
             (990011, 'circuit', false, false, false, ARRAY[400000], 400000, false, ARRAY[2001::bigint, 2031::bigint]),
             (990012, 'circuit', false, false, false, ARRAY[400000], 400000, false, ARRAY[2001::bigint, 2033::bigint])",
    )
    .execute(&pool)
    .await
    .expect("insert single-grid and dual-grid circuits");

    let circuit_summary = classify_dirty_outbox(&pool)
        .await
        .expect("classify circuit edits");
    assert_eq!(circuit_summary.evaluated, 2);
    assert_eq!(circuit_summary.promoted, 1);
    assert_eq!(circuit_summary.pruned, 1);
    assert_eq!(circuit_summary.pending_high_signal, 1);
    let remaining_circuit: i64 = sqlx::query_scalar(
        "SELECT osm_id FROM power_grid_dirty WHERE table_kind = 'C' AND high_signal",
    )
    .fetch_one(&pool)
    .await
    .expect("dual-grid circuit 990012 should remain high_signal");
    assert_eq!(remaining_circuit, 990012);

    // 5. Rule 1a (substation polygon): Dual-grid substation polygon is promoted.
    //    Insert matching power_point first so parallel polygon/label invariant checks stay green.
    sqlx::query("DELETE FROM power_grid_dirty")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO power_point (
             osm_type, osm_id, kind, construction, disused, normally_open, is_dc, geom
         )
         SELECT 'W', 990013, 'substation', false, false, false, false, ST_StartPoint(geom)
         FROM power_line WHERE osm_id = 2001",
    )
    .execute(&pool)
    .await
    .expect("insert label point for dual-grid substation");
    sqlx::query(
        "INSERT INTO power_polygon (
             osm_type, osm_id, kind, construction, disused, geom
         )
         SELECT
             'W',
             990013,
             'substation',
             false,
             false,
             ST_Multi(ST_Buffer(ST_MakeLine(ST_StartPoint(a.geom), ST_StartPoint(b.geom)), 20))
         FROM power_line a, power_line b
         WHERE a.osm_id = 2001 AND b.osm_id = 2033",
    )
    .execute(&pool)
    .await
    .expect("insert dual-grid substation polygon");

    let sub_summary = classify_dirty_outbox(&pool)
        .await
        .expect("classify dual-grid substation");
    assert_eq!(sub_summary.evaluated, 1);
    assert_eq!(sub_summary.promoted, 1);
    assert_eq!(sub_summary.pending_high_signal, 1);

    // 5b. Overhead flyover substation rejection: a substation touching grid_400's endpoint
    //     plus the mid-span of grid_115 (way 2002, not terminating) must be pruned.
    sqlx::query("DELETE FROM power_grid_dirty")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "INSERT INTO power_point (
             osm_type, osm_id, kind, construction, disused, normally_open, is_dc, geom
         )
         SELECT 'W', 990015, 'substation', false, false, false, false, ST_EndPoint(geom)
         FROM power_line WHERE osm_id = 2025",
    )
    .execute(&pool)
    .await
    .expect("insert label point for flyover substation");
    sqlx::query(
        "INSERT INTO power_polygon (
             osm_type, osm_id, kind, construction, disused, geom
         )
         SELECT
             'W',
             990015,
             'substation',
             false,
             false,
             ST_Multi(ST_Union(
                 ST_Buffer(ST_EndPoint(a.geom), 20),
                 ST_Buffer(ST_LineInterpolatePoint(b.geom, 0.25), 20)
             ))
         FROM power_line a, power_line b
         WHERE a.osm_id = 2025 AND b.osm_id = 2002",
    )
    .execute(&pool)
    .await
    .expect("insert flyover substation polygon");

    let flyover_summary = classify_dirty_outbox(&pool)
        .await
        .expect("classify flyover substation");
    assert_eq!(flyover_summary.evaluated, 1);
    assert_eq!(flyover_summary.promoted, 0);
    assert_eq!(flyover_summary.pruned, 1);
    assert_eq!(flyover_summary.pending_high_signal, 0);

    // Clean up all synthetic live rows (deleting barrier points keeps high-signal rows in power_grid_dirty).
    sqlx::query("DELETE FROM power_polygon WHERE osm_type = 'W' AND osm_id IN (990013, 990015)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query(
        "DELETE FROM power_point WHERE osm_id IN (990004, 990005, 990006, 990007, 990013, 990015)",
    )
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("DELETE FROM power_line WHERE osm_id IN (990001, 990002, 990008, 990010, 990014)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM planet_osm_ways WHERE id = 990014")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 990014")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM power_circuit WHERE osm_id IN (990011, 990012)")
        .execute(&pool)
        .await
        .unwrap();

    assert!(
        pending_high_signal_count(&pool).await.unwrap() >= 1,
        "expected pending high-signal dirty rows before solve"
    );

    // 6. Advisory lock prevents overlapping grid passes, and releasing it allows solve + outbox drain.
    let mut lock_conn = pool
        .acquire()
        .await
        .expect("acquire second connection for advisory lock test");
    let got_lock: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(GRID_SOLVE_ADVISORY_LOCK_KEY)
        .fetch_one(&mut *lock_conn)
        .await
        .expect("acquire advisory lock");
    assert!(got_lock, "test connection should acquire advisory lock");

    let skipped = try_compute_and_store_grids(&pool)
        .await
        .expect("try_compute_and_store_grids while locked should not error");
    assert!(
        skipped.is_none(),
        "try_compute_and_store_grids must return None when another session holds the advisory lock"
    );

    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(GRID_SOLVE_ADVISORY_LOCK_KEY)
        .execute(&mut *lock_conn)
        .await
        .expect("release advisory lock");
    drop(lock_conn);

    let solved = try_compute_and_store_grids(&pool)
        .await
        .expect("try_compute_and_store_grids after unlock should succeed");
    assert!(
        solved.is_some(),
        "try_compute_and_store_grids should run once advisory lock is released"
    );

    assert_eq!(
        pending_high_signal_count(&pool).await.unwrap(),
        0,
        "successful grid solve must drain power_grid_dirty up to solve start"
    );
}

#[tokio::test]
async fn circuit_views_and_tiles_work_end_to_end() {
    let pool = connect().await;

    // 1. power_circuit_summary is a regular indexed table populated by the two-stage solver
    //    (and obsolete /circuits views/function have been removed).
    let summary_relkind: String = sqlx::query_scalar(
        "SELECT c.relkind::text FROM pg_class c
         JOIN pg_namespace n ON n.oid = c.relnamespace
         WHERE n.nspname = 'public' AND c.relname = 'power_circuit_summary'",
    )
    .fetch_one(&pool)
    .await
    .expect("check power_circuit_summary relkind");
    assert_eq!(
        summary_relkind, "r",
        "power_circuit_summary should be a regular table maintained by the solver"
    );

    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM power_circuit_summary")
        .fetch_one(&pool)
        .await
        .expect("count power_circuit_summary");
    assert!(
        count >= 1,
        "expected >= 1 rows in power_circuit_summary, got {count}"
    );

    // Stage 1 solved circuit tables are populated with mapped circuits, synthetic circuits,
    // and substation buses (with grid_id populated on active solved circuits).
    let solved_counts: (i64, i64, i64) = sqlx::query_as(
        "SELECT
             count(*) FILTER (WHERE kind = 'mapped_circuit'),
             count(*) FILTER (WHERE kind = 'synthetic_circuit'),
             count(*) FILTER (WHERE kind IN ('synthetic_bus_fine', 'synthetic_bus_coarse'))
         FROM power_solved_circuit",
    )
    .fetch_one(&pool)
    .await
    .expect("count power_solved_circuit kinds");
    assert!(
        solved_counts.0 >= 2,
        "expected mapped circuits: {solved_counts:?}"
    );
    assert!(
        solved_counts.1 >= 1,
        "expected synthetic circuits: {solved_counts:?}"
    );
    assert!(
        solved_counts.2 >= 1,
        "expected synthetic substation buses: {solved_counts:?}"
    );

    let rel1003_grid: Option<String> =
        sqlx::query_scalar("SELECT grid_id FROM power_solved_circuit WHERE circuit_id = 1003")
            .fetch_one(&pool)
            .await
            .expect("query grid_id for mapped circuit 1003");
    assert!(
        rel1003_grid.is_some(),
        "active mapped circuit 1003 must carry a solved grid_id"
    );

    let obsolete_exists: bool = sqlx::query_scalar(
        "SELECT to_regclass('public.power_circuit_geom') IS NOT NULL
             OR to_regclass('public.power_circuit_substation') IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .expect("check obsolete circuit views");
    assert!(
        !obsolete_exists,
        "obsolete power_circuit_geom / power_circuit_substation should be dropped"
    );

    // 2. power_circuit_summary carries full relation metadata + circuit_ids.
    let rel1003_row = sqlx::query(
        "SELECT circuit_ids, elem->>'name' AS name, elem->>'v' AS v, \
                elem->>'op' AS op, elem->>'start' AS start_date, \
                (elem->>'km')::double precision AS km, \
                elem->>'subs' AS subs, \
                jsonb_array_length(elem->'bbox') AS bbox_len \
         FROM power_circuit_summary, \
              LATERAL jsonb_array_elements(circuits::jsonb) AS elem \
         WHERE member_kind = 'L' AND osm_type = 'W' AND osm_id = 2001 \
           AND (elem->>'id')::bigint = 1003",
    )
    .fetch_one(&pool)
    .await
    .expect("power_circuit_summary missing circuit 1003 for way 2001");
    assert!(
        rel1003_row
            .get::<String, _>("circuit_ids")
            .contains(";1003;")
    );
    assert_eq!(rel1003_row.get::<String, _>("name"), "Test 400kV Circuit 1");
    assert_eq!(rel1003_row.get::<String, _>("v"), "400 kV");
    assert_eq!(rel1003_row.get::<String, _>("op"), "Test Grid Co");
    assert_eq!(rel1003_row.get::<String, _>("start_date"), "1985");
    assert!(
        rel1003_row
            .get::<String, _>("subs")
            .contains("Test 230kV Substation")
    );
    assert!(
        rel1003_row.get::<f64, _>("km") > 10.0,
        "expected positive geodesic length on circuit 1003"
    );
    assert_eq!(rel1003_row.get::<i32, _>("bbox_len"), 4);

    // 3. Low-zoom tiles (z4) carry `circuit_ids` from power_line_lowzoom.
    let (x4, y4) = tile_coords(FIXTURE_LAT, FIXTURE_LON, 4);
    let mvt4 = fetch_tile(&pool, 4, x4, y4).await;
    let lines4 = layer_features(&mvt4, "power-line");
    assert!(
        lines4.iter().any(|p| matches!(
            p.get("circuit_ids"),
            Some(Value::String(s)) if s.contains(";1003;")
        )),
        "z4 power-line missing circuit_ids containing ;1003;"
    );

    // 4. z12 power_tile projects `circuit_ids` + `circuit_rels` on lines (modern + legacy +
    //    multi-circuit), substation points, substation polygons, and substation outlines.
    let (x12, y12) = tile_coords(49.616, 6.136, 12);
    let mvt12 = fetch_tile(&pool, 12, x12, y12).await;
    let lines12 = layer_features(&mvt12, "power-line");
    let points12 = layer_features(&mvt12, "power-point");
    let polys12 = layer_features(&mvt12, "power-polygon");
    let outlines12 = layer_features(&mvt12, "power-polygon-outline");

    let way2001 = lines12
        .iter()
        .find(|p| as_int(p.get("osm_id")) == Some(2001))
        .expect("way 2001 missing from z12 power-line");
    assert!(matches!(
        way2001.get("circuit_ids"),
        Some(Value::String(s)) if s.contains(";1003;")
    ));
    let way2001_rels = match way2001.get("circuit_rels") {
        Some(Value::String(s)) => s.as_str(),
        other => panic!("expected circuit_rels string on way 2001, got {other:?}"),
    };
    assert!(
        way2001_rels.contains("1003")
            && way2001_rels.contains("Test Grid Co")
            && way2001_rels.contains("\"k\": \"mapped_circuit\"")
            && way2001_rels.contains("\"g\":"),
        "way 2001 circuit_rels missing full circuit 1003 metadata + kind + grid_id: {way2001_rels}"
    );

    let sub2009 = points12
        .iter()
        .find(|p| as_int(p.get("osm_id")) == Some(2009))
        .expect("substation W2009 missing from z12 power-point");
    assert!(matches!(
        sub2009.get("circuit_ids"),
        Some(Value::String(s)) if s.contains(";1003;")
    ));
    assert!(matches!(
        sub2009.get("circuit_rels"),
        Some(Value::String(s)) if s.contains("Test 400kV Circuit 1")
    ));

    let sub2009_poly = polys12
        .iter()
        .find(|p| as_int(p.get("osm_id")) == Some(2009))
        .expect("substation W2009 missing from z12 power-polygon");
    assert!(matches!(
        sub2009_poly.get("circuit_ids"),
        Some(Value::String(s)) if s.contains(";1003;")
    ));
    assert!(matches!(
        sub2009_poly.get("circuit_rels"),
        Some(Value::String(s)) if s.contains("Test 400kV Circuit 1")
    ));

    assert!(
        outlines12.iter().any(|p| matches!(
            p.get("circuit_ids"),
            Some(Value::String(s)) if s.contains(";1003;")
        )),
        "z12 power-polygon-outline missing circuit_ids for substation W2009"
    );

    // Legacy route=power relation 1004 on way 2029 is treated identically.
    let (x29, y29) = tile_coords(49.6225, 6.150, 12);
    let mvt29 = fetch_tile(&pool, 12, x29, y29).await;
    let lines29 = layer_features(&mvt29, "power-line");
    let way2029 = lines29
        .iter()
        .find(|p| as_int(p.get("osm_id")) == Some(2029))
        .expect("way 2029 missing from z12 power-line");
    assert!(matches!(
        way2029.get("circuit_ids"),
        Some(Value::String(s)) if s.contains(";1004;")
    ));
    assert!(matches!(
        way2029.get("circuit_rels"),
        Some(Value::String(s)) if s.contains("Legacy 115kV Route") && s.contains("\"open\": true")
    ));

    // Multi-circuit shared-pylon way 2030 lists both circuits 1005 and 1006.
    let (x30, y30) = tile_coords(49.660, 6.195, 12);
    let mvt30 = fetch_tile(&pool, 12, x30, y30).await;
    let lines30 = layer_features(&mvt30, "power-line");
    let way2030 = lines30
        .iter()
        .find(|p| as_int(p.get("osm_id")) == Some(2030))
        .expect("way 2030 missing from z12 power-line");
    assert!(matches!(
        way2030.get("circuit_ids"),
        Some(Value::String(s)) if s.contains(";1005;") && s.contains(";1006;")
    ));
}

#[tokio::test]
async fn tiles_use_8192_extent_and_simplify_collinear_polygon_edges() {
    let pool = connect().await;

    for z in [6, 13, 14] {
        let (x, y) = tile_coords(FIXTURE_LAT, FIXTURE_LON, z);
        let mvt = fetch_tile(&pool, z, x, y).await;
        let reader = Reader::new(mvt).unwrap_or_else(|e| panic!("valid z{z} MVT: {e}"));
        let meta = reader
            .get_layer_metadata()
            .unwrap_or_else(|e| panic!("z{z} layer metadata: {e}"));
        assert!(!meta.is_empty(), "expected z{z} layers");
        for layer in &meta {
            assert_eq!(
                layer.extent, 8192,
                "z{z} layer {} should emit 8192 extent",
                layer.name
            );
        }
    }

    // Verify 5 cm ST_SimplifyPreserveTopology collapses collinear mid-edge vertices
    // on a diagonal rectangle (9 points -> 5 points) without introducing quantization kinks.
    let simp_pts: i32 = sqlx::query_scalar(
        "SELECT ST_NPoints(ST_SimplifyPreserveTopology(ST_Transform(ST_GeomFromText(
            'POLYGON((-97.2723082 27.6787938, -97.2722853 27.6787822, -97.2722662 27.6787726, \
                      -97.2722307 27.6787547, -97.2722131 27.6787459, -97.2721906 27.6787345, \
                      -97.2721022 27.6788721, -97.2722198 27.6789314, -97.2723082 27.6787938))',
            4326), 3857), 0.05))",
    )
    .fetch_one(&pool)
    .await
    .expect("query ST_SimplifyPreserveTopology");
    assert_eq!(
        simp_pts, 5,
        "collinear edge nodes should simplify to 4 corners (5 ring pts)"
    );
}
