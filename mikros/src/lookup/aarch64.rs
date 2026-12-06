//! Compact challenge-dependent maps for packed inner products on Apple Silicon.

use core::mem::MaybeUninit;
use flock_field::F256Unreduced;

use super::{F128, KAPPA, ROW_BYTES};

pub(super) struct CompactBindingTable {
    data: Box<[[F128; 16]; KAPPA / 4]>,
}

impl CompactBindingTable {
    pub(super) fn new(weights: &[F128; KAPPA]) -> Self {
        let mut data: Box<[[F128; 16]; KAPPA / 4]> = vec![[F128::ZERO; 16]; KAPPA / 4]
            .into_boxed_slice()
            .try_into()
            .unwrap();
        for (weights, table) in weights.chunks_exact(4).zip(data.iter_mut()) {
            for value in 1usize..16 {
                table[value] =
                    table[value & (value - 1)] + weights[value.trailing_zeros() as usize];
            }
        }
        Self { data }
    }

    #[inline]
    fn project(&self, row: &[u8; ROW_BYTES]) -> F128 {
        let parts = row.as_chunks::<4>().0;
        let mut sums = [F128::ZERO; 4];
        for (part, table) in parts.iter().zip(self.data.as_chunks::<8>().0) {
            let part = u32::from_le_bytes(*part) as usize;
            for (j, sum) in sums.iter_mut().enumerate() {
                *sum += table[j][(part >> (4 * j)) & 15];
                *sum += table[j + 4][(part >> (16 + 4 * j)) & 15];
            }
        }
        (sums[0] + sums[1]) + (sums[2] + sums[3])
    }

    fn project_rows(&self, input: &[u8], output: &mut [MaybeUninit<F128>]) {
        debug_assert_eq!(input.len(), output.len() * ROW_BYTES);
        for (row, out) in input.as_chunks::<ROW_BYTES>().0.iter().zip(output) {
            out.write(self.project(row));
        }
    }
}

/// Project each source with its 8 KiB map, then consume both tiles in cache.
pub(super) fn project_pair(
    a_table: &CompactBindingTable,
    b_table: &CompactBindingTable,
    a: &[u8],
    b: &[u8],
    a_out: &mut [MaybeUninit<F128>],
    b_out: &mut [MaybeUninit<F128>],
) -> [F256Unreduced; 2] {
    a_table.project_rows(a, a_out);
    b_table.project_rows(b, b_out);
    // SAFETY: project_rows initialized every element. The output slices
    // are separately borrowed and remain initialized for the message scan.
    unsafe {
        let a = core::slice::from_raw_parts(a_out.as_ptr().cast::<F128>(), a_out.len());
        let b = core::slice::from_raw_parts(b_out.as_ptr().cast::<F128>(), b_out.len());
        crate::inner_product::native_message_chunk(a, b)
    }
}
