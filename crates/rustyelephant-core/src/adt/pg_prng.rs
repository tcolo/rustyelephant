//! Port of src/common/pg_prng.c (PostgreSQL 19.0): the xoroshiro128**
//! generator behind random() and setseed(), and its seeding with
//! splitmix64, so that a given seed yields PostgreSQL's sequence.
//!
//! Portions Copyright (c) 2021-2026, PostgreSQL Global Development Group

#[derive(Debug, Clone, Copy, Default)]
pub struct PgPrngState {
    s0: u64,
    s1: u64,
}

fn xoroshiro128ss(state: &mut PgPrngState) -> u64 {
    let s0 = state.s0;
    let sx = state.s1 ^ s0;
    let val = s0.wrapping_mul(5).rotate_left(7).wrapping_mul(9);
    // update the internal state
    state.s0 = s0.rotate_left(24) ^ sx ^ (sx << 16);
    state.s1 = sx.rotate_left(37);
    val
}

/// splitmix64: used only to seed the state
fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E3779B97f4A7C15);
    let mut val = *state;
    val = (val ^ (val >> 30)).wrapping_mul(0xBF58476D1CE4E5B9);
    val = (val ^ (val >> 27)).wrapping_mul(0x94D049BB133111EB);
    val ^ (val >> 31)
}

impl PgPrngState {
    /// pg_prng_seed()
    pub fn seed(seed: u64) -> PgPrngState {
        let mut seed = seed;
        let mut s = PgPrngState { s0: splitmix64(&mut seed), s1: splitmix64(&mut seed) };
        s.seed_check();
        s
    }

    /// pg_prng_fseed(): seed from a double in [-1, 1]
    pub fn fseed(fseed: f64) -> PgPrngState {
        // assume there's about 52 mantissa bits; the sign contributes too
        let seed = (((1u64 << 52) - 1) as f64 * fseed) as i64;
        PgPrngState::seed(seed as u64)
    }

    /// pg_prng_seed_check(): the state must not be all zeroes
    fn seed_check(&mut self) {
        if self.s0 == 0 && self.s1 == 0 {
            self.s0 = 0x5851F42D4C957F2D;
            self.s1 = 0x14057B7EF767814F;
        }
    }

    /// pg_prng_uint64_range()
    pub fn uint64_range(&mut self, rmin: u64, rmax: u64) -> u64 {
        let val = if rmax > rmin {
            // use bitmask rejection method to generate an offset in 0..range
            let range = rmax - rmin;
            let rshift = 63 - (63 - range.leading_zeros());
            loop {
                let v = xoroshiro128ss(self) >> rshift;
                if v <= range {
                    break v;
                }
            }
        } else {
            0
        };
        rmin + val
    }

    /// pg_prng_int64_range()
    pub fn int64_range(&mut self, rmin: i64, rmax: i64) -> i64 {
        if rmax > rmin {
            let uval = (rmin as u64).wrapping_add(self.uint64_range(0, (rmax as u64).wrapping_sub(rmin as u64)));
            // safely convert back to int64, avoiding implementation-defined
            // behavior
            uval as i64
        } else {
            rmin
        }
    }

    /// pg_prng_double(): uniform in [0.0, 1.0) with 52 random bits
    pub fn double(&mut self) -> f64 {
        let v = xoroshiro128ss(self);
        (v >> (64 - 52)) as f64 * 2f64.powi(-52)
    }

    /// pg_prng_double_normal(): standard normal, by the Box-Muller transform
    pub fn double_normal(&mut self) -> f64 {
        // 1 - (0.0 <= x < 1.0) is 0.0 < x <= 1.0, avoiding log(0)
        let u1 = 1.0 - self.double();
        let u2 = 1.0 - self.double();
        (-2.0 * u1.ln()).sqrt() * (2.0 * std::f64::consts::PI * u2).sin()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sequence_matches_postgres() {
        // setseed(0.5); random(); random(); random(1, 100); random_normal()
        // on PostgreSQL 19.0
        let mut s = PgPrngState::fseed(0.5);
        assert_eq!(crate::adt::float::float8out(s.double()), "0.9851677175347999");
        assert_eq!(crate::adt::float::float8out(s.double()), "0.825301858027981");
        assert_eq!(s.int64_range(1, 100), 17);
        assert_eq!(crate::adt::float::float8out(s.double_normal()), "0.47821385732824595");
    }
}
