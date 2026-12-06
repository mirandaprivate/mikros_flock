//! Packed PCS opening protocol (Algorithm 4, `alg:packed-pcs` in the Mikros
//! IACR paper).
//!
//! A query with canonical column weights is already a packed inner product.
//! The mixed protocol batches these queries with the arbitrary-column queries,
//! whose 128 evaluations are bound before drawing independent projections.
//! Each group leaves one canonical-basis MLE claim for the underlying PCS.
//! Callers must bind the commitments before entering this protocol.

use flock_core::{
    challenger::Challenger,
    pcs::{
        functional::{TensorClaim, row_weights},
        ring_switch::{
            fold_1b_rows_naive, fold_1b_rows_split, fold_1b_rows_split_interleaved_2way,
        },
        tensor_algebra::TensorAlgebra,
    },
    zerocheck::PaddingSpec,
};
use flock_field::{F128, F256Unreduced};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::{InnerProductProof, inner_product, packing::binary_tables::BindingTable};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Proof {
    /// Arbitrary-column messages in group and query order, or all messages in a v1 proof.
    pub columns: Vec<Vec<F128>>,
    pub ips: Vec<InnerProductProof>,
}

fn basis() -> Vec<F128> {
    (0..128)
        .map(|bit| {
            if bit < 64 {
                F128::new(1u64 << bit, 0)
            } else {
                F128::new(0, 1u64 << (bit - 64))
            }
        })
        .collect()
}

fn dot(a: &[F128], b: &[F128]) -> F128 {
    debug_assert_eq!(a.len(), b.len());
    a.iter()
        .zip(b)
        .fold(F256Unreduced::ZERO, |acc, (&a, &b)| {
            acc ^ a.mul_unreduced(b)
        })
        .reduce()
}

fn check_shape(logs: &[usize], claims: &[&[TensorClaim]]) -> Result<usize, String> {
    if logs.is_empty()
        || logs.len() != claims.len()
        || logs.iter().any(|&log| log >= usize::BITS as usize)
    {
        return Err("packed opening group shape".into());
    }
    let mut count = 0usize;
    for (&log, group) in logs.iter().zip(claims) {
        if group.is_empty()
            || group
                .iter()
                .any(|q| q.columns.len() != 128 || q.rows.len() != log)
        {
            return Err("packed opening query shape".into());
        }
        count = count
            .checked_add(group.len())
            .ok_or("packed opening query count overflow")?;
    }
    Ok(count)
}

fn bind_queries<C: Challenger>(logs: &[usize], claims: &[&[TensorClaim]], mixed: bool, ch: &mut C) {
    ch.observe_label(if mixed {
        b"mikros-packed-opening-mixed-v2"
    } else {
        b"mikros-packed-opening-v1"
    });
    ch.observe_bytes(&(logs.len() as u64).to_le_bytes());
    for (&log, group) in logs.iter().zip(claims) {
        ch.observe_bytes(&(log as u64).to_le_bytes());
        ch.observe_bytes(&(group.len() as u64).to_le_bytes());
        for q in *group {
            ch.observe_f128_slice(&q.columns);
            for pair in &q.rows {
                ch.observe_f128_slice(pair);
            }
            ch.observe_f128(q.value);
        }
    }
}

fn reference_enabled() -> Result<bool, String> {
    match std::env::var("MIKROS_OPENING_REFERENCE") {
        Ok(value) if value == "1" => Ok(true),
        Ok(value) if value == "0" => Ok(false),
        Err(std::env::VarError::NotPresent) => Ok(false),
        _ => Err("MIKROS_OPENING_REFERENCE must be 0 or 1".into()),
    }
}

fn pinned_bit(pair: [F128; 2]) -> Option<usize> {
    if pair == [F128::ONE, F128::ZERO] {
        Some(0)
    } else if pair == [F128::ZERO, F128::ONE] {
        Some(1)
    } else {
        None
    }
}

/// Strip only exact coordinate restrictions, never a nontrivial field scale:
/// the later bit-coordinate projection is F2-linear, not F128-linear.
fn active_block(rows: &[[F128; 2]], reference: bool) -> (usize, usize) {
    let mut active = rows.len();
    let mut offset = 0usize;
    if !reference {
        while active != 0
            && let Some(bit) = pinned_bit(rows[active - 1])
        {
            active -= 1;
            offset |= bit << active;
        }
    }
    (active, offset)
}

/// High pins select a contiguous block, and low pins select a strided
/// subcube within it. In particular, the two packed R1CS identity claims
/// respectively select the even and odd words of the shared witness.
fn active_rows(rows: &[[F128; 2]], reference: bool) -> (&[[F128; 2]], usize, usize) {
    let (end, mut offset) = active_block(rows, reference);
    let mut start = 0;
    if !reference {
        while start < end
            && let Some(bit) = pinned_bit(rows[start])
        {
            offset |= bit << start;
            start += 1;
        }
    }
    (&rows[start..end], offset, 1 << start)
}

fn build_row_weights(rows: &[[F128; 2]], reference: bool) -> Vec<F128> {
    if reference {
        row_weights(rows)
    } else {
        let high_first: Vec<_> = rows.iter().rev().copied().collect();
        let mut weights = Vec::new();
        crate::packing::weights::fill_tensor(&high_first, &mut weights);
        weights
    }
}

fn columns(words: &[F128], rows: &[[F128; 2]], reference: bool) -> Vec<F128> {
    let (rows, offset, stride) = active_rows(rows, reference);
    let len = 1usize << rows.len();
    let selected = &words[offset..offset + (len - 1) * stride + 1];
    let compact;
    let words = if stride == 1 {
        selected
    } else {
        compact = selected.iter().step_by(stride).copied().collect::<Vec<_>>();
        &compact
    };
    if rows.len() < 4 {
        fold_1b_rows_naive(words, &build_row_weights(rows, reference))
    } else {
        let split = rows.len().div_ceil(2).max(4).min(rows.len());
        fold_1b_rows_split(
            words,
            &build_row_weights(&rows[..split], reference),
            &build_row_weights(&rows[split..], reference),
            &PaddingSpec::dense(rows.len() + 7),
        )
    }
}

fn interleaved_columns(
    words: &[F128],
    first: &TensorClaim,
    second: &TensorClaim,
) -> Option<Vec<Vec<F128>>> {
    let (a, rows) = first.rows.split_first()?;
    let (b, other_rows) = second.rows.split_first()?;
    // Leave smaller or already restricted suffixes to the ordinary support-aware folds.
    if rows != other_rows
        || rows.len() < 4
        || pinned_bit(rows[0]).is_some()
        || pinned_bit(rows[rows.len() - 1]).is_some()
    {
        return None;
    }
    let reverse = match (pinned_bit(*a), pinned_bit(*b)) {
        (Some(0), Some(1)) => false,
        (Some(1), Some(0)) => true,
        _ => return None,
    };
    let split = rows.len().div_ceil(2).max(4);
    let lo = build_row_weights(&rows[..split], false);
    let hi = build_row_weights(&rows[split..], false);
    let (even, odd) = fold_1b_rows_split_interleaved_2way(words, &lo, &hi);
    Some(if reverse {
        vec![odd, even]
    } else {
        vec![even, odd]
    })
}

fn projected_target(columns: &[F128], projection: &[F128]) -> F128 {
    // columns[j] packs column j of U. Transposing packs the rows of U,
    // so their dot with r is exactly r^T U beta.
    let rows = TensorAlgebra {
        elems: columns.to_vec(),
    }
    .transpose();
    dot(&rows.elems, projection)
}

fn projected_weights(
    rows: &[[F128; 2]],
    projection: &[F128],
    reference: bool,
) -> (usize, usize, Vec<F128>) {
    let (rows, offset, stride) = active_rows(rows, reference);
    let weights = build_row_weights(rows, reference);
    let table = BindingTable::new(projection);
    let project = |weight: &F128| {
        let mut bytes = [0u8; 16];
        bytes[..8].copy_from_slice(&weight.lo.to_le_bytes());
        bytes[8..].copy_from_slice(&weight.hi.to_le_bytes());
        table.fold(&bytes)
    };
    let projected = if weights.len() >= 32768 {
        weights.par_iter().map(project).collect()
    } else {
        weights.iter().map(project).collect()
    };
    (offset, stride, projected)
}

/// Public weight MLE evaluation in Algorithm 4 (`eq:pcs-query-recurrence`).
/// TensorAlgebra's horizontal side stores Y and its vertical side stores Xi.
fn public_evaluation(
    rows: &[[F128; 2]],
    projection: &[F128],
    point: &[F128],
    reference: bool,
) -> F128 {
    debug_assert_eq!(rows.len(), point.len());
    let (active, offset) = active_block(rows, reference);
    let mut w = TensorAlgebra::one();
    for (&[a, b], &y) in rows[..active].iter().zip(point) {
        let mut next = w.clone().scale_vertical(a);
        next += &w.scale_vertical(a + b).scale_horizontal(y);
        w = next;
    }
    // The zero extension belongs to Y's MLE, outside the F2-linear
    // projection. Do not discard or normalize this prefix factor.
    let prefix = point
        .iter()
        .enumerate()
        .skip(active)
        .fold(F128::ONE, |acc, (bit, &y)| {
            acc * if offset >> bit & 1 == 0 {
                F128::ONE + y
            } else {
                y
            }
        });
    prefix * w.fold_vertical(projection)
}

fn terminal(mut high_point: Vec<F128>, value: F128) -> TensorClaim {
    high_point.reverse();
    TensorClaim {
        columns: basis(),
        rows: high_point.into_iter().map(|y| [F128::ONE + y, y]).collect(),
        value,
    }
}

fn direct_queries(queries: &[&TensorClaim]) -> Vec<bool> {
    let basis = basis();
    queries.iter().map(|q| q.columns == basis).collect()
}

enum Combination {
    Direct(F128),
    Projected(Vec<F128>),
}

struct OpeningTerm<'a> {
    query: &'a TensorClaim,
    combination: Combination,
    target: F128,
}

impl OpeningTerm<'_> {
    fn weights(&self, reference: bool) -> (usize, usize, Vec<F128>) {
        match &self.combination {
            Combination::Direct(coefficient) => {
                let (rows, offset, stride) = active_rows(&self.query.rows, reference);
                // Absorb the coefficient into the tensor before expanding it.
                let mut factors = rows.to_vec();
                let weights = if let Some(pair) = factors.last_mut() {
                    pair[0] *= *coefficient;
                    pair[1] *= *coefficient;
                    build_row_weights(&factors, reference)
                } else {
                    vec![*coefficient]
                };
                (offset, stride, weights)
            }
            Combination::Projected(projection) => {
                projected_weights(&self.query.rows, projection, reference)
            }
        }
    }

    fn weight_at(&self, point: &[F128]) -> F128 {
        match &self.combination {
            Combination::Direct(coefficient) => self
                .query
                .rows
                .iter()
                .zip(point)
                .fold(*coefficient, |product, (&[a, b], &y)| {
                    product * (a + (a + b) * y)
                }),
            Combination::Projected(projection) => {
                public_evaluation(&self.query.rows, projection, point, false)
            }
        }
    }
}

fn bind_messages_and_draw<'a, C: Challenger>(
    queries: &[&'a TensorClaim],
    direct: &[bool],
    messages: &[Vec<F128>],
    ch: &mut C,
) -> Result<Vec<OpeningTerm<'a>>, String> {
    debug_assert_eq!(queries.len(), direct.len());
    debug_assert_eq!(
        messages.len(),
        direct.iter().filter(|&&direct| !direct).count()
    );
    let bit_queries = queries.iter().zip(direct).filter(|(_, direct)| !**direct);
    for ((query, _), message) in bit_queries.zip(messages) {
        if dot(&query.columns, message) != query.value {
            return Err("packed opening column scalar mismatch".into());
        }
        ch.observe_f128_slice(message);
    }
    // Every input and every bit-column message is fixed before any draw.
    // Each direct scalar and each coordinate projection has an independent coefficient.
    let direct_count = queries.len() - messages.len();
    let mut coefficients = if direct_count == 0 {
        Vec::new().into_iter()
    } else {
        ch.sample_f128_vec(direct_count).into_iter()
    };
    let mut messages = messages.iter();
    Ok(queries
        .iter()
        .zip(direct)
        .map(|(&query, &direct)| {
            let (combination, target) = if direct {
                let coefficient = coefficients.next().expect("coefficient per direct query");
                (Combination::Direct(coefficient), coefficient * query.value)
            } else {
                let message = messages.next().expect("column message per bit query");
                let projection = ch.sample_f128_vec(128);
                let target = projected_target(message, &projection);
                (Combination::Projected(projection), target)
            };
            OpeningTerm {
                query,
                combination,
                target,
            }
        })
        .collect())
}

/// All groups' commitments must already be bound. Returned terminal claims
/// are in group order and each refers to that group's whole packed vector.
pub fn prove<C: Challenger>(
    groups: &[(&[F128], &[TensorClaim])],
    ch: &mut C,
) -> Result<(Proof, Vec<TensorClaim>), String> {
    prove_impl(groups, reference_enabled()?, false, ch)
}

/// Opt in to batching canonical-column queries directly in the packed domain.
pub fn prove_with_direct<C: Challenger>(
    groups: &[(&[F128], &[TensorClaim])],
    ch: &mut C,
) -> Result<(Proof, Vec<TensorClaim>), String> {
    prove_impl(groups, reference_enabled()?, true, ch)
}

fn prove_impl<C: Challenger>(
    groups: &[(&[F128], &[TensorClaim])],
    reference: bool,
    mixed: bool,
    ch: &mut C,
) -> Result<(Proof, Vec<TensorClaim>), String> {
    if groups
        .iter()
        .any(|(words, _)| !words.len().is_power_of_two())
    {
        return Err("packed opening source length".into());
    }
    let logs: Vec<_> = groups
        .iter()
        .map(|(words, _)| words.len().ilog2() as usize)
        .collect();
    let claims: Vec<_> = groups.iter().map(|(_, claims)| *claims).collect();
    check_shape(&logs, &claims)?;
    let queries: Vec<_> = claims.iter().flat_map(|group| group.iter()).collect();
    let direct = if mixed {
        direct_queries(&queries)
    } else {
        vec![false; queries.len()]
    };
    bind_queries(&logs, &claims, direct.contains(&true), ch);
    let jobs: Vec<_> = groups
        .iter()
        .flat_map(|(words, queries)| queries.iter().map(move |q| (*words, q)))
        .zip(&direct)
        .filter_map(|(job, &direct)| (!direct).then_some(job))
        .collect();
    let paired = match (groups, jobs.as_slice()) {
        ([(words, _)], [(_, first), (_, second)]) if !reference => {
            interleaved_columns(words, first, second)
        }
        _ => None,
    };
    let messages = paired.unwrap_or_else(|| {
        jobs.par_iter()
            .map(|(words, q)| columns(words, &q.rows, reference))
            .collect()
    });
    let terms = bind_messages_and_draw(&queries, &direct, &messages, ch)?;
    let mut ips = Vec::with_capacity(groups.len());
    let mut terminals = Vec::with_capacity(groups.len());
    let mut first = 0;
    for (group, &(words, queries)) in groups.iter().enumerate() {
        let last = first + queries.len();
        let mut combined = vec![F128::ZERO; words.len()];
        let group_terms = &terms[first..last];
        let weights: Vec<_> = group_terms
            .par_iter()
            .map(|term| term.weights(reference))
            .collect();
        for (offset, stride, weights) in weights {
            for (out, value) in combined[offset..].iter_mut().step_by(stride).zip(weights) {
                *out += value;
            }
        }
        let target = group_terms
            .iter()
            .fold(F128::ZERO, |acc, term| acc + term.target);
        // This catches an internal transpose/projection mistake before a
        // proof can leave the prover. The native initial pass is reused by IP.
        let (actual, initial) = inner_product::checked_initial_message_native(words, &combined);
        if actual != target {
            return Err("packed opening projected target mismatch".into());
        }
        ch.observe_label(b"mikros-packed-opening-group-v1");
        ch.observe_bytes(&(group as u64).to_le_bytes());
        let (proof, point) = if reference {
            inner_product::prove_packed(words.to_vec(), combined, ch)
        } else {
            let mut scratch = inner_product::ProverScratch::default();
            scratch.a = words.to_vec();
            scratch.b = combined;
            inner_product::prove_native(&mut scratch, initial, ch)
        };
        terminals.push(terminal(point, proof.final_a));
        ips.push(proof);
        first = last;
    }
    Ok((
        Proof {
            columns: messages,
            ips,
        },
        terminals,
    ))
}

pub fn verify<C: Challenger>(
    group_logs: &[usize],
    claims: &[&[TensorClaim]],
    proof: &Proof,
    ch: &mut C,
) -> Result<Vec<TensorClaim>, String> {
    let count = check_shape(group_logs, claims)?;
    if proof.columns.iter().any(|column| column.len() != 128)
        || proof.ips.len() != group_logs.len()
        || proof
            .ips
            .iter()
            .zip(group_logs)
            .any(|(ip, &log)| ip.rounds.len() != log)
    {
        return Err("packed opening proof shape".into());
    }
    let queries: Vec<_> = claims.iter().flat_map(|group| group.iter()).collect();
    // Both proof formats have canonical lengths derived from the source claims.
    // The distinct transcript labels prevent cross-format replay.
    let direct = if proof.columns.len() == count {
        vec![false; count]
    } else {
        let direct = direct_queries(&queries);
        if proof.columns.len() != direct.iter().filter(|&&direct| !direct).count() {
            return Err("packed opening proof shape".into());
        }
        direct
    };
    bind_queries(group_logs, claims, direct.contains(&true), ch);
    let terms = bind_messages_and_draw(&queries, &direct, &proof.columns, ch)?;
    let mut first = 0;
    let mut terminals = Vec::with_capacity(group_logs.len());
    for (group, queries) in claims.iter().enumerate() {
        let last = first + queries.len();
        let group_terms = &terms[first..last];
        let target = group_terms
            .iter()
            .fold(F128::ZERO, |acc, term| acc + term.target);
        ch.observe_label(b"mikros-packed-opening-group-v1");
        ch.observe_bytes(&(group as u64).to_le_bytes());
        let point = inner_product::verify(&proof.ips[group], target, ch)
            .map_err(|e| format!("packed opening inner product: {e:?}"))?;
        let low_point: Vec<_> = point.iter().rev().copied().collect();
        let public_value = group_terms
            .iter()
            .fold(F128::ZERO, |acc, term| acc + term.weight_at(&low_point));
        if public_value != proof.ips[group].final_b {
            return Err("packed opening public terminal mismatch".into());
        }
        terminals.push(terminal(point, proof.ips[group].final_a));
        first = last;
    }
    Ok(terminals)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_core::challenger::FsChallenger;
    use flock_field::test_rng::Rng;

    fn coordinate_dot(value: F128, weights: &[F128]) -> F128 {
        weights
            .iter()
            .enumerate()
            .fold(F128::ZERO, |sum, (bit, &weight)| {
                let set = if bit < 64 {
                    value.lo >> bit & 1
                } else {
                    value.hi >> (bit - 64) & 1
                };
                if set == 0 { sum } else { sum + weight }
            })
    }

    fn oracle(words: &[F128], q: &TensorClaim) -> F128 {
        words
            .iter()
            .enumerate()
            .fold(F128::ZERO, |acc, (row, &word)| {
                let weight = q
                    .rows
                    .iter()
                    .enumerate()
                    .fold(F128::ONE, |acc, (bit, pair)| acc * pair[row >> bit & 1]);
                acc + weight * coordinate_dot(word, &q.columns)
            })
    }

    fn queries(words: &[F128], rng: &mut Rng) -> Vec<TensorClaim> {
        let log = words.len().ilog2() as usize;
        (0..6)
            .map(|index| {
                let mut rows: Vec<_> = (0..log).map(|_| [rng.f128(), rng.f128()]).collect();
                if log > 0 {
                    rows[log - 1] = match index {
                        0 => [F128::ONE, F128::ZERO],
                        1 => [F128::ZERO, F128::ONE],
                        2 => [F128::ZERO; 2],
                        3 => [F128::new(17, 9); 2],
                        4 => [F128::ZERO, F128::new(23, 42)],
                        _ => rows[log - 1],
                    };
                }
                if log > 1 && index < 2 {
                    rows[log - 2] = [F128::ZERO, F128::ONE];
                }
                if log > 2 {
                    rows[0] = match index {
                        0 => [F128::ONE, F128::ZERO],
                        1 => [F128::ZERO, F128::ONE],
                        4 => [F128::new(7, 11), F128::ZERO],
                        _ => rows[0],
                    };
                }
                if log > 3 && index < 2 {
                    rows[1] = [F128::ZERO, F128::ONE];
                }
                let mut q = TensorClaim {
                    columns: rng.f128_vec(128),
                    rows,
                    value: F128::ZERO,
                };
                q.value = oracle(words, &q);
                q
            })
            .collect()
    }

    #[test]
    fn public_recurrence_matches_independent_coordinate_oracle() {
        let mut rng = Rng::new(0x0F3A_1387);
        for log in [0usize, 1, 3, 6] {
            let words = rng.f128_vec(1 << log);
            for q in queries(&words, &mut rng) {
                let projection = rng.f128_vec(128);
                for point in [
                    vec![F128::ZERO; log],
                    vec![F128::ONE; log],
                    rng.f128_vec(log),
                ] {
                    let expected = (0..1usize << log).fold(F128::ZERO, |sum, index| {
                        let xi = q
                            .rows
                            .iter()
                            .enumerate()
                            .fold(F128::ONE, |p, (bit, pair)| p * pair[index >> bit & 1]);
                        let y = point.iter().enumerate().fold(F128::ONE, |p, (bit, &y)| {
                            p * if index >> bit & 1 == 0 {
                                F128::ONE + y
                            } else {
                                y
                            }
                        });
                        sum + y * coordinate_dot(xi, &projection)
                    });
                    assert_eq!(
                        public_evaluation(&q.rows, &projection, &point, true),
                        expected
                    );
                    assert_eq!(
                        public_evaluation(&q.rows, &projection, &point, false),
                        expected
                    );
                }
            }
        }
    }

    #[test]
    fn batched_opening_preserves_reference_proof_and_authenticates_full_oracles() {
        let mut rng = Rng::new(0xE231_A901);
        for logs in [[0usize, 2], [5, 8]] {
            let words: Vec<_> = logs.iter().map(|&log| rng.f128_vec(1 << log)).collect();
            let queries: Vec<_> = words.iter().map(|words| queries(words, &mut rng)).collect();
            let groups: Vec<_> = words
                .iter()
                .zip(&queries)
                .map(|(words, queries)| (words.as_slice(), queries.as_slice()))
                .collect();
            let claims: Vec<_> = queries.iter().map(Vec::as_slice).collect();
            let mut rc = FsChallenger::new(b"packed-opening-test");
            let mut pc = FsChallenger::new(b"packed-opening-test");
            let (reference, rt) = prove_impl(&groups, true, false, &mut rc).unwrap();
            let (proof, terminal) = prove_impl(&groups, false, false, &mut pc).unwrap();
            assert_eq!(proof, reference);
            assert_eq!(terminal, rt);
            let mut vc = FsChallenger::new(b"packed-opening-test");
            assert_eq!(verify(&logs, &claims, &proof, &mut vc).unwrap(), terminal);
            for (words, q) in words.iter().zip(&terminal) {
                assert_eq!(oracle(words, q), q.value);
            }
            let next = pc.sample_f128();
            assert_eq!(next, rc.sample_f128());
            assert_eq!(next, vc.sample_f128());

            let rejects = |bad: &Proof| {
                assert!(
                    verify(
                        &logs,
                        &claims,
                        bad,
                        &mut FsChallenger::new(b"packed-opening-test")
                    )
                    .is_err()
                )
            };
            let mut bad = proof.clone();
            bad.columns[0][0] += F128::ONE;
            rejects(&bad);
            // Preserve the advertised scalar by compensating in another
            // column: the independent projection and IP must still reject.
            let mut bad = proof.clone();
            let q = &queries[0][0];
            bad.columns[0][0] += q.columns[1];
            bad.columns[0][1] += q.columns[0];
            rejects(&bad);
            let mut bad = proof.clone();
            bad.ips[0].final_a += F128::ONE;
            rejects(&bad);
            let mut bad = proof.clone();
            bad.ips[1].rounds[0][0] += F128::ONE;
            rejects(&bad);
            let mut bad = proof.clone();
            bad.columns[0].pop();
            rejects(&bad);
            let mut bad = proof.clone();
            bad.ips.pop();
            rejects(&bad);
            let mut bad = proof;
            bad.ips[0].rounds.push([F128::ZERO; 2]);
            rejects(&bad);
        }
    }

    #[test]
    fn direct_and_bit_claims_share_one_inner_product_per_group() {
        let mut rng = Rng::new(0x90A8_174A);
        let words = rng.f128_vec(128);
        let mut mixed = queries(&words, &mut rng);
        for index in [0, 2, 3, 4] {
            mixed[index].columns = basis();
            mixed[index].value = oracle(&words, &mixed[index]);
        }
        let scalar = [rng.f128()];
        let direct = [TensorClaim {
            columns: basis(),
            rows: vec![],
            value: scalar[0],
        }];
        let bit_only = queries(&words, &mut rng);
        let groups = [
            (scalar.as_slice(), direct.as_slice()),
            (words.as_slice(), mixed.as_slice()),
            (words.as_slice(), bit_only.as_slice()),
        ];
        let label = b"packed-mixed-opening";
        let mut prover = FsChallenger::new(label);
        let (proof, terminals) = prove_with_direct(&groups, &mut prover).unwrap();
        assert_eq!(proof.columns.len(), 2 + bit_only.len());
        assert_eq!(proof.ips.len(), groups.len());
        let mut verifier = FsChallenger::new(label);
        let logs = [0, 7, 7];
        let claims = [direct.as_slice(), mixed.as_slice(), bit_only.as_slice()];
        assert_eq!(
            verify(&logs, &claims, &proof, &mut verifier).unwrap(),
            terminals
        );
        assert_eq!(prover.sample_f128(), verifier.sample_f128());
        for ((words, _), terminal) in groups.iter().zip(&terminals) {
            assert_eq!(oracle(words, terminal), terminal.value);
        }

        // The two scalars preserve their sum, but each receives a fresh coefficient.
        let mut bad_claims = mixed.clone();
        bad_claims[0].value += F128::ONE;
        bad_claims[2].value += F128::ONE;
        let wrong = [
            direct.as_slice(),
            bad_claims.as_slice(),
            bit_only.as_slice(),
        ];
        assert!(verify(&logs, &wrong, &proof, &mut FsChallenger::new(label)).is_err());
        let bad_group = [(words.as_slice(), bad_claims.as_slice())];
        assert!(prove_with_direct(&bad_group, &mut FsChallenger::new(label)).is_err());

        let mut bad_proof = proof.clone();
        bad_proof.columns[0][0] += mixed[1].columns[1];
        bad_proof.columns[0][1] += mixed[1].columns[0];
        assert!(verify(&logs, &claims, &bad_proof, &mut FsChallenger::new(label)).is_err());
        let mut bad_proof = proof.clone();
        bad_proof.columns.pop();
        assert!(verify(&logs, &claims, &bad_proof, &mut FsChallenger::new(label)).is_err());

        // Historical full-column proofs for the same inputs still replay in v1.
        let (legacy, legacy_terms) = prove(&groups, &mut FsChallenger::new(label)).unwrap();
        assert_eq!(legacy.columns.len(), 1 + mixed.len() + bit_only.len());
        assert_eq!(
            verify(&logs, &claims, &legacy, &mut FsChallenger::new(label)).unwrap(),
            legacy_terms
        );
        let wrong_v1 = Proof {
            columns: legacy.columns,
            ips: proof.ips,
        };
        let wrong_v2 = Proof {
            columns: proof.columns,
            ips: legacy.ips,
        };
        for mixed_versions in [wrong_v1, wrong_v2] {
            assert!(
                verify(
                    &logs,
                    &claims,
                    &mixed_versions,
                    &mut FsChallenger::new(label)
                )
                .is_err()
            );
        }
    }

    #[test]
    fn complementary_column_pairs_preserve_mixed_proof_and_transcript() {
        let mut rng = Rng::new(0xC31C_FE17);
        let words = rng.f128_vec(1 << 11);
        let suffix: Vec<_> = (0..10).map(|_| [rng.f128(), rng.f128()]).collect();
        let mut terms: Vec<_> = [F128::ONE, F128::ZERO]
            .into_iter()
            .map(|bit| {
                let mut rows = vec![[F128::ONE + bit, bit]];
                rows.extend_from_slice(&suffix);
                TensorClaim {
                    columns: rng.f128_vec(128),
                    rows,
                    value: F128::ZERO,
                }
            })
            .collect();
        let mut direct = terms[0].clone();
        direct.columns = basis();
        terms.insert(1, direct);
        for term in &mut terms {
            term.value = oracle(&words, term);
        }
        let groups = [(words.as_slice(), terms.as_slice())];
        let mut reference = FsChallenger::new(b"packed-interleaved-columns");
        let mut prover = FsChallenger::new(b"packed-interleaved-columns");
        let expected = prove_impl(&groups, true, true, &mut reference).unwrap();
        let actual = prove_impl(&groups, false, true, &mut prover).unwrap();
        assert_eq!(actual, expected);
        assert_eq!(prover.sample_f128(), reference.sample_f128());
    }

    #[test]
    fn malformed_groups_and_false_scalar_are_rejected() {
        let mut rng = Rng::new(0xA031);
        let words = rng.f128_vec(8);
        let mut claims = queries(&words, &mut rng);
        claims[0].value += F128::ONE;
        assert!(prove(&[(&words, &claims)], &mut FsChallenger::new(b"bad")).is_err());
        claims[0].value += F128::ONE;
        claims[0].columns.pop();
        assert!(prove(&[(&words, &claims)], &mut FsChallenger::new(b"bad")).is_err());
        assert!(prove(&[], &mut FsChallenger::new(b"bad")).is_err());
        assert!(prove(&[(&words[..7], &claims)], &mut FsChallenger::new(b"bad")).is_err());
    }
}
