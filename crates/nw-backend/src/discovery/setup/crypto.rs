//! The cryptography of the EZVIZ local sign-in (`ezviz`): a throwaway
//! RSA-1024 key the camera encrypts its login challenge to, and AES-128 with
//! a chosen number of rounds, which derives the auth word of each command.
//!
//! The RSA key is made fresh for every sign-in and lives only in memory: it
//! has two random 512-bit primes (each passing trial division and
//! Miller–Rabin), the public exponent 65537, and decrypts with constant-time
//! modular exponentiation. Only PKCS#1 v1.5 (type 2) padding is read; as the
//! key decrypts a single reply and is then dropped, the padding check gives
//! nothing away worth guarding. Key material is never printed: `Debug` shows
//! no part of the key, and the private exponent is wiped when it is dropped.
//!
//! The AES here is plain FIPS-197 with the round count as a parameter. It
//! only derives an auth word from a session key, so its table lookups are
//! acceptable. A clean-room pure-Rust implementation: no vendor SDK and no
//! RSA crate.

use crypto_bigint::modular::runtime_mod::{DynResidue, DynResidueParams};
use crypto_bigint::{Encoding, Limb, NonZero, U1024, U2048, U512};

use zeroize::Zeroize;

use super::common::SetupError;

/// The RSA public exponent.
pub(crate) const PUBLIC_EXPONENT: u32 = 65_537;
/// The length of the modulus, and of every ciphertext, in bytes.
pub(crate) const MODULUS_BYTES: usize = 128;
/// The length of each prime in bytes.
const PRIME_BYTES: usize = 64;
/// Miller–Rabin rounds per prime candidate (random bases). For random
/// 512-bit candidates far fewer would already do.
const MILLER_RABIN_ROUNDS: usize = 24;
/// Trial division by the odd primes below this, before Miller–Rabin.
const TRIAL_DIVISION_BELOW: u32 = 2_000;
/// Candidates tried per prime before giving up (about 180 are needed on
/// average; reaching this means the random source is broken).
const MAX_CANDIDATES: usize = 100_000;
/// PKCS#1 v1.5 type 2 padding: at least this many nonzero padding bytes.
const MIN_PADDING: usize = 8;

fn invalid(why: &str) -> SetupError {
    SetupError::Invalid(why.to_owned())
}

/// An ephemeral RSA-1024 key pair.
pub(crate) struct RsaKey {
    n: U1024,
    d: U1024,
    params: DynResidueParams<{ U1024::LIMBS }>,
}

/// Never shows the key: only its size.
impl std::fmt::Debug for RsaKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RsaKey")
            .field("bits", &(MODULUS_BYTES * 8))
            .field("key", &"<redacted>")
            .finish()
    }
}

impl Drop for RsaKey {
    fn drop(&mut self) {
        self.d.zeroize();
    }
}

impl RsaKey {
    /// A fresh key: two distinct random 512-bit primes whose product is
    /// exactly 1024 bits, with `e = 65537`.
    pub(crate) fn generate() -> Result<Self, SetupError> {
        let small_primes = small_primes();
        let p = random_prime(&small_primes)?;
        let mut q = random_prime(&small_primes)?;
        while q == p {
            q = random_prime(&small_primes)?;
        }
        let (lo, hi) = p.mul_wide(&q);
        let n: U1024 = hi.concat(&lo);
        let p1 = p.wrapping_sub(&U512::ONE);
        let q1 = q.wrapping_sub(&U512::ONE);
        let (lo, hi) = p1.mul_wide(&q1);
        let phi: U1024 = hi.concat(&lo);
        let d = private_exponent(&phi)?;
        if !n.bit_vartime(0) || n.bits_vartime() != MODULUS_BYTES * 8 {
            return Err(invalid("the sign-in key could not be made"));
        }
        let params = DynResidueParams::new(&n);
        Ok(Self { n, d, params })
    }

    /// The public key as PKCS#1 DER:
    /// `RSAPublicKey ::= SEQUENCE { modulus INTEGER, publicExponent INTEGER }`.
    pub(crate) fn public_key_der(&self) -> Vec<u8> {
        let modulus = der_integer(&self.n.to_be_bytes());
        let exponent = der_integer(&PUBLIC_EXPONENT.to_be_bytes());
        let mut content = modulus;
        content.extend_from_slice(&exponent);
        let mut out = vec![0x30];
        out.extend_from_slice(&der_length(content.len()));
        out.extend_from_slice(&content);
        out
    }

    /// Decrypt one PKCS#1 v1.5 (type 2) ciphertext of exactly
    /// [`MODULUS_BYTES`] bytes.
    pub(crate) fn decrypt(&self, ciphertext: &[u8]) -> Result<Vec<u8>, SetupError> {
        let bytes: [u8; MODULUS_BYTES] = ciphertext
            .try_into()
            .map_err(|_| invalid("the encrypted challenge has the wrong length"))?;
        let c = U1024::from_be_slice(&bytes);
        if c >= self.n {
            return Err(invalid("the encrypted challenge is out of range"));
        }
        let m = DynResidue::new(&c, self.params).pow(&self.d).retrieve();
        unpad(&m.to_be_bytes())
    }
}

/// `d` with `e·d ≡ 1 (mod φ)`, without a general modular inverse: `e` is
/// prime, so `φ⁻¹ mod e = (φ mod e)^(e−2) mod e`; with `k = −φ⁻¹ mod e`,
/// `1 + k·φ` is a multiple of `e` and `d = (1 + k·φ) / e`.
fn private_exponent(phi: &U1024) -> Result<U1024, SetupError> {
    let e = u64::from(PUBLIC_EXPONENT);
    let phi_mod_e = rem_small(&phi.to_be_bytes(), e);
    let k = k_for(phi_mod_e, e).ok_or_else(|| invalid("the sign-in key could not be made"))?;
    let wide: U2048 = phi.resize();
    let numerator = wide
        .wrapping_mul(&U2048::from_u64(k))
        .wrapping_add(&U2048::ONE);
    let divisor = Option::<NonZero<Limb>>::from(NonZero::new(Limb::from_u32(PUBLIC_EXPONENT)))
        .ok_or_else(|| invalid("the sign-in key could not be made"))?;
    let (d, remainder) = numerator.div_rem_limb(divisor);
    debug_assert_eq!(remainder.0, 0, "1 + k·φ must be a multiple of e");
    if remainder.0 != 0 || d.bits_vartime() > MODULUS_BYTES * 8 {
        return Err(invalid("the sign-in key could not be made"));
    }
    Ok(d.resize())
}

/// `k = −φ⁻¹ mod e` for a prime `e`, from `φ mod e`; `None` when `φ` is a
/// multiple of `e` (no inverse).
fn k_for(phi_mod_e: u64, e: u64) -> Option<u64> {
    if e < 3 || phi_mod_e.is_multiple_of(e) {
        return None;
    }
    let inverse = pow_mod_u64(phi_mod_e % e, e - 2, e);
    Some((e - inverse) % e)
}

fn pow_mod_u64(base: u64, mut exponent: u64, modulus: u64) -> u64 {
    let modulus = u128::from(modulus);
    let mut base = u128::from(base) % modulus;
    let mut result = 1u128 % modulus;
    while exponent > 0 {
        if exponent & 1 == 1 {
            result = result * base % modulus;
        }
        base = base * base % modulus;
        exponent >>= 1;
    }
    // Below `modulus`, which came from a u64.
    u64::try_from(result).unwrap_or(0)
}

/// A big-endian number modulo a small one.
fn rem_small(be_bytes: &[u8], modulus: u64) -> u64 {
    be_bytes
        .iter()
        .fold(0u64, |r, &b| (r * 256 + u64::from(b)) % modulus)
}

/// The odd primes below [`TRIAL_DIVISION_BELOW`].
fn small_primes() -> Vec<u64> {
    let mut primes: Vec<u64> = Vec::new();
    for candidate in (3..u64::from(TRIAL_DIVISION_BELOW)).step_by(2) {
        if primes
            .iter()
            .take_while(|&&p| p * p <= candidate)
            .all(|&p| candidate % p != 0)
        {
            primes.push(candidate);
        }
    }
    primes
}

fn random_bytes<const N: usize>() -> Result<[u8; N], SetupError> {
    let mut bytes = [0u8; N];
    getrandom::getrandom(&mut bytes)
        .map_err(|_| invalid("no random numbers for the sign-in key"))?;
    Ok(bytes)
}

/// A random 512-bit prime with its top two bits set (so a product of two is
/// exactly 1024 bits) and `p mod e ≠ 1` (so `e` is invertible mod `p − 1`).
fn random_prime(small_primes: &[u64]) -> Result<U512, SetupError> {
    for _ in 0..MAX_CANDIDATES {
        let mut bytes = random_bytes::<PRIME_BYTES>()?;
        if let Some(top) = bytes.first_mut() {
            *top |= 0xc0;
        }
        if let Some(low) = bytes.last_mut() {
            *low |= 1;
        }
        if small_primes.iter().any(|&p| rem_small(&bytes, p) == 0) {
            continue;
        }
        if rem_small(&bytes, u64::from(PUBLIC_EXPONENT)) == 1 {
            continue;
        }
        let candidate = U512::from_be_slice(&bytes);
        if is_probable_prime(&candidate)? {
            return Ok(candidate);
        }
    }
    Err(invalid("the sign-in key could not be made"))
}

/// Miller–Rabin with random bases, for an odd `n` with its top bit set.
fn is_probable_prime(n: &U512) -> Result<bool, SetupError> {
    if !n.bit_vartime(0) {
        return Ok(false);
    }
    let params = DynResidueParams::new(n);
    let n_minus_1 = n.wrapping_sub(&U512::ONE);
    let s = n_minus_1.trailing_zeros();
    let d = n_minus_1.shr_vartime(s);
    let one = U512::ONE;
    for _ in 0..MILLER_RABIN_ROUNDS {
        // A base in [2, 2^504): below n, whose top bit is set.
        let mut bytes = random_bytes::<PRIME_BYTES>()?;
        if let Some(top) = bytes.first_mut() {
            *top = 0;
        }
        if let Some(low) = bytes.last_mut() {
            *low |= 2;
        }
        let base = U512::from_be_slice(&bytes);
        let mut x = DynResidue::new(&base, params).pow(&d);
        let value = x.retrieve();
        if value == one || value == n_minus_1 {
            continue;
        }
        let mut witness = true;
        for _ in 1..s {
            x = x.square();
            let value = x.retrieve();
            if value == n_minus_1 {
                witness = false;
                break;
            }
            if value == one {
                return Ok(false);
            }
        }
        if witness {
            return Ok(false);
        }
    }
    Ok(true)
}

/// A DER length.
fn der_length(len: usize) -> Vec<u8> {
    match (u8::try_from(len), u16::try_from(len)) {
        (Ok(short), _) if short < 0x80 => vec![short],
        (Ok(byte), _) => vec![0x81, byte],
        (_, Ok(two)) => {
            let [hi, lo] = two.to_be_bytes();
            vec![0x82, hi, lo]
        }
        // Never this long here.
        _ => vec![0x80],
    }
}

/// A non-negative DER INTEGER from big-endian bytes.
fn der_integer(be_bytes: &[u8]) -> Vec<u8> {
    let first_nonzero = be_bytes.iter().position(|&b| b != 0);
    let significant = first_nonzero
        .and_then(|at| be_bytes.get(at..))
        .unwrap_or(&[0]);
    let mut content = Vec::with_capacity(significant.len() + 1);
    if significant.first().is_some_and(|&b| b & 0x80 != 0) {
        content.push(0);
    }
    content.extend_from_slice(significant);
    let mut out = vec![0x02];
    out.extend_from_slice(&der_length(content.len()));
    out.extend_from_slice(&content);
    out
}

/// PKCS#1 v1.5 type 2: `00 02 PS 00 M`, `PS` at least 8 nonzero bytes.
fn unpad(block: &[u8]) -> Result<Vec<u8>, SetupError> {
    let [0, 2, rest @ ..] = block else {
        return Err(invalid("the challenge's padding is not PKCS#1 v1.5"));
    };
    let separator = rest
        .iter()
        .position(|&b| b == 0)
        .ok_or_else(|| invalid("the challenge's padding has no end"))?;
    if separator < MIN_PADDING {
        return Err(invalid("the challenge's padding is too short"));
    }
    Ok(rest.get(separator + 1..).unwrap_or_default().to_vec())
}

// ---------------------------------------------------------------------------
// AES-128 with a chosen number of rounds
// ---------------------------------------------------------------------------

/// The AES block and key length.
pub(crate) const AES_BLOCK: usize = 16;

/// The AES S-box, computed at compile time from its definition (the
/// multiplicative inverse in GF(2^8) followed by the affine map).
const SBOX: [u8; 256] = build_sbox();

/// `new[i] = old[SHIFT_ROWS[i]]` for the column-major state.
const SHIFT_ROWS: [usize; AES_BLOCK] = [0, 5, 10, 15, 4, 9, 14, 3, 8, 13, 2, 7, 12, 1, 6, 11];

const fn xtime(b: u8) -> u8 {
    (b << 1) ^ if b & 0x80 != 0 { 0x1b } else { 0 }
}

const fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0;
    while b != 0 {
        if b & 1 != 0 {
            product ^= a;
        }
        a = xtime(a);
        b >>= 1;
    }
    product
}

/// `x^254`, the inverse of `x` in GF(2^8) (0 for 0).
const fn gf_inverse(x: u8) -> u8 {
    let mut result = 1u8;
    let mut base = x;
    let mut exponent = 254u8;
    while exponent != 0 {
        if exponent & 1 != 0 {
            result = gf_mul(result, base);
        }
        base = gf_mul(base, base);
        exponent >>= 1;
    }
    result
}

// Evaluated at compile time: an index out of range fails the build.
#[allow(clippy::indexing_slicing)]
const fn build_sbox() -> [u8; 256] {
    let mut table = [0u8; 256];
    let mut i = 0usize;
    while i < 256 {
        let b = gf_inverse(i as u8);
        table[i] =
            b ^ b.rotate_left(1) ^ b.rotate_left(2) ^ b.rotate_left(3) ^ b.rotate_left(4) ^ 0x63;
        i += 1;
    }
    table
}

fn sub_byte(b: u8) -> u8 {
    SBOX.get(usize::from(b)).copied().unwrap_or(0)
}

fn sub_word(word: u32) -> u32 {
    u32::from_be_bytes(word.to_be_bytes().map(sub_byte))
}

fn key_words(key: &[u8; AES_BLOCK]) -> [u32; 4] {
    let mut words = [0u32; 4];
    for (word, chunk) in words.iter_mut().zip(key.as_chunks::<4>().0) {
        *word = u32::from_be_bytes(*chunk);
    }
    words
}

/// The next AES-128 round key from the previous one.
fn next_round_key([w0, w1, w2, w3]: [u32; 4], rcon: u8) -> [u32; 4] {
    let t = sub_word(w3.rotate_left(8)) ^ (u32::from(rcon) << 24);
    let n0 = w0 ^ t;
    let n1 = w1 ^ n0;
    let n2 = w2 ^ n1;
    let n3 = w3 ^ n2;
    [n0, n1, n2, n3]
}

fn add_round_key(state: &mut [u8; AES_BLOCK], round_key: &[u32; 4]) {
    for (column, word) in state.as_chunks_mut::<4>().0.iter_mut().zip(round_key) {
        for (b, k) in column.iter_mut().zip(word.to_be_bytes()) {
            *b ^= k;
        }
    }
}

fn shift_rows(state: &mut [u8; AES_BLOCK]) {
    let old = *state;
    for (b, &from) in state.iter_mut().zip(SHIFT_ROWS.iter()) {
        *b = old.get(from).copied().unwrap_or(0);
    }
}

fn mix_columns(state: &mut [u8; AES_BLOCK]) {
    for [a0, a1, a2, a3] in state.as_chunks_mut::<4>().0 {
        let (b0, b1, b2, b3) = (*a0, *a1, *a2, *a3);
        let all = b0 ^ b1 ^ b2 ^ b3;
        *a0 = b0 ^ all ^ xtime(b0 ^ b1);
        *a1 = b1 ^ all ^ xtime(b1 ^ b2);
        *a2 = b2 ^ all ^ xtime(b2 ^ b3);
        *a3 = b3 ^ all ^ xtime(b3 ^ b0);
    }
}

/// Encrypt one block with AES-128 cut to `rounds` rounds (1 to 10).
///
/// The standard AES structure with `Nr = rounds`: AddRoundKey with round
/// key 0, rounds `1..rounds` full (SubBytes, ShiftRows, MixColumns,
/// AddRoundKey), and the last round without MixColumns, using the first
/// `rounds + 1` round keys of the normal AES-128 key schedule. With
/// `rounds = 10` this is FIPS-197 AES-128 (checked against its Appendix C.1
/// vector); the EZVIZ auth word is assumed to use the same structure with 4
/// rounds. `None` for 0 or more than 10 rounds.
pub(crate) fn aes128_encrypt(
    key: &[u8; AES_BLOCK],
    block: &[u8; AES_BLOCK],
    rounds: u8,
) -> Option<[u8; AES_BLOCK]> {
    if rounds == 0 || rounds > 10 {
        return None;
    }
    let mut state = *block;
    let mut round_key = key_words(key);
    add_round_key(&mut state, &round_key);
    let mut rcon = 1u8;
    for round in 1..=rounds {
        round_key = next_round_key(round_key, rcon);
        rcon = xtime(rcon);
        for b in state.iter_mut() {
            *b = sub_byte(*b);
        }
        shift_rows(&mut state);
        if round != rounds {
            mix_columns(&mut state);
        }
        add_round_key(&mut state, &round_key);
    }
    Some(state)
}

// ---------------------------------------------------------------------------
// Test helpers: the camera's side
// ---------------------------------------------------------------------------

/// Read a DER length at the start of `bytes`: (length, bytes used).
#[cfg(test)]
fn read_der_length(bytes: &[u8]) -> Option<(usize, usize)> {
    match *bytes.first()? {
        short if short < 0x80 => Some((usize::from(short), 1)),
        0x81 => Some((usize::from(*bytes.get(1)?), 2)),
        0x82 => {
            let hi = usize::from(*bytes.get(1)?);
            let lo = usize::from(*bytes.get(2)?);
            Some((hi << 8 | lo, 3))
        }
        _ => None,
    }
}

/// One DER element with tag `tag` at the start of `bytes`: (content, rest).
#[cfg(test)]
fn read_der(bytes: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    if *bytes.first()? != tag {
        return None;
    }
    let (len, used) = read_der_length(bytes.get(1..)?)?;
    let start = 1 + used;
    Some((bytes.get(start..start + len)?, bytes.get(start + len..)?))
}

/// Parse a PKCS#1 DER public key: (modulus as 128 big-endian bytes, e).
#[cfg(test)]
pub(crate) fn parse_public_key_der(der: &[u8]) -> Option<([u8; MODULUS_BYTES], u32)> {
    let (sequence, rest) = read_der(der, 0x30)?;
    if !rest.is_empty() {
        return None;
    }
    let (modulus, rest) = read_der(sequence, 0x02)?;
    let (exponent, rest) = read_der(rest, 0x02)?;
    if !rest.is_empty() {
        return None;
    }
    let modulus = match modulus {
        [0, tail @ ..] => tail,
        all => all,
    };
    let modulus: [u8; MODULUS_BYTES] = modulus.try_into().ok()?;
    if exponent.len() > 4 {
        return None;
    }
    let e = exponent
        .iter()
        .fold(0u32, |acc, &b| (acc << 8) | u32::from(b));
    Some((modulus, e))
}

/// Encrypt `message` to a PKCS#1 DER public key with PKCS#1 v1.5 type 2
/// padding, as the camera does.
#[cfg(test)]
pub(crate) fn encrypt_to_public_key_der(der: &[u8], message: &[u8]) -> Option<Vec<u8>> {
    let (modulus, e) = parse_public_key_der(der)?;
    let pad_len = MODULUS_BYTES.checked_sub(message.len() + 3)?;
    if pad_len < MIN_PADDING {
        return None;
    }
    let mut block = vec![0u8, 2];
    while block.len() < 2 + pad_len {
        let [b] = random_bytes::<1>().ok()?;
        if b != 0 {
            block.push(b);
        }
    }
    block.push(0);
    block.extend_from_slice(message);
    let n = U1024::from_be_slice(&modulus);
    let params = DynResidueParams::new(&n);
    let m = U1024::from_be_slice(&block);
    let c = DynResidue::new(&m, params)
        .pow(&U1024::from_u32(e))
        .retrieve();
    Some(c.to_be_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn hex(s: &str) -> Vec<u8> {
        (0..s.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
            .collect()
    }

    fn block(s: &str) -> [u8; AES_BLOCK] {
        hex(s).try_into().unwrap()
    }

    #[test]
    fn aes_with_ten_rounds_is_fips_197() {
        let key = block("000102030405060708090a0b0c0d0e0f");
        let plain = block("00112233445566778899aabbccddeeff");
        let out = aes128_encrypt(&key, &plain, 10).unwrap();
        assert_eq!(out, block("69c4e0d86a7b0430d8cdb78070b4c55a"));
        // FIPS-197 Appendix B.
        let key = block("2b7e151628aed2a6abf7158809cf4f3c");
        let plain = block("3243f6a8885a308d313198a2e0370734");
        let out = aes128_encrypt(&key, &plain, 10).unwrap();
        assert_eq!(out, block("3925841d02dc09fbdc118597196a0b32"));
    }

    #[test]
    fn aes_rounds_are_a_parameter() {
        let key = block("000102030405060708090a0b0c0d0e0f");
        let plain = block("00112233445566778899aabbccddeeff");
        let four = aes128_encrypt(&key, &plain, 4).unwrap();
        let ten = aes128_encrypt(&key, &plain, 10).unwrap();
        assert_ne!(four, ten);
        // Pinned from an independent table-free AES model (checked against
        // the same FIPS-197 vector at 10 rounds) cut to 4 rounds.
        assert_eq!(four, block("6a9a894caa06dd37f05a3061a6fe9f3a"));
        assert_ne!(aes128_encrypt(&key, &plain, 3).unwrap(), four);
        assert_eq!(aes128_encrypt(&key, &plain, 0), None);
        assert_eq!(aes128_encrypt(&key, &plain, 11), None);
    }

    #[test]
    fn k_and_d_follow_from_phi_mod_e() {
        // Textbook: p = 61, q = 53, φ = 3120, e = 17 → d = 2753.
        let (phi, e) = (3120u64, 17u64);
        let k = k_for(phi % e, e).unwrap();
        assert_eq!((1 + k * phi) % e, 0);
        assert_eq!((1 + k * phi) / e, 2753);
        // With e = 65537.
        let e = u64::from(PUBLIC_EXPONENT);
        let phi = 1_000_000_007u64 * 12;
        let k = k_for(phi % e, e).unwrap();
        let d = (1 + u128::from(k) * u128::from(phi)) / u128::from(e);
        assert_eq!((1 + u128::from(k) * u128::from(phi)) % u128::from(e), 0);
        assert_eq!(d * u128::from(e) % u128::from(phi), 1);
        // No inverse when e divides φ.
        assert_eq!(k_for(0, e), None);
        assert_eq!(pow_mod_u64(3, 4, 5), 1);
    }

    #[test]
    fn small_primes_and_trial_division() {
        let primes = small_primes();
        assert_eq!(&primes[..5], &[3, 5, 7, 11, 13]);
        assert!(primes.iter().all(|&p| p < 2000));
        assert_eq!(primes.len(), 302); // 303 primes below 2000, minus 2
        assert_eq!(rem_small(&[0x01, 0x00], 7), 256 % 7);
        assert_eq!(
            rem_small(&U1024::from_u64(65_537 * 3 + 5).to_be_bytes(), 65_537),
            5
        );
    }

    #[test]
    fn a_fresh_key_has_a_140_byte_der_public_key() {
        let started = Instant::now();
        let key = RsaKey::generate().unwrap();
        eprintln!("RSA-1024 key made in {:?}", started.elapsed());
        let der = key.public_key_der();
        assert_eq!(der.len(), 140);
        assert_eq!(&der[..7], &[0x30, 0x81, 0x89, 0x02, 0x81, 0x81, 0x00]);
        assert_eq!(&der[135..], &[0x02, 0x03, 0x01, 0x00, 0x01]);
        let (modulus, e) = parse_public_key_der(&der).unwrap();
        assert_eq!(e, PUBLIC_EXPONENT);
        assert_eq!(modulus, key.n.to_be_bytes());
        assert!(modulus[0] & 0x80 != 0, "exactly 1024 bits");
        // Debug shows nothing of the key.
        let shown = format!("{key:?}");
        assert!(shown.contains("<redacted>"), "{shown}");
        assert!(!shown.contains(&format!("{:?}", key.d)));
        // Another key is another modulus.
        let other = RsaKey::generate().unwrap();
        assert_ne!(other.public_key_der(), der);
    }

    #[test]
    fn decrypt_round_trips_and_rejects_bad_input() {
        let key = RsaKey::generate().unwrap();
        let der = key.public_key_der();
        let message = b"challenge\0\0\0";
        let ciphertext = encrypt_to_public_key_der(&der, message).unwrap();
        assert_eq!(ciphertext.len(), MODULUS_BYTES);
        assert_eq!(key.decrypt(&ciphertext).unwrap(), message);
        // An empty message, and the longest one.
        let ciphertext = encrypt_to_public_key_der(&der, b"").unwrap();
        assert_eq!(key.decrypt(&ciphertext).unwrap(), b"");
        let long = [7u8; MODULUS_BYTES - 11];
        let ciphertext = encrypt_to_public_key_der(&der, &long).unwrap();
        assert_eq!(key.decrypt(&ciphertext).unwrap(), long);
        // Wrong lengths, and c ≥ n.
        assert!(matches!(
            key.decrypt(&[1; 127]),
            Err(SetupError::Invalid(_))
        ));
        assert!(matches!(
            key.decrypt(&[1; 129]),
            Err(SetupError::Invalid(_))
        ));
        assert!(matches!(
            key.decrypt(&[0xff; 128]),
            Err(SetupError::Invalid(_))
        ));
        assert!(matches!(
            key.decrypt(&key.n.to_be_bytes()),
            Err(SetupError::Invalid(_))
        ));
        // A random ciphertext below n almost surely has bad padding.
        let mut garbage = [0x5au8; 128];
        garbage[0] = 0x01;
        assert!(matches!(key.decrypt(&garbage), Err(SetupError::Invalid(_))));
    }

    #[test]
    fn malformed_padding_is_rejected() {
        let good = [&[0u8, 2][..], &[9; 8], &[0], b"hi"].concat();
        assert_eq!(unpad(&good).unwrap(), b"hi");
        let short_ps = [&[0u8, 2][..], &[9; 7], &[0], b"hi"].concat();
        assert!(unpad(&short_ps).is_err());
        let type1 = [&[0u8, 1][..], &[9; 8], &[0], b"hi"].concat();
        assert!(unpad(&type1).is_err());
        let no_zero = [&[0u8, 2][..], &[9; 20]].concat();
        assert!(unpad(&no_zero).is_err());
        let lead = [&[1u8, 2][..], &[9; 8], &[0], b"hi"].concat();
        assert!(unpad(&lead).is_err());
        assert!(unpad(&[]).is_err());
        assert!(unpad(&[0]).is_err());
    }

    #[test]
    fn der_lengths_and_integers() {
        assert_eq!(der_length(5), vec![5]);
        assert_eq!(der_length(0x89), vec![0x81, 0x89]);
        assert_eq!(der_length(0x1234), vec![0x82, 0x12, 0x34]);
        assert_eq!(der_integer(&[0, 0, 1, 0, 1]), vec![2, 3, 1, 0, 1]);
        assert_eq!(der_integer(&[0x80]), vec![2, 2, 0, 0x80]);
        assert_eq!(der_integer(&[0, 0]), vec![2, 1, 0]);
        assert!(parse_public_key_der(&[0x30, 0x00]).is_none());
        assert!(parse_public_key_der(&[]).is_none());
    }
}
