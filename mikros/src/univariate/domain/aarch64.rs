//! The unchanged two GF256 quotient matrix products, across sixteen coordinates.

use super::{COORDINATES, Domain, F128, KAPPA, QUOTIENTS, SAMPLES, field};
use std::{
    arch::aarch64::{
        uint8x16_t, vandq_u8, vdupq_n_u8, veorq_u8, vld1q_u8, vqtbl1q_u8, vshrq_n_u8, vst1q_u8,
    },
    sync::OnceLock,
};

fn tables() -> &'static [[[u8; 16]; 2]; 256] {
    static TABLES: OnceLock<[[[u8; 16]; 2]; 256]> = OnceLock::new();
    TABLES.get_or_init(|| {
        let f = field();
        std::array::from_fn(|scalar| {
            [
                std::array::from_fn(|value| f.mul(scalar as u8, value as u8)),
                std::array::from_fn(|value| f.mul(scalar as u8, (value << 4) as u8)),
            ]
        })
    })
}

#[inline(always)]
unsafe fn multiply(lo: uint8x16_t, hi: uint8x16_t, maps: &[[u8; 16]; 2]) -> uint8x16_t {
    // SAFETY: both nibble indices are in 0..16, and maps holds two full
    // 16-byte tables. TBL applies the identical fixed-scalar GF256 map.
    unsafe {
        veorq_u8(
            vqtbl1q_u8(vld1q_u8(maps[0].as_ptr()), lo),
            vqtbl1q_u8(vld1q_u8(maps[1].as_ptr()), hi),
        )
    }
}

impl Domain {
    pub(super) fn quotient_neon(&self, samples: &[[u8; COORDINATES]]) -> Vec<F128> {
        assert_eq!(samples.len(), SAMPLES);
        let maps = tables();
        let mut h_values = vec![[0; COORDINATES]; QUOTIENTS];
        let mut coefficients = vec![[0; COORDINATES]; QUOTIENTS];
        // SAFETY: NEON is available on aarch64. Every sample, temporary and
        // destination has exactly sixteen initialized coordinate bytes. The
        // final tile contains three outputs, and all matrix accesses/stores
        // are restricted to those live lanes.
        unsafe {
            let mask = vdupq_n_u8(15);
            for start in (0..QUOTIENTS).step_by(4) {
                let take = (QUOTIENTS - start).min(4);
                let mut sums = [vdupq_n_u8(0); 4];
                for (column, sample) in samples[..KAPPA].iter().enumerate() {
                    let value = vld1q_u8(sample.as_ptr());
                    let lo = vandq_u8(value, mask);
                    let hi = vshrq_n_u8::<4>(value);
                    for lane in 0..take {
                        let scalar = self.h_on_lambda[start + lane][column];
                        sums[lane] = veorq_u8(sums[lane], multiply(lo, hi, &maps[scalar as usize]));
                    }
                }
                for lane in 0..take {
                    let index = start + lane;
                    let residual = veorq_u8(vld1q_u8(samples[KAPPA + index].as_ptr()), sums[lane]);
                    let value = multiply(
                        vandq_u8(residual, mask),
                        vshrq_n_u8::<4>(residual),
                        &maps[self.psi_inverse_on_lambda[index] as usize],
                    );
                    vst1q_u8(h_values[index].as_mut_ptr(), value);
                }
            }
            for start in (0..QUOTIENTS).step_by(4) {
                let take = (QUOTIENTS - start).min(4);
                let mut sums = [vdupq_n_u8(0); 4];
                for (index, sample) in h_values.iter().enumerate() {
                    let value = vld1q_u8(sample.as_ptr());
                    let lo = vandq_u8(value, mask);
                    let hi = vshrq_n_u8::<4>(value);
                    for lane in 0..take {
                        let scalar = self.lambda_basis[index][start + lane];
                        sums[lane] = veorq_u8(sums[lane], multiply(lo, hi, &maps[scalar as usize]));
                    }
                }
                for lane in 0..take {
                    vst1q_u8(coefficients[start + lane].as_mut_ptr(), sums[lane]);
                }
            }
        }
        coefficients
            .iter()
            .map(|value| field().compose(value))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_field::test_rng::Rng;

    #[test]
    fn neon_quotient_matches_scalar_on_all_coordinate_lanes_zero_one_and_random_samples() {
        let d = super::super::domain();
        let mut rng = Rng::new(0xa641_5155_4f54);
        for pattern in 0..20 {
            let mut samples = vec![[0; COORDINATES]; SAMPLES];
            for (row, sample) in samples.iter_mut().enumerate() {
                if pattern == 1 {
                    sample.fill(255);
                } else if pattern < 18 && pattern > 1 {
                    sample[pattern - 2] = (row as u8).wrapping_mul(73);
                } else if pattern >= 18 {
                    rng.fill_bytes(sample);
                }
            }
            let expected = d.quotient_scalar(&samples);
            for threads in [1, 4] {
                let actual = rayon::ThreadPoolBuilder::new()
                    .num_threads(threads)
                    .build()
                    .unwrap()
                    .install(|| d.quotient_neon(&samples));
                assert_eq!(actual, expected, "pattern={pattern}, threads={threads}");
            }
        }
    }

    #[test]
    #[ignore = "isolated quotient phase comparison; includes online sample work"]
    fn microbench_quotient_neon_vs_scalar() {
        use std::{hint::black_box, time::Instant};
        let d = super::super::domain();
        let mut rng = Rng::new(0xa641_5155_4f55);
        let mut samples = vec![[0; COORDINATES]; SAMPLES];
        for sample in &mut samples {
            rng.fill_bytes(sample);
        }
        let expected = d.quotient_scalar(&samples);
        assert_eq!(d.quotient_neon(&samples), expected);
        let mut timings = [Vec::new(), Vec::new()];
        for round in 0..11 {
            for method in if round % 2 == 0 { [0, 1] } else { [1, 0] } {
                let start = Instant::now();
                for _ in 0..8 {
                    black_box(if method == 0 {
                        d.quotient_scalar(black_box(&samples))
                    } else {
                        d.quotient_neon(black_box(&samples))
                    });
                }
                if round > 0 {
                    timings[method].push(start.elapsed().as_secs_f64() * 1000.0 / 8.0);
                }
            }
        }
        let medians = timings.map(|mut values| {
            values.sort_by(f64::total_cmp);
            (values[4] + values[5]) / 2.0
        });
        eprintln!(
            "binary quotient scalar_ms={:.6} neon_ms={:.6} speedup={:.3}",
            medians[0],
            medians[1],
            medians[0] / medians[1]
        );
    }
}
