//! Every node must agree on which signatures are valid, so a new Ed25519 library may only replace
//! the old one if it accepts and rejects exactly the same inputs. This feeds the ed25519-dalek the
//! node pins (`current`) and 2.2.0, which releases up to 0.6.32 used (`previous`), the same keys,
//! signatures and messages, the way `consensus::verify_signature` decodes and checks them, and
//! requires the same verdict. The inputs cover the cases where Ed25519 implementations are known to disagree:
//! small-order and non-canonical points as key or R, and non-canonical or oversized s.

use current as v3;
use previous as v2;
use proptest::prelude::*;

/// The consensus check with the current library: key decoding, signature length, verification.
fn verdict_v3(key: &[u8; 32], signature: &[u8], message: &[u8]) -> Result<(), &'static str> {
    use v3::Verifier;
    let key = v3::VerifyingKey::from_bytes(key).map_err(|_| "key")?;
    let signature = v3::Signature::from_slice(signature).map_err(|_| "length")?;
    key.verify(message, &signature).map_err(|_| "signature")
}

/// The same check with the previous library.
fn verdict_v2(key: &[u8; 32], signature: &[u8], message: &[u8]) -> Result<(), &'static str> {
    use v2::Verifier;
    let key = v2::VerifyingKey::from_bytes(key).map_err(|_| "key")?;
    let signature = v2::Signature::from_slice(signature).map_err(|_| "length")?;
    key.verify(message, &signature).map_err(|_| "signature")
}

fn assert_same(key: &[u8; 32], signature: &[u8], message: &[u8]) -> Result<(), &'static str> {
    let current = verdict_v3(key, signature, message);
    assert_eq!(
        current,
        verdict_v2(key, signature, message),
        "key {} signature {} message {}",
        hex(key),
        hex(signature),
        hex(message),
    );
    current
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn bytes32(text: &str) -> [u8; 32] {
    let mut out = [0; 32];
    for (index, byte) in out.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).unwrap();
    }
    out
}

/// The group order L, little-endian.
const ORDER: &str = "edd3f55c1a631258d69cf7a2def9de1400000000000000000000000000000010";

/// Little-endian addition modulo 2^256.
fn add(left: &[u8; 32], right: &[u8; 32]) -> [u8; 32] {
    let mut out = [0; 32];
    let mut carry = 0u16;
    for index in 0..32 {
        let sum = u16::from(left[index]) + u16::from(right[index]) + carry;
        out[index] = sum as u8;
        carry = sum >> 8;
    }
    out
}

/// Encodings of the eight small-order points, plus their non-canonical sign-bit variants.
fn small_order_points() -> Vec<[u8; 32]> {
    [
        "0100000000000000000000000000000000000000000000000000000000000000",
        "0100000000000000000000000000000000000000000000000000000000000080",
        "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff",
        "0000000000000000000000000000000000000000000000000000000000000000",
        "0000000000000000000000000000000000000000000000000000000000000080",
        "26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc05",
        "26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc85",
        "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a",
        "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac03fa",
    ]
    .into_iter()
    .map(bytes32)
    .collect()
}

/// Every y in [p, 2^255): encodings a strict decoder rejects and a lenient one reduces mod p.
fn non_canonical_points() -> Vec<[u8; 32]> {
    (0u8..19)
        .flat_map(|offset| {
            let mut encoding = [0xff; 32];
            encoding[0] = 0xed + offset;
            encoding[31] = 0x7f;
            let mut negative = encoding;
            negative[31] = 0xff;
            [encoding, negative]
        })
        .collect()
}

fn signed(seed: u8, message: &[u8]) -> ([u8; 32], [u8; 64]) {
    use v3::Signer;
    let key = v3::SigningKey::from_bytes(&[seed; 32]);
    (key.verifying_key().to_bytes(), key.sign(message).to_bytes())
}

#[test]
fn both_libraries_agree_on_small_order_and_non_canonical_inputs() {
    let message = b"iuna ed25519 compatibility";
    let (real_key, real_signature) = signed(7, message);
    let real_r: [u8; 32] = real_signature[..32].try_into().unwrap();
    let real_s: [u8; 32] = real_signature[32..].try_into().unwrap();
    let order = bytes32(ORDER);

    let mut points = small_order_points();
    points.extend(non_canonical_points());
    let keys = points
        .iter()
        .copied()
        .chain([real_key, signed(9, message).0]);
    let rs: Vec<[u8; 32]> = points.iter().copied().chain([real_r]).collect();
    let one = {
        let mut one = [0; 32];
        one[0] = 1;
        one
    };
    let scalars = [
        [0; 32],
        one,
        real_s,
        order,
        add(&order, &one),
        add(&real_s, &order),
        [0xff; 32],
    ];

    let (mut accepted, mut checked) = (0, 0);
    for key in keys {
        for r in &rs {
            for s in &scalars {
                let mut signature = [0; 64];
                signature[..32].copy_from_slice(r);
                signature[32..].copy_from_slice(s);
                for message in [&message[..], b""] {
                    checked += 1;
                    accepted += usize::from(assert_same(&key, &signature, message).is_ok());
                }
            }
        }
    }
    // The genuine signature is in the grid; small-order keys accept more. All agree.
    assert!(accepted >= 1, "{accepted} of {checked}");
    assert_eq!(assert_same(&real_key, &real_signature, message), Ok(()));
    let mut non_canonical_s = real_signature;
    non_canonical_s[32..].copy_from_slice(&add(&real_s, &order));
    assert_eq!(
        assert_same(&real_key, &non_canonical_s, message),
        Err("signature")
    );
}

#[test]
fn current_is_the_version_the_node_pins() {
    let node = include_str!("../../../Cargo.toml");
    let here = include_str!("../Cargo.toml");
    let pinned = |manifest: &str, prefix: &str| {
        manifest
            .lines()
            .find_map(|line| line.strip_prefix(prefix))
            .map(str::to_owned)
    };
    let node = pinned(node, "ed25519-dalek = ").expect("the node pins ed25519-dalek");
    let here = pinned(here, "current = { package = \"ed25519-dalek\", version = ")
        .expect("current pins ed25519-dalek");
    assert_eq!(here, format!("{node} }}"));
}

#[test]
fn both_libraries_agree_on_signature_lengths() {
    let message = b"length";
    let (key, signature) = signed(3, message);
    for length in [0, 1, 32, 63, 65, 128] {
        let mut bytes = signature.to_vec();
        bytes.resize(length, 0);
        assert_eq!(assert_same(&key, &bytes, message), Err("length"));
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    #[test]
    fn both_libraries_accept_genuine_signatures_and_agree_on_tampered_ones(
        seed in any::<[u8; 32]>(),
        message in proptest::collection::vec(any::<u8>(), 0..256),
        flip in 0usize..(32 + 64) * 8,
    ) {
        use v3::Signer;
        let signing = v3::SigningKey::from_bytes(&seed);
        let key = signing.verifying_key().to_bytes();
        let signature = signing.sign(&message).to_bytes();
        prop_assert_eq!(assert_same(&key, &signature, &message), Ok(()));

        let (mut key, mut signature) = (key, signature);
        if flip < 256 {
            key[flip / 8] ^= 1 << (flip % 8);
        } else {
            let bit = flip - 256;
            signature[bit / 8] ^= 1 << (bit % 8);
        }
        assert_same(&key, &signature, &message).ok();
    }

    #[test]
    fn both_libraries_agree_on_arbitrary_bytes(
        key in any::<[u8; 32]>(),
        r in any::<[u8; 32]>(),
        s in any::<[u8; 32]>(),
        message in proptest::collection::vec(any::<u8>(), 0..64),
    ) {
        let mut signature = [0; 64];
        signature[..32].copy_from_slice(&r);
        signature[32..].copy_from_slice(&s);
        assert_same(&key, &signature, &message).ok();
    }
}
