//! Independent validation of the FLINT field parameters.

use crate::bench::{Result, require};
use serde_json::{Value, json};

pub const PROFILES: [(&str, u64, usize, u64); 4] = [
    ("F241", 241, 16, 7),
    ("F61441", 61441, 8, 11),
    ("KoalaBear", 2130706433, 4, 3),
    ("Goldilocks", 18446744069414584321, 2, 7),
];

fn mul(a: u64, b: u64, p: u64) -> u64 {
    ((u128::from(a) * u128::from(b)) % u128::from(p)) as u64
}

fn power(mut a: u64, mut exponent: u64, p: u64) -> u64 {
    let mut result = 1;
    while exponent != 0 {
        if exponent & 1 != 0 {
            result = mul(result, a, p);
        }
        a = mul(a, a, p);
        exponent >>= 1;
    }
    result
}

fn prime(n: u64) -> bool {
    if n < 2 {
        return false;
    }
    for p in [2, 3, 5, 7, 11, 13, 17, 19, 23, 29, 31, 37] {
        if n % p == 0 {
            return n == p;
        }
    }
    let s = (n - 1).trailing_zeros();
    let odd = (n - 1) >> s;
    // These seven Miller–Rabin bases decide primality over all u64 inputs.
    [2, 325, 9375, 28178, 450775, 9780504, 1795265022]
        .into_iter()
        .all(|a| {
            let mut x = power(a % n, odd, n);
            if a % n == 0 || x == 1 {
                return true;
            }
            (0..s).any(|_| {
                let passed = x == n - 1;
                x = mul(x, x, n);
                passed
            })
        })
}

fn trim(polynomial: &mut Vec<u64>) {
    while polynomial.last() == Some(&0) {
        polynomial.pop();
    }
}

fn sub(a: u64, b: u64, p: u64) -> u64 {
    if a >= b { a - b } else { p - (b - a) }
}

fn remainder(mut dividend: Vec<u64>, divisor: &[u64], p: u64) -> Vec<u64> {
    let inverse = power(divisor[divisor.len() - 1], p - 2, p);
    trim(&mut dividend);
    while dividend.len() >= divisor.len() {
        let offset = dividend.len() - divisor.len();
        let scale = mul(dividend[dividend.len() - 1], inverse, p);
        for (j, &coefficient) in divisor.iter().enumerate() {
            dividend[offset + j] = sub(dividend[offset + j], mul(scale, coefficient, p), p);
        }
        trim(&mut dividend);
    }
    dividend
}

fn polynomial_product(a: &[u64], b: &[u64], modulus: &[u64], p: u64) -> Vec<u64> {
    if a.is_empty() || b.is_empty() {
        return Vec::new();
    }
    let mut result = vec![0; a.len() + b.len() - 1];
    for (i, &a) in a.iter().enumerate() {
        for (j, &b) in b.iter().enumerate() {
            result[i + j] =
                ((u128::from(result[i + j]) + u128::from(mul(a, b, p))) % u128::from(p)) as u64;
        }
    }
    remainder(result, modulus, p)
}

fn polynomial_power(mut a: Vec<u64>, mut exponent: u128, modulus: &[u64], p: u64) -> Vec<u64> {
    let mut result = vec![1];
    while exponent != 0 {
        if exponent & 1 != 0 {
            result = polynomial_product(&result, &a, modulus, p);
        }
        a = polynomial_product(&a, &a, modulus, p);
        exponent >>= 1;
    }
    result
}

pub fn verify() -> Result<Value> {
    let mut fields = Vec::new();
    for (name, p, degree, nonresidue) in PROFILES {
        require(
            prime(p) && degree.is_power_of_two(),
            format!("{name}: invalid base prime or degree"),
        )?;
        let mut modulus = vec![0; degree + 1];
        modulus[0] = p - nonresidue;
        modulus[degree] = 1;
        let exponent = u128::from(p)
            .checked_pow(degree as u32)
            .ok_or("field order exceeds u128")?;
        let x = vec![0, 1];
        require(
            polynomial_power(x.clone(), exponent, &modulus, p) == x,
            format!("{name}: Frobenius identity failed"),
        )?;
        // A power-of-two degree has only the prime divisor two in Rabin's criterion.
        let mut b = polynomial_power(x, u128::from(p).pow(degree as u32 / 2), &modulus, p);
        b.resize(b.len().max(2), 0);
        b[1] = sub(b[1], 1, p);
        trim(&mut b);
        let mut a = modulus;
        while !b.is_empty() {
            let rem = remainder(a, &b, p);
            a = b;
            b = rem;
        }
        require(
            a.len() == 1 && a[0] != 0,
            format!("{name}: polynomial is reducible"),
        )?;
        fields.push(json!({
            "name": name, "p": p.to_string(), "degree": degree,
            "polynomial": format!("X^{degree}-{nonresidue}"),
            "prime64": true, "rabin_irreducible": true,
        }));
    }
    Ok(
        json!({"passed": true, "method": "Independent Rust integer Miller–Rabin and Rabin polynomial test", "fields": fields}),
    )
}
