//! Minimal PKCS#8 `EncryptedPrivateKeyInfo` (PBES2: PBKDF2 + AES-CBC) decryption used by the
//! Azure client-certificate credential source. No external crypto crate is required beyond the
//! workspace's `ring` for PBKDF2; AES-CBC decryption is implemented in-tree without `unsafe`.

use ring::pbkdf2;

const PBES2_OID: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0d];
const PBKDF2_OID: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x01, 0x05, 0x0c];
const HMAC_SHA1_OID: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x07];
const HMAC_SHA256_OID: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x09];
const HMAC_SHA384_OID: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x0a];
const HMAC_SHA512_OID: &[u8] = &[0x2a, 0x86, 0x48, 0x86, 0xf7, 0x0d, 0x02, 0x0b];
const AES_128_CBC_OID: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x02];
const AES_192_CBC_OID: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x16];
const AES_256_CBC_OID: &[u8] = &[0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x01, 0x2a];

const MAX_ITERATIONS: u32 = 10_000_000;
const MAX_ENCRYPTED_LEN: usize = 1024 * 1024;

fn read_tlv(input: &[u8]) -> Result<(u8, &[u8], &[u8]), String> {
    if input.len() < 2 {
        return Err("truncated ASN.1 value".to_owned());
    }
    let tag = input[0];
    let first = input[1];
    let (length, offset) = if first & 0x80 == 0 {
        (usize::from(first), 2)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 || input.len() < 2 + count {
            return Err("unsupported ASN.1 length encoding".to_owned());
        }
        let mut length = 0_usize;
        for byte in &input[2..2 + count] {
            length = (length << 8) | usize::from(*byte);
        }
        (length, 2 + count)
    };
    let end = offset
        .checked_add(length)
        .filter(|end| *end <= input.len())
        .ok_or_else(|| "ASN.1 value extends past input".to_owned())?;
    Ok((tag, &input[offset..end], &input[end..]))
}

fn expect_tlv<'a>(
    input: &'a [u8],
    expected_tag: u8,
    label: &str,
) -> Result<(&'a [u8], &'a [u8]), String> {
    let (tag, value, rest) = read_tlv(input).map_err(|_| format!("invalid ASN.1 in {label}"))?;
    if tag != expected_tag {
        return Err(format!("unexpected ASN.1 tag in {label}"));
    }
    Ok((value, rest))
}

fn children<'a>(input: &'a [u8], label: &str) -> Result<Vec<(u8, &'a [u8])>, String> {
    let mut out = Vec::new();
    let mut rest = input;
    while !rest.is_empty() {
        let (tag, value, next) = read_tlv(rest).map_err(|_| format!("invalid ASN.1 in {label}"))?;
        out.push((tag, value));
        rest = next;
    }
    Ok(out)
}

fn algorithm_identifier<'a>(
    input: &'a [u8],
    label: &str,
) -> Result<(&'a [u8], Option<&'a [u8]>), String> {
    let children = children(input, label)?;
    let (tag, oid) = children
        .first()
        .copied()
        .ok_or_else(|| format!("missing algorithm OID in {label}"))?;
    if tag != 0x06 {
        return Err(format!("invalid algorithm OID in {label}"));
    }
    let params = children.get(1).map(|(_, value)| *value);
    Ok((oid, params))
}

fn pbkdf2_algorithm(oid: &[u8]) -> Result<pbkdf2::Algorithm, String> {
    if oid == HMAC_SHA1_OID {
        Ok(pbkdf2::PBKDF2_HMAC_SHA1)
    } else if oid == HMAC_SHA256_OID {
        Ok(pbkdf2::PBKDF2_HMAC_SHA256)
    } else if oid == HMAC_SHA384_OID {
        Ok(pbkdf2::PBKDF2_HMAC_SHA384)
    } else if oid == HMAC_SHA512_OID {
        Ok(pbkdf2::PBKDF2_HMAC_SHA512)
    } else {
        Err("unsupported PKCS#8 PBKDF2 pseudo-random function".to_owned())
    }
}

fn parse_iteration(value: &[u8]) -> Result<u32, String> {
    if value.is_empty() || value.len() > 4 {
        return Err("invalid PKCS#8 PBKDF2 iteration count".to_owned());
    }
    let mut iterations = 0_u32;
    for byte in value {
        iterations = (iterations << 8) | u32::from(*byte);
    }
    if iterations == 0 || iterations > MAX_ITERATIONS {
        return Err("PKCS#8 PBKDF2 iteration count is out of range".to_owned());
    }
    Ok(iterations)
}

/// Decrypt a DER `EncryptedPrivateKeyInfo` using PBES2 (PBKDF2-HMAC + AES-128/192/256-CBC) and
/// return the inner PKCS#8 `PrivateKeyInfo` DER bytes. Errors never include the password.
pub(super) fn decrypt_pkcs8_pbes2(der: &[u8], password: &str) -> Result<Vec<u8>, String> {
    let (root, rest) = expect_tlv(der, 0x30, "EncryptedPrivateKeyInfo")?;
    if !rest.is_empty() {
        return Err("unexpected trailing data in encrypted PKCS#8 key".to_owned());
    }
    let fields = children(root, "EncryptedPrivateKeyInfo")?;
    if fields.len() < 2 {
        return Err("encrypted PKCS#8 key is missing fields".to_owned());
    }
    let (alg_tag, algorithm) = fields[0];
    let (data_tag, encrypted) = fields[1];
    if alg_tag != 0x30 || data_tag != 0x04 || encrypted.is_empty() {
        return Err("encrypted PKCS#8 key has an invalid structure".to_owned());
    }
    if encrypted.len() > MAX_ENCRYPTED_LEN || encrypted.len() % 16 != 0 {
        return Err("encrypted PKCS#8 key has an invalid ciphertext length".to_owned());
    }
    let algorithm_children = children(algorithm, "encryptionAlgorithm")?;
    let (oid_tag, oid) = algorithm_children
        .first()
        .copied()
        .ok_or_else(|| "encrypted PKCS#8 key has no algorithm".to_owned())?;
    let params = algorithm_children
        .get(1)
        .map(|(_, value)| *value)
        .ok_or_else(|| "encrypted PKCS#8 key has no PBES2 parameters".to_owned())?;
    if oid_tag != 0x06 || oid != PBES2_OID {
        return Err("unsupported PKCS#8 encryption algorithm (only PBES2 is supported)".to_owned());
    }
    let pbes2 = children(params, "PBES2-params")?;
    if pbes2.len() < 2 || pbes2[0].0 != 0x30 || pbes2[1].0 != 0x30 {
        return Err("invalid PKCS#8 PBES2 parameters".to_owned());
    }
    let (kdf_oid, kdf_params) = algorithm_identifier(pbes2[0].1, "keyDerivationFunc")?;
    if kdf_oid != PBKDF2_OID {
        return Err("unsupported PKCS#8 PBES2 key derivation function".to_owned());
    }
    let kdf_params = kdf_params.ok_or_else(|| "PKCS#8 PBKDF2 parameters are missing".to_owned())?;
    let kdf = children(kdf_params, "PBKDF2-params")?;
    let salt = kdf
        .first()
        .filter(|(tag, _)| *tag == 0x04)
        .map(|(_, value)| *value)
        .ok_or_else(|| "PKCS#8 PBKDF2 salt is missing".to_owned())?;
    if salt.is_empty() || salt.len() > 1024 {
        return Err("PKCS#8 PBKDF2 salt has an invalid length".to_owned());
    }
    let iterations = kdf
        .get(1)
        .filter(|(tag, _)| *tag == 0x02)
        .ok_or_else(|| "PKCS#8 PBKDF2 iteration count is missing".to_owned())
        .and_then(|(_, value)| parse_iteration(value))?;
    let mut key_length = None;
    let mut prf = None;
    for (tag, value) in kdf.iter().skip(2) {
        match tag {
            0x02 => {
                key_length = Some(
                    parse_iteration(value)
                        .map_err(|_| "PKCS#8 PBKDF2 key length is invalid".to_owned())?
                        as usize,
                )
            }
            0x30 => {
                let (prf_oid, _) = algorithm_identifier(value, "PBKDF2 PRF")?;
                prf = Some(pbkdf2_algorithm(prf_oid)?);
            }
            _ => {}
        }
    }
    let (cipher_oid, cipher_params) = algorithm_identifier(pbes2[1].1, "encryptionScheme")?;
    let key_len = if cipher_oid == AES_128_CBC_OID {
        16
    } else if cipher_oid == AES_192_CBC_OID {
        24
    } else if cipher_oid == AES_256_CBC_OID {
        32
    } else {
        return Err("unsupported PKCS#8 PBES2 cipher (only AES-CBC is supported)".to_owned());
    };
    if key_length.is_some_and(|length| length != key_len) {
        return Err("PKCS#8 PBKDF2 key length does not match the AES cipher".to_owned());
    }
    let iv = cipher_params
        .filter(|value| value.len() == 16)
        .ok_or_else(|| "PKCS#8 AES-CBC IV is missing or invalid".to_owned())?;
    let algorithm = prf.unwrap_or(pbkdf2::PBKDF2_HMAC_SHA1);
    let nonzero = std::num::NonZeroU32::new(iterations)
        .ok_or_else(|| "PKCS#8 PBKDF2 iteration count is invalid".to_owned())?;
    let mut key = vec![0_u8; key_len];
    pbkdf2::derive(algorithm, nonzero, salt, password.as_bytes(), &mut key);
    let plaintext = aes_cbc_decrypt(&key, iv, encrypted)?;
    unpad_pkcs7(plaintext).ok_or_else(|| "encrypted PKCS#8 key has invalid padding".to_owned())
}

fn unpad_pkcs7(mut data: Vec<u8>) -> Option<Vec<u8>> {
    let pad = usize::from(*data.last()?);
    if pad == 0 || pad > 16 || pad > data.len() {
        return None;
    }
    if !data[data.len() - pad..]
        .iter()
        .all(|byte| usize::from(*byte) == pad)
    {
        return None;
    }
    data.truncate(data.len() - pad);
    Some(data)
}

fn aes_cbc_decrypt(key: &[u8], iv: &[u8], ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    let round_keys = aes_key_expansion(key)?;
    let rounds = round_keys.len() - 1;
    let mut previous = [0_u8; 16];
    previous.copy_from_slice(iv);
    let mut out = Vec::with_capacity(ciphertext.len());
    for chunk in ciphertext.as_chunks::<16>().0 {
        let block = *chunk;
        let mut decrypted = aes_decrypt_block(&block, &round_keys, rounds);
        for index in 0..16 {
            decrypted[index] ^= previous[index];
        }
        out.extend_from_slice(&decrypted);
        previous = block;
    }
    Ok(out)
}

fn aes_key_expansion(key: &[u8]) -> Result<Vec<[u8; 16]>, String> {
    let nk = match key.len() {
        16 => 4,
        24 => 6,
        32 => 8,
        _ => return Err("invalid AES key length".to_owned()),
    };
    let rounds = nk + 6;
    let sbox = aes_sbox();
    let mut words = vec![[0_u8; 4]; 4 * (rounds + 1)];
    for index in 0..nk {
        words[index].copy_from_slice(&key[index * 4..index * 4 + 4]);
    }
    const RCON: [u8; 11] = [
        0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36, 0x6c,
    ];
    for index in nk..4 * (rounds + 1) {
        let mut temp = words[index - 1];
        if index % nk == 0 {
            temp = [temp[1], temp[2], temp[3], temp[0]];
            for byte in &mut temp {
                *byte = sbox[usize::from(*byte)];
            }
            temp[0] ^= RCON[(index / nk).saturating_sub(1).min(RCON.len() - 1)];
        } else if nk > 6 && index % nk == 4 {
            for byte in &mut temp {
                *byte = sbox[usize::from(*byte)];
            }
        }
        for byte in 0..4 {
            words[index][byte] = words[index - nk][byte] ^ temp[byte];
        }
    }
    let mut keys = Vec::with_capacity(rounds + 1);
    for round in 0..=rounds {
        let mut key = [0_u8; 16];
        for column in 0..4 {
            key[column * 4..column * 4 + 4].copy_from_slice(&words[4 * round + column]);
        }
        keys.push(key);
    }
    Ok(keys)
}

fn aes_decrypt_block(block: &[u8; 16], round_keys: &[[u8; 16]], rounds: usize) -> [u8; 16] {
    let sbox = aes_sbox();
    let mut inv_sbox = [0_u8; 256];
    for (index, value) in sbox.iter().enumerate() {
        inv_sbox[usize::from(*value)] = index as u8;
    }
    let mut state = *block;
    add_round_key(&mut state, &round_keys[rounds]);
    for round in (1..rounds).rev() {
        inv_shift_rows(&mut state);
        for byte in &mut state {
            *byte = inv_sbox[usize::from(*byte)];
        }
        add_round_key(&mut state, &round_keys[round]);
        inv_mix_columns(&mut state);
    }
    inv_shift_rows(&mut state);
    for byte in &mut state {
        *byte = inv_sbox[usize::from(*byte)];
    }
    add_round_key(&mut state, &round_keys[0]);
    state
}

fn add_round_key(state: &mut [u8; 16], key: &[u8; 16]) {
    for index in 0..16 {
        state[index] ^= key[index];
    }
}

fn inv_shift_rows(state: &mut [u8; 16]) {
    let old = *state;
    for row in 1..4 {
        for col in 0..4 {
            let source_col = (col + 4 - row) % 4;
            state[row + 4 * col] = old[row + 4 * source_col];
        }
    }
}

fn inv_mix_columns(state: &mut [u8; 16]) {
    for column in 0..4 {
        let offset = column * 4;
        let a0 = state[offset];
        let a1 = state[offset + 1];
        let a2 = state[offset + 2];
        let a3 = state[offset + 3];
        state[offset] = gf_mul(0x0e, a0) ^ gf_mul(0x0b, a1) ^ gf_mul(0x0d, a2) ^ gf_mul(0x09, a3);
        state[offset + 1] =
            gf_mul(0x09, a0) ^ gf_mul(0x0e, a1) ^ gf_mul(0x0b, a2) ^ gf_mul(0x0d, a3);
        state[offset + 2] =
            gf_mul(0x0d, a0) ^ gf_mul(0x09, a1) ^ gf_mul(0x0e, a2) ^ gf_mul(0x0b, a3);
        state[offset + 3] =
            gf_mul(0x0b, a0) ^ gf_mul(0x0d, a1) ^ gf_mul(0x09, a2) ^ gf_mul(0x0e, a3);
    }
}

fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0_u8;
    for _ in 0..8 {
        if b & 1 != 0 {
            product ^= a;
        }
        let high = a & 0x80;
        a <<= 1;
        if high != 0 {
            a ^= 0x1b;
        }
        b >>= 1;
    }
    product
}

fn gf_inverse(value: u8) -> u8 {
    if value == 0 {
        return 0;
    }
    for candidate in 1..=255_u16 {
        let candidate = candidate as u8;
        if gf_mul(value, candidate) == 1 {
            return candidate;
        }
    }
    0
}

fn aes_sbox() -> [u8; 256] {
    let mut sbox = [0_u8; 256];
    for value in 0..=255_u16 {
        let inverse = gf_inverse(value as u8);
        sbox[value as usize] = inverse
            ^ inverse.rotate_left(1)
            ^ inverse.rotate_left(2)
            ^ inverse.rotate_left(3)
            ^ inverse.rotate_left(4)
            ^ 0x63;
    }
    sbox
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes_decrypts_a_known_fips_197_block() {
        // FIPS-197 Appendix C.1 AES-128 example: ciphertext -> plaintext.
        let key = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let plaintext = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        let ciphertext = [
            0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4,
            0xc5, 0x5a,
        ];
        let zero_iv = [0_u8; 16];
        let decrypted = aes_cbc_decrypt(&key, &zero_iv, &ciphertext).unwrap();
        assert_eq!(decrypted, plaintext);
    }

    #[test]
    fn malformed_pbes2_inputs_fail_closed() {
        assert!(decrypt_pkcs8_pbes2(&[], "pw").is_err());
        assert!(decrypt_pkcs8_pbes2(&[0x30, 0x00], "pw").is_err());
        assert!(unpad_pkcs7(vec![1, 2, 3]).is_none());
    }
}
