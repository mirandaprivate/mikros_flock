//! Public interpolation data with verified, actual intermediate-field embeddings.
use crate::field::{FastField, raw};
use flock_field::{F128, F256Unreduced};

pub(super) struct Domain {
    pub base: &'static FastField,
    pub field: &'static FastField,
    pub kappa: usize,
    pub off_weights: Vec<Vec<u128>>,
    pub coset_twiddles: Vec<Vec<u128>>,
    embedded_twiddles: Vec<Vec<F128>>,
    nodes: Vec<F128>,
    lagrange_normalizer: F128,
    quotient_map: Vec<Vec<F128>>,
    coset_quotient: Option<CosetQuotient>,
    base_map: Option<Vec<u128>>,
}

struct CosetQuotient {
    // Normalized subspace polynomials in increasing stage order. Entry i
    // of a stage is the coefficient of X^(2^i).
    subspace_basis: Vec<Vec<F128>>,
    inverse_vanishing: F128,
}

impl CosetQuotient {
    fn new(kappa: usize, field: &FastField, vanishing: &[u128]) -> Self {
        let mut subspace_basis = Vec::with_capacity(kappa.ilog2() as usize);
        let mut subspace = vec![1u128]; // S_0(X) = X.
        for level in 0..kappa.ilog2() {
            let mut x = 1u128 << level;
            let mut at_split = 0;
            for &coefficient in &subspace {
                at_split ^= field.multiply(coefficient, x);
                x = field.multiply(x, x);
            }
            let normalizer = inverse(at_split, field);
            subspace_basis.push(
                subspace
                    .iter()
                    .map(|&coefficient| field.embed(field.multiply(coefficient, normalizer)))
                    .collect(),
            );
            // S_(i+1)(X) = S_i(X)^2 + S_i(split_i) S_i(X).
            let mut next = vec![0; subspace.len() + 1];
            for (i, coefficient) in subspace.into_iter().enumerate() {
                next[i] ^= field.multiply(coefficient, at_split);
                next[i + 1] ^= field.multiply(coefficient, coefficient);
            }
            subspace = next;
        }
        Self {
            subspace_basis,
            inverse_vanishing: field
                .embed(inverse(evaluate(vanishing, kappa as u128, field), field)),
        }
    }

    fn interpolate(
        &self,
        mut values: Vec<F128>,
        samples: &[F128],
        twiddles: &[Vec<F128>],
    ) -> Vec<F128> {
        let kappa = values.len();
        assert_eq!(samples.len(), kappa - 1);
        // The vanishing polynomial is constant on the adjacent coset.
        // A degree <= kappa-2 interpolant has zero sum over that full
        // coset since all its Lagrange denominators are equal. This
        // recovers the omitted sample without fixing a quotient coefficient.
        let mut last = F128::ZERO;
        for (value, &sample) in values.iter_mut().zip(samples) {
            *value += sample;
            last += *value;
        }
        values[kappa - 1] = last;

        // Inverse additive FFT with the same normalized basis as expand_coset,
        // using the second half of each stage for the adjacent coset.
        for (level, stage) in twiddles.iter().enumerate() {
            let half = 1 << level;
            let start = kappa / (2 * half);
            for (block, weight) in values.chunks_exact_mut(2 * half).zip(&stage[start..]) {
                let (lo, hi) = block.split_at_mut(half);
                for (a, b) in lo.iter_mut().zip(hi) {
                    *b += *a;
                    *a += scale_extension(*b, weight);
                }
            }
        }

        // At stage i a block represents lo(X) + S_i(X)/S_i(split_i)*hi(X).
        // Each S_i is sparse, so converting in ascending stage order lands
        // in the exact monomial basis with O(kappa log^2 kappa) work.
        let mut scratch = vec![F128::ZERO; kappa / 2];
        for (level, polynomial) in self.subspace_basis.iter().enumerate() {
            let half = 1 << level;
            let (leading, lower) = polynomial.split_last().unwrap();
            let high = &mut scratch[..half];
            for block in values.chunks_exact_mut(2 * half) {
                high.copy_from_slice(&block[half..]);
                for (dst, &coefficient) in block[half..].iter_mut().zip(high.iter()) {
                    *dst = scale_extension(coefficient, leading);
                }
                for (i, weight) in lower.iter().enumerate() {
                    let shift = 1usize << i;
                    for (dst, &coefficient) in
                        block[shift..shift + half].iter_mut().zip(high.iter())
                    {
                        *dst += scale_extension(coefficient, weight);
                    }
                }
            }
        }
        debug_assert_eq!(values[kappa - 1], F128::ZERO);
        values.truncate(kappa - 1);
        for value in &mut values {
            *value = scale_extension(*value, &self.inverse_vanishing);
        }
        values
    }
}

#[inline]
fn scale_extension(value: F128, &weight: &F128) -> F128 {
    if weight == F128::ZERO {
        F128::ZERO
    } else if weight == F128::ONE {
        value
    } else {
        value * weight
    }
}

fn mul_poly(a: &[u128], b: &[u128], field: &FastField) -> Vec<u128> {
    let mut out = vec![0; a.len() + b.len() - 1];
    for (i, &x) in a.iter().enumerate() {
        for (j, &y) in b.iter().enumerate() {
            out[i + j] ^= field.multiply(x, y);
        }
    }
    out
}
fn inverse(value: u128, field: &FastField) -> u128 {
    assert_ne!(value, 0);
    let mut exponent = (1u128 << field.base.bits) - 2;
    let mut x = value;
    let mut out = 1;
    while exponent != 0 {
        if exponent & 1 != 0 {
            out = field.multiply(out, x);
        }
        x = field.multiply(x, x);
        exponent >>= 1;
    }
    out
}
#[cfg(test)]
fn basis(nodes: &[u128], field: &FastField) -> Vec<Vec<u128>> {
    nodes
        .iter()
        .enumerate()
        .map(|(i, &x)| {
            let mut p = vec![1];
            let mut d = 1;
            for (j, &y) in nodes.iter().enumerate() {
                if i != j {
                    p = mul_poly(&p, &[y, 1], field);
                    d = field.multiply(d, x ^ y);
                }
            }
            let inv = inverse(d, field);
            p.into_iter().map(|v| field.multiply(v, inv)).collect()
        })
        .collect()
}

/// Synthetic division by X + root in characteristic two.
fn divide_by_root(p: &[u128], root: u128, field: &FastField) -> Vec<u128> {
    let mut quotient = vec![0; p.len() - 1];
    let mut carry = 0;
    for (out, &coefficient) in quotient.iter_mut().zip(&p[1..]).rev() {
        carry = coefficient ^ field.multiply(carry, root);
        *out = carry;
    }
    debug_assert_eq!(field.multiply(carry, root), p[0]);
    quotient
}
pub(super) fn evaluate(p: &[u128], x: u128, field: &FastField) -> u128 {
    p.iter().rev().fold(0, |v, &c| field.multiply(v, x) ^ c)
}
pub(super) fn evaluate_extension(p: &[F128], x: F128) -> F128 {
    p.iter().rev().fold(F128::ZERO, |v, &c| v * x + c)
}

fn coset_twiddles(kappa: usize, field: &FastField) -> Vec<Vec<u128>> {
    (0..kappa.ilog2())
        .map(|level| {
            let half = 1 << level;
            let subspace =
                |x: usize| (0..half).fold(1, |product, y| field.multiply(product, (x ^ y) as u128));
            // Normalize the subspace polynomial so changing the half bit
            // adds one to a twiddle.
            let inv = inverse(subspace(half), field);
            (0..2 * kappa)
                .step_by(2 * half)
                .map(|offset| field.multiply(subspace(offset), inv))
                .collect()
        })
        .collect()
}

/// Inverse additive FFT on the interpolation subspace, then evaluation on
/// its adjacent coset. Each butterfly uses a fixed interpolation-field scalar.
pub(super) fn expand_coset<T: Copy, Weight>(
    values: &mut [T],
    stages: &[Vec<Weight>],
    add: impl Fn(T, T) -> T,
    scale: impl Fn(T, &Weight) -> T,
) {
    let levels = stages.len();
    for forward in [false, true] {
        for round in 0..levels {
            let level = if forward { levels - 1 - round } else { round };
            let half = 1 << level;
            let start = if forward {
                values.len() / (2 * half)
            } else {
                0
            };
            for (values, weight) in values
                .chunks_exact_mut(2 * half)
                .zip(&stages[level][start..])
            {
                let (a, b) = values.split_at_mut(half);
                for (a, b) in a.iter_mut().zip(b) {
                    if !forward {
                        *b = add(*b, *a);
                    }
                    *a = add(*a, scale(*b, weight));
                    if forward {
                        *b = add(*b, *a);
                    }
                }
            }
        }
    }
}
impl Domain {
    pub fn new(base: &'static FastField) -> Self {
        let kappa = 128 / base.base.bits;
        // GF256 supplies at least 2*kappa-1 nodes for the binary/small cases.
        // For larger base fields no coordinate change is made.
        let field = FastField::for_width(base.base.bits.max(8)).unwrap();
        let base_map = if base.base.bits == field.base.bits {
            None
        } else {
            let embedded: std::collections::HashMap<_, _> =
                (0..256u128).map(|x| (raw(field.embed(x)), x)).collect();
            Some(
                (0..1u128 << base.base.bits)
                    .map(|x| {
                        *embedded
                            .get(&raw(base.embed(x)))
                            .expect("actual subfield inclusion")
                    })
                    .collect(),
            )
        };
        let roots: Vec<_> = (0..kappa as u128).collect();
        let off: Vec<_> = (kappa as u128..(2 * kappa - 1) as u128).collect();
        let psi = roots
            .iter()
            .fold(vec![1], |p, &x| mul_poly(&p, &[x, 1], field));
        // Psi is the linearized vanishing polynomial of the interpolation
        // subspace. Psi' = psi[1] and Psi is constant on the adjacent coset.
        let normalizer = inverse(psi[1], field);
        let coset_value = evaluate(&psi, kappa as u128, field);
        let scaled_coset = field.multiply(coset_value, normalizer);
        let first_row: Vec<_> = roots
            .iter()
            .map(|&x| field.multiply(scaled_coset, inverse(x ^ kappa as u128, field)))
            .collect();
        // L_i(x) = Psi(x) / ((x + i) Psi'(i)). XOR translates the first row.
        let off_weights = (0..kappa - 1)
            .map(|x| (0..kappa).map(|i| first_row[x ^ i]).collect())
            .collect();
        let coset_quotient = (kappa >= 32).then(|| CosetQuotient::new(kappa, field, &psi));
        // The interpolation set for q omits one point of the coset.
        // Divide the full coset vanishing polynomial by that linear factor.
        let omitted = (2 * kappa - 1) as u128;
        let mut coset_vanishing = psi;
        coset_vanishing[0] ^= coset_value;
        let quotient_vanishing = divide_by_root(&coset_vanishing, omitted, field);
        let scale = field.multiply(normalizer, inverse(coset_value, field));
        let quotient_map = off
            .iter()
            .map(|&x| {
                // The omitted factor multiplies the inverse Lagrange
                // denominator by x + omitted. Scale by 1/Psi(x) as well.
                let weight = field.multiply(x ^ omitted, scale);
                divide_by_root(&quotient_vanishing, x, field)
                    .into_iter()
                    .map(|v| field.embed(field.multiply(v, weight)))
                    .collect()
            })
            .collect();
        let coset_twiddles = coset_twiddles(kappa, field);
        let embedded_twiddles = coset_twiddles
            .iter()
            .map(|stage| stage.iter().map(|&v| field.embed(v)).collect())
            .collect();
        Self {
            base,
            field,
            kappa,
            off_weights,
            coset_twiddles,
            embedded_twiddles,
            nodes: roots.into_iter().map(|v| field.embed(v)).collect(),
            lagrange_normalizer: field.embed(normalizer),
            quotient_map,
            coset_quotient,
            base_map,
        }
    }
    pub fn lift(&self, x: u128) -> u128 {
        self.base_map.as_ref().map_or(x, |map| map[x as usize])
    }
    /// Evaluate all Lagrange weights and the vanishing polynomial together.
    /// The common denominator inverse is precomputed in the interpolation field.
    pub fn packing_and_vanishing(&self, x: F128) -> (Vec<F128>, F128) {
        let mut weights = Vec::with_capacity(self.kappa);
        let mut product = F128::ONE;
        for &node in &self.nodes {
            weights.push(product);
            product *= x + node;
        }
        let mut suffix = self.lagrange_normalizer;
        for (weight, &node) in weights.iter_mut().zip(&self.nodes).rev() {
            *weight *= suffix;
            suffix *= x + node;
        }
        (weights, product)
    }
    pub fn is_node(&self, x: F128) -> bool {
        self.nodes.contains(&x)
    }
    pub(super) fn expand_extension_coset(&self, values: &mut [F128]) {
        expand_coset(
            values,
            &self.embedded_twiddles,
            |a, b| a + b,
            scale_extension,
        );
    }
    // For K32 the four nodes are 0, 1, t and 1+t, with raw t = 2.
    // Their vanishing polynomial is X^4 + 7 X^2 + 6 X in raw K32.
    // The high product coefficients were accumulated without the common
    // Lagrange denominator on either factor.
    pub(super) fn quotient_from_high_terms(&self, [p4, p5, p6]: [F128; 3]) -> Vec<F128> {
        debug_assert_eq!((self.kappa, self.field.base.bits), (4, 32));
        let scale = self.lagrange_normalizer.square();
        vec![
            (p4 + self.field.embed(7) * p6) * scale,
            p5 * scale,
            p6 * scale,
        ]
    }

    pub fn quotient(&self, columns: &[F128], samples: &[F128]) -> Vec<F128> {
        let mut off_columns = columns.to_vec();
        self.expand_extension_coset(&mut off_columns);
        if let Some(plan) = &self.coset_quotient {
            return plan.interpolate(off_columns, samples, &self.embedded_twiddles);
        }
        self.dense_quotient(&off_columns, samples)
    }

    fn dense_quotient(&self, off_columns: &[F128], samples: &[F128]) -> Vec<F128> {
        let mut q = vec![F256Unreduced::ZERO; self.kappa - 1];
        // The coset has kappa slots. The protocol uses its first kappa-1.
        for ((&gc, &sample), row) in off_columns.iter().zip(samples).zip(&self.quotient_map) {
            let f = sample + gc;
            for (out, &weight) in q.iter_mut().zip(row) {
                *out ^= f.mul_unreduced(weight);
            }
        }
        q.into_iter().map(F256Unreduced::reduce).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn additive_quotient_recovers_arbitrary_coset_residuals() {
        let sample = |i: usize, salt: u64| {
            let x = ((i as u64 + 1) ^ salt).wrapping_mul(0x1947_bc91_3bf9_4d3f);
            F128::new(x.rotate_left(39), x ^ salt)
        };
        for width in [1, 2, 4] {
            let domain = Domain::new(FastField::for_width(width).unwrap());
            let kappa = domain.kappa;
            let columns: Vec<_> = (0..kappa).map(|i| sample(i, 0x84a3)).collect();
            let mut off_columns = columns;
            domain.expand_extension_coset(&mut off_columns);
            let plan = domain.coset_quotient.as_ref().unwrap();
            for spike in [None, Some(0), Some(kappa / 2), Some(kappa - 2)] {
                let residuals: Vec<_> = (0..kappa - 1)
                    .map(|i| match spike {
                        None => sample(i, 0x8f25_814c),
                        Some(j) if i == j => F128::ONE,
                        Some(_) => F128::ZERO,
                    })
                    .collect();
                let samples: Vec<_> = off_columns
                    .iter()
                    .zip(&residuals)
                    .map(|(&column, &residual)| column + residual)
                    .collect();
                let q = plan.interpolate(off_columns.clone(), &samples, &domain.embedded_twiddles);
                assert_eq!(q, domain.dense_quotient(&off_columns, &samples));
                let mut last = F128::ZERO;
                for (i, &value) in residuals.iter().enumerate() {
                    let point = domain.field.embed((kappa + i) as u128);
                    assert_eq!(
                        evaluate_extension(&q, point),
                        value * plan.inverse_vanishing
                    );
                    last += value;
                }
                let omitted = domain.field.embed((2 * kappa - 1) as u128);
                assert_eq!(
                    evaluate_extension(&q, omitted),
                    last * plan.inverse_vanishing
                );
            }
        }
    }

    #[test]
    fn optimized_weights_and_quotient_match_dense_interpolation() {
        for width in [1, 2, 4, 8, 16, 32, 64] {
            let domain = Domain::new(FastField::for_width(width).unwrap());
            let field = domain.field;
            let nodes: Vec<_> = (0..domain.kappa as u128).collect();
            let lagrange = basis(&nodes, field);
            let psi = nodes
                .iter()
                .fold(vec![1], |p, &x| mul_poly(&p, &[x, 1], field));
            let off: Vec<_> = (domain.kappa as u128..(2 * domain.kappa - 1) as u128).collect();
            let quotient_reference = basis(&off, field);
            for (i, &point) in off.iter().enumerate() {
                let weights: Vec<_> = lagrange
                    .iter()
                    .map(|p| super::evaluate(p, point, field))
                    .collect();
                assert_eq!(domain.off_weights[i], weights, "width {width}, point {i}");
                let inv = inverse(super::evaluate(&psi, point, field), field);
                let row: Vec<_> = quotient_reference[i]
                    .iter()
                    .map(|&v| field.embed(field.multiply(v, inv)))
                    .collect();
                assert_eq!(domain.quotient_map[i], row, "width {width}, point {i}");
            }
            let evaluate = |p: &[u128], x| {
                p.iter()
                    .rev()
                    .fold(F128::ZERO, |v, &a| v * x + field.embed(a))
            };
            for x in [
                domain.nodes[0],
                domain.nodes[domain.kappa - 1],
                field.embed(domain.kappa as u128),
                F128::new(0x91ab_5835, 0x75ad_9c21),
            ] {
                let (weights, vanishing) = domain.packing_and_vanishing(x);
                let reference: Vec<_> = lagrange.iter().map(|p| evaluate(p, x)).collect();
                assert_eq!(weights, reference, "width {width}");
                assert_eq!(vanishing, evaluate(&psi, x), "width {width}");
            }

            let sample_value = |i: usize| {
                let seed = (i as u64 + 1).wrapping_mul(0xa2ba_bc91_3bf9_4d3f);
                F128::new(seed, seed.rotate_left(27))
            };
            let columns: Vec<_> = (0..domain.kappa).map(sample_value).collect();
            let samples: Vec<_> = (domain.kappa..2 * domain.kappa - 1)
                .map(sample_value)
                .collect();
            let mut reference = vec![F128::ZERO; domain.kappa - 1];
            for ((off, &sample), row) in domain
                .off_weights
                .iter()
                .zip(&samples)
                .zip(&domain.quotient_map)
            {
                let f = columns
                    .iter()
                    .zip(off)
                    .fold(sample, |acc, (&v, &w)| acc + v * field.embed(w));
                for (value, &weight) in reference.iter_mut().zip(row) {
                    *value += f * weight;
                }
            }
            assert_eq!(
                domain.quotient(&columns, &samples),
                reference,
                "width {width}"
            );
        }
    }
}
