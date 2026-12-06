//! Column-major bit matrix: bit (column * rows + row) is one F2 coordinate.
use crate::{Digest, Error, MAX_LOG_ROWS};
use rayon::prelude::*;
use serde::{Deserialize, Serialize};

#[cfg(all(target_arch = "aarch64", target_endian = "little"))]
#[path = "bits/decode_aarch64.rs"]
mod decode_aarch64;

#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "avx512vbmi"
))]
#[path = "bits/decode_x86.rs"]
mod decode_x86;

#[cfg(all(
    target_arch = "x86_64",
    target_feature = "avx512f",
    target_feature = "avx512bw",
    target_feature = "avx512vbmi",
    target_feature = "gfni",
    target_feature = "vpclmulqdq"
))]
pub(crate) use decode_x86::decode_k16_tile;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackedBits {
    rows: usize,
    width: usize,
    data: Vec<u8>,
}
impl PackedBits {
    pub fn new(rows: usize, width: usize, data: Vec<u8>) -> Result<Self, Error> {
        let result = Self { rows, width, data };
        result.validate()?;
        Ok(result)
    }
    pub fn from_rows(values: &[u128], width: usize) -> Result<Self, Error> {
        if width > 128 || values.len() > (1usize << MAX_LOG_ROWS) {
            return Err(Error::Width);
        }
        let mut result = Self {
            rows: values.len(),
            width,
            data: vec![0; (values.len() * width).div_ceil(8)],
        };
        for (row, &value) in values.iter().enumerate() {
            if width < 128 && value >> width != 0 {
                return Err(Error::OutOfRange);
            }
            for column in 0..width {
                result.set_bit(column * values.len() + row, ((value >> column) & 1) != 0);
            }
        }
        Ok(result)
    }
    pub fn validate(&self) -> Result<(), Error> {
        if self.width > 128 || self.rows > (1usize << MAX_LOG_ROWS) {
            return Err(Error::Width);
        }
        let bits = self.rows.checked_mul(self.width).ok_or(Error::Length)?;
        if self.data.len() != bits.div_ceil(8) {
            return Err(Error::Length);
        }
        if bits % 8 != 0 && self.data.last().copied().unwrap_or(0) >> (bits % 8) != 0 {
            return Err(Error::Padding);
        }
        Ok(())
    }
    pub fn rows(&self) -> usize {
        self.rows
    }
    pub fn width(&self) -> usize {
        self.width
    }
    pub fn bytes(&self) -> &[u8] {
        &self.data
    }
    pub fn bit_len(&self) -> usize {
        self.rows * self.width
    }
    pub fn bit(&self, index: usize) -> bool {
        assert!(index < self.bit_len());
        self.data[index / 8] >> (index % 8) & 1 != 0
    }
    pub fn row(&self, row: usize) -> u128 {
        assert!(row < self.rows);
        (0..self.width).fold(0, |value, column| {
            value | ((self.bit(column * self.rows + row) as u128) << column)
        })
    }
    pub fn digest(&self) -> Digest {
        let mut hash = blake3::Hasher::new();
        hash.update(b"mikros-lookup-bit-oracle-v1");
        hash.update(&(self.rows as u64).to_le_bytes());
        hash.update(&(self.width as u64).to_le_bytes());
        hash.update(&self.data);
        *hash.finalize().as_bytes()
    }
    pub fn digest_parallel(&self) -> Digest {
        let mut hash = blake3::Hasher::new();
        hash.update(b"mikros-lookup-bit-oracle-v1");
        hash.update(&(self.rows as u64).to_le_bytes());
        hash.update(&(self.width as u64).to_le_bytes());
        hash.update_rayon(&self.data);
        *hash.finalize().as_bytes()
    }
    /// Same column-major bytes as from_rows, transposing eight rows at once.
    pub fn from_fn_parallel<F: Fn(usize) -> u128 + Sync>(
        rows: usize,
        width: usize,
        value: F,
    ) -> Result<Self, Error> {
        if width > 128 || rows > 1usize << MAX_LOG_ROWS {
            return Err(Error::Width);
        }
        if width == 1 {
            const CHUNK_BYTES: usize = 1024;
            let mut data = vec![0u8; rows.div_ceil(8)];
            let (whole, tail) = data.split_at_mut(rows / 8);
            let pack = |(chunk, dest): (usize, &mut [u8])| {
                let first = chunk * CHUNK_BYTES * 8;
                let mut seen = 0u128;
                for (i, dst) in dest.iter_mut().enumerate() {
                    let mut byte = 0u8;
                    for bit in 0..8 {
                        let x = value(first + 8 * i + bit);
                        seen |= x;
                        byte |= (x as u8) << bit;
                    }
                    *dst = byte;
                }
                seen
            };
            let mut seen = if whole.len() <= CHUNK_BYTES {
                pack((0, whole))
            } else {
                whole
                    .par_chunks_mut(CHUNK_BYTES)
                    .enumerate()
                    .map(pack)
                    .reduce(|| 0, |a, b| a | b)
            };
            if let [last] = tail {
                for bit in 0..rows % 8 {
                    let x = value((rows / 8) * 8 + bit);
                    seen |= x;
                    *last |= (x as u8) << bit;
                }
            }
            // Validate full u128 values before accepting their packed low bits.
            if seen > 1 {
                return Err(Error::OutOfRange);
            }
            return Self::new(rows, width, data);
        }
        if !rows.is_multiple_of(8) {
            return Self::from_rows(&(0..rows).map(value).collect::<Vec<_>>(), width);
        }
        let stride = rows / 8;
        let mut data = vec![0u8; stride * width];
        let address = data.as_mut_ptr() as usize;
        const TILE_GROUPS: usize = 64;
        if width >= 16 && stride >= 2 * TILE_GROUPS {
            (0..stride.div_ceil(TILE_GROUPS))
                .into_par_iter()
                .with_min_len(4)
                .try_for_each_init(
                    || vec![0u8; width * TILE_GROUPS],
                    |tile, index| {
                        let start = index * TILE_GROUPS;
                        let groups = (stride - start).min(TILE_GROUPS);
                        for group in 0..groups {
                            let values =
                                std::array::from_fn(|row| value(8 * (start + group) + row));
                            encode_group(width, values, |column, byte| {
                                tile[column * TILE_GROUPS + group] = byte;
                            })?;
                        }
                        for (column, plane) in tile.chunks_exact(TILE_GROUPS).enumerate() {
                            // SAFETY: This tile owns a disjoint group range
                            // in every output plane. The source is local.
                            unsafe {
                                std::ptr::copy_nonoverlapping(
                                    plane.as_ptr(),
                                    (address as *mut u8).add(column * stride + start),
                                    groups,
                                );
                            }
                        }
                        Ok::<(), Error>(())
                    },
                )?;
            return Self::new(rows, width, data);
        }
        (0..stride)
            .into_par_iter()
            .with_min_len(1024)
            .try_for_each(|group| {
                let values = std::array::from_fn(|r| value(group * 8 + r));
                encode_group(width, values, |column, byte| {
                    let offset = column * stride + group;
                    // SAFETY: A group owns its distinct byte in every plane.
                    unsafe { *((address as *mut u8).add(offset)) = byte };
                })
            })?;
        Self::new(rows, width, data)
    }
    pub(crate) fn set_bit(&mut self, index: usize, value: bool) {
        let mask = 1 << (index % 8);
        if value {
            self.data[index / 8] |= mask;
        } else {
            self.data[index / 8] &= !mask;
        }
    }
}

#[inline]
fn encode_group(
    width: usize,
    values: [u128; 8],
    mut write: impl FnMut(usize, u8),
) -> Result<(), Error> {
    if width < 128 && values.iter().any(|x| x >> width != 0) {
        return Err(Error::OutOfRange);
    }
    for byte in 0..width.div_ceil(8) {
        let row_bytes = values.map(|value| (value >> (byte * 8)) as u8);
        for (bit, plane) in transpose8(u64::from_le_bytes(row_bytes))
            .to_le_bytes()
            .into_iter()
            .take(8.min(width - byte * 8))
            .enumerate()
        {
            write(byte * 8 + bit, plane);
        }
    }
    Ok(())
}

#[inline]
pub(crate) fn transpose8(mut value: u64) -> u64 {
    let t = (value ^ (value >> 7)) & 0x00aa00aa00aa00aa;
    value ^= t ^ (t << 7);
    let t = (value ^ (value >> 14)) & 0x0000cccc0000cccc;
    value ^= t ^ (t << 14);
    let t = (value ^ (value >> 28)) & 0x00000000f0f0f0f0;
    value ^= t ^ (t << 28);
    value
}

#[inline]
pub(crate) fn decode_eight(bits: &PackedBits, group: usize) -> [u128; 8] {
    if !bits.rows().is_multiple_of(8) {
        return std::array::from_fn(|r| {
            let row = group * 8 + r;
            if row < bits.rows() { bits.row(row) } else { 0 }
        });
    }
    let stride = bits.rows() / 8;
    let mut rows = [0u128; 8];
    for byte in 0..bits.width().div_ceil(8) {
        let mut word = 0u64;
        for bit in 0..8.min(bits.width() - byte * 8) {
            word |= (bits.bytes()[(byte * 8 + bit) * stride + group] as u64) << (8 * bit);
        }
        let values = transpose8(word);
        for r in 0..8 {
            rows[r] |= (((values >> (r * 8)) & 255) as u128) << (byte * 8);
        }
    }
    rows
}

/// Decode byte-aligned K2/K4 planes directly into little-endian packed rows.
/// Logical three-bit inputs use a zero fourth plane.
pub(crate) fn decode_subbyte_aligned_into(bits: &PackedBits, dest: &mut [u8], out_bits: usize) {
    assert!(bits.rows.is_multiple_of(8));
    assert_eq!(dest.len(), bits.rows / 8 * out_bits);
    #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
    if bits.rows >= 1024 && bits.rows.is_multiple_of(decode_aarch64::ROWS) {
        match (bits.width, out_bits) {
            (2, 2) => return decode_aarch64::decode_subbyte::<2>(bits, dest),
            (3 | 4, 4) => return decode_aarch64::decode_subbyte::<4>(bits, dest),
            _ => unreachable!("invalid subbyte leaf widths"),
        }
    }
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "avx512vbmi",
        target_feature = "gfni"
    ))]
    if bits.rows >= 1024 && bits.rows.is_multiple_of(64) {
        match (bits.width, out_bits) {
            (2, 2) => return decode_x86::decode_subbyte::<2, 2>(bits, dest),
            (3, 4) => return decode_x86::decode_subbyte::<4, 3>(bits, dest),
            (4, 4) => return decode_x86::decode_subbyte::<4, 4>(bits, dest),
            _ => unreachable!("invalid subbyte leaf widths"),
        }
    }
    match (bits.width, out_bits) {
        (2, 2) => decode_subbyte_groups::<2, 2>(bits, dest),
        (3, 4) => decode_subbyte_groups::<4, 3>(bits, dest),
        (4, 4) => decode_subbyte_groups::<4, 4>(bits, dest),
        _ => unreachable!("invalid subbyte leaf widths"),
    }
}

fn decode_subbyte_groups<const WIDTH: usize, const PLANES: usize>(
    bits: &PackedBits,
    dest: &mut [u8],
) {
    let stride = bits.rows / 8;
    let planes: [&[u8]; PLANES] =
        std::array::from_fn(|column| &bits.data[column * stride..(column + 1) * stride]);
    let decode = |(group, output): (usize, &mut [u8])| {
        let mut word = 0u32;
        for (column, plane) in planes.iter().enumerate() {
            word |= spread_plane::<WIDTH>(plane[group]) << column;
        }
        output.copy_from_slice(&word.to_le_bytes()[..WIDTH]);
    };
    const MIN_GROUPS: usize = 256;
    if stride <= MIN_GROUPS {
        dest.chunks_exact_mut(WIDTH).enumerate().for_each(decode);
    } else {
        dest.par_chunks_exact_mut(WIDTH)
            .enumerate()
            .with_min_len(MIN_GROUPS)
            .for_each(decode);
    }
}

#[cfg(all(target_arch = "x86_64", target_feature = "bmi2"))]
#[inline]
fn spread_plane<const WIDTH: usize>(plane: u8) -> u32 {
    let mask = if WIDTH == 2 { 0x5555 } else { 0x1111_1111 };
    // SAFETY: the compile-time target enables BMI2.
    unsafe { std::arch::x86_64::_pdep_u32(u32::from(plane), mask) }
}

#[cfg(not(all(target_arch = "x86_64", target_feature = "bmi2")))]
#[inline]
fn spread_plane<const WIDTH: usize>(plane: u8) -> u32 {
    let word = u32::from(plane);
    if WIDTH == 2 {
        let word = (word | (word << 4)) & 0x0f0f;
        let word = (word | (word << 2)) & 0x3333;
        (word | (word << 1)) & 0x5555
    } else {
        let word = (word | (word << 12)) & 0x000f_000f;
        let word = (word | (word << 6)) & 0x0303_0303;
        (word | (word << 3)) & 0x1111_1111
    }
}

/// Decode a bit oracle into consecutive little-endian rows of the chosen width.
/// A wider destination row is zero-extended, as are any padding rows.
pub(crate) fn decode_rows_into(bits: &PackedBits, dest: &mut [u8], out_bits: usize) {
    assert!(matches!(out_bits, 8 | 16 | 32 | 64) && bits.width <= out_bits);
    let stride = out_bits / 8;
    assert!(dest.len().is_multiple_of(stride) && dest.len() / stride >= bits.rows);
    if bits.width == 0 {
        dest.fill(0);
        return;
    }
    let (active, padding) = dest.split_at_mut(bits.rows * stride);
    padding.fill(0);
    match stride {
        1 => decode_rows::<1>(bits, active),
        2 => decode_rows::<2>(bits, active),
        4 => decode_rows::<4>(bits, active),
        8 => decode_rows::<8>(bits, active),
        _ => unreachable!(),
    }
}

fn decode_rows<const STRIDE: usize>(bits: &PackedBits, dest: &mut [u8]) {
    let full_rows = (bits.rows / 8) * 8;
    let (groups, tail) = dest.split_at_mut(full_rows * STRIDE);
    if full_rows == bits.rows {
        #[cfg(all(target_arch = "aarch64", target_endian = "little"))]
        if full_rows >= 1024 && full_rows.is_multiple_of(decode_aarch64::ROWS) {
            return decode_aarch64::decode::<STRIDE>(bits, groups);
        }
        let native_byte_rows = cfg!(all(
            target_arch = "x86_64",
            target_feature = "avx512f",
            target_feature = "avx512bw",
            target_feature = "avx512vbmi"
        )) && full_rows.is_multiple_of(64);
        if full_rows >= 1024 && (STRIDE > 1 || native_byte_rows) {
            decode_aligned_tiles::<STRIDE>(bits, groups);
        } else {
            decode_groups::<STRIDE, true>(bits, groups);
        }
    } else {
        decode_groups::<STRIDE, false>(bits, groups);
    }
    for (i, row) in tail.chunks_exact_mut(STRIDE).enumerate() {
        row.copy_from_slice(&bits.row(full_rows + i).to_le_bytes()[..STRIDE]);
    }
}

fn decode_aligned_tiles<const STRIDE: usize>(bits: &PackedBits, dest: &mut [u8]) {
    #[cfg(all(
        target_arch = "x86_64",
        target_feature = "avx512f",
        target_feature = "avx512bw",
        target_feature = "avx512vbmi"
    ))]
    if bits.rows.is_multiple_of(64) {
        return decode_x86::decode::<STRIDE>(bits, dest);
    }
    const GROUPS: usize = 64;
    let row_group_bytes = 8 * STRIDE;
    let column_bytes = bits.rows / 8;
    dest.par_chunks_mut(GROUPS * row_group_bytes)
        .enumerate()
        .with_min_len(4)
        .for_each(|(tile, dest)| {
            let start = tile * GROUPS;
            let groups = dest.len() / row_group_bytes;
            // Read one contiguous cache line at a time from each bit plane.
            // The transpose then reads a small local buffer even when the
            // original planes are separated by the same cache-set stride.
            let mut planes = [[[0u8; GROUPS]; 8]; STRIDE];
            for (column, plane) in planes.iter_mut().flatten().take(bits.width).enumerate() {
                let offset = column * column_bytes + start;
                plane[..groups].copy_from_slice(&bits.data[offset..offset + groups]);
            }
            for (group, row) in dest.chunks_exact_mut(row_group_bytes).enumerate() {
                let words: [u64; STRIDE] = std::array::from_fn(|byte| {
                    let plane_bytes = std::array::from_fn(|bit| planes[byte][bit][group]);
                    transpose8(u64::from_le_bytes(plane_bytes))
                });
                write_decoded_group(words, row);
            }
        });
}

fn decode_groups<const STRIDE: usize, const ALIGNED: bool>(bits: &PackedBits, dest: &mut [u8]) {
    let group_bytes = 8 * STRIDE;
    let decode = |(group, row): (usize, &mut [u8])| {
        let mut words = [0; STRIDE];
        for (byte, word) in words[..bits.width.div_ceil(8)].iter_mut().enumerate() {
            let mut planes = [0; 8];
            let first = 8 * byte;
            for (bit, plane) in planes[..(bits.width - first).min(8)].iter_mut().enumerate() {
                let column = first + bit;
                *plane = if ALIGNED {
                    bits.data[column * (bits.rows / 8) + group]
                } else {
                    // All groups here own eight valid bits in each plane.
                    let start = column * bits.rows;
                    let i = start / 8 + group;
                    let shift = start % 8;
                    if shift == 0 {
                        bits.data[i]
                    } else {
                        (bits.data[i] >> shift) | (bits.data[i + 1] << (8 - shift))
                    }
                };
            }
            *word = transpose8(u64::from_le_bytes(planes));
        }
        write_decoded_group(words, row);
    };
    const MIN_GROUPS: usize = 256;
    if dest.len() <= MIN_GROUPS * group_bytes {
        dest.chunks_exact_mut(group_bytes)
            .enumerate()
            .for_each(decode);
    } else {
        dest.par_chunks_exact_mut(group_bytes)
            .enumerate()
            .with_min_len(MIN_GROUPS)
            .for_each(decode);
    }
}

/// Each word contains one byte of each row. Interleave whole row bytes at
/// once on x86-64, where SSE2 is part of the base instruction set.
#[inline]
fn write_decoded_group<const STRIDE: usize>(words: [u64; STRIDE], dest: &mut [u8]) {
    if STRIDE == 1 {
        dest.copy_from_slice(&words[0].to_le_bytes());
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        use std::arch::x86_64::{
            __m128i, _mm_cvtsi64_si128, _mm_storeu_si128, _mm_unpackhi_epi16, _mm_unpackhi_epi32,
            _mm_unpacklo_epi8, _mm_unpacklo_epi16, _mm_unpacklo_epi32,
        };
        debug_assert_eq!(dest.len(), 8 * STRIDE);
        // SAFETY: SSE2 is available on x86-64. At strides 2, 4 and 8 we write
        // exactly 1, 2 and 4 complete unaligned 16-byte blocks respectively.
        unsafe {
            let pair = |i: usize| {
                _mm_unpacklo_epi8(
                    _mm_cvtsi64_si128(words[i] as i64),
                    _mm_cvtsi64_si128(words[i + 1] as i64),
                )
            };
            let ptr = dest.as_mut_ptr().cast::<__m128i>();
            let a = pair(0);
            if STRIDE == 2 {
                _mm_storeu_si128(ptr, a);
                return;
            }
            let b = pair(2);
            let lo = _mm_unpacklo_epi16(a, b);
            let hi = _mm_unpackhi_epi16(a, b);
            if STRIDE == 4 {
                _mm_storeu_si128(ptr, lo);
                _mm_storeu_si128(ptr.add(1), hi);
                return;
            }
            let c = pair(4);
            let d = pair(6);
            let lo2 = _mm_unpacklo_epi16(c, d);
            let hi2 = _mm_unpackhi_epi16(c, d);
            _mm_storeu_si128(ptr, _mm_unpacklo_epi32(lo, lo2));
            _mm_storeu_si128(ptr.add(1), _mm_unpackhi_epi32(lo, lo2));
            _mm_storeu_si128(ptr.add(2), _mm_unpacklo_epi32(hi, hi2));
            _mm_storeu_si128(ptr.add(3), _mm_unpackhi_epi32(hi, hi2));
        }
    }
    #[cfg(not(target_arch = "x86_64"))]
    for (i, row) in dest.chunks_exact_mut(STRIDE).enumerate() {
        for (byte, word) in row.iter_mut().zip(words) {
            *byte = (word >> (8 * i)) as u8;
        }
    }
}

pub fn bits_for(max_inclusive: usize) -> usize {
    (usize::BITS - max_inclusive.leading_zeros()) as usize
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn binary_from_fn_preserves_rows_and_validates_full_values() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let value = |i: usize| ((i ^ (i >> 2) ^ (i >> 5)) & 1) as u128;
        for rows in [0, 1, 7, 8, 9, 8192, 8209] {
            let calls: Vec<_> = (0..rows).map(|_| AtomicUsize::new(0)).collect();
            let actual = PackedBits::from_fn_parallel(rows, 1, |i| {
                calls[i].fetch_add(1, Ordering::Relaxed);
                value(i)
            })
            .unwrap();
            let expected =
                PackedBits::from_rows(&(0..rows).map(value).collect::<Vec<_>>(), 1).unwrap();
            assert_eq!(actual, expected);
            assert!(calls.iter().all(|count| count.load(Ordering::Relaxed) == 1));
            if rows != 0 {
                for invalid_row in [0, rows - 1] {
                    let invalid = PackedBits::from_fn_parallel(rows, 1, |i| {
                        if i == invalid_row {
                            1u128 << 127
                        } else {
                            value(i)
                        }
                    });
                    assert!(matches!(invalid, Err(Error::OutOfRange)));
                }
            }
        }
    }

    fn check_decode(rows: usize, width: usize, out_bits: usize) {
        let mask = (1u128 << width) - 1;
        let value = |i: usize| {
            let x = (i as u64 + 1).wrapping_mul(0x9e37_79b9_7f4a_7c15);
            u128::from(x ^ x.rotate_right(25)) & mask
        };
        let bits = PackedBits::from_fn_parallel(rows, width, value).unwrap();
        if rows >= 1024 && width >= 16 {
            let expected =
                PackedBits::from_rows(&(0..rows).map(value).collect::<Vec<_>>(), width).unwrap();
            assert_eq!(bits, expected);
        }
        let stride = out_bits / 8;
        for padding in [0, 9] {
            let mut actual = vec![0xa5; (rows + padding) * stride];
            decode_rows_into(&bits, &mut actual, out_bits);
            for (index, row) in actual.chunks_exact(stride).enumerate() {
                let expected = if index < rows { value(index) } else { 0 };
                assert_eq!(row, &expected.to_le_bytes()[..stride]);
            }
        }
    }

    #[test]
    fn row_major_decode_matches_source_values_and_zero_padding() {
        for out_bits in [8, 16, 32, 64] {
            check_decode(1152, out_bits - 3, out_bits);
            check_decode(4352, out_bits, out_bits);
            for width in [0, 1, 7, 8, out_bits / 2 + 1, out_bits - 1, out_bits] {
                for rows in [0, 1, 7, 8, 9, 16, 31, 64, 65] {
                    check_decode(rows, width, out_bits);
                }
            }
        }
        check_decode(4096, 32, 32);
        check_decode(1088, 13, 16);
        check_decode(1088, 21, 32);
        check_decode(1088, 33, 64);
        check_decode(1088, 64, 64);
        check_decode(4097, 61, 64);
        check_decode(4176, 61, 64);
        #[cfg(target_arch = "aarch64")]
        rayon::ThreadPoolBuilder::new()
            .num_threads(1)
            .build()
            .unwrap()
            .install(|| {
                check_decode(4352, 13, 16);
                check_decode(1 << 19, 29, 32);
            });
    }

    #[test]
    fn aligned_subbyte_decode_matches_packed_rows_across_tiles() {
        for (width, out_bits) in [(2, 2), (3, 4), (4, 4)] {
            for rows in [1024, 4352] {
                let value =
                    |i: usize| ((i * 293) ^ (i >> 2) ^ (i >> 7)) as u128 & ((1 << width) - 1);
                let bits = PackedBits::from_fn_parallel(rows, width, value).unwrap();
                let mut encoded = vec![0xa5; rows * out_bits / 8];
                decode_subbyte_aligned_into(&bits, &mut encoded, out_bits);
                for i in 0..rows {
                    let offset = i * out_bits;
                    assert_eq!(
                        u128::from(encoded[offset / 8] >> (offset % 8) & ((1 << out_bits) - 1)),
                        value(i)
                    );
                }
            }
        }
    }
}
