//! Surge and Dive: where the game lands a hop, and when a simple caster would cast one
//! along a route's walk.
//!
//! **Trajectory** (`greedy` / `ray` / `facing`): a port of the launcher's
//! `HopModel.greedy`, `HopModel.ray` and `HopModel.facing` (Cluetrainer's `dive_internal`
//! / `dive_far_internal`). A hop does not fly a straight line: each step takes the
//! diagonal toward the target if that diagonal step is walkable, else the x step, else
//! the y step, never leaving the rectangle spanned by start and target, so a hop slides
//! around corners. No step possible = the hop is refused. Dive = `greedy` to a tile
//! within [`HOP_RANGE`]; Surge = `ray`, the furthest tile 10..1 along one of 8 directions
//! that `greedy` reaches. "Walkable step" is the snapshot's walk edge (the builder's
//! `walk_mask` + `walk_edge_ok`), so it reproduces ~94 % of real hops (see the launcher's
//! docs/surge_dive_improvements, §0-§4).
//!
//! **Schedule** ([`plan_walk`]): a deliberately simple, slightly pessimistic caster —
//! none of the client's holds or end-of-walk scheduling. Along a walk, at each tile
//! reached, it casts a usable hop or walks on:
//! - gain (route tiles skipped) >= [`SURGE_MIN_GAIN`] / [`DIVE_MIN_GAIN`], and no hop
//!   with fewer than [`END_GATE_TILES`] walk tiles left;
//! - **pairs** (the client's `comboBonus`, END_AWARE_HOPS.md A.6): with both abilities
//!   ready, a Surge is also worth what the Dive from its landing adds over the Dive's best
//!   use now, so a short Surge that sets up a long Dive goes; and the caster takes the
//!   order (Surge → Dive or Dive → Surge, the Surge along the Dive's facing) that skips
//!   more tiles over both hops, ties to Surge first. The second hop of a pair goes from
//!   the first's landing on the next tick (a same-tick pair is not assumed: it lands in
//!   one tick only some of the time);
//! - Dive aims at the later walk tile within [`HOP_RANGE`] (Chebyshev) with the best gain
//!   that `greedy` reaches; Surge goes along the facing (the last step walked, or the
//!   last hop's facing) and must land on a later walk tile. No facing (first move after
//!   the route start, a teleport or an interaction) = no Surge;
//! - off cooldown plus a [`REACTION_MS`] reaction, and a hold after a teleport /
//!   interaction landing: [`LANDING_HOLD_MS`], or longer where the clients learned how
//!   long that kind of landing holds the player (`lock:` times, see
//!   [`crate::hop_knowledge`]); a Surge also puts every charge on the game's 2-tick
//!   anti-spam delay ([`SURGE_SPAM_MS`]);
//! - a hop takes one tick ([`HOP_MS`]); walking resumes from the landing.
//!
//! The reaction runs while the character keeps walking (the caster never stands still
//! to wait for an ability), so it never delays the walk: every hop costs [`HOP_MS`].
//!
//! **Hop model 2** (`hop_model: 2` in the request, [`HOP_MODEL_V2`]): the client's caster
//! as of 2026-12-10 (the launcher's docs/surge_dive_improvements/NAVPATH_HOP_COST_PLAN.md,
//! Phases 1-3; END_AWARE_HOPS.md A.3-A.8, A.20). The default since 2026-12-10 (the user);
//! `hop_model: 1` still gets model 1 above, byte for byte. Escape is only cast for a request
//! that enables it, so callers that don't know it (the Kotlin engine, older payloads) never
//! receive an `escape` action. On top of model 1:
//! - **Surge direction, the 952-4 rule**: on a walk a surge goes the walk's *next step out*
//!   of its tile (the step in at the walk's last tile); for [`ESCAPE_FACING_MS`] after an
//!   Escape (and [`BACK_DIVE_FACING_MS`] after the first Dive past one) the step in.
//!   Straight after a hop, the hop's facing, as before;
//! - **tick tiles**: the server tile moves 2 a tick, so hops fire only on every second walk
//!   tile, counted from the walk's start or the last landing (`runTicks`);
//! - **walk-on**: the client sends the walk on with a hop, and the server often runs 2 steps
//!   in the hop's own tick (the "2 off" landings: "fired from +0 ..., then walked 2"). The
//!   next 2 steps after a landing are discounted by the measured share ([`WALK_ON_SHARE_SURGE`]
//!   etc.), and the discount is booked on the hop's `cost_ms`;
//! - **one-tick pairs**: Surge -> Dive and Dive -> Surge from the first's landing go in the
//!   same tick ([`PAIR_ONE_TICK_SHARE`] of them did), so the second costs that share less;
//! - **the client's needs**: Surge 8 (5 with both charges up), Dive 8, Escape 6 (4 with both
//!   charges up); on the walk's last [`SURGE_PROGRESS_AHEAD`] tiles Surge / Escape 4 when
//!   landing within [`SURGE_END_SHORT_MAX`] of the end, Dive 7 within [`SURGE_OVERSHOOT_MAX`];
//! - **arrival area** (`/route_area`): a landing anywhere in the area ends the walk, and a
//!   Dive may aim at the area's tiles. (The client's far Dive aims, 11-20 tiles off and
//!   snapped to 8 ways, land only where a near aim lands too: see [`best_dive_v2`].)
//! - **Escape**: 7 tiles back from the facing ([`ESCAPE_RANGE`]): free where the walk
//!   doubles back, turned by a click on the tile behind (same tick with both charges up,
//!   else a tick stepping back first, [`TICK_STEPS`] off the gain); only when Surge and
//!   Dive cast nothing, needing what a Surge would while Surge is ready; never over a tile
//!   where a ready Surge or Dive casts. Surge and Escape share a 2-tick lock (cleared by a
//!   non-walk action); after an Escape no Surge until a walk step, and a Dive within
//!   [`DIVE_AFTER_ESCAPE_BACK_MS`] of it holds Surges for [`SURGE_BACK_HOLD_MS`];
//! - **live state**: each Surge / Escape charge's `ready_in_ms` (also read by model 1).

/// Hop model 1 (the 2026-11-13 caster): `hop_model: 1`.
pub const HOP_MODEL_V1: u32 = 1;
/// Hop model 2 (the client's caster as of 2026-12-10, with Escape): the default.
pub const HOP_MODEL_V2: u32 = 2;

/// Reach of Surge and Dive (tiles, Chebyshev).
pub const HOP_RANGE: i32 = 10;
/// Least route tiles a Surge must skip to be worth its charge.
pub const SURGE_MIN_GAIN: usize = 8;
/// Least route tiles a Dive must skip.
pub const DIVE_MIN_GAIN: usize = 6;
/// No hop with fewer than this many walk tiles left. (Implied by the minimum gains
/// today — a hop must land on the walk — but kept explicit, as the client has it.)
pub const END_GATE_TILES: usize = 5;
/// Human reaction between an ability coming off cooldown and its cast.
pub const REACTION_MS: f64 = 700.0;
/// No hop this soon after a teleport or interaction landing.
pub const LANDING_HOLD_MS: f64 = 1200.0;
/// A hop takes one server tick.
pub const HOP_MS: f64 = 600.0;
/// After a Surge, every Surge charge waits 2 ticks (the game's anti-spam delay).
pub const SURGE_SPAM_MS: f64 = 1200.0;
/// How far along the walk (route tiles) a Dive aim or a Surge landing is looked for.
/// A Dive aim must also be within [`HOP_RANGE`]; the window only bounds the scan on
/// winding walks (the client looks 120 tiles on, to find a fence's far side).
pub const HOP_LOOKAHEAD: usize = 120;
/// One walk step (running: 2 tiles per 600 ms tick, diagonal or not).
pub const WALK_STEP_MS: f64 = navpath_core::snapshot::WALK_CARDINAL_MS as f64;

// ---- Hop model 2: the client's constants (launcher/payload/java/com/launcher/api/traversal/) ----

/// Escape's reach: 7 tiles straight back from the facing (`HopModel.ESCAPE_RANGE`).
pub const ESCAPE_RANGE: i32 = 7;
/// Least gain of a Dive (`RouteWalker.DIVE_MIN_GAIN`, RouteWalker.java:105; 6 in model 1).
pub const DIVE_MIN_GAIN_V2: usize = 8;
/// A Surge with both charges up (`RouteWalker.SPARE_SURGE_MIN_GAIN`, :2174).
pub const SPARE_SURGE_MIN_GAIN: usize = 5;
/// Least gain of an Escape (`RouteWalker.ESCAPE_MIN_GAIN`, :2166).
pub const ESCAPE_MIN_GAIN: usize = 6;
/// An Escape with both charges up (`RouteWalker.SPARE_ESCAPE_MIN_GAIN`, :2176).
pub const SPARE_ESCAPE_MIN_GAIN: usize = 4;
/// The end needs apply on the walk's last this many tiles (`RouteWalker.SURGE_PROGRESS_AHEAD`, :140).
pub const SURGE_PROGRESS_AHEAD: usize = 25;
/// Surge / Escape landing within [`SURGE_END_SHORT_MAX`] of the end (`SURGE_END_MIN_GAIN`, :81).
pub const SURGE_END_MIN_GAIN: usize = 4;
/// (`RouteWalker.SURGE_END_SHORT_MAX`, :93.)
pub const SURGE_END_SHORT_MAX: usize = 4;
/// Dive landing within [`SURGE_OVERSHOOT_MAX`] of the end (`RouteWalker.DIVE_END_MIN_GAIN`, :3246).
pub const DIVE_END_MIN_GAIN: usize = 7;
/// (`RouteWalker.SURGE_OVERSHOOT_MAX`, :79.)
pub const SURGE_OVERSHOOT_MAX: usize = 2;
/// Walk steps a running tick takes (`ServerWalk.TICK_STEPS`).
pub const TICK_STEPS: usize = 2;
/// Surge and Escape lock each other for 2 ticks (`RouteWalker.SURGE_ESCAPE_GCD_TICKS`, :221).
pub const SURGE_ESCAPE_GCD_MS: f64 = 1200.0;
/// Least time between two Escapes (`RouteWalker.ESCAPE_REPEAT_MS`, :2204).
pub const ESCAPE_REPEAT_MS: f64 = 1800.0;
/// After an Escape a Surge goes the step-in way for this long (`RouteWalker.ESCAPE_FACING_MS`, :2237).
pub const ESCAPE_FACING_MS: f64 = 8000.0;
/// The first Dive this soon after an Escape sends a Surge after it backwards
/// (`RouteWalker.DIVE_AFTER_ESCAPE_BACK_MS`, :2220) ...
pub const DIVE_AFTER_ESCAPE_BACK_MS: f64 = 5000.0;
/// ... so Surges wait this long after such a Dive (`RouteWalker.SURGE_BACK_HOLD_MS`, :375) ...
pub const SURGE_BACK_HOLD_MS: f64 = 2500.0;
/// ... and the step-in way holds this long after it (`RouteWalker.BACK_DIVE_FACING_MS`, :2249).
pub const BACK_DIVE_FACING_MS: f64 = 3000.0;
/// A Dive aims at the arrival area's tiles only for areas this small (`RouteWalker.ARRIVAL_AIM_MAX_TILES`).
pub const ARRIVAL_AIM_MAX_TILES: usize = 400;

// ---- Hop model 2: measured in the client's logs (2026-12-06 to 12-10, Lachtopher) ----

/// Share of the 2 walk steps after a Surge's landing run in the Surge's own tick: of 7,647
/// single surges, 4,839 "then walked 2" and 411 "then walked 1".
pub const WALK_ON_SHARE_SURGE: f64 = 0.66;
/// The same for Dive: of 4,268, 1,223 walked 2 and 79 walked 1 (a dive's click comes later).
pub const WALK_ON_SHARE_DIVE: f64 = 0.30;
/// The same for Escape: of 4,735, 1,775 landed 2 off and 204 1 off (a same-tick turn walks
/// on only at the next tick's start).
pub const WALK_ON_SHARE_ESCAPE: f64 = 0.37;
/// Share of sent one-tick pairs that went in one tick: Surge -> Dive 851 of 864, Dive ->
/// Surge 1,105 of 1,117.
pub const PAIR_ONE_TICK_SHARE: f64 = 0.98;

pub type Tile = (i32, i32, i32);

/// May a size-1 mover step from (x, y, plane) by (dx, dy) (each -1, 0 or 1)?
pub trait StepRule {
    fn can_step(&mut self, x: i32, y: i32, plane: i32, dx: i32, dy: i32) -> bool;
}

/// Direction bit of a unit step in the builder's mask order (graph.rs `DIR_DELTA`):
/// 0 W, 1 S, 2 E, 3 N, 4 NW, 5 SW, 6 SE, 7 NE.
#[inline]
fn dir_bit(dx: i32, dy: i32) -> Option<u8> {
    Some(match (dx, dy) {
        (-1, 0) => 0,
        (0, -1) => 1,
        (1, 0) => 2,
        (0, 1) => 3,
        (-1, 1) => 4,
        (-1, -1) => 5,
        (1, -1) => 6,
        (1, 1) => 7,
        _ => return None,
    })
}

/// [`StepRule`] over the snapshot's walk graph: a step is legal iff the walk edge
/// exists (degree <= 8). Each tile's 8-direction mask is derived once per request.
///
/// With [`SnapshotSteps::with_knowledge`] the clients' learned hop edges are laid over it
/// (as the launcher's `HopKnowledge.RULE`): a learned hop-stopper refuses a walkable step,
/// and a learned hop-passable edge allows a step walking cannot take, when its far tile
/// is a node of the snapshot.
pub struct SnapshotSteps<'a> {
    snap: &'a navpath_core::Snapshot,
    masks: crate::FxHashMap<Tile, u8>,
    learned: Option<std::sync::Arc<crate::hop_knowledge::HopKnowledge>>,
}

impl<'a> SnapshotSteps<'a> {
    pub fn new(snap: &'a navpath_core::Snapshot) -> Self {
        Self { snap, masks: crate::FxHashMap::default(), learned: None }
    }

    /// The walk graph plus the learned hop edges in `k` (ignored when it has none).
    pub fn with_knowledge(snap: &'a navpath_core::Snapshot, k: std::sync::Arc<crate::hop_knowledge::HopKnowledge>) -> Self {
        let has_edges = k.usable_pass_edges() + k.usable_stop_edges() > 0;
        Self { snap, masks: crate::FxHashMap::default(), learned: has_edges.then_some(k) }
    }

    fn mask(&mut self, x: i32, y: i32, p: i32) -> u8 {
        let snap = self.snap;
        *self.masks.entry((x, y, p)).or_insert_with(|| {
            let Some(u) = snap.find_node(x, y, p) else { return 0 };
            let offs = snap.walk_offsets();
            let dst = snap.walk_dst();
            let (s, e) = (offs[u as usize] as usize, offs[u as usize + 1] as usize);
            let mut m = 0u8;
            for &v in &dst[s..e] {
                let (vx, vy, vp) = snap.node_coord(v);
                if vp == p {
                    if let Some(b) = dir_bit(vx - x, vy - y) {
                        m |= 1 << b;
                    }
                }
            }
            m
        })
    }
}

impl StepRule for SnapshotSteps<'_> {
    fn can_step(&mut self, x: i32, y: i32, plane: i32, dx: i32, dy: i32) -> bool {
        let Some(b) = dir_bit(dx, dy) else { return false };
        let Some(k) = self.learned.clone() else { return self.mask(x, y, plane) & (1 << b) != 0 };
        let snap = self.snap;
        learned_step(
            &k,
            (x, y, plane, dx, dy),
            || self.mask(x, y, plane) & (1 << b) != 0,
            || snap.find_node(x + dx, y + dy, plane).is_some(),
        )
    }
}

/// A hop step with learned edges laid over walking (`HopKnowledge.RULE`): refused at a
/// learned hop-stopper; else allowed when walking allows it, or across a learned
/// hop-passable edge whose far tile exists.
pub fn learned_step(
    k: &crate::hop_knowledge::HopKnowledge,
    (x, y, plane, dx, dy): (i32, i32, i32, i32, i32),
    walkable: impl FnOnce() -> bool,
    far_tile_exists: impl FnOnce() -> bool,
) -> bool {
    if k.stops(x, y, plane, dx, dy) {
        return false;
    }
    walkable() || (k.passable(x, y, plane, dx, dy) && far_tile_exists())
}

/// `HopModel.greedy`: walk from `from` to `target` by the hop rule (diagonal toward the
/// target if legal, else the x step, else the y step, inside the start/target
/// rectangle). True when `target` is reached, false when a step has no legal choice.
/// No range check.
pub fn greedy<R: StepRule + ?Sized>(rule: &mut R, from: Tile, target: Tile) -> bool {
    if from.2 != target.2 {
        return false;
    }
    let (mut x, mut y, p) = from;
    let (tx, ty) = (target.0, target.1);
    let (sx, sy) = ((tx - x).signum(), (ty - y).signum());
    let (min_x, max_x, min_y, max_y) = (x.min(tx), x.max(tx), y.min(ty), y.max(ty));
    let inside = |x: i32, y: i32| x >= min_x && x <= max_x && y >= min_y && y <= max_y;
    while x != tx || y != ty {
        let (dx, dy) = if sx != 0 && sy != 0 && inside(x + sx, y + sy) && rule.can_step(x, y, p, sx, sy) {
            (sx, sy)
        } else if sx != 0 && inside(x + sx, y) && rule.can_step(x, y, p, sx, 0) {
            (sx, 0)
        } else if sy != 0 && inside(x, y + sy) && rule.can_step(x, y, p, 0, sy) {
            (0, sy)
        } else {
            return false;
        };
        x += dx;
        y += dy;
    }
    true
}

/// `HopModel.ray`: the furthest tile `range..1` along direction `d` that [`greedy`]
/// reaches; None when not even one is (a hop of 0 tiles).
pub fn ray<R: StepRule + ?Sized>(rule: &mut R, from: Tile, d: (i32, i32), range: i32) -> Option<Tile> {
    if d == (0, 0) {
        return None;
    }
    (1..=range).rev().map(|i| (from.0 + d.0 * i, from.1 + d.1 * i, from.2)).find(|&t| greedy(rule, from, t))
}

/// `HopModel.facing`: the way the player faces after moving (dx, dy) in one go — the
/// 8-way direction nearest its angle (0 N, 90 E), which a Surge cast straight after
/// goes along. None for (0, 0).
pub fn facing(dx: i32, dy: i32) -> Option<(i32, i32)> {
    if dx == 0 && dy == 0 {
        return None;
    }
    let mut deg = (dx as f64).atan2(dy as f64).to_degrees();
    if deg < 0.0 {
        deg += 360.0;
    }
    let sector = (((deg % 360.0) + 22.5) / 45.0).floor() as i32 % 8;
    Some(match sector {
        0 => (0, 1),
        1 => (1, 1),
        2 => (1, 0),
        3 => (1, -1),
        4 => (0, -1),
        5 => (-1, -1),
        6 => (-1, 0),
        _ => (-1, 1),
    })
}

/// Whether `t` is one of the tiles 1..=[`HOP_RANGE`] along `dir` from `from`.
#[inline]
fn on_ray(from: Tile, dir: (i32, i32), t: Tile) -> bool {
    on_ray_n(from, dir, t, HOP_RANGE)
}

/// Whether `t` is one of the tiles 1..=`range` along `dir` from `from`.
#[inline]
fn on_ray_n(from: Tile, dir: (i32, i32), t: Tile, range: i32) -> bool {
    if t.2 != from.2 {
        return false;
    }
    let (dx, dy) = (t.0 - from.0, t.1 - from.1);
    let k = if dir.0 != 0 { dx * dir.0 } else { dy * dir.1 };
    (1..=range).contains(&k) && dx == dir.0 * k && dy == dir.1 * k
}

/// `HopModel.dir8`: the 8-way direction the game gives a far Dive's offset — diagonal
/// when twice the smaller component is strictly more than the larger, else the larger
/// axis. None for (0, 0).
pub fn dir8(dx: i32, dy: i32) -> Option<(i32, i32)> {
    if dx == 0 && dy == 0 {
        return None;
    }
    let (ax, ay) = (dx.abs(), dy.abs());
    Some(if 2 * ax.min(ay) > ax.max(ay) {
        (dx.signum(), dy.signum())
    } else if ax > ay {
        (dx.signum(), 0)
    } else {
        (0, dy.signum())
    })
}

/// The 8 unit directions.
const DIRS8: [(i32, i32); 8] = [(0, 1), (1, 1), (1, 0), (1, -1), (0, -1), (-1, -1), (-1, 0), (-1, 1)];

#[inline]
fn cheb(a: Tile, b: Tile) -> i32 {
    (a.0 - b.0).abs().max((a.1 - b.1).abs())
}

/// The unit step from `a` toward `b` (signum of each axis).
#[inline]
fn unit(a: Tile, b: Tile) -> (i32, i32) {
    ((b.0 - a.0).signum(), (b.1 - a.1).signum())
}

/// Ability inputs of one request (cooldowns/charges come from the caller).
#[derive(Debug, Clone, Copy)]
pub struct Abilities {
    /// [`HOP_MODEL_V1`] or [`HOP_MODEL_V2`].
    pub model: u32,
    pub surge: bool,
    pub surge_charges: u32,
    pub surge_cooldown_ms: f64,
    /// ms until each Surge charge is back, from the route's start (0 = ready).
    pub surge_ready_in_ms: [f64; 2],
    pub dive: bool,
    /// When the Dive comes off cooldown, relative to the route's start.
    pub dive_available_in_ms: f64,
    pub dive_cooldown_ms: f64,
    /// Escape (model 2 only).
    pub escape: bool,
    pub escape_charges: u32,
    pub escape_cooldown_ms: f64,
    pub escape_ready_in_ms: [f64; 2],
}

impl Default for Abilities {
    fn default() -> Self {
        Self {
            model: HOP_MODEL_V1,
            surge: false,
            surge_charges: 0,
            surge_cooldown_ms: 0.0,
            surge_ready_in_ms: [0.0; 2],
            dive: false,
            dive_available_in_ms: 0.0,
            dive_cooldown_ms: 0.0,
            escape: false,
            escape_charges: 0,
            escape_cooldown_ms: 0.0,
            escape_ready_in_ms: [0.0; 2],
        }
    }
}

impl Abilities {
    pub fn any(&self) -> bool {
        (self.surge && self.surge_charges > 0) || self.dive || self.escape_on()
    }

    fn v2(&self) -> bool {
        self.model >= HOP_MODEL_V2
    }

    /// Escape is cast only by model 2.
    fn escape_on(&self) -> bool {
        self.v2() && self.escape && self.escape_charges > 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HopKind {
    Surge,
    Dive,
    Escape,
}

/// One hop cast by [`HopState::plan_walk`]: from walk index `from` to `land`, at `cast_ms`
/// on the route clock; the walk resumes at walk index `to` (the walk's last index when it
/// landed in the arrival area, off the walk). `cost_ms` is what it adds to the route's
/// time: [`HOP_MS`] in model 1; in model 2 less the walk-on run in its tick, a tick more
/// for an Escape that steps back first, ~0 for the second hop of a one-tick pair.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Hop {
    pub kind: HopKind,
    pub from: usize,
    pub to: usize,
    pub land: Tile,
    pub cast_ms: f64,
    pub cost_ms: f64,
}

/// The arrival area of a `/route_area` walk (model 2): a hop landing on any of its tiles
/// ends the walk, and a Dive may aim at its tiles.
pub struct ArrivalArea {
    tiles: crate::FxHashMap<Tile, ()>,
    list: Vec<Tile>,
    /// Bounding box (min x, min y, max x, max y) over all planes.
    bbox: (i32, i32, i32, i32),
}

impl ArrivalArea {
    pub fn new(tiles: impl IntoIterator<Item = Tile>) -> Option<Self> {
        let list: Vec<Tile> = tiles.into_iter().collect();
        if list.is_empty() {
            return None;
        }
        let bbox = list.iter().fold((i32::MAX, i32::MAX, i32::MIN, i32::MIN), |b, t| {
            (b.0.min(t.0), b.1.min(t.1), b.2.max(t.0), b.3.max(t.1))
        });
        let tiles = list.iter().map(|&t| (t, ())).collect();
        Some(Self { tiles, list, bbox })
    }

    pub fn contains(&self, t: Tile) -> bool {
        self.tiles.contains_key(&t)
    }

    /// Chebyshev distance from `t` to the area's bounding box.
    fn reach_from(&self, t: Tile) -> i32 {
        let dx = (self.bbox.0 - t.0).max(t.0 - self.bbox.2).max(0);
        let dy = (self.bbox.1 - t.1).max(t.1 - self.bbox.3).max(0);
        dx.max(dy)
    }

    /// Where a Dive from `here` aimed at one of the area's tiles lands inside it (the
    /// client's `pickDive` on an arrival area): an aim within [`HOP_RANGE`] that `greedy`
    /// reaches. None when none does. (A far aim, up to the client's `DIVE_AIM_MAX` = 20,
    /// snaps to a [`dir8`] ray, and `ray` only lands where `greedy` reaches: that landing is
    /// itself an aim within reach, so far aims land nowhere new.)
    fn dive_landing<R: StepRule + ?Sized>(&self, rule: &mut R, here: Tile) -> Option<Tile> {
        if self.list.len() > ARRIVAL_AIM_MAX_TILES || self.reach_from(here) > HOP_RANGE {
            return None;
        }
        self.list.iter().copied().find(|&aim| {
            aim.2 == here.2 && aim != here && cheb(here, aim) <= HOP_RANGE && greedy(rule, here, aim)
        })
    }
}

/// Where a model-2 hop lands, as the walk sees it: walk index `idx` where the walk resumes
/// (the walk's last index for an area landing), the tile, and whether it is in the area.
#[derive(Debug, Clone, Copy)]
struct Landing {
    idx: usize,
    tile: Tile,
    in_area: bool,
}

/// The hop from `from` along `dir` (the ray rule, `range` tiles) for the walk at index
/// `i`: a landing on a later walk tile (up to [`HOP_LOOKAHEAD`] on) or in the area.
#[allow(clippy::too_many_arguments)]
fn ray_landing<R: StepRule + ?Sized>(
    rule: &mut R,
    from: Tile,
    tiles: &[Tile],
    i: usize,
    end: usize,
    area: Option<&ArrivalArea>,
    dir: (i32, i32),
    range: i32,
) -> Option<Landing> {
    let last = end.min(i + HOP_LOOKAHEAD);
    // Cheap pre-check before the ray's step tests: a later walk tile on the ray, or the
    // area within reach.
    let area_near = area.is_some_and(|a| a.reach_from(from) <= range);
    if !area_near && !(i + 1..=last).any(|j| on_ray_n(from, dir, tiles[j], range)) {
        return None;
    }
    let land = ray(rule, from, dir, range)?;
    landing_at(tiles, i, end, area, land)
}

fn landing_at(tiles: &[Tile], i: usize, end: usize, area: Option<&ArrivalArea>, land: Tile) -> Option<Landing> {
    if area.is_some_and(|a| a.contains(land)) {
        return Some(Landing { idx: end, tile: land, in_area: true });
    }
    let last = end.min(i + HOP_LOOKAHEAD);
    (i + 1..=last).find(|&j| tiles[j] == land).map(|j| Landing { idx: j, tile: land, in_area: false })
}

/// Model 2's best Dive from walk index `i`: the furthest later walk tile within
/// [`HOP_RANGE`] that `greedy` reaches (gain at least [`DIVE_END_MIN_GAIN`], the least any
/// need asks), or a landing in the area when it beats it. The client also aims up to 20
/// tiles off (`HopModel.dive`: past [`HOP_RANGE`] the click snaps to a [`dir8`] ray), but
/// `ray` lands only on a tile `greedy` reaches within [`HOP_RANGE`], which this search
/// already tries as an aim: far aims add no landing.
fn best_dive_v2<R: StepRule + ?Sized>(rule: &mut R, tiles: &[Tile], i: usize, end: usize, area: Option<&ArrivalArea>) -> Option<Landing> {
    let here = tiles[i];
    let last = end.min(i + HOP_LOOKAHEAD);
    if i + DIVE_END_MIN_GAIN > end {
        return None;
    }
    let on_walk = (i + DIVE_END_MIN_GAIN..=last).rev().find(|&j| {
        let aim = tiles[j];
        aim.2 == here.2 && cheb(aim, here) <= HOP_RANGE && greedy(rule, here, aim)
    });
    let on_walk = on_walk.map(|j| Landing { idx: j, tile: tiles[j], in_area: area.is_some_and(|a| a.contains(tiles[j])) });
    if on_walk.is_some_and(|l| l.idx == end) {
        return on_walk;
    }
    match area.and_then(|a| a.dive_landing(rule, here)) {
        Some(t) => Some(Landing { idx: end, tile: t, in_area: true }),
        None => on_walk,
    }
}

/// Model 2's needs (`RouteWalker.surgeNeed` / `diveNeed` / `escapeNeed` / `spareNeed`).
/// `near_end`: the cast is on the walk's last [`SURGE_PROGRESS_AHEAD`] tiles.
fn lands_by_end(end: usize, l: &Landing, within: usize) -> bool {
    l.in_area || end - l.idx <= within
}

fn surge_need(near_end: bool, end: usize, l: &Landing, spare: bool) -> usize {
    let need = if near_end && lands_by_end(end, l, SURGE_END_SHORT_MAX) { SURGE_END_MIN_GAIN } else { SURGE_MIN_GAIN };
    if spare { need.min(SPARE_SURGE_MIN_GAIN) } else { need }
}

fn dive_need(near_end: bool, end: usize, l: &Landing) -> usize {
    if near_end && lands_by_end(end, l, SURGE_OVERSHOOT_MAX) { DIVE_END_MIN_GAIN } else { DIVE_MIN_GAIN_V2 }
}

fn escape_need(near_end: bool, end: usize, l: &Landing, spare: bool) -> usize {
    let need = if near_end && lands_by_end(end, l, SURGE_END_SHORT_MAX) { SURGE_END_MIN_GAIN } else { ESCAPE_MIN_GAIN };
    if spare { need.min(SPARE_ESCAPE_MIN_GAIN) } else { need }
}

fn walk_on_share(kind: HopKind) -> f64 {
    match kind {
        HopKind::Surge => WALK_ON_SHARE_SURGE,
        HopKind::Dive => WALK_ON_SHARE_DIVE,
        HopKind::Escape => WALK_ON_SHARE_ESCAPE,
    }
}

/// The caster's state along a whole route: the route clock, cooldowns, the facing and
/// the last landing. Owned by the route's action pass; walks are fed through
/// [`HopState::plan_walk`], everything else through [`HopState::other_action`].
pub struct HopState {
    pub abilities: Abilities,
    /// Route clock (ms since the first action).
    pub elapsed: f64,
    /// When each Surge charge is (was) off cooldown.
    surge_ready: Vec<f64>,
    /// No Surge before this (anti-spam after the last one).
    surge_spam_until: f64,
    dive_ready: f64,
    /// Unit direction the character faces (None = unknown).
    facing: Option<(i32, i32)>,
    /// No hop before this: the end of the last landing's hold (None = no landing yet:
    /// the route start itself is not a landing).
    hold_until: Option<f64>,

    // ---- model 2 only ----
    /// When each Escape charge is (was) off cooldown.
    escape_ready: Vec<f64>,
    /// No Escape before this ([`ESCAPE_REPEAT_MS`] after the last one).
    escape_repeat_until: f64,
    /// The shared Surge <-> Escape lock: no Surge before `surge_gcd_until` (set by an
    /// Escape), no Escape before `escape_gcd_until` (set by a Surge).
    surge_gcd_until: f64,
    escape_gcd_until: f64,
    /// When the last Escape went, and whether a Dive has gone since.
    last_escape_at: Option<f64>,
    dived_since_escape: bool,
    /// The first Dive within [`DIVE_AFTER_ESCAPE_BACK_MS`] of an Escape.
    back_dive_at: Option<f64>,
    /// No Surge before this ([`SURGE_BACK_HOLD_MS`] after such a Dive).
    surge_hold_until: f64,
    /// The last move was a hop (no walk step since): its kind, cast time, and whether it
    /// was the second of a one-tick pair.
    since_hop: Option<(HopKind, f64, bool)>,
}

impl HopState {
    pub fn new(abilities: Abilities) -> Self {
        let charges = if abilities.surge { abilities.surge_charges as usize } else { 0 };
        let ready_in = |a: &[f64; 2], k: usize| a.get(k).copied().unwrap_or(0.0).max(0.0);
        let escapes = if abilities.escape_on() { abilities.escape_charges as usize } else { 0 };
        Self {
            abilities,
            elapsed: 0.0,
            surge_ready: (0..charges).map(|k| ready_in(&abilities.surge_ready_in_ms, k)).collect(),
            surge_spam_until: f64::NEG_INFINITY,
            dive_ready: abilities.dive_available_in_ms.max(0.0),
            facing: None,
            hold_until: None,
            escape_ready: (0..escapes).map(|k| ready_in(&abilities.escape_ready_in_ms, k)).collect(),
            escape_repeat_until: f64::NEG_INFINITY,
            surge_gcd_until: f64::NEG_INFINITY,
            escape_gcd_until: f64::NEG_INFINITY,
            last_escape_at: None,
            dived_since_escape: false,
            back_dive_at: None,
            surge_hold_until: f64::NEG_INFINITY,
            since_hop: None,
        }
    }

    /// A non-walk action (teleport, door, NPC, ...) of `cost_ms`: the clock advances,
    /// the character lands with an unknown facing and no hop goes for `hold_ms`
    /// (at least [`LANDING_HOLD_MS`]). Another node between them clears the shared
    /// Surge <-> Escape lock (`clearSharedLock`).
    pub fn other_action(&mut self, cost_ms: f64, hold_ms: f64) {
        self.elapsed += cost_ms;
        self.hold_until = Some(self.elapsed + hold_ms.max(LANDING_HOLD_MS));
        self.facing = None;
        self.surge_gcd_until = f64::NEG_INFINITY;
        self.escape_gcd_until = f64::NEG_INFINITY;
        self.since_hop = None;
    }

    fn landing_clear(&self, t: f64) -> bool {
        self.hold_until.is_none_or(|h| t >= h)
    }

    fn surge_charge(&self, t: f64) -> Option<usize> {
        if t < self.surge_spam_until {
            return None;
        }
        self.surge_ready.iter().position(|&r| t >= r + REACTION_MS)
    }

    fn dive_usable(&self, t: f64) -> bool {
        self.abilities.dive && t >= self.dive_ready + REACTION_MS
    }

    /// Plan one walk: `tiles[0]` is where the character stands, `tiles[1..]` the walked
    /// tiles in order (all on one plane, each a walk step from the previous). Advances
    /// the clock over the walk, casting hops on the way; returns them in order. Every
    /// tile not skipped by a hop is walked at [`WALK_STEP_MS`].
    pub fn plan_walk<R: StepRule + ?Sized>(&mut self, rule: &mut R, tiles: &[Tile]) -> Vec<Hop> {
        self.plan_walk_in(rule, tiles, None)
    }

    /// [`HopState::plan_walk`] for a walk that ends in `area` (model 2; ignored by model 1).
    pub fn plan_walk_in<R: StepRule + ?Sized>(&mut self, rule: &mut R, tiles: &[Tile], area: Option<&ArrivalArea>) -> Vec<Hop> {
        if self.abilities.v2() {
            return self.plan_walk_v2(rule, tiles, area);
        }
        let mut hops = Vec::new();
        if tiles.len() < 2 {
            return hops;
        }
        let end = tiles.len() - 1;
        let mut i = 0usize;
        loop {
            if self.abilities.any() && end - i >= END_GATE_TILES {
                if let Some(hop) = self.try_cast(rule, tiles, i, end) {
                    self.elapsed += HOP_MS;
                    i = hop.to;
                    hops.push(hop);
                    continue;
                }
            }
            if i == end {
                break;
            }
            let (a, b) = (tiles[i], tiles[i + 1]);
            self.facing = Some(((b.0 - a.0).signum(), (b.1 - a.1).signum()));
            self.elapsed += WALK_STEP_MS;
            i += 1;
        }
        hops
    }

    fn try_cast<R: StepRule + ?Sized>(&mut self, rule: &mut R, tiles: &[Tile], i: usize, end: usize) -> Option<Hop> {
        let t = self.elapsed;
        if !self.landing_clear(t) {
            return None;
        }
        let here = tiles[i];
        let charge = self.surge_charge(t);
        let dive_ready = self.dive_usable(t);

        // The Surge's landing on the walk (any gain: a short one may still pay as a pair).
        let surge = match (charge, self.facing) {
            (Some(_), Some(dir)) => surge_landing(rule, tiles, i, end, dir),
            _ => None,
        };
        let dive = if dive_ready { best_dive(rule, tiles, i, end) } else { None };
        let surge_gain = surge.map_or(0, |j| j - i);
        let dive_gain = dive.map_or(0, |j| j - i);

        // Pairs, with both ready: what the second hop gains from the first's landing.
        // Straight after a Surge a Dive can go any way; after a Dive a Surge goes the way
        // the Dive left the character facing, and must earn its own minimum.
        let dive_after_surge = match (surge, dive_ready) {
            (Some(sj), true) => best_dive(rule, tiles, sj, end).map_or(0, |j| j - sj),
            _ => 0,
        };
        let surge_after_dive = match (dive, charge) {
            (Some(dj), Some(_)) => facing(tiles[dj].0 - here.0, tiles[dj].1 - here.1)
                .and_then(|f| surge_landing(rule, tiles, dj, end, f))
                .map(|j| j - dj)
                .filter(|&g| g >= SURGE_MIN_GAIN)
                .unwrap_or(0),
            _ => 0,
        };
        // The client's comboBonus: what the Dive from the Surge's landing adds over the
        // Dive's best use without it (at least its minimum).
        let combo_bonus = dive_after_surge.saturating_sub(dive_gain.max(DIVE_MIN_GAIN));
        let surge_ok = surge.is_some() && surge_gain + combo_bonus >= SURGE_MIN_GAIN;
        let dive_ok = dive.is_some();

        let surge_first = match (surge_ok, dive_ok) {
            (true, true) => surge_gain + dive_after_surge >= dive_gain + surge_after_dive,
            (true, false) => true,
            (false, true) => false,
            (false, false) => return None,
        };
        let hop = if surge_first {
            let (sj, charge) = (surge?, charge?);
            self.surge_ready[charge] = t + self.abilities.surge_cooldown_ms;
            self.surge_spam_until = t + SURGE_SPAM_MS;
            // The facing is unchanged: a Surge goes the way the character faces.
            Hop { kind: HopKind::Surge, from: i, to: sj, land: tiles[sj], cast_ms: t, cost_ms: HOP_MS }
        } else {
            let dj = dive?;
            self.dive_ready = t + self.abilities.dive_cooldown_ms;
            let to = tiles[dj];
            self.facing = facing(to.0 - here.0, to.1 - here.1);
            Hop { kind: HopKind::Dive, from: i, to: dj, land: to, cast_ms: t, cost_ms: HOP_MS }
        };
        Some(hop)
    }
}
/// Model 2 (see the module docs).
impl HopState {
    fn plan_walk_v2<R: StepRule + ?Sized>(&mut self, rule: &mut R, tiles: &[Tile], area: Option<&ArrivalArea>) -> Vec<Hop> {
        let mut hops: Vec<Hop> = Vec::new();
        if tiles.len() < 2 {
            return hops;
        }
        let end = tiles.len() - 1;
        let mut i = 0usize;
        // Hops fire from tick tiles: every second walk tile from the walk's start or the
        // last landing.
        let mut anchor = 0usize;
        // The last hop's walk-on: (its index in `hops`, steps left, share run in its tick).
        let mut walk_on: Option<(usize, usize, f64)> = None;
        loop {
            if self.abilities.any() && end - i >= END_GATE_TILES && (i - anchor).is_multiple_of(TICK_STEPS) {
                if let Some((mut hop, pair)) = self.cast_v2(rule, tiles, i, end, area) {
                    if pair {
                        // Sent with the first, from its predicted landing: both in one tick.
                        // The walk on goes only after the pair.
                        hop.cost_ms = HOP_MS * (1.0 - PAIR_ONE_TICK_SHARE);
                        walk_on = None;
                    } else {
                        walk_on = Some((hops.len(), TICK_STEPS, walk_on_share(hop.kind)));
                    }
                    self.elapsed += hop.cost_ms;
                    self.since_hop = Some((hop.kind, hop.cast_ms, pair));
                    i = hop.to;
                    anchor = hop.to;
                    hops.push(hop);
                    continue;
                }
            }
            if i == end {
                break;
            }
            let (a, b) = (tiles[i], tiles[i + 1]);
            self.facing = Some(unit(a, b));
            self.since_hop = None;
            let mut ms = WALK_STEP_MS;
            if let Some((h, left, share)) = walk_on {
                // Run in the hop's own tick (that share of the time): the hop's cost takes it.
                ms *= 1.0 - share;
                hops[h].cost_ms -= WALK_STEP_MS * share;
                walk_on = (left > 1).then_some((h, left - 1, share));
            }
            self.elapsed += ms;
            i += 1;
        }
        hops
    }

    /// The hop cast at walk index `i` now, and whether it is the second of a one-tick pair
    /// (Surge -> Dive or Dive -> Surge from the first's landing, sent with it).
    fn cast_v2<R: StepRule + ?Sized>(&mut self, rule: &mut R, tiles: &[Tile], i: usize, end: usize, area: Option<&ArrivalArea>) -> Option<(Hop, bool)> {
        if let Some((kind, at, false)) = self.since_hop {
            let other = match kind {
                HopKind::Surge => Some(HopKind::Dive),
                HopKind::Dive => Some(HopKind::Surge),
                HopKind::Escape => None,
            };
            if let Some(hop) = other.and_then(|o| self.try_cast_v2(rule, tiles, i, end, area, at, Some(o))) {
                return Some((hop, true));
            }
        }
        let t = self.elapsed;
        self.try_cast_v2(rule, tiles, i, end, area, t, None).map(|h| (h, false))
    }

    /// Surge charges off cooldown at `t` (no reaction): both up = the spare-charge needs.
    fn surge_up(&self, t: f64) -> usize {
        self.surge_ready.iter().filter(|&&r| t >= r).count()
    }

    fn escape_up(&self, t: f64) -> usize {
        self.escape_ready.iter().filter(|&&r| t >= r).count()
    }

    /// Surge's own locks: its anti-spam, the shared lock after an Escape, the hold after a
    /// back-facing Dive.
    fn surge_locked(&self, t: f64) -> bool {
        t < self.surge_spam_until || t < self.surge_gcd_until || t < self.surge_hold_until
    }

    fn surge_charge_v2(&self, t: f64) -> Option<usize> {
        if self.surge_locked(t) {
            return None;
        }
        self.surge_ready.iter().position(|&r| t >= r + REACTION_MS)
    }

    /// For a while after an Escape (or the first Dive after one) the step into a tile says
    /// the way, not the walk's next step out.
    fn step_in_window(&self, t: f64) -> bool {
        self.last_escape_at.is_some_and(|e| t - e <= ESCAPE_FACING_MS)
            || self.back_dive_at.is_some_and(|d| t - d <= BACK_DIVE_FACING_MS)
    }

    /// The way the character faces at walk index `i` (what a Surge goes along, and a free
    /// Escape against): straight after a hop its facing; on a walk the 952-4 rule, the
    /// walk's next step out (the step in at the last tile, or in the step-in window).
    /// None before any step or hop (after a landing, at the route's start).
    fn walk_facing_v2(&self, tiles: &[Tile], i: usize, end: usize, t: f64) -> Option<(i32, i32)> {
        if self.since_hop.is_some() {
            return self.facing;
        }
        let f = self.facing?;
        if i >= end || self.step_in_window(t) {
            return Some(f);
        }
        let next = unit(tiles[i], tiles[i + 1]);
        Some(if next == (0, 0) { f } else { next })
    }

    /// A Dive cast at `t` would be the first within [`DIVE_AFTER_ESCAPE_BACK_MS`] of an
    /// Escape (a Surge after it goes backwards).
    fn dive_faces_back(&self, t: f64) -> bool {
        !self.dived_since_escape && self.last_escape_at.is_some_and(|e| t - e <= DIVE_AFTER_ESCAPE_BACK_MS)
    }

    /// Model 2's Surge / Dive choice at walk index `i` at time `t` (`only`: the second of
    /// a pair, that kind alone), else an Escape.
    #[allow(clippy::too_many_arguments)]
    fn try_cast_v2<R: StepRule + ?Sized>(
        &mut self,
        rule: &mut R,
        tiles: &[Tile],
        i: usize,
        end: usize,
        area: Option<&ArrivalArea>,
        t: f64,
        only: Option<HopKind>,
    ) -> Option<Hop> {
        if !self.landing_clear(t) {
            return None;
        }
        let here = tiles[i];
        let near = |k: usize| k + SURGE_PROGRESS_AHEAD >= end;
        let charge = if only.is_none_or(|k| k == HopKind::Surge) { self.surge_charge_v2(t) } else { None };
        let dive_ready = only.is_none_or(|k| k == HopKind::Dive) && self.dive_usable(t);
        let spare = self.surge_up(t) >= 2;
        let pairs = only.is_none();

        // No Surge straight after an Escape (the player faces back until a walk step).
        let after_escape = matches!(self.since_hop, Some((HopKind::Escape, _, _)));
        let surge_dir = if after_escape { None } else { self.walk_facing_v2(tiles, i, end, t) };
        let surge = match (charge, surge_dir) {
            (Some(_), Some(dir)) => ray_landing(rule, here, tiles, i, end, area, dir, HOP_RANGE),
            _ => None,
        };
        let dive = if dive_ready { best_dive_v2(rule, tiles, i, end, area) } else { None };
        let surge_gain = surge.map_or(0, |l| l.idx - i);
        let dive_ok = dive.is_some_and(|l| l.idx - i >= dive_need(near(i), end, &l));
        let dive_gain = if dive_ok { dive.map_or(0, |l| l.idx - i) } else { 0 };

        // Pairs, with both ready: what the second hop gains from the first's landing (in
        // the same tick). After a Dive a Surge goes the way the Dive left the player
        // facing, and must earn its own need; none after a Dive that faces back.
        let dive_after_surge = match (surge, dive_ready && pairs) {
            (Some(s), true) if s.idx < end => best_dive_v2(rule, tiles, s.idx, end, area)
                .filter(|l| l.idx - s.idx >= dive_need(near(s.idx), end, l))
                .map_or(0, |l| l.idx - s.idx),
            _ => 0,
        };
        let surge_after_dive = match (dive, charge.is_some() && pairs && dive_ok && !self.dive_faces_back(t)) {
            (Some(d), true) if d.idx < end => facing(d.tile.0 - here.0, d.tile.1 - here.1)
                .and_then(|f| ray_landing(rule, d.tile, tiles, d.idx, end, area, f, HOP_RANGE))
                .filter(|l| l.idx - d.idx >= surge_need(near(d.idx), end, l, spare))
                .map_or(0, |l| l.idx - d.idx),
            _ => 0,
        };
        // The client's comboBonus: what the Dive from the Surge's landing adds over the
        // Dive's best use without it (at least its need).
        let combo_bonus = dive_after_surge.saturating_sub(dive_gain.max(DIVE_MIN_GAIN_V2));
        let surge_ok = surge.is_some_and(|l| surge_gain + combo_bonus >= surge_need(near(i), end, &l, spare));

        let surge_first = match (surge_ok, dive_ok) {
            (true, true) => surge_gain + dive_after_surge >= dive_gain + surge_after_dive,
            (true, false) => true,
            (false, true) => false,
            (false, false) => {
                return if pairs { self.try_escape(rule, tiles, i, end, area, t) } else { None };
            }
        };
        Some(if surge_first {
            let (l, c, dir) = (surge?, charge?, surge_dir?);
            self.surge_ready[c] = t + self.abilities.surge_cooldown_ms;
            self.surge_spam_until = t + SURGE_SPAM_MS;
            self.escape_gcd_until = t + SURGE_ESCAPE_GCD_MS;
            self.facing = Some(dir);
            Hop { kind: HopKind::Surge, from: i, to: l.idx, land: l.tile, cast_ms: t, cost_ms: HOP_MS }
        } else {
            let l = dive?;
            if self.dive_faces_back(t) {
                self.back_dive_at = Some(t);
                self.surge_hold_until = t + SURGE_BACK_HOLD_MS;
            }
            self.dived_since_escape = true;
            self.dive_ready = t + self.abilities.dive_cooldown_ms;
            self.facing = facing(l.tile.0 - here.0, l.tile.1 - here.1);
            Hop { kind: HopKind::Dive, from: i, to: l.idx, land: l.tile, cast_ms: t, cost_ms: HOP_MS }
        })
    }

    /// The client's `escapeAlongRoute`: the better of a free Escape (facing away from the
    /// way on) and a turned one (a click on the tile behind, any of the 8 ways; on the
    /// last charge a tick stepping back first, which comes off the gain), ties to the free
    /// one. Cast when it gains its need (what a Surge would need while Surge is ready) and
    /// no ready Surge or Dive casts on a tile it would land on or skip.
    fn try_escape<R: StepRule + ?Sized>(&mut self, rule: &mut R, tiles: &[Tile], i: usize, end: usize, area: Option<&ArrivalArea>, t: f64) -> Option<Hop> {
        if !self.abilities.escape_on() || t < self.escape_repeat_until || t < self.escape_gcd_until {
            return None;
        }
        let charge = self.escape_ready.iter().position(|&r| t >= r + REACTION_MS)?;
        let both_up = self.escape_up(t) >= 2;
        let here = tiles[i];
        // (way, landing, gain, delayed)
        let mut best: Option<((i32, i32), Landing, isize, bool)> = None;
        let gain_of = |l: &Landing, delayed: bool| l.idx as isize - i as isize - if delayed { TICK_STEPS as isize } else { 0 };
        if let Some(f) = self.walk_facing_v2(tiles, i, end, t) {
            let way = (-f.0, -f.1);
            if let Some(l) = ray_landing(rule, here, tiles, i, end, area, way, ESCAPE_RANGE) {
                best = Some((way, l, gain_of(&l, false), false));
            }
        }
        for way in DIRS8 {
            if !rule.can_step(here.0, here.1, here.2, -way.0, -way.1) {
                continue;
            }
            let (from, delayed) = if both_up { (here, false) } else { ((here.0 - way.0, here.1 - way.1, here.2), true) };
            if let Some(l) = ray_landing(rule, from, tiles, i, end, area, way, ESCAPE_RANGE) {
                let g = gain_of(&l, delayed);
                if best.is_none_or(|b| g > b.2) {
                    best = Some((way, l, g, delayed));
                }
            }
        }
        let (way, land, gain, delayed) = best?;
        let near_end = i + SURGE_PROGRESS_AHEAD >= end;
        let end_need = near_end && lands_by_end(end, &land, SURGE_END_SHORT_MAX);
        let tick_back = if delayed { TICK_STEPS as isize } else { 0 };
        let mut need = escape_need(near_end, end, &land, both_up) as isize - tick_back;
        // Surge first: while Surge is off cooldown, an Escape needs what a Surge would.
        if self.abilities.surge && !end_need && self.surge_up(t) > 0 && !self.surge_locked(t) {
            let sf = if self.surge_up(t) >= 2 { SPARE_SURGE_MIN_GAIN } else { SURGE_MIN_GAIN };
            need = need.max(sf as isize - tick_back);
        }
        if gain < need || self.ready_hop_casts_by(rule, tiles, i, land.idx, end, area, t) {
            return None;
        }
        let fired = if delayed { t + HOP_MS } else { t };
        self.escape_ready[charge] = fired + self.abilities.escape_cooldown_ms;
        self.escape_repeat_until = fired + ESCAPE_REPEAT_MS;
        self.surge_gcd_until = fired + SURGE_ESCAPE_GCD_MS;
        self.last_escape_at = Some(fired);
        self.dived_since_escape = false;
        self.back_dive_at = None;
        // The player keeps facing the way they faced: back, against the escape.
        self.facing = Some((-way.0, -way.1));
        let cost_ms = if delayed { 2.0 * HOP_MS } else { HOP_MS };
        Some(Hop { kind: HopKind::Escape, from: i, to: land.idx, land: land.tile, cast_ms: t, cost_ms })
    }

    /// A ready Surge or Dive (usable at `t`) casts from a tick tile after `i` up to `j`
    /// (the client's `escapePastKept`, for the greedy caster): an Escape landing on `j`
    /// would take its spot.
    #[allow(clippy::too_many_arguments)]
    fn ready_hop_casts_by<R: StepRule + ?Sized>(&self, rule: &mut R, tiles: &[Tile], i: usize, j: usize, end: usize, area: Option<&ArrivalArea>, t: f64) -> bool {
        let surge = self.surge_charge_v2(t).is_some();
        let dive = self.dive_usable(t);
        if !surge && !dive {
            return false;
        }
        let spare = self.surge_up(t) >= 2;
        let last = j.min(end.saturating_sub(END_GATE_TILES));
        (i + TICK_STEPS..=last).step_by(TICK_STEPS).any(|k| {
            let near = k + SURGE_PROGRESS_AHEAD >= end;
            (dive && best_dive_v2(rule, tiles, k, end, area).is_some_and(|l| l.idx - k >= dive_need(near, end, &l)))
                || (surge
                    && ray_landing(rule, tiles[k], tiles, k, end, area, unit(tiles[k], tiles[k + 1]), HOP_RANGE)
                        .is_some_and(|l| l.idx - k >= surge_need(near, end, &l, spare)))
        })
    }
}

/// Where a Surge from walk index `i` along `dir` lands, as a later walk index (any gain),
/// or None when it lands off the walk (or not at all).
fn surge_landing<R: StepRule + ?Sized>(rule: &mut R, tiles: &[Tile], i: usize, end: usize, dir: (i32, i32)) -> Option<usize> {
    let here = tiles[i];
    let last = end.min(i + HOP_LOOKAHEAD);
    // Cheap pre-check before the ray's up-to-100 step tests: some later walk tile must
    // lie on the ray.
    if !(i + 1..=last).any(|j| on_ray(here, dir, tiles[j])) {
        return None;
    }
    let land = ray(rule, here, dir, HOP_RANGE)?;
    (i + 1..=last).find(|&j| tiles[j] == land)
}

/// The Dive from walk index `i` with the best gain >= [`DIVE_MIN_GAIN`]: the furthest
/// later walk tile within [`HOP_RANGE`] (Chebyshev) that `greedy` reaches.
fn best_dive<R: StepRule + ?Sized>(rule: &mut R, tiles: &[Tile], i: usize, end: usize) -> Option<usize> {
    let here = tiles[i];
    let last = end.min(i + HOP_LOOKAHEAD);
    if i + DIVE_MIN_GAIN > last {
        return None;
    }
    (i + DIVE_MIN_GAIN..=last).rev().find(|&j| {
        let aim = tiles[j];
        aim.2 == here.2 && (aim.0 - here.0).abs().max((aim.1 - here.1).abs()) <= HOP_RANGE && greedy(rule, here, aim)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Open ground with walls: `blocked_edges` holds directed (x, y, dx, dy) steps that
    /// are refused (both ways are added by `wall`), `solid` tiles cannot be entered. A
    /// diagonal also needs both of its cardinal L-paths open (the builder's rule).
    #[derive(Default)]
    struct Grid {
        solid: HashSet<(i32, i32)>,
        blocked_edges: HashSet<(i32, i32, i32, i32)>,
    }

    impl Grid {
        fn wall(&mut self, x: i32, y: i32, dx: i32, dy: i32) {
            self.blocked_edges.insert((x, y, dx, dy));
            self.blocked_edges.insert((x + dx, y + dy, -dx, -dy));
        }
        fn card(&self, x: i32, y: i32, dx: i32, dy: i32) -> bool {
            !self.solid.contains(&(x + dx, y + dy)) && !self.blocked_edges.contains(&(x, y, dx, dy))
        }
    }

    impl StepRule for Grid {
        fn can_step(&mut self, x: i32, y: i32, _p: i32, dx: i32, dy: i32) -> bool {
            if dx == 0 || dy == 0 {
                return self.card(x, y, dx, dy);
            }
            self.card(x, y, dx, dy)
                && self.card(x, y, dx, 0)
                && self.card(x, y, 0, dy)
                && self.card(x + dx, y, 0, dy)
                && self.card(x, y + dy, dx, 0)
        }
    }

    fn t(x: i32, y: i32) -> Tile {
        (x, y, 0)
    }

    #[test]
    fn greedy_reaches_open_targets() {
        let mut g = Grid::default();
        assert!(greedy(&mut g, t(0, 0), t(7, 3)));
        assert!(greedy(&mut g, t(0, 0), t(-4, -9)));
        assert!(!greedy(&mut g, t(0, 0), (3, 3, 1)), "never across planes");
    }

    #[test]
    fn greedy_slides_around_a_corner() {
        // The NE diagonal out of (2,2) is refused (a solid corner tile at (3,2)
        // blocks the L-path), so the hop takes the y step, then continues diagonally.
        let mut g = Grid::default();
        g.solid.insert((3, 2));
        assert!(!g.can_step(2, 2, 0, 1, 1));
        assert!(greedy(&mut g, t(0, 0), t(5, 6)), "corner slide: blocked diagonal -> y step, then on");
        // Blocked diagonal AND blocked x step: the y step still carries it.
        let mut g = Grid::default();
        g.wall(0, 0, 1, 0);
        assert!(greedy(&mut g, t(0, 0), t(1, 4)));
    }

    #[test]
    fn greedy_refuses_when_no_step_is_possible() {
        // Target due east behind a wall: no diagonal (dy = 0), no y step, x refused.
        let mut g = Grid::default();
        g.wall(3, 0, 1, 0);
        assert!(!greedy(&mut g, t(0, 0), t(6, 0)));
        // Never leaves the rectangle: a wall across the whole box blocks, even though
        // walking around it is possible.
        let mut g = Grid::default();
        for y in 0..=3 {
            g.wall(2, y, 1, 0);
        }
        assert!(!greedy(&mut g, t(0, 0), t(5, 3)));
    }

    #[test]
    fn ray_stops_at_the_furthest_reachable_tile() {
        let mut g = Grid::default();
        assert_eq!(ray(&mut g, t(0, 0), (1, 0), HOP_RANGE), Some(t(10, 0)));
        assert_eq!(ray(&mut g, t(0, 0), (1, 1), HOP_RANGE), Some(t(10, 10)));
        g.wall(6, 0, 1, 0);
        assert_eq!(ray(&mut g, t(0, 0), (1, 0), HOP_RANGE), Some(t(6, 0)), "a cardinal surge stops at the wall");
        let mut g = Grid::default();
        g.wall(0, 0, 1, 0);
        assert_eq!(ray(&mut g, t(0, 0), (1, 0), HOP_RANGE), None, "no tile at all");
        // A diagonal surge slides past a corner and still lands on the ray.
        let mut g = Grid::default();
        g.solid.insert((4, 3));
        assert_eq!(ray(&mut g, t(0, 0), (1, 1), HOP_RANGE), Some(t(10, 10)));
    }

    #[test]
    fn on_ray_matches_the_ray_tiles() {
        for dir in [(1, 0), (0, -1), (1, 1), (-1, 1)] {
            for k in 1..=HOP_RANGE {
                assert!(on_ray(t(5, 5), dir, t(5 + dir.0 * k, 5 + dir.1 * k)));
            }
            assert!(!on_ray(t(5, 5), dir, t(5, 5)));
            assert!(!on_ray(t(5, 5), dir, t(5 + dir.0 * 11, 5 + dir.1 * 11)));
            assert!(!on_ray(t(5, 5), dir, t(5 - dir.0, 5 - dir.1)));
        }
        assert!(!on_ray(t(0, 0), (1, 1), t(3, 2)));
        assert!(!on_ray(t(0, 0), (1, 0), t(3, 1)));
        assert!(!on_ray(t(0, 0), (1, 0), (3, 0, 1)));
    }

    #[test]
    fn facing_is_the_nearest_octant() {
        assert_eq!(facing(10, 0), Some((1, 0)));
        assert_eq!(facing(10, 5), Some((1, 1)));
        assert_eq!(facing(10, 4), Some((1, 0)));
        assert_eq!(facing(-3, -3), Some((-1, -1)));
        assert_eq!(facing(4, -8), Some((1, -1)));
        assert_eq!(facing(0, 0), None);
    }

    fn line(n: i32, d: (i32, i32)) -> Vec<Tile> {
        (0..=n).map(|i| t(d.0 * i, d.1 * i)).collect()
    }

    fn abilities(surge: bool, dive: bool) -> Abilities {
        Abilities {
            surge,
            surge_charges: 2,
            surge_cooldown_ms: 10_200.0,
            dive,
            dive_available_in_ms: 0.0,
            dive_cooldown_ms: 10_200.0,
            ..Abilities::default()
        }
    }

    #[test]
    fn no_hops_without_abilities_and_the_walk_costs_300_a_tile() {
        let mut st = HopState::new(abilities(false, false));
        assert!(st.plan_walk(&mut Grid::default(), &line(20, (1, 0))).is_empty());
        assert_eq!(st.elapsed, 20.0 * 300.0);
        let mut st = HopState::new(abilities(false, false));
        st.plan_walk(&mut Grid::default(), &line(20, (1, 1)));
        assert_eq!(st.elapsed, 20.0 * 300.0, "diagonal steps cost 300 too");
    }

    #[test]
    fn dive_waits_for_the_reaction_then_takes_the_best_gain() {
        let mut st = HopState::new(abilities(false, true));
        let hops = st.plan_walk(&mut Grid::default(), &line(20, (1, 0)));
        // Ready at 0 + 700 ms reaction: cast at the first tile reached at >= 700 ms
        // (tile 3, 900 ms), aimed 10 tiles on.
        assert_eq!(hops, vec![Hop { kind: HopKind::Dive, from: 3, to: 13, land: t(13, 0), cast_ms: 900.0, cost_ms: HOP_MS }]);
        // 3 walked + hop + 7 walked.
        assert_eq!(st.elapsed, 10.0 * 300.0 + HOP_MS);
    }

    #[test]
    fn minimum_gains() {
        // 8 tiles: a dive gains at most 8 - 3 = 5 < 6.
        let mut st = HopState::new(abilities(true, true));
        assert!(st.plan_walk(&mut Grid::default(), &line(8, (1, 0))).is_empty());
        // 9 tiles: the dive gains exactly 6.
        let mut st = HopState::new(abilities(false, true));
        let hops = st.plan_walk(&mut Grid::default(), &line(9, (1, 0)));
        assert_eq!(hops.len(), 1);
        assert_eq!(hops[0].to - hops[0].from, 6);
        // A surge needs 8. The walk heads east, then turns north at a solid tile; the
        // surge from tile 3 (the first after the reaction) stops at the corner.
        let turn_at = |cx: i32| {
            let mut tiles = line(cx, (1, 0));
            tiles.extend((1..=15).map(|i| t(cx, i)));
            let mut g = Grid::default();
            g.solid.insert((cx + 1, 0));
            (tiles, g)
        };
        let (tiles, mut g) = turn_at(10); // gain 7
        let mut st = HopState::new(abilities(true, false));
        assert!(st.plan_walk(&mut g, &tiles).iter().all(|h| h.from != 3), "a 7-tile surge is not cast");
        let (tiles, mut g) = turn_at(11); // gain 8
        let mut st = HopState::new(abilities(true, false));
        let hops = st.plan_walk(&mut g, &tiles);
        assert_eq!(hops[0], Hop { kind: HopKind::Surge, from: 3, to: 11, land: t(11, 0), cast_ms: 900.0, cost_ms: HOP_MS });
    }

    #[test]
    fn end_gate() {
        // A walk of 30 that already used its dive: no hop is cast with < 5 tiles left,
        // even when every ability is ready (the gains rule it out too).
        let mut st = HopState::new(abilities(true, true));
        let hops = st.plan_walk(&mut Grid::default(), &line(30, (1, 0)));
        for h in &hops {
            assert!(30 - h.from >= END_GATE_TILES);
        }
        let mut st = HopState::new(abilities(true, true));
        st.elapsed = 5_000.0;
        assert!(st.plan_walk(&mut Grid::default(), &line(4, (1, 0))).is_empty());
    }

    #[test]
    fn no_surge_without_a_facing() {
        // After a landing the facing is unknown: the first step has to be walked. With a
        // ready surge and no hold left, the surge goes from tile 1, not tile 0.
        let mut st = HopState::new(abilities(true, false));
        st.elapsed = 10_000.0;
        st.other_action(0.0, LANDING_HOLD_MS);
        st.elapsed += LANDING_HOLD_MS; // the hold is over before the walk starts
        let hops = st.plan_walk(&mut Grid::default(), &line(20, (1, 0)));
        assert_eq!(hops[0].from, 1);
        assert_eq!(hops[0].kind, HopKind::Surge);
    }

    #[test]
    fn a_dive_gives_the_surge_its_facing() {
        // A surge and a dive chain: the second hop goes straight from the first landing.
        let mut st = HopState::new(abilities(true, true));
        let hops = st.plan_walk(&mut Grid::default(), &line(40, (1, 0)));
        assert!(hops.len() >= 2);
        assert_eq!(hops[0].kind, HopKind::Surge, "ties and longer gains go to the surge");
        // The second hop starts right where the first landed (chained, no walk between).
        assert_eq!(hops[1].from, hops[0].to);
        assert_eq!(hops[1].kind, HopKind::Dive);
        // And after a lone dive from a standstill, the surge uses the dive's facing.
        let mut st = HopState::new(abilities(true, true));
        st.surge_ready = vec![1e9, 1e9]; // surge busy at first
        let hops = st.plan_walk(&mut Grid::default(), &line(12, (1, 1)));
        assert_eq!(hops[0].kind, HopKind::Dive);
        assert_eq!(st.facing, Some((1, 1)));
    }

    #[test]
    fn cooldown_spacing_with_two_surge_charges() {
        let mut st = HopState::new(abilities(true, false));
        let hops = st.plan_walk(&mut Grid::default(), &line(200, (1, 0)));
        let surges: Vec<f64> = hops.iter().map(|h| h.cast_ms).collect();
        assert!(surges.len() >= 4, "{surges:?}");
        // Two charges: the first two casts are only the anti-spam delay apart...
        assert!(surges[1] - surges[0] >= SURGE_SPAM_MS && surges[1] - surges[0] < 2_000.0, "{surges:?}");
        // ...then each charge waits its own cooldown (+ reaction).
        assert!(surges[2] - surges[0] >= 10_200.0 + REACTION_MS, "{surges:?}");
        assert!(surges[3] - surges[1] >= 10_200.0 + REACTION_MS, "{surges:?}");
        for w in surges.windows(2) {
            assert!(w[1] - w[0] >= SURGE_SPAM_MS);
        }
    }

    #[test]
    fn no_hop_within_the_landing_hold() {
        let mut st = HopState::new(abilities(true, true));
        st.elapsed = 50_000.0;
        st.other_action(3_000.0, LANDING_HOLD_MS); // a teleport lands at 53,000
        let hops = st.plan_walk(&mut Grid::default(), &line(30, (1, 0)));
        assert!(hops[0].cast_ms >= 53_000.0 + LANDING_HOLD_MS);
        assert_eq!(hops[0].from, 4, "1,200 ms of walking = 4 tiles");
    }

    #[test]
    fn surge_must_land_on_the_walk() {
        // The walk turns north after 6 tiles. An east surge would land off the route, so
        // none goes before the turn; after it the facing is north and one does.
        let mut tiles = line(6, (1, 0));
        tiles.extend((1..=12).map(|i| t(6, i)));
        let mut st = HopState::new(abilities(true, false));
        let hops = st.plan_walk(&mut Grid::default(), &tiles);
        assert_eq!(hops.len(), 1);
        assert_eq!((hops[0].from, tiles[hops[0].to]), (7, t(6, 11)));
        // The dive takes the corner instead, from the first tile it is usable on.
        let mut st = HopState::new(abilities(false, true));
        let hops = st.plan_walk(&mut Grid::default(), &tiles);
        assert_eq!(hops[0].kind, HopKind::Dive);
        assert_eq!(hops[0].from, 3);
        assert_eq!(tiles[hops[0].to], t(6, 10), "aims at the furthest walk tile within 10 (Chebyshev)");
    }

    /// The walk east to (10,0), then north up x = 10; a solid tile at (11,0) stops an east
    /// Surge at the corner, and a wall between x = 5 and 6 from `wall_from_y` up keeps a
    /// Dive from (3,0) off the northern leg.
    fn corner_with_wall(wall_from_y: i32) -> (Vec<Tile>, Grid) {
        let mut tiles = line(10, (1, 0));
        tiles.extend((1..=20).map(|i| t(10, i)));
        let mut g = Grid::default();
        g.solid.insert((11, 0));
        for y in wall_from_y..=25 {
            g.wall(5, y, 1, 0);
        }
        (tiles, g)
    }

    #[test]
    fn a_short_surge_goes_when_it_sets_up_a_dive() {
        // At tile 3 (the first after the reaction) the Surge gains 7 (< 8) and the Dive 7.
        // From the Surge's landing the Dive gains 10: worth 3 more than the Dive now, so
        // the pair goes, Surge first, the Dive one tick later from its landing.
        let (tiles, mut g) = corner_with_wall(1);
        let mut st = HopState::new(abilities(true, true));
        let hops = st.plan_walk(&mut g, &tiles);
        assert_eq!(hops[0], Hop { kind: HopKind::Surge, from: 3, to: 10, land: t(10, 0), cast_ms: 900.0, cost_ms: HOP_MS });
        assert_eq!(hops[1], Hop { kind: HopKind::Dive, from: 10, to: 20, land: t(10, 10), cast_ms: 900.0 + HOP_MS, cost_ms: HOP_MS });
        // Without a Dive to follow, the same 7-tile Surge is not worth a charge.
        let mut st = HopState::new(abilities(true, false));
        assert!(st.plan_walk(&mut g, &tiles).iter().all(|h| h.from != 3));
    }

    #[test]
    fn pairs_take_the_order_that_skips_more() {
        // The Dive now reaches (10,1) (gain 8) and beats the Surge's 7 on its own, but
        // after it the Surge faces east, off the walk: 8 in all. Surge -> Dive skips 17.
        let (tiles, mut g) = corner_with_wall(2);
        let mut st = HopState::new(abilities(true, true));
        let hops = st.plan_walk(&mut g, &tiles);
        assert_eq!((hops[0].kind, hops[0].from, hops[0].to), (HopKind::Surge, 3, 10));
        assert_eq!((hops[1].kind, hops[1].from, hops[1].to), (HopKind::Dive, 10, 20));
    }

    #[test]
    fn learned_edges_overlay_walking() {
        use crate::hop_knowledge::HopKnowledge;
        let k = HopKnowledge::from_files([(
            "contrib-a.jsonl",
            r#"{"k":"pe:5:5:0:E","s":2,"w":0,"f":0,"m":7}
{"k":"se:7:5:0:N","s":2,"w":0,"f":0,"m":7}"#,
        )]);
        // Walking can't cross (5,5)->(6,5); a hop can, when (6,5) exists, either way.
        assert!(learned_step(&k, (5, 5, 0, 1, 0), || false, || true));
        assert!(learned_step(&k, (6, 5, 0, -1, 0), || false, || true));
        assert!(!learned_step(&k, (5, 5, 0, 1, 0), || false, || false), "no far tile");
        // A hop stops at (7,5)->(7,6) although walking passes.
        assert!(!learned_step(&k, (7, 5, 0, 0, 1), || true, || true));
        assert!(!learned_step(&k, (7, 6, 0, 0, -1), || true, || true));
        // Elsewhere walking decides.
        assert!(learned_step(&k, (1, 1, 0, 1, 1), || true, || true));
        assert!(!learned_step(&k, (1, 1, 0, 1, 1), || false, || true));
    }

    // ---- hop model 2 ----

    fn v2(surge: bool, dive: bool, escape: bool) -> Abilities {
        Abilities { model: HOP_MODEL_V2, escape, escape_charges: 2, escape_cooldown_ms: 10_200.0, ..abilities(surge, dive) }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    /// The walk east to (6,0), then north up x = 6 to (6,15).
    fn bend() -> Vec<Tile> {
        let mut tiles = line(6, (1, 0));
        tiles.extend((1..=15).map(|i| t(6, i)));
        tiles
    }

    #[test]
    fn v2_surge_goes_the_next_step_out_at_a_bend() {
        // At (6,0) the walk's next step is N: the 952-4 surge goes N from the bend tile
        // (model 1 had to walk a step north first).
        let tiles = bend();
        let mut st = HopState::new(v2(true, false, false));
        let hops = st.plan_walk(&mut Grid::default(), &tiles);
        assert_eq!((hops[0].kind, hops[0].from, hops[0].to, hops[0].land), (HopKind::Surge, 6, 16, t(6, 10)));
        // For 8 s after an Escape the step in says the way: E from the bend, off the walk.
        let mut st = HopState::new(v2(true, false, false));
        st.last_escape_at = Some(-1_000.0);
        let hops = st.plan_walk(&mut Grid::default(), &tiles);
        assert_eq!((hops[0].from, hops[0].land), (8, t(6, 12)));
    }

    #[test]
    fn v2_hops_fire_on_tick_tiles_and_the_walk_on_runs_in_the_hops_tick() {
        // Usable at 700 ms: tile 3 (900 ms) is stepped over, the dive goes from tile 4.
        let mut st = HopState::new(v2(false, true, false));
        let hops = st.plan_walk(&mut Grid::default(), &line(20, (1, 0)));
        assert_eq!(hops.len(), 1);
        let h = hops[0];
        assert_eq!((h.kind, h.from, h.to, h.cast_ms), (HopKind::Dive, 4, 14, 1_200.0));
        // The 2 steps after the landing run in the dive's tick 30 % of the time.
        let walk_on = 2.0 * WALK_STEP_MS * WALK_ON_SHARE_DIVE;
        assert!(close(h.cost_ms, HOP_MS - walk_on), "{}", h.cost_ms);
        // The clock is the walk plus the hop's cost: 10 steps of 300 + 600 - the walk-on.
        assert!(close(st.elapsed, 10.0 * WALK_STEP_MS + HOP_MS - walk_on), "{}", st.elapsed);
        // Every hop of a long walk fires an even number of tiles after the last landing.
        let mut st = HopState::new(v2(true, true, true));
        let hops = st.plan_walk(&mut Grid::default(), &line(200, (1, 0)));
        assert!(hops.len() >= 6);
        let mut anchor = 0;
        for h in &hops {
            assert_eq!((h.from - anchor) % TICK_STEPS, 0, "{hops:?}");
            anchor = h.to;
        }
    }

    #[test]
    fn ready_in_ms_is_honoured() {
        for model in [HOP_MODEL_V1, HOP_MODEL_V2] {
            let mut a = abilities(true, false);
            a.model = model;
            a.surge_ready_in_ms = [4_000.0, 4_000.0];
            let mut st = HopState::new(a);
            let hops = st.plan_walk(&mut Grid::default(), &line(40, (1, 0)));
            // Back at 4,000 + 700 ms reaction: tile 16 (4,800 ms).
            assert_eq!((hops[0].from, hops[0].cast_ms), (16, 4_800.0), "model {model}");
        }
        // One charge out: the first surge goes at once, the second waits for its charge.
        let mut a = v2(true, false, false);
        a.surge_ready_in_ms = [0.0, 9_000.0];
        let mut st = HopState::new(a);
        let hops = st.plan_walk(&mut Grid::default(), &line(60, (1, 0)));
        assert_eq!(hops[0].cast_ms, 1_200.0);
        assert!(hops[1].cast_ms >= 9_700.0, "{hops:?}");
    }

    #[test]
    fn v2_escape_turned_in_one_tick_then_on_the_last_charge() {
        let mut st = HopState::new(v2(false, false, true));
        let hops = st.plan_walk(&mut Grid::default(), &line(30, (1, 0)));
        assert_eq!(hops.len(), 2, "{hops:?}");
        // Both charges up: a click behind and Escape in one tick, 7 forward.
        let walk_on = 2.0 * WALK_STEP_MS * WALK_ON_SHARE_ESCAPE;
        let e = hops[0];
        assert_eq!((e.kind, e.from, e.to, e.land, e.cast_ms), (HopKind::Escape, 4, 11, t(11, 0), 1_200.0));
        assert!(close(e.cost_ms, HOP_MS - walk_on), "{}", e.cost_ms);
        // The last charge (1.8 s on): a tick stepping back onto (16,0), then 7 on from
        // there. It gains 23 - 17 - 2 = 4 of 6 - 2, and costs two ticks.
        let e = hops[1];
        assert_eq!((e.kind, e.from, e.to, e.land), (HopKind::Escape, 17, 23, t(23, 0)));
        assert!(close(e.cost_ms, 2.0 * HOP_MS - walk_on), "{}", e.cost_ms);
    }

    #[test]
    fn v2_free_escape_when_facing_away_from_the_way_on() {
        // Standing on a dive's landing facing E, the walk goes W: Escape goes W, no turn.
        let mut a = v2(false, false, true);
        a.escape_ready_in_ms = [0.0, 1e9]; // one charge: a turned escape would step back first
        let mut st = HopState::new(a);
        st.elapsed = 10_000.0;
        st.facing = Some((1, 0));
        st.since_hop = Some((HopKind::Dive, 10_000.0, true));
        let hops = st.plan_walk(&mut Grid::default(), &line(20, (-1, 0)));
        let e = hops[0];
        assert_eq!((e.kind, e.from, e.to, e.cast_ms), (HopKind::Escape, 0, 7, 10_000.0));
        assert!(close(e.cost_ms, HOP_MS - 2.0 * WALK_STEP_MS * WALK_ON_SHARE_ESCAPE), "one tick, not two");
    }

    #[test]
    fn v2_no_surge_straight_after_an_escape() {
        let run = |kind: HopKind| {
            let mut st = HopState::new(v2(true, false, false));
            st.elapsed = 10_000.0;
            st.facing = Some((1, 0));
            st.since_hop = Some((kind, 10_000.0, true));
            st.plan_walk(&mut Grid::default(), &line(30, (1, 0)))[0].from
        };
        assert_eq!(run(HopKind::Dive), 0, "after a dive facing E, the surge goes at once");
        assert_eq!(run(HopKind::Escape), 2, "after an escape, only once a step turned the player");
    }

    #[test]
    fn v2_surge_and_escape_share_a_two_tick_lock() {
        let tiles = line(30, (1, 0));
        let end = tiles.len() - 1;
        let mut g = Grid::default();
        // A surge locks Escape for 2 ticks...
        let mut st = HopState::new(v2(true, false, true));
        let hops = st.plan_walk(&mut g, &line(14, (1, 0)));
        assert_eq!(hops[0].kind, HopKind::Surge);
        assert_eq!(st.escape_gcd_until, hops[0].cast_ms + SURGE_ESCAPE_GCD_MS);
        // ...an Escape locks Surge...
        let mut st = HopState::new(v2(false, false, true));
        st.escape_gcd_until = 5_600.0;
        assert!(st.try_escape(&mut g, &tiles, 0, end, None, 5_000.0).is_none());
        assert!(st.try_escape(&mut g, &tiles, 0, end, None, 5_600.0).is_some());
        assert_eq!(st.surge_gcd_until, 5_600.0 + SURGE_ESCAPE_GCD_MS);
        // ...and another node between them clears it.
        let mut st = HopState::new(v2(true, false, true));
        st.surge_gcd_until = 1e9;
        st.other_action(0.0, 0.0);
        assert!(!st.surge_locked(LANDING_HOLD_MS));
        let mut st = HopState::new(v2(false, false, true));
        st.escape_gcd_until = 1e9;
        st.other_action(0.0, 0.0);
        assert!(st.try_escape(&mut g, &tiles, 0, end, None, 5_000.0).is_some());
    }

    #[test]
    fn v2_dive_after_an_escape_holds_surges() {
        let mut st = HopState::new(v2(true, true, false));
        st.elapsed = 20_000.0;
        st.last_escape_at = Some(18_000.0);
        st.facing = Some((1, 0));
        st.surge_ready = vec![1e9, 1e9]; // the dive goes alone first
        let hops = st.plan_walk(&mut Grid::default(), &line(12, (1, 0)));
        assert_eq!(hops[0].kind, HopKind::Dive);
        assert_eq!(st.back_dive_at, Some(hops[0].cast_ms));
        assert_eq!(st.surge_hold_until, hops[0].cast_ms + SURGE_BACK_HOLD_MS);
    }

    #[test]
    fn v2_one_tick_pair_costs_about_nothing_more() {
        let mut st = HopState::new(v2(true, true, false));
        let hops = st.plan_walk(&mut Grid::default(), &line(40, (1, 0)));
        let (s, d) = (hops[0], hops[1]);
        assert_eq!((s.kind, s.from, s.to, s.cast_ms), (HopKind::Surge, 4, 14, 1_200.0));
        assert_eq!(s.cost_ms, HOP_MS, "no walk on between the pair's hops");
        assert_eq!((d.kind, d.from, d.to, d.cast_ms), (HopKind::Dive, 14, 24, 1_200.0), "same tick");
        assert!(close(d.cost_ms, HOP_MS * (1.0 - PAIR_ONE_TICK_SHARE)));
    }

    #[test]
    fn v2_needs_are_the_clients() {
        // A 7-tile dive (model 1's need 6) is not cast mid-walk: Dive needs 8.
        let mut tiles = line(8, (1, 0)); // 7 from tile 1... with a wall after (8,0)
        tiles.extend((1..=40).map(|i| t(8, -i)));
        let mut g = Grid::default();
        for x in 0..=7 {
            g.wall(x, 0, 0, -1); // nothing south of the first leg: only (8,0) is a dive aim from it
        }
        let mut st = HopState::new(v2(false, true, false));
        st.elapsed = 10_000.0;
        let hops = st.plan_walk(&mut g, &tiles);
        assert!(hops.iter().all(|h| h.to - h.from >= DIVE_MIN_GAIN_V2), "{hops:?}");
        // On the last stretch a surge landing within 4 of the end needs only 4.
        let mut a = v2(true, false, false);
        a.surge_ready_in_ms = [0.0, 1e9];
        let mut st = HopState::new(a);
        st.elapsed = 10_000.0;
        st.facing = Some((1, 0));
        let mut g = Grid::default();
        g.wall(6, 0, 1, 0); // a surge from (0,0) stops at (6,0): gain 6, the walk's end
        let hops = st.plan_walk(&mut g, &line(6, (1, 0)));
        assert_eq!((hops[0].from, hops[0].to), (0, 6));
    }

    #[test]
    fn v2_area_landing_ends_the_walk() {
        // The route ends on (30,0), the first tile of an area that runs on to x = 40.
        let area = ArrivalArea::new((30..=40).flat_map(|x| (-3..=3).map(move |y| t(x, y)))).unwrap();
        let mut a = v2(true, false, false);
        a.surge_ready_in_ms = [6_000.0, 1e9];
        let mut st = HopState::new(a);
        let hops = st.plan_walk_in(&mut Grid::default(), &line(30, (1, 0)), Some(&area));
        // From (24,0) the surge lands (34,0), past the route's end but in the area: done.
        assert_eq!(hops.len(), 1);
        assert_eq!((hops[0].from, hops[0].to, hops[0].land), (24, 30, t(34, 0)));
        assert_eq!(st.elapsed, 24.0 * WALK_STEP_MS + HOP_MS);
        // Without the area that surge lands off the walk: none.
        let mut st = HopState::new(a);
        assert!(st.plan_walk(&mut Grid::default(), &line(30, (1, 0))).is_empty());
        // A dive aims at the area's own tiles: the walk round a corner into it is cut.
        let mut tiles = line(10, (1, 0));
        tiles.extend((1..=15).map(|y| t(10, y)));
        let area = ArrivalArea::new((0..=9).flat_map(|x| (5..=25).map(move |y| t(x, y))).chain([t(10, 15)])).unwrap();
        let mut st = HopState::new(v2(false, true, false));
        let hops = st.plan_walk_in(&mut Grid::default(), &tiles, Some(&area));
        assert_eq!((hops[0].kind, hops[0].from, hops[0].to), (HopKind::Dive, 4, tiles.len() - 1));
        assert!(area.contains(hops[0].land));
    }

    #[test]
    fn model_1_never_escapes() {
        let mut a = abilities(true, true);
        a.escape = true;
        a.escape_charges = 2;
        a.escape_cooldown_ms = 10_200.0;
        let with = HopState::new(a).plan_walk(&mut Grid::default(), &line(80, (1, 0)));
        let without = HopState::new(abilities(true, true)).plan_walk(&mut Grid::default(), &line(80, (1, 0)));
        assert_eq!(with, without);
        assert!(with.iter().all(|h| h.kind != HopKind::Escape));
    }

    #[test]
    fn dir8_is_the_games() {
        assert_eq!(dir8(20, 7), Some((1, 0)));
        assert_eq!(dir8(20, 9), Some((1, 0)));
        assert_eq!(dir8(20, 10), Some((1, 0)));
        assert_eq!(dir8(16, 9), Some((1, 1)));
        assert_eq!(dir8(-3, 12), Some((0, 1)));
        assert_eq!(dir8(0, 0), None);
    }
}
