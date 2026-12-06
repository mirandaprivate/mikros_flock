//! Evaluate binary child polynomials on the supplementary coset at z.
use super::{Domain, Polys};
use flock_field::F128;
use std::sync::OnceLock;

const KAPPA: usize = 128;
type Weights = [u8; KAPPA];
#[cfg(not(target_arch = "aarch64"))]
type NibbleMaps = [[F128; 16]; 2];
#[cfg(target_arch = "aarch64")]
type FingerprintMap = [F128; 256];
#[cfg(not(target_arch = "aarch64"))]
type FingerprintMap = NibbleMaps;

pub(super) struct Plan<'a> {
    children: &'a Polys,
    columns: &'static [Weights],
    values: Vec<F128>,
    maps: Vec<FingerprintMap>,
}

pub(super) struct Scratch {
    by_count: Vec<Weights>,
}

impl<'a> Plan<'a> {
    pub(super) fn new(children: &'a Polys, domain: &Domain, powers: &[F128]) -> Self {
        assert_eq!((children.bits, domain.kappa), (1, KAPPA));
        assert!(children.degree.is_power_of_two() && children.degree <= KAPPA / 2);
        static COLUMNS: OnceLock<Vec<Weights>> = OnceLock::new();
        let columns = COLUMNS.get_or_init(|| {
            let mut columns = vec![[0; KAPPA]; KAPPA];
            for (sample, weights) in domain.off_weights.iter().enumerate() {
                for (column, &weight) in columns.iter_mut().zip(weights) {
                    column[sample] = weight as u8;
                }
            }
            columns
        });
        let degree = children.degree;
        let z_plus_one = powers[1] + F128::ONE;
        let mut plus_power = F128::ONE;
        // No division by z or z+1 is needed. Zero and one are valid challenges.
        let values: Vec<_> = (0..=degree)
            .map(|h| {
                let value = powers[degree - h] * plus_power;
                plus_power *= z_plus_one;
                value
            })
            .collect();
        let basis = domain.field.base.basis();
        #[cfg(target_arch = "aarch64")]
        let maps = values
            .iter()
            .map(|&value| {
                let images: [F128; 8] = std::array::from_fn(|i| basis[i] * value);
                let mut table = [F128::ZERO; 256];
                for index in 1usize..256 {
                    table[index] =
                        table[index & (index - 1)] + images[index.trailing_zeros() as usize];
                }
                table
            })
            .collect();
        #[cfg(not(target_arch = "aarch64"))]
        let maps = values
            .iter()
            .map(|&value| {
                std::array::from_fn(|half| {
                    let images: [F128; 4] = std::array::from_fn(|i| basis[4 * half + i] * value);
                    let mut table = [F128::ZERO; 16];
                    for mask in 1usize..16 {
                        table[mask] =
                            table[mask & (mask - 1)] + images[mask.trailing_zeros() as usize];
                    }
                    table
                })
            })
            .collect();
        Self {
            children,
            columns,
            values,
            maps,
        }
    }

    pub(super) fn scratch(&self) -> Scratch {
        Scratch {
            by_count: vec![[0; KAPPA]; self.children.degree + 1],
        }
    }

    pub(super) fn evaluate(&self, row: usize, scratch: &mut Scratch, out: &mut [F128]) {
        assert_eq!(out.len(), KAPPA);
        let counts = match self.children.degree {
            8 => self.byte_counts::<1>(row),
            16 => self.byte_counts::<2>(row),
            32 => self.byte_counts::<4>(row),
            64 => self.byte_counts::<8>(row),
            _ => std::array::from_fn(|column| {
                self.count(self.children.word(row * KAPPA + column) as u64) as u8
            }),
        };
        let mut active = 0u128;
        for &h in &counts {
            active |= 1u128 << h;
        }
        if active.is_power_of_two() {
            out[..KAPPA - 1].fill(self.values[active.trailing_zeros() as usize]);
            out[KAPPA - 1] = F128::ZERO;
            return;
        }

        // Accumulate each count's off-domain weights once for all samples.
        // There is no need to touch unused groups or clear the entire scratch.
        let mut filled = 0u128;
        for (&h, column) in counts.iter().zip(self.columns) {
            let bit = 1u128 << h;
            let sum = &mut scratch.by_count[h as usize];
            if filled & bit == 0 {
                *sum = *column;
                filled |= bit;
            } else {
                for (dst, &value) in sum.iter_mut().zip(column) {
                    *dst ^= value;
                }
            }
        }
        #[cfg(target_arch = "aarch64")]
        evaluate_tiles(&self.maps, &scratch.by_count, active, out);
        #[cfg(not(target_arch = "aarch64"))]
        {
            out.fill(F128::ZERO);
            while active != 0 {
                let h = active.trailing_zeros() as usize;
                active &= active - 1;
                let [lo, hi] = &self.maps[h];
                for (dst, &weight) in out.iter_mut().zip(&scratch.by_count[h]) {
                    *dst += lo[(weight & 15) as usize] + hi[(weight >> 4) as usize];
                }
            }
        }
    }

    fn byte_counts<const BYTES: usize>(&self, row: usize) -> [u8; KAPPA] {
        let offset = row * KAPPA * BYTES;
        let bytes = &self.children.bytes[offset..offset + KAPPA * BYTES];
        let (words, _) = bytes.as_chunks::<BYTES>();
        std::array::from_fn(|column| {
            let mut word = [0; 8];
            word[..BYTES].copy_from_slice(&words[column]);
            self.count(u64::from_le_bytes(word)) as u8
        })
    }

    #[inline]
    fn count(&self, coefficients: u64) -> usize {
        // Z^(d-h)(Z+1)^h has its lowest term at d-h unless h=0,
        // in which case every stored (nonmonic) coefficient is zero.
        self.children
            .degree
            .saturating_sub(coefficients.trailing_zeros() as usize)
    }
}

/// Apply active count maps while each stripe of output columns stays live in
/// registers. Keep a compact list so the inner loop touches only used groups.
#[cfg(target_arch = "aarch64")]
fn evaluate_tiles(
    maps: &[FingerprintMap],
    weights: &[Weights],
    mut active: u128,
    out: &mut [F128],
) {
    use std::arch::aarch64::{vdupq_n_u64, veorq_u64, vld1q_u64, vst1q_u64};

    const LANES: usize = 4;
    let mut groups = [(&maps[0], &weights[0]); KAPPA / 2 + 1];
    let mut count = 0;
    while active != 0 {
        let h = active.trailing_zeros() as usize;
        active &= active - 1;
        groups[count] = (&maps[h], &weights[h]);
        count += 1;
    }

    // SAFETY: NEON is available on AArch64. Each map entry and output F128
    // contains two u64s. Byte weights can index every entry of each full map.
    unsafe {
        for (tile, output) in out.as_chunks_mut::<LANES>().0.iter_mut().enumerate() {
            let mut sums = [vdupq_n_u64(0); LANES];
            for &(map, weights) in &groups[..count] {
                let samples = &weights.as_chunks::<LANES>().0[tile];
                for (sum, &weight) in sums.iter_mut().zip(samples) {
                    let entry = (&map[usize::from(weight)] as *const F128).cast();
                    *sum = veorq_u64(*sum, vld1q_u64(entry));
                }
            }
            for (dst, sum) in output.iter_mut().zip(sums) {
                vst1q_u64((dst as *mut F128).cast(), sum);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packed::domain;

    #[test]
    fn grouped_binary_fingerprint_matches_coefficient_interpolation() {
        let domain = domain(1).unwrap();
        for degree in [1, 4, 8, 16, 32, 64] {
            let polys = Polys::generate(4 * KAPPA, degree, 1, |node, out| {
                let h = match node / KAPPA {
                    0 => 0,
                    1 => degree,
                    _ => ((node * 313) ^ (node >> 3)) % (degree + 1),
                };
                let first = degree - h;
                for (i, value) in out.iter_mut().enumerate() {
                    *value = u128::from(i >= first && ((i - first) & h) == i - first);
                }
            });
            for z in [F128::ZERO, F128::ONE, F128::new(0x5664, 0x91d8)] {
                let mut powers = vec![F128::ONE];
                for i in 0..degree {
                    powers.push(powers[i] * z);
                }
                let plan = Plan::new(&polys, &domain, &powers);
                let mut scratch = plan.scratch();
                let mut actual = [F128::ONE; KAPPA];
                for row in [2, 0, 3, 1, 2] {
                    plan.evaluate(row, &mut scratch, &mut actual);
                    let values: Vec<_> = (0..KAPPA)
                        .map(|column| {
                            let node = row * KAPPA + column;
                            (0..degree).rev().fold(F128::ONE, |acc, coefficient| {
                                acc * z + domain.base.embed(polys.coefficient(node, coefficient))
                            })
                        })
                        .collect();
                    for (&actual, weights) in actual.iter().zip(&domain.off_weights) {
                        let expected = values
                            .iter()
                            .zip(weights)
                            .fold(F128::ZERO, |sum, (&value, &weight)| {
                                sum + value * domain.field.embed(weight)
                            });
                        assert_eq!(actual, expected, "degree={degree}, row={row}, z={z:?}");
                    }
                    assert_eq!(actual[KAPPA - 1], F128::ZERO);
                }
            }
        }
    }
}
