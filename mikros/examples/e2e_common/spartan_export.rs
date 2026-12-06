use super::{HashFixture, HashKind, digest, hex};
use flock_field::F128;
use serde_json::json;
use std::error::Error;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;

pub(super) fn sha256(path: &Path) -> Result<(), Box<dyn Error>> {
    let instances = 256usize;
    let f = HashFixture::with_csc_cache(HashKind::Sha256, instances, false);
    let prepared = f.prepare_witness();
    let rho = f.r1cs.k_log;
    let native_bits = 1usize << rho;
    let pin = f.r1cs.const_pin.ok_or("missing SHA-256 constant pin")?;
    if f.nu != instances.ilog2() as usize || !f.r1cs.c0_is_identity() {
        return Err("unexpected native SHA-256 fixture shape".into());
    }
    let public_cols: Vec<_> = f
        .io_word_columns
        .iter()
        .copied()
        .flat_map(|word| (128 * word..128 * (word + 1)).filter(move |&bit| bit != pin))
        .collect();
    let private_cols: Vec<_> = (0..native_bits)
        .filter(|&bit| bit != pin && public_cols.binary_search(&bit).is_err())
        .collect();
    let half = private_cols
        .len()
        .max(public_cols.len() + 1)
        .next_power_of_two();
    let mut remap = vec![0; native_bits];
    remap[pin] = half;
    for (index, &column) in private_cols.iter().enumerate() {
        remap[column] = index;
    }
    for (index, &column) in public_cols.iter().enumerate() {
        remap[column] = half + 1 + index;
    }

    // Flock stores contiguous instance lanes for each native witness word.
    // Spartan stores one packed private row per instance.
    let native_word = |instance: usize, column: usize| prepared.0[column * instances + instance];
    let read_bit = |value: F128, offset: usize| {
        let limb = if offset < 64 { value.lo } else { value.hi };
        ((limb >> (offset % 64)) & 1) as u8
    };
    let bit = |instance, column: usize| read_bit(native_word(instance, column / 128), column % 128);
    let mut witness = vec![0u8; instances * (half / 8)];
    for instance in 0..instances {
        if bit(instance, pin) != 1 {
            return Err("native witness violates the constant pin".into());
        }
        for (index, &column) in private_cols.iter().enumerate() {
            witness[instance * (half / 8) + index / 8] |= bit(instance, column) << (index % 8);
        }
    }
    let public_words = f.io_word_columns.len();
    let mut public = vec![vec![0u8; public_cols.len().div_ceil(8)]; instances];
    let mut seen = vec![false; instances * public_words];
    for binding in &f.public_bindings {
        let column = f
            .io_word_columns
            .binary_search(&binding.word_col)
            .map_err(|_| "SHA-256 I/O binding has an unknown column")?;
        let slot = &mut seen[binding.row * public_words + column];
        if *slot || native_word(binding.row, binding.word_col) != f.public[binding.public_index] {
            return Err("native witness and public SHA-256 word differ".into());
        }
        *slot = true;
        for offset in 0..128 {
            let original = binding.word_col * 128 + offset;
            if original != pin {
                let index = remap[original] - (half + 1);
                public[binding.row][index / 8] |=
                    read_bit(f.public[binding.public_index], offset) << (index % 8);
            }
        }
    }
    if seen.iter().any(|&bound| !bound) {
        return Err("incomplete SHA-256 public input mapping".into());
    }

    let file = File::create(path.with_extension("r1cs"))?;
    let mut stream = BufWriter::with_capacity(1 << 20, file);
    let mut counts = [0; 3];
    let mut columns = Vec::new();
    for (matrix, count) in [&f.r1cs.a_0, &f.r1cs.b_0, &f.r1cs.c_0]
        .into_iter()
        .zip(&mut counts)
    {
        if matrix.num_rows != native_bits || matrix.num_cols != native_bits {
            return Err("unexpected SHA-256 matrix dimensions".into());
        }
        for (row, entries) in matrix.rows.iter().enumerate() {
            columns.clear();
            columns.extend(entries.iter().map(|&c| remap[c]));
            columns.sort_unstable();
            if columns.windows(2).any(|pair| pair[0] == pair[1]) {
                return Err("native SHA-256 matrix contains duplicate entries".into());
            }
            for &column in &columns {
                let mut record = [0; 8];
                record[..4].copy_from_slice(&(row as u32).to_le_bytes());
                record[4..].copy_from_slice(&(column as u32).to_le_bytes());
                stream.write_all(&record)?;
            }
            *count += columns.len();
        }
    }
    stream.flush()?;

    let mut output = BufWriter::new(File::create(path)?);
    serde_json::to_writer(
        &mut output,
        &json!({
            "log_gates": rho, "rho": rho, "nu": half.ilog2() + 1, "instances": instances,
            "workload": f.fixture_name(), "source_constraints": f.r1cs.useful_bits,
            "public_bits": public_cols.len(), "public_hex": public.iter().map(|bits| hex(bits)).collect::<Vec<_>>(),
            "witness_hex": hex(&witness), "matrix_entries": counts,
            "fixture_digest": f.fixture_digest_blake3(), "matrix_digest": hex(&f.r1cs.statement_digest()),
            "witness_digest": digest(&prepared),
        }),
    )?;
    output.flush()?;
    Ok(())
}
