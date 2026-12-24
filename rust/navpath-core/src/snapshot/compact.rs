//! Compact snapshot file: only what cannot be derived, compressed (~0.3 MB instead of
//! ~250 MB). [`expand`] rebuilds the full image of [`super::manifest`] in memory, byte
//! for byte the file [`super::writer::write_snapshot`] would have written, and checks it
//! against the image hash stored by the builder. Searches therefore run on the same
//! bytes whichever file was loaded.
//!
//! What is derived, and from what:
//! * node keys: one occupancy bitmap per 8x8 tile block (Z-order within the block);
//! * walk edges: every edge is a step to an adjacent tile and has its mirror, so four of
//!   the eight directions suffice. Each is stored XOR a prediction (see [`Dirs`]), which
//!   leaves about 1 tile in 80 non-zero;
//! * edge order, diagonal bitmap, component ids: functions of the above;
//! * the ALT table: rebuilt from the table graph ([`crate::alt_build`]).
//!
//! File: `magic, FORMAT, SNAPSHOT_VERSION, PARAMS x u32, image hash [32]`, then
//! [`SECTIONS`] times `raw length u32, compressed length u32, brotli stream`. All LE.

use std::path::Path;

use rayon::prelude::*;

use super::manifest::{unpack_coord, SNAPSHOT_VERSION};
use super::writer::{replace_file, snapshot_image, AltFormat, AltSection, SnapshotSections, WriterError};
use crate::alt_build::components::{walk_components, Structure};
use crate::alt_build::dijkstra::AltGraph;
use crate::alt_build::landmarks::{build_alt, AltConfig, Strategy};

pub const COMPACT_MAGIC: [u8; 4] = *b"NPSC";
const FORMAT: u32 = 1;
const PARAMS: usize = 4;
const SECTIONS: usize = 15;
const HEADER: usize = 12 + PARAMS * 4 + 32;
/// Where the image hash sits in the file.
pub const HASH_OFFSET: u64 = (HEADER - 32) as u64;
/// Refuse to inflate a section beyond this (a corrupt length must not exhaust memory).
const MAX_SECTION: usize = 256 << 20;

/// CSR direction-bit order (the row order the engine's slot addressing relies on).
const DELTAS: [(i32, i32); 8] = [(-1, 0), (0, -1), (1, 0), (0, 1), (-1, 1), (-1, -1), (1, -1), (1, 1)];
const OPPOSITE: [usize; 8] = [2, 3, 0, 1, 6, 7, 4, 5];
const NONE: u32 = u32::MAX;

#[derive(Debug, thiserror::Error)]
pub enum CompactError {
    #[error(transparent)]
    Writer(#[from] WriterError),
    #[error("invalid compact snapshot: {0}")]
    Invalid(&'static str),
    #[error("compact snapshot was built for snapshot version {0}")]
    Version(u32),
}
use CompactError::Invalid;

/// How the ALT table of the image was built; the expansion repeats it.
#[derive(Debug, Clone, Copy)]
pub struct CompactOptions {
    pub alt: AltConfig,
    pub alt_format: AltFormat,
}

/// The non-walk edges of the table graph: macro edges, plus the full fairy-ring clique.
/// Two admissibility details (the runtime graph must be a SUBSET of this graph, edge for
/// edge, with weights >= the ones used here):
///  - fairy hops connect every ring to every other ring at the destination ring's cost;
///    per-request eligibility only removes rings, which keeps bounds valid;
///  - quick-tele replaces lodestone-first macro edges (kind_first == 2) with
///    QUICK_TELE_LODESTONE_MS at query time, so those use min(w, it).
pub fn table_extra_edges(
    macro_src: &[u32], macro_dst: &[u32], macro_w: &[f32], macro_kind_first: &[u32],
    fairy_nodes: &[u32], fairy_cost_ms: &[f32],
) -> (Vec<u32>, Vec<u32>, Vec<f32>) {
    let (mut src, mut dst) = (macro_src.to_vec(), macro_dst.to_vec());
    let mut w: Vec<f32> = macro_w
        .iter()
        .zip(macro_kind_first)
        .map(|(&w, &k)| if k == 2 { w.min(crate::QUICK_TELE_LODESTONE_MS) } else { w })
        .collect();
    for &a in fairy_nodes {
        for (&b, &cost) in fairy_nodes.iter().zip(fairy_cost_ms) {
            if a != b {
                src.push(a);
                dst.push(b);
                w.push(cost);
            }
        }
    }
    (src, dst, w)
}

/// Ids of the eight adjacent tiles of every node ([`NONE`] = no such tile).
fn neighbours(coords: &[u32]) -> Vec<[u32; 8]> {
    // Occupied 8x8 blocks: (key >> 6, first node id, bitmap over the low 6 key bits).
    let mut blocks: Vec<(u32, u32, u64)> = Vec::new();
    for (id, &k) in coords.iter().enumerate() {
        if blocks.last().map(|b| b.0) != Some(k >> 6) {
            blocks.push((k >> 6, id as u32, 0));
        }
        blocks.last_mut().unwrap().2 |= 1 << (k & 63);
    }
    let find = |k: u32, hint: usize| -> u32 {
        let b = if blocks[hint].0 == k >> 6 {
            hint
        } else {
            match blocks.binary_search_by_key(&(k >> 6), |b| b.0) {
                Ok(b) => b,
                Err(_) => return NONE,
            }
        };
        let (_, first, bits) = blocks[b];
        let bit = 1u64 << (k & 63);
        if bits & bit == 0 { NONE } else { first + (bits & (bit - 1)).count_ones() }
    };
    let mut out = vec![[NONE; 8]; coords.len()];
    out.par_chunks_mut(8192).enumerate().for_each(|(c, rows)| {
        let base = c * 8192;
        let mut hint = blocks.partition_point(|b| b.1 as usize <= base) - 1;
        for (i, row) in rows.iter_mut().enumerate() {
            let k = coords[base + i];
            if blocks[hint].0 != k >> 6 {
                hint += 1;
            }
            let (x, y, p) = unpack_coord(k);
            for (d, &(dx, dy)) in DELTAS.iter().enumerate() {
                let (nx, ny) = (x + dx, y + dy);
                if (0..32768).contains(&nx) && (0..32768).contains(&ny) {
                    row[d] = find(super::pack_coord(nx, ny, p), hint);
                }
            }
        }
    });
    out
}

/// Direction masks under construction. The stored nibble per node covers E, N, NE, NW:
/// cardinals are predicted open when both tiles exist, a diagonal when the four
/// cardinal steps around its square are.
struct Dirs<'a> {
    nb: &'a [[u32; 8]],
    mask: Vec<u8>,
}

const STORED: [usize; 4] = [2, 3, 7, 4];

impl Dirs<'_> {
    fn has(&self, u: u32, d: usize) -> bool {
        u != NONE && self.mask[u as usize] >> d & 1 == 1
    }

    fn predict(&self, u: u32, d: usize) -> bool {
        let nb = &self.nb[u as usize];
        match d {
            2 | 3 => nb[d] != NONE,
            // NE = E and N, then N of E and E of N; NW likewise with W.
            _ => {
                let h = if d == 7 { 2 } else { 0 };
                self.has(u, h) && self.has(u, 3) && self.has(nb[h], 3) && self.has(nb[3], h)
            }
        }
    }

    /// Set direction `d` of every node from the residual bit `b`, with its mirror.
    fn decode(&mut self, residual: &[u8], b: usize) -> Result<(), CompactError> {
        let d = STORED[b];
        for u in 0..self.mask.len() {
            if self.predict(u as u32, d) != (residual[u] >> b & 1 == 1) {
                let v = self.nb[u][d];
                if v == NONE {
                    return Err(Invalid("walk edge to a missing tile"));
                }
                self.mask[u] |= 1 << d;
                self.mask[v as usize] |= 1 << OPPOSITE[d];
            }
        }
        Ok(())
    }
}

fn encode_walk(coords: &[u32], offsets: &[u32], dst: &[u32]) -> Result<Vec<u8>, CompactError> {
    let nb = neighbours(coords);
    let mut mask = vec![0u8; coords.len()];
    for u in 0..coords.len() {
        for &v in &dst[offsets[u] as usize..offsets[u + 1] as usize] {
            let d = nb[u].iter().position(|&x| x == v).ok_or(Invalid("walk edge is not a step to an adjacent tile"))?;
            mask[u] |= 1 << d;
        }
    }
    let dirs = Dirs { nb: &nb, mask };
    Ok((0..coords.len() as u32)
        .map(|u| (0..4).fold(0, |r, b| r | ((dirs.predict(u, STORED[b]) != dirs.has(u, STORED[b])) as u8) << b))
        .collect())
}

/// (offsets, dst, diagonal bitmap) of the walk CSR.
fn decode_walk(coords: &[u32], residual: &[u8]) -> Result<(Vec<u32>, Vec<u32>, Vec<u8>), CompactError> {
    let nb = neighbours(coords);
    let mut dirs = Dirs { nb: &nb, mask: vec![0; coords.len()] };
    for b in 0..4 {
        dirs.decode(residual, b)?;
    }
    let edges: usize = dirs.mask.iter().map(|m| m.count_ones() as usize).sum();
    let mut offsets = Vec::with_capacity(coords.len() + 1);
    let mut dst = Vec::with_capacity(edges);
    let mut diag = vec![0u8; edges.div_ceil(8)];
    offsets.push(0);
    for (row, &mask) in nb.iter().zip(&dirs.mask) {
        let mut m = mask;
        while m != 0 {
            let d = m.trailing_zeros() as usize;
            m &= m - 1;
            if d >= 4 {
                diag[dst.len() / 8] |= 1 << (dst.len() % 8);
            }
            dst.push(row[d]);
        }
        offsets.push(dst.len() as u32);
    }
    Ok((offsets, dst, diag))
}

fn le32<T: Copy>(v: &[T], f: impl Fn(T) -> u32) -> Vec<u8> {
    v.iter().flat_map(|&x| f(x).to_le_bytes()).collect()
}
fn u32s(b: &[u8]) -> Result<Vec<u32>, CompactError> {
    if b.len() % 4 != 0 {
        return Err(Invalid("section length"));
    }
    Ok(b.chunks_exact(4).map(|c| u32::from_le_bytes(c.try_into().unwrap())).collect())
}
fn f32s(b: &[u8]) -> Result<Vec<f32>, CompactError> {
    Ok(u32s(b)?.into_iter().map(f32::from_bits).collect())
}

/// Write the compact form of `s`. The file is expanded and compared with the image of
/// `s` before it is written, so a snapshot that would not load is never produced.
/// Returns the image hash and the file size.
pub fn write_compact(path: impl AsRef<Path>, s: &SnapshotSections, o: &CompactOptions) -> Result<([u8; 32], usize), CompactError> {
    let (_, hash) = snapshot_image(s, AltSection::encode(s.lm_tab, s.coords_packed, s.landmarks.len(), o.alt_format)?)?;
    let (mut keys, mut bits): (Vec<u32>, Vec<u64>) = (Vec::new(), Vec::new());
    for &k in s.coords_packed {
        if keys.last() != Some(&(k >> 6)) {
            keys.push(k >> 6);
            bits.push(0);
        }
        *bits.last_mut().unwrap() |= 1 << (k & 63);
    }
    let gaps: Vec<u32> = keys.iter().scan(0, |p, &k| Some(k - std::mem::replace(p, k))).collect();
    let id = |x: u32| x;
    let sections: [Vec<u8>; SECTIONS] = [
        le32(&gaps, id),
        bits.iter().flat_map(|b| b.to_le_bytes()).collect(),
        encode_walk(s.coords_packed, s.walk_offsets, s.walk_dst)?,
        le32(s.macro_src, id),
        le32(s.macro_dst, id),
        le32(s.macro_w, f32::to_bits),
        le32(s.macro_kind_first, id),
        le32(s.macro_id_first, id),
        le32(s.macro_meta_lens, id),
        s.macro_meta_blob.to_vec(),
        le32(s.req_tags, id),
        le32(s.fairy_nodes, id),
        le32(s.fairy_cost_ms, f32::to_bits),
        le32(s.fairy_meta_lens, id),
        s.fairy_meta_blob.to_vec(),
    ];
    let mut out = Vec::new();
    out.extend_from_slice(&COMPACT_MAGIC);
    let params = [
        o.alt.count as u32,
        (o.alt.strategy == Strategy::Scc) as u32,
        o.alt.local_fill as u32,
        match o.alt_format {
            AltFormat::U16 => 0,
            AltFormat::Packed => 1,
            AltFormat::Blocks => 2,
        },
    ];
    for v in [FORMAT, SNAPSHOT_VERSION].into_iter().chain(params) {
        out.extend_from_slice(&v.to_le_bytes());
    }
    out.extend_from_slice(&hash);
    let packed: Vec<Vec<u8>> = sections
        .par_iter()
        .map(|raw| {
            let mut z = Vec::new();
            let p = brotli::enc::BrotliEncoderParams { quality: 11, lgwin: 24, size_hint: raw.len(), ..Default::default() };
            brotli::BrotliCompress(&mut &raw[..], &mut z, &p).map(|_| z).map_err(WriterError::Io)
        })
        .collect::<Result<_, _>>()?;
    for (raw, z) in sections.iter().zip(&packed) {
        out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        out.extend_from_slice(&(z.len() as u32).to_le_bytes());
        out.extend_from_slice(z);
    }
    expand(&out)?;
    replace_file(path.as_ref(), |f| Ok(std::io::Write::write_all(f, &out)?))?;
    Ok((hash, out.len()))
}

/// Rebuild the snapshot image from a compact file's bytes.
pub fn expand(file: &[u8]) -> Result<memmap2::Mmap, CompactError> {
    if file.len() < HEADER || file[..4] != COMPACT_MAGIC {
        return Err(Invalid("header"));
    }
    let head = u32s(&file[4..12 + PARAMS * 4])?;
    if head[0] != FORMAT {
        return Err(Invalid("unknown compact format"));
    }
    if head[1] != SNAPSHOT_VERSION {
        return Err(CompactError::Version(head[1]));
    }
    let t = std::time::Instant::now();
    let ms = |t: std::time::Instant| t.elapsed().as_millis() as u64;
    let mut at = HEADER;
    let mut streams = Vec::with_capacity(SECTIONS);
    for _ in 0..SECTIONS {
        let lens = file.get(at..at + 8).ok_or(Invalid("truncated"))?;
        let lens = u32s(lens)?;
        let (raw, z) = (lens[0] as usize, lens[1] as usize);
        if raw > MAX_SECTION {
            return Err(Invalid("section too large"));
        }
        streams.push((raw, file.get(at + 8..at + 8 + z).ok_or(Invalid("truncated"))?));
        at += 8 + z;
    }
    let sec: Vec<Vec<u8>> = streams
        .par_iter()
        .map(|&(raw, z)| {
            let mut out = Vec::with_capacity(raw);
            let mut r = std::io::Read::take(brotli::Decompressor::new(z, 1 << 16), raw as u64 + 1);
            std::io::Read::read_to_end(&mut r, &mut out).map_err(|_| Invalid("corrupt stream"))?;
            if out.len() == raw { Ok(out) } else { Err(Invalid("section length")) }
        })
        .collect::<Result<_, _>>()?;

    let gaps = u32s(&sec[0])?;
    if sec[1].len() != gaps.len() * 8 {
        return Err(Invalid("tile blocks"));
    }
    let mut coords: Vec<u32> = Vec::with_capacity(sec[2].len());
    let mut key = 0u32;
    for (i, (&gap, b)) in gaps.iter().zip(sec[1].chunks_exact(8)).enumerate() {
        key = key.checked_add(gap).filter(|&k| k < 1 << 26 && (i == 0 || gap > 0)).ok_or(Invalid("tile blocks"))?;
        let mut bits = u64::from_le_bytes(b.try_into().unwrap());
        while bits != 0 {
            coords.push(key << 6 | bits.trailing_zeros());
            bits &= bits - 1;
        }
    }
    let n = coords.len();
    if n == 0 || sec[2].len() != n {
        return Err(Invalid("tile count"));
    }
    let inflate_ms = ms(t);
    let t = std::time::Instant::now();
    let (walk_offsets, walk_dst, walk_diag) = decode_walk(&coords, &sec[2])?;
    let (walk_comp, comps) = walk_components(&walk_offsets, &walk_dst);
    if comps > 1 << 16 {
        return Err(Invalid("too many walk components"));
    }
    let comp: Vec<u16> = walk_comp.iter().map(|&c| c as u16).collect();

    let walk_ms = ms(t);
    let t = std::time::Instant::now();

    let (macro_src, macro_dst, macro_w) = (u32s(&sec[3])?, u32s(&sec[4])?, f32s(&sec[5])?);
    let (kind, first_id, macro_lens) = (u32s(&sec[6])?, u32s(&sec[7])?, u32s(&sec[8])?);
    let (fairy_nodes, fairy_cost, fairy_lens) = (u32s(&sec[11])?, f32s(&sec[12])?, u32s(&sec[13])?);
    let m = macro_src.len();
    if [macro_dst.len(), macro_w.len(), kind.len(), first_id.len(), macro_lens.len()] != [m; 5]
        || [fairy_cost.len(), fairy_lens.len()] != [fairy_nodes.len(); 2]
    {
        return Err(Invalid("edge arrays"));
    }
    // Metadata records are stored back to back.
    let starts = |lens: &[u32], blob: &[u8]| -> Result<Vec<u32>, CompactError> {
        let mut end = 0u32;
        let v = lens.iter().map(|&l| {
            let at = end;
            end = end.checked_add(l).ok_or(Invalid("metadata lengths"))?;
            Ok(at)
        });
        let v: Vec<u32> = v.collect::<Result<_, CompactError>>()?;
        if end as usize == blob.len() { Ok(v) } else { Err(Invalid("metadata lengths")) }
    };
    let (macro_offs, fairy_offs) = (starts(&macro_lens, &sec[9])?, starts(&fairy_lens, &sec[14])?);

    let alt = AltConfig {
        count: head[2] as usize,
        strategy: if head[3] == 1 { Strategy::Scc } else { Strategy::Legacy },
        local_fill: head[4] == 1,
    };
    let alt_format = match head[5] {
        0 => AltFormat::U16,
        1 => AltFormat::Packed,
        2 => AltFormat::Blocks,
        _ => return Err(Invalid("landmark table format")),
    };
    if alt.count > 4096 {
        return Err(Invalid("landmark count"));
    }
    let (xs, xd, xw) = table_extra_edges(&macro_src, &macro_dst, &macro_w, &kind, &fairy_nodes, &fairy_cost);
    let graph = AltGraph::new(n, &walk_offsets, &walk_dst, &walk_diag, &xs, &xd, &xw);
    let structure = Structure::new(walk_comp, comps, graph.fwd.pairs());
    let (plan, mut lm_tab) = build_alt(&graph, &structure, &alt);
    drop((graph, structure));
    // Encoded first, so that the plain table (the largest thing here) is gone before the
    // image exists.
    let section = AltSection::encode(&lm_tab, &coords, plan.landmarks.len(), alt_format)?;
    if alt_format != AltFormat::U16 {
        lm_tab = Vec::new();
    }

    let alt_ms = ms(t);
    let t = std::time::Instant::now();
    let (image, hash) = snapshot_image(
        &SnapshotSections {
            coords_packed: &coords,
            walk_offsets: &walk_offsets,
            walk_dst: &walk_dst,
            walk_diag: &walk_diag,
            comp: &comp,
            walk_components: comps as u32,
            macro_src: &macro_src,
            macro_dst: &macro_dst,
            macro_w: &macro_w,
            macro_kind_first: &kind,
            macro_id_first: &first_id,
            macro_meta_offs: &macro_offs,
            macro_meta_lens: &macro_lens,
            macro_meta_blob: &sec[9],
            req_tags: &u32s(&sec[10])?,
            landmarks: &plan.landmarks,
            lm_tab: &lm_tab,
            fairy_nodes: &fairy_nodes,
            fairy_cost_ms: &fairy_cost,
            fairy_meta_offs: &fairy_offs,
            fairy_meta_lens: &fairy_lens,
            fairy_meta_blob: &sec[14],
        },
        section,
    )?;
    if hash[..] != file[HEADER - 32..HEADER] {
        return Err(Invalid("the expanded image does not match the builder's hash"));
    }
    tracing::info!(inflate_ms, walk_ms, alt_ms, image_ms = ms(t), bytes = file.len(), "expanded compact snapshot");
    Ok(image)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::snapshot::{pack_coord, write_snapshot, Snapshot, WriteOptions};

    /// A map with holes, walls, planes and one-way edges, written both ways.
    fn write_both(dir: &Path, landmarks: usize, alt_format: AltFormat) {
        let mut rng = 0x9E37_79B9u32;
        let mut next = || { rng ^= rng << 13; rng ^= rng >> 17; rng ^= rng << 5; rng };
        let mut coords: Vec<u32> = Vec::new();
        for (x0, y0, p, size) in [(3190, 3190, 0, 60), (0, 0, 0, 20), (32700, 32748, 3, 20), (2816, 9000, 1, 33)] {
            for i in 0..size * size {
                if next() % 5 != 0 {
                    coords.push(pack_coord(x0 + i % size, y0 + i / size, p));
                }
            }
        }
        coords.sort_unstable();
        let n = coords.len();
        // Symmetric random edge removal, so both predictions and exceptions occur.
        let nb = neighbours(&coords);
        let mut mask = vec![0u8; n];
        for u in 0..n {
            for d in [2, 3, 7, 4] {
                if nb[u][d] != NONE && next() % 7 != 0 {
                    mask[u] |= 1 << d;
                    mask[nb[u][d] as usize] |= 1 << OPPOSITE[d];
                }
            }
        }
        let (mut offs, mut dst, mut slots) = (vec![0u32], Vec::new(), Vec::new());
        for u in 0..n {
            for d in (0..8).filter(|d| mask[u] >> d & 1 == 1) {
                dst.push(nb[u][d]);
                slots.push(d >= 4);
            }
            offs.push(dst.len() as u32);
        }
        let mut diag = vec![0u8; dst.len().div_ceil(8)];
        for (i, _) in slots.iter().enumerate().filter(|s| *s.1) {
            diag[i / 8] |= 1 << (i % 8);
        }
        let (comp, comps) = walk_components(&offs, &dst);
        let ids: Vec<u16> = comp.iter().map(|&c| c as u16).collect();
        let m = 40;
        let src: Vec<u32> = (0..m).map(|_| next() % n as u32).collect();
        let to: Vec<u32> = (0..m).map(|_| next() % n as u32).collect();
        let w: Vec<f32> = (0..m).map(|i| if i == 39 { f32::INFINITY } else { 600.0 * (i + 1) as f32 }).collect();
        let kind: Vec<u32> = (0..m as u32).map(|i| i % 4).collect();
        let lens = vec![2u32; m];
        let moffs: Vec<u32> = (0..m as u32).map(|i| i * 2).collect();
        let rings = [5u32, 900, n as u32 - 3];
        let cost = [2400.0f32, 3000.0, 1800.0];
        let (xs, xd, xw) = table_extra_edges(&src, &to, &w, &kind, &rings, &cost);
        let g = AltGraph::new(n, &offs, &dst, &diag, &xs, &xd, &xw);
        let st = Structure::new(comp, comps, g.fwd.pairs());
        let alt = AltConfig { count: landmarks, strategy: Strategy::Scc, local_fill: true };
        let (plan, tab) = build_alt(&g, &st, &alt);
        let s = SnapshotSections {
            coords_packed: &coords, walk_offsets: &offs, walk_dst: &dst, walk_diag: &diag, comp: &ids,
            walk_components: comps as u32, macro_src: &src, macro_dst: &to, macro_w: &w, macro_kind_first: &kind,
            macro_id_first: &kind, macro_meta_offs: &moffs, macro_meta_lens: &lens, macro_meta_blob: &b"{}".repeat(m),
            req_tags: &[1, 2, 3], landmarks: &plan.landmarks, lm_tab: &tab, fairy_nodes: &rings, fairy_cost_ms: &cost,
            fairy_meta_offs: &[0, 2, 4], fairy_meta_lens: &[2, 2, 2], fairy_meta_blob: b"{}{}{}",
        };
        let full = write_snapshot(dir.join("full"), &s, &WriteOptions { alt_format }).unwrap();
        let (hash, _) = write_compact(dir.join("compact"), &s, &CompactOptions { alt, alt_format }).unwrap();
        assert_eq!(hash, full.hash);
    }

    #[test]
    fn expands_to_the_full_image() {
        for (landmarks, format) in [(16, AltFormat::Packed), (16, AltFormat::U16), (16, AltFormat::Blocks), (0, AltFormat::Blocks), (0, AltFormat::Packed)] {
            let dir = tempfile::tempdir().unwrap();
            write_both(dir.path(), landmarks, format);
            let full = std::fs::read(dir.path().join("full")).unwrap();
            let compact = std::fs::read(dir.path().join("compact")).unwrap();
            assert!(compact.len() * 10 < full.len(), "{} vs {}", compact.len(), full.len());
            assert!(expand(&compact).unwrap()[..] == full[..], "image differs");
            let (a, b) = (Snapshot::open(dir.path().join("full")).unwrap(), Snapshot::open(dir.path().join("compact")).unwrap());
            assert_eq!(a.tail_hash_hex(), b.tail_hash_hex());
        }
    }

    /// Damage never panics and never loads: every truncation, every header byte, and a
    /// sample of payload bytes.
    #[test]
    fn damaged_files_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        write_both(dir.path(), 0, AltFormat::Packed);
        let good = std::fs::read(dir.path().join("compact")).unwrap();
        for len in (0..good.len()).step_by(97) {
            assert!(expand(&good[..len]).is_err(), "truncated to {len}");
        }
        for at in (0..HEADER + 8).chain((HEADER + 8..good.len()).step_by(41)) {
            let mut bad = good.clone();
            bad[at] ^= 0x15;
            // The strategy and fill flags do not matter with 0 landmarks; all else must fail.
            if !(16..24).contains(&at) {
                assert!(expand(&bad).is_err(), "flipped byte {at}");
            }
        }
    }
}
