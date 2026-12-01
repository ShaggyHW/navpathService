//! Origin gates (`profile.originGates`): a gated global teleport is usable only from the
//! nav-web tiles inside its key's areas — walked to, priced with the walk, never taken
//! from the start like an ordinary global.

use std::collections::HashMap;
use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::{body::Body, http::{Request, StatusCode}};
use http_body_util::BodyExt;
use navpath_core::eligibility::{encode_opbits, fnv1a32, Op};
use navpath_core::snapshot::{pack_coord, write_snapshot_v8, SnapshotSections};
use navpath_service::{build_router, AppState, SnapshotState};
use serde_json::{json, Value};
use tempfile::NamedTempFile;
use tower::ServiceExt;

const KEY: &str = "hasDiscOfReturning";
const REQ_ID: u32 = 640;
const DISC_MS: f64 = 2900.0;
/// The isolated landing (Behind the Scenes): its own component, no walk edges.
const LANDING: (i32, i32, i32) = (1183, 5396, 1);

/// A walkable line x 3200..=3210 at y 3200 (plane 0), plus the isolated landing. One
/// global teleport (the disc) lands there for 2900 ms and requires `hasDiscOfReturning >= 1`.
fn make_snapshot() -> tempfile::TempPath {
    let tmp = NamedTempFile::new().unwrap();
    let path = tmp.path().to_path_buf();

    let mut tiles: Vec<(i32, i32, i32)> = (3200..=3210).map(|x| (x, 3200, 0)).collect();
    tiles.push(LANDING);
    tiles.sort_by_key(|&(x, y, p)| pack_coord(x, y, p));
    let index: HashMap<(i32, i32, i32), u32> = tiles.iter().enumerate().map(|(i, &t)| (t, i as u32)).collect();
    let coords_packed: Vec<u32> = tiles.iter().map(|&(x, y, p)| pack_coord(x, y, p)).collect();

    let mut walk_offsets: Vec<u32> = vec![0];
    let mut walk_dst: Vec<u32> = Vec::new();
    for &(x, y, p) in &tiles {
        for n in [(x + 1, y, p), (x - 1, y, p)] {
            if let Some(&v) = index.get(&n) {
                walk_dst.push(v);
            }
        }
        walk_offsets.push(walk_dst.len() as u32);
    }
    let walk_diag = vec![0u8; walk_dst.len().div_ceil(8).max(1)];
    let comp: Vec<u16> = tiles.iter().map(|&t| if t == LANDING { 1 } else { 0 }).collect();

    // The carrier edge (0 -> 0) holds the globals in its metadata.
    let landing = index[&LANDING];
    let meta = json!({"global": [{
        "dst": landing,
        "cost_ms": DISC_MS,
        "steps": [{"kind": "item", "item_id": 37592, "action": "Scan"}],
        "requirements": [REQ_ID]
    }]})
    .to_string()
    .into_bytes();

    let req_tags: Vec<u32> = vec![REQ_ID, fnv1a32(&KEY.to_ascii_lowercase()), encode_opbits(Op::Ge, true), 1];

    write_snapshot_v8(
        &path,
        &SnapshotSections {
            coords_packed: &coords_packed,
            walk_offsets: &walk_offsets,
            walk_dst: &walk_dst,
            walk_diag: &walk_diag,
            comp: &comp,
            walk_components: 2,
            macro_src: &[0],
            macro_dst: &[0],
            macro_w: &[0.0],
            macro_kind_first: &[0],
            macro_id_first: &[0],
            macro_meta_offs: &[0],
            macro_meta_lens: &[meta.len() as u32],
            macro_meta_blob: &meta,
            req_tags: &req_tags,
            landmarks: &[],
            lm_tab: &[],
            fairy_nodes: &[],
            fairy_cost_ms: &[],
            fairy_meta_offs: &[],
            fairy_meta_lens: &[],
            fairy_meta_blob: &[],
        },
    )
    .expect("write snapshot");
    tmp.into_temp_path()
}

fn app(snap_path: &tempfile::TempPath) -> axum::Router {
    let opened = navpath_core::Snapshot::open(snap_path).unwrap();
    let (neighbors, neighbors_rev, globals, macro_lookup) = navpath_service::engine_adapter::build_neighbor_provider(&opened);
    assert_eq!(globals.len(), 1, "fixture has one global teleport");
    let state = AppState {
        current: Arc::new(ArcSwap::from_pointee(SnapshotState {
            path: snap_path.to_path_buf(),
            snapshot: Some(Arc::new(opened)),
            neighbors: Some(Arc::new(neighbors)),
            neighbors_rev: Some(Arc::new(neighbors_rev)),
            globals: Arc::new(globals),
            macro_lookup: Arc::new(macro_lookup),
            loaded_at_unix: 123,
            snapshot_hash_hex: None,
            route_cache: navpath_service::new_route_cache(),
            seed_shadow: navpath_service::new_seed_shadow(),
            fairy_rings: Arc::new(Vec::new()),
            node_to_fairy_ring: Arc::new(navpath_service::FxHashMap::default()),
            comp_graph: None,
            canonical_grid: None,
            profile_cache: navpath_service::new_profile_cache(),
            subpath_cache: navpath_service::new_subpath_cache(),
            warm_state: Default::default(),
            danger: None,
        })),
        search_permits: navpath_service::default_search_permits(),
        metrics: Arc::new(navpath_service::Metrics::default()),
        ctx_pool: navpath_service::ContextPool::new(),
        ready: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    build_router(state)
}

async fn post(app: &axum::Router, uri: &str, body: Value) -> Value {
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&bytes).unwrap()
}

fn route_body(start_x: i32, has_disc: i32, gates: Option<Value>) -> Value {
    let mut profile = json!({"requirements": [{"key": KEY, "value": has_disc}]});
    if let Some(g) = gates {
        profile["originGates"] = g;
    }
    json!({
        "start": {"wx": start_x, "wy": 3200, "plane": 0},
        "goal": {"wx": LANDING.0, "wy": LANDING.1, "plane": LANDING.2},
        "profile": profile,
        "options": {"only_actions": true}
    })
}

fn gate(x1: i32, x2: i32) -> Value {
    json!([{"key": KEY, "areas": [[x1, 3200, x2, 3200, 0]]}])
}

fn types(v: &Value) -> Vec<String> {
    v["actions"].as_array().map_or(Vec::new(), |a| a.iter().map(|x| x["type"].as_str().unwrap_or("").to_string()).collect())
}

#[tokio::test]
async fn ungated_global_is_taken_from_the_start() {
    let snap = make_snapshot();
    let app = app(&snap);
    let v = post(&app, "/route", route_body(3200, 1, None)).await;
    assert_eq!(v["found"], true);
    assert_eq!(v["cost"].as_f64().unwrap(), DISC_MS);
    assert_eq!(types(&v), vec!["item"]);
}

#[tokio::test]
async fn gated_global_walks_to_the_area_first() {
    let snap = make_snapshot();
    let app = app(&snap);
    // Gate on (3208,3200): walk 8 tiles (8 x 300 ms), then the disc.
    let v = post(&app, "/route", route_body(3200, 1, Some(gate(3208, 3208)))).await;
    assert_eq!(v["found"], true, "{v}");
    assert_eq!(v["cost"].as_f64().unwrap(), 8.0 * 300.0 + DISC_MS);
    let t = types(&v);
    assert_eq!(t.last().map(String::as_str), Some("item"), "{t:?}");
    let last = v["actions"].as_array().unwrap().last().unwrap();
    assert_eq!(last["from"]["min"], json!([3208, 3200, 0]), "{last}");
    assert_eq!(last["metadata"]["origin_gate"], json!(KEY.to_ascii_lowercase()));

    // A different gate is a different profile: no stale cache hit from the request above.
    let v = post(&app, "/route", route_body(3200, 1, Some(gate(3202, 3202)))).await;
    assert_eq!(v["cost"].as_f64().unwrap(), 2.0 * 300.0 + DISC_MS);

    // Starting inside the area: the disc at once.
    let v = post(&app, "/route", route_body(3208, 1, Some(gate(3208, 3208)))).await;
    assert_eq!(v["cost"].as_f64().unwrap(), DISC_MS);
    assert_eq!(types(&v), vec!["item"]);

    // Several tiles in the area: the nearest one wins.
    let v = post(&app, "/route", route_body(3200, 1, Some(gate(3204, 3209)))).await;
    assert_eq!(v["cost"].as_f64().unwrap(), 4.0 * 300.0 + DISC_MS);
}

#[tokio::test]
async fn gated_global_needs_its_key_and_a_web_tile() {
    let snap = make_snapshot();
    let app = app(&snap);
    // Key not satisfied: neither the gate nor the global applies.
    let v = post(&app, "/route", route_body(3200, 0, Some(gate(3208, 3208)))).await;
    assert_eq!(v["found"], false, "{v}");
    // Area with no nav-web tile: no source, no route.
    let v = post(&app, "/route", route_body(3200, 1, Some(json!([{"key": KEY, "areas": [[4000, 4000, 4002, 4002, 0]]}])))).await;
    assert_eq!(v["found"], false, "{v}");
    // A gate naming a key no requirement uses changes nothing.
    let v = post(&app, "/route", route_body(3200, 1, Some(json!([{"key": "someOtherKey", "areas": [[3208, 3200, 3208, 3200, 0]]}])))).await;
    assert_eq!(v["cost"].as_f64().unwrap(), DISC_MS);
}

#[tokio::test]
async fn off_graph_start_walks_to_the_gate_after_entering() {
    // A start off the snapshot enters through an ordinary global only; the gated disc
    // is no such entry, so with nothing else there is no route.
    let snap = make_snapshot();
    let app = app(&snap);
    let mut body = route_body(3200, 1, Some(gate(3208, 3208)));
    body["start"] = json!({"wx": 5000, "wy": 5000, "plane": 0});
    let v = post(&app, "/route", body).await;
    assert_eq!(v["found"], false, "{v}");
}

#[tokio::test]
async fn route_area_honours_gates() {
    let snap = make_snapshot();
    let app = app(&snap);
    let mut body = route_body(3200, 1, Some(gate(3206, 3206)));
    body["goal_area"] = json!({"min_wx": LANDING.0, "min_wy": LANDING.1, "max_wx": LANDING.0, "max_wy": LANDING.1, "plane": LANDING.2});
    body.as_object_mut().unwrap().remove("goal");
    let v = post(&app, "/route_area", body).await;
    assert_eq!(v["found"], true, "{v}");
    assert_eq!(v["cost"].as_f64().unwrap(), 6.0 * 300.0 + DISC_MS);
}
