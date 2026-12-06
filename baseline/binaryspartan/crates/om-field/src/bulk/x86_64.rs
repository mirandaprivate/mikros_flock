use super::{K, U256, additive_butterfly_scalar, paired_dot_sums_scalar};
use core::arch::x86_64::*;

pub(super) fn backend() -> &'static str {
    if supports_x4() {
        "avx512-vpclmulqdq"
    } else if supports_x2() {
        "avx2-vpclmulqdq"
    } else {
        "scalar"
    }
}

pub(super) fn bind_low_in_place(table: &mut [K], r: K) -> bool {
    if supports_x4() {
        // SAFETY: All target features were detected on this CPU.
        unsafe { x4::bind_low(table, r) };
    } else if supports_x2() {
        // SAFETY: All target features were detected on this CPU.
        unsafe { x2::bind_low(table, r) };
    } else {
        return false;
    }
    true
}

pub(super) fn paired_dot_sums(a: &[K], b: &[K]) -> Option<[U256; 3]> {
    if supports_x4() {
        // SAFETY: All target features were detected on this CPU.
        Some(unsafe { x4::paired_dot_sums(a, b) })
    } else if supports_x2() {
        // SAFETY: All target features were detected on this CPU.
        Some(unsafe { x2::paired_dot_sums(a, b) })
    } else {
        None
    }
}

fn supports_x4() -> bool {
    std::arch::is_x86_feature_detected!("avx512f")
        && std::arch::is_x86_feature_detected!("avx512bw")
        && std::arch::is_x86_feature_detected!("vpclmulqdq")
}

pub(super) fn additive_butterfly(low: &mut [K], high: &mut [K], twiddle: K) -> bool {
    if supports_x4() {
        // SAFETY: All target features were detected on this CPU.
        unsafe { x4::additive_butterfly(low, high, twiddle) };
    } else if supports_x2() {
        // SAFETY: All target features were detected on this CPU.
        unsafe { x2::additive_butterfly(low, high, twiddle) };
    } else {
        return false;
    }
    true
}

fn supports_x2() -> bool {
    std::arch::is_x86_feature_detected!("avx2") && std::arch::is_x86_feature_detected!("vpclmulqdq")
}

// Lane-parallel polynomial products, following FLOCK's
// flock/crates/flock-field/src/gf2_128/x86_64.rs. Each lane holds one K, in order,
// with the same low/high qwords and 0x87 reduction as the scalar field.
macro_rules! kernels {
    ($features:literal, $xor:ident, $clmul:ident, $shuffle:ident, $shift:ident, $load:ident) => {
        #[target_feature(enable = $features)]
        fn fold_qword(low: Vector, high: Vector, poly: Vector) -> Vector {
            $xor($xor(low, $shift::<8>(high)), $clmul::<0x01>(high, poly))
        }

        #[target_feature(enable = $features)]
        fn product(a: Vector, b: Vector) -> (Vector, Vector, Vector) {
            let a_xor = $xor(a, $shuffle::<0x4e>(a));
            let b_xor = $xor(b, $shuffle::<0x4e>(b));
            (
                $clmul::<0x00>(a, b),
                $clmul::<0x11>(a, b),
                $clmul::<0x00>(a_xor, b_xor),
            )
        }

        #[target_feature(enable = $features)]
        fn mul_reduce(a: Vector, b: Vector, poly: Vector) -> Vector {
            let (low, high, mixed) = product(a, b);
            let cross = $xor($xor(low, high), mixed);
            fold_qword(low, fold_qword(cross, high, poly), poly)
        }

        #[target_feature(enable = $features)]
        fn mul_acc(acc: &mut [Vector; 3], a: Vector, b: Vector) {
            let (low, high, mixed) = product(a, b);
            acc[0] = $xor(acc[0], low);
            acc[1] = $xor(acc[1], high);
            acc[2] = $xor(acc[2], mixed);
        }

        #[target_feature(enable = $features)]
        pub(super) unsafe fn bind_low(table: &mut [K], r: K) {
            let block = 2 * LANES;
            let end = table.len() / block * block;
            let (r_vec, poly) = (broadcast(r.value()), broadcast(crate::REDUCTION));
            let mut output = 0;
            for input in (0..end).step_by(block) {
                // SAFETY: The source contains one complete block. Its full
                // contents are loaded before writing this block's output.
                unsafe {
                    let (lo, hi) = load_pairs(table.as_ptr().add(input));
                    let folded = $xor(lo, mul_reduce($xor(lo, hi), r_vec, poly));
                    store(table.as_mut_ptr().add(output), folded);
                }
                output += LANES;
            }
            for input in (end..table.len()).step_by(2) {
                let (lo, hi) = (table[input], table[input + 1]);
                table[output] = lo + r * (lo + hi);
                output += 1;
            }
        }

        #[target_feature(enable = $features)]
        pub(super) unsafe fn paired_dot_sums(a: &[K], b: &[K]) -> [U256; 3] {
            let block = 2 * LANES;
            let end = a.len() / block * block;
            let mut acc = [[broadcast(0); 3]; 3];
            for input in (0..end).step_by(block) {
                // SAFETY: Both inputs are equally long and contain a whole
                // block starting at input.
                let ((al, ah), (bl, bh)) = unsafe {
                    (
                        load_pairs(a.as_ptr().add(input)),
                        load_pairs(b.as_ptr().add(input)),
                    )
                };
                mul_acc(&mut acc[0], al, bl);
                mul_acc(&mut acc[1], ah, bh);
                mul_acc(&mut acc[2], $xor(al, ah), $xor(bl, bh));
            }
            let mut tail = paired_dot_sums_scalar(&a[end..], &b[end..]);
            for ([low, high, mixed], out) in acc.into_iter().zip(&mut tail) {
                let low = xor_lanes(low);
                let high = xor_lanes(high);
                let cross = low ^ high ^ xor_lanes(mixed);
                *out += U256(low ^ (cross << 64), high ^ (cross >> 64));
            }
            tail
        }

        #[target_feature(enable = $features)]
        pub(super) unsafe fn additive_butterfly(low: &mut [K], high: &mut [K], twiddle: K) {
            let end = low.len() / LANES * LANES;
            let (t_vec, poly) = (broadcast(twiddle.value()), broadcast(crate::REDUCTION));
            for i in (0..end).step_by(LANES) {
                // SAFETY: Each input and output contains these complete lanes.
                unsafe {
                    let low_ptr = low.as_mut_ptr().add(i);
                    let high_ptr = high.as_mut_ptr().add(i);
                    let low = $load(low_ptr.cast());
                    let high = $load(high_ptr.cast());
                    let low = $xor(low, mul_reduce(t_vec, high, poly));
                    store(low_ptr, low);
                    store(high_ptr, $xor(high, low));
                }
            }
            additive_butterfly_scalar(&mut low[end..], &mut high[end..], twiddle);
        }
    };
}

mod x4 {
    use super::*;

    type Vector = __m512i;
    const LANES: usize = 4;

    #[target_feature(enable = "avx512f")]
    fn broadcast(a: u128) -> Vector {
        let (l, h) = (a as i64, (a >> 64) as i64);
        _mm512_set_epi64(h, l, h, l, h, l, h, l)
    }

    #[target_feature(enable = "avx512f")]
    unsafe fn load_pairs(p: *const K) -> (Vector, Vector) {
        // SAFETY: The caller guarantees eight K values. K is repr(transparent)
        // over u128, and unaligned loads cover four K values each.
        let (a, b) = unsafe {
            (
                _mm512_loadu_si512(p.cast()),
                _mm512_loadu_si512(p.add(4).cast()),
            )
        };
        let even = _mm512_set_epi64(13, 12, 9, 8, 5, 4, 1, 0);
        let odd = _mm512_set_epi64(15, 14, 11, 10, 7, 6, 3, 2);
        (
            _mm512_permutex2var_epi64(a, even, b),
            _mm512_permutex2var_epi64(a, odd, b),
        )
    }

    #[target_feature(enable = "avx512f")]
    unsafe fn store(p: *mut K, v: Vector) {
        // SAFETY: The caller guarantees four writable K values.
        unsafe { _mm512_storeu_si512(p.cast(), v) }
    }

    #[target_feature(enable = "avx512f")]
    fn xor_lanes(v: Vector) -> u128 {
        // SAFETY: Both types are 64 bytes with the same lane representation.
        let lanes: [u128; LANES] = unsafe { core::mem::transmute(v) };
        lanes.into_iter().fold(0, core::ops::BitXor::bitxor)
    }

    kernels!(
        "avx512f,avx512bw,vpclmulqdq",
        _mm512_xor_si512,
        _mm512_clmulepi64_epi128,
        _mm512_shuffle_epi32,
        _mm512_bslli_epi128,
        _mm512_loadu_si512
    );
}

mod x2 {
    use super::*;

    type Vector = __m256i;
    const LANES: usize = 2;

    #[target_feature(enable = "avx2")]
    fn broadcast(a: u128) -> Vector {
        let (l, h) = (a as i64, (a >> 64) as i64);
        _mm256_set_epi64x(h, l, h, l)
    }

    #[target_feature(enable = "avx2")]
    unsafe fn load_pairs(p: *const K) -> (Vector, Vector) {
        // SAFETY: The caller guarantees four K values.
        let (a, b) = unsafe {
            (
                _mm256_loadu_si256(p.cast()),
                _mm256_loadu_si256(p.add(2).cast()),
            )
        };
        (
            _mm256_permute2x128_si256::<0x20>(a, b),
            _mm256_permute2x128_si256::<0x31>(a, b),
        )
    }

    #[target_feature(enable = "avx2")]
    unsafe fn store(p: *mut K, v: Vector) {
        // SAFETY: The caller guarantees two writable K values.
        unsafe { _mm256_storeu_si256(p.cast(), v) }
    }

    #[target_feature(enable = "avx2")]
    fn xor_lanes(v: Vector) -> u128 {
        // SAFETY: Both types are 32 bytes with the same lane representation.
        let [a, b]: [u128; LANES] = unsafe { core::mem::transmute(v) };
        a ^ b
    }

    kernels!(
        "avx2,vpclmulqdq",
        _mm256_xor_si256,
        _mm256_clmulepi64_epi128,
        _mm256_shuffle_epi32,
        _mm256_slli_si256,
        _mm256_loadu_si256
    );
}
