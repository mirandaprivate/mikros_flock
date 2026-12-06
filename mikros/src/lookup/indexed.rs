//! Indexed lookup via packed permutation (Appendix `appx:lookup-comparison`
//! in the Mikros IACR paper). Packed inputs use Algorithm 3 (`alg:permutation`).
//! The access schedule and counter labels are public
//! preprocessing. Every witness-dependent encoding and polynomial coefficient
//! is constructed inside `prove`. Both terminal equations refer to the original
//! query/table bit oracles; their PCS authentication is the caller's obligation.
use crate::{
    Digest, Error,
    bits::{PackedBits, decode_rows_into},
    claims::{LinearQuery, OracleSpec},
    field::{FastField, SmallField, raw},
    packed, permutation,
    profile::Timings as KernelTimings,
};
use flock_field::{F128, F256Unreduced};
use flock_multilinear::{IndexOrder, eq_table};
use flock_transcript::challenger::Challenger;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use std::time::Instant;

fn ms(t: Instant) -> f64 {
    t.elapsed().as_secs_f64() * 1000.0
}
fn power(mut x: F128, mut n: u128) -> F128 {
    let mut y = F128::ONE;
    while n != 0 {
        if n & 1 != 0 {
            y *= x;
        }
        x = x.square();
        n >>= 1;
    }
    y
}
fn frobenius(mut x: F128, n: usize) -> F128 {
    for _ in 0..n {
        x = x.square();
    }
    x
}

/// Exact prime divisors of 2^b-1 for every supported position field. Testing
/// all these divisors certifies full multiplicative order, not just degree.
fn prime_divisors(bits: usize) -> &'static [u128] {
    match bits {
        1 => &[],
        2 => &[3],
        4 => &[3, 5],
        8 => &[3, 5, 17],
        16 => &[3, 5, 17, 257],
        32 => &[3, 5, 17, 257, 65537],
        _ => unreachable!("position field is at most 32 bits"),
    }
}
fn primitive(field: &SmallField) -> Result<(u128, F128), Error> {
    let order = (1u128 << field.bits) - 1;
    for coordinate in 1..=order {
        let x = field.embed(coordinate);
        if power(x, order) == F128::ONE
            && prime_divisors(field.bits)
                .iter()
                .all(|p| power(x, order / p) != F128::ONE)
        {
            return Ok((coordinate, x));
        }
    }
    Err(Error::Constraint)
}

/// Inverse of a real subfield embedding, obtained by F2 Gaussian elimination.
/// F128 polynomial bits are never interpreted as smaller-field coordinates.
struct Coordinates {
    pivots: [(u128, u128); 128],
}

/// Public tuple coordinates in little-endian row order, without segment padding.
struct PublicTags {
    bytes: Vec<u8>,
    rows: usize,
    bits: usize,
}

impl PublicTags {
    fn new(rows: usize, bits: usize) -> Result<Self, Error> {
        let bytes = rows.checked_mul(bits).ok_or(Error::Length)?.div_ceil(8);
        Ok(Self {
            bytes: vec![0; bytes],
            rows,
            bits,
        })
    }

    fn set(&mut self, row: usize, value: u128) {
        debug_assert!(row < self.rows && value >> self.bits == 0);
        let offset = row * self.bits;
        if self.bits < 8 {
            let shift = offset % 8;
            let mask = ((1u8 << self.bits) - 1) << shift;
            let byte = &mut self.bytes[offset / 8];
            *byte = (*byte & !mask) | ((value as u8) << shift);
        } else {
            let stride = self.bits / 8;
            self.bytes[offset / 8..offset / 8 + stride]
                .copy_from_slice(&value.to_le_bytes()[..stride]);
        }
    }

    fn get(&self, row: usize) -> u128 {
        if row >= self.rows {
            return 0;
        }
        let offset = row * self.bits / 8;
        let tail = &self.bytes[offset..];
        match self.bits {
            1 | 2 | 4 => u128::from((tail[0] >> (row * self.bits % 8)) & ((1 << self.bits) - 1)),
            8 => u128::from(tail[0]),
            16 => u128::from(u16::from_le_bytes(tail[..2].try_into().unwrap())),
            32 => u128::from(u32::from_le_bytes(tail[..4].try_into().unwrap())),
            64 => u128::from(u64::from_le_bytes(tail[..8].try_into().unwrap())),
            _ => unreachable!("unsupported tuple field width"),
        }
    }
}
impl Coordinates {
    fn new(field: &SmallField) -> Self {
        let mut out = Self {
            pivots: [(0, 0); 128],
        };
        for (i, &basis) in field.basis().iter().enumerate() {
            let mut x = raw(basis);
            let mut coordinate = 1u128 << i;
            while x != 0 {
                let p = 127 - x.leading_zeros() as usize;
                if out.pivots[p].0 == 0 {
                    out.pivots[p] = (x, coordinate);
                    break;
                }
                x ^= out.pivots[p].0;
                coordinate ^= out.pivots[p].1;
            }
            assert_ne!(x, 0, "subfield embedding basis is independent");
        }
        out
    }
    fn encode(&self, value: F128) -> Result<u128, Error> {
        let mut x = raw(value);
        let mut coordinate = 0;
        while x != 0 {
            let p = 127 - x.leading_zeros() as usize;
            if self.pivots[p].0 == 0 {
                return Err(Error::Constraint);
            }
            x ^= self.pivots[p].0;
            coordinate ^= self.pivots[p].1;
        }
        Ok(coordinate)
    }
}

fn access_address_bits(table_rows: usize, addresses: &[usize]) -> Result<usize, Error> {
    if table_rows == 0 || table_rows > 1usize << 30 || addresses.len() > 1usize << 30 {
        return Err(Error::Length);
    }
    if addresses.iter().any(|&address| address >= table_rows) {
        return Err(Error::OutOfRange);
    }
    Ok(unsigned_bits(table_rows - 1))
}

fn unsigned_bits(value: usize) -> usize {
    (usize::BITS - value.leading_zeros()) as usize
}

fn access_counts(table_rows: usize, addresses: &[usize]) -> (Vec<u128>, usize) {
    let mut counts = vec![0u128; table_rows];
    let mut max_access_count = 0usize;
    for &address in addresses {
        counts[address] += 1;
        max_access_count = max_access_count.max(counts[address] as usize);
    }
    (counts, max_access_count)
}

fn segment_len(query_rows: usize, table_rows: usize, tuple_bits: usize) -> Result<usize, Error> {
    let packing_width = 128 / tuple_bits;
    // Pad the two segments separately. The extra zero rows only appear on
    // small fixtures, to meet the minimum packed-permutation shape.
    let segment_len = table_rows
        .max(query_rows)
        .max(packing_width * packing_width / 2)
        .max(1)
        .next_power_of_two();
    let encoded_rows = segment_len.checked_mul(2).ok_or(Error::Length)?;
    permutation::CommittedStatement::new(encoded_rows, tuple_bits)?;
    Ok(segment_len)
}

fn allocate_tags(
    query_rows: usize,
    table_rows: usize,
    tuple_bits: usize,
) -> Result<[[PublicTags; 2]; 2], Error> {
    Ok([
        [
            PublicTags::new(query_rows, tuple_bits)?,
            PublicTags::new(table_rows, tuple_bits)?,
        ],
        [
            PublicTags::new(table_rows, tuple_bits)?,
            PublicTags::new(query_rows, tuple_bits)?,
        ],
    ])
}

fn value_byte_tables(value_coordinates: &[u128]) -> Vec<[u128; 256]> {
    value_coordinates
        .chunks(8)
        .map(|basis| {
            let mut table = [0u128; 256];
            for value in 1usize..1 << basis.len() {
                table[value] = table[value & (value - 1)] ^ basis[value.trailing_zeros() as usize];
            }
            table
        })
        .collect()
}

/// A checked public access schedule and the resulting tuple labels.
pub struct PublicSchedule {
    table_rows: usize,
    addresses: Vec<usize>,
    value_bits: usize,
    d: usize,
    address_bits: usize,
    counter_bits: usize,
    position_bits: usize,
    tuple_bits: usize,
    segment_len: usize,
    digest: Digest,
    value_byte_tables: Vec<[u128; 256]>,
    value_basis: Vec<F128>,
    tags: [[PublicTags; 2]; 2],
    last_reads: Vec<usize>,
    generator: F128,
    generator_order: u128,
    max_access_count: usize,
}
impl PublicSchedule {
    pub fn new(table_rows: usize, addresses: &[usize], value_bits: usize) -> Result<Self, Error> {
        Self::new_with_bound(table_rows, addresses, value_bits, false)
    }

    /// Use the maximum number of accesses to any one address to size its counter.
    /// Each address has its own counter sequence and a distinct tuple label.
    pub fn new_per_address(
        table_rows: usize,
        addresses: &[usize],
        value_bits: usize,
    ) -> Result<Self, Error> {
        Self::new_with_bound(table_rows, addresses, value_bits, true)
    }

    /// Assign a distinct rank to each read in address/time order. Every
    /// address makes a cycle on its ranks. The outgoing edge on its last
    /// read carries the table value and the other edges carry query values.
    ///
    /// Both sides have one tuple per rank. Equality at the first rank enforces
    /// the table value, then equality at each following rank propagates it.
    /// An unread address has no rank or query to constrain.
    pub fn new_exact_counters(
        table_rows: usize,
        addresses: &[usize],
        value_bits: usize,
    ) -> Result<Self, Error> {
        if !(1..=32).contains(&value_bits) {
            return Err(Error::Width);
        }
        let address_bits = access_address_bits(table_rows, addresses)?;
        let public_label_bits = unsigned_bits(addresses.len().saturating_sub(1));
        let tuple_bits = (value_bits + public_label_bits).next_power_of_two();
        if tuple_bits > 64 {
            return Err(Error::Capacity);
        }
        let kappa = 128 / tuple_bits;
        let segment_len = addresses.len().max(kappa * kappa).next_power_of_two();
        permutation::CommittedStatement::new(segment_len, tuple_bits)?;
        let tuple = SmallField::for_width(tuple_bits)?;
        // The value occupies the low coefficient positions in the actual
        // tuple basis. The terminal openings therefore use those same images
        // of the original source bits, including for non-power-of-two widths.
        let value_basis = tuple.basis()[..value_bits].to_vec();
        let (mut labels, max_access_count) = access_counts(table_rows, addresses);
        let read_tags = PublicTags::new(addresses.len(), tuple_bits)?;
        let write_tags = PublicTags::new(addresses.len(), tuple_bits)?;
        let mut tags = [
            [read_tags, PublicTags::new(0, tuple_bits)?],
            [write_tags, PublicTags::new(0, tuple_bits)?],
        ];
        let mut last_reads = vec![usize::MAX; table_rows];
        let mut start = 0u128;
        for label in &mut labels {
            let next = start + *label;
            *label = start;
            start = next;
        }
        debug_assert_eq!(start, addresses.len() as u128);
        for (i, &address) in addresses.iter().enumerate() {
            let label = &mut labels[address];
            tags[0][0].set(i, *label << value_bits);
            let previous = std::mem::replace(&mut last_reads[address], i);
            if previous != usize::MAX {
                tags[1][0].set(previous, *label << value_bits);
            }
            *label += 1;
        }
        let mut start = 0;
        for (&last, end) in last_reads.iter().zip(labels) {
            if last != usize::MAX {
                tags[1][0].set(last, start << value_bits);
            }
            start = end;
        }
        let mut hash = blake3::Hasher::new();
        hash.update(b"mikros-public-indexed-lookup-cyclic-ranked-schedule-v1");
        for x in [
            table_rows,
            addresses.len(),
            value_bits,
            public_label_bits,
            tuple_bits,
            segment_len,
        ] {
            hash.update(&(x as u64).to_le_bytes());
        }
        for &address in addresses {
            hash.update(&(address as u64).to_le_bytes());
        }
        Ok(Self {
            table_rows,
            addresses: addresses.to_vec(),
            value_bits,
            d: 0,
            address_bits,
            counter_bits: unsigned_bits(max_access_count),
            position_bits: public_label_bits,
            tuple_bits,
            segment_len,
            digest: *hash.finalize().as_bytes(),
            value_byte_tables: Vec::new(),
            value_basis,
            tags,
            last_reads,
            generator: F128::ZERO,
            generator_order: 0,
            max_access_count,
        })
    }

    fn new_with_bound(
        table_rows: usize,
        addresses: &[usize],
        value_bits: usize,
        per_address: bool,
    ) -> Result<Self, Error> {
        if ![1, 2, 4, 8, 16].contains(&value_bits) {
            return Err(Error::Width);
        }
        let address_bits = access_address_bits(table_rows, addresses)?;
        let mut d = (address_bits.div_ceil(value_bits) + 1).next_power_of_two();
        if value_bits * d > 32 {
            return Err(Error::Capacity);
        }
        // Use the same storage when generating the actual field counters.
        let (mut counters, max_access_count) = access_counts(table_rows, addresses);
        let bound = if per_address {
            max_access_count
        } else {
            addresses.len()
        } as u128;
        while value_bits * d <= 32 && ((1u128 << (value_bits * d)) - 1) <= bound {
            d *= 2;
        }
        let position_bits = value_bits.checked_mul(d).ok_or(Error::Capacity)?;
        if position_bits > 32 || !(128 / value_bits).is_multiple_of(4 * d) {
            return Err(Error::Capacity);
        }
        let tuple_bits = 2 * position_bits;
        let segment_len = segment_len(addresses.len(), table_rows, tuple_bits)?;
        let base = SmallField::for_width(value_bits)?;
        let position = FastField::for_width(position_bits)?;
        let tuple = FastField::for_width(tuple_bits)?;
        let coordinates = Coordinates::new(tuple.base);
        let beta = if d == 1 {
            F128::ONE
        } else {
            position.base.basis()[1]
        };
        // 1,beta,...,beta^(d-1) is a basis over the true embedded base field.
        let theta = power(beta, (d - 1) as u128);
        let vartheta = tuple.base.basis()[1];
        if frobenius(vartheta, position_bits) == vartheta {
            return Err(Error::Constraint);
        }
        let value_basis: Vec<_> = base.basis().iter().map(|&v| theta * v).collect();
        let value_coordinates = value_basis
            .iter()
            .map(|&v| coordinates.encode(v))
            .collect::<Result<Vec<_>, _>>()?;
        let value_byte_tables = value_byte_tables(&value_coordinates);
        let labels: Vec<F128> = (0..table_rows)
            .map(|j| {
                let mut x = j as u128;
                let mut beta_power = F128::ONE;
                let mut label = F128::ZERO;
                for _ in 0..d - 1 {
                    label += beta_power * base.embed(x & base.mask());
                    x >>= value_bits;
                    beta_power *= beta;
                }
                debug_assert_eq!(x, 0);
                label
            })
            .collect();
        let (generator_coordinate, generator) = primitive(position.base)?;
        let generator_order = (1u128 << position_bits) - 1;
        if generator_order <= bound {
            return Err(Error::Capacity);
        }
        counters.fill(1);
        let mut tags = allocate_tags(addresses.len(), table_rows, tuple_bits)?;
        for (i, &a) in addresses.iter().enumerate() {
            let read = position.embed(counters[a]);
            counters[a] = position.multiply(counters[a], generator_coordinate);
            let write = position.embed(counters[a]);
            tags[0][0].set(i, coordinates.encode(labels[a] + vartheta * read)?);
            tags[1][1].set(i, coordinates.encode(labels[a] + vartheta * write)?);
        }
        for j in 0..table_rows {
            tags[0][1].set(
                j,
                coordinates.encode(labels[j] + vartheta * position.embed(counters[j]))?,
            );
            tags[1][0].set(j, coordinates.encode(labels[j] + vartheta)?);
        }
        let mut hash = blake3::Hasher::new();
        hash.update(b"mikros-public-indexed-lookup-schedule-v1");
        for x in [
            table_rows,
            addresses.len(),
            value_bits,
            d,
            tuple_bits,
            segment_len,
        ] {
            hash.update(&(x as u64).to_le_bytes());
        }
        for &a in addresses {
            hash.update(&(a as u64).to_le_bytes());
        }
        hash.update(&raw(generator).to_le_bytes());
        Ok(Self {
            table_rows,
            addresses: addresses.to_vec(),
            value_bits,
            d,
            address_bits,
            counter_bits: position_bits,
            position_bits,
            tuple_bits,
            segment_len,
            digest: *hash.finalize().as_bytes(),
            value_byte_tables,
            value_basis,
            tags,
            last_reads: Vec::new(),
            generator,
            generator_order,
            max_access_count,
        })
    }
    pub fn query_rows(&self) -> usize {
        self.addresses.len()
    }
    pub fn table_rows(&self) -> usize {
        self.table_rows
    }
    pub fn value_bits(&self) -> usize {
        self.value_bits
    }
    /// Position-field extension degree for multiplicative schedules. Ranked
    /// schedules have no separate position field and return zero.
    pub fn d(&self) -> usize {
        self.d
    }
    /// Position-field width, or the public label width for a ranked schedule.
    pub fn position_bits(&self) -> usize {
        self.position_bits
    }
    pub fn exact_counters(&self) -> bool {
        self.d == 0
    }
    pub fn address_bits(&self) -> usize {
        self.address_bits
    }
    pub fn counter_bits(&self) -> usize {
        self.counter_bits
    }
    /// Public label width before rounding the tuple field. For legacy
    /// schedules this is the tuple capacity left after reserving the value.
    pub fn public_label_bits(&self) -> usize {
        if self.exact_counters() {
            self.position_bits
        } else {
            self.tuple_bits - self.value_bits
        }
    }
    pub fn tuple_bits(&self) -> usize {
        self.tuple_bits
    }
    pub fn packing_width(&self) -> usize {
        128 / self.tuple_bits
    }
    /// Padded length of one segment. Cyclic schedules use a single segment.
    pub fn segment_len(&self) -> usize {
        self.segment_len
    }
    pub fn encoded_rows(&self) -> usize {
        if self.exact_counters() {
            self.segment_len
        } else {
            2 * self.segment_len
        }
    }
    /// Multiplicative generator, or zero on a ranked schedule.
    pub fn generator(&self) -> F128 {
        self.generator
    }
    /// Multiplicative generator order, or zero on a ranked schedule.
    pub fn generator_order(&self) -> u128 {
        self.generator_order
    }
    pub fn max_access_count(&self) -> usize {
        self.max_access_count
    }
    pub fn addresses(&self) -> &[usize] {
        &self.addresses
    }
    /// Coefficients of the original value bits in the terminal F128 equations.
    pub fn value_basis(&self) -> &[F128] {
        &self.value_basis
    }
    pub fn resident_bytes(&self) -> usize {
        self.tags
            .iter()
            .flatten()
            .map(|tags| tags.bytes.capacity())
            .sum::<usize>()
            + self.value_byte_tables.len() * size_of::<[u128; 256]>()
            + self.value_basis.len() * 16
            + self.addresses.len() * std::mem::size_of::<usize>()
            + self.last_reads.len() * std::mem::size_of::<usize>()
    }
    fn tag(&self, side: usize, index: usize) -> u128 {
        let half = usize::from(index >= self.segment_len);
        self.tags[side][half].get(index & (self.segment_len - 1))
    }
    fn live_ranges(&self, side: usize) -> [std::ops::Range<usize>; 2] {
        [
            0..self.tags[side][0].rows,
            self.segment_len..self.segment_len + self.tags[side][1].rows,
        ]
    }
    /// The original source at an encoded row: `(is_table, source_row)`.
    /// Padding has no source. With a cyclic schedule a right-hand cycle
    /// endpoint refers to its table entry, which may differ from the row index.
    pub fn source_row(&self, side: usize, index: usize) -> Option<(bool, usize)> {
        let tags = self.tags.get(side)?;
        if self.exact_counters() {
            let &address = self.addresses.get(index)?;
            return Some(if side == 1 && self.last_reads[address] == index {
                (true, address)
            } else {
                (false, index)
            });
        }
        let half = usize::from(index >= self.segment_len);
        let row = index - half * self.segment_len;
        (row < tags[half].rows).then_some(((side == 0) == (half == 1), row))
    }
    fn shape(&self) -> Result<permutation::CommittedStatement, Error> {
        permutation::CommittedStatement::new(self.encoded_rows(), self.tuple_bits)
    }
    fn check_shape(&self, values: &PackedBits, table: &PackedBits) -> Result<(), Error> {
        values.validate()?;
        table.validate()?;
        if values.rows() != self.query_rows()
            || table.rows() != self.table_rows
            || values.width() != self.value_bits
            || table.width() != self.value_bits
        {
            return Err(Error::Statement);
        }
        Ok(())
    }
    fn encoded_value(&self, bytes: &[u8]) -> u128 {
        if self.exact_counters() {
            // These rows were decoded directly into the low tuple coordinates.
            return match bytes {
                &[a] => u128::from(a),
                &[a, b] => u128::from(u16::from_le_bytes([a, b])),
                &[a, b, c, d] => u128::from(u32::from_le_bytes([a, b, c, d])),
                _ => unreachable!("unsupported ranked source stride"),
            };
        }
        bytes
            .iter()
            .zip(&self.value_byte_tables)
            .fold(0, |out, (&byte, table)| out ^ table[byte as usize])
    }
    fn source_value(&self, mut value: u128) -> F128 {
        let mut out = F128::ZERO;
        while value != 0 {
            let bit = value.trailing_zeros() as usize;
            out += self.value_basis[bit];
            value &= value - 1;
        }
        out
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Statement {
    pub schedule_digest: Digest,
    pub values: OracleSpec,
    pub table: OracleSpec,
}
impl Statement {
    pub fn new(
        plan: &PublicSchedule,
        values: &PackedBits,
        table: &PackedBits,
    ) -> Result<Self, Error> {
        plan.check_shape(values, table)?;
        Ok(Self {
            schedule_digest: plan.digest,
            values: OracleSpec {
                rows: values.rows(),
                width: values.width(),
                digest: values.digest_parallel(),
            },
            table: OracleSpec {
                rows: table.rows(),
                width: table.width(),
                digest: table.digest_parallel(),
            },
        })
    }
    fn bind<C: Challenger>(&self, plan: &PublicSchedule, c: &mut C) -> Result<(), Error> {
        if self.schedule_digest != plan.digest
            || self.values.rows != plan.query_rows()
            || self.table.rows != plan.table_rows
            || self.values.width != plan.value_bits
            || self.table.width != plan.value_bits
        {
            return Err(Error::Statement);
        }
        c.observe_label(b"mikros-public-indexed-lookup-v1");
        c.observe_bytes(&self.schedule_digest);
        c.observe_bytes(&self.values.digest);
        c.observe_bytes(&self.table.digest);
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Strategy {
    Packed,
    FullExtension,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Proof {
    Packed(packed::Proof),
    FullExtension(permutation::Proof),
}
impl Proof {
    pub fn field_elements(&self) -> usize {
        match self {
            Self::Packed(p) => p.field_elements(),
            Self::FullExtension(p) => p.field_elements(),
        }
    }
}
/// A tensor functional on the encoded row order. With one column it is an
/// ordinary MLE; packed proofs retain their arbitrary column weights.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Functional {
    pub row_point: Vec<F128>,
    pub columns: Vec<F128>,
}
impl Functional {
    fn sum<F: Fn(usize) -> F128 + Sync>(
        &self,
        length: usize,
        ranges: [std::ops::Range<usize>; 2],
        value: F,
    ) -> Result<F128, Error> {
        if self.columns.is_empty()
            || !self.columns.len().is_power_of_two()
            || ranges.iter().any(|range| range.end > length)
            || self.row_point.len() >= usize::BITS as usize
            || (1usize << self.row_point.len()).checked_mul(self.columns.len()) != Some(length)
        {
            return Err(Error::ProofShape);
        }
        let cut = self.row_point.len() / 2;
        let low = eq_table(&self.row_point[..cut], F128::ONE, IndexOrder::LowToHigh);
        let high = eq_table(&self.row_point[cut..], F128::ONE, IndexOrder::LowToHigh);
        let width = self.columns.len();
        let block_size = low.len() * width;
        Ok((0..high.len())
            .into_par_iter()
            .fold(
                || (vec![F256Unreduced::ZERO; width], F128::ZERO),
                |(mut columns, mut sum), hi| {
                    let base = hi * block_size;
                    columns.fill(F256Unreduced::ZERO);
                    for range in &ranges {
                        let start = base.max(range.start);
                        let end = (base + block_size).min(range.end);
                        if start >= end {
                            continue;
                        }
                        let first_row = (start - base) / width;
                        let end_row = (end - base).div_ceil(width);
                        for (offset, &weight) in low[first_row..end_row].iter().enumerate() {
                            let row = base + (first_row + offset) * width;
                            let first_column = start.saturating_sub(row);
                            let end_column = (end - row).min(width);
                            for (column, acc) in
                                columns[first_column..end_column].iter_mut().enumerate()
                            {
                                *acc ^= value(row + first_column + column).mul_unreduced(weight);
                            }
                        }
                    }
                    // The column factor is common to the entire low block.
                    // Reduce and apply it once instead of multiplying every tag.
                    let local = columns.iter().zip(&self.columns).fold(
                        F128::ZERO,
                        |sum, (&dot, &weight)| {
                            let value = dot.reduce();
                            sum + if weight == F128::ONE {
                                value
                            } else {
                                value * weight
                            }
                        },
                    );
                    sum += local * high[hi];
                    (columns, sum)
                },
            )
            .map(|(_, sum)| sum)
            .reduce(|| F128::ZERO, |a, b| a + b))
    }
}
/// Each side is one linear equation over BOTH original sources. The public
/// tags are already subtracted. Authenticate both equations against the bound
/// query/table commitments; neither encoded tuple oracle is trusted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceClaim {
    pub functional: Functional,
    pub value: F128,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Claims {
    pub statement: Statement,
    pub sides: [SourceClaim; 2],
}
impl Claims {
    /// Independent linear-time source oracle for tests/benchmarks, not a PCS.
    pub fn check(
        &self,
        values: &PackedBits,
        table: &PackedBits,
        plan: &PublicSchedule,
    ) -> Result<(), Error> {
        if Statement::new(plan, values, table)? != self.statement {
            return Err(Error::Source);
        }
        for side in 0..2 {
            let actual = self.sides[side].functional.sum(
                plan.encoded_rows(),
                plan.live_ranges(side),
                |i| {
                    let (is_table, row) = plan.source_row(side, i).expect("live source row");
                    let bits = if is_table { table } else { values };
                    plan.source_value(bits.row(row))
                },
            )?;
            if actual != self.sides[side].value {
                return Err(Error::Source);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Timings {
    pub source_checks_ms: f64,
    pub tuple_encoding_ms: f64,
    pub coefficient_build_ms: f64,
    pub reduction_ms: f64,
    pub public_reduction_ms: f64,
    pub total_ms: f64,
}
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct VerifyTimings {
    pub replay_ms: f64,
    pub public_reduction_ms: f64,
    pub total_ms: f64,
}
pub struct Output {
    pub proof: Proof,
    pub claims: Claims,
    pub timings: Timings,
    pub coefficient_bytes: usize,
    pub tree_storage_bytes: usize,
    pub kernel_timings: KernelTimings,
}
fn packed_leaves(leaves: [packed::Claim; 2]) -> [SourceClaim; 2] {
    leaves.map(|leaf| SourceClaim {
        functional: Functional {
            row_point: leaf.row_point,
            columns: leaf.column_weights,
        },
        value: leaf.value,
    })
}
fn ordinary_leaves(leaves: permutation::CommittedClaims) -> Result<[SourceClaim; 2], Error> {
    let mut out = Vec::new();
    for leaf in leaves.evaluations {
        let LinearQuery::Rows {
            point,
            row_offset: 0,
            ..
        } = leaf.query
        else {
            return Err(Error::ProofShape);
        };
        out.push(SourceClaim {
            functional: Functional {
                row_point: point,
                columns: vec![F128::ONE],
            },
            value: leaf.value,
        });
    }
    out.try_into().map_err(|_| Error::ProofShape)
}
fn reduce_public(
    plan: &PublicSchedule,
    statement: &Statement,
    mut sides: [SourceClaim; 2],
) -> Result<Claims, Error> {
    let field = FastField::for_width(plan.tuple_bits)?;
    for (side, claim) in sides.iter_mut().enumerate() {
        claim.value += claim
            .functional
            .sum(plan.encoded_rows(), plan.live_ranges(side), |i| {
                field.embed(plan.tag(side, i))
            })?;
    }
    Ok(Claims {
        statement: statement.clone(),
        sides,
    })
}

pub fn prove<C: Challenger>(
    plan: &PublicSchedule,
    statement: &Statement,
    values: &PackedBits,
    table: &PackedBits,
    strategy: Strategy,
    c: &mut C,
) -> Result<Output, Error> {
    let total = Instant::now();
    let mut timings = Timings::default();
    let t = Instant::now();
    if Statement::new(plan, values, table)? != *statement {
        return Err(Error::Source);
    }
    statement.bind(plan, c)?;
    timings.source_checks_ms = ms(t);
    let t = Instant::now();
    let stride = plan.value_bits.div_ceil(8).next_power_of_two();
    let decode = |source: &PackedBits| {
        let mut bytes = vec![0; source.rows() * stride];
        decode_rows_into(source, &mut bytes, stride * 8);
        bytes
    };
    let query_bytes = decode(values);
    let table_bytes = decode(table);
    let at = |bytes: &[u8], row: usize| {
        bytes
            .get(row * stride..(row + 1) * stride)
            .map_or(0, |raw| plan.encoded_value(raw))
    };
    let encode = |index: usize| {
        if plan.exact_counters() {
            let Some(&address) = plan.addresses.get(index) else {
                return [0, 0];
            };
            let query = at(&query_bytes, index);
            let right = if plan.last_reads[address] == index {
                at(&table_bytes, address)
            } else {
                query
            };
            return [plan.tag(0, index) ^ query, plan.tag(1, index) ^ right];
        }
        let row = index & (plan.segment_len - 1);
        let query = at(&query_bytes, row);
        let table = at(&table_bytes, row);
        let (left, right) = if index < plan.segment_len {
            (query, table)
        } else {
            (table, query)
        };
        [plan.tag(0, index) ^ left, plan.tag(1, index) ^ right]
    };
    timings.tuple_encoding_ms = ms(t);
    let (proof, leaves, coefficient_bytes, tree_storage_bytes, kernel_timings) = match strategy {
        Strategy::Packed => {
            let t = Instant::now();
            // Tuple formation and compact coefficient preparation share one
            // pass. Their combined cost is included in coefficient_build_ms.
            let prepared = packed::prepare_bounded_from_fn(plan.shape()?, encode)?;
            let bytes = prepared.resident_bytes();
            timings.coefficient_build_ms = ms(t);
            let t = Instant::now();
            let (proof, leaves, kernel) = packed::prove_bounded_compact(prepared, c)?;
            timings.reduction_ms = ms(t);
            (
                Proof::Packed(proof),
                packed_leaves(leaves),
                bytes,
                0,
                kernel,
            )
        }
        Strategy::FullExtension => {
            let t = Instant::now();
            let field = FastField::for_width(plan.tuple_bits)?;
            let mut dense = [
                vec![F128::ZERO; plan.encoded_rows()],
                vec![F128::ZERO; plan.encoded_rows()],
            ];
            let [left, right] = &mut dense;
            left.par_iter_mut()
                .zip(right.par_iter_mut())
                .enumerate()
                .for_each(|(i, (left, right))| {
                    let [a, b] = encode(i);
                    *left = field.embed(a);
                    *right = field.embed(b);
                });
            timings.tuple_encoding_ms += ms(t);
            let t = Instant::now();
            let (proof, leaves, stats, kernel) = permutation::prove_committed_dense_lockstep(
                &plan.shape()?,
                dense.each_ref().map(Vec::as_slice),
                c,
            )?;
            timings.reduction_ms = ms(t);
            let bytes = stats.left.compact_bytes
                + stats.left.extension_bytes
                + stats.right.compact_bytes
                + stats.right.extension_bytes;
            (
                Proof::FullExtension(proof),
                ordinary_leaves(leaves)?,
                0,
                bytes,
                kernel,
            )
        }
    };
    drop((query_bytes, table_bytes));
    let t = Instant::now();
    let claims = reduce_public(plan, statement, leaves)?;
    timings.public_reduction_ms = ms(t);
    timings.total_ms = ms(total);
    Ok(Output {
        proof,
        claims,
        timings,
        coefficient_bytes,
        tree_storage_bytes,
        kernel_timings,
    })
}
pub fn verify_profiled<C: Challenger>(
    plan: &PublicSchedule,
    statement: &Statement,
    proof: &Proof,
    c: &mut C,
) -> Result<(Claims, VerifyTimings), Error> {
    let total = Instant::now();
    let t = Instant::now();
    statement.bind(plan, c)?;
    let shape = plan.shape()?;
    let leaves = match proof {
        Proof::Packed(proof) => packed_leaves(packed::verify(&shape, proof, c)?),
        Proof::FullExtension(proof) => {
            ordinary_leaves(permutation::verify_committed_lockstep(&shape, proof, c)?)?
        }
    };
    let replay_ms = ms(t);
    let t = Instant::now();
    let claims = reduce_public(plan, statement, leaves)?;
    Ok((
        claims,
        VerifyTimings {
            replay_ms,
            public_reduction_ms: ms(t),
            total_ms: ms(total),
        },
    ))
}
pub fn verify<C: Challenger>(
    plan: &PublicSchedule,
    statement: &Statement,
    proof: &Proof,
    c: &mut C,
) -> Result<Claims, Error> {
    verify_profiled(plan, statement, proof, c).map(|(claims, _)| claims)
}

#[cfg(test)]
mod field_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use flock_transcript::challenger::FsChallenger;

    #[test]
    fn public_tags_store_exact_bytes_and_return_zero_for_padding() {
        for bits in [1usize, 2, 4, 8, 16, 32, 64] {
            let mut tags = PublicTags::new(11, bits).unwrap();
            let mask = (1u128 << bits) - 1;
            let value = |i: usize| (17 + 0xabcd_9876_1234 * (i + 1) as u128) & mask;
            for i in 0..11 {
                tags.set(i, mask);
                tags.set(i, value(i));
            }
            assert_eq!(tags.bytes.len(), (11 * bits).div_ceil(8));
            assert_eq!(
                (0..11).map(|i| tags.get(i)).collect::<Vec<_>>(),
                (0..11).map(value).collect::<Vec<_>>()
            );
            assert_eq!(tags.get(11), 0);
        }
    }

    #[test]
    fn ranked_time_labels_and_source_bits_use_disjoint_tuple_coordinates() {
        let width = 23;
        let plan = PublicSchedule::new_exact_counters(3, &[0, 2, 0, 1, 2], width).unwrap();
        assert!(plan.exact_counters());
        assert_eq!(plan.address_bits(), 2);
        assert_eq!(plan.counter_bits(), 2);
        assert_eq!(plan.public_label_bits(), 3);
        assert_eq!(plan.tuple_bits(), 32);

        let tuple = SmallField::for_width(plan.tuple_bits()).unwrap();
        let value = 0x42_6715u128;
        let encoded = plan.encoded_value(&value.to_le_bytes()[..4]);
        assert_eq!(encoded, value);
        assert_eq!(tuple.embed(encoded), plan.source_value(value));
        for (side, labels) in [[0u128, 3, 1, 2, 4], [1, 4, 0, 2, 3]].iter().enumerate() {
            for (i, label) in labels.iter().copied().enumerate() {
                assert_eq!(plan.tag(side, i), label << width);
                assert_eq!(
                    tuple.embed(plan.tag(side, i) ^ encoded),
                    tuple.embed(label << width) + plan.source_value(value)
                );
            }
        }
    }

    #[test]
    fn functional_visits_only_live_segments_including_partial_rows() {
        let segment = 32usize;
        let live = [3, 17];
        for width in [1usize, 4, 16, 32, 64] {
            let rows = 2 * segment / width;
            let functional = Functional {
                row_point: (0..rows.ilog2())
                    .map(|i| F128::new(5 + u64::from(i), 23))
                    .collect(),
                columns: (0..width).map(|i| F128::new(7 + i as u64, 3)).collect(),
            };
            let point_weights = eq_table(&functional.row_point, F128::ONE, IndexOrder::LowToHigh);
            let value = |i: usize| F128::new(1 + i as u64, 5);
            let expected = (0..live[0])
                .chain(segment..segment + live[1])
                .fold(F128::ZERO, |sum, i| {
                    sum + point_weights[i / width] * functional.columns[i % width] * value(i)
                });
            let visits = AtomicUsize::new(0);
            let actual = functional
                .sum(2 * segment, [0..live[0], segment..segment + live[1]], |i| {
                    assert!(i < live[0] || (segment..segment + live[1]).contains(&i));
                    visits.fetch_add(1, Ordering::Relaxed);
                    value(i)
                })
                .unwrap();
            assert_eq!(actual, expected);
            assert_eq!(visits.load(Ordering::Relaxed), live.iter().sum());
        }
    }
    #[test]
    fn true_subfield_coordinates_and_generator_orders() {
        for b in [1, 2, 4, 8, 16, 32, 64] {
            let field = SmallField::for_width(b).unwrap();
            let inverse = Coordinates::new(field);
            for x in [0, 1, 3, 0x1234_5678_9abc_def0u128 & field.mask()] {
                let x = x & field.mask();
                assert_eq!(inverse.encode(field.embed(x)).unwrap(), x);
            }
            if b <= 32 {
                let (_, generator) = primitive(field).unwrap();
                let order = (1u128 << b) - 1;
                assert_eq!(power(generator, order), F128::ONE);
                for &p in prime_divisors(b) {
                    assert_ne!(power(generator, order / p), F128::ONE);
                }
            }
        }
    }
    #[test]
    fn nested_embeddings_and_value_position_counter_encoding_are_injective() {
        for b in [1usize, 2, 4, 8, 16] {
            let plan = PublicSchedule::new(3, &[0, 2, 0, 1, 2], b).unwrap();
            let base = SmallField::for_width(b).unwrap();
            let position = SmallField::for_width(plan.position_bits).unwrap();
            let tuple = SmallField::for_width(plan.tuple_bits).unwrap();
            let position_coordinates = Coordinates::new(position);
            let tuple_coordinates = Coordinates::new(tuple);
            for x in 0..16u128.min(1u128 << b) {
                for y in 0..16u128.min(1u128 << b) {
                    let px = position_coordinates.encode(base.embed(x)).unwrap();
                    let py = position_coordinates.encode(base.embed(y)).unwrap();
                    assert_eq!(
                        position.embed(position.multiply(px, py)),
                        base.embed(base.multiply(x, y))
                    );
                }
                let bytes = x.to_le_bytes();
                let encoded = plan.encoded_value(&bytes[..b.div_ceil(8)]);
                assert_eq!(tuple.embed(encoded), plan.source_value(x));
                assert_eq!(
                    tuple_coordinates.encode(plan.source_value(x)).unwrap(),
                    encoded
                );
            }
            let mut encodings = std::collections::HashSet::new();
            // Every table position has a distinct public (position, initial
            // counter) tag; adding a value in its reserved Fq coordinate never
            // collides with a different position/value pair.
            for j in 0..3 {
                for x in 0..16u128.min(1u128 << b) {
                    let bytes = x.to_le_bytes();
                    let encoded = plan.encoded_value(&bytes[..b.div_ceil(8)]);
                    assert!(encodings.insert(plan.tag(1, j) ^ encoded));
                }
            }
            for i in plan.query_rows()..plan.segment_len {
                assert_eq!(plan.tag(0, i), 0);
            }
            for i in plan.table_rows..plan.segment_len {
                assert_eq!(plan.tag(1, i), 0);
            }
        }
    }

    #[test]
    fn direct_lookup_encodings_preserve_proofs_claims_and_transcript() {
        for width in [1, 2, 4, 8, 16] {
            let table_values = [0, 1, (1u128 << width) - 1, 1, 0];
            let addresses = [1, 0, 1, 2, 4, 3, 2, 3, 1, 1, 3];
            let plan =
                PublicSchedule::new_per_address(table_values.len(), &addresses, width).unwrap();
            let table = PackedBits::from_rows(&table_values, width).unwrap();
            let values = PackedBits::from_fn_parallel(addresses.len(), width, |i| {
                table_values[addresses[i]]
            })
            .unwrap();
            let statement = Statement::new(&plan, &values, &table).unwrap();
            let field = SmallField::for_width(plan.tuple_bits()).unwrap();
            let coordinates = Coordinates::new(field);
            let build = |side| {
                PackedBits::from_fn_parallel(plan.encoded_rows(), plan.tuple_bits(), |i| {
                    let source = if (i < plan.segment_len()) == (side == 0) {
                        &values
                    } else {
                        &table
                    };
                    let row = i % plan.segment_len();
                    let value = if row < source.rows() {
                        source.row(row)
                    } else {
                        0
                    };
                    plan.tag(side, i) ^ coordinates.encode(plan.source_value(value)).unwrap()
                })
                .unwrap()
            };
            let source = permutation::prepare(build(0), build(1)).unwrap();
            for strategy in [Strategy::Packed, Strategy::FullExtension] {
                let initial = FsChallenger::new(b"indexed-lookup-direct-encoding-test");
                let mut new = initial.clone();
                let direct = prove(&plan, &statement, &values, &table, strategy, &mut new).unwrap();
                let mut legacy = initial;
                statement.bind(&plan, &mut legacy).unwrap();
                let (proof, claims) = match strategy {
                    Strategy::Packed => {
                        let prepared = packed::prepare(&source).unwrap();
                        let (proof, claims, _) = packed::prove(&prepared, &mut legacy).unwrap();
                        (Proof::Packed(proof), packed_leaves(claims))
                    }
                    Strategy::FullExtension => {
                        let (proof, claims, _, _) = permutation::prove_committed_lockstep(
                            &source,
                            permutation::Options {
                                strategy: permutation::Strategy::FullExtension,
                                ..Default::default()
                            },
                            crate::profile::Engine::Combined,
                            &mut legacy,
                        )
                        .unwrap();
                        (
                            Proof::FullExtension(proof),
                            ordinary_leaves(claims).unwrap(),
                        )
                    }
                };
                assert_eq!(
                    bincode::serialize(&direct.proof).unwrap(),
                    bincode::serialize(&proof).unwrap()
                );
                assert_eq!(
                    direct.claims,
                    reduce_public(&plan, &statement, claims).unwrap()
                );
                assert_eq!(new.sample_f128(), legacy.sample_f128());
            }
        }
    }
}
