use crate::eligibility::EligibilityMask;
use crate::snapshot::{walk_diagonal_ms, Snapshot, WALK_CARDINAL_MS};

/// Per-request macro-edge eligibility, folded once from the request's requirement mask
/// and quick-tele flag: the search then pays one bool index and one f32 load per macro
/// edge instead of walking each edge's requirement list on every expansion. Slots are in
/// macro-CSR order.
pub struct MacroFilter {
    pub allowed: Vec<bool>,
    pub w: Vec<f32>,
}

#[derive(Clone, Default)]
pub struct MacroEdgeData {
    pub reqs: Vec<usize>,
    pub kind_first: u32,
}

pub struct Adjacency {
    pub nodes: usize,
    /// One bit per node: does it have edges? Few do in the macro graph, so rows are kept
    /// only for those (a start per node would take 5 MB for about 1k edges).
    has: Vec<u64>,
    /// Set bits of `has` before each word.
    ranks: Vec<u32>,
    /// Row starts of the nodes that have edges, then the edge count.
    starts: Vec<u32>,
    pub dst: Vec<u32>,
    pub w: Vec<f32>,
}

impl Adjacency {
    pub fn build(nodes: usize, src: &[u32], dst: &[u32], w: &[f32]) -> Self {
        Self::build_with_data::<()>(nodes, src, dst, w, None).0
    }

    pub fn build_with_data<T: Clone + Default>(nodes: usize, src: &[u32], dst: &[u32], w: &[f32], data: Option<&[T]>) -> (Self, Vec<T>) {
        // Counting-sort placement groups each node's neighbors contiguously. No per-node
        // ordering is imposed: A* relaxation is order-independent, and the input edge
        // order (builder emission order) keeps results deterministic.
        assert!(src.len() <= u32::MAX as usize, "adjacency edge count exceeds u32 offsets");
        let mut has = vec![0u64; nodes.div_ceil(64)];
        for &s in src {
            assert!((s as usize) < nodes, "edge source out of range");
            has[s as usize >> 6] |= 1 << (s & 63);
        }
        let mut rows = 0;
        let ranks: Vec<u32> = has.iter().map(|w| { rows += w.count_ones(); rows - w.count_ones() }).collect();
        let row = |s: u32| (ranks[s as usize >> 6] + (has[s as usize >> 6] & ((1 << (s & 63)) - 1)).count_ones()) as usize;
        let mut starts = vec![0u32; rows as usize + 1];
        for &s in src { starts[row(s) + 1] += 1; }
        for i in 0..rows as usize { starts[i + 1] += starts[i]; }
        let mut cur = starts.clone();

        let len = dst.len();
        let mut adst = vec![0u32; len];
        let mut aw = vec![0f32; len];
        let mut adata = if data.is_some() { vec![T::default(); len] } else { Vec::new() };

        for i in 0..src.len() {
            let s = row(src[i]);
            let p = cur[s] as usize;
            adst[p] = dst[i];
            aw[p] = w[i];
            if let Some(d) = data {
                adata[p] = d[i].clone();
            }
            cur[s] += 1;
        }

        (Adjacency { nodes, has, ranks, starts, dst: adst, w: aw }, adata)
    }

    /// Whether `u` has any edge.
    #[inline(always)]
    pub fn has(&self, u: u32) -> bool {
        self.has.get(u as usize >> 6).is_some_and(|w| w >> (u & 63) & 1 != 0)
    }

    /// The slots of `u`'s edges in `dst` and `w`.
    #[inline]
    pub fn row(&self, u: u32) -> std::ops::Range<usize> {
        if !self.has(u) {
            return 0..0;
        }
        let i = u as usize >> 6;
        let r = (self.ranks[i] + (self.has[i] & ((1 << (u & 63)) - 1)).count_ones()) as usize;
        self.starts[r] as usize..self.starts[r + 1] as usize
    }

    pub fn neighbors(&self, u: u32) -> (&[u32], &[f32]) {
        let row = self.row(u);
        (&self.dst[row.clone()], &self.w[row])
    }
}

/// The walk grid, either borrowed zero-copy from the snapshot's CSR sections (service
/// path) or owned (tests / ad-hoc graphs). Weights are derived: cardinal 300ms,
/// diagonal `walk_diagonal_ms()` (300 + tie-break), selected by the per-slot diagonal bitmap.
pub enum WalkGraph<'a> {
    Csr {
        offsets: &'a [u32],
        dst: &'a [u32],
        diag: &'a [u8],
    },
    Owned(Adjacency),
}

impl<'a> WalkGraph<'a> {
    pub fn from_snapshot(s: &'a Snapshot) -> Self {
        WalkGraph::Csr { offsets: s.walk_offsets(), dst: s.walk_dst(), diag: s.walk_diag() }
    }

    pub fn from_edges(nodes: usize, src: &[u32], dst: &[u32], w: &[f32]) -> Self {
        WalkGraph::Owned(Adjacency::build(nodes, src, dst, w))
    }

    /// The node's neighbor-id slice (no weights). Exposed so the search can issue
    /// software prefetches for the per-node state of upcoming relaxations before the
    /// branchy relax loop serializes the loads.
    #[inline(always)]
    pub fn neighbor_ids(&self, u: u32) -> &[u32] {
        match self {
            WalkGraph::Csr { offsets, dst, .. } => {
                let ui = u as usize;
                if ui + 1 >= offsets.len() {
                    return &[];
                }
                &dst[offsets[ui] as usize..offsets[ui + 1] as usize]
            }
            WalkGraph::Owned(adj) => adj.neighbors(u).0,
        }
    }

    /// Internal iteration over (dst, weight): resolves the enum once per node, loads
    /// the node's <=2 diagonal-bitmap bytes once into a shift window, and selects the
    /// weight from a two-entry table — instead of a per-edge enum dispatch, per-edge
    /// bounds-checked bitmap byte load, and per-edge branch (the highest-frequency
    /// instruction stream in the engine). Weights are the identical constants, so
    /// results are bit-exact.
    #[inline]
    pub fn for_each_neighbor(&self, u: u32, mut f: impl FnMut(u32, f32)) {
        match self {
            WalkGraph::Csr { offsets, dst, diag } => {
                let ui = u as usize;
                if ui + 1 >= offsets.len() {
                    return;
                }
                let (s, e) = (offsets[ui] as usize, offsets[ui + 1] as usize);
                if s == e {
                    return;
                }
                let dsts = &dst[s..e];
                let w_table = [WALK_CARDINAL_MS, walk_diagonal_ms()];
                if dsts.len() <= 8 {
                    // <=8 slots starting at bit (s & 7) span at most two bitmap bytes.
                    let b0 = diag[s >> 3] as u16;
                    let b1 = diag.get((s >> 3) + 1).copied().unwrap_or(0) as u16;
                    let mut bits = (b0 | (b1 << 8)) >> (s & 7);
                    for &d in dsts {
                        f(d, w_table[(bits & 1) as usize]);
                        bits >>= 1;
                    }
                } else {
                    // Defensive fallback for non-grid CSR data (degree > 8).
                    for (i, &d) in dsts.iter().enumerate() {
                        let slot = s + i;
                        let is_diag = diag[slot / 8] & (1 << (slot % 8)) != 0;
                        f(d, w_table[is_diag as usize]);
                    }
                }
            }
            WalkGraph::Owned(adj) => {
                let (d, w) = adj.neighbors(u);
                for i in 0..d.len() {
                    f(d[i], w[i]);
                }
            }
        }
    }

    #[inline]
    pub fn neighbors(&self, u: u32) -> WalkIter<'_> {
        match self {
            WalkGraph::Csr { offsets, dst, diag } => {
                let u = u as usize;
                if u + 1 >= offsets.len() {
                    return WalkIter::Owned { dst: &[], w: &[], i: 0 };
                }
                let (s, e) = (offsets[u] as usize, offsets[u + 1] as usize);
                WalkIter::Csr { dst: &dst[s..e], diag, base: s, i: 0, diag_w: walk_diagonal_ms() }
            }
            WalkGraph::Owned(adj) => {
                let (d, w) = adj.neighbors(u);
                WalkIter::Owned { dst: d, w, i: 0 }
            }
        }
    }
}

pub enum WalkIter<'a> {
    Csr { dst: &'a [u32], diag: &'a [u8], base: usize, i: usize, diag_w: f32 },
    Owned { dst: &'a [u32], w: &'a [f32], i: usize },
}

impl Iterator for WalkIter<'_> {
    type Item = (u32, f32);
    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        match self {
            WalkIter::Csr { dst, diag, base, i, diag_w } => {
                if *i >= dst.len() { return None; }
                let d = dst[*i];
                let slot = *base + *i;
                let is_diag = diag[slot / 8] & (1 << (slot % 8)) != 0;
                *i += 1;
                Some((d, if is_diag { *diag_w } else { WALK_CARDINAL_MS }))
            }
            WalkIter::Owned { dst, w, i } => {
                if *i >= dst.len() { return None; }
                let out = (dst[*i], w[*i]);
                *i += 1;
                Some(out)
            }
        }
    }
}

/// Macro-edge graph (doors/teleport chains) plus per-edge requirement data. The walk
/// grid lives in [`WalkGraph`]; this provider only carries the ~1k macro edges, so
/// building it at load is trivial.
pub struct NeighborProvider {
    pub macro_edges: Adjacency,
    pub macro_data: Vec<MacroEdgeData>,
}

impl NeighborProvider {
    pub fn new(nodes: usize, macro_src: &[u32], macro_dst: &[u32], macro_w: &[f32]) -> Self {
        let (macro_edges, _) = Adjacency::build_with_data::<()>(nodes, macro_src, macro_dst, macro_w, None);
        NeighborProvider { macro_edges, macro_data: Vec::new() }
    }

    pub fn new_with_reqs(nodes: usize, macro_src: &[u32], macro_dst: &[u32], macro_w: &[f32], macro_kind_first: &[u32], macro_reqs: &[Vec<usize>]) -> Self {
        let data: Vec<MacroEdgeData> = macro_reqs
            .iter()
            .zip(macro_kind_first.iter())
            .map(|(r, &k)| MacroEdgeData { reqs: r.clone(), kind_first: k })
            .collect();
        let (macro_edges, sorted_data) = Adjacency::build_with_data(nodes, macro_src, macro_dst, macro_w, Some(&data));
        NeighborProvider { macro_edges, macro_data: sorted_data }
    }

    /// One-bit test for "does this node have any outgoing macro edge". The search
    /// guards its macro loop with this so >=99.9% of expansions skip the adjacency
    /// probe (and the iterator construction) entirely. Skipping empty ranges is
    /// relaxation-set-neutral, hence bit-exact.
    #[inline(always)]
    pub fn has_macro(&self, u: u32) -> bool {
        self.macro_edges.has(u)
    }

    /// Fold the request's eligibility mask and quick-tele flag into per-slot allow flags
    /// and effective weights. Called once per request, so the search's inner loop never
    /// touches requirement lists.
    pub fn macro_filter(&self, mask: &EligibilityMask, quick_tele: bool) -> MacroFilter {
        let n = self.macro_edges.dst.len();
        let mut allowed = vec![true; n];
        let mut w = self.macro_edges.w.clone();
        for (i, ed) in self.macro_data.iter().enumerate() {
            if ed.reqs.iter().any(|&idx| !mask.is_satisfied(idx)) {
                allowed[i] = false;
            }
            // Lodestone cost when hasQuickTele=1
            if quick_tele && ed.kind_first == 2 {
                w[i] = crate::QUICK_TELE_LODESTONE_MS;
            }
        }
        MacroFilter { allowed, w }
    }

    pub fn macro_neighbors<'a>(&'a self, u: u32, macro_filter: Option<&'a MacroFilter>) -> impl Iterator<Item = (u32, f32)> + 'a {
        let raw_w = &self.macro_edges.w;
        self.macro_edges.row(u).filter_map(move |slot| {
            let d = self.macro_edges.dst[slot];
            match macro_filter {
                Some(f) => {
                    if f.allowed[slot] {
                        Some((d, f.w[slot]))
                    } else {
                        None
                    }
                }
                None => Some((d, raw_w[slot])),
            }
        })
    }
}
