//! Hashers and sharding for symbol names and linker caches.

use std::collections::{HashMap, HashSet};

use xxhash_rust::xxh3;

#[derive(Default)]
pub(crate) struct FastHasher(u64);
impl std::hash::Hasher for FastHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        const K: u64 = 0x517c_c1b7_2722_0a95;
        let mut h = self.0;
        while bytes.len() >= 8 {
            let word = u64::from_le_bytes(bytes[..8].try_into().unwrap());
            h = (h.rotate_left(5) ^ word).wrapping_mul(K);
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let word = u32::from_le_bytes(bytes[..4].try_into().unwrap()) as u64;
            h = (h.rotate_left(5) ^ word).wrapping_mul(K);
            bytes = &bytes[4..];
        }
        for &b in bytes {
            h = (h.rotate_left(5) ^ u64::from(b)).wrapping_mul(K);
        }
        self.0 = h;
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.write_u64(i as u64);
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.0 = (self.0.rotate_left(5) ^ i).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.write_u64(u64::from(i));
    }
}
type FastBuildHasher = std::hash::BuildHasherDefault<FastHasher>;
pub(crate) type FastMap<K, V> = HashMap<K, V, FastBuildHasher>;
pub(crate) type FastSet<K> = HashSet<K, FastBuildHasher>;

pub(crate) const SHARDS: usize = 64;

#[inline]
pub(crate) fn fast_hash_bytes(bytes: &[u8]) -> u64 {
    xxh3::xxh3_64(bytes)
}

#[inline]
pub(crate) fn shard_of(hash: u64) -> usize {
    ((hash >> 58) as usize) & (SHARDS - 1)
}

/// Identity hasher for pre-hashed keys where the first `write_u64` carries a
/// high-entropy hash (e.g. from `fast_hash_bytes`).
#[derive(Default)]
pub(crate) struct IdentityHasher(u64);
impl std::hash::Hasher for IdentityHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        if bytes.len() >= 8 {
            self.0 = u64::from_ne_bytes(bytes[..8].try_into().unwrap());
        }
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        // Rotate past the 6 shard-selection bits (`i >> 58`) so hashbrown's
        // top-7-bit H2 SIMD tag retains full entropy inside every shard.
        self.0 = i.rotate_left(6);
    }
}
pub(crate) type IdentityBuildHasher = std::hash::BuildHasherDefault<IdentityHasher>;
pub(crate) type IdentityMap<K, V> = HashMap<K, V, IdentityBuildHasher>;

#[derive(Clone, Copy, Debug)]
pub(crate) struct PreHashed<'a>(pub(crate) u64, pub(crate) &'a [u8]);
impl<'a> PreHashed<'a> {
    #[inline]
    pub(crate) fn new(name: &'a [u8]) -> Self {
        Self(fast_hash_bytes(name), name)
    }
}
impl PartialEq for PreHashed<'_> {
    #[inline]
    fn eq(&self, other: &Self) -> bool {
        self.0 == other.0 && self.1 == other.1
    }
}
impl Eq for PreHashed<'_> {}
impl std::hash::Hash for PreHashed<'_> {
    #[inline]
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        state.write_u64(self.0);
    }
}
