//! Coordinate key -> node id through the 8x8 tile blocks that hold nodes.

/// Node ids follow key order, so the nodes of a block (keys equal but for the low 6 bits)
/// are consecutive: the first id and one bit per tile give any of them. Hashed by block:
/// 16 bytes per slot, at most half full, about 1 MB for the whole map, so lookups mostly
/// stay in the L2 cache.
#[derive(Default)]
pub struct TileIndex {
    /// Open addressing; `tiles == 0` = free.
    slots: Vec<Block>,
    shift: u32,
}

#[derive(Clone, Copy, Default)]
struct Block {
    tiles: u64,
    key: u32,
    first: u32,
}

impl TileIndex {
    /// `keys` must be strictly ascending.
    pub fn build(keys: &[u32]) -> Self {
        let same_block = |a: &u32, b: &u32| a >> 6 == b >> 6;
        let bits = (2 * keys.chunk_by(same_block).count()).max(2).next_power_of_two().trailing_zeros();
        let mut index = TileIndex { slots: vec![Block::default(); 1 << bits], shift: 32 - bits };
        let mut first = 0u32;
        for run in keys.chunk_by(same_block) {
            let key = run[0] >> 6;
            let mut i = index.home(key);
            while index.slots[i].tiles != 0 {
                i = (i + 1) & (index.slots.len() - 1);
            }
            index.slots[i] = Block { tiles: run.iter().fold(0, |m, k| m | 1 << (k & 63)), key, first };
            first += run.len() as u32;
        }
        index
    }

    #[inline]
    fn home(&self, block: u32) -> usize {
        (block.wrapping_mul(0x9E37_79B1) >> self.shift) as usize
    }

    #[inline]
    pub fn find(&self, key: u32) -> Option<usize> {
        let (block, bit) = (key >> 6, 1u64 << (key & 63));
        let mut i = self.home(block);
        loop {
            let b = self.slots.get(i)?;
            if b.tiles == 0 {
                return None;
            }
            if b.key == block {
                return (b.tiles & bit != 0).then(|| (b.first + (b.tiles & (bit - 1)).count_ones()) as usize);
            }
            i = (i + 1) & (self.slots.len() - 1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TileIndex;

    #[test]
    fn finds_exactly_the_keys_it_was_built_from() {
        let mut rng = 0x2545_F491_4F6C_DD1Du64;
        let mut next = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for count in [0usize, 1, 2, 50, 5000] {
            for spread in [200u64, 100_000, 1 << 32] {
                let mut keys: Vec<u32> = (0..count).map(|_| (next() % spread) as u32).chain((count > 0).then_some(u32::MAX)).collect();
                keys.sort_unstable();
                keys.dedup();
                let index = TileIndex::build(&keys);
                let probes = (0..2000).map(|_| (next() % spread) as u32).chain(keys.iter().copied());
                for k in probes.flat_map(|k| [k.wrapping_sub(1), k, k.wrapping_add(1)]) {
                    assert_eq!(index.find(k), keys.binary_search(&k).ok(), "{k}");
                }
            }
        }
        assert_eq!(TileIndex::default().find(7), None);
    }
}
