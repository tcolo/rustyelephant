//! Hash maps for keys that no client chooses: numbers of trees, transactions
//! and columns, and the names in the built-in catalogs. The standard hash is
//! made to withstand chosen keys, and takes several times as long.

use std::hash::{BuildHasherDefault, Hasher};

pub type HashMap<K, V> = std::collections::HashMap<K, V, BuildHasherDefault<Fast>>;

#[derive(Default, Clone, Copy)]
pub struct Fast(u64);

impl Fast {
    fn add(&mut self, x: u64) {
        self.0 = (self.0.wrapping_add(x)).wrapping_mul(0xf135_7aea_2e62_a9c5);
    }
}

impl Hasher for Fast {
    fn write(&mut self, bytes: &[u8]) {
        for c in bytes.chunks(8) {
            let mut b = [0; 8];
            b[..c.len()].copy_from_slice(c);
            self.0 = self.0.rotate_left(23);
            self.add(u64::from_le_bytes(b));
        }
        self.add(bytes.len() as u64);
    }
    fn write_u8(&mut self, x: u8) {
        self.add(x.into());
    }
    fn write_u32(&mut self, x: u32) {
        self.add(x.into());
    }
    fn write_i32(&mut self, x: i32) {
        self.add(x as u64);
    }
    fn write_u64(&mut self, x: u64) {
        self.add(x);
    }
    fn write_usize(&mut self, x: usize) {
        self.add(x as u64);
    }
    /// (the product has its best bits at the top; the table takes some from
    /// either end)
    fn finish(&self) -> u64 {
        self.0.rotate_left(26)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::hash::{BuildHasher, Hash};

    /// Few collisions in the bits that a table uses, for the keys there are
    #[test]
    fn spreads() {
        fn worst<K: Hash>(keys: impl Iterator<Item = K>) -> usize {
            let b = BuildHasherDefault::<Fast>::default();
            let (mut low, mut high) = (vec![0usize; 1024], vec![0usize; 128]);
            for k in keys {
                let h = b.hash_one(k);
                low[h as usize % 1024] += 1;
                high[(h >> 57) as usize] += 1;
            }
            (*low.iter().max().unwrap()).max(high.iter().max().unwrap() / 8)
        }
        // (4 on average)
        assert!(worst(0..4096u32) < 20);
        assert!(worst((0..4096u64).map(|i| i << 20)) < 20);
        assert!(worst((0..4096usize).map(|i| (i % 64, i / 64, 7usize))) < 20);
        assert!(worst((0..4096u32).map(|i| format!("function_{i}"))) < 20);
    }
}
