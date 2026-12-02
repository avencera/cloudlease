//! A small seeded generator, so a run depends on its seed alone and on no crate's algorithm

/// SplitMix64: fast, with good enough spread for choosing faults and delays
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) const fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(crate) const fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        value ^ (value >> 31)
    }

    /// Returns a value from `low` through `high`
    pub(crate) const fn range(&mut self, low: u64, high: u64) -> u64 {
        if high <= low {
            return low;
        }
        // the modulo bias is far below anything a fault schedule could notice
        low + self.next_u64() % (high - low + 1)
    }

    /// Returns true with a chance of `per_mille` in a thousand
    pub(crate) const fn chance(&mut self, per_mille: u64) -> bool {
        self.range(1, 1_000) <= per_mille
    }

    /// Returns an index below `len`, or `None` when it is zero
    pub(crate) const fn index(&mut self, len: usize) -> Option<usize> {
        if len == 0 {
            return None;
        }
        // the result is below `len`, so it fits a usize
        Some((self.next_u64() % len as u64) as usize)
    }
}
