//! Accumulate weighted GF(256) coefficients without widening each input row.
use flock_field::F128;

pub(super) enum Accumulator {
    Scalar(Vec<F128>),
    Tower(super::subbyte_weight_tower::Accumulator),
}

impl Accumulator {
    pub(super) fn new(count: usize, vectorize: bool) -> Self {
        #[cfg(target_arch = "x86_64")]
        if vectorize && std::is_x86_feature_detected!("avx2") {
            return Self::Tower(super::subbyte_weight_tower::Accumulator::new(count));
        }
        let _ = vectorize;
        Self::Scalar(vec![F128::ZERO; count])
    }

    pub(super) fn add(&mut self, values: &[u8], weight: F128, basis: &[F128]) {
        if let Self::Tower(sums) = self {
            sums.add(values, weight);
            return;
        }
        let tables = std::array::from_fn(|nibble| {
            let images: [F128; 4] = std::array::from_fn(|j| weight * basis[4 * nibble + j]);
            let mut table = [F128::ZERO; 16];
            for index in 1usize..16 {
                table[index] = table[index & (index - 1)] + images[index.trailing_zeros() as usize];
            }
            table
        });
        match self {
            Self::Tower(_) => unreachable!(),
            Self::Scalar(sums) => {
                let [lo, hi] = &tables;
                for (sum, &value) in sums.iter_mut().zip(values) {
                    *sum += lo[(value & 15) as usize] + hi[(value >> 4) as usize];
                }
            }
        }
    }

    pub(super) fn into_sums(self) -> Vec<F128> {
        match self {
            Self::Scalar(sums) => sums,
            Self::Tower(sums) => sums.into_sums(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::field::FastField;

    #[test]
    fn weighted_coefficients_match_scalar_with_partial_tiles() {
        let field = FastField::for_width(8).unwrap();
        for count in [3, 31, 32, 62, 128, 254, 508, 16_256] {
            let mut expected = vec![F128::ZERO; count];
            let mut accumulators = [
                Accumulator::new(count, false),
                Accumulator::new(count, true),
            ];
            for i in 1..=6 {
                let weight = F128::new(0x30cd * i, (0x2e34 * i) << 3);
                let values: Vec<_> = (0..count)
                    .map(|j| ((j ^ (j >> 4)) as u8).wrapping_mul(17 + i as u8))
                    .collect();
                for (sum, &value) in expected.iter_mut().zip(&values) {
                    *sum += field.embed(u128::from(value)) * weight;
                }
                for accumulator in &mut accumulators {
                    accumulator.add(&values, weight, field.base.basis());
                }
            }
            for accumulator in accumulators {
                assert_eq!(accumulator.into_sums(), expected);
            }
        }
    }
}
