//! Separate AND and XOR checks on the two halves of a normalized binary circuit.
//!
//! The caller binds the normalized circuit and witness commitment before this
//! reduction, then authenticates all returned claims against that commitment.

use super::{
    fixture::{Circuit, Claims},
    hadamard::{self, Claim},
    queries,
};
use flock_core::{challenger::Challenger, pcs::functional::TensorClaim};
use flock_field::F128;
use serde::{Deserialize, Serialize};

#[derive(Clone, Serialize, Deserialize)]
pub struct Proof {
    pub and_value: F128,
    pub and: hadamard::Proof,
    pub xor_values: [F128; 3],
    and_excluded: [F128; 3],
    xor_excluded: [[F128; 2]; 3],
}

type Result<T> = std::result::Result<T, String>;
const WORD_BITS: usize = 128;
const WORD_LOG: usize = 7;

#[derive(Clone, Copy)]
struct Boundary {
    row: usize,
    bits: usize,
}

fn boundaries(c: &Circuit, log_z: usize) -> Result<([Boundary; 1], [Boundary; 2])> {
    c.validate()?;
    if !c.normalized || c.value_bits != 1 || log_z != c.witness_words().ilog2() as usize {
        return Err("normalized binary gate dimensions".into());
    }
    let layout = c.normalized_layout();
    let half = layout.n() / 2;
    let mul = layout.mul_range();
    let add = layout.add_range();
    if mul != (0..half - WORD_BITS) || add != (half + WORD_BITS + 1..layout.n()) {
        return Err("normalized binary gate mask dimensions".into());
    }
    Ok((
        [Boundary {
            row: mul.end / WORD_BITS,
            bits: WORD_BITS,
        }],
        [
            Boundary {
                row: 0,
                bits: WORD_BITS,
            },
            Boundary { row: 1, bits: 1 },
        ],
    ))
}

fn query(c: &Circuit, label: &[u8], ch: &mut impl Challenger) -> Claim {
    ch.observe_label(label);
    let point = ch.sample_f128_vec(c.log_gates - 1);
    Claim {
        columns: queries::tensor(&point[..WORD_LOG]),
        rows: queries::pairs(&point[WORD_LOG..]),
        value: F128::ZERO,
    }
}

fn as_tensor(q: Claim) -> TensorClaim {
    TensorClaim {
        columns: q.columns,
        rows: q.rows,
        value: q.value,
    }
}

fn slice(z: &[F128], half_words: usize, wire: usize, suffix: bool) -> &[F128] {
    let start = (2 * wire + usize::from(suffix)) * half_words;
    &z[start..start + half_words]
}

fn bind_xor(ch: &mut impl Challenger, values: &[F128; 3], excluded: &[[F128; 2]; 3]) -> Result<()> {
    ch.observe_f128_slice(values);
    for v in excluded {
        ch.observe_f128_slice(v);
    }
    if values[0] != values[1] + values[2] {
        return Err("normalized XOR gate relation".into());
    }
    Ok(())
}

fn row_weight(q: &Claim, row: usize) -> F128 {
    q.rows
        .iter()
        .enumerate()
        .fold(F128::ONE, |weight, (bit, pair)| {
            weight * pair[(row >> bit) & 1]
        })
}

fn excluded_value(words: &[F128], q: &Claim, b: Boundary) -> F128 {
    let word = words[b.row];
    let raw = (word.lo as u128) | ((word.hi as u128) << 64);
    let subtotal = (0..b.bits).fold(F128::ZERO, |sum, bit| {
        if raw & (1 << bit) != 0 {
            sum + q.columns[bit]
        } else {
            sum
        }
    });
    subtotal * row_weight(q, b.row)
}

// The masked functional equals the full functional plus the excluded
// projections in characteristic two. Each excluded projection has tensor
// row support at just one word and zeros at its non-excluded columns.
fn lift_masked<const N: usize>(
    out: &mut Vec<TensorClaim>,
    mut q: Claim,
    block: usize,
    log_z: usize,
    boundaries: [Boundary; N],
    excluded: [F128; N],
) {
    for (b, value) in boundaries.into_iter().zip(excluded) {
        let mut columns = vec![F128::ZERO; WORD_BITS];
        let weight = row_weight(&q, b.row);
        for (out, &scalar) in columns[..b.bits].iter_mut().zip(&q.columns) {
            *out = weight * scalar;
        }
        let rows = (0..q.rows.len())
            .map(|bit| {
                if b.row & (1 << bit) == 0 {
                    [F128::ONE, F128::ZERO]
                } else {
                    [F128::ZERO, F128::ONE]
                }
            })
            .collect();
        out.push(queries::lift(
            TensorClaim {
                columns,
                rows,
                value,
            },
            block,
            log_z,
        ));
        q.value += value;
    }
    out.push(queries::lift(as_tensor(q), block, log_z));
}

fn lift_claims(
    and_out: Claim,
    and_inputs: [Claim; 2],
    xor_query: Claim,
    proof: &Proof,
    log_z: usize,
    and_mask: [Boundary; 1],
    xor_mask: [Boundary; 2],
) -> Claims {
    let mut claims = Claims::default();
    for (wire, q) in std::iter::once(and_out).chain(and_inputs).enumerate() {
        lift_masked(
            &mut claims.witness,
            q,
            2 * wire,
            log_z,
            and_mask,
            [proof.and_excluded[wire]],
        );
    }
    for (wire, value) in proof.xor_values.into_iter().enumerate() {
        let q = Claim {
            value,
            ..xor_query.clone()
        };
        lift_masked(
            &mut claims.witness,
            q,
            2 * wire + 1,
            log_z,
            xor_mask,
            proof.xor_excluded[wire],
        );
    }
    claims
}

pub fn prove(c: &Circuit, z: &[F128], ch: &mut impl Challenger) -> Result<(Proof, Claims)> {
    if !z.len().is_power_of_two() {
        return Err("normalized gate witness length".into());
    }
    let log_z = z.len().ilog2() as usize;
    let (and_mask, xor_mask) = boundaries(c, log_z)?;
    let half = c.wire_words() / 2;

    let mut and_query = query(c, b"mikros-normalized-binary-and-v1", ch);
    let and_out = slice(z, half, 0, false);
    let and_left = slice(z, half, 1, false);
    let and_right = slice(z, half, 2, false);
    let and_out_excluded = excluded_value(and_out, &and_query, and_mask[0]);
    and_query.value = queries::evaluate(and_out, &as_tensor(and_query.clone())) + and_out_excluded;
    ch.observe_f128(and_query.value);
    let (and, and_inputs) = {
        let mut left = and_left.to_vec();
        let mut right = and_right.to_vec();
        left[and_mask[0].row] = F128::ZERO;
        right[and_mask[0].row] = F128::ZERO;
        hadamard::prove(&left, &right, 1, &and_query, ch)?
    };
    let and_excluded = [
        and_out_excluded,
        excluded_value(and_left, &and_inputs[0], and_mask[0]),
        excluded_value(and_right, &and_inputs[1], and_mask[0]),
    ];
    ch.observe_f128_slice(&and_excluded);

    let xor_query = query(c, b"mikros-normalized-binary-xor-v1", ch);
    let tensor = as_tensor(xor_query.clone());
    let xor_excluded = std::array::from_fn(|wire| {
        xor_mask.map(|b| excluded_value(slice(z, half, wire, true), &xor_query, b))
    });
    let xor_values = std::array::from_fn(|wire| {
        queries::evaluate(slice(z, half, wire, true), &tensor)
            + xor_excluded[wire][0]
            + xor_excluded[wire][1]
    });
    bind_xor(ch, &xor_values, &xor_excluded)?;

    let proof = Proof {
        and_value: and_query.value,
        and,
        xor_values,
        and_excluded,
        xor_excluded,
    };
    let claims = lift_claims(
        and_query, and_inputs, xor_query, &proof, log_z, and_mask, xor_mask,
    );
    Ok((proof, claims))
}

pub fn verify(c: &Circuit, log_z: usize, p: &Proof, ch: &mut impl Challenger) -> Result<Claims> {
    let (and_mask, xor_mask) = boundaries(c, log_z)?;
    let mut and_query = query(c, b"mikros-normalized-binary-and-v1", ch);
    and_query.value = p.and_value;
    ch.observe_f128(and_query.value);
    let and_inputs = hadamard::verify(&p.and, 1, &and_query, ch)?;
    ch.observe_f128_slice(&p.and_excluded);

    let xor_query = query(c, b"mikros-normalized-binary-xor-v1", ch);
    bind_xor(ch, &p.xor_values, &p.xor_excluded)?;
    Ok(lift_claims(
        and_query, and_inputs, xor_query, p, log_z, and_mask, xor_mask,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_core::challenger::FsChallenger;

    #[test]
    fn normalized_gate_masks_and_terminals() {
        let c = Circuit::new_near_full_normalized(14, 1, 97).unwrap();
        let layout = c.normalized_layout();
        let mut z = c.witness();
        let log_z = z.len().ilog2() as usize;
        // Flip all reserved positions in every wire to test the masks without
        // relying on the separate proof of the wiring on those positions.
        for wire in 0..3 {
            for bit in layout.mul_range().end..layout.add_range().start {
                let i = wire * layout.n() + bit;
                let basis = if i % WORD_BITS < 64 {
                    F128::new(1 << (i % 64), 0)
                } else {
                    F128::new(0, 1 << (i % 64))
                };
                z[i / WORD_BITS] += basis;
            }
        }
        let transcript = || FsChallenger::new(b"normalized-gate-mask-test");
        let mut pc = transcript();
        let (proof, claims) = prove(&c, &z, &mut pc).unwrap();
        let mut vc = transcript();
        let replayed = verify(&c, log_z, &proof, &mut vc).unwrap();
        assert_eq!(pc.sample_f128(), vc.sample_f128());
        assert_eq!(claims.witness, replayed.witness);
        assert_eq!(claims.witness.len(), 15);
        for q in &replayed.witness {
            assert_eq!(queries::evaluate(&z, q), q.value);
        }

        let mut altered = proof;
        altered.xor_values[0] += F128::ONE;
        assert!(verify(&c, log_z, &altered, &mut transcript()).is_err());

        z[layout.mul_range().start / WORD_BITS] += F128::ONE;
        assert!(prove(&c, &z, &mut transcript()).is_err());
        z[layout.mul_range().start / WORD_BITS] += F128::ONE;
        let row = layout.add_range().start;
        z[row / WORD_BITS] += F128::new(1 << (row % WORD_BITS), 0);
        assert!(prove(&c, &z, &mut transcript()).is_err());
    }
}
