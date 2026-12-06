//! F128 FRI transport for the sparse lookup's committed carriers.
//!
//! Numeric entry queries are converted using public packing geometry. All
//! queries on a carrier reduce to one canonical packed-word opening. Callers
//! bind the trusted static and online read commitments before the enclosing
//! lookup samples its challenges.

#[path = "../e2e_plonk_fri/pcs.rs"]
#[allow(dead_code)]
mod pcs;

use flock_core::{challenger::Challenger, pcs::functional::TensorClaim};
use flock_field::F128;
use mikros::pcs::pack::{packed_opening, packed_sources};
use serde::{Deserialize, Serialize};

pub use pcs::{Cache, Commitment};

pub struct Source {
    inner: pcs::Source,
    vk: VerifierKey,
}

#[derive(Clone)]
pub struct VerifierKey {
    layout: packed_sources::Layout,
    inner: pcs::VerifierKey,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Proof {
    pub opening: packed_opening::Proof,
    pub fri: Vec<u8>,
}

impl Source {
    pub fn new(layout: packed_sources::Layout, seed: u64) -> Result<Self, String> {
        let inner = pcs::Source::new(layout.word_len(), seed)?;
        let vk = VerifierKey {
            layout,
            inner: inner.verifier_key().clone(),
        };
        Ok(Self { inner, vk })
    }

    pub fn verifier_key(&self) -> &VerifierKey {
        &self.vk
    }

    pub fn commit(&self, words: &[F128]) -> Result<(Commitment, Cache), String> {
        self.inner.commit(words)
    }

    pub fn prove<C: Challenger>(
        &self,
        words: &[F128],
        commitment: &Commitment,
        cache: Cache,
        claims: &[packed_sources::Claim],
        ch: &mut C,
    ) -> Result<Proof, String> {
        let queries = self.vk.layout.tensor_claims(claims)?;
        self.prove_tensor(words, commitment, cache, &queries, ch)
    }

    /// The witness can already have tensor claims rather than numeric columns.
    pub fn prove_tensor<C: Challenger>(
        &self,
        words: &[F128],
        commitment: &Commitment,
        cache: Cache,
        claims: &[TensorClaim],
        ch: &mut C,
    ) -> Result<Proof, String> {
        if words.len() != self.vk.layout.word_len() {
            return Err("sparse FRI carrier length mismatch".into());
        }
        self.vk.bind_commitment(commitment, ch)?;
        let (opening, terminals) = packed_opening::prove_with_direct(&[(words, claims)], ch)?;
        let [terminal] = terminals.as_slice() else {
            return Err("sparse FRI expected one carrier terminal".into());
        };
        let fri = self.inner.open(commitment, terminal, cache)?;
        ch.observe_label(b"mikros-sparse-fri-carrier-opening-v1");
        ch.observe_bytes(&fri);
        Ok(Proof { opening, fri })
    }
}

impl VerifierKey {
    pub fn layout(&self) -> &packed_sources::Layout {
        &self.layout
    }

    pub fn parameter_profile(&self) -> serde_json::Value {
        self.inner.parameter_profile()
    }

    /// Bind the carrier geometry and root before a caller's lookup challenges.
    /// At opening time the same data is bound again in the carrier domain.
    pub fn bind_commitment<C: Challenger>(
        &self,
        commitment: &Commitment,
        ch: &mut C,
    ) -> Result<(), String> {
        if commitment.words() != self.layout.word_len() {
            return Err("sparse FRI commitment length mismatch".into());
        }
        let layout = bincode::serialize(&self.layout).map_err(|e| e.to_string())?;
        let commitment = bincode::serialize(commitment).map_err(|e| e.to_string())?;
        ch.observe_label(b"mikros-sparse-fri-carrier-v1");
        ch.observe_bytes(&layout);
        ch.observe_bytes(&self.inner.parameter_digest());
        ch.observe_bytes(&commitment);
        Ok(())
    }

    pub fn verify<C: Challenger>(
        &self,
        commitment: &Commitment,
        claims: &[packed_sources::Claim],
        proof: &Proof,
        ch: &mut C,
    ) -> Result<(), String> {
        let queries = self.layout.tensor_claims(claims)?;
        self.verify_tensor(commitment, &queries, proof, ch)
    }

    pub fn verify_tensor<C: Challenger>(
        &self,
        commitment: &Commitment,
        claims: &[TensorClaim],
        proof: &Proof,
        ch: &mut C,
    ) -> Result<(), String> {
        self.bind_commitment(commitment, ch)?;
        let terminals =
            packed_opening::verify(&[self.layout.log_words()], &[claims], &proof.opening, ch)?;
        let [terminal] = terminals.as_slice() else {
            return Err("sparse FRI expected one carrier terminal".into());
        };
        pcs::verify(&self.inner, commitment, terminal, &proof.fri)?;
        ch.observe_label(b"mikros-sparse-fri-carrier-opening-v1");
        ch.observe_bytes(&proof.fri);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flock_core::challenger::FsChallenger;

    #[test]
    fn mixed_width_carrier_roundtrip_and_tamper_rejection() {
        let columns = [
            packed_sources::Column {
                width: 8,
                values: (0..16).map(|i| F128::new(3 * i + 1, 0)).collect(),
            },
            packed_sources::Column {
                width: 128,
                values: (0..16).map(|i| F128::new(7 * i + 2, 5 * i + 5)).collect(),
            },
        ];
        let layout = packed_sources::Layout::new(&[(16, 8), (16, 128)]).unwrap();
        let words = layout.pack(&columns).unwrap();
        let claims: Vec<_> = columns
            .iter()
            .enumerate()
            .map(|(column, c)| {
                let point: Vec<_> = (0..4).map(|i| F128::new(13 + i, 7 * i)).collect();
                let value = c
                    .values
                    .iter()
                    .enumerate()
                    .fold(F128::ZERO, |sum, (j, &x)| {
                        let weight = point.iter().enumerate().fold(x, |acc, (bit, &r)| {
                            acc * if j >> bit & 1 == 0 { F128::ONE + r } else { r }
                        });
                        sum + weight
                    });
                packed_sources::Claim {
                    column,
                    point,
                    value,
                }
            })
            .collect();
        let source = Source::new(layout.clone(), 0).unwrap();
        let (commitment, cache) = source.commit(&words).unwrap();
        let fs = || FsChallenger::new(b"packed-sparse-fri-test");
        let mut prover = fs();
        let proof = source
            .prove(&words, &commitment, cache, &claims, &mut prover)
            .unwrap();
        assert_eq!(proof.opening.ips.len(), 1);
        assert_eq!(proof.opening.columns.len(), 1);
        let vk = source.verifier_key();
        let mut verifier = fs();
        vk.verify(&commitment, &claims, &proof, &mut verifier)
            .unwrap();
        assert_eq!(prover.sample_f128(), verifier.sample_f128());

        let mut wrong_queries = claims.clone();
        wrong_queries[0].value += F128::ONE;
        assert!(
            vk.verify(&commitment, &wrong_queries, &proof, &mut fs())
                .is_err()
        );
        let mut wrong_proof = proof.clone();
        wrong_proof.fri[0] ^= 1;
        assert!(
            vk.verify(&commitment, &claims, &wrong_proof, &mut fs())
                .is_err()
        );
        let mut other_words = words;
        other_words[0] += F128::ONE;
        let (other_commitment, _) = source.commit(&other_words).unwrap();
        assert!(
            vk.verify(&other_commitment, &claims, &proof, &mut fs())
                .is_err()
        );
        let other_layout = packed_sources::Layout::new(&[(16, 16), (16, 128)]).unwrap();
        let other_vk = VerifierKey {
            layout: other_layout,
            inner: vk.inner.clone(),
        };
        assert!(
            other_vk
                .verify(&commitment, &claims, &proof, &mut fs())
                .is_err()
        );
    }
}
