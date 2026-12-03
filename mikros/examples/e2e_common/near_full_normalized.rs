//! The near-full binary circuit in row-aligned normalized R1CS order.
//!
//! Each output is stored at its constraint row. Multiplication rows form
//! a prefix, addition rows a suffix, and the constant and 256 inputs occupy
//! the middle. Both gate types use the same two routed operand blocks.

use super::near_full_circuit;
use flock_field::F128;
use std::ops::Range;

pub const RECIPE_DOMAIN: &[u8] = b"near-full-binary-normalized-r1cs-copy-cycles-v1";

#[derive(Clone, Copy, Debug)]
pub struct NormalizedLayout {
    n: usize,
    gates: usize,
    mul_end: usize,
    add_start: usize,
}

impl NormalizedLayout {
    pub fn new(log: usize) -> Self {
        let n = near_full_circuit::row_count(log);
        assert!(n <= usize::MAX / 4, "normalized near-full copy domain");
        let gates = near_full_circuit::gate_count(log);
        Self {
            n,
            gates,
            mul_end: gates.div_ceil(2),
            add_start: n - gates / 2,
        }
    }

    #[inline]
    pub fn n(&self) -> usize {
        self.n
    }

    #[inline]
    pub fn gate_count(&self) -> usize {
        self.gates
    }

    #[inline]
    pub fn mul_range(&self) -> Range<usize> {
        0..self.mul_end
    }

    #[inline]
    pub fn add_range(&self) -> Range<usize> {
        self.add_start..self.n
    }

    #[inline]
    pub fn constant_row(&self) -> usize {
        self.mul_end
    }

    #[inline]
    pub fn output_row(&self) -> usize {
        self.gate_row(self.gates - 1)
    }

    #[inline]
    fn gate_row(&self, gate: usize) -> usize {
        debug_assert!(gate < self.gates);
        if gate & 1 == 0 {
            gate / 2
        } else {
            self.add_start + gate / 2
        }
    }

    #[inline]
    fn row_gate(&self, row: usize) -> Option<usize> {
        if row < self.mul_end {
            Some(2 * row)
        } else if row >= self.add_start {
            Some(2 * (row - self.add_start) + 1)
        } else {
            None
        }
    }

    #[inline]
    fn first_right_use_or_anchor(&self, input: usize) -> usize {
        let gate = near_full_circuit::right_gate_in_block(input, 0);
        if gate < self.gates {
            2 * self.n + self.gate_row(gate)
        } else {
            self.constant_row() + input
        }
    }

    /// Return the public successor in the copy cycles of [w | u_L | u_R | 0].
    /// Each assignment position anchors a cycle of all its routed reads.
    /// The source of both reads on every nongate row is the constant one.
    #[inline]
    pub fn sigma(&self, index: usize) -> usize {
        let n = self.n;
        assert!(index < 4 * n, "normalized near-full copy position");
        let segment = index / n;
        let row = index % n;
        let constant = self.constant_row();
        match (segment, self.row_gate(row)) {
            (0, Some(gate)) => {
                if gate + 1 < self.gates {
                    n + self.gate_row(gate + 1)
                } else {
                    index
                }
            }
            (0, None) if row == constant => n + constant,
            (0, None) if row - constant == near_full_circuit::first_left_input() => {
                n + self.gate_row(0)
            }
            (0, None) => self.first_right_use_or_anchor(row - constant),
            (1, Some(0)) => self.first_right_use_or_anchor(near_full_circuit::first_left_input()),
            (1, Some(gate)) => self.gate_row(gate - 1),
            (1, None) => {
                if row + 1 < self.add_start {
                    index + 1
                } else {
                    2 * n + constant
                }
            }
            (2, Some(gate)) => {
                let input = near_full_circuit::right_input(gate);
                let block = gate / near_full_circuit::INPUTS + 1;
                let next = block * near_full_circuit::INPUTS
                    + near_full_circuit::right_gate_in_block(input, block);
                if next < self.gates {
                    2 * n + self.gate_row(next)
                } else {
                    constant + input
                }
            }
            (2, None) => {
                if row + 1 < self.add_start {
                    index + 1
                } else {
                    constant
                }
            }
            (3, _) => index,
            _ => unreachable!(),
        }
    }

    /// Build [w | u_L | u_R | 0] in one chronological pass, with
    /// 128 consecutive bits per raw word and no unpacked witness buffer.
    pub fn witness(&self, seed: u64) -> Vec<F128> {
        let n = self.n;
        let mut words = vec![F128::ZERO; 4 * n / 128];
        let constant = self.constant_row();
        write_one(&mut words, constant);
        let inputs: [bool; near_full_circuit::INPUTS] =
            std::array::from_fn(|i| near_full_circuit::input_bit(seed, i + 1));
        for (i, &value) in inputs.iter().enumerate() {
            if value {
                write_one(&mut words, constant + i + 1);
            }
        }
        for row in constant..self.add_start {
            write_one(&mut words, n + row);
            write_one(&mut words, 2 * n + row);
        }

        let mut left = inputs[near_full_circuit::first_left_input() - 1];
        for gate in 0..self.gates {
            let right = inputs[near_full_circuit::right_input(gate) - 1];
            let row = self.gate_row(gate);
            if left {
                write_one(&mut words, n + row);
            }
            if right {
                write_one(&mut words, 2 * n + row);
            }
            left = if gate & 1 == 0 {
                left & right
            } else {
                left ^ right
            };
            if left {
                write_one(&mut words, row);
            }
        }
        words
    }
}

#[inline]
fn write_one(words: &mut [F128], index: usize) {
    let word = &mut words[index / 128];
    let mask = 1u64 << (index & 63);
    if index & 64 == 0 {
        word.lo |= mask;
    } else {
        word.hi |= mask;
    }
}

#[cfg(test)]
mod tests {
    use super::{near_full_circuit::compact_value, *};

    fn assignment_row(layout: NormalizedLayout, compact_index: usize) -> usize {
        if compact_index <= near_full_circuit::INPUTS {
            layout.constant_row() + compact_index
        } else {
            layout.gate_row(compact_index - near_full_circuit::INPUTS - 1)
        }
    }

    #[test]
    fn normalized_witness_keeps_the_original_relation_and_statement() {
        for log in [9, 10, 14] {
            let layout = NormalizedLayout::new(log);
            let n = layout.n();
            assert_eq!(
                layout.mul_range().len() + layout.add_range().len(),
                layout.gate_count()
            );
            assert_eq!(
                layout.add_range().start - layout.mul_range().end,
                near_full_circuit::INPUTS + 1
            );
            for seed in [0, 97, u64::MAX] {
                let words = layout.witness(seed);
                let reference = near_full_circuit::compact_witness(log, seed);
                for i in 0..n {
                    assert_eq!(
                        compact_value(&words, assignment_row(layout, i)),
                        compact_value(&reference, i)
                    );
                }
                let one = compact_value(&words, layout.constant_row());
                assert!(one);
                assert_eq!(
                    compact_value(&words, layout.output_row()),
                    near_full_circuit::public_output(log, seed)
                );
                for row in 0..n {
                    let left = compact_value(&words, n + row);
                    let right = compact_value(&words, 2 * n + row);
                    let output = compact_value(&words, row);
                    let (a, b) = if let Some(gate) = layout.row_gate(row) {
                        let [i, j] = near_full_circuit::gate_operands(log, gate);
                        assert_eq!(left, compact_value(&reference, i));
                        assert_eq!(right, compact_value(&reference, j));
                        if gate & 1 == 0 {
                            (left, right)
                        } else {
                            (left ^ right, one)
                        }
                    } else {
                        assert_eq!((left, right), (one, one));
                        (output, one)
                    };
                    assert_eq!(a & b, output);
                }
                assert!(words[3 * n / 128..].iter().all(|word| word.is_zero()));
                for index in 0..4 * n {
                    assert_eq!(
                        compact_value(&words, index),
                        compact_value(&words, layout.sigma(index))
                    );
                }
            }
        }
    }

    #[test]
    fn sigma_is_one_cycle_per_source_and_detects_corrupted_reads() {
        for log in [9, 10, 14] {
            let layout = NormalizedLayout::new(log);
            let n = layout.n();
            let mut sources = (0..4 * n).collect::<Vec<_>>();
            for row in 0..n {
                let operands = layout.row_gate(row).map_or([0, 0], |gate| {
                    near_full_circuit::gate_operands(log, gate)
                });
                sources[n + row] = assignment_row(layout, operands[0]);
                sources[2 * n + row] = assignment_row(layout, operands[1]);
            }
            let mut cycle_sizes = vec![0; 4 * n];
            for &source in &sources {
                cycle_sizes[source] += 1;
            }
            let mut seen = vec![false; 4 * n];
            for source in 0..4 * n {
                if cycle_sizes[source] == 0 {
                    continue;
                }
                let mut position = source;
                for _ in 0..cycle_sizes[source] {
                    assert_eq!(sources[position], source);
                    assert!(!seen[position]);
                    seen[position] = true;
                    position = layout.sigma(position);
                }
                assert_eq!(position, source);
            }
            assert!(seen.into_iter().all(|visited| visited));
        }

        let layout = NormalizedLayout::new(9);
        let n = layout.n();
        let words = layout.witness(97);
        for index in n..3 * n {
            let next = layout.sigma(index);
            assert_ne!(next, index);
            let changed = !compact_value(&words, index);
            assert_ne!(changed, compact_value(&words, next));
        }
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn near_full_dimensions_do_not_allocate_the_billion_row_layout() {
        let layout = NormalizedLayout::new(30);
        let n = 1usize << 30;
        assert_eq!(layout.n(), n);
        assert_eq!(layout.gate_count(), n - 257);
        assert_eq!(layout.mul_range(), 0..n / 2 - 128);
        assert_eq!(layout.add_range(), n / 2 + 129..n);
        assert_eq!(layout.output_row(), n / 2 - 129);
        assert_eq!(layout.sigma(layout.output_row()), layout.output_row());
        assert_eq!(layout.sigma(4 * n - 1), 4 * n - 1);
    }
}
