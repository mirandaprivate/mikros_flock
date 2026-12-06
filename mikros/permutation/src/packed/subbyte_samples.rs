//! Supplementary coefficient products for packed GF(2), GF(4), and GF(16).
use super::{Domain, Polys, domain::expand_coset, small_samples::byte_products};
use rayon::prelude::*;
use std::sync::OnceLock;

pub(super) fn enabled(children: &Polys) -> bool {
    matches!(children.bits, 1 | 2 | 4)
}

pub(super) struct Plan<'a> {
    children: &'a Polys,
    kappa: usize,
    digits_per_byte: usize,
    tables: &'static Tables,
    interpolation: Option<super::subbyte_interpolation::Plan>,
}

struct Tables {
    lifted: [[u8; 8]; 256],
    twiddles: Vec<Vec<&'static [u8; 256]>>,
    products: &'static [[u8; 256]],
}

impl Tables {
    fn new(bits: usize, domain: &Domain) -> Self {
        let digits_per_byte = 8 / bits;
        let mask = (1 << bits) - 1;
        let lifted = std::array::from_fn(|byte| {
            let mut values = [0u8; 8];
            for (i, value) in values[..digits_per_byte].iter_mut().enumerate() {
                *value = domain.lift(((byte >> (i * bits)) & mask) as u128) as u8;
            }
            values
        });
        let products = byte_products(domain.field);
        let twiddles = domain
            .coset_twiddles
            .iter()
            .map(|stage| {
                stage
                    .iter()
                    .map(|&scalar| &products[scalar as usize])
                    .collect()
            })
            .collect();
        Self {
            lifted,
            twiddles,
            products,
        }
    }
}

impl<'a> Plan<'a> {
    pub(super) fn new(children: &'a Polys, domain: &Domain) -> Self {
        let bits = children.bits;
        assert!(matches!(bits, 1 | 2 | 4));
        assert_eq!(domain.base.base.bits, bits);
        assert_eq!(domain.field.base.bits, 8);
        // The base embedding and canonical cosets depend only on the source
        // width. Share the tables across levels and both sides of the proof.
        static TABLES: [OnceLock<Tables>; 3] = [const { OnceLock::new() }; 3];
        let tables = TABLES[bits.ilog2() as usize].get_or_init(|| Tables::new(bits, domain));
        Self {
            children,
            kappa: domain.kappa,
            digits_per_byte: 8 / bits,
            tables,
            interpolation: Some(super::subbyte_interpolation::Plan::new(bits, domain)),
        }
    }

    pub(super) fn scratch(&self) -> Scratch {
        let coefficients = self.children.degree * self.kappa;
        Scratch {
            left: vec![0; coefficients],
            right: vec![0; coefficients],
            convolution: vec![0; 2 * coefficients],
            output: vec![0; 2 * self.children.degree * (self.kappa - 1)],
            transposed: vec![0; 16 * self.children.degree],
        }
    }

    /// Transpose a packed child row to coefficient-major GF(256) coordinates.
    /// One byte read lifts all its subbyte coefficients at once.
    fn expand(&self, row: usize, values: &mut [u8], transposed: &mut [u8]) {
        let kappa = self.kappa;
        let degree = self.children.degree;
        let row_bytes = kappa * degree / self.digits_per_byte;
        let bytes = &self.children.bytes[row * row_bytes..(row + 1) * row_bytes];
        if let Some(interpolation) = &self.interpolation {
            interpolation.expand(bytes, degree, values, transposed);
            return;
        }
        if degree == 1 {
            for (dst, &byte) in values.chunks_exact_mut(self.digits_per_byte).zip(bytes) {
                dst.copy_from_slice(&self.tables.lifted[byte as usize][..self.digits_per_byte]);
            }
        } else {
            let shift = degree.ilog2();
            let mask = degree - 1;
            for (i, &byte) in bytes.iter().enumerate() {
                let start = i * self.digits_per_byte;
                for (j, &value) in self.tables.lifted[byte as usize][..self.digits_per_byte]
                    .iter()
                    .enumerate()
                {
                    let index = start + j;
                    values[(index & mask) * kappa + (index >> shift)] = value;
                }
            }
        }
        for coefficient in values.chunks_exact_mut(kappa) {
            expand_coset(
                coefficient,
                &self.tables.twiddles,
                |a, b| a ^ b,
                |v, table| table[v as usize],
            );
        }
    }
}

pub(super) struct Scratch {
    left: Vec<u8>,
    right: Vec<u8>,
    convolution: Vec<u8>,
    output: Vec<u8>,
    transposed: Vec<u8>,
}

impl Scratch {
    pub(super) fn interpolate_pair(&mut self, plan: &Plan<'_>, row: usize) -> (&[u8], &[u8]) {
        plan.expand(2 * row, &mut self.left, &mut self.transposed);
        plan.expand(2 * row + 1, &mut self.right, &mut self.transposed);
        (&self.left, &self.right)
    }

    pub(super) fn fill(&mut self, plan: &Plan<'_>, row: usize) -> &[u8] {
        self.fill_into(plan, row, None);
        &self.output
    }

    /// Keep the convolution in coefficient order when the consumer is an
    /// accumulator. The final coset point is discarded after aggregation.
    pub(super) fn fill_coefficient_major(&mut self, plan: &Plan<'_>, row: usize) -> &[u8] {
        self.interpolate_pair(plan, row);
        #[cfg(target_arch = "aarch64")]
        if plan.children.bits == 4 && matches!(plan.children.degree, 2 | 4) {
            super::subbyte_convolution::monic_k4_short(
                &self.left,
                &self.right,
                &mut self.convolution,
            );
            return &self.convolution;
        }
        #[cfg(target_arch = "aarch64")]
        if plan.children.bits == 2 && matches!(plan.children.degree, 2 | 4) {
            super::subbyte_convolution::monic_k2_short(
                &self.left,
                &self.right,
                &mut self.convolution,
            );
            return &self.convolution;
        }
        super::subbyte_convolution::convolve(
            &self.left,
            &self.right,
            plan.kappa,
            plan.tables.products,
            &mut self.convolution,
        );
        let high = &mut self.convolution[self.left.len()..];
        for ((out, &left), &right) in high.iter_mut().zip(&self.left).zip(&self.right) {
            *out ^= left ^ right;
        }
        &self.convolution
    }

    /// Return the complete coset so a native weighting kernel can load full vectors.
    pub(super) fn fill_leaf_constants(&mut self, plan: &Plan<'_>, row: usize) -> &[u8] {
        debug_assert_eq!(plan.children.degree, 1);
        if let Some(interpolation) = &plan.interpolation
            && interpolation.native_leaf_products(
                plan.children.bytes[32 * row..32 * row + 32]
                    .try_into()
                    .unwrap(),
                &mut self.convolution[..plan.kappa],
            )
        {
            return &self.convolution[..plan.kappa];
        }
        self.interpolate_pair(plan, row);
        super::subbyte_convolution::leaf_constants(
            &self.left,
            &self.right,
            plan.tables.products,
            &mut self.convolution,
        );
        &self.convolution[..plan.kappa]
    }

    fn fill_into(&mut self, plan: &Plan<'_>, row: usize, output: Option<&mut [u8]>) {
        self.interpolate_pair(plan, row);
        super::subbyte_convolution::products(
            &self.left,
            &self.right,
            plan.kappa,
            plan.children.degree,
            plan.tables.products,
            output.unwrap_or(&mut self.output),
            &mut self.convolution,
        );
    }
}

pub(super) fn prepare(children: &Polys, domain: &Domain, active: usize) -> Polys {
    let plan = Plan::new(children, domain);
    let stride = 2 * children.degree;
    let samples = domain.kappa - 1;
    let rows = children.count / (2 * domain.kappa);
    let active_rows = active.div_ceil(2 * domain.kappa);
    let row_bytes = samples * stride;
    let mut bytes = vec![0; rows * row_bytes];
    bytes[..active_rows * row_bytes]
        .par_chunks_exact_mut(row_bytes)
        .enumerate()
        .with_min_len((8192 / row_bytes).max(1))
        .for_each_init(
            || plan.scratch(),
            |scratch, (row, output)| scratch.fill_into(&plan, row, Some(output)),
        );
    Polys {
        count: rows * samples,
        degree: stride,
        bits: 8,
        stride,
        bytes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packed::{domain, supplementary_product};

    #[test]
    fn leaf_constants_match_scalar_at_each_supplementary_point() {
        for bits in [1, 2, 4] {
            let domain = domain(bits).unwrap();
            let kappa = domain.kappa;
            let children = Polys::generate(8 * kappa, 1, bits, |i, out| {
                let word = (i as u64).wrapping_mul(0x94d0_49bb_1331_11eb);
                out[0] = u128::from(word >> 30) & domain.base.base.mask();
            });
            let plan = Plan::new(&children, &domain);
            let mut scratch = plan.scratch();
            for row in 0..4 {
                let actual = scratch.fill_leaf_constants(&plan, row);
                assert_eq!(actual.len(), kappa);
                for (&value, weights) in actual.iter().zip(&domain.off_weights) {
                    let mut expected = [0; 2];
                    supplementary_product(&children, &domain, row, weights, &mut expected);
                    assert_eq!(u128::from(value), expected[0]);
                }
            }
        }
    }

    #[test]
    fn packed_rows_match_dense_reference_at_every_degree() {
        for bits in [1, 2, 4] {
            let domain = domain(bits).unwrap();
            let kappa = domain.kappa;
            for log_degree in 0..kappa.ilog2() {
                let degree = 1 << log_degree;
                let count = 4 * kappa;
                let active = 2 * kappa - 3;
                let children = Polys::generate_prefix(count, active, degree, bits, |i, out| {
                    for (j, value) in out.iter_mut().enumerate() {
                        let x = ((i * degree + j) as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
                        *value = (x ^ (x >> 37)) as u128 & domain.base.base.mask();
                    }
                });
                let actual = prepare(&children, &domain, active);
                assert_eq!(
                    (actual.count, actual.degree, actual.bits),
                    (2 * (kappa - 1), 2 * degree, 8)
                );
                let mut expected = vec![0; 2 * degree];
                for row in 0..2 {
                    for (sample, weights) in domain.off_weights.iter().enumerate() {
                        supplementary_product(&children, &domain, row, weights, &mut expected);
                        let node = row * (kappa - 1) + sample;
                        for (i, &coefficient) in expected.iter().enumerate() {
                            assert_eq!(actual.coefficient(node, i), coefficient);
                        }
                    }
                }
            }
        }
    }
}
