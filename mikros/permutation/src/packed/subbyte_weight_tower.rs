//! Weighted GF(256) coefficient sums in sixteen tower coordinates of F128.
#[cfg(target_arch = "x86_64")]
use super::projection_kernel::{self, PlaneProjection};
use super::{aggregate_tower::invert_binary_basis, small_samples::byte_products};
use crate::field::{FastField, evaluate_linear, from_raw, linear_tables, raw};
use flock_field::F128;
use std::sync::OnceLock;

const LANES: usize = 64;
const COORDINATES: usize = 16;
#[cfg(target_arch = "x86_64")]
type NibbleTables = [[[u8; 16]; 2]; 256];

struct Tables {
    split: Vec<[F128; 256]>,
    join: Vec<[F128; 256]>,
    #[cfg(target_arch = "x86_64")]
    join_plan: Option<PlaneProjection>,
    products: &'static [[u8; 256]],
    #[cfg(target_arch = "x86_64")]
    nibbles: NibbleTables,
}

fn tables() -> &'static Tables {
    static TABLES: OnceLock<Tables> = OnceLock::new();
    TABLES.get_or_init(Tables::new)
}

impl Tables {
    fn new() -> Self {
        let field = FastField::for_width(8).expect("GF(256) is supported");
        // The polynomial-basis generator of the GHASH field has degree 128
        // over GF(2), hence degree 16 over its actual embedded GF(256).
        let alpha = from_raw(2);
        let mut power = F128::ONE;
        let powers: [F128; COORDINATES] = std::array::from_fn(|_| {
            let current = power;
            power *= alpha;
            current
        });
        let basis: [F128; 128] =
            std::array::from_fn(|bit| powers[bit / 8] * field.base.basis()[bit % 8]);
        let inverse = invert_binary_basis(&basis.map(raw))
            .expect("the GHASH generator gives a full-rank GF(256) basis");
        let products = byte_products(field);
        #[cfg(target_arch = "x86_64")]
        let nibbles = std::array::from_fn(|scalar| {
            [
                std::array::from_fn(|v| products[scalar][v]),
                std::array::from_fn(|v| products[scalar][v << 4]),
            ]
        });
        Self {
            split: linear_tables(&inverse.map(from_raw)),
            join: linear_tables(&basis),
            #[cfg(target_arch = "x86_64")]
            join_plan: projection_kernel::available().then(|| PlaneProjection::new(&basis)),
            products,
            #[cfg(target_arch = "x86_64")]
            nibbles,
        }
    }
}

#[derive(Clone)]
struct Tile([[u8; LANES]; COORDINATES]);

enum Backend {
    Portable,
    #[cfg(target_arch = "x86_64")]
    Avx2,
    #[cfg(target_arch = "x86_64")]
    Gfni,
    #[cfg(target_arch = "x86_64")]
    GfniAvx512,
}

pub(super) struct Accumulator {
    count: usize,
    tables: &'static Tables,
    tiles: Vec<Tile>,
    backend: Backend,
}

impl Accumulator {
    pub(super) fn new(count: usize) -> Self {
        let backend = Backend::Portable;
        #[cfg(target_arch = "x86_64")]
        let backend = if std::is_x86_feature_detected!("gfni")
            && std::is_x86_feature_detected!("avx512f")
            && std::is_x86_feature_detected!("avx512bw")
        {
            Backend::GfniAvx512
        } else if std::is_x86_feature_detected!("avx2") {
            if std::is_x86_feature_detected!("gfni") {
                Backend::Gfni
            } else {
                Backend::Avx2
            }
        } else {
            backend
        };
        Self {
            count,
            tables: tables(),
            tiles: vec![Tile([[0; LANES]; COORDINATES]); count.div_ceil(LANES)],
            backend,
        }
    }

    pub(super) fn add(&mut self, values: &[u8], weight: F128) {
        self.add_coordinates(values, Self::weight_coordinates(weight));
    }

    pub(super) fn weight_coordinates(weight: F128) -> [u8; COORDINATES] {
        raw(evaluate_linear(&tables().split, raw(weight))).to_le_bytes()
    }

    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "gfni",
        target_feature = "avx512f",
        target_feature = "avx512bw"
    ))]
    pub(super) fn from_weight_coordinates(coordinates: [u8; COORDINATES]) -> F128 {
        evaluate_linear(&tables().join, u128::from_le_bytes(coordinates))
    }

    pub(super) fn add_coordinates(&mut self, values: &[u8], weights: [u8; COORDINATES]) {
        assert_eq!(values.len(), self.count);
        match self.backend {
            Backend::Portable => {
                for (tile, src) in self.tiles.iter_mut().zip(values.chunks(LANES)) {
                    for (plane, &scalar) in tile.0.iter_mut().zip(&weights) {
                        let table = &self.tables.products[scalar as usize];
                        for (out, &value) in plane.iter_mut().zip(src) {
                            *out ^= table[value as usize];
                        }
                    }
                }
            }
            #[cfg(target_arch = "x86_64")]
            Backend::Avx2 => {
                // SAFETY: This backend is selected only when AVX2 is available.
                unsafe { native::add_avx2(&mut self.tiles, values, weights, &self.tables.nibbles) }
            }
            #[cfg(target_arch = "x86_64")]
            Backend::Gfni => {
                // SAFETY: This backend is selected only with both AVX2 and GFNI.
                unsafe { native::add_gfni(&mut self.tiles, values, weights) }
            }
            #[cfg(target_arch = "x86_64")]
            Backend::GfniAvx512 => {
                // SAFETY: This backend requires AVX-512F, AVX-512BW and GFNI.
                unsafe { native::add_gfni_avx512(&mut self.tiles, values, weights) }
            }
        }
    }

    /// Consume two coefficient rows while each destination plane is live.
    pub(super) fn add_pair_coordinates(
        &mut self,
        left: &[u8],
        left_weights: [u8; COORDINATES],
        right: &[u8],
        right_weights: [u8; COORDINATES],
    ) {
        assert_eq!(left.len(), self.count);
        assert_eq!(right.len(), self.count);
        #[cfg(target_arch = "x86_64")]
        if matches!(self.backend, Backend::GfniAvx512) {
            // SAFETY: This backend requires AVX-512F, AVX-512BW and GFNI.
            unsafe {
                native::add_pair_gfni_avx512(
                    &mut self.tiles,
                    left,
                    left_weights,
                    right,
                    right_weights,
                )
            };
            return;
        }
        self.add_coordinates(left, left_weights);
        self.add_coordinates(right, right_weights);
    }

    pub(super) fn into_sums(self) -> Vec<F128> {
        let mut sums = Vec::with_capacity(self.count);
        #[cfg(target_arch = "x86_64")]
        let join_plan = self.tables.join_plan.as_ref();
        for Tile(planes) in &self.tiles {
            let width = (self.count - sums.len()).min(LANES);
            #[cfg(target_arch = "x86_64")]
            if width >= 32
                && let Some(plan) = join_plan
            {
                // SAFETY: The plan is constructed only after detecting all
                // required CPU features. Only live lanes of the tile are read
                // from the projected output.
                let joined = unsafe { plan.project(planes) };
                sums.extend_from_slice(&joined[..width]);
                continue;
            }
            for lane in 0..width {
                let coordinates = std::array::from_fn(|coordinate| planes[coordinate][lane]);
                sums.push(evaluate_linear(
                    &self.tables.join,
                    u128::from_le_bytes(coordinates),
                ));
            }
        }
        sums
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
mod join_tests {
    use super::*;
    use flock_field::test_rng::Rng;

    #[test]
    fn tower_plane_join_matches_scalar_in_lane_order() {
        let Some(plan) = tables().join_plan.as_ref() else {
            return;
        };
        let mut rng = Rng::new(0x6623_8f12);
        for count in [1, 31, 32, 63, 64, 65, 96, 129] {
            let mut acc = Accumulator::new(count);
            let mut expected = Vec::new();
            for Tile(planes) in &mut acc.tiles {
                for plane in planes.iter_mut() {
                    rng.fill_bytes(plane);
                }
                let scalar: [F128; LANES] = std::array::from_fn(|lane| {
                    let coordinates = planes.map(|plane| plane[lane]);
                    evaluate_linear(&tables().join, u128::from_le_bytes(coordinates))
                });
                // SAFETY: Only a native-capable CPU constructs a join plan.
                assert_eq!(unsafe { plan.project(planes) }, scalar);
                expected.extend_from_slice(&scalar[..(count - expected.len()).min(LANES)]);
            }
            assert_eq!(acc.into_sums(), expected);
        }
    }
}

#[cfg(target_arch = "x86_64")]
mod native {
    use super::{COORDINATES, LANES, NibbleTables, Tile};
    use std::arch::x86_64::*;

    const AVX2_LANES: usize = 32;

    #[target_feature(enable = "avx2")]
    unsafe fn load_values(src: &[u8]) -> __m256i {
        if src.len() == AVX2_LANES {
            // SAFETY: src holds one complete vector.
            unsafe { _mm256_loadu_si256(src.as_ptr().cast()) }
        } else {
            let mut tail = [0u8; AVX2_LANES];
            tail[..src.len()].copy_from_slice(src);
            // SAFETY: tail holds one complete vector.
            unsafe { _mm256_loadu_si256(tail.as_ptr().cast()) }
        }
    }

    #[target_feature(enable = "avx2")]
    pub(super) unsafe fn add_avx2(
        tiles: &mut [Tile],
        values: &[u8],
        weights: [u8; COORDINATES],
        tables: &NibbleTables,
    ) {
        let maps = weights.map(|weight| {
            tables[weight as usize].each_ref().map(|table| {
                // SAFETY: Each nibble table holds 16 initialized bytes.
                unsafe { _mm256_broadcastsi128_si256(_mm_loadu_si128(table.as_ptr().cast())) }
            })
        });
        let mask = _mm256_set1_epi8(15);
        for (tile, src) in tiles.iter_mut().zip(values.chunks(LANES)) {
            for (half, src) in src.chunks(AVX2_LANES).enumerate() {
                // SAFETY: Each half occupies one complete vector in the tile.
                unsafe {
                    let bytes = load_values(src);
                    let lo = _mm256_and_si256(bytes, mask);
                    let hi = _mm256_and_si256(_mm256_srli_epi16::<4>(bytes), mask);
                    for (plane, &[map_lo, map_hi]) in tile.0.iter_mut().zip(&maps) {
                        let mapped = _mm256_xor_si256(
                            _mm256_shuffle_epi8(map_lo, lo),
                            _mm256_shuffle_epi8(map_hi, hi),
                        );
                        let ptr = plane.as_mut_ptr().add(half * AVX2_LANES).cast();
                        _mm256_storeu_si256(ptr, _mm256_xor_si256(_mm256_loadu_si256(ptr), mapped));
                    }
                }
            }
        }
    }

    #[target_feature(enable = "avx2,gfni")]
    pub(super) unsafe fn add_gfni(tiles: &mut [Tile], values: &[u8], weights: [u8; COORDINATES]) {
        let weights = weights.map(|scalar| _mm256_set1_epi8(scalar as i8));
        for (tile, src) in tiles.iter_mut().zip(values.chunks(LANES)) {
            for (half, src) in src.chunks(AVX2_LANES).enumerate() {
                // SAFETY: Each half occupies one complete vector in the tile.
                unsafe {
                    let bytes = load_values(src);
                    for (plane, &scalar) in tile.0.iter_mut().zip(&weights) {
                        let mapped = _mm256_gf2p8mul_epi8(bytes, scalar);
                        let ptr = plane.as_mut_ptr().add(half * AVX2_LANES).cast();
                        _mm256_storeu_si256(ptr, _mm256_xor_si256(_mm256_loadu_si256(ptr), mapped));
                    }
                }
            }
        }
    }

    #[target_feature(enable = "avx512f,avx512bw,gfni")]
    pub(super) unsafe fn add_gfni_avx512(
        tiles: &mut [Tile],
        values: &[u8],
        weights: [u8; COORDINATES],
    ) {
        let weights = weights.map(|scalar| _mm512_set1_epi8(scalar as i8));
        for (tile, src) in tiles.iter_mut().zip(values.chunks(LANES)) {
            // SAFETY: The mask permits only in-bounds byte loads, and each
            // accumulator plane has exactly one complete vector.
            unsafe {
                let bytes = load_values_avx512(src);
                for (plane, &scalar) in tile.0.iter_mut().zip(&weights) {
                    let mapped = _mm512_gf2p8mul_epi8(bytes, scalar);
                    let ptr = plane.as_mut_ptr().cast();
                    _mm512_storeu_si512(ptr, _mm512_xor_si512(_mm512_loadu_si512(ptr), mapped));
                }
            }
        }
    }

    #[inline]
    #[target_feature(enable = "avx512f,avx512bw")]
    unsafe fn load_values_avx512(values: &[u8]) -> __m512i {
        debug_assert!(!values.is_empty() && values.len() <= LANES);
        // SAFETY: Both cases read exactly the initialized prefix of a tile.
        unsafe {
            if values.len() == LANES {
                _mm512_loadu_si512(values.as_ptr().cast())
            } else {
                _mm512_maskz_loadu_epi8((1u64 << values.len()) - 1, values.as_ptr().cast())
            }
        }
    }

    #[target_feature(enable = "avx512f,avx512bw,gfni")]
    pub(super) unsafe fn add_pair_gfni_avx512(
        tiles: &mut [Tile],
        left: &[u8],
        left_weights: [u8; COORDINATES],
        right: &[u8],
        right_weights: [u8; COORDINATES],
    ) {
        for (tile, (left, right)) in tiles
            .iter_mut()
            .zip(left.chunks(LANES).zip(right.chunks(LANES)))
        {
            // SAFETY: Each row slice holds one full or final partial tile.
            // Every destination plane has 64 live, writable bytes.
            unsafe {
                let left = load_values_avx512(left);
                let right = load_values_avx512(right);
                for (plane, (&a, &b)) in tile
                    .0
                    .iter_mut()
                    .zip(left_weights.iter().zip(&right_weights))
                {
                    let a = _mm512_gf2p8mul_epi8(left, _mm512_set1_epi8(a as i8));
                    let b = _mm512_gf2p8mul_epi8(right, _mm512_set1_epi8(b as i8));
                    let ptr = plane.as_mut_ptr().cast();
                    let sum = _mm512_ternarylogic_epi64::<0x96>(_mm512_loadu_si512(ptr), a, b);
                    _mm512_storeu_si512(ptr, sum);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tower_weighted_sums_match_direct_f128_and_cover_tails() {
        let field = FastField::for_width(8).unwrap();
        for count in [0, 1, 31, 32, 33, 63, 64, 65, 127, 254, 509] {
            let mut automatic = Accumulator::new(count);
            let mut paired = Accumulator::new(count);
            let mut portable = Accumulator::new(count);
            portable.backend = Backend::Portable;
            let mut expected = vec![F128::ZERO; count];
            let mut previous: Option<(Vec<u8>, F128)> = None;
            for row in 0..13u64 {
                let seed = row.wrapping_mul(0x9e37_79b9_7f4a_7c15);
                let weight = F128::new(seed.rotate_left(19), seed.rotate_right(7));
                let values: Vec<_> = (0..count)
                    .map(|i| {
                        ((i as u64)
                            .wrapping_add(seed)
                            .wrapping_mul(0xc2b2_ae3d_27d4_eb4f)
                            >> 15) as u8
                    })
                    .collect();
                for (out, &value) in expected.iter_mut().zip(&values) {
                    *out += weight * field.embed(value.into());
                }
                automatic.add(&values, weight);
                portable.add(&values, weight);
                if let Some((left, left_weight)) = previous.take() {
                    paired.add_pair_coordinates(
                        &left,
                        Accumulator::weight_coordinates(left_weight),
                        &values,
                        Accumulator::weight_coordinates(weight),
                    );
                } else {
                    previous = Some((values, weight));
                }
            }
            if let Some((last, weight)) = previous {
                paired.add(&last, weight);
            }
            assert_eq!(automatic.into_sums(), expected);
            assert_eq!(paired.into_sums(), expected);
            assert_eq!(portable.into_sums(), expected);
        }
    }
}
