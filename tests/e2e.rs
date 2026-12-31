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

// Serialize E2E tests that mutate power_grid_dirty or acquire the grid solver advisory lock.
static DELTA_E2E_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
    assert!(total >= 1, "expected >= 1 migration, got {total}");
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
        "SELECT kind, name, capacity, fuel, operator, start_date, \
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
                && matches!(f.get("kind"), Some(Value::String(s)) if s == "minor_line")
        }),
        "z8 should emit >=40kV minor_line with raw kind=minor_line"
    );
    assert!(
        lines_z8.iter().any(|f| {
            matches!(f.get("name"), Some(Value::String(s)) if s == "Test 66kV Promoted Minor Cable")
                && matches!(f.get("kind"), Some(Value::String(s)) if s == "minor_cable")
        }),
        "z8 should emit >=40kV minor_cable with raw kind=minor_cable"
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
    assert!(has_str(&outlines_z11, "kind", "substation"));
    assert!(has_int(&outlines_z11, "max_voltage", 230_000));
    assert!(has_str(&outlines_z11, "kind", "plant"));
    assert!(
        pts_z11.iter().any(|f| {
            matches!(f.get("name"), Some(Value::String(s)) if s == "Test HVDC Converter Station")
                && matches!(f.get("is_hvdc"), Some(Value::Bool(true)))
                && f.get("is_dc").is_none()
        }),
        "z11 power-point should emit is_hvdc=true (and omit sparse is_dc=false) for mixed-frequency HVDC converter substation"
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
                && f.get("is_dc").is_none()
        }),
        "z11 power-polygon should emit is_hvdc=true (and omit sparse is_dc=false) for mixed-frequency HVDC converter substation"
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
            matches!(f.get("kind"), Some(Value::String(s)) if s == "substation")
                && matches!(
                    f.get("max_voltage"),
                    Some(Value::Int(500_000) | Value::SInt(500_000) | Value::UInt(500_000))
                )
                && matches!(f.get("is_hvdc"), Some(Value::Bool(true)))
        }),
        "z11 power-polygon-outline should emit is_hvdc=true for HVDC converter substation"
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
                && f.get("is_hvdc").is_none()
        }),
        "traction substations must omit sparse is_hvdc (should not style as HVDC)"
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
    assert!(!has_str(&pts_z13, "kind", "switchgear"));
    assert!(layer_features(&mvt_z13, "power-portal").is_empty());
    assert!(layer_features(&mvt_z13, "power-junction").is_empty());
    let polys_z13 = layer_features(&mvt_z13, "power-polygon");
    assert!(has_str(&polys_z13, "kind", "switchgear"));
    assert!(has_str(&polys_z13, "name", "Test GIS Hall"));
    let outlines_z13 = layer_features(&mvt_z13, "power-polygon-outline");
    assert!(has_str(&outlines_z13, "kind", "switchgear"));

    // z14: pole, equipment metadata (compensator, switch, transformer, rating, primary/secondary voltages),
    // way-portals, and dedicated `power-portal` endpoint layer appear; switchgear points stay hidden.
    let (x14, y14) = tile_coords(FIXTURE_LAT, FIXTURE_LON, 14);
    let mvt_z14 = fetch_tile(&pool, 14, x14, y14).await;
    let lines_z14 = layer_features(&mvt_z14, "power-line");
    assert!(has_str(&lines_z14, "kind", "portal"));
    let pts_z14 = layer_features(&mvt_z14, "power-point");
    assert!(has_str(&pts_z14, "kind", "pole"));
    assert!(!layer_features(&mvt_z14, "power-portal").is_empty());
    let junction_pts = layer_features(&mvt_z14, "power-junction");
    assert!(
        junction_pts.iter().any(|f| {
            matches!(f.get("on_busbar"), Some(Value::Bool(true)))
                && as_int(f.get("max_voltage")) == Some(20_000)
                && as_int(f.get("min_tier")) == Some(0)
                && as_int(f.get("max_tier")) == Some(0)
        }),
        "z14 power-junction should emit a yard-level busbar junction dot (min_tier=0, max_tier=0) for T-junction node 1125"
    );
    assert!(
        junction_pts.iter().any(|f| {
            !matches!(f.get("on_busbar"), Some(Value::Bool(true)))
                && as_int(f.get("max_voltage")) == Some(20_000)
                && as_int(f.get("min_tier")) == Some(0)
                && as_int(f.get("max_tier")) == Some(0)
        }),
        "z14 power-junction should emit a yard-level non-busbar junction dot for bay T-junction node 1130"
    );
    assert_eq!(
        junction_pts
            .iter()
            .filter(|f| as_int(f.get("max_voltage")) == Some(20_000))
            .count(),
        2,
        "only connected junctions 1125 and 1130 should emit 20 kV dots (non-connecting crossing 2100 must not)"
    );
    // Z-tier verification across lines, junctions, and equipment:
    assert!(
        lines_z14.iter().any(|f| {
            as_int(f.get("osm_id")) == Some(2091) && as_int(f.get("z_tier")) == Some(-1)
        }),
        "underground minor_cable 2091 should emit z_tier=-1"
    );
    assert!(
        lines_z14.iter().any(|f| {
            as_int(f.get("osm_id")) == Some(2090) && as_int(f.get("z_tier")) == Some(0)
        }),
        "busbar 2090 should emit z_tier=0"
    );
    assert!(
        lines_z14.iter().any(|f| {
            as_int(f.get("osm_id")) == Some(2104)
                && as_int(f.get("layer")) == Some(1)
                && as_int(f.get("z_tier")) == Some(1)
        }),
        "layer=1 overhead line 2104 should emit layer=1 and z_tier=1"
    );
    assert!(
        lines_z14.iter().any(|f| {
            as_int(f.get("osm_id")) == Some(2102)
                && as_int(f.get("layer")) == Some(2)
                && as_int(f.get("z_tier")) == Some(2)
        }),
        "layer=2 overhead flyover 2102 should emit layer=2 and z_tier=2"
    );
    assert!(
        junction_pts.iter().any(|f| {
            matches!(f.get("on_busbar"), Some(Value::Bool(true)))
                && as_int(f.get("max_voltage")) == Some(25_000)
                && as_int(f.get("min_tier")) == Some(0)
                && as_int(f.get("max_tier")) == Some(1)
        }),
        "mixed-tier busbar-to-overhead junction 1135 should emit min_tier=0, max_tier=1"
    );
    assert!(
        junction_pts.iter().any(|f| {
            !matches!(f.get("on_busbar"), Some(Value::Bool(true)))
                && as_int(f.get("max_voltage")) == Some(25_000)
                && as_int(f.get("min_tier")) == Some(1)
                && as_int(f.get("max_tier")) == Some(1)
        }),
        "overhead-only junction 1137 inside substation 2087 should emit min_tier=1, max_tier=1"
    );
    // Outside-substation power=connection & power=tap connection dots:
    assert!(
        !has_str(&pts_z14, "kind", "connection") && !has_str(&pts_z14, "kind", "tap"),
        "connection and tap nodes should render via power-junction, not power-point"
    );
    assert_eq!(
        junction_pts
            .iter()
            .filter(|f| {
                !matches!(f.get("on_busbar"), Some(Value::Bool(true)))
                    && as_int(f.get("max_voltage")) == Some(33_000)
                    && as_int(f.get("min_tier")) == Some(1)
                    && as_int(f.get("max_tier")) == Some(1)
            })
            .count(),
        1,
        "outside-substation power=connection 1143 should emit an overhead junction dot (33 kV, tier 1)"
    );
    assert_eq!(
        junction_pts
            .iter()
            .filter(|f| {
                !matches!(f.get("on_busbar"), Some(Value::Bool(true)))
                    && as_int(f.get("max_voltage")) == Some(15_000)
                    && as_int(f.get("min_tier")) == Some(-1)
                    && as_int(f.get("max_tier")) == Some(1)
            })
            .count(),
        1,
        "outside-substation power=tap 1147 at overhead-to-cable transition should emit min_tier=-1, max_tier=1"
    );
    assert_eq!(
        junction_pts
            .iter()
            .filter(|f| as_int(f.get("max_voltage")) == Some(12_000))
            .count(),
        0,
        "power=connection 1150 with jumper=no must not emit a connection dot"
    );
    assert_eq!(
        junction_pts
            .iter()
            .filter(|f| as_int(f.get("max_voltage")) == Some(11_000))
            .count(),
        0,
        "untagged outside-substation T-junction 1153 must not emit a connection dot"
    );
    assert_eq!(
        junction_pts
            .iter()
            .filter(|f| as_int(f.get("max_voltage")) == Some(22_000))
            .count(),
        0,
        "busbar T-junction at power=portal node 1157 must not emit a connection dot"
    );
    // Mixed-tier support transitions emit riser_only=true in power-junction (no dot in top-down,
    // voltage-colored vertical jumper in 3D) and min_tier<=0..max_tier>=1 on power-point (including poles):
    assert!(
        junction_pts.iter().any(|f| {
            matches!(f.get("riser_only"), Some(Value::Bool(true)))
                && matches!(f.get("on_busbar"), Some(Value::Bool(true)))
                && as_int(f.get("min_tier")) == Some(0)
                && as_int(f.get("max_tier")) == Some(1)
        }),
        "mixed-tier portal 1112 (busbar 2090 + overhead line 2092) should emit riser_only=true in power-junction"
    );
    assert_eq!(
        junction_pts
            .iter()
            .filter(|f| {
                matches!(f.get("riser_only"), Some(Value::Bool(true)))
                    && as_int(f.get("max_voltage")) == Some(18_000)
                    && as_int(f.get("min_tier")) == Some(-1)
                    && as_int(f.get("max_tier")) == Some(1)
            })
            .count(),
        1,
        "riser pole 1161 (18 kV overhead-to-cable) should emit a riser_only=true mixed-tier junction"
    );
    assert_eq!(
        junction_pts
            .iter()
            .filter(|f| {
                matches!(f.get("riser_only"), Some(Value::Bool(true)))
                    && as_int(f.get("max_voltage")) == Some(19_000)
                    && as_int(f.get("min_tier")) == Some(0)
                    && as_int(f.get("max_tier")) == Some(1)
            })
            .count(),
        1,
        "riser tower 1164 (19 kV overhead-to-bay) should emit a riser_only=true mixed-tier junction"
    );
    assert!(
        pts_z14.iter().any(|f| {
            matches!(f.get("kind"), Some(Value::String(s)) if s == "pole")
                && matches!(f.get("name"), Some(Value::String(s)) if s == "Test Riser Pole")
                && matches!(f.get("has_riser"), Some(Value::Bool(true)))
        }),
        "riser pole 1161 should emit has_riser=true on power-point so web replaces support_mast with jumper"
    );
    assert!(
        pts_z14.iter().any(|f| {
            matches!(f.get("kind"), Some(Value::String(s)) if s == "tower")
                && matches!(f.get("name"), Some(Value::String(s)) if s == "Test Riser Tower")
                && as_int(f.get("min_tier")) == Some(0)
                && as_int(f.get("max_tier")) == Some(1)
                && as_int(f.get("line_max_voltage")) == Some(19_000)
                && matches!(f.get("has_riser"), Some(Value::Bool(true)))
        }),
        "riser tower 1164 should emit min_tier=0, max_tier=1, line_max_voltage=19000, and has_riser=true on power-point"
    );
    assert!(has_str(&pts_z14, "compensator", "synchronous_condenser"));
    assert!(has_str(&pts_z14, "compensator", "statcom"));
    assert!(has_str(&pts_z14, "switch", "circuit_breaker"));
    assert!(
        pts_z14.iter().any(|f| {
            matches!(f.get("kind"), Some(Value::String(s)) if s == "switch")
                && matches!(f.get("switch"), Some(Value::String(s)) if s == "circuit_breaker")
                && as_int(f.get("angle")) == Some(90)
                && as_int(f.get("min_tier")) == Some(0)
                && as_int(f.get("max_tier")) == Some(0)
        }),
        "z14 power-point should emit angle=90 and min_tier=0, max_tier=0 for breaker 1106 on busbar 2090 (ignoring non-connecting flyover 2102)"
    );
    assert!(
        pts_z14.iter().any(|f| {
            matches!(f.get("kind"), Some(Value::String(s)) if s == "switch")
                && matches!(f.get("name"), Some(Value::String(s)) if s == "Test Overhead Switch")
                && as_int(f.get("min_tier")) == Some(1)
                && as_int(f.get("max_tier")) == Some(1)
        }),
        "overhead line-mounted switch 1140 on way 2104 should emit min_tier=1, max_tier=1"
    );
    assert!(
        pts_z14.iter().any(|f| {
            matches!(f.get("kind"), Some(Value::String(s)) if s == "switch")
                && matches!(f.get("name"), Some(Value::String(s)) if s == "Test Collinear Switch")
                && as_int(f.get("angle")) == Some(90)
        }),
        "4-way switch 1166 should orient along its collinear E-W pair (angle=90) rather than an angled bay leg"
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
                && as_int(f.get("max_voltage")) == Some(230_000)
                && as_int(f.get("voltage2")) == Some(115_000)
                && f.get("voltage_pretty").is_none()
                && as_int(f.get("angle")) == Some(90)
                && as_int(f.get("min_tier")) == Some(0)
                && as_int(f.get("max_tier")) == Some(0)
        }),
        "z14 power-point should emit transformer subtype, rating, numeric primary/secondary voltages, angle=90, and tier=0"
    );
    assert!(
        pts_z14.iter().any(|f| {
            matches!(f.get("kind"), Some(Value::String(s)) if s == "portal")
                && as_int(f.get("angle")) == Some(90)
                && as_int(f.get("min_tier")) == Some(0)
                && as_int(f.get("max_tier")) == Some(1)
                && matches!(f.get("has_riser"), Some(Value::Bool(true)))
        }),
        "z14 power-point should align portal 1112 to busbar 2090 (angle=90), span min_tier=0..max_tier=1, and emit has_riser=true"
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

    let vft: Option<(String, Option<String>)> = sqlx::query_as(
        "SELECT kind, transformer FROM power_point WHERE osm_type = 'N' AND osm_id = 503",
    )
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(
        vft,
        Some((
            "transformer".to_owned(),
            Some("variable_frequency".to_owned())
        )),
        "transformer=variable_frequency must preserve raw transformer tags instead of mutating to converter"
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

    let switchable_row = sqlx::query(
        "SELECT normally_open, transmission_system FROM power_line WHERE osm_id = 2014",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        !switchable_row.get::<bool, _>("normally_open"),
        "transmission_system=switchable busbar 2014 should keep raw normally_open=false"
    );
    assert_eq!(
        switchable_row
            .get::<Option<String>, _>("transmission_system")
            .as_deref(),
        Some("switchable"),
        "transmission_system=switchable busbar 2014 should preserve transmission_system"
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
    let split_parts: Vec<(i64, Option<String>)> = sqlx::query_as(
        "SELECT part_idx, grid_id FROM power_grid_line_split \
         WHERE osm_id = 2015 ORDER BY part_idx",
    )
    .fetch_all(&pool)
    .await
    .unwrap();
    assert_eq!(
        split_parts,
        vec![(0, Some(grid_400.clone())), (1, Some(grid_115.clone()))],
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
            "SELECT kind, normally_open, jumper FROM power_point WHERE osm_type = 'N' AND osm_id = $1",
        )
        .bind(nid)
        .fetch_optional(&pool)
        .await
        .unwrap()
        .unwrap_or_else(|| panic!("jumper=no node {nid} must exist in power_point"));
        assert_eq!(row.get::<String, _>("kind"), expected_kind);
        assert!(
            !row.get::<bool, _>("normally_open"),
            "jumper=no node {nid} should keep raw normally_open=false"
        );
        assert_eq!(
            row.get::<Option<String>, _>("jumper").as_deref(),
            Some("no"),
            "jumper=no node {nid} should preserve raw jumper=no"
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
                && props.get("circuit_rels").is_none()
        }),
        "z8 split features for way 2015 should emit per-part circuit_ids and omit circuit_rels below z13"
    );
    let (x13_split, y13_split) = tile_coords(49.505, 6.015, 13);
    let mvt_z13_split = fetch_tile(&pool, 13, x13_split, y13_split).await;
    let lines_z13_split = layer_features(&mvt_z13_split, "power-line");
    let split_feats_z13: Vec<_> = lines_z13_split
        .iter()
        .filter(|props| as_int(props.get("osm_id")) == Some(2015))
        .collect();
    assert_eq!(
        split_feats_z13.len(),
        2,
        "z13 raw MVT should emit 2 split features for way 2015"
    );
    assert!(
        split_feats_z13.iter().all(|props| {
            matches!(props.get("circuit_ids"), Some(Value::String(s)) if s.starts_with(';') && s.ends_with(';'))
                && matches!(props.get("circuit_rels"), Some(Value::String(s)) if s.contains("\"k\":"))
        }),
        "z13 split features for way 2015 should emit per-part circuit_ids and circuit_rels"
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
async fn delta_circuit_pass_fast_stage2_and_advisory_lock() {
    use powermap::worker::delta::{
        DeltaCircuitOutcome, pending_dirty_count, try_run_delta_circuit_pass,
        try_run_fast_stage2_solve,
    };
    use powermap::worker::grid::{GRID_SOLVE_ADVISORY_LOCK_KEY, try_compute_and_store_grids};

    let _delta_guard = DELTA_E2E_LOCK.lock().await;
    let pool = connect().await;

    sqlx::query("DELETE FROM power_grid_dirty")
        .execute(&pool)
        .await
        .expect("clear power_grid_dirty");

    // 1. Trigger noise rejection: <40 kV or untagged lines outside substations, plain tower, and
    //    pure power_line.name metadata update must not enqueue into power_grid_dirty.
    sqlx::query(
        "INSERT INTO power_line (
             osm_id, kind, construction, disused, normally_open, voltages, max_voltage, is_dc, geom
         ) VALUES
             (990001, 'line', false, false, false, ARRAY[20000], 20000, false,
              ST_Transform(ST_SetSRID(ST_MakeLine(ST_MakePoint(5.50, 49.10), ST_MakePoint(5.55, 49.10)), 4326), 3857)),
             (990002, 'minor_line', false, false, false, ARRAY[]::int4[], NULL, false,
              ST_Transform(ST_SetSRID(ST_MakeLine(ST_MakePoint(5.50, 49.12), ST_MakePoint(5.55, 49.12)), 4326), 3857))",
    )
    .execute(&pool)
    .await
    .expect("insert noise lines");

    sqlx::query(
        "INSERT INTO power_point (
             osm_type, osm_id, kind, construction, disused, normally_open, is_dc, geom
         ) VALUES (
             'N', 990004, 'tower', false, false, false, false,
             ST_Transform(ST_SetSRID(ST_MakePoint(5.50, 49.14), 4326), 3857)
         )",
    )
    .execute(&pool)
    .await
    .expect("insert non-barrier tower");

    assert_eq!(
        pending_dirty_count(&pool).await.unwrap(),
        0,
        "noise inserts (<40 kV, minor_line, plain tower) must not enqueue into power_grid_dirty"
    );

    // 2. Insert an isolated 230 kV AC test line + mapped circuit far from fixture features,
    //    verify Stage 1 delta detects topology_changed=true and Fast Stage 2 assigns a grid_id.
    sqlx::query(
        "INSERT INTO planet_osm_ways (id, nodes) VALUES (990020, ARRAY[990201, 990202])
         ON CONFLICT (id) DO UPDATE SET nodes = EXCLUDED.nodes",
    )
    .execute(&pool)
    .await
    .expect("insert synthetic slim way 990020");

    sqlx::query(
        "INSERT INTO power_line (
             osm_id, kind, construction, disused, normally_open, voltages, max_voltage,
             frequency, is_dc, geom
         ) VALUES (
             990020, 'line', false, false, false, ARRAY[230000], 230000, '50', false,
             ST_Transform(ST_SetSRID(ST_MakeLine(ST_MakePoint(5.00, 49.00), ST_MakePoint(5.25, 49.00)), 4326), 3857)
         )",
    )
    .execute(&pool)
    .await
    .expect("insert 230 kV test line 990020");

    sqlx::query(
        r#"INSERT INTO power_circuit (
             osm_id, kind, construction, disused, normally_open, voltages, max_voltage,
             frequency, is_dc, name, way_ids, members
         ) VALUES (
             990021, 'circuit', false, false, false, ARRAY[230000], 230000, '50', false,
             'Delta Test Circuit', ARRAY[990020::bigint],
             '[{"type":"w","id":990020,"role":"line"}]'::jsonb
         )"#,
    )
    .execute(&pool)
    .await
    .expect("insert test circuit 990021");

    assert!(pending_dirty_count(&pool).await.unwrap() >= 1);

    let delta_add = try_run_delta_circuit_pass(&pool)
        .await
        .expect("Stage 1 delta pass for added circuit 990021");
    match delta_add {
        DeltaCircuitOutcome::Applied(summary) => {
            assert!(
                summary.topology_changed,
                "adding new mapped circuit 990021 must report topology_changed=true"
            );
        }
        other => panic!("expected DeltaCircuitOutcome::Applied, got {other:?}"),
    }
    assert_eq!(pending_dirty_count(&pool).await.unwrap(), 0);

    let before_fixture_km: f64 = sqlx::query_scalar(
        "SELECT gs.approx_km FROM power_grid_stats gs
         JOIN power_grid_membership gm ON gm.grid_id = gs.grid_id
         WHERE gm.osm_type = 'W' AND gm.osm_id = 2001",
    )
    .fetch_one(&pool)
    .await
    .expect("query fixture grid approx_km before fast Stage 2");

    let fast_s2 = try_run_fast_stage2_solve(&pool)
        .await
        .expect("fast Stage 2 solve after delta add")
        .expect("fast Stage 2 should acquire lock");
    assert!(fast_s2.circuits_changed >= 1);

    let after_fixture_km: f64 = sqlx::query_scalar(
        "SELECT gs.approx_km FROM power_grid_stats gs
         JOIN power_grid_membership gm ON gm.grid_id = gs.grid_id
         WHERE gm.osm_type = 'W' AND gm.osm_id = 2001",
    )
    .fetch_one(&pool)
    .await
    .expect("query fixture grid approx_km after fast Stage 2");
    assert_eq!(
        after_fixture_km, before_fixture_km,
        "fast Stage 2 must not clobber approx_km on unaffected grids"
    );

    let c990021_grid: Option<String> =
        sqlx::query_scalar("SELECT grid_id FROM power_solved_circuit WHERE circuit_id = 990021")
            .fetch_one(&pool)
            .await
            .expect("query solved circuit 990021");
    assert_eq!(
        c990021_grid.as_deref(),
        Some("#990020"),
        "fast Stage 2 should assign deterministic unnamed grid_id #990020 to new circuit 990021"
    );

    // 3. Pure metadata rename on power_circuit updates power_circuit_summary via Stage 1 delta
    //    with topology_changed=false (no Stage 2 needed!).
    sqlx::query("UPDATE power_circuit SET name = 'Delta Renamed Circuit' WHERE osm_id = 990021")
        .execute(&pool)
        .await
        .expect("rename circuit 990021");
    assert_eq!(pending_dirty_count(&pool).await.unwrap(), 1);

    let delta_meta = try_run_delta_circuit_pass(&pool)
        .await
        .expect("Stage 1 delta pass for metadata rename");
    match delta_meta {
        DeltaCircuitOutcome::Applied(summary) => {
            assert!(
                !summary.topology_changed,
                "pure circuit name rename must report topology_changed=false"
            );
        }
        other => panic!("expected DeltaCircuitOutcome::Applied, got {other:?}"),
    }
    let renamed_json: String = sqlx::query_scalar(
        "SELECT circuits FROM power_circuit_summary WHERE member_kind = 'L' AND osm_type = 'W' AND osm_id = 990020",
    )
    .fetch_one(&pool)
    .await
    .expect("query updated power_circuit_summary");
    assert!(
        renamed_json.contains("Delta Renamed Circuit"),
        "power_circuit_summary should reflect renamed circuit immediately: {renamed_json}"
    );

    // 4. Pure metadata update on power_line.name must NOT enqueue into power_grid_dirty.
    sqlx::query("UPDATE power_line SET name = 'Ignored Line Rename' WHERE osm_id = 990020")
        .execute(&pool)
        .await
        .expect("rename line 990020");
    assert_eq!(pending_dirty_count(&pool).await.unwrap(), 0);

    // 5. Advisory lock prevents overlapping delta & full passes.
    let mut lock_conn = pool
        .acquire()
        .await
        .expect("acquire second connection for advisory lock test");
    let got_lock: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(GRID_SOLVE_ADVISORY_LOCK_KEY)
        .fetch_one(&mut *lock_conn)
        .await
        .expect("acquire advisory lock");
    assert!(got_lock);

    assert_eq!(
        try_run_delta_circuit_pass(&pool).await.unwrap(),
        DeltaCircuitOutcome::Locked
    );
    assert!(try_compute_and_store_grids(&pool).await.unwrap().is_none());

    sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(GRID_SOLVE_ADVISORY_LOCK_KEY)
        .execute(&mut *lock_conn)
        .await
        .expect("release advisory lock");
    drop(lock_conn);

    // Cleanup synthetic rows and re-run delta + fast Stage 2 to leave DB spotless.
    sqlx::query("DELETE FROM power_circuit WHERE osm_id = 990021")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM power_line WHERE osm_id IN (990001, 990002, 990020)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM power_point WHERE osm_type = 'N' AND osm_id = 990004")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM planet_osm_ways WHERE id = 990020")
        .execute(&pool)
        .await
        .unwrap();
    let _ = try_run_delta_circuit_pass(&pool).await.unwrap();
    let _ = try_run_fast_stage2_solve(&pool).await.unwrap();
    assert_eq!(pending_dirty_count(&pool).await.unwrap(), 0);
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
        "SELECT circuit_ids, elem->>'name' AS name, (elem->>'mv')::integer AS mv, \
                elem->>'op' AS op, elem->>'start' AS start_date, \
                (elem->>'km')::double precision AS km, \
                elem->>'subs' AS subs, \
                jsonb_array_length(elem->'bbox') AS bbox_len, \
                COALESCE(jsonb_array_length(elem->'edges'), 0) AS edge_len \
         FROM power_circuit_summary, \
              LATERAL jsonb_array_elements(circuits::jsonb) AS elem \
         WHERE member_kind = 'L' AND osm_type = 'W' AND osm_id = 2001 \
           AND (elem->>'id')::bigint = 1003",
    )
    .fetch_one(&pool)
    .await
    .expect("power_circuit_summary missing circuit 1003 for way 2001");
    assert!(
        rel1003_row.get::<i32, _>("edge_len") >= 1,
        "connected circuit 1003 should project neighbor edges into power_circuit_summary"
    );
    assert!(
        rel1003_row
            .get::<String, _>("circuit_ids")
            .contains(";1003;")
    );
    assert_eq!(rel1003_row.get::<String, _>("name"), "Test 400kV Circuit 1");
    assert_eq!(rel1003_row.get::<i32, _>("mv"), 400_000);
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

    // 4. z12 power_tile keeps lightweight `circuit_ids` for highlighting while omitting
    //    heavy `circuit_rels` / `sub_solver` JSON payloads; z13+ emits full `circuit_rels`
    //    on canonical `power-line` and `power-point` layers (deduplicated out of `power-polygon`).
    let (x12, y12) = tile_coords(49.616, 6.136, 12);
    let mvt12 = fetch_tile(&pool, 12, x12, y12).await;
    let lines12 = layer_features(&mvt12, "power-line");
    let points12 = layer_features(&mvt12, "power-point");
    let polys12 = layer_features(&mvt12, "power-polygon");
    let outlines12 = layer_features(&mvt12, "power-polygon-outline");

    let way2001_z12 = lines12
        .iter()
        .find(|p| as_int(p.get("osm_id")) == Some(2001))
        .expect("way 2001 missing from z12 power-line");
    assert!(matches!(
        way2001_z12.get("circuit_ids"),
        Some(Value::String(s)) if s.contains(";1003;")
    ));
    assert!(
        way2001_z12.get("circuit_rels").is_none(),
        "z12 power-line should omit circuit_rels below z13"
    );

    let sub2009_z12 = points12
        .iter()
        .find(|p| as_int(p.get("osm_id")) == Some(2009))
        .expect("substation W2009 missing from z12 power-point");
    assert!(matches!(
        sub2009_z12.get("circuit_ids"),
        Some(Value::String(s)) if s.contains(";1003;")
    ));
    assert!(
        sub2009_z12.get("circuit_rels").is_none() && sub2009_z12.get("sub_solver").is_none(),
        "z12 power-point should omit circuit_rels and sub_solver below z13"
    );

    let sub2009_poly_z12 = polys12
        .iter()
        .find(|p| as_int(p.get("osm_id")) == Some(2009))
        .expect("substation W2009 missing from z12 power-polygon");
    assert!(matches!(
        sub2009_poly_z12.get("circuit_ids"),
        Some(Value::String(s)) if s.contains(";1003;")
    ));
    assert!(
        sub2009_poly_z12.get("circuit_rels").is_none()
            && sub2009_poly_z12.get("sub_solver").is_none(),
        "power-polygon should omit deduplicated circuit_rels and sub_solver"
    );

    assert!(
        outlines12.iter().any(|p| matches!(
            p.get("circuit_ids"),
            Some(Value::String(s)) if s.contains(";1003;")
        )),
        "z12 power-polygon-outline missing circuit_ids for substation W2009"
    );

    // z13 emits full `circuit_rels` on lines and canonical substation points, while
    // `power-polygon` stays deduplicated (circuit_ids only, no circuit_rels / sub_solver).
    let (x13, y13) = tile_coords(49.616, 6.136, 13);
    let mvt13 = fetch_tile(&pool, 13, x13, y13).await;
    let lines13 = layer_features(&mvt13, "power-line");
    let points13 = layer_features(&mvt13, "power-point");
    let polys13 = layer_features(&mvt13, "power-polygon");

    let way2001 = lines13
        .iter()
        .find(|p| as_int(p.get("osm_id")) == Some(2001))
        .expect("way 2001 missing from z13 power-line");
    assert!(matches!(
        way2001.get("circuit_ids"),
        Some(Value::String(s)) if s.contains(";1003;")
    ));
    let way2001_rels = match way2001.get("circuit_rels") {
        Some(Value::String(s)) => s.as_str(),
        other => panic!("expected circuit_rels string on way 2001 at z13, got {other:?}"),
    };
    assert!(
        way2001_rels.contains("1003")
            && way2001_rels.contains("Test Grid Co")
            && way2001_rels.contains("\"k\": \"mapped_circuit\"")
            && way2001_rels.contains("\"g\":")
            && !way2001_rels.contains("\"syn\":"),
        "way 2001 circuit_rels missing expected circuit 1003 slim metadata: {way2001_rels}"
    );

    let sub2009 = points13
        .iter()
        .find(|p| as_int(p.get("osm_id")) == Some(2009))
        .expect("substation W2009 missing from z13 power-point");
    assert!(matches!(
        sub2009.get("circuit_ids"),
        Some(Value::String(s)) if s.contains(";1003;")
    ));
    assert!(matches!(
        sub2009.get("circuit_rels"),
        Some(Value::String(s)) if s.contains("Test 400kV Circuit 1")
    ));

    let sub2009_poly = polys13
        .iter()
        .find(|p| as_int(p.get("osm_id")) == Some(2009))
        .expect("substation W2009 missing from z13 power-polygon");
    assert!(matches!(
        sub2009_poly.get("circuit_ids"),
        Some(Value::String(s)) if s.contains(";1003;")
    ));
    assert!(
        sub2009_poly.get("circuit_rels").is_none() && sub2009_poly.get("sub_solver").is_none(),
        "z13 power-polygon should omit circuit_rels and sub_solver (canonical home is power-point)"
    );

    // Legacy route=power relation 1004 on way 2029 is treated identically at z13.
    let (x29, y29) = tile_coords(49.6225, 6.150, 13);
    let mvt29 = fetch_tile(&pool, 13, x29, y29).await;
    let lines29 = layer_features(&mvt29, "power-line");
    let way2029 = lines29
        .iter()
        .find(|p| as_int(p.get("osm_id")) == Some(2029))
        .expect("way 2029 missing from z13 power-line");
    assert!(matches!(
        way2029.get("circuit_ids"),
        Some(Value::String(s)) if s.contains(";1004;")
    ));
    assert!(matches!(
        way2029.get("circuit_rels"),
        Some(Value::String(s)) if s.contains("Legacy 115kV Route") && s.contains("\"nb\": true")
    ));

    // Multi-circuit shared-pylon way 2030 lists both circuits 1005 and 1006.
    let (x30, y30) = tile_coords(49.660, 6.195, 13);
    let mvt30 = fetch_tile(&pool, 13, x30, y30).await;
    let lines30 = layer_features(&mvt30, "power-line");
    let way2030 = lines30
        .iter()
        .find(|p| as_int(p.get("osm_id")) == Some(2030))
        .expect("way 2030 missing from z13 power-line");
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

    // z11-z13 lines keep 5 cm collinear simplification; z14 preserves vertices verbatim
    // so shared junction dots never drift off simplified busbars on the 8192 MVT grid.
    let (tol13, tol14): (f64, f64) = sqlx::query_as(
        "SELECT power_line_simplify_tol(13, power_mvt_unit(13)),
                power_line_simplify_tol(14, power_mvt_unit(14))",
    )
    .fetch_one(&pool)
    .await
    .expect("query power_line_simplify_tol");
    assert!(
        (tol13 - 0.05).abs() < 1e-9,
        "expected z13 tol=0.05, got {tol13}"
    );
    assert_eq!(
        tol14, 0.0,
        "expected z14 tol=0.0 to preserve shared vertices"
    );

    // Verify a diagonal collinear busbar (Maple Valley 1106940387) drops its middle
    // vertex under z13's 5 cm simplify tolerance, while z14 (tol=0.0) keeps exact
    // 0.0 MVT-unit alignment with the quantized junction dot at node 10128981495.
    let (z13_pts, z14_dist): (i32, f64) = sqlx::query_as(
        "WITH src AS (
            SELECT
                ST_Transform(ST_GeomFromText(
                    'LINESTRING(-122.1892198 47.4698599, -122.1889391 47.4695980, -122.1887925 47.4694613)',
                    4326), 3857) AS line_g,
                ST_Transform(ST_GeomFromText('POINT(-122.1889391 47.4695980)', 4326), 3857) AS pt_g,
                ST_TileEnvelope(14, 2631, 5731) AS env
        )
        SELECT
            ST_NPoints(ST_Simplify(line_g, power_line_simplify_tol(13, power_mvt_unit(13)))),
            ST_Distance(
                ST_AsMVTGeom(line_g, env, 8192, 128, true),
                ST_AsMVTGeom(pt_g, env, 8192, 256, true)
            )
        FROM src",
    )
    .fetch_one(&pool)
    .await
    .expect("query diagonal busbar MVT alignment");
    assert_eq!(
        z13_pts, 2,
        "z13 5 cm simplify should collapse collinear mid-vertex"
    );
    assert_eq!(
        z14_dist, 0.0,
        "z14 unsimplified diagonal busbar must pass directly through quantized junction dot"
    );
}

#[tokio::test]
async fn point_move_dirty_trigger_collects_old_and_new_geometries() {
    let _delta_guard = DELTA_E2E_LOCK.lock().await;
    let pool = connect().await;
    sqlx::query("DELETE FROM power_point WHERE osm_type = 'N' AND osm_id = 990101")
        .execute(&pool)
        .await
        .expect("cleanup stale switch N990101");
    sqlx::query("DELETE FROM power_grid_dirty")
        .execute(&pool)
        .await
        .expect("clear power_grid_dirty");

    sqlx::query(
        "INSERT INTO power_point (
             osm_type, osm_id, kind, construction, disused, normally_open, is_dc, geom
         ) VALUES (
             'N', 990101, 'switch', false, false, true, false,
             ST_Transform(ST_SetSRID(ST_MakePoint(5.10, 49.05), 4326), 3857)
         )",
    )
    .execute(&pool)
    .await
    .expect("insert barrier switch N990101");

    sqlx::query("DELETE FROM power_grid_dirty")
        .execute(&pool)
        .await
        .expect("reset power_grid_dirty before move");

    sqlx::query(
        "UPDATE power_point
         SET geom = ST_Transform(ST_SetSRID(ST_MakePoint(5.15, 49.08), 4326), 3857)
         WHERE osm_type = 'N' AND osm_id = 990101",
    )
    .execute(&pool)
    .await
    .expect("move barrier switch N990101");

    let npts: i32 = sqlx::query_scalar(
        "SELECT ST_NPoints(geom)
         FROM power_grid_dirty
         WHERE table_kind = 'P' AND osm_type = 'N' AND osm_id = 990101",
    )
    .fetch_one(&pool)
    .await
    .expect("dirty row for moved point");
    assert_eq!(
        npts, 2,
        "moving a barrier point must collect both old and new geometries into power_grid_dirty"
    );

    sqlx::query("DELETE FROM power_point WHERE osm_type = 'N' AND osm_id = 990101")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("DELETE FROM power_grid_dirty")
        .execute(&pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn scoped_stage3_inheritance_reconciles_nearby_point_in_delta_and_fast_stage2() {
    use powermap::worker::grid::delta::{try_run_delta_circuit_pass, try_run_fast_stage2_solve};

    let _delta_guard = DELTA_E2E_LOCK.lock().await;
    let pool = connect().await;
    sqlx::query("DELETE FROM power_point WHERE osm_type = 'N' AND osm_id = 990102")
        .execute(&pool)
        .await
        .expect("cleanup stale plant point N990102");
    sqlx::query("DELETE FROM power_grid_dirty")
        .execute(&pool)
        .await
        .expect("clear power_grid_dirty");

    // Insert a seed plant point right at fixture line 2001's start vertex (within 30m),
    // verify Stage 1 delta attaches its inherited grid_id and cleanup removes it cleanly.
    sqlx::query(
        "INSERT INTO power_point (
             osm_type, osm_id, kind, construction, disused, normally_open, is_dc, name, geom
         )
         SELECT
             'N', 990102, 'plant', false, false, false, false, 'Scoped Stage 3 Plant',
             ST_StartPoint(l.geom)
         FROM power_line l
         WHERE l.osm_id = 2001",
    )
    .execute(&pool)
    .await
    .expect("insert plant point N990102");

    let expected_gid: String = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'W' AND osm_id = 2001",
    )
    .fetch_one(&pool)
    .await
    .expect("fixture way 2001 grid_id");

    // Touch way 2001 geometry slightly or mark it dirty indirectly via a harmless update so
    // Stage 1 delta runs with N990102 in scope and projects Stage 3 membership.
    let _ = try_run_delta_circuit_pass(&pool)
        .await
        .expect("Stage 1 delta pass for N990102");

    let inherited: Option<String> = sqlx::query_scalar(
        "SELECT grid_id FROM power_grid_membership WHERE osm_type = 'N' AND osm_id = 990102",
    )
    .fetch_optional(&pool)
    .await
    .expect("query N990102 grid_id");
    assert_eq!(
        inherited.as_deref(),
        Some(expected_gid.as_str()),
        "scoped Stage 3 in Stage 1 delta should attach nearby plant point to way 2001's grid"
    );

    sqlx::query("DELETE FROM power_point WHERE osm_type = 'N' AND osm_id = 990102")
        .execute(&pool)
        .await
        .unwrap();
    let _ = try_run_delta_circuit_pass(&pool).await.unwrap();
    let _ = try_run_fast_stage2_solve(&pool).await.unwrap();
}

#[tokio::test]
async fn declarative_schema_fingerprints_and_orphan_index_reconcile() {
    use powermap::worker::reconcile::{
        ReconcileSchemaReport, pg_index_is_valid, reconcile_declarative_schema,
    };
    use std::path::Path;

    let pool = connect().await;

    let solver_fp: Option<String> =
        sqlx::query_scalar("SELECT value FROM powermap_meta WHERE key = 'schema_solver'")
            .fetch_optional(&pool)
            .await
            .expect("read schema_solver meta key");
    assert!(
        solver_fp.is_some(),
        "expected schema_solver in powermap_meta"
    );

    let mv_fp: Option<String> = sqlx::query_scalar(
        "SELECT value FROM powermap_meta WHERE key = 'schema_mv:power_line_lowzoom'",
    )
    .fetch_optional(&pool)
    .await
    .expect("read schema_mv:power_line_lowzoom meta key");
    assert!(
        mv_fp.is_some(),
        "expected schema_mv:power_line_lowzoom in powermap_meta"
    );

    let idx_keys: Vec<String> = sqlx::query_scalar(
        "SELECT key FROM powermap_meta WHERE starts_with(key, 'schema_idx:') ORDER BY key",
    )
    .fetch_all(&pool)
    .await
    .expect("list schema_idx:* keys");
    assert!(
        idx_keys.len() >= 20,
        "expected at least 20 schema_idx:* keys, got {}",
        idx_keys.len()
    );
    for key in &idx_keys {
        let idx_name = key.strip_prefix("schema_idx:").unwrap();
        assert!(
            pg_index_is_valid(&pool, idx_name)
                .await
                .expect("check pg_index validity"),
            "expected valid pg_index entry for {idx_name}"
        );
    }

    // Create an orphaned tracked index on powermap_meta so concurrent drop runs
    // cleanly without taking locks on spatial/matview tables used by sibling E2E tests.
    sqlx::raw_sql(
        "CREATE INDEX IF NOT EXISTS power_reconcile_orphan_test_idx ON powermap_meta (value);",
    )
    .execute(&pool)
    .await
    .expect("create temporary orphan index");
    sqlx::query(
        "INSERT INTO powermap_meta (key, value)
         VALUES ('schema_idx:power_reconcile_orphan_test_idx', 'legacy')
         ON CONFLICT (key) DO UPDATE SET value = EXCLUDED.value",
    )
    .execute(&pool)
    .await
    .expect("seed orphan schema_idx key");

    let report = reconcile_declarative_schema(&pool, Path::new("sql"))
        .await
        .expect("reconcile declarative schema");
    assert_eq!(
        report,
        ReconcileSchemaReport {
            solver_reset: false,
            matviews_rebuilt: Vec::new(),
            indexes_rebuilt: Vec::new(),
            indexes_dropped: vec!["power_reconcile_orphan_test_idx".to_owned()],
        }
    );

    let orphan_regclass: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('public.power_reconcile_orphan_test_idx')::text")
            .fetch_one(&pool)
            .await
            .expect("verify orphan index dropped");
    assert_eq!(orphan_regclass, None);

    let second = reconcile_declarative_schema(&pool, Path::new("sql"))
        .await
        .expect("second reconcile must be a no-op");
    assert_eq!(second, ReconcileSchemaReport::default());
}
