//! Dependency-light Nostr/BIP-340 signing and bech32 identity helpers, ported from upstream
//! `plugins/platforms/buzz/nostr_auth.py` and the Bech32 helpers used by the Buzz adapter.

use num_bigint::BigUint;
use num_traits::{One, Zero};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

const BECH32_CHARSET: &[u8; 32] = b"qpzry9x8gf2tvdw0s3jn54khce6mua7l";
const BECH32_GENERATORS: [u32; 5] = [0x3B6A57B2, 0x26508E6D, 0x1EA119FA, 0x3D4233DD, 0x2A1462B3];
const HEX_CHARS: &str = "0123456789abcdef";

type Point = Option<(BigUint, BigUint)>;

fn field_order() -> BigUint {
    (BigUint::one() << 256usize) - (BigUint::from(1u32) << 32usize) - BigUint::from(977u32)
}

fn curve_order() -> BigUint {
    BigUint::parse_bytes(
        b"FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFEBAAEDCE6AF48A03BBFD25E8CD0364141",
        16,
    )
    .unwrap()
}

fn generator() -> Point {
    let x = BigUint::parse_bytes(
        b"79BE667EF9DCBBAC55A06295CE870B07029BFCDB2DCE28D959F2815B16F81798",
        16,
    )
    .unwrap();
    let y = BigUint::parse_bytes(
        b"483ADA7726A3C4655DA4FBFC0E1108A8FD17B448A68554199C47D08FFB10D4B8",
        16,
    )
    .unwrap();
    Some((x, y))
}

fn mod_inverse(value: &BigUint, modulus: &BigUint) -> BigUint {
    value.modpow(&(modulus - BigUint::from(2u32)), modulus)
}

fn point_add(left: Point, right: Point, p: &BigUint) -> Point {
    let (l, r) = match (left, right) {
        (None, right) => return right,
        (left, None) => return left,
        (Some(l), Some(r)) => (l, r),
    };
    let (x1, y1) = l;
    let (x2, y2) = r;
    let slope = if x1 == x2 {
        if (&y1 + &y2) % p == BigUint::zero() {
            return None;
        }
        let numerator = (BigUint::from(3u32) * &x1 * &x1) % p;
        let denominator = (BigUint::from(2u32) * &y1) % p;
        (numerator * mod_inverse(&denominator, p)) % p
    } else {
        let numerator = (&y2 + p - &y1) % p;
        let denominator = (&x2 + p - &x1) % p;
        (numerator * mod_inverse(&denominator, p)) % p
    };
    let x3 = (&slope * &slope + p - &x1 + p - &x2) % p;
    let y3 = (&slope * (&x1 + p - &x3) + p - &y1) % p;
    Some((x3, y3))
}

fn point_multiply(mut scalar: BigUint, point: Point, p: &BigUint) -> Point {
    let mut result = None;
    let mut addend = point;
    while !scalar.is_zero() {
        if (&scalar & BigUint::one()) == BigUint::one() {
            result = point_add(result, addend.clone(), p);
        }
        addend = point_add(addend.clone(), addend, p);
        scalar >>= 1usize;
    }
    result
}

fn tagged_hash(tag: &str, payload: &[u8]) -> Vec<u8> {
    let tag_hash = Sha256::digest(tag.as_bytes());
    let mut hasher = Sha256::new();
    hasher.update(tag_hash);
    hasher.update(tag_hash);
    hasher.update(payload);
    hasher.finalize().to_vec()
}

fn bytes_to_biguint(bytes: &[u8]) -> BigUint {
    BigUint::from_bytes_be(bytes)
}

fn biguint_to_32(value: &BigUint) -> [u8; 32] {
    let bytes = value.to_bytes_be();
    let mut out = [0u8; 32];
    let start = 32usize.saturating_sub(bytes.len());
    let len = bytes.len().min(32);
    out[start..start + len].copy_from_slice(&bytes[bytes.len() - len..]);
    out
}

fn bech32_polymod(values: &[u8]) -> u32 {
    let mut checksum = 1u32;
    for value in values {
        let top = checksum >> 25;
        checksum = ((checksum & 0x1FF_FFFF) << 5) ^ u32::from(*value);
        for (index, generator) in BECH32_GENERATORS.iter().enumerate() {
            if ((top >> index) & 1) == 1 {
                checksum ^= generator;
            }
        }
    }
    checksum
}

fn bech32_hrp_expand(hrp: &str) -> Vec<u8> {
    let mut out = Vec::new();
    for ch in hrp.bytes() {
        out.push(ch >> 5);
    }
    out.push(0);
    for ch in hrp.bytes() {
        out.push(ch & 31);
    }
    out
}

fn convertbits(data: &[u8], from: u32, to: u32, pad: bool) -> Option<Vec<u8>> {
    let mut acc = 0u32;
    let mut bits = 0u32;
    let mut out = Vec::new();
    let maxv = (1u32 << to) - 1;
    for value in data {
        if u32::from(*value) >> from != 0 {
            return None;
        }
        acc = (acc << from) | u32::from(*value);
        bits += from;
        while bits >= to {
            bits -= to;
            out.push(((acc >> bits) & maxv) as u8);
        }
    }
    if pad {
        if bits > 0 {
            out.push(((acc << (to - bits)) & maxv) as u8);
        }
    } else if bits >= from || ((acc << (to - bits)) & maxv) != 0 {
        return None;
    }
    Some(out)
}

fn decode_bech32(value: &str, expected_hrp: &str) -> Result<Vec<u8>, String> {
    let lowered = value.to_ascii_lowercase();
    let separator = lowered
        .rfind('1')
        .ok_or_else(|| "invalid bech32 encoding".to_owned())?;
    if separator < 1 || separator + 7 > lowered.len() {
        return Err("invalid bech32 encoding".to_owned());
    }
    let hrp = &lowered[..separator];
    if hrp != expected_hrp {
        return Err(format!("bech32 value must use the {expected_hrp} prefix"));
    }
    let data: Vec<u8> = lowered[separator + 1..]
        .chars()
        .map(|ch| {
            BECH32_CHARSET
                .iter()
                .position(|symbol| *symbol == ch as u8)
                .map(|index| index as u8)
                .ok_or_else(|| format!("invalid character in {expected_hrp}"))
        })
        .collect::<Result<_, _>>()?;
    let mut values = bech32_hrp_expand(hrp);
    values.extend_from_slice(&data);
    if bech32_polymod(&values) != 1 {
        return Err(format!("invalid {expected_hrp} checksum"));
    }
    let payload = convertbits(&data[..data.len() - 6], 5, 8, false)
        .ok_or_else(|| format!("invalid {expected_hrp} padding"))?;
    if payload.len() != 32 {
        return Err(format!("{expected_hrp} must encode exactly 32 bytes"));
    }
    Ok(payload)
}

fn encode_bech32(hrp: &str, payload: &[u8]) -> Option<String> {
    let data = convertbits(payload, 8, 5, true)?;
    let mut values = bech32_hrp_expand(hrp);
    values.extend_from_slice(&data);
    values.extend_from_slice(&[0u8; 6]);
    let polymod = bech32_polymod(&values) ^ 1;
    let checksum: Vec<u8> = (0..6)
        .map(|index| ((polymod >> (5 * (5 - index))) & 31) as u8)
        .collect();
    let mut out = format!("{hrp}1");
    for value in data.into_iter().chain(checksum) {
        out.push(BECH32_CHARSET[value as usize] as char);
    }
    Some(out)
}

fn decode_nsec(value: &str) -> Result<[u8; 32], String> {
    let bytes = decode_bech32(value, "nsec")?;
    let mut out = [0u8; 32];
    out.copy_from_slice(&bytes);
    Ok(out)
}

pub fn decode_private_key(value: &str) -> Result<BigUint, String> {
    let raw = value.trim();
    let key_bytes = if raw.to_ascii_lowercase().starts_with("nsec1") {
        decode_nsec(raw)?
    } else {
        let decoded = hex_bytes(raw)
            .ok_or_else(|| "private key must be 64 hex characters or nsec".to_owned())?;
        if decoded.len() != 32 {
            return Err("private key must be 32 bytes".to_owned());
        }
        let mut out = [0u8; 32];
        out.copy_from_slice(&decoded);
        out
    };
    let key = bytes_to_biguint(&key_bytes);
    if key.is_zero() || key >= curve_order() {
        return Err("private key is outside the secp256k1 range".to_owned());
    }
    Ok(key)
}

pub fn public_key_hex(private_key: &str) -> Result<String, String> {
    let secret = decode_private_key(private_key)?;
    let p = field_order();
    let point =
        point_multiply(secret, generator(), &p).ok_or_else(|| "invalid private key".to_owned())?;
    Ok(hex_string(&biguint_to_32(&point.0)))
}

pub fn schnorr_sign(
    message: &[u8],
    private_key: &str,
    auxiliary_randomness: Option<[u8; 32]>,
) -> Result<[u8; 64], String> {
    if message.len() != 32 {
        return Err("BIP-340 signs a 32-byte message".to_owned());
    }
    let secret = decode_private_key(private_key)?;
    let p = field_order();
    let order = curve_order();
    let public_point = point_multiply(secret.clone(), generator(), &p)
        .ok_or_else(|| "invalid private key".to_owned())?;
    let public_x = biguint_to_32(&public_point.0);
    let adjusted_secret = if (&public_point.1 & BigUint::one()) == BigUint::zero() {
        secret.clone()
    } else {
        &order - &secret
    };
    let aux = auxiliary_randomness.unwrap_or_else(|| {
        let uuid = uuid::Uuid::new_v4();
        let mut bytes = [0u8; 32];
        bytes[..16].copy_from_slice(uuid.as_bytes());
        bytes[16..].copy_from_slice(uuid.as_bytes());
        bytes
    });
    let aux_hash = bytes_to_biguint(&tagged_hash("BIP0340/aux", &aux));
    let masked = biguint_to_32(&(&adjusted_secret ^ aux_hash));
    let mut nonce_input = Vec::new();
    nonce_input.extend_from_slice(&masked);
    nonce_input.extend_from_slice(&public_x);
    nonce_input.extend_from_slice(message);
    let nonce = bytes_to_biguint(&tagged_hash("BIP0340/nonce", &nonce_input)) % &order;
    if nonce.is_zero() {
        return Err("BIP-340 produced a zero nonce".to_owned());
    }
    let nonce_point = point_multiply(nonce.clone(), generator(), &p)
        .ok_or_else(|| "BIP-340 produced an invalid nonce point".to_owned())?;
    let nonce_x = biguint_to_32(&nonce_point.0);
    let adjusted_nonce = if (&nonce_point.1 & BigUint::one()) == BigUint::zero() {
        nonce
    } else {
        &order - nonce
    };
    let mut challenge_input = Vec::new();
    challenge_input.extend_from_slice(&nonce_x);
    challenge_input.extend_from_slice(&public_x);
    challenge_input.extend_from_slice(message);
    let challenge = bytes_to_biguint(&tagged_hash("BIP0340/challenge", &challenge_input)) % &order;
    let s = (&adjusted_nonce + (&challenge * &adjusted_secret)) % &order;
    let mut sig = [0u8; 64];
    sig[..32].copy_from_slice(&nonce_x);
    sig[32..].copy_from_slice(&biguint_to_32(&s));
    Ok(sig)
}

pub fn parse_auth_tag(raw: &Value) -> Result<Vec<String>, String> {
    let parsed = match raw {
        Value::String(text) => serde_json::from_str::<Value>(text)
            .map_err(|_| "Buzz auth tag is not valid JSON".to_owned())?,
        other => other.clone(),
    };
    let Some(items) = parsed.as_array() else {
        return Err("Buzz auth tag must be a four-string auth tag".to_owned());
    };
    if items.len() != 4 || items[0].as_str() != Some("auth") {
        return Err("Buzz auth tag must be a four-string auth tag".to_owned());
    }
    let Some(parts) = items
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect::<Option<Vec<String>>>()
    else {
        return Err("Buzz auth tag must be a four-string auth tag".to_owned());
    };
    Ok(parts)
}

pub fn build_auth_event(
    private_key: &str,
    challenge: &str,
    relay_url: &str,
    auth_tag: Option<&[String]>,
    created_at: Option<i64>,
    auxiliary_randomness: Option<[u8; 32]>,
) -> Result<Value, String> {
    let pubkey = public_key_hex(private_key)?;
    let timestamp = created_at.unwrap_or_else(|| chrono::Utc::now().timestamp());
    let mut tags: Vec<Value> = vec![json!(["relay", relay_url]), json!(["challenge", challenge])];
    if let Some(tag) = auth_tag {
        tags.push(json!(tag));
    }
    let serialized = serde_json::to_string(&json!([0, pubkey, timestamp, 22242, tags, ""]))
        .map_err(|error| error.to_string())?;
    let event_id = Sha256::digest(serialized.as_bytes());
    let sig = schnorr_sign(&event_id, private_key, auxiliary_randomness)?;
    let sig_hex: Vec<String> = sig.iter().map(|byte| format!("{byte:02x}")).collect();
    Ok(json!({
        "id": event_id.iter().map(|byte| format!("{byte:02x}")).collect::<String>(),
        "pubkey": pubkey,
        "created_at": timestamp,
        "kind": 22242,
        "tags": tags,
        "content": "",
        "sig": sig_hex.join(""),
    }))
}

pub fn hex_to_npub(pubkey_hex: &str) -> Option<String> {
    let raw = hex_bytes(pubkey_hex.trim())?;
    if raw.len() != 32 {
        return None;
    }
    encode_bech32("npub", &raw)
}

pub fn npub_to_hex(npub: &str) -> Option<String> {
    let bytes = decode_bech32(npub.trim(), "npub").ok()?;
    Some(hex_string(&bytes))
}

pub fn normalize_user_ref(reference: &str) -> Option<String> {
    let reference = reference.trim().to_ascii_lowercase();
    if reference.is_empty() {
        return None;
    }
    if reference.starts_with("npub1") {
        return npub_to_hex(&reference);
    }
    (reference.len() == 64 && reference.chars().all(|ch| ch.is_ascii_hexdigit()))
        .then_some(reference)
}

fn hex_bytes(value: &str) -> Option<Vec<u8>> {
    if !value.len().is_multiple_of(2) {
        return None;
    }
    (0..value.len())
        .step_by(2)
        .map(|index| u8::from_str_radix(&value[index..index + 2], 16).ok())
        .collect()
}

fn hex_string(bytes: &[u8]) -> String {
    let _ = HEX_CHARS;
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const TEST_PRIVATE_KEY: &str =
        "0000000000000000000000000000000000000000000000000000000000000003";
    const SELF_PUBKEY: &str = "9fd5c7ba6d3ef224da78f541e0fcb9c50f72cc63edb19aae76ac6a0474dfa860";
    const SELF_NPUB: &str = "npub1nl2u0wnd8mezfknc74q7pl9ec58h9nrrakce4tnk434qgaxl4psqe5twr6";

    #[test]
    fn bip340_vector_zero_matches_official_signature() {
        let signature = schnorr_sign(&[0u8; 32], TEST_PRIVATE_KEY, Some([0u8; 32])).unwrap();
        assert_eq!(
            hex_string(&signature).to_ascii_uppercase(),
            "E907831F80848D1069A5371B402410364BDF1C5F8307B0084C55F1CE2DCA8215\
             25F66A4A85EA8B71E482A74F382D2CE5EBEEE8FDB2172F477DF4900D310536C0"
                .replace(' ', "")
        );
        assert_eq!(
            public_key_hex(TEST_PRIVATE_KEY)
                .unwrap()
                .to_ascii_uppercase(),
            "F9308A019258C31049344F85F89D5229B531C845836F99B08601F113BCE036F9"
        );
    }

    #[test]
    fn bech32_round_trip_and_bad_keys() {
        assert_eq!(hex_to_npub(SELF_PUBKEY).as_deref(), Some(SELF_NPUB));
        assert_eq!(npub_to_hex(SELF_NPUB).as_deref(), Some(SELF_PUBKEY));
        assert_eq!(normalize_user_ref(SELF_NPUB).as_deref(), Some(SELF_PUBKEY));
        assert_eq!(
            normalize_user_ref(SELF_PUBKEY).as_deref(),
            Some(SELF_PUBKEY)
        );
        assert_eq!(normalize_user_ref("not-a-key"), None);
        assert!(decode_private_key("not-a-key").is_err());
        assert!(decode_private_key(&"00".repeat(32)).is_err());
        assert!(decode_private_key("nsec1qqqqqqqq").is_err());
    }

    #[test]
    fn auth_event_shape_and_owner_tag() {
        let tag = vec![
            "auth".to_owned(),
            "b".repeat(64),
            String::new(),
            "c".repeat(128),
        ];
        let event = build_auth_event(
            TEST_PRIVATE_KEY,
            "challenge-1",
            "wss://relay.example",
            Some(&tag),
            Some(1_700_000_000),
            Some([0u8; 32]),
        )
        .unwrap();
        assert_eq!(event["kind"], json!(22242));
        assert_eq!(event["tags"][0], json!(["relay", "wss://relay.example"]));
        assert_eq!(event["tags"][1], json!(["challenge", "challenge-1"]));
        assert_eq!(event["tags"][2][0], json!("auth"));
        assert_eq!(event["sig"].as_str().unwrap().len(), 128);
        assert_eq!(
            event["pubkey"],
            json!(public_key_hex(TEST_PRIVATE_KEY).unwrap())
        );
        assert!(parse_auth_tag(&json!("not json")).is_err());
        assert!(parse_auth_tag(&json!(["auth", 1, "", ""])).is_err());
    }
}
