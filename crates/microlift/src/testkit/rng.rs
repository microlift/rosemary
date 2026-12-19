#[derive(Clone)]
pub struct Rng(pub u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Rng(seed)
    }

    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Uniform value in `0..n`. Panics if `n == 0`.
    pub fn below(&mut self, n: usize) -> usize {
        let n = n as u64;
        // Keep a whole number of equally sized groups before taking the remainder.
        let skip = n.wrapping_neg() % n;
        loop {
            let value = self.next_u64();
            if value >= skip {
                return (value % n) as usize;
            }
        }
    }

    pub fn chance(&mut self) -> bool {
        self.next_u64() & 1 == 1
    }
}

#[cfg(all(test, target_pointer_width = "64"))]
#[test]
fn below_rejects_the_incomplete_group_for_a_wide_bound() {
    let bound = (1usize << 63) + 1;
    let mut words = Rng::new(3);
    let first = words.next_u64();
    assert!(first < (1u64 << 63) - 1);
    let accepted = std::iter::from_fn(|| Some(words.next_u64()))
        .find(|word| *word >= (1u64 << 63) - 1)
        .unwrap();
    assert_eq!(Rng::new(3).below(bound), accepted as usize % bound);
}
