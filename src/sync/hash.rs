//! A fast, non-cryptographic hasher for the in-memory path indexes.
//!
//! The default `HashMap` hasher (SipHash) is chosen to resist collision
//! attacks, which is the right trade for a network service and the wrong one
//! here: the keys are paths this process just read from the disk, and every
//! indexed file pays for that resistance. On a 100k-file scan the hash is a
//! measurable share of the per-entry cost, second only to `stat`.
//!
//! This is the FxHash variant rustc uses for its own tables: a rotate and a
//! multiply per 8-byte word. No dependency, and no security claim — only the
//! indexes that never see a hostile key use it.

use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};

const SEED: u64 = 0x51_7c_c1_b7_27_22_0a_95;

/// The hasher behind [`FastMap`].
#[derive(Default, Clone, Copy)]
pub struct FastHasher {
    hash: u64,
}

impl FastHasher {
    #[inline]
    fn add(&mut self, word: u64) {
        self.hash = (self.hash.rotate_left(5) ^ word).wrapping_mul(SEED);
    }
}

impl Hasher for FastHasher {
    #[inline]
    fn write(&mut self, mut bytes: &[u8]) {
        while bytes.len() >= 8 {
            let mut word = [0u8; 8];
            word.copy_from_slice(&bytes[..8]);
            self.add(u64::from_ne_bytes(word));
            bytes = &bytes[8..];
        }
        if bytes.len() >= 4 {
            let mut word = [0u8; 4];
            word.copy_from_slice(&bytes[..4]);
            self.add(u64::from(u32::from_ne_bytes(word)));
            bytes = &bytes[4..];
        }
        if bytes.len() >= 2 {
            let mut word = [0u8; 2];
            word.copy_from_slice(&bytes[..2]);
            self.add(u64::from(u16::from_ne_bytes(word)));
            bytes = &bytes[2..];
        }
        if let Some(&byte) = bytes.first() {
            self.add(u64::from(byte));
        }
    }

    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u16(&mut self, i: u16) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u32(&mut self, i: u32) {
        self.add(u64::from(i));
    }

    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i);
    }

    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64);
    }

    #[inline]
    fn finish(&self) -> u64 {
        self.hash
    }
}

/// A `HashMap` using [`FastHasher`], for keys this process produced itself.
pub type FastMap<K, V> = HashMap<K, V, BuildHasherDefault<FastHasher>>;

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn hash(bytes: &[u8]) -> u64 {
        let mut hasher = FastHasher::default();
        hasher.write(bytes);
        hasher.finish()
    }

    #[test]
    fn write_handles_every_tail_length() {
        // `write` splits on 8/4/2/1-byte tails, so sweep each boundary: the
        // point is that no length panics and the tail is never dropped.
        let mut seen = std::collections::HashSet::new();
        for len in 0..64 {
            let bytes = vec![0xABu8; len];
            seen.insert(hash(&bytes));
        }
        assert_eq!(seen.len(), 64);
    }

    #[test]
    fn realistic_paths_do_not_collide() {
        let mut seen = std::collections::HashSet::new();
        for i in 0..10_000 {
            let path = format!("documents/dir{}/file{i}.txt", i % 50);
            assert!(seen.insert(hash(path.as_bytes())), "{path} collided");
        }
    }

    #[test]
    fn a_byte_tail_is_not_dropped() {
        // A hasher that ignored the last 1-3 bytes would make `a.txt` and
        // `a.txT` land in the same bucket.
        assert_ne!(hash(b"a.txt"), hash(b"a.txT"));
        assert_ne!(hash(b"file"), hash(b"filex"));
    }

    #[test]
    fn the_map_round_trips_paths() {
        let mut map: FastMap<&Path, u32> = FastMap::default();
        map.insert(Path::new("docs/a.txt"), 1);
        map.insert(Path::new("docs/b.txt"), 2);
        assert_eq!(map.get(Path::new("docs/a.txt")), Some(&1));
        assert_eq!(map.get(Path::new("docs/c.txt")), None);
        assert_eq!(map.len(), 2);
    }
}
