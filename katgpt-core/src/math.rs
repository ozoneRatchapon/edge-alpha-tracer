//! Pure-Rust numerical primitives for the HeptaLayer micro-evaluator.
//!
//! Everything here is deterministic and free of platform time / RNG sources so
//! that inference is bit-for-bit reproducible across native tests and the
//! `wasm32-unknown-unknown` edge target. The only "randomness" used by the
//! network is a seeded [`SplitMix64`], which seeds weight initialisation.
//!
//! Activation maths (`exp`, `ln`) resolve to compiler-provided soft-float
//! intrinsics on `wasm32`, so no `libm` / system dependency is required.

use core::ops::Range;

/// Seedable, deterministic 64-bit PRNG (SplitMix64).
///
/// Chosen specifically because it is branch-light, allocation-free and has a
/// fully specified bit sequence — so a `HeptaLayerComposition` initialised with
/// a given seed produces identical weights on every target.
#[derive(Debug, Clone, Copy)]
pub struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    /// Create a new generator. A zero seed is legal and yields a well-defined
    /// (non-degenerate) stream because of the mixing constant below.
    #[inline]
    #[must_use]
    pub const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    /// Advance the generator and return the next pseudo-random `u64`.
    #[inline]
    pub fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// Next uniform float in `[0, 1)`.
    #[inline]
    pub fn next_f64(&mut self) -> f64 {
        // Use the top 53 bits for a full-precision mantissa.
        let bits = self.next_u64() >> 11;
        // 2^-53 == 1.0 / (1u64 << 53).
        (bits as f64) * (1.0 / ((1u64 << 53) as f64))
    }

    /// Standard-normal sample via Box–Muller, consuming two uniforms.
    ///
    /// Used for small-variance Gaussian weight init (`mean=0`, `std=scale`),
    /// which empirically keeps the 7-layer sigmoid stack out of saturation at
    /// start-of-life so gradients (see [`crate::heptalayer::MarketBrain::adapt`])
    /// stay informative on the first ticks.
    pub fn next_normal(&mut self, mean: f64, std: f64) -> f64 {
        // Guard against the (astronomically rare) `u == 0.0` that would make
        // `ln` diverge; SplitMix64 never emits an exact 0.0 from `next_f64`
        // because the hidden exponent bit is always set, but we defend anyway.
        let u = self.next_f64().max(f64::MIN_POSITIVE);
        let v = self.next_f64() * core::f64::consts::TAU;
        let mag = (-2.0 * u.ln()).sqrt();
        mean + std * mag * v.cos()
    }

    /// Fill a slice in place with Gaussian samples.
    #[inline]
    pub fn fill_normal(&mut self, dst: &mut [f64], mean: f64, std: f64) {
        for slot in dst.iter_mut() {
            *slot = self.next_normal(mean, std);
        }
    }
}

/// Logistic sigmoid — the gating non-linearity used by every HeptaLayer.
///
/// Numerically stable: branches on the sign of `x` to avoid `exp` overflow.
/// This is the "sigmoid-gated" activation referenced in the Brain Layer spec.
#[inline]
#[must_use]
pub fn sigmoid(x: f64) -> f64 {
    if x >= 0.0 {
        let z = (-x).exp();
        1.0 / (1.0 + z)
    } else {
        let z = x.exp();
        z / (1.0 + z)
    }
}

/// Derivative of [`sigmoid`] evaluated at the pre-activation `z`
/// (i.e. `sigmoid'(z) = sigmoid(z) * (1 - sigmoid(z))`). Used by the online
/// EMA-feedback bias update so the step size is correctly scaled through the
/// output non-linearity.
#[inline]
#[must_use]
pub fn sigmoid_deriv_from_z(z: f64) -> f64 {
    let s = sigmoid(z);
    s * (1.0 - s)
}

/// Linear interpolation between `lo` and `hi`. `t` is *not* clamped here;
/// callers that need clamping should compose with [`clamp_unit`].
#[inline]
#[must_use]
pub const fn lerp(lo: f64, hi: f64, t: f64) -> f64 {
    lo + (hi - lo) * t
}

/// Clamp a value into `[0.0, 1.0]`.
#[inline]
#[must_use]
pub const fn clamp_unit(x: f64) -> f64 {
    if x < 0.0 {
        0.0
    } else if x > 1.0 {
        1.0
    } else {
        x
    }
}

/// Clamp a value into an arbitrary range.
#[inline]
#[must_use]
pub fn clamp(x: f64, bounds: Range<f64>) -> f64 {
    if x < bounds.start {
        bounds.start
    } else if x > bounds.end {
        bounds.end
    } else {
        x
    }
}

/// One step of an Exponential Moving Average.
///
/// `alpha` is the learning/feedback rate: `alpha=1.0` makes the EMA track the
/// latest observation exactly, `alpha=0.0` makes it static. This single
/// primitive powers both the recurrent delta-context fed into the HeptaLayer
/// stack and the readout-bias adaptation in the Brain Layer.
#[inline]
#[must_use]
pub const fn ema(prev: f64, value: f64, alpha: f64) -> f64 {
    alpha * value + (1.0 - alpha) * prev
}

/// Population variance of a non-empty slice. Used as a cheap volatility proxy
/// from a short delta history. Returns `0.0` for the empty slice so callers can
/// feed it straight into the network input without NaN-guarding.
#[must_use]
pub fn variance(xs: &[f64]) -> f64 {
    if xs.is_empty() {
        return 0.0;
    }
    let n = xs.len() as f64;
    let mean = xs.iter().copied().sum::<f64>() / n;
    let m2 = xs.iter().map(|x| (x - mean) * (x - mean)).sum::<f64>();
    m2 / n
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splitmix64_is_deterministic_across_two_instances() {
        let mut a = SplitMix64::new(0xC0FFEE);
        let mut b = SplitMix64::new(0xC0FFEE);
        for _ in 0..1024 {
            assert_eq!(a.next_u64(), b.next_u64());
        }
    }

    #[test]
    fn next_f64_stays_in_unit_half_open() {
        let mut rng = SplitMix64::new(7);
        for _ in 0..10_000 {
            let u = rng.next_f64();
            assert!((0.0..1.0).contains(&u), "uniform {u} leaked out of [0,1)");
        }
    }

    #[test]
    fn sigmoid_monotone_and_bounded() {
        // Use f64-realistic thresholds: sigmoid saturates to 0.0/1.0 well before
        // ±100, so ultra-tight bounds would just assert against rounded values.
        assert!(sigmoid(-20.0) < 1e-8);
        assert!((sigmoid(0.0) - 0.5).abs() < 1e-15);
        assert!(sigmoid(20.0) > 1.0 - 1e-8);
        assert!(sigmoid(1.0) > sigmoid(0.0));
        assert!(sigmoid(2.0) > sigmoid(1.0));
    }

    #[test]
    fn sigmoid_deriv_positive_and_bounded_by_quarter() {
        for z in [-8.0, -1.0, 0.0, 0.5, 7.0] {
            let d = sigmoid_deriv_from_z(z);
            assert!(d > 0.0 && d <= 0.25 + 1e-12);
        }
    }

    #[test]
    fn ema_converges_to_constant_signal() {
        let mut acc = 0.0;
        for _ in 0..1024 {
            acc = ema(acc, 1.0, 0.1);
        }
        assert!((acc - 1.0).abs() < 1e-6);
    }

    #[test]
    fn variance_zero_for_empty_and_constant() {
        assert_eq!(variance(&[]), 0.0);
        assert_eq!(variance(&[2.5, 2.5, 2.5]), 0.0);
        assert!(variance(&[1.0, 2.0, 3.0, 4.0]) > 0.0);
    }
}
