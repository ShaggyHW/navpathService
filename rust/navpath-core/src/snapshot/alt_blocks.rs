//! Exact ALT table in 4x4-tile blocks (snapshot `alt_format = 2`).
//!
//! The nodes of a 4x4 tile block (consecutive ids, equal `key >> 4`) are a few steps
//! apart, so are their distances to any landmark, and `fw - bw` hardly changes between
//! them. A block therefore stores one base value per lane, and per node only what is left:
//!
//! ```text
//! section   = [ directory: u32 per node ][ records, each starting on 64 bytes ][ 64 zeros ]
//! directory = record position / 64 << 7 | row class << 4 | row index in the block
//! record    = [ base: (fw, bw) u16 per landmark ][ row ] ...
//! row       = [ main per landmark ][ second per landmark ]
//! bw = base_bw + main        fw = base_fw + second (+ main in the paired classes)
//! ```
//!
//! A base of [`ALT_UNREACHABLE`] makes the lane unreachable for the whole block; when only
//! `bw` is, `main` serves `fw` alone. [`RAW`] rows hold the plain u16 lanes: blocks that
//! mix reachable and unreachable nodes, or spread too far (under 1% of nodes).
//!
//! At 64 landmarks most rows take 40 or 64 bytes instead of 256, and all values are exact.

use rayon::prelude::*;

use super::manifest::ALT_UNREACHABLE;

/// 4-bit main, 1-bit second, paired.
pub const PAIR4: u8 = 0;
/// 4-bit main and second.
pub const EACH4: u8 = 1;
/// 8-bit main, 1-bit second, paired.
pub const PAIR8: u8 = 2;
/// 8-bit main and second.
pub const EACH8: u8 = 3;
/// Plain (fw, bw) u16 lanes.
pub const RAW: u8 = 4;

/// Record alignment.
pub const UNIT: usize = 64;

/// (bits of main, bits of second) per landmark.
const fn widths(class: u8) -> (usize, usize) {
    match class {
        PAIR4 => (4, 1),
        EACH4 => (4, 4),
        PAIR8 => (8, 1),
        EACH8 => (8, 8),
        _ => (16, 16),
    }
}

/// Bytes of (main, second) in a row.
#[inline(always)]
const fn row_parts(class: u8, landmarks: usize) -> (usize, usize) {
    let (main, second) = widths(class);
    ((landmarks * main).div_ceil(8), (landmarks * second).div_ceil(8))
}

const fn is_paired(class: u8) -> bool {
    class == PAIR4 || class == PAIR8
}

/// Bytes before the records.
pub const fn directory_bytes(nodes: usize, landmarks: usize) -> usize {
    if landmarks == 0 { 0 } else { (nodes * 4).next_multiple_of(UNIT) }
}

/// One block's row class and base lanes.
struct Block {
    class: u8,
    base: Vec<u16>,
}

fn plan_block(rows: &[u16], landmarks: usize) -> Block {
    let stride = 2 * landmarks;
    let mut base = vec![0u16; stride];
    let mut paired = true;
    // Widest main and second so far, per layout.
    let (mut main, mut second, mut each_main, mut each_second) = (0i32, 0i32, 0i32, 0i32);
    let mut paired_fw = vec![0u16; landmarks];
    for l in 0..landmarks {
        let lane = |k: usize| rows.chunks_exact(stride).map(move |r| r[2 * l + k]);
        let range = |k: usize| {
            let (lo, hi) = lane(k).fold((u16::MAX, 0), |(lo, hi), v| (lo.min(v), hi.max(v)));
            // All unreachable, all reachable, or a mix no base can express.
            if lo == ALT_UNREACHABLE { Some(None) } else if hi == ALT_UNREACHABLE { None } else { Some(Some((lo, (hi - lo) as i32))) }
        };
        let (Some(fw), Some(bw)) = (range(0), range(1)) else {
            return Block { class: RAW, base: vec![0; stride] };
        };
        base[2 * l] = fw.map_or(ALT_UNREACHABLE, |f| f.0);
        base[2 * l + 1] = bw.map_or(ALT_UNREACHABLE, |b| b.0);
        paired_fw[l] = base[2 * l];
        each_main = each_main.max(bw.map_or(0, |b| b.1));
        each_second = each_second.max(fw.map_or(0, |f| f.1));
        match (fw, bw) {
            (Some(_), Some((bw_lo, spread))) => {
                let rest = || lane(0).zip(lane(1)).map(|(f, b)| f as i32 - (b - bw_lo) as i32);
                let (lo, hi) = rest().fold((i32::MAX, i32::MIN), |(lo, hi), v| (lo.min(v), hi.max(v)));
                paired &= (0..ALT_UNREACHABLE as i32).contains(&lo);
                paired_fw[l] = lo as u16;
                main = main.max(spread);
                second = second.max(hi - lo);
            }
            (one, other) => main = main.max(one.or(other).map_or(0, |v| v.1)),
        }
    }
    paired &= second <= 1;
    let class = if paired && main < 16 {
        PAIR4
    } else if each_main < 16 && each_second < 16 {
        EACH4
    } else if paired && main < 256 {
        PAIR8
    } else if each_main < 256 && each_second < 256 {
        EACH8
    } else {
        return Block { class: RAW, base: vec![0; stride] };
    };
    if is_paired(class) {
        for (l, &f) in paired_fw.iter().enumerate() {
            base[2 * l] = f;
        }
    }
    Block { class, base }
}

fn write_record(out: &mut [u8], rows: &[u16], block: &Block, landmarks: usize) {
    let stride = 2 * landmarks;
    for (o, b) in out.chunks_exact_mut(2).zip(&block.base) {
        o.copy_from_slice(&b.to_le_bytes());
    }
    let (main_bytes, second_bytes) = row_parts(block.class, landmarks);
    let out = out[2 * stride..].chunks_exact_mut(main_bytes + second_bytes);
    for (out, row) in out.zip(rows.chunks_exact(stride)) {
        if block.class == RAW {
            for (o, v) in out.chunks_exact_mut(2).zip(row) {
                o.copy_from_slice(&v.to_le_bytes());
            }
            continue;
        }
        let (main_bits, second_bits) = widths(block.class);
        let (main_out, second_out) = out.split_at_mut(main_bytes);
        for l in 0..landmarks {
            let off = |k: usize| if block.base[2 * l + k] == ALT_UNREACHABLE { 0 } else { row[2 * l + k] - block.base[2 * l + k] };
            let (main, second) = if !is_paired(block.class) {
                (off(1), off(0))
            } else if block.base[2 * l + 1] == ALT_UNREACHABLE {
                (off(0), 0)
            } else if block.base[2 * l] == ALT_UNREACHABLE {
                (off(1), 0)
            } else {
                (off(1), off(0) - off(1))
            };
            main_out[l * main_bits / 8] |= (main as u8) << (l * main_bits % 8);
            second_out[l * second_bits / 8] |= (second as u8) << (l * second_bits % 8);
        }
    }
}

/// Encode the plain interleaved table of nodes with the ascending coordinate `keys`.
pub fn pack_blocks(tab: &[u16], keys: &[u32], landmarks: usize) -> Vec<u8> {
    let stride = 2 * landmarks;
    assert_eq!(tab.len(), keys.len() * stride, "plain ALT table size mismatch");
    if landmarks == 0 {
        return Vec::new();
    }
    let mut first = 0;
    let runs: Vec<(usize, usize)> = keys
        .chunk_by(|a, b| a >> 4 == b >> 4)
        .map(|run| {
            first += run.len();
            (first - run.len(), run.len())
        })
        .collect();
    let rows = |&(first, len): &(usize, usize)| &tab[first * stride..(first + len) * stride];
    let blocks: Vec<Block> = runs.par_iter().map(|r| plan_block(rows(r), landmarks)).collect();

    let sizes = runs.iter().zip(&blocks).map(|(&(_, len), b)| {
        let (main, second) = row_parts(b.class, landmarks);
        (2 * stride + len * (main + second)).next_multiple_of(UNIT)
    });
    let sizes: Vec<usize> = sizes.collect();
    let dir = directory_bytes(keys.len(), landmarks);
    let mut out = vec![0u8; dir + sizes.iter().sum::<usize>() + UNIT];
    let (directory, mut rest) = out.split_at_mut(dir);
    assert!(rest.len() / UNIT < 1 << 25, "ALT table too large for its directory");
    let mut unit = 0u32;
    let mut entries = directory.chunks_exact_mut(4);
    let mut records = Vec::with_capacity(runs.len());
    for ((run, b), &size) in runs.iter().zip(&blocks).zip(&sizes) {
        for i in 0..run.1 as u32 {
            entries.next().unwrap().copy_from_slice(&(unit << 7 | (b.class as u32) << 4 | i).to_le_bytes());
        }
        unit += (size / UNIT) as u32;
        let (record, tail) = rest.split_at_mut(size);
        records.push((record, rows(run), b));
        rest = tail;
    }
    records.into_par_iter().for_each(|(out, rows, b)| write_record(out, rows, b, landmarks));
    out
}

/// Borrowed block table.
#[derive(Clone, Copy)]
pub struct BlockAlt<'a> {
    directory: &'a [u8],
    records: &'a [u8],
    landmarks: usize,
    /// Row bytes by class.
    row_bytes: [u16; 8],
}

impl<'a> BlockAlt<'a> {
    pub fn from_section(section: &'a [u8], nodes: usize, landmarks: usize) -> Self {
        let (directory, records) = section.split_at(directory_bytes(nodes, landmarks));
        let mut row_bytes = [0; 8];
        for class in 0..=RAW {
            let (main, second) = row_parts(class, landmarks);
            row_bytes[class as usize] = (main + second) as u16;
        }
        BlockAlt { directory, records, landmarks, row_bytes }
    }

    #[inline(always)]
    pub fn landmarks(&self) -> usize {
        self.landmarks
    }

    /// (class, record position, row position, row bytes) of node `u`.
    #[inline(always)]
    fn locate(&self, u: usize) -> (u8, usize, usize, usize) {
        let e = &self.directory[4 * u..4 * u + 4];
        let e = u32::from_le_bytes([e[0], e[1], e[2], e[3]]);
        let class = (e >> 4 & 7) as u8;
        let record = (e >> 7) as usize * UNIT;
        let bytes = self.row_bytes[class as usize] as usize;
        (class, record, record + 4 * self.landmarks + (e & 15) as usize * bytes, bytes)
    }

    /// Whether every node's row lies inside the section, [`READ_PAST`] included.
    pub fn is_valid(&self, nodes: usize) -> bool {
        self.landmarks == 0
            || (0..nodes).all(|u| {
                let (class, _, row, bytes) = self.locate(u);
                class <= RAW && row + bytes + READ_PAST <= self.records.len()
            })
    }

    /// Node `u`'s row class, base lanes (`4 * landmarks` bytes) and row, the latter with
    /// [`READ_PAST`] more bytes.
    #[inline(always)]
    pub fn parts(&self, u: usize) -> (u8, &'a [u8], &'a [u8]) {
        let (class, record, row, bytes) = self.locate(u);
        (class, &self.records[record..record + 4 * self.landmarks], &self.records[row..row + bytes + READ_PAST])
    }

    /// Where node `u`'s row is, for prefetching.
    #[inline(always)]
    pub fn row_span(&self, u: usize) -> (*const u8, usize) {
        let (_, _, row, bytes) = self.locate(u);
        (self.records.as_ptr().wrapping_add(row), bytes)
    }

    /// Node `u`'s plain row.
    pub fn decode_row(&self, u: usize, out: &mut [u16]) {
        let (class, base, row) = self.parts(u);
        let lane = |b: &[u8], i: usize| u16::from_le_bytes([b[2 * i], b[2 * i + 1]]);
        if class == RAW {
            for (i, o) in out.iter_mut().enumerate() {
                *o = lane(row, i);
            }
            return;
        }
        let (main_bits, second_bits) = widths(class);
        let (main, second) = row.split_at(row_parts(class, self.landmarks).0);
        let field = |b: &[u8], l: usize, bits: usize| b[l * bits / 8] as u16 >> (l * bits % 8) & ((1 << bits) - 1);
        for l in 0..self.landmarks {
            let (m, s) = (field(main, l, main_bits), field(second, l, second_bits));
            let (fw, bw) = (lane(base, 2 * l), lane(base, 2 * l + 1));
            out[2 * l] = if fw == ALT_UNREACHABLE { fw } else { fw + s + if is_paired(class) { m } else { 0 } };
            out[2 * l + 1] = if bw == ALT_UNREACHABLE { bw } else { bw + m };
        }
    }
}

/// How to unpack 16 fields of a class from 16 bytes: field `i` is
/// `bytes[byte[i]] >> shift[i] & mask`.
#[repr(align(64))]
struct Fields {
    shift: [u32; 16],
    byte: [u8; 16],
    mask: u32,
}

const fn fields(bits: usize) -> Fields {
    let mut f = Fields { shift: [0; 16], byte: [0; 16], mask: (1 << bits) - 1 };
    let mut i = 0;
    while i < 16 {
        f.shift[i] = (i * bits % 8) as u32;
        f.byte[i] = (i * bits / 8) as u8;
        i += 1;
    }
    f
}

/// (main, second) by class; [`RAW`] rows are not packed.
static FIELDS: [(Fields, Fields); 4] =
    [(fields(4), fields(1)), (fields(4), fields(4)), (fields(8), fields(1)), (fields(8), fields(8))];

/// The SIMD decoder loads 16 bytes at a time and may read this far past a row.
pub const READ_PAST: usize = 16;

/// A row prepared for [`Decoder::lanes`]. One code path serves every packed class: which
/// one a node has is unpredictable, and a mispredicted jump costs more than the decoding.
#[cfg(target_arch = "x86_64")]
pub struct Decoder {
    base: *const u8,
    main: *const u8,
    second: *const u8,
    class: usize,
    steps: (usize, usize),
    paired: i32,
}

#[cfg(target_arch = "x86_64")]
impl Decoder {
    /// From what [`BlockAlt::parts`] returned.
    #[inline(always)]
    pub fn new((class, base, row): (u8, &[u8], &[u8]), landmarks: usize) -> Self {
        // Bytes per 16 landmarks.
        const STEPS: [(u8, u8); 8] = [(8, 2), (8, 8), (16, 2), (16, 16), (0, 0), (0, 0), (0, 0), (0, 0)];
        let steps = STEPS[(class & 7) as usize];
        let steps = (steps.0 as usize, steps.1 as usize);
        Decoder {
            base: base.as_ptr(),
            main: row.as_ptr(),
            second: row.as_ptr().wrapping_add(landmarks / 16 * steps.0),
            class: class as usize,
            steps,
            // PAIR4 and PAIR8 are the even classes.
            paired: (class & 1) as i32 - 1,
        }
    }

    /// Lanes `32 * k..32 * (k + 1)`, equal to [`BlockAlt::decode_row`]'s.
    ///
    /// # Safety
    /// The caller has avx512f, avx512bw, avx2 and sse4.1 enabled (this is always inlined
    /// into it), the slices given to `new` are alive, and the landmark count is a multiple
    /// of 16 above `16 * k`.
    #[inline(always)]
    pub unsafe fn lanes(&self, k: usize) -> core::arch::x86_64::__m512i {
        use core::arch::x86_64::*;
        if self.class >= RAW as usize {
            return _mm512_loadu_si512(self.main.add(64 * k) as *const _);
        }
        #[inline(always)]
        unsafe fn unpack(at: *const u8, f: &Fields) -> __m512i {
            let bytes = _mm_shuffle_epi8(_mm_loadu_si128(at as *const __m128i), _mm_loadu_si128(f.byte.as_ptr() as *const __m128i));
            let v = _mm512_srlv_epi32(_mm512_cvtepu8_epi32(bytes), _mm512_load_si512(f.shift.as_ptr() as *const _));
            _mm512_and_si512(v, _mm512_set1_epi32(f.mask as i32))
        }
        let (f_main, f_second) = FIELDS.get_unchecked(self.class);
        let main = unpack(self.main.add(self.steps.0 * k), f_main);
        let second = unpack(self.second.add(self.steps.1 * k), f_second);
        // fw in the low half of each pair of lanes, bw in the high half.
        let fw = _mm512_add_epi32(second, _mm512_and_si512(main, _mm512_set1_epi32(self.paired)));
        let off = _mm512_or_si512(fw, _mm512_slli_epi32(main, 16));
        let base = _mm512_loadu_si512(self.base.add(64 * k) as *const _);
        let none = _mm512_set1_epi16(-1);
        _mm512_mask_mov_epi16(_mm512_add_epi16(base, off), _mm512_cmpeq_epi16_mask(base, none), none)
    }

    /// Write [`Decoder::lanes`] to `out`.
    ///
    /// # Safety
    /// As [`Decoder::lanes`]; `out` is valid for 32 lanes.
    #[target_feature(enable = "avx512f,avx512bw,avx2,sse4.1")]
    pub unsafe fn store(&self, k: usize, out: *mut u16) {
        core::arch::x86_64::_mm512_storeu_si512(out as *mut _, self.lanes(k));
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::snapshot::{ALT_SATURATED, ALT_UNREACHABLE};

    /// Keys and a table whose blocks cover every class, sentinels included.
    pub(crate) fn mixed_table(blocks: usize, landmarks: usize) -> (Vec<u32>, Vec<u16>) {
        let mut rng = 0x9E37_79B9u32;
        let mut next = move |n: u32| {
            rng ^= rng << 13;
            rng ^= rng >> 17;
            rng ^= rng << 5;
            rng % n
        };
        let (mut keys, mut tab) = (Vec::new(), Vec::new());
        for b in 0..blocks {
            let bases: Vec<(u16, u16)> = (0..landmarks)
                .map(|_| {
                    let v = |r: u32| match r % 9 { 0 => ALT_UNREACHABLE, 1 => 0, r => (r * 7000) as u16 + (r % 13) as u16 };
                    (v(next(1000)), v(next(1000)))
                })
                .collect();
            for tile in 0..16 {
                if tile != b % 16 && next(4) == 0 {
                    continue;
                }
                keys.push((b * 3 * 16 + tile) as u32);
                for &(f, w) in &bases {
                    let (m, s) = match b % 6 {
                        0 => (next(16), next(2)),
                        1 => (next(16), next(16)),
                        2 => (next(256), next(2)),
                        3 => (next(256), next(256)),
                        4 => (next(3), 0),
                        _ => (next(4000), next(4000)),
                    };
                    let paired = matches!(b % 6, 0 | 2 | 4);
                    let lost = b % 6 == 4 && next(5) == 0;
                    let put = |base: u16, off: u32| if base == ALT_UNREACHABLE || lost { ALT_UNREACHABLE } else { base + off as u16 };
                    tab.push(put(f, s + if paired { m } else { 0 }));
                    tab.push(if b % 12 == 5 && next(9) == 0 { ALT_SATURATED } else { put(w, m) });
                }
            }
        }
        (keys, tab)
    }

    #[test]
    fn every_class_round_trips() {
        for landmarks in [1usize, 5, 16, 48, 64] {
            let (keys, tab) = mixed_table(300, landmarks);
            let stride = 2 * landmarks;
            let section = pack_blocks(&tab, &keys, landmarks);
            let t = BlockAlt::from_section(&section, keys.len(), landmarks);
            assert!(t.is_valid(keys.len()));
            assert!(!BlockAlt::from_section(&section[..section.len() - 2 * UNIT], keys.len(), landmarks).is_valid(keys.len()));
            let mut seen = [0usize; 5];
            let mut row = vec![0u16; stride];
            for u in 0..keys.len() {
                t.decode_row(u, &mut row);
                assert_eq!(row, tab[u * stride..(u + 1) * stride], "node {u}");
                seen[t.parts(u).0 as usize] += 1;
            }
            assert!(seen.iter().all(|&n| n > 0), "{landmarks} landmarks: {seen:?}");
        }
        assert!(pack_blocks(&[], &[1, 2, 3], 0).is_empty());
    }
}
