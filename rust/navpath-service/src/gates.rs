//! Origin gates: teleports a profile may take only from inside client-supplied areas.
//!
//! A request's `profile.originGates` is a list of `{key, areas}`. A global teleport whose
//! requirements name a gated `key` stops being an origin global (usable from anywhere):
//! the request mask forces that key's tags to false, so every existing globals path —
//! origin seeds, virtual starts, the reachability view, payload labelling — drops it.
//! Instead it becomes an *anchored* hop from every nav-web tile inside the key's areas
//! (see [`build_anchored`]), relaxed by the engine on pop like a fairy ring.
//!
//! The client owns the areas (the launcher's `Banking.BankLocation` list for the Disk of
//! returning), so adding a bank never touches the service, the sheet or the DB.
//! A profile without gates, or with gates naming no key in the snapshot, behaves exactly
//! as before (empty [`GateKey`]).

use std::sync::Arc;

use serde::Deserialize;
use tracing::warn;

use navpath_core::eligibility::{fnv1a32, EligibilityMask};
use navpath_core::engine::canonical::TileBox;
use navpath_core::Snapshot;

use crate::engine_adapter::GlobalTeleport;

/// One `profile.originGates` entry: the requirement key it gates and where it is usable.
/// Each area is `[minX, minY, maxX, maxY, plane]` (corners in either order).
#[derive(Debug, Clone, Deserialize)]
pub struct OriginGate {
    pub key: String,
    #[serde(default)]
    pub areas: Vec<[i32; 5]>,
}

/// Largest area (tiles) a gate may name; bigger ones are skipped with a warning so a typo
/// cannot make a request scan millions of tiles.
pub const MAX_AREA_TILES: i64 = 250_000;

/// The exact, lossless identity of a request's gating (part of the profile and route
/// cache keys, like the mask bits): per gated global, its index, then its area sets.
/// Empty = nothing gated.
pub type GateKey = Arc<[i32]>;

/// A normalised area: min <= max on both axes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GateArea {
    pub min_x: i32,
    pub min_y: i32,
    pub max_x: i32,
    pub max_y: i32,
    pub plane: i32,
}

impl GateArea {
    fn from_raw(a: &[i32; 5]) -> Self {
        GateArea {
            min_x: a[0].min(a[2]),
            min_y: a[1].min(a[3]),
            max_x: a[0].max(a[2]),
            max_y: a[1].max(a[3]),
            plane: a[4],
        }
    }

    pub fn contains(&self, x: i32, y: i32, plane: i32) -> bool {
        plane == self.plane && x >= self.min_x && x <= self.max_x && y >= self.min_y && y <= self.max_y
    }

    fn tiles(&self) -> i64 {
        (self.max_x - self.min_x + 1) as i64 * (self.max_y - self.min_y + 1) as i64
    }
}

/// A global teleport the request may take only inside its gated keys' areas.
#[derive(Debug, Clone)]
pub struct GatedGlobal {
    /// Index into the snapshot's globals.
    pub global: usize,
    pub dst: u32,
    pub cost: f32,
    /// The gated keys among its requirements (lowercased), one per area set.
    pub keys: Vec<String>,
    /// One area set per gated key; a tile qualifies when EVERY set contains it.
    pub area_sets: Vec<Vec<GateArea>>,
}

impl GatedGlobal {
    pub fn usable_at(&self, x: i32, y: i32, plane: i32) -> bool {
        self.area_sets.iter().all(|set| set.iter().any(|a| a.contains(x, y, plane)))
    }
}

/// What a request's gates resolved to.
#[derive(Debug, Clone, Default)]
pub struct RequestGates {
    /// The gated globals the request's ORIGINAL mask satisfied (sorted by global index).
    pub gated: Vec<GatedGlobal>,
    /// Lossless cache identity of `gated` (empty when nothing is gated).
    pub key: GateKey,
}

impl RequestGates {
    pub fn none() -> Self {
        RequestGates { gated: Vec::new(), key: Arc::from([] as [i32; 0]) }
    }

    pub fn is_empty(&self) -> bool {
        self.gated.is_empty()
    }

    /// The cheapest gated global landing on `dst` that is usable from `from`, as
    /// (global index, cost, gated keys). Used to label a path edge after the search.
    pub fn hop_to(&self, from: (i32, i32, i32), dst: u32) -> Option<&GatedGlobal> {
        self.gated
            .iter()
            .filter(|g| g.dst == dst && g.usable_at(from.0, from.1, from.2))
            .min_by(|a, b| a.cost.partial_cmp(&b.cost).unwrap_or(std::cmp::Ordering::Equal))
    }
}

fn norm_key(k: &str) -> String {
    k.trim().to_ascii_lowercase()
}

/// Resolve `gates` against the snapshot: force every gated key's requirement tags to
/// false in `mask` (so no path uses those globals as origin teleports) and collect the
/// gated globals the original mask allowed. `mask` is left untouched when no gate names
/// a key the snapshot's requirements use.
pub fn apply(
    snap: &Snapshot,
    globals: &[GlobalTeleport],
    gates: &[OriginGate],
    mask: &mut EligibilityMask,
) -> RequestGates {
    if gates.is_empty() {
        return RequestGates::none();
    }
    // Gate key hash -> (lowercased key, normalised areas). Several entries for one key
    // merge their areas.
    let mut by_hash: Vec<(u32, String, Vec<GateArea>)> = Vec::new();
    for g in gates {
        let key = norm_key(&g.key);
        if key.is_empty() {
            continue;
        }
        let h = fnv1a32(&key);
        let mut areas: Vec<GateArea> = Vec::with_capacity(g.areas.len());
        for raw in &g.areas {
            let a = GateArea::from_raw(raw);
            if a.tiles() > MAX_AREA_TILES {
                warn!(key = %key, ?a, tiles = a.tiles(), max = MAX_AREA_TILES, "origin gate area too large; skipped");
                continue;
            }
            areas.push(a);
        }
        match by_hash.iter_mut().find(|(hh, _, _)| *hh == h) {
            Some((_, _, v)) => v.extend(areas),
            None => by_hash.push((h, key, areas)),
        }
    }
    for (_, _, areas) in by_hash.iter_mut() {
        areas.sort_unstable();
        areas.dedup();
    }

    // Requirement tags (4 words each: req_id, key_id, opbits, value) naming a gated key.
    let words = snap.req_tags();
    let ntags = words.len() / 4;
    let mut tag_gate: Vec<Option<usize>> = vec![None; ntags];
    let mut any = false;
    for (t, slot) in tag_gate.iter_mut().enumerate() {
        let key_id = words[t * 4 + 1];
        if let Some(i) = by_hash.iter().position(|(h, _, _)| *h == key_id) {
            *slot = Some(i);
            any = true;
        }
    }
    if !any {
        return RequestGates::none();
    }

    // Gated globals the ORIGINAL mask satisfies (before forcing the gated tags off).
    let mut gated: Vec<GatedGlobal> = Vec::new();
    for (gi, g) in globals.iter().enumerate() {
        let mut gate_idx: Vec<usize> = g.reqs.iter().filter_map(|&t| tag_gate.get(t).copied().flatten()).collect();
        if gate_idx.is_empty() {
            continue;
        }
        if !g.reqs.iter().all(|&t| mask.is_satisfied(t)) {
            continue;
        }
        gate_idx.sort_unstable();
        gate_idx.dedup();
        gated.push(GatedGlobal {
            global: gi,
            dst: g.dst,
            cost: g.cost,
            keys: gate_idx.iter().map(|&i| by_hash[i].1.clone()).collect(),
            area_sets: gate_idx.iter().map(|&i| by_hash[i].2.clone()).collect(),
        });
    }

    for (t, slot) in tag_gate.iter().enumerate() {
        if slot.is_some() {
            if let Some(s) = mask.satisfied.get_mut(t) {
                *s = false;
            }
        }
    }

    // Lossless identity: [global, cost bits, sets, (areas, 5 ints each)...] per gated global.
    let mut key: Vec<i32> = Vec::new();
    for g in &gated {
        key.push(g.global as i32);
        key.push(g.cost.to_bits() as i32);
        key.push(g.area_sets.len() as i32);
        for set in &g.area_sets {
            key.push(set.len() as i32);
            for a in set {
                key.extend_from_slice(&[a.min_x, a.min_y, a.max_x, a.max_y, a.plane]);
            }
        }
    }
    RequestGates { gated, key: Arc::from(key) }
}

/// A profile's anchored hops in the engine's CSR shape (see
/// `navpath_core::engine::search::ExtraEdges`), plus their component edges for the
/// reachability view.
#[derive(Debug, Clone, Default)]
pub struct Anchored {
    pub sources: Vec<u32>,
    pub offsets: Vec<u32>,
    pub dests: Vec<(u32, f32)>,
    /// The areas the sources lie in (the engine's jumps stop inside them).
    pub boxes: Vec<TileBox>,
    /// Every distinct destination with its cheapest cost.
    pub landings: Vec<(u32, f32)>,
    /// (component of source, component of destination), sorted + deduped.
    pub comp_edges: Vec<(u16, u16)>,
}

impl Anchored {
    pub fn is_empty(&self) -> bool {
        self.sources.is_empty()
    }
}

/// Every nav-web tile inside a gated global's areas becomes a source of a hop to its
/// destination at the global's cost. Tiles off the web are skipped; an area without a
/// single web tile is logged (a bank added in an unmapped spot).
pub fn build_anchored(snap: &Snapshot, gated: &[GatedGlobal]) -> Anchored {
    let nodes = snap.counts().nodes;
    let mut edges: Vec<(u32, u32, f32)> = Vec::new();
    let mut boxes: Vec<TileBox> = Vec::new();
    for g in gated {
        if g.dst >= nodes {
            continue;
        }
        let Some(first) = g.area_sets.first() else { continue };
        for a in first {
            let b = TileBox { plane: a.plane, x0: a.min_x, y0: a.min_y, x1: a.max_x, y1: a.max_y };
            if !boxes.contains(&b) {
                boxes.push(b);
            }
            let mut found = 0usize;
            for y in a.min_y..=a.max_y {
                for x in a.min_x..=a.max_x {
                    if !g.usable_at(x, y, a.plane) {
                        continue;
                    }
                    if let Some(n) = snap.find_node(x, y, a.plane) {
                        found += 1;
                        if n != g.dst {
                            edges.push((n, g.dst, g.cost));
                        }
                    }
                }
            }
            if found == 0 {
                warn!(keys = ?g.keys, global = g.global, area = ?a, "origin gate area has no nav-web tile");
            }
        }
    }
    // Per (src, dst) keep the cheapest.
    edges.sort_unstable_by(|a, b| {
        a.0.cmp(&b.0).then(a.1.cmp(&b.1)).then(a.2.partial_cmp(&b.2).unwrap_or(std::cmp::Ordering::Equal))
    });
    edges.dedup_by(|b, a| a.0 == b.0 && a.1 == b.1);

    let mut out = Anchored { boxes, ..Anchored::default() };
    for &(s, d, w) in &edges {
        if out.sources.last() != Some(&s) {
            out.sources.push(s);
            out.offsets.push(out.dests.len() as u32);
        }
        out.dests.push((d, w));
    }
    out.offsets.push(out.dests.len() as u32);
    for &(d, w) in &out.dests {
        match out.landings.iter_mut().find(|l| l.0 == d) {
            Some(l) => l.1 = l.1.min(w),
            None => out.landings.push((d, w)),
        }
    }
    if out.sources.is_empty() {
        out.offsets.clear();
    }

    let comps = snap.comp_ids();
    if !comps.is_empty() {
        let mut ce: Vec<(u16, u16)> = edges
            .iter()
            .filter(|&&(s, d, _)| (s as usize) < comps.len() && (d as usize) < comps.len())
            .map(|&(s, d, _)| (comps[s as usize], comps[d as usize]))
            .filter(|(a, b)| a != b)
            .collect();
        ce.sort_unstable();
        ce.dedup();
        out.comp_edges = ce;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn area_normalises_and_contains() {
        let a = GateArea::from_raw(&[10, 20, 5, 15, 1]);
        assert_eq!((a.min_x, a.min_y, a.max_x, a.max_y, a.plane), (5, 15, 10, 20, 1));
        assert!(a.contains(5, 15, 1));
        assert!(a.contains(10, 20, 1));
        assert!(!a.contains(10, 20, 0));
        assert!(!a.contains(11, 20, 1));
        assert_eq!(a.tiles(), 36);
    }

    #[test]
    fn usable_at_needs_every_area_set() {
        let g = GatedGlobal {
            global: 0,
            dst: 1,
            cost: 1.0,
            keys: vec!["a".into(), "b".into()],
            area_sets: vec![
                vec![GateArea::from_raw(&[0, 0, 10, 10, 0])],
                vec![GateArea::from_raw(&[5, 5, 20, 20, 0])],
            ],
        };
        assert!(g.usable_at(7, 7, 0));
        assert!(!g.usable_at(2, 2, 0));
        assert!(!g.usable_at(15, 15, 0));
    }

    #[test]
    fn hop_to_picks_cheapest_usable() {
        let area = |a: [i32; 5]| vec![GateArea::from_raw(&a)];
        let rg = RequestGates {
            gated: vec![
                GatedGlobal { global: 0, dst: 9, cost: 5.0, keys: vec!["k".into()], area_sets: vec![area([0, 0, 3, 3, 0])] },
                GatedGlobal { global: 1, dst: 9, cost: 2.0, keys: vec!["k".into()], area_sets: vec![area([0, 0, 1, 1, 0])] },
            ],
            key: Arc::from([] as [i32; 0]),
        };
        assert_eq!(rg.hop_to((0, 0, 0), 9).map(|g| g.global), Some(1));
        assert_eq!(rg.hop_to((3, 3, 0), 9).map(|g| g.global), Some(0));
        assert!(rg.hop_to((4, 4, 0), 9).is_none());
        assert!(rg.hop_to((0, 0, 0), 8).is_none());
    }
}
