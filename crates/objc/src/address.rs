//! Hashing for maps keyed by an address, shared with the crates above this one.

use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicU64, Ordering};

/// Addresses are already unique; they only need their aligned low bits spread.
#[derive(Default, Clone, Copy)]
pub struct AddressHasher(u64);

impl Hasher for AddressHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = [0u8; 8];
            word[..chunk.len()].copy_from_slice(chunk);
            self.0 = mix(u64::from_le_bytes(word) ^ self.0);
        }
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = mix(n);
    }

    fn write_usize(&mut self, n: usize) {
        self.write_u64(n as u64);
    }
}

pub fn mix(n: u64) -> u64 {
    let product = u128::from(n) * 0x9E37_79B9_7F4A_7C15;
    (product as u64) ^ ((product >> 64) as u64)
}

pub type AddressMap<V> = HashMap<usize, V, BuildHasherDefault<AddressHasher>>;
pub type AddressSet = HashSet<usize, BuildHasherDefault<AddressHasher>>;

const FILTER_WORDS: usize = 1 << 12;

/// Rules out, without a lock, almost every address a locked map lacks.
/// Removal leaves bits set, so a "maybe" still has to ask the map.
pub struct AddressFilter([AtomicU64; FILTER_WORDS]);

impl AddressFilter {
    pub const fn new() -> Self {
        Self([const { AtomicU64::new(0) }; FILTER_WORDS])
    }

    fn slot(address: usize) -> (usize, u64) {
        let hash = mix(address as u64);
        let word = ((hash >> 12) as usize) & (FILTER_WORDS - 1);
        let mask = (1u64 << (hash & 63)) | (1u64 << ((hash >> 6) & 63));
        (word, mask)
    }

    /// Before the map insert, so a reader that finds the entry finds the bits.
    pub fn insert(&self, address: usize) {
        let (word, mask) = Self::slot(address);
        self.0[word].fetch_or(mask, Ordering::Release);
    }

    pub fn may_contain(&self, address: usize) -> bool {
        let (word, mask) = Self::slot(address);
        self.0[word].load(Ordering::Acquire) & mask == mask
    }
}

impl Default for AddressFilter {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn a_filter_keeps_what_was_inserted_and_refuses_most_else() {
        let filter = AddressFilter::new();
        let inserted: Vec<usize> = (0..4096).map(|i| 0x1_0000_0000 + i * 48).collect();
        for &address in &inserted {
            filter.insert(address);
        }
        assert!(inserted.iter().all(|&address| filter.may_contain(address)));
        let others = (0..100_000)
            .map(|i| 0x7f00_0000_0000 + i * 16)
            .filter(|&address| filter.may_contain(address))
            .count();
        assert!(others < 1_000, "{others} of 100000 other addresses passed");
    }

    #[test]
    fn aligned_addresses_spread() {
        let buckets: HashSet<u64> = (0..64u64)
            .map(|i| mix(0x7f00_0000_1000 + i * 16) & 63)
            .collect();
        assert!(buckets.len() > 32, "{} of 64 buckets used", buckets.len());
    }
}
