//! Preserve the original cubic messages while factoring equality internally.
use crate::{
    product_tree::{CompactLayer, Tree},
    profile::{Timings, elapsed},
    sumcheck::{LayerProof, LeafClaim, TreeProof},
};
use flock_core::zerocheck::univariate_skip::SplitEqGhash;
use flock_field::{F128, F256Unreduced};
use flock_transcript::challenger::Challenger;
use rayon::prelude::*;
use std::{mem::swap, time::Instant};

#[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
mod aarch64;

pub(crate) struct FoldScratch<const N: usize> {
    cur: [[Vec<F128>; 2]; N],
    next: [[Vec<F128>; 2]; N],
    reclaimed: Option<[Vec<F128>; N]>,
    in_place: bool,
}

impl<const N: usize> FoldScratch<N> {
    fn allocate(capacity: usize, take: impl Fn(usize) -> Vec<F128>) -> Self {
        let buffers = || std::array::from_fn(|_| std::array::from_fn(|_| take(capacity)));
        Self {
            cur: buffers(),
            next: buffers(),
            reclaimed: None,
            in_place: false,
        }
    }

    /// The final weighted layer needs the same fold capacity as the extension
    /// GKR tree. Earlier weighted layers write smaller prefixes of these buffers.
    pub(crate) fn for_tree(log_len: usize) -> Self {
        let capacity = fold_capacity(log_len);
        if cfg!(all(target_arch = "aarch64", target_feature = "aes"))
            && log_len >= 15
            && rayon::current_num_threads() == 1
        {
            Self {
                cur: std::array::from_fn(|_| {
                    std::array::from_fn(|_| flock_core::alloc_zeroed_vec(capacity))
                }),
                next: std::array::from_fn(|_| [Vec::new(), Vec::new()]),
                reclaimed: None,
                in_place: true,
            }
        } else {
            Self::allocate(capacity, flock_core::alloc_zeroed_vec)
        }
    }

    /// Use the previous dense layer for both fold lanes. The first GKR
    /// layer has no sumcheck variables and needs no scratch allocation.
    pub(crate) fn for_reclaimed_tree() -> Self {
        Self {
            cur: std::array::from_fn(|_| [Vec::new(), Vec::new()]),
            next: std::array::from_fn(|_| [Vec::new(), Vec::new()]),
            reclaimed: Some(std::array::from_fn(|_| Vec::new())),
            in_place: true,
        }
    }

    fn recycle(self) {
        for buffer in self.cur.into_iter().chain(self.next).flatten() {
            flock_core::scratch::give_f128(buffer);
        }
    }
}

fn fold_slices<'a, const N: usize>(
    cur: &'a mut [[Vec<F128>; 2]; N],
    reclaimed: &'a mut Option<[Vec<F128>; N]>,
    side: usize,
) -> [&'a mut [F128]; 2] {
    if let Some(storage) = reclaimed {
        let buffer = &mut storage[side];
        let half = buffer.len() / 2;
        let (a, b) = buffer.split_at_mut(half);
        [a, b]
    } else {
        let [a, b] = &mut cur[side];
        [a, b]
    }
}

fn fold_capacity(log_len: usize) -> usize {
    if log_len > 1 { 1 << (log_len - 2) } else { 0 }
}

#[derive(Clone, Copy)]
enum Input<'a> {
    Interleaved(&'a [F128]),
    Separate(&'a [F128], &'a [F128]),
    Compact(CompactLayer<'a>),
}
impl Input<'_> {
    fn len(self) -> usize {
        match self {
            Self::Interleaved(x) => x.len() / 2,
            Self::Separate(a, _) => a.len(),
            Self::Compact(x) => x.len() / 2,
        }
    }
    #[inline]
    fn at(self, i: usize) -> (F128, F128) {
        match self {
            Self::Interleaved(x) => (x[2 * i], x[2 * i + 1]),
            Self::Separate(a, b) => (a[i], b[i]),
            Self::Compact(x) => {
                let mut pair = [F128::ZERO; 2];
                x.read(2 * i, &mut pair);
                (pair[0], pair[1])
            }
        }
    }
}

#[derive(Clone, Copy)]
struct ConstantTail {
    start: usize,
    a: F128,
    b: F128,
}

impl ConstantTail {
    fn detect(input: Input<'_>) -> Option<Self> {
        let len = input.len();
        if len < 1 << 16 {
            return None;
        }
        let (a, b) = input.at(len - 1);
        let count = match input {
            Input::Interleaved(values) => values
                .chunks_exact(2)
                .rev()
                .take_while(|value| value[0] == a && value[1] == b)
                .count(),
            Input::Separate(left, right) => left
                .iter()
                .zip(right)
                .rev()
                .take_while(|(l, r)| **l == a && **r == b)
                .count(),
            Input::Compact(_) => return None,
        };
        (count >= 1024).then_some(Self {
            start: len - count,
            a,
            b,
        })
    }

    fn folded(mut self) -> Self {
        // Only a pair with both children in the tail remains constant.
        self.start = self.start.div_ceil(2);
        self
    }

    fn message<const RECOVER_ONE: bool>(self) -> [F128; 3] {
        // The low equality tensor sums to one. A constant pair has equal
        // endpoints and vanishing leading quadratic coefficient.
        let product = self.a * self.b;
        [
            product,
            if RECOVER_ONE { F128::ZERO } else { product },
            F128::ZERO,
        ]
    }
}

fn eq(point: &[F128]) -> SplitEqGhash {
    SplitEqGhash::with_n_hi(point, point.len() / 2)
}
fn add(a: [F128; 3], b: [F128; 3]) -> [F128; 3] {
    std::array::from_fn(|i| a[i] + b[i])
}

#[derive(Clone, Copy)]
enum DenseInput<'a> {
    Interleaved(&'a [F128]),
    Separate(&'a [F128], &'a [F128]),
}
impl DenseInput<'_> {
    #[inline]
    fn at(self, i: usize) -> (F128, F128) {
        match self {
            Self::Interleaved(x) => (x[2 * i], x[2 * i + 1]),
            Self::Separate(a, b) => (a[i], b[i]),
        }
    }
}
#[inline(never)]
fn compact_block_message<const RECOVER_ONE: bool>(
    src: CompactLayer<'_>,
    start: usize,
    weights: &[F128],
) -> [F128; 3] {
    let mut values = [F128::ZERO; 1024];
    let mut result = [F128::ZERO; 3];
    for (block, w) in weights.chunks(256).enumerate() {
        let out = &mut values[..4 * w.len()];
        src.read(4 * (start + block * 256), out);
        result = add(
            result,
            dense_block_message::<RECOVER_ONE>(DenseInput::Interleaved(out), 0, w),
        );
    }
    result
}
fn block_message<const RECOVER_ONE: bool>(
    input: Input<'_>,
    start: usize,
    weights: &[F128],
) -> [F128; 3] {
    match input {
        Input::Interleaved(x) => {
            dense_block_message::<RECOVER_ONE>(DenseInput::Interleaved(x), start, weights)
        }
        Input::Separate(a, b) => {
            dense_block_message::<RECOVER_ONE>(DenseInput::Separate(a, b), start, weights)
        }
        Input::Compact(src) => compact_block_message::<RECOVER_ONE>(src, start, weights),
    }
}
fn dense_block_message<const RECOVER_ONE: bool>(
    input: DenseInput<'_>,
    start: usize,
    weights: &[F128],
) -> [F128; 3] {
    #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
    if weights.len() >= 8 {
        return aarch64::message::<RECOVER_ONE>(input, start, weights);
    }
    let mut sums = [F256Unreduced::ZERO; 3];
    #[allow(unused_mut)] // advanced by the cfg-gated four-lane kernel
    let mut cursor = 0;
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "vpclmulqdq"
    ))]
    {
        use flock_field::gf2_128::x86_64::{WideGhashX4, f128x4_loadu, f128x4_set, ghash_mul_x4};
        use std::arch::x86_64::_mm512_xor_si512;
        // SAFETY: all intrinsics are compile-time feature gated. The loop
        // reads four in-range pairs and four weights; no lanes are padded.
        unsafe {
            let mut accum = [WideGhashX4::zero(); 3];
            while cursor + 4 <= weights.len() {
                let lo: [(F128, F128); 4] =
                    std::array::from_fn(|j| input.at(2 * (start + cursor + j)));
                let hi: [(F128, F128); 4] =
                    std::array::from_fn(|j| input.at(2 * (start + cursor + j) + 1));
                let a0 = f128x4_set(lo[0].0, lo[1].0, lo[2].0, lo[3].0);
                let b0 = f128x4_set(lo[0].1, lo[1].1, lo[2].1, lo[3].1);
                let a1 = f128x4_set(hi[0].0, hi[1].0, hi[2].0, hi[3].0);
                let b1 = f128x4_set(hi[0].1, hi[1].1, hi[2].1, hi[3].1);
                let w = f128x4_loadu(weights.as_ptr().add(cursor));
                accum[0].mul_acc(ghash_mul_x4(a0, b0), w);
                if !RECOVER_ONE {
                    accum[1].mul_acc(ghash_mul_x4(a1, b1), w);
                }
                accum[2].mul_acc(
                    ghash_mul_x4(_mm512_xor_si512(a0, a1), _mm512_xor_si512(b0, b1)),
                    w,
                );
                cursor += 4;
            }
            for k in 0..3 {
                sums[k] ^= accum[k].fold();
            }
        }
    }
    for (j, &weight) in weights.iter().enumerate().skip(cursor) {
        let (a0, b0) = input.at(2 * (start + j));
        let (a1, b1) = input.at(2 * (start + j) + 1);
        sums[0] ^= (a0 * b0).mul_unreduced(weight);
        if !RECOVER_ONE {
            sums[1] ^= (a1 * b1).mul_unreduced(weight);
        }
        sums[2] ^= ((a0 + a1) * (b0 + b1)).mul_unreduced(weight);
    }
    sums.map(F256Unreduced::reduce)
}
fn message<const RECOVER_ONE: bool>(
    input: Input<'_>,
    weights: &SplitEqGhash,
    tail: Option<ConstantTail>,
) -> [F128; 3] {
    assert_eq!(input.len() / 2, weights.lo.len() * weights.hi.len());
    let compute = |hi: usize| {
        let start = hi * weights.lo.len();
        let block = match tail {
            Some(tail) if 2 * start >= tail.start => tail.message::<RECOVER_ONE>(),
            _ => block_message::<RECOVER_ONE>(input, start, &weights.lo),
        };
        block.map(|x| x * weights.hi[hi])
    };
    if input.len() < 1 << 15 {
        (0..weights.hi.len())
            .map(compute)
            .fold([F128::ZERO; 3], add)
    } else {
        (0..weights.hi.len())
            .into_par_iter()
            .map(compute)
            .reduce(|| [F128::ZERO; 3], add)
    }
}

#[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
fn message_infinity(
    input: Input<'_>,
    weights: &SplitEqGhash,
    tail: Option<ConstantTail>,
) -> F128 {
    let dense = match input {
        Input::Interleaved(children) => DenseInput::Interleaved(children),
        Input::Separate(a, b) => DenseInput::Separate(a, b),
        Input::Compact(_) => unreachable!("this reduction uses dense inputs"),
    };
    let chunk = weights.lo.len();
    assert_eq!(input.len(), 2 * chunk * weights.hi.len());
    weights
        .hi
        .iter()
        .enumerate()
        .fold(F128::ZERO, |sum, (hi, &weight)| {
            let start = 2 * hi * chunk;
            if tail.is_some_and(|tail| start >= tail.start) {
                return sum;
            }
            sum + weight * aarch64::message_infinity(
                dense,
                start / 2,
                &weights.lo,
            )
        })
}

fn fold_block(input: Input<'_>, base: usize, a: &mut [F128], b: &mut [F128], r: F128) {
    match input {
        Input::Separate(x, y) => {
            flock_field::f128_slice::fold_pairs(x, base, a, r);
            flock_field::f128_slice::fold_pairs(y, base, b, r);
        }
        Input::Interleaved(src) => crate::kernels::fold_interleaved(src, base, a, b, r),
        Input::Compact(src) => {
            let mut values = [F128::ZERO; 1024];
            for (block, (a, b)) in a.chunks_mut(256).zip(b.chunks_mut(256)).enumerate() {
                let out = &mut values[..4 * a.len()];
                src.read(4 * (base + block * 256), out);
                crate::kernels::fold_interleaved(out, 0, a, b, r);
            }
        }
    }
}
fn fold_message(
    input: Input<'_>,
    a: &mut [F128],
    b: &mut [F128],
    r: F128,
    next: Option<&SplitEqGhash>,
) -> Option<[F128; 3]> {
    assert_eq!(input.len() / 2, a.len());
    assert_eq!(a.len(), b.len());
    if let Some(weights) = next {
        let chunk = 2 * weights.lo.len();
        assert_eq!(a.len(), chunk * weights.hi.len());
        let compute = |(hi, (a, b)): (usize, (&mut [F128], &mut [F128]))| {
            fold_block(input, hi * chunk, a, b, r);
            block_message::<false>(Input::Separate(a, b), 0, &weights.lo)
                .map(|x| x * weights.hi[hi])
        };
        let result = if input.len() < 1 << 15 {
            a.chunks_mut(chunk)
                .zip(b.chunks_mut(chunk))
                .enumerate()
                .map(compute)
                .fold([F128::ZERO; 3], add)
        } else {
            a.par_chunks_mut(chunk)
                .zip(b.par_chunks_mut(chunk))
                .enumerate()
                .map(compute)
                .reduce(|| [F128::ZERO; 3], add)
        };
        Some(result)
    } else {
        fold_block(input, 0, a, b, r);
        None
    }
}

/// The same work partition and outer equality factors as `fold_message`, with
/// each block consuming folded values without rereading its output arrays.
fn fold_message_register<const RECOVER_ONE: bool>(
    input: Input<'_>,
    a: &mut [F128],
    b: &mut [F128],
    r: F128,
    next: Option<&SplitEqGhash>,
    tail: Option<ConstantTail>,
) -> Option<[F128; 3]> {
    assert_eq!(input.len() / 2, a.len());
    assert_eq!(a.len(), b.len());
    let Some(weights) = next else {
        return fold_message(input, a, b, r, None);
    };
    let chunk = 2 * weights.lo.len();
    assert_eq!(a.len(), chunk * weights.hi.len());
    let compute = |(hi, (a, b)): (usize, (&mut [F128], &mut [F128]))| {
        let start = hi * chunk;
        let block = match tail {
            Some(tail) if 2 * start >= tail.start => {
                a.fill(tail.a);
                b.fill(tail.b);
                tail.message::<RECOVER_ONE>()
            }
            _ => fold_message_register_block::<RECOVER_ONE>(input, start, a, b, r, &weights.lo),
        };
        block.map(|x| x * weights.hi[hi])
    };
    Some(if input.len() < 1 << 15 {
        a.chunks_mut(chunk)
            .zip(b.chunks_mut(chunk))
            .enumerate()
            .map(compute)
            .fold([F128::ZERO; 3], add)
    } else {
        a.par_chunks_mut(chunk)
            .zip(b.par_chunks_mut(chunk))
            .enumerate()
            .map(compute)
            .reduce(|| [F128::ZERO; 3], add)
    })
}

#[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
fn fold_owned<const RECOVER_ONE: bool>(
    [a, b]: [&mut [F128]; 2],
    len: usize,
    challenge: F128,
    next: Option<&SplitEqGhash>,
    tail: Option<ConstantTail>,
) -> Option<[F128; 3]> {
    let a = &mut a[..len];
    let b = &mut b[..len];
    let Some(weights) = next else {
        // Only the last binding has no following message.
        let [x, y]: &mut [F128; 2] = a.try_into().unwrap();
        *x += challenge * (*x + *y);
        let [x, y]: &mut [F128; 2] = b.try_into().unwrap();
        *x += challenge * (*x + *y);
        return None;
    };
    let chunk = 2 * weights.lo.len();
    assert_eq!(a.len() / 2, chunk * weights.hi.len());
    let mut sum = [F128::ZERO; 3];
    for (hi, &weight) in weights.hi.iter().enumerate() {
        let start = hi * chunk;
        let block = match tail {
            Some(tail) if 2 * start >= tail.start => {
                a[start..start + chunk].fill(tail.a);
                b[start..start + chunk].fill(tail.b);
                tail.message::<RECOVER_ONE>()
            }
            _ => aarch64::fold_in_place::<RECOVER_ONE>(a, b, start, challenge, &weights.lo),
        };
        sum = add(sum, block.map(|x| x * weight));
    }
    Some(sum)
}

#[cfg(not(all(target_arch = "aarch64", target_feature = "aes")))]
fn fold_owned<const RECOVER_ONE: bool>(
    _inputs: [&mut [F128]; 2],
    _len: usize,
    _challenge: F128,
    _next: Option<&SplitEqGhash>,
    _tail: Option<ConstantTail>,
) -> Option<[F128; 3]> {
    unreachable!("single-buffer scratch is only built for the AArch64 prover")
}

fn fold_message_register_block<const RECOVER_ONE: bool>(
    input: Input<'_>,
    base: usize,
    a: &mut [F128],
    b: &mut [F128],
    r: F128,
    weights: &[F128],
) -> [F128; 3] {
    assert_eq!(a.len(), b.len());
    assert_eq!(a.len() % 2, 0);
    assert_eq!(a.len() / 2, weights.len());
    assert!(base <= input.len() / 2 && a.len() <= input.len() / 2 - base);
    #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
    if weights.len() >= 8 {
        let dense = match input {
            Input::Separate(x, y) => Some(DenseInput::Separate(x, y)),
            Input::Interleaved(x) => Some(DenseInput::Interleaved(x)),
            Input::Compact(_) => None,
        };
        if let Some(dense) = dense {
            return aarch64::fold::<RECOVER_ONE>(dense, base, a, b, r, weights);
        }
    }
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "vpclmulqdq",
        target_feature = "pclmulqdq",
        target_feature = "sse4.1"
    ))]
    // SAFETY: the feature gate covers the complete GHASH/fold backend. Slice
    // bounds and exclusive output borrows are preserved by native::block.
    unsafe {
        native::block::<RECOVER_ONE>(input, base, a, b, r, weights)
    }
    #[cfg(not(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "vpclmulqdq",
        target_feature = "pclmulqdq",
        target_feature = "sse4.1"
    )))]
    {
        fold_block(input, base, a, b, r);
        dense_block_message::<RECOVER_ONE>(DenseInput::Separate(a, b), 0, weights)
    }
}

#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "vpclmulqdq",
    target_feature = "pclmulqdq",
    target_feature = "sse4.1"
))]
mod native {
    use super::{F128, F256Unreduced, Input};
    use flock_field::gf2_128::x86_64::{WideGhashX4, f128x4_loadu, f128x4_set, ghash_mul_x4};
    use std::arch::x86_64::{
        __m512i, _mm512_permutex2var_epi64, _mm512_set_epi64, _mm512_shuffle_i32x4,
        _mm512_storeu_si512, _mm512_xor_si512,
    };

    struct Accumulator {
        wide: [WideGhashX4; 3],
        tail: [F256Unreduced; 3],
    }

    #[inline]
    #[target_feature(enable = "avx512f,avx512bw,vpclmulqdq,pclmulqdq,sse4.1")]
    unsafe fn separate(lo: __m512i, hi: __m512i) -> (__m512i, __m512i) {
        let even = _mm512_set_epi64(13, 12, 9, 8, 5, 4, 1, 0);
        let odd = _mm512_set_epi64(15, 14, 11, 10, 7, 6, 3, 2);
        (
            _mm512_permutex2var_epi64(lo, even, hi),
            _mm512_permutex2var_epi64(lo, odd, hi),
        )
    }

    /// Fold eight adjacent values of one source into four output lanes.
    #[inline]
    #[target_feature(enable = "avx512f,avx512bw,vpclmulqdq,pclmulqdq,sse4.1")]
    unsafe fn fold_eight(source: *const F128, r: __m512i) -> __m512i {
        // SAFETY: caller supplies eight readable F128 and the required ISA.
        unsafe {
            let (even, odd) = separate(f128x4_loadu(source), f128x4_loadu(source.add(4)));
            _mm512_xor_si512(even, ghash_mul_x4(r, _mm512_xor_si512(even, odd)))
        }
    }

    /// Fold [a0,b0,a1,b1,a2,b2,a3,b3] to [a0',b0',a1',b1'].
    #[inline]
    #[target_feature(enable = "avx512f,avx512bw,vpclmulqdq,pclmulqdq,sse4.1")]
    unsafe fn fold_interleaved_eight(source: *const F128, r: __m512i) -> __m512i {
        // SAFETY: caller supplies eight readable F128. Immediate shuffles
        // select whole 128-bit field elements, preserving their GHASH limbs.
        unsafe {
            let lo = f128x4_loadu(source);
            let hi = f128x4_loadu(source.add(4));
            let even = _mm512_shuffle_i32x4::<0x44>(lo, hi);
            let odd = _mm512_shuffle_i32x4::<0xee>(lo, hi);
            _mm512_xor_si512(even, ghash_mul_x4(r, _mm512_xor_si512(even, odd)))
        }
    }

    /// Consume an exact dense window; each weight covers four inputs of A
    /// and B and two outputs of each. INTERLEAVED is compile-time dispatch.
    #[inline]
    #[target_feature(enable = "avx512f,avx512bw,vpclmulqdq,pclmulqdq,sse4.1")]
    unsafe fn dense<const INTERLEAVED: bool, const RECOVER_ONE: bool>(
        source_a: &[F128],
        source_b: &[F128],
        a: &mut [F128],
        b: &mut [F128],
        challenge: F128,
        weights: &[F128],
        accum: &mut Accumulator,
    ) {
        debug_assert_eq!(a.len(), 2 * weights.len());
        debug_assert_eq!(a.len(), b.len());
        debug_assert_eq!(source_a.len(), a.len() * if INTERLEAVED { 4 } else { 2 });
        debug_assert!(INTERLEAVED || source_b.len() == 2 * b.len());
        // SAFETY: block constructs exact input/output windows. A vector step
        // reads four weights, sixteen values from each source, and writes eight
        // values of each output. Scalar tails write all remaining slots.
        unsafe {
            let r = f128x4_set(challenge, challenge, challenge, challenge);
            let [mut zero, mut one, mut infinity] = accum.wide;
            let mut cursor = 0;
            while cursor + 4 <= weights.len() {
                let offset = cursor * 4;
                let (al, ah, bl, bh) = if INTERLEAVED {
                    let source = source_a.as_ptr().add(offset * 2);
                    let (al, bl) = separate(
                        fold_interleaved_eight(source, r),
                        fold_interleaved_eight(source.add(8), r),
                    );
                    let (ah, bh) = separate(
                        fold_interleaved_eight(source.add(16), r),
                        fold_interleaved_eight(source.add(24), r),
                    );
                    (al, ah, bl, bh)
                } else {
                    (
                        fold_eight(source_a.as_ptr().add(offset), r),
                        fold_eight(source_a.as_ptr().add(offset + 8), r),
                        fold_eight(source_b.as_ptr().add(offset), r),
                        fold_eight(source_b.as_ptr().add(offset + 8), r),
                    )
                };
                let output = 2 * cursor;
                _mm512_storeu_si512(a.as_mut_ptr().add(output).cast(), al);
                _mm512_storeu_si512(a.as_mut_ptr().add(output + 4).cast(), ah);
                _mm512_storeu_si512(b.as_mut_ptr().add(output).cast(), bl);
                _mm512_storeu_si512(b.as_mut_ptr().add(output + 4).cast(), bh);
                let (a0, a1) = separate(al, ah);
                let (b0, b1) = separate(bl, bh);
                let weight = f128x4_loadu(weights.as_ptr().add(cursor));
                zero.mul_acc(ghash_mul_x4(a0, b0), weight);
                if !RECOVER_ONE {
                    one.mul_acc(ghash_mul_x4(a1, b1), weight);
                }
                infinity.mul_acc(
                    ghash_mul_x4(_mm512_xor_si512(a0, a1), _mm512_xor_si512(b0, b1)),
                    weight,
                );
                cursor += 4;
            }
            accum.wide = [zero, one, infinity];
            for (j, &weight) in weights.iter().enumerate().skip(cursor) {
                let (a0, a1, b0, b1) = if INTERLEAVED {
                    let x = &source_a[8 * j..8 * j + 8];
                    (
                        x[0] + challenge * (x[0] + x[2]),
                        x[4] + challenge * (x[4] + x[6]),
                        x[1] + challenge * (x[1] + x[3]),
                        x[5] + challenge * (x[5] + x[7]),
                    )
                } else {
                    let x = &source_a[4 * j..4 * j + 4];
                    let y = &source_b[4 * j..4 * j + 4];
                    (
                        x[0] + challenge * (x[0] + x[1]),
                        x[2] + challenge * (x[2] + x[3]),
                        y[0] + challenge * (y[0] + y[1]),
                        y[2] + challenge * (y[2] + y[3]),
                    )
                };
                a[2 * j] = a0;
                a[2 * j + 1] = a1;
                b[2 * j] = b0;
                b[2 * j + 1] = b1;
                accum.tail[0] ^= (a0 * b0).mul_unreduced(weight);
                if !RECOVER_ONE {
                    accum.tail[1] ^= (a1 * b1).mul_unreduced(weight);
                }
                accum.tail[2] ^= ((a0 + a1) * (b0 + b1)).mul_unreduced(weight);
            }
        }
    }

    #[inline(never)]
    #[target_feature(enable = "avx512f,avx512bw,vpclmulqdq,pclmulqdq,sse4.1")]
    pub(super) unsafe fn block<const RECOVER_ONE: bool>(
        input: Input<'_>,
        base: usize,
        a: &mut [F128],
        b: &mut [F128],
        r: F128,
        weights: &[F128],
    ) -> [F128; 3] {
        // SAFETY: the safe wrapper checked lengths. Exact subslices here also
        // enforce both source bounds. No output is read before it is written.
        unsafe {
            let mut accum = Accumulator {
                wide: [WideGhashX4::zero(); 3],
                tail: [F256Unreduced::ZERO; 3],
            };
            match input {
                Input::Separate(x, y) => dense::<false, RECOVER_ONE>(
                    &x[2 * base..2 * (base + a.len())],
                    &y[2 * base..2 * (base + b.len())],
                    a,
                    b,
                    r,
                    weights,
                    &mut accum,
                ),
                Input::Interleaved(x) => dense::<true, RECOVER_ONE>(
                    &x[4 * base..4 * (base + a.len())],
                    &[],
                    a,
                    b,
                    r,
                    weights,
                    &mut accum,
                ),
                Input::Compact(src) => {
                    let mut values = [F128::ZERO; 1024];
                    for (block, ((a, b), w)) in a
                        .chunks_mut(256)
                        .zip(b.chunks_mut(256))
                        .zip(weights.chunks(128))
                        .enumerate()
                    {
                        let decoded = &mut values[..4 * a.len()];
                        src.read(4 * (base + block * 256), decoded);
                        dense::<true, RECOVER_ONE>(decoded, &[], a, b, r, w, &mut accum);
                    }
                }
            }
            // Keep reduction outside both the dense loop and the compact
            // decode loop. The nine wide lanes may cross a decode call through
            // memory; inner-loop register residency needs assembly validation.
            std::array::from_fn(|k| {
                if RECOVER_ONE && k == 1 {
                    F128::ZERO
                } else {
                    (accum.tail[k] ^ accum.wide[k].fold()).reduce()
                }
            })
        }
    }
}

fn cubic(core: [F128; 3], parent: F128, prefix: F128) -> [F128; 3] {
    let [g0, g1, ginf] = core;
    [
        prefix * (F128::ONE + parent) * g0,
        prefix * (parent * ginf + g0 + g1),
        prefix * ginf,
    ]
}
fn cubic_from_claim(
    [s0, _, sinfinity]: [F128; 3],
    parent: F128,
    prefix: F128,
    claim: F128,
    parent_inverse: F128,
) -> [F128; 3] {
    // claim = prefix * ((1 + parent) * s0 + parent * s1).
    // Thus prefix * (s0 + s1) = (claim + prefix * s0) / parent.
    let constant = prefix * s0;
    let highest = prefix * sinfinity;
    [
        (F128::ONE + parent) * constant,
        parent * highest + (claim + constant) * parent_inverse,
        highest,
    ]
}
fn evaluate([g0, g2, g3]: [F128; 3], claim: F128, t: F128) -> F128 {
    g0 + t * (claim + g2 + g3 + t * (g2 + t * g3))
}

pub(crate) fn prove<C: Challenger>(
    tree: &mut impl Tree,
    c: &mut C,
    p: &mut Timings,
    stream: bool,
) -> (TreeProof, LeafClaim) {
    let ([proof], [claim]) =
        prove_impl::<false, 1, C>([tree], c, p, stream, true, false, None, false);
    (proof, claim)
}

pub(crate) fn prove_register<C: Challenger>(
    tree: &mut impl Tree,
    c: &mut C,
    p: &mut Timings,
    stream: bool,
) -> (TreeProof, LeafClaim) {
    let ([proof], [claim]) =
        prove_impl::<true, 1, C>([tree], c, p, stream, true, false, None, false);
    (proof, claim)
}

/// Two independently checked reductions with a common point at every layer.
/// Both messages precede each shared challenge; the arithmetic kernels are
/// exactly those used by the sequential prover.
pub(crate) fn prove_pair<C: Challenger>(
    left: &mut impl Tree,
    right: &mut impl Tree,
    c: &mut C,
    p: &mut Timings,
    stream: bool,
    register: bool,
) -> ([TreeProof; 2], [LeafClaim; 2]) {
    if register {
        prove_impl::<true, 2, C>([left, right], c, p, stream, true, false, None, false)
    } else {
        prove_impl::<false, 2, C>([left, right], c, p, stream, true, false, None, false)
    }
}

/// Identical messages and folding kernels with no return to the global scratch
/// pool. The caller may supply its own workspace for reuse by later stages.
pub(crate) fn prove_pair_bounded<C: Challenger>(
    left: &mut impl Tree,
    right: &mut impl Tree,
    c: &mut C,
    p: &mut Timings,
    scratch: Option<&mut FoldScratch<2>>,
    reuse_first_endpoints: bool,
) -> ([TreeProof; 2], [LeafClaim; 2]) {
    let recover_one = cfg!(any(
        all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "vpclmulqdq"
        ),
        all(target_arch = "aarch64", target_feature = "aes")
    ));
    prove_impl::<true, 2, C>(
        [left, right],
        c,
        p,
        true,
        false,
        recover_one,
        scratch,
        reuse_first_endpoints,
    )
}

fn prove_impl<const REGISTER_FOLD: bool, const N: usize, C: Challenger>(
    mut trees: [&mut dyn Tree; N],
    c: &mut C,
    p: &mut Timings,
    stream: bool,
    recycle: bool,
    recover_one: bool,
    scratch: Option<&mut FoldScratch<N>>,
    reuse_first_endpoints: bool,
) -> ([TreeProof; N], [LeafClaim; N]) {
    let log_len = trees[0].log_len();
    assert!(trees.iter().all(|tree| tree.log_len() == log_len));
    let reduce_tail = REGISTER_FOLD && !recycle;
    let mut point = Vec::new();
    let mut claims = std::array::from_fn::<_, N, _>(|j| trees[j].root());
    let mut layers = std::array::from_fn::<_, N, _>(|_| Vec::with_capacity(log_len));
    #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
    let mut first_endpoints: Option<[(F128, F128); N]> = None;
    #[cfg(not(all(target_arch = "aarch64", target_feature = "aes")))]
    let _ = reuse_first_endpoints;
    let capacity = fold_capacity(log_len);
    // Only the prefixes written by fold_message
    // are ever read; untouched capacity is never inspected.
    let t = Instant::now();
    // Each tree owns its fold buffers. Compact layers remain borrowed; no
    // source, coefficient, or whole-tree copy is needed for synchronization.
    let mut local = None;
    let FoldScratch {
        cur,
        next,
        reclaimed,
        in_place,
    } = match scratch {
        Some(workspace) => workspace,
        None => local.insert(FoldScratch::allocate(
            capacity,
            flock_core::scratch::take_f128,
        )),
    };
    p.scratch_setup_ms += elapsed(t);
    for level in (0..log_len).rev() {
        let t = Instant::now();
        let compact = std::array::from_fn::<_, N, _>(|j| {
            stream.then(|| trees[j].compact_layer(level)).flatten()
        });
        let children =
            std::array::from_fn::<_, N, _>(|j| compact[j].is_none().then(|| trees[j].layer(level)));
        let inputs = std::array::from_fn::<_, N, _>(|j| match compact[j] {
            Some(view) => Input::Compact(view),
            None => Input::Interleaved(children[j].as_ref().unwrap()),
        });
        let mut tails =
            inputs.map(|input| reduce_tail.then(|| ConstantTail::detect(input)).flatten());
        p.layer_materialize_ms += elapsed(t);
        let k = point.len();
        let h = 1usize << k;
        let mut rounds = std::array::from_fn::<_, N, _>(|_| Vec::with_capacity(k));
        let mut q = Vec::with_capacity(k);
        let mut prefix = F128::ONE;
        let inverses = recovery_inverses(&point, REGISTER_FOLD && recover_one);
        let mut parent_inverse = inverses.first().copied().unwrap_or(F128::ZERO);
        let mut pending = if k > 0 {
            let t = Instant::now();
            let w = eq(&point[1..]);
            p.equality_ms += elapsed(t);
            let t = Instant::now();
            let v = std::array::from_fn(|j| {
                #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
                if let Some(endpoints) = first_endpoints {
                    let (left, right) = endpoints[j];
                    return Some([left, right, message_infinity(inputs[j], &w, tails[j])]);
                }
                Some(if parent_inverse.is_zero() {
                    message::<false>(inputs[j], &w, tails[j])
                } else {
                    message::<true>(inputs[j], &w, tails[j])
                })
            });
            p.messages_ms += elapsed(t);
            v
        } else {
            [None; N]
        };
        let mut len = 0;
        for i in 0..k {
            let messages = std::array::from_fn::<_, N, _>(|j| {
                let core = pending[j].take().unwrap();
                if parent_inverse.is_zero() {
                    cubic(core, point[i], prefix)
                } else {
                    cubic_from_claim(core, point[i], prefix, claims[j], parent_inverse)
                }
            });
            for g in &messages {
                c.observe_f128_slice(g);
            }
            let r = c.sample_f128();
            for j in 0..N {
                claims[j] = evaluate(messages[j], claims[j], r);
                rounds[j].push(messages[j]);
            }
            q.push(r);
            prefix *= F128::ONE + point[i] + r;
            parent_inverse = if prefix.is_zero() {
                F128::ZERO
            } else {
                inverses.get(i + 1).copied().unwrap_or(F128::ZERO)
            };
            let t = Instant::now();
            let w = (i + 1 < k).then(|| eq(&point[i + 2..]));
            p.equality_ms += elapsed(t);
            let t = Instant::now();
            let fold = |input, a: &mut [F128], b: &mut [F128], tail| {
                if !REGISTER_FOLD {
                    fold_message(input, a, b, r, w.as_ref())
                } else if parent_inverse.is_zero() {
                    fold_message_register::<false>(input, a, b, r, w.as_ref(), tail)
                } else {
                    fold_message_register::<true>(input, a, b, r, w.as_ref(), tail)
                }
            };
            if i == 0 {
                len = h / 2;
                for j in 0..N {
                    let [a, b] = fold_slices(cur, reclaimed, j);
                    pending[j] = fold(inputs[j], &mut a[..len], &mut b[..len], tails[j]);
                }
            } else if *in_place {
                let fold = if parent_inverse.is_zero() {
                    fold_owned::<false>
                } else {
                    fold_owned::<true>
                };
                for j in 0..N {
                    pending[j] =
                        fold(fold_slices(cur, reclaimed, j), len, r, w.as_ref(), tails[j]);
                }
                len /= 2;
            } else {
                let old_len = len;
                len /= 2;
                for j in 0..N {
                    let input = Input::Separate(&cur[j][0][..old_len], &cur[j][1][..old_len]);
                    let [a, b] = &mut next[j];
                    pending[j] = fold(input, &mut a[..len], &mut b[..len], tails[j]);
                }
                swap(cur, next);
            }
            tails = tails.map(|tail| tail.map(ConstantTail::folded));
            p.fold_and_message_ms += elapsed(t);
        }
        let boundaries = std::array::from_fn::<_, N, _>(|j| {
            if k == 0 {
                inputs[j].at(0)
            } else {
                let [a, b] = fold_slices(cur, reclaimed, j);
                (a[0], b[0])
            }
        });
        // At the next layer the row products are these two MLE factors,
        // with its first coordinate selecting a factor and q weighting the
        // remaining dimensions. Their values at q are the two endpoints of
        // the next layer's first sumcheck message.
        #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
        if reuse_first_endpoints {
            first_endpoints = Some(boundaries);
        }
        for j in 0..N {
            let (a, b) = boundaries[j];
            debug_assert_eq!(claims[j], prefix * a * b);
            c.observe_f128_slice(&[a, b]);
        }
        let rho = c.sample_f128();
        for j in 0..N {
            let (a, b) = boundaries[j];
            claims[j] = a + rho * (a + b);
        }
        point = vec![rho];
        point.extend(q);
        for (j, rounds) in rounds.into_iter().enumerate() {
            layers[j].push(LayerProof {
                rounds,
                left: boundaries[j].0,
                right: boundaries[j].1,
            });
        }
        let t = Instant::now();
        drop(children);
        if level > 0 && let Some(buffers) = reclaimed {
            // The next layer has twice as many factors. Its first binding
            // needs exactly this layer's length, split across the two lanes.
            for (tree, buffer) in trees.iter_mut().zip(buffers) {
                *buffer = tree.take_dense_layer(level).expect("reclaimable dense layer");
            }
        } else {
            for tree in &mut trees {
                tree.release_layer(level);
            }
        }
        p.layer_release_ms += elapsed(t);
    }
    if let Some(workspace) = local.filter(|_| recycle) {
        workspace.recycle();
    }
    (
        layers.map(|layers| TreeProof { layers }),
        claims.map(|value| LeafClaim {
            point: point.clone(),
            value,
        }),
    )
}

/// First weighted-round terms for a block of projected child pairs.
#[cfg(all(target_arch = "aarch64", target_feature = "aes", target_feature = "sha3"))]
pub(crate) fn dense_weighted_core(
    a: &[F128],
    b: &[F128],
    weights: &[F128],
    recover: bool,
) -> [F128; 3] {
    let input = DenseInput::Separate(a, b);
    if recover {
        dense_block_message::<true>(input, 0, weights)
    } else {
        dense_block_message::<false>(input, 0, weights)
    }
}

#[cfg(all(
    target_arch = "aarch64",
    target_feature = "aes",
    target_feature = "sha3"
))]
pub(crate) fn first_weighted_eq(point: &[F128]) -> (SplitEqGhash, bool) {
    (
        eq(&point[1..]),
        point.len() >= MIN_RECOVERY_LOG && !point[0].is_zero(),
    )
}

/// One independently checked weighted-Hadamard layer on each of two sides.
/// This shares the existing native message/fold kernels and a synchronized
/// challenge sequence without changing the legacy whole-tree entry points.
pub(crate) fn prove_weighted_pair<C: Challenger>(
    a: [&[F128]; 2],
    b: [&[F128]; 2],
    point: &[F128],
    claims: [F128; 2],
    c: &mut C,
    p: &mut Timings,
) -> ([LayerProof; 2], Vec<F128>, [F128; 2]) {
    prove_weighted(a, b, point, claims, c, p, true, true, None, None, None)
}

pub(crate) fn prove_weighted_pair_bounded<C: Challenger>(
    a: [&[F128]; 2],
    b: [&[F128]; 2],
    point: &[F128],
    claims: [F128; 2],
    c: &mut C,
    p: &mut Timings,
    scratch: Option<&mut FoldScratch<2>>,
    first_endpoints: Option<[[F128; 2]; 2]>,
    initial_messages: Option<[[F128; 3]; 2]>,
) -> ([LayerProof; 2], Vec<F128>, [F128; 2]) {
    prove_weighted(
        a, b, point, claims, c, p, false, true, scratch, first_endpoints, initial_messages,
    )
}

#[cfg(test)]
pub(crate) fn prove_weighted_single<C: Challenger>(
    a: &[F128],
    b: &[F128],
    point: &[F128],
    claim: F128,
    c: &mut C,
    p: &mut Timings,
) -> (LayerProof, Vec<F128>, F128) {
    let ([proof], next_point, [value]) =
        prove_weighted([a], [b], point, [claim], c, p, true, true, None, None, None);
    (proof, next_point, value)
}

const MIN_RECOVERY_LOG: usize = 8;

fn recovery_inverses(point: &[F128], enabled: bool) -> Vec<F128> {
    if !enabled || point.len() < MIN_RECOVERY_LOG {
        return Vec::new();
    }
    let eligible = &point[..point.len() - MIN_RECOVERY_LOG + 1];
    let mut inverses = vec![F128::ZERO; eligible.len()];
    let mut product = F128::ONE;
    for (&coordinate, prefix) in eligible.iter().zip(&mut inverses) {
        if !coordinate.is_zero() {
            *prefix = product;
            product *= coordinate;
        }
    }
    // A single inversion is shared by all eligible rounds and both sides.
    let mut inverse = if product == F128::ONE {
        product
    } else {
        product.inv()
    };
    for (&coordinate, prefix) in eligible.iter().zip(&mut inverses).rev() {
        if !coordinate.is_zero() {
            *prefix *= inverse;
            inverse *= coordinate;
        }
    }
    inverses
}

fn prove_weighted<const N: usize, C: Challenger>(
    a: [&[F128]; N],
    b: [&[F128]; N],
    point: &[F128],
    mut claims: [F128; N],
    c: &mut C,
    p: &mut Timings,
    recycle: bool,
    recover_one: bool,
    scratch: Option<&mut FoldScratch<N>>,
    #[allow(unused_variables)] first_endpoints: Option<[[F128; 2]; N]>,
    initial_messages: Option<[[F128; 3]; N]>,
) -> ([LayerProof; N], Vec<F128>, [F128; N]) {
    let h = 1usize << point.len();
    assert!(a.iter().chain(&b).all(|x| x.len() == h));
    let inputs = std::array::from_fn::<_, N, _>(|j| Input::Separate(a[j], b[j]));
    let mut tails = inputs.map(ConstantTail::detect);
    let capacity = h / 2;
    let start = Instant::now();
    let mut local = None;
    let FoldScratch {
        cur,
        next,
        reclaimed,
        in_place,
    } = match scratch {
        Some(workspace) => workspace,
        None => local.insert(FoldScratch::allocate(
            capacity,
            flock_core::scratch::take_f128,
        )),
    };
    p.scratch_setup_ms += elapsed(start);
    let mut rounds = std::array::from_fn::<_, N, _>(|_| Vec::with_capacity(point.len()));
    let mut q = Vec::with_capacity(point.len() + 1);
    let mut prefix = F128::ONE;
    let inverses = recovery_inverses(point, recover_one);
    let mut parent_inverse = inverses.first().copied().unwrap_or(F128::ZERO);
    let mut pending = if let Some(core) = initial_messages {
        core.map(Some)
    } else if !point.is_empty() {
        let start = Instant::now();
        let weights = eq(&point[1..]);
        p.equality_ms += elapsed(start);
        let start = Instant::now();
        let messages = std::array::from_fn(|j| {
            #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
            if let Some(endpoints) = first_endpoints {
                let [left, right] = endpoints[j];
                return Some([left, right, message_infinity(inputs[j], &weights, tails[j])]);
            }
            Some(if parent_inverse.is_zero() {
                message::<false>(inputs[j], &weights, tails[j])
            } else {
                message::<true>(inputs[j], &weights, tails[j])
            })
        });
        p.messages_ms += elapsed(start);
        messages
    } else {
        [None; N]
    };
    let mut len = 0;
    for i in 0..point.len() {
        let messages = std::array::from_fn::<_, N, _>(|j| {
            let core = pending[j].take().unwrap();
            if parent_inverse.is_zero() {
                cubic(core, point[i], prefix)
            } else {
                cubic_from_claim(core, point[i], prefix, claims[j], parent_inverse)
            }
        });
        for message in &messages {
            c.observe_f128_slice(message);
        }
        let r = c.sample_f128();
        q.push(r);
        for j in 0..N {
            claims[j] = evaluate(messages[j], claims[j], r);
            rounds[j].push(messages[j]);
        }
        prefix *= F128::ONE + point[i] + r;
        parent_inverse = if prefix.is_zero() {
            F128::ZERO
        } else {
            inverses.get(i + 1).copied().unwrap_or(F128::ZERO)
        };
        let fold_weighted = if parent_inverse.is_zero() {
            fold_message_register::<false>
        } else {
            fold_message_register::<true>
        };
        let start = Instant::now();
        let weights = (i + 1 < point.len()).then(|| eq(&point[i + 2..]));
        p.equality_ms += elapsed(start);
        let start = Instant::now();
        if i == 0 {
            len = h / 2;
            for j in 0..N {
                let [out_a, out_b] = fold_slices(cur, reclaimed, j);
                pending[j] = fold_weighted(
                    inputs[j],
                    &mut out_a[..len],
                    &mut out_b[..len],
                    r,
                    weights.as_ref(),
                    tails[j],
                );
            }
        } else if *in_place {
            let fold = if parent_inverse.is_zero() {
                fold_owned::<false>
            } else {
                fold_owned::<true>
            };
            for j in 0..N {
                pending[j] = fold(
                    fold_slices(cur, reclaimed, j),
                    len,
                    r,
                    weights.as_ref(),
                    tails[j],
                );
            }
            len /= 2;
        } else {
            let old = len;
            len /= 2;
            for j in 0..N {
                let input = Input::Separate(&cur[j][0][..old], &cur[j][1][..old]);
                let [out_a, out_b] = &mut next[j];
                pending[j] = fold_weighted(
                    input,
                    &mut out_a[..len],
                    &mut out_b[..len],
                    r,
                    weights.as_ref(),
                    tails[j],
                );
            }
            swap(cur, next);
        }
        tails = tails.map(|tail| tail.map(ConstantTail::folded));
        p.fold_and_message_ms += elapsed(start);
    }
    let boundary = std::array::from_fn::<_, N, _>(|j| {
        if point.is_empty() {
            inputs[j].at(0)
        } else {
            let [a, b] = fold_slices(cur, reclaimed, j);
            (a[0], b[0])
        }
    });
    for j in 0..N {
        debug_assert_eq!(claims[j], prefix * boundary[j].0 * boundary[j].1);
        c.observe_f128_slice(&[boundary[j].0, boundary[j].1]);
    }
    let rho = c.sample_f128();
    for j in 0..N {
        claims[j] = boundary[j].0 + rho * (boundary[j].0 + boundary[j].1);
    }
    q.insert(0, rho);
    if let Some(workspace) = local.filter(|_| recycle) {
        workspace.recycle();
    }
    let mut rounds = rounds.into_iter();
    let layers = boundary.map(|(left, right)| LayerProof {
        rounds: rounds.next().unwrap(),
        left,
        right,
    });
    (layers, q, claims)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        bits::PackedBits,
        product_tree::{Options, ProductTree},
        profile::Engine,
    };

    fn value(i: usize) -> F128 {
        let mut x = (i as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        x ^= x >> 17;
        x ^= x << 13;
        F128::new(x, x.rotate_left(23) ^ 0xd1b5_4a32_d192_ed03)
    }

    fn check_register_block(input: Input<'_>, base: usize, count: usize, challenge: F128) {
        let weights: Vec<_> = (0..count)
            .map(|i| match i % 11 {
                0 => F128::ZERO,
                1 => F128::ONE,
                _ => value(i + 391),
            })
            .collect();
        let mut expected_a = Vec::with_capacity(2 * count);
        let mut expected_b = Vec::with_capacity(2 * count);
        for i in 0..2 * count {
            let (a0, b0) = input.at(2 * (base + i));
            let (a1, b1) = input.at(2 * (base + i) + 1);
            expected_a.push(a0 + challenge * (a0 + a1));
            expected_b.push(b0 + challenge * (b0 + b1));
        }
        let mut expected = [F128::ZERO; 3];
        for (i, &weight) in weights.iter().enumerate() {
            let [a0, a1] = [expected_a[2 * i], expected_a[2 * i + 1]];
            let [b0, b1] = [expected_b[2 * i], expected_b[2 * i + 1]];
            expected[0] += weight * (a0 * b0);
            expected[1] += weight * (a1 * b1);
            expected[2] += weight * ((a0 + a1) * (b0 + b1));
        }
        // Both outputs start one F128 into their allocations, exercising
        // unaligned ZMM stores and canaries on each side of the owned prefix.
        let canary = value(9987);
        let mut actual_a = vec![canary; 2 * count + 2];
        let mut actual_b = vec![canary; 2 * count + 2];
        let actual = fold_message_register_block::<false>(
            input,
            base,
            &mut actual_a[1..1 + 2 * count],
            &mut actual_b[1..1 + 2 * count],
            challenge,
            &weights,
        );
        assert_eq!(
            actual, expected,
            "weights={count},base={base},r={challenge:?}"
        );
        assert_eq!(&actual_a[1..1 + 2 * count], expected_a);
        assert_eq!(&actual_b[1..1 + 2 * count], expected_b);
        assert_eq!([actual_a[0], actual_a[2 * count + 1]], [canary; 2]);
        assert_eq!([actual_b[0], actual_b[2 * count + 1]], [canary; 2]);

        #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
        if let Input::Separate(a, b) = input {
            let (mut a_copy, mut b_copy) = (a.to_vec(), b.to_vec());
            assert_eq!(
                aarch64::fold_in_place::<false>(
                    &mut a_copy,
                    &mut b_copy,
                    base,
                    challenge,
                    &weights
                ),
                expected
            );
            let end = base + 2 * count;
            assert_eq!(&a_copy[base..end], expected_a);
            assert_eq!(&b_copy[base..end], expected_b);
            assert_eq!((&a_copy[..base], &a_copy[end..]), (&a[..base], &a[end..]));
            assert_eq!((&b_copy[..base], &b_copy[end..]), (&b[..base], &b[end..]));
        }

        actual_a.fill(canary);
        actual_b.fill(canary);
        let recovered = fold_message_register_block::<true>(
            input,
            base,
            &mut actual_a[1..1 + 2 * count],
            &mut actual_b[1..1 + 2 * count],
            challenge,
            &weights,
        );
        assert_eq!(recovered, [expected[0], F128::ZERO, expected[2]]);
        assert_eq!(&actual_a[1..1 + 2 * count], expected_a);
        assert_eq!(&actual_b[1..1 + 2 * count], expected_b);
        assert_eq!([actual_a[0], actual_a[2 * count + 1]], [canary; 2]);
        assert_eq!([actual_b[0], actual_b[2 * count + 1]], [canary; 2]);

        let mut old_a = vec![canary; 2 * count];
        let mut old_b = vec![canary; 2 * count];
        fold_block(input, base, &mut old_a, &mut old_b, challenge);
        assert_eq!(old_a, expected_a);
        assert_eq!(old_b, expected_b);
        assert_eq!(
            dense_block_message::<false>(DenseInput::Separate(&old_a, &old_b), 0, &weights),
            expected
        );
    }

    #[test]
    fn register_fold_dense_offsets_tails_and_special_challenges_match_scalar() {
        for count in [0, 1, 2, 3, 4, 5, 7, 8, 9, 31, 32, 33, 127, 128, 129] {
            for base in [0, 1, 3] {
                let len = 2 * base + 4 * count + 3;
                let x: Vec<_> = (0..len + 1).map(|i| value(i + 13)).collect();
                let y: Vec<_> = (0..len + 1).map(|i| value(i + 2741)).collect();
                let mut interleaved = vec![value(999)];
                for (&a, &b) in x[1..].iter().zip(&y[1..]) {
                    interleaved.extend([a, b]);
                }
                for challenge in [F128::ZERO, F128::ONE, value(813)] {
                    check_register_block(Input::Separate(&x[1..], &y[1..]), base, count, challenge);
                    check_register_block(
                        Input::Interleaved(&interleaved[1..]),
                        base,
                        count,
                        challenge,
                    );
                }
            }
        }
    }

    #[test]
    fn register_fold_compact_decode_boundaries_match_scalar() {
        // Include both K32 compact levels and the K64 leaf level; partial
        // original rows exercise the same zero padding used by the prover.
        for width in [17, 31, 32, 64] {
            let bits = PackedBits::from_fn_parallel(4101, width, |i| {
                let x = value(i + 917);
                (x.lo as u128) & ((1u128 << width) - 1)
            })
            .unwrap();
            let tree = ProductTree::from_bits(
                &bits,
                value(81),
                Options::default(),
                Engine::Fused,
                &mut Timings::default(),
            )
            .unwrap();
            for level in 0..tree.stats.switch_level {
                let compact = tree.compact_layer(level).unwrap();
                for count in [0, 1, 2, 3, 4, 7, 8, 127, 128, 129, 255] {
                    for challenge in [F128::ZERO, F128::ONE, value(1391)] {
                        check_register_block(Input::Compact(compact), 3, count, challenge);
                        // Read an exact suffix, including padded zero leaves.
                        let base = compact.len() / 4 - 2 * count;
                        check_register_block(Input::Compact(compact), base, count, challenge);
                    }
                }
            }
        }
    }

    #[test]
    fn register_fold_outer_eq_parallel_dispatch_and_final_round_match_baseline() {
        for log_weights in [0, 1, 3, 7, 12, 14] {
            let point: Vec<_> = (0..log_weights).map(|i| value(i + 185)).collect();
            let weights = eq(&point);
            let len = 4 * (1 << log_weights);
            let x: Vec<_> = (0..len).map(|i| value(i + 179)).collect();
            let y: Vec<_> = (0..len).map(|i| value(i + 587)).collect();
            let interleaved: Vec<_> = x.iter().zip(&y).flat_map(|(&a, &b)| [a, b]).collect();
            for input in [Input::Separate(&x, &y), Input::Interleaved(&interleaved)] {
                for next in [None, Some(&weights)] {
                    let mut expected_a = vec![F128::ZERO; len / 2];
                    let mut expected_b = vec![F128::ZERO; len / 2];
                    let expected =
                        fold_message(input, &mut expected_a, &mut expected_b, value(1949), next);
                    for threads in [1, 4] {
                        rayon::ThreadPoolBuilder::new()
                            .num_threads(threads)
                            .build()
                            .unwrap()
                            .install(|| {
                                let mut a = vec![F128::ONE; len / 2];
                                let mut b = vec![F128::ONE; len / 2];
                                assert_eq!(
                                    fold_message_register::<false>(
                                        input,
                                        &mut a,
                                        &mut b,
                                        value(1949),
                                        next,
                                        None,
                                    ),
                                    expected
                                );
                                assert_eq!(a, expected_a);
                                assert_eq!(b, expected_b);
                            });
                    }
                }
            }
        }
    }

    #[test]
    fn constant_tail_matches_dense_with_unaligned_prefix() {
        let len = 1 << 16;
        let boundary = 3 * len / 4 + 1;
        let constant_a = value(17);
        let constant_b = value(19);
        let mut source_a = vec![constant_a; len];
        let mut source_b = vec![constant_b; len];
        for i in 0..boundary {
            source_a[i] = value(i + 300);
            source_b[i] = value(i + 89000);
        }
        let input = Input::Separate(&source_a, &source_b);
        let tail = ConstantTail::detect(input).unwrap();
        assert_eq!(tail.start, boundary);
        assert_eq!(tail.folded().start, boundary.div_ceil(2));
        let point: Vec<_> = (0..len.ilog2() as usize - 1)
            .map(|i| value(461 + i))
            .collect();
        let weights = eq(&point);
        assert_eq!(
            message::<false>(input, &weights, Some(tail)),
            message::<false>(input, &weights, None)
        );
        assert_eq!(
            message::<true>(input, &weights, Some(tail)),
            message::<true>(input, &weights, None)
        );
        let next = eq(&point[1..]);
        let (mut a, mut b) = (vec![F128::ZERO; len / 2], vec![F128::ZERO; len / 2]);
        let (mut expected_a, mut expected_b) = (a.clone(), b.clone());
        let r = value(94);
        let actual =
            fold_message_register::<true>(input, &mut a, &mut b, r, Some(&next), Some(tail));
        let expected = fold_message_register::<true>(
            input,
            &mut expected_a,
            &mut expected_b,
            r,
            Some(&next),
            None,
        );
        #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
        {
            let mut scratch = [source_a.clone(), source_b.clone()];
            let got = fold_owned::<true>(
                scratch.each_mut().map(Vec::as_mut_slice), len, r, Some(&next), Some(tail),
            );
            assert_eq!(got, expected);
            assert_eq!(&scratch[0][..len / 2], expected_a);
            assert_eq!(&scratch[1][..len / 2], expected_b);
        }
        assert_eq!((a, b, actual), (expected_a, expected_b, expected));
    }

    #[test]
    fn packed_weighted_recovery_preserves_proof_and_transcript() {
        use crate::claims::row_weight;
        use flock_transcript::challenger::FsChallenger;

        #[derive(Clone)]
        struct FirstChallenge {
            inner: FsChallenger,
            first: Option<F128>,
        }

        impl Challenger for FirstChallenge {
            fn fork_from_seed(&self, seed: [F128; 2], label: &'static [u8]) -> Self {
                Self {
                    inner: self.inner.fork_from_seed(seed, label),
                    first: None,
                }
            }

            fn observe_f128(&mut self, value: F128) {
                self.inner.observe_f128(value);
            }

            fn sample_f128(&mut self) -> F128 {
                let next = self.inner.sample_f128();
                self.first.take().unwrap_or(next)
            }
        }

        let log_rows = 11;
        let size = 1 << log_rows;
        let a: [Vec<F128>; 2] = [113, 651].map(|seed| (0..size).map(|i| value(i + seed)).collect());
        let b: [Vec<F128>; 2] =
            [3179, 833].map(|seed| (0..size).map(|i| value(i + seed)).collect());
        let random_point: Vec<_> = (0..log_rows).map(|i| value(i + 1018)).collect();
        let boolean_point: Vec<_> = (0..log_rows)
            .map(|i| if i % 2 == 0 { F128::ONE } else { F128::ZERO })
            .collect();
        let mut zero_first = random_point.clone();
        zero_first[0] = F128::ZERO;
        for (point, first) in [
            (&random_point, None),
            (&zero_first, None),
            (&boolean_point, None),
            (&random_point, Some(F128::ONE + random_point[0])),
        ] {
            let claims = std::array::from_fn(|j| {
                (0..size).fold(F128::ZERO, |sum, i| {
                    sum + row_weight(point, i) * a[j][i] * b[j][i]
                })
            });
            let mut original = FirstChallenge {
                inner: FsChallenger::new(b"packed-weighted-recovery"),
                first,
            };
            let mut recovered = original.clone();
            #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
            let mut reuse = original.clone();
            #[cfg(all(target_arch = "aarch64", target_feature = "aes", target_feature = "sha3"))]
            let mut projected = original.clone();
            let sources_a = a.each_ref().map(Vec::as_slice);
            let sources_b = b.each_ref().map(Vec::as_slice);
            let complete = prove_weighted(
                sources_a,
                sources_b,
                point,
                claims,
                &mut original,
                &mut Timings::default(),
                true,
                false,
                None,
                None,
                None,
            );
            let optimized = prove_weighted(
                sources_a,
                sources_b,
                point,
                claims,
                &mut recovered,
                &mut Timings::default(),
                false,
                true,
                Some(&mut FoldScratch::for_tree(point.len() + 1)),
                None,
                None,
            );
            assert_eq!(complete, optimized);
            let next = original.sample_f128();
            assert_eq!(next, recovered.sample_f128());
            #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
            {
                let endpoints = std::array::from_fn(|side| {
                    [0, 1].map(|parity| {
                        (0..size / 2).fold(F128::ZERO, |sum, i| {
                            let row = 2 * i + parity;
                            sum + row_weight(&point[1..], i) * a[side][row] * b[side][row]
                        })
                    })
                });
                assert_eq!(
                    complete,
                    prove_weighted(
                        sources_a,
                        sources_b,
                        point,
                        claims,
                        &mut reuse,
                        &mut Timings::default(),
                        false,
                        true,
                        Some(&mut FoldScratch::for_tree(point.len() + 1)),
                        Some(endpoints),
                        None,
                    ),
                );
                assert_eq!(next, reuse.sample_f128());
            }
            #[cfg(all(target_arch = "aarch64", target_feature = "aes", target_feature = "sha3"))]
            {
                let (weights, recover) = first_weighted_eq(point);
                let core = std::array::from_fn(|side| {
                    let rows = 2 * weights.lo.len();
                    sources_a[side].chunks_exact(rows)
                        .zip(sources_b[side].chunks_exact(rows))
                        .zip(&weights.hi)
                        .map(|((a, b), &high)| {
                            dense_weighted_core(a, b, &weights.lo, recover).map(|x| x * high)
                        })
                        .fold([F128::ZERO; 3], add)
                });
                let with_core = prove_weighted(
                    sources_a, sources_b, point, claims, &mut projected,
                    &mut Timings::default(), false, true,
                    Some(&mut FoldScratch::for_tree(point.len() + 1)), None, Some(core),
                );
                assert_eq!(complete, with_core);
                assert_eq!(next, projected.sample_f128());
            }
        }
    }

    #[test]
    fn bounded_extension_recovery_preserves_proof_and_transcript() {
        use flock_transcript::challenger::FsChallenger;

        #[derive(Clone)]
        struct Scripted {
            inner: FsChallenger,
            sample: usize,
            previous: F128,
        }

        impl Challenger for Scripted {
            fn fork_from_seed(&self, seed: [F128; 2], label: &'static [u8]) -> Self {
                Self {
                    inner: self.inner.fork_from_seed(seed, label),
                    sample: 0,
                    previous: F128::ZERO,
                }
            }

            fn observe_f128(&mut self, value: F128) {
                self.inner.observe_f128(value);
            }

            fn sample_f128(&mut self) -> F128 {
                let next = self.inner.sample_f128();
                // The final sample at layer k=7 is the first parent
                // coordinate at k=8. The first round sample at k=9 forces a
                // zero equality prefix before its second eligible round.
                let next = match self.sample {
                    35 => F128::ZERO,
                    45 => F128::ONE + self.previous,
                    _ => next,
                };
                self.previous = next;
                self.sample += 1;
                next
            }
        }

        const LOG_LEN: usize = 11;
        let sources: [Vec<F128>; 2] =
            [81, 1899].map(|seed| (0..1 << LOG_LEN).map(|i| value(i + seed)).collect());
        let trees = || {
            sources.each_ref().map(|source| {
                crate::packed::dense_extension_tree(
                    source,
                    source.len(),
                    value(1471),
                    &mut Timings::default(),
                )
            })
        };
        let mut complete = Scripted {
            inner: FsChallenger::new(b"packed-extension-recovery"),
            sample: 0,
            previous: F128::ZERO,
        };
        let mut recovered = complete.clone();
        let mut non_register = complete.clone();
        #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
        let mut cached = complete.clone();
        let mut verifier = complete.clone();
        let mut reference_trees = trees();
        let roots = reference_trees.each_ref().map(Tree::root);
        let expected = prove_impl::<true, 2, _>(
            reference_trees.each_mut().map(|tree| tree as &mut dyn Tree),
            &mut complete,
            &mut Timings::default(),
            true,
            false,
            false,
            None,
            false,
        );
        let optimized = prove_impl::<true, 2, _>(
            trees().each_mut().map(|tree| tree as &mut dyn Tree),
            &mut recovered,
            &mut Timings::default(),
            true,
            false,
            true,
            Some(&mut FoldScratch::for_tree(LOG_LEN)),
            false,
        );
        let fallback = prove_impl::<false, 2, _>(
            trees().each_mut().map(|tree| tree as &mut dyn Tree),
            &mut non_register,
            &mut Timings::default(),
            true,
            false,
            true,
            None,
            false,
        );
        #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
        assert_eq!(
            prove_impl::<true, 2, _>(
                trees().each_mut().map(|tree| tree as &mut dyn Tree),
                &mut cached,
                &mut Timings::default(),
                true,
                false,
                true,
                Some(&mut FoldScratch::for_tree(LOG_LEN)),
                true,
            ),
            expected,
        );
        assert_eq!(optimized, expected);
        assert_eq!(fallback, expected);
        assert_eq!(
            crate::sumcheck::verify_pair(optimized.0.each_ref(), roots, LOG_LEN, &mut verifier)
                .unwrap(),
            optimized.1,
        );
        let extra = complete.sample_f128();
        assert_eq!(recovered.sample_f128(), extra);
        assert_eq!(non_register.sample_f128(), extra);
        #[cfg(all(target_arch = "aarch64", target_feature = "aes"))]
        assert_eq!(cached.sample_f128(), extra);
        assert_eq!(verifier.sample_f128(), extra);
    }
}
