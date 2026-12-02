//! A small seeded generator, so a fleet and its event schedule are a pure
//! function of the seed.

/// SplitMix64: tiny, fast and good enough to draw a fleet from.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64) -> Self {
        Self(seed ^ 0x9e37_79b9_7f4a_7c15)
    }
    pub fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }
    /// Uniform in `0..n`; `n` must be positive.
    pub fn below(&mut self, n: usize) -> usize {
        (self.next_u64() % n as u64) as usize
    }
    /// Uniform in `[0, 1)`.
    pub fn unit(&mut self) -> f64 {
        (self.next_u64() >> 11) as f64 / (1u64 << 53) as f64
    }
    /// True with probability `p`.
    pub fn chance(&mut self, p: f64) -> bool {
        self.unit() < p
    }
    /// Uniform in `low..=high`.
    pub fn between(&mut self, low: usize, high: usize) -> usize {
        low + self.below(high - low + 1)
    }
    /// A Poisson-distributed count with mean `mean` (Knuth's method, over
    /// parts of the mean when it is large).
    pub fn poisson(&mut self, mean: f64) -> usize {
        // Knuth's product underflows past a mean of about 700; a sum of
        // Poisson draws is a Poisson draw of the summed means.
        if mean > 50.0 {
            let parts = (mean / 50.0).ceil();
            return (0..parts as usize)
                .map(|_| self.poisson(mean / parts))
                .sum();
        }
        let limit = (-mean).exp();
        let mut product = self.unit();
        let mut count = 0;
        while product > limit {
            count += 1;
            product *= self.unit();
        }
        count
    }
}

/// A Zipf-like distribution over `0..n`: rank `i` has weight
/// `1 / (i + 1)^s`, so a few packages are everywhere and most are rare.
pub struct Zipf {
    cumulative: Vec<f64>,
}

impl Zipf {
    pub fn new(n: usize, s: f64) -> Self {
        let mut total = 0.0;
        let cumulative = (0..n)
            .map(|rank| {
                total += 1.0 / ((rank + 1) as f64).powf(s);
                total
            })
            .collect();
        Self { cumulative }
    }
    pub fn len(&self) -> usize {
        self.cumulative.len()
    }
    pub fn sample(&self, rng: &mut Rng) -> usize {
        let total = *self.cumulative.last().expect("a nonempty distribution");
        let target = rng.unit() * total;
        self.cumulative
            .partition_point(|weight| *weight <= target)
            .min(self.cumulative.len() - 1)
    }
    /// Up to `k` distinct ranks, drawn by weight.
    pub fn distinct(&self, rng: &mut Rng, k: usize) -> Vec<usize> {
        let k = k.min(self.len());
        let mut chosen = std::collections::BTreeSet::new();
        let mut attempts = 0;
        while chosen.len() < k && attempts < k * 50 {
            chosen.insert(self.sample(rng));
            attempts += 1;
        }
        // The tail of a steep distribution is slow to reach by weight;
        // fill from the top ranks not yet chosen.
        let mut rank = 0;
        while chosen.len() < k {
            chosen.insert(rank);
            rank += 1;
        }
        chosen.into_iter().collect()
    }
}
