//! `POST /route_area`: cheapest route to any tile of an area.

use std::collections::HashMap;
use std::sync::Arc;

use arc_swap::ArcSwap;
use axum::{body::Body, http::{Request, StatusCode}};
use http_body_util::BodyExt;
use navpath_core::snapshot::{pack_coord, write_snapshot_v8, SnapshotSections};
use navpath_service::{build_router, AppState, SnapshotState};
use serde_json::{json, Value};
use tempfile::NamedTempFile;
use tower::ServiceExt;

/// Two 27-tile columns at x=3200/3202 (y 3200..=3226) joined ONLY across the top at
/// (3201,3226); a walk-isolated cell at (3205,3200) entered through a door from
/// (3202,3200); a distant cell at (3300,3200); and a global teleport (cost 10000) landing
/// at (3200,3210). Cardinal walk edges only (300 ms per step).
fn make_snapshot() -> tempfile::TempPath {
    // Stop every in-place search after 3 pops, so these tests also cover handing a started
    // search to a worker thread (`/route_batch` never splits one: see the comparison there).
    std::env::set_var("NAVPATH_INLINE_POPS", "3");
    let tmp = NamedTempFile::new().unwrap();
    let path = tmp.path().to_path_buf();
    let mut tiles: Vec<(i32, i32)> = Vec::new();
    for y in 3200..=3226 {
        tiles.push((3200, y));
        tiles.push((3202, y));
    }
    tiles.push((3201, 3226));
    tiles.push((3205, 3200));
    tiles.push((3300, 3200));
    tiles.sort_by_key(|&(x, y)| pack_coord(x, y, 0));
    let index: HashMap<(i32, i32), u32> = tiles.iter().enumerate().map(|(i, &t)| (t, i as u32)).collect();
    let coords_packed: Vec<u32> = tiles.iter().map(|&(x, y)| pack_coord(x, y, 0)).collect();
    let mut walk_offsets: Vec<u32> = vec![0];
    let mut walk_dst: Vec<u32> = Vec::new();
    for &(x, y) in &tiles {
        // Ascending direction-bit order: left, bottom, right, top.
        for n in [(x - 1, y), (x, y - 1), (x + 1, y), (x, y + 1)] {
            if let Some(&v) = index.get(&n) {
                walk_dst.push(v);
            }
        }
        walk_offsets.push(walk_dst.len() as u32);
    }
    let walk_diag = vec![0u8; walk_dst.len().div_ceil(8)];
    // Components: west+east columns+connector = 0, isolated cell = 1, far cell = 2.
    let comp: Vec<u16> = tiles
        .iter()
        .map(|&t| if t == (3205, 3200) { 1 } else if t == (3300, 3200) { 2 } else { 0 })
        .collect();

    // Door (3202,3200) -> (3205,3200), plus the synthetic 0->0 carrier of the global.
    let macro_src = vec![index[&(3202, 3200)], 0];
    let macro_dst = vec![index[&(3205, 3200)], 0];
    let meta0: Vec<u8> = b"{}".to_vec();
    let meta1: Vec<u8> = json!({
        "global": [{ "dst": index[&(3200, 3210)], "cost_ms": 10000.0, "steps": [{"kind": "npc"}], "requirements": [] }]
    })
    .to_string()
    .into_bytes();
    let mut blob = meta0.clone();
    blob.extend_from_slice(&meta1);
    write_snapshot_v8(
        &path,
        &SnapshotSections {
            coords_packed: &coords_packed,
            walk_offsets: &walk_offsets,
            walk_dst: &walk_dst,
            walk_diag: &walk_diag,
            comp: &comp,
            walk_components: 3,
            macro_src: &macro_src,
            macro_dst: &macro_dst,
            macro_w: &[600.0, 0.0],
            macro_kind_first: &[1, 0],
            macro_id_first: &[7, 0],
            macro_meta_offs: &[0, meta0.len() as u32],
            macro_meta_lens: &[meta0.len() as u32, meta1.len() as u32],
            macro_meta_blob: &blob,
            req_tags: &[],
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

fn app_for(path: &std::path::Path, with_comp_graph: bool) -> axum::Router {
    build_router(state_for(path, with_comp_graph))
}

fn state_for(path: &std::path::Path, with_comp_graph: bool) -> AppState {
    let opened = navpath_core::Snapshot::open(path).unwrap();
    let (neighbors, neighbors_rev, globals, macro_lookup) = navpath_service::engine_adapter::build_neighbor_provider(&opened);
    let comp_graph = with_comp_graph.then(|| {
        Arc::new(navpath_service::engine_adapter::build_component_graph(&opened, &globals, &[], &macro_lookup))
    });
    AppState {
        current: Arc::new(ArcSwap::from_pointee(SnapshotState {
            path: path.to_path_buf(),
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
            comp_graph,
            canonical_grid: None,
            profile_cache: navpath_service::new_profile_cache(),
            subpath_cache: navpath_service::new_subpath_cache(),
            warm_state: Default::default(), danger: None,
        })),
        search_permits: navpath_service::default_search_permits(),
        metrics: Arc::new(navpath_service::Metrics::default()),
        ctx_pool: navpath_service::ContextPool::new(),
        ready: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    }
}

async fn post(app: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value, String) {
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
    let status = res.status();
    let bytes = res.into_body().collect().await.unwrap().to_bytes();
    let text = String::from_utf8_lossy(&bytes).to_string();
    (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null), text)
}

fn tile(x: i32, y: i32) -> Value {
    json!({"wx": x, "wy": y, "plane": 0})
}

fn area(x0: i32, y0: i32, x1: i32, y1: i32) -> Value {
    json!({"min_wx": x0, "min_wy": y0, "max_wx": x1, "max_wy": y1, "plane": 0})
}

#[tokio::test]
async fn ends_on_the_first_reachable_area_tile() {
    let snap = make_snapshot();
    for comp_graph in [false, true] {
        let app = app_for(&snap, comp_graph);
        for seed in [Value::Null, json!(42)] {
            // East column from the west column's foot: up 26, across 2 = 28 steps; the
            // column's foot (3202,3200) would be 54.
            let (st, v, _) = post(&app, "/route_area", json!({
                "start": tile(3200, 3200), "goal_area": area(3202, 3200, 3202, 3226), "seed": seed,
            })).await;
            assert_eq!(st, StatusCode::OK, "{v}");
            assert_eq!(v["found"], json!(true), "{v}");
            assert_eq!(v["goal_reached"], tile(3202, 3226), "{v}");
            assert_eq!(v["length_tiles"], json!(29), "{v}");
            let cost = v["cost"].as_f64().unwrap();
            if seed.is_null() {
                assert_eq!(cost, 28.0 * 300.0);
            } else {
                assert!((cost - 8400.0).abs() < 28.0 * 0.1 + 1e-3, "{cost}");
            }
            // Only the column's top tile can be entered first.
            assert_eq!(v["goal_tiles_resolved"], json!(27), "{v}");
            assert_eq!(v["goal_tiles_searched"], json!(1), "{v}");
            // The path ends on the reached tile and holds no earlier area tile.
            let path: Vec<u64> = v["path"].as_array().unwrap().iter().map(|x| x.as_u64().unwrap()).collect();
            assert_eq!(path.len(), 29);
        }
    }
}

#[tokio::test]
async fn teleport_and_door_landings_inside_the_area_count() {
    let snap = make_snapshot();
    let app = app_for(&snap, true);
    // The door lands on the isolated cell: an interior tile only a macro edge reaches.
    let (st, v, _) = post(&app, "/route_area", json!({
        "start": tile(3202, 3200), "goal_area": area(3204, 3199, 3206, 3201),
    })).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["goal_reached"], tile(3205, 3200), "{v}");
    assert_eq!(v["cost"], json!(600.0), "{v}");

    // Virtual start (off the snapshot): the only way in is the global teleport, which
    // lands INSIDE the west-column area (3200, 3205..3215) — its landing tile wins.
    let (st, v, _) = post(&app, "/route_area", json!({
        "start": {"wx": 3100, "wy": 3100, "plane": 0}, "goal_area": area(3200, 3205, 3200, 3215),
    })).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["found"], json!(true), "{v}");
    assert_eq!(v["goal_reached"], tile(3200, 3210), "{v}");
    assert_eq!(v["cost"], json!(10000.0), "{v}");
}

#[tokio::test]
async fn start_inside_the_area_is_free_and_unreachable_areas_are_not_found() {
    let snap = make_snapshot();
    for comp_graph in [false, true] {
        let app = app_for(&snap, comp_graph);
        let (_, v, _) = post(&app, "/route_area", json!({
            "start": tile(3200, 3205), "goal_area": area(3199, 3203, 3201, 3207),
        })).await;
        assert_eq!(v["found"], json!(true), "{v}");
        assert_eq!(v["cost"], json!(0.0), "{v}");
        assert_eq!(v["goal_reached"], tile(3200, 3205), "{v}");

        let (st, v, text) = post(&app, "/route_area", json!({
            "start": tile(3200, 3200), "goal_tiles": [tile(3300, 3200)],
        })).await;
        assert_eq!(st, StatusCode::OK, "{v}");
        assert_eq!(v["found"], json!(false), "{v}");
        assert!(!text.contains("goal_reached"), "{text}");
    }
}

#[tokio::test]
async fn equal_cost_ties_follow_the_goal_preference() {
    let snap = make_snapshot();
    let app = app_for(&snap, true);
    // From the connector (3201,3226), (3200,3225) and (3202,3225) are both 2 steps.
    for (pref, want) in [(tile(3202, 3224), tile(3202, 3225)), (tile(3200, 3223), tile(3200, 3225))] {
        for _ in 0..3 {
            let (_, v, _) = post(&app, "/route_area", json!({
                "start": tile(3201, 3226), "goal": pref, "goal_tiles": [tile(3200, 3225), tile(3202, 3225)],
            })).await;
            assert_eq!(v["cost"], json!(600.0), "{v}");
            assert_eq!(v["goal_reached"], want, "{v}");
        }
    }
}

#[tokio::test]
async fn bad_requests() {
    let snap = make_snapshot();
    let app = app_for(&snap, true);
    let cases = [
        (json!({"start": tile(3200, 3200)}), "missing goal_area"),
        (json!({"goal_area": area(3200, 3200, 3201, 3201)}), "missing start"),
        (json!({"start": tile(3200, 3200), "goal_area": area(3400, 3400, 3410, 3410)}), "no goal_area tile in snapshot"),
        (json!({"start": tile(3200, 3200), "goal_area": area(3210, 3200, 3200, 3210)}), "must be >="),
        (json!({"start": tile(3200, 3200), "goal_area": area(3000, 3000, 3064, 3063)}), "goal_area too large"),
    ];
    for (body, msg) in cases {
        let (st, _, text) = post(&app, "/route_area", body.clone()).await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{body}: {text}");
        assert!(text.contains(msg), "{body}: {text}");
    }
    // goal_tiles may span planes: a plane-1 tile that does not exist is just skipped.
    let (st, v, _) = post(&app, "/route_area", json!({
        "start": tile(3200, 3200), "goal_tiles": [{"wx": 3200, "wy": 3201, "plane": 1}, tile(3200, 3202)],
    })).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["goal_reached"], tile(3200, 3202), "{v}");
}

#[tokio::test]
async fn single_tile_route_is_unchanged() {
    // /route keeps its contract: no goal_reached, area fields ignored.
    let snap = make_snapshot();
    let app = app_for(&snap, true);
    let (st, v, text) = post(&app, "/route", json!({
        "start": tile(3200, 3200), "goal": tile(3202, 3200), "goal_area": area(3202, 3200, 3202, 3226),
    })).await;
    assert_eq!(st, StatusCode::OK, "{v}");
    assert_eq!(v["cost"], json!(54.0 * 300.0), "{v}");
    assert!(!text.contains("goal_reached"), "{text}");
}

/// `avoidDangerAreas` (default on): a flagged stretch of the west column. Walking
/// (3200,3200) -> (3200,3215) crosses it; the global teleport (10000 ms) lands at
/// (3200,3210), past it. Also guards the caches: a penalized detour must never be served
/// to an `avoidDangerAreas=0` request (route cache or sub-path slices), nor vice versa.
#[tokio::test]
async fn danger_areas_are_avoided_unless_disabled() {
    let snap = make_snapshot();
    let opened = navpath_core::Snapshot::open(&snap).unwrap();
    let areas = vec![navpath_service::danger::DangerArea { min_x: 3200, max_x: 3200, min_y: 3205, max_y: 3207, plane: Some(0) }];
    let danger = Arc::new(navpath_service::danger::DangerAreas::build(&opened, snap.to_path_buf(), areas, 1_000_000.0));
    assert_eq!(danger.tiles, 3);
    let (neighbors, neighbors_rev, globals, macro_lookup) = navpath_service::engine_adapter::build_neighbor_provider(&opened);
    let comp_graph = Some(Arc::new(navpath_service::engine_adapter::build_component_graph(&opened, &globals, &[], &macro_lookup)));
    let state = AppState {
        current: Arc::new(ArcSwap::from_pointee(SnapshotState {
            path: snap.to_path_buf(),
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
            comp_graph,
            canonical_grid: None,
            profile_cache: navpath_service::new_profile_cache(),
            subpath_cache: navpath_service::new_subpath_cache(),
            warm_state: Default::default(),
            danger: Some(danger),
        })),
        search_permits: navpath_service::default_search_permits(),
        metrics: Arc::new(navpath_service::Metrics::default()),
        ctx_pool: navpath_service::ContextPool::new(),
        ready: Arc::new(std::sync::atomic::AtomicBool::new(true)),
    };
    let app = build_router(state);
    let route = |s: (i32, i32), g: (i32, i32), avoid: Option<Value>| {
        let reqs = match avoid {
            Some(v) => json!([{"key": "avoidDangerAreas", "value": v}]),
            None => json!([]),
        };
        let app = app.clone();
        async move {
            let (st, v, _) = post(&app, "/route", json!({
                "start": tile(s.0, s.1), "goal": tile(g.0, g.1), "profile": {"requirements": reqs},
                "options": {"return_geometry": true},
            })).await;
            assert_eq!(st, StatusCode::OK, "{v}");
            assert_eq!(v["found"], json!(true), "{v}");
            let geo: Vec<(i64, i64)> = v["geometry"].as_array().unwrap().iter()
                .map(|t| (t[0].as_i64().unwrap(), t[1].as_i64().unwrap())).collect();
            let in_danger = geo.iter().filter(|&&(x, y)| x == 3200 && (3205..=3207).contains(&y)).count();
            (v["cost"].as_f64().unwrap(), in_danger)
        }
    };
    let walk = 15.0 * 300.0;
    let detour = 10000.0 + 5.0 * 300.0;
    // Interleaved so every answer could come from a cache filled by the other kind.
    for _ in 0..2 {
        assert_eq!(route((3200, 3200), (3200, 3215), None).await, (detour, 0));
        assert_eq!(route((3200, 3200), (3200, 3215), Some(json!(0))).await, (walk, 3));
        assert_eq!(route((3200, 3200), (3200, 3215), Some(json!(false))).await, (walk, 3));
        assert_eq!(route((3200, 3200), (3200, 3215), Some(json!(1))).await, (detour, 0));
        // A slice of either route (sub-path cache candidates).
        assert_eq!(route((3200, 3201), (3200, 3214), Some(json!("0"))).await, (13.0 * 300.0, 3));
        assert_eq!(route((3200, 3201), (3200, 3214), None).await, (10000.0 + 4.0 * 300.0, 0));
    }
    // Goal inside the area: entered (strictly required), from the cheaper side.
    assert_eq!(route((3200, 3200), (3200, 3206), None).await, (6.0 * 300.0, 2));
    // Routes that never touch the area are unaffected.
    assert_eq!(route((3202, 3200), (3202, 3210), None).await, (10.0 * 300.0, 0));
}

/// The response `cost` is the sum of the actions' `cost_ms` (walk steps at 300 ms,
/// Surge/Dive hops at one tick each), on both endpoints, whether the actions are
/// requested or not.
#[tokio::test]
async fn cost_is_the_actions_sum_on_both_endpoints() {
    let snap = make_snapshot();
    let app = app_for(&snap, true);
    let abilities = json!({
        "surge": {"enabled": true, "charges": 2, "cooldown_ms": 10200},
        "dive": {"enabled": true, "cooldown_ms": 10200},
    });
    // The west column, straight up: 26 steps.
    let walk = 26.0 * 300.0;
    for (hops, opts) in [(false, json!({})), (false, json!({"only_actions": true})), (true, json!({})), (true, json!({"only_actions": true}))] {
        let mut body = json!({"start": tile(3200, 3200), "goal": tile(3200, 3226), "options": opts});
        let mut area_body = json!({"start": tile(3200, 3200), "goal_tiles": [tile(3200, 3226)], "options": opts});
        if hops {
            for (k, v) in abilities.as_object().unwrap() {
                body[k] = v.clone();
                area_body[k] = v.clone();
            }
        }
        let (st, r, _) = post(&app, "/route", body).await;
        assert_eq!(st, StatusCode::OK, "{r}");
        let (st, a, _) = post(&app, "/route_area", area_body).await;
        assert_eq!(st, StatusCode::OK, "{a}");
        let cost = r["cost"].as_f64().unwrap();
        assert_eq!(cost, a["cost"].as_f64().unwrap(), "/route and /route_area disagree: {r} vs {a}");
        if hops {
            assert!(cost < walk, "hops must shorten the walk: {cost}");
        } else {
            assert_eq!(cost, walk);
        }
        for v in [&r, &a] {
            if let Some(actions) = v["actions"].as_array() {
                let sum: f64 = actions.iter().map(|x| x["cost_ms"].as_f64().unwrap()).sum();
                assert_eq!(sum, cost, "{v}");
                let hop_count = actions.iter().filter(|x| x["type"] == "surge" || x["type"] == "dive").count();
                assert_eq!(hop_count > 0, hops, "{v}");
            }
        }
    }
}

/// `/route_batch` answers each leg as `/route` does, in order, whatever the thread count.
#[tokio::test(flavor = "multi_thread")]
async fn batch_matches_single_routes() {
    let snap = make_snapshot();
    let tiles: Vec<(i32, i32)> = (3200..=3226).step_by(5).flat_map(|y| [(3200, y), (3202, y)]).chain([(3205, 3200), (3300, 3200), (9, 9)]).collect();
    let mut legs = Vec::new();
    for &a in &tiles {
        for &b in &tiles {
            if b != (9, 9) {
                legs.push((a, b)); // (9, 9) is off the map: a virtual start
            }
        }
    }
    let raw: Vec<Value> = legs.iter().map(|&(a, b)| json!([a.0, a.1, 0, b.0, b.1, 0])).collect();
    let options = json!({"return_geometry": true, "only_actions": false});
    let surge = json!({"enabled": true, "charges": 2, "cooldown_ms": 10200});
    for comp_graph in [false, true] {
        let state = state_for(&snap, comp_graph);
        let metrics = state.metrics.clone();
        let app = build_router(state);
        for threads in [Value::Null, json!(1), json!(5), json!(1000)] {
            let mut body = json!({"legs": raw, "options": options, "surge": surge});
            if !threads.is_null() {
                body["threads"] = threads;
            }
            let (st, v, text) = post(&app, "/route_batch", body).await;
            assert_eq!(st, StatusCode::OK, "{text}");
            let out = v["legs"].as_array().unwrap();
            assert_eq!(out.len(), legs.len());
            let mut found = 0;
            for (&(a, b), leg) in legs.iter().zip(out) {
                let (st, one, _) = post(&app, "/route", json!({"start": tile(a.0, a.1), "goal": tile(b.0, b.1), "options": options, "surge": surge})).await;
                assert_eq!(st, StatusCode::OK);
                assert_eq!(leg["found"], one["found"], "{a:?} -> {b:?}");
                for k in ["length_tiles", "path", "actions", "geometry"] {
                    assert_eq!(leg[k], one[k], "{k} of {a:?} -> {b:?}");
                }
                if leg["found"] == json!(true) {
                    assert_eq!(leg["cost"], one["cost"]);
                    found += 1;
                }
            }
            assert!(found > legs.len() / 2, "{found} of {}", legs.len());
        }
        // Some of the single routes finished in place, the others were split.
        let inline = metrics.inline_searches.load(std::sync::atomic::Ordering::Relaxed) as usize;
        assert!(inline > 0 && inline < 4 * legs.len(), "{inline}");
    }
}

#[tokio::test]
async fn batch_limits_and_errors() {
    let snap = make_snapshot();
    let state = state_for(&snap, true);
    let (permits, metrics) = (state.search_permits.clone(), state.metrics.clone());
    let app = build_router(state);
    // An unknown goal fails its own leg only.
    let (st, v, _) = post(&app, "/route_batch", json!({"legs": [[3200, 3200, 0, 1, 1, 0], [3200, 3200, 0, 3200, 3201, 0]]})).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(v["legs"][0], json!({"found": false, "cost": null, "length_tiles": 0, "error": "goal tile not found in snapshot"}));
    assert_eq!((&v["legs"][1]["found"], &v["legs"][1]["cost"]), (&json!(true), &json!(300.0)));
    let (st, v, _) = post(&app, "/route_batch", json!({"legs": []})).await;
    assert_eq!((st, &v["legs"]), (StatusCode::OK, &json!([])));
    let many = vec![[3200, 3200, 0, 3200, 3201, 0]; navpath_service::routes::MAX_BATCH_LEGS + 1];
    assert_eq!(post(&app, "/route_batch", json!({"legs": many})).await.0, StatusCode::BAD_REQUEST);
    assert_eq!(post(&app, "/route_batch", json!({"legs": [[1, 2, 3]]})).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(post(&app, "/route_batch", json!({"legs": [], "profile": {"requirements": 3}})).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    // Every permit is returned; with none free the batch is refused, with one it still runs.
    assert_eq!(permits.available(), permits.total());
    let mut held: Vec<_> = std::iter::from_fn(|| permits.try_acquire()).collect();
    let body = json!({"legs": vec![[3200, 3200, 0, 3202, 3200, 0]; 64], "threads": 8});
    assert_eq!(post(&app, "/route_batch", body.clone()).await.0, StatusCode::SERVICE_UNAVAILABLE);
    held.pop();
    let (st, v, _) = post(&app, "/route_batch", body).await;
    assert_eq!((st, v["legs"].as_array().unwrap().len()), (StatusCode::OK, 64));
    assert_eq!(permits.available(), 1);
    assert_eq!(metrics.batch_errors.load(std::sync::atomic::Ordering::Relaxed), 1);
}

/// A profile is resolved from its bytes once, and a different profile is never confused
/// with it; malformed ones keep the status they had when the body was parsed whole.
#[tokio::test]
async fn profiles_are_reused_only_when_identical() {
    let snap = make_snapshot();
    let state = state_for(&snap, true);
    let cache = state.current.load().profile_cache.clone();
    let app = build_router(state);
    let count = || cache.resolved.lock().unwrap().len();
    let go = |profile: Value| json!({"start": tile(3200, 3200), "goal": tile(3202, 3200), "profile": profile});
    let a = json!({"requirements": [{"key": "coins", "value": 5}]});
    for _ in 0..3 {
        assert_eq!(post(&app, "/route", go(a.clone())).await.0, StatusCode::OK);
    }
    assert_eq!(count(), 1);
    assert_eq!(post(&app, "/route_area", json!({"start": tile(3200, 3200), "goal_area": area(3202, 3200, 3202, 3201), "profile": a})).await.0, StatusCode::OK);
    assert_eq!(count(), 1);
    for i in 0..40 {
        assert_eq!(post(&app, "/route", go(json!({"requirements": [{"key": "coins", "value": 100 + i}]}))).await.0, StatusCode::OK);
    }
    assert_eq!(count(), 16);
    for bad in [json!(3), json!({"requirements": [{"key": 1}]}), Value::Null] {
        assert_eq!(post(&app, "/route", go(bad)).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    }
}

/// `profile_id` stands for the profile it was given for, on every endpoint, and an id the
/// service does not hold is refused instead of routing with some other profile.
#[tokio::test(flavor = "multi_thread")]
async fn profile_ids_stand_for_their_profile() {
    let snap = make_snapshot();
    let app = app_for(&snap, true);
    let profiles = [json!({}), json!({"requirements": [{"key": "coins", "value": 5}]}), json!({"requirements": [{"key": "coins", "value": 5000}]})];
    let mut ids = Vec::new();
    for p in &profiles {
        let (st, v, text) = post(&app, "/profile", p.clone()).await;
        assert_eq!(st, StatusCode::OK, "{text}");
        ids.push(v["profile_id"].clone());
        assert_eq!(post(&app, "/profile", p.clone()).await.1["profile_id"], v["profile_id"]);
    }
    assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2]);
    let bodies = [
        ("/route", json!({"start": tile(3200, 3200), "goal": tile(3202, 3226), "options": {"return_geometry": true}})),
        ("/route_area", json!({"start": tile(3200, 3200), "goal_area": area(3201, 3225, 3202, 3226), "options": {"return_geometry": true}})),
        ("/route_batch", json!({"legs": [[3200, 3200, 0, 3202, 3226, 0]], "options": {"return_geometry": true}})),
    ];
    let clean = |mut v: Value| {
        for k in ["duration_us", "duration_ms"] {
            v.as_object_mut().unwrap().remove(k);
        }
        v
    };
    for (path, body) in &bodies {
        for (p, id) in profiles.iter().zip(&ids) {
            let with = |k: &str, v: &Value| {
                let mut b = body.clone();
                b[k] = v.clone();
                b
            };
            let (st, full, _) = post(&app, path, with("profile", p)).await;
            assert_eq!(st, StatusCode::OK);
            let (st, short, _) = post(&app, path, with("profile_id", id)).await;
            assert_eq!(st, StatusCode::OK);
            assert_eq!(clean(full), clean(short), "{path} {p}");
        }
        let mut b = body.clone();
        b["profile_id"] = json!("0123456789abcdef0123456789abcdef");
        assert_eq!(post(&app, path, b).await.0, StatusCode::CONFLICT, "{path}");
    }
    assert_eq!(post(&app, "/profile", json!({"requirements": 3})).await.0, StatusCode::UNPROCESSABLE_ENTITY);
    // Sixteen other profiles later the first id is forgotten; registering brings it back.
    for i in 0..16 {
        post(&app, "/profile", json!({"requirements": [{"key": "coins", "value": 100 + i}]})).await;
    }
    let by_id = json!({"start": tile(3200, 3200), "goal": tile(3202, 3200), "profile_id": ids[1]});
    assert_eq!(post(&app, "/route", by_id.clone()).await.0, StatusCode::CONFLICT);
    assert_eq!(post(&app, "/profile", profiles[1].clone()).await.1["profile_id"], ids[1]);
    assert_eq!(post(&app, "/route", by_id).await.0, StatusCode::OK);
}

/// A client that goes away stops its batch: the remaining legs are not searched and every
/// permit comes back.
#[tokio::test(flavor = "multi_thread")]
async fn a_dropped_batch_stops_and_returns_its_permits() {
    use std::sync::atomic::Ordering::Relaxed;
    use std::time::Duration;
    let snap = make_snapshot();
    let state = state_for(&snap, true);
    let (permits, metrics) = (state.search_permits.clone(), state.metrics.clone());
    let app = build_router(state);
    let legs = navpath_service::routes::MAX_BATCH_LEGS;
    let body = json!({"legs": vec![[3200, 3200, 0, 3202, 3226, 0]; legs], "threads": 1});
    let dropped = tokio::time::timeout(Duration::from_millis(1), post(&app, "/route_batch", body)).await.is_err();
    for _ in 0..500 {
        if permits.available() == permits.total() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(permits.available(), permits.total());
    let found = metrics.batch_found.load(Relaxed) as usize;
    assert!(dropped && found < legs, "dropped {dropped}, {found} of {legs} legs searched");
}
