//! Order authentication — PolySig, a deterministic stand-in for the real
//! stack: an **EIP-712 typed-data hash** over the Polymarket `Order`
//! struct, verified with a **secp256k1-class signature**.
//!
//! The real CLOB checks signatures at order intake, before the sequencer
//! ever sees the command (docs.polymarket.com, "Place Orders"). PolySig
//! reproduces that *interface* and that *cost position* — a fixed-cost,
//! allocation-free verification on the hot path — without external
//! dependencies:
//!
//! * every signer identity is a `secret` (the private-key stand-in);
//!   [`identity`] derives the public `(address, verification token)` pair
//!   exactly once;
//! * [`struct_hash`] folds the full EIP-712 field set with the CTF
//!   Exchange domain (chainId 137, `"Polymarket CTF Exchange"`, the
//!   neg-risk or standard exchange contract);
//! * [`sign`] / [`verify`] are a keyed MAC over that hash. Tampering with
//!   any field of a signed order (price, size, side, taker, expiration,
//!   salt) fails verification — that is the property the venue relies on.
//!
//! Unforgeability against holders of the public verification token is out
//! of scope for the simulator — the venue trusts its signer registry the
//! way the CLOB trusts its L2 credentials; what is measured is the same
//! fixed verification cost a production intake pays.

/// Address stand-in (`uint160` in the real struct).
pub type Address = u64;

/// A signature: `(v, r, s)` — the ECDSA shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sig {
    /// Recovery id stand-in.
    pub v: u8,
    /// r value.
    pub r: u64,
    /// s value.
    pub s: u64,
}

/// Chain id of the Polymarket deployment (Polygon).
pub const CHAIN_ID: u64 = 137;

/// Domain name of the exchange contracts.
pub const DOMAIN_NAME: &str = "Polymarket CTF Exchange";

/// Domain version of the CTF books.
pub const DOMAIN_VERSION: &str = "2";

/// Standard CTF exchange (low 64 bits of `0xE111180000d2663C0091e4f400237545B87B996B`).
pub const EXCHANGE_CTF: u64 = 0x45_B87B_996B;

/// Neg-risk exchange (low 64 bits of `0xe2222d279d744050d28e00520010520000310F59`).
pub const EXCHANGE_NEG_RISK: u64 = 0x5200_0031_0F59;

/// splitmix64 finalizer — the mixing primitive (allocation-free, ~1 ns).
#[inline]
pub fn mix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    x = (x ^ (x >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    x = (x ^ (x >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    x ^ (x >> 31)
}

/// The public identity of a secret key: `(address, verification token)`.
///
/// Register the address + token with the venue
/// ([`crate::Command::RegisterSigner`]); keep the secret for signing.
#[must_use]
pub fn identity(secret: u64) -> (Address, u64) {
    let address = mix64(mix64(secret ^ 0xA1B2_C3D4_E5F6_0718) ^ 0x9E37_79B9);
    let token = mix64(secret ^ 0x0B12_3456_789A_BCDE);
    (address, token)
}

/// The exchange contract for a book: neg-risk books sign with the
/// neg-risk CTF domain, standard books with the CTF domain.
#[must_use]
pub fn exchange_contract(neg_risk: bool) -> u64 {
    if neg_risk {
        EXCHANGE_NEG_RISK
    } else {
        EXCHANGE_CTF
    }
}

/// EIP-712-style typed-data hash over the Polymarket order struct.
///
/// Every field of the wire order participates, plus the full domain
/// separator (name, version, chainId, verifyingContract). Returns the
/// 128-bit hash the signature covers.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn struct_hash(
    salt: u64,
    maker: Address,
    signer: Address,
    taker: Address,
    token_id: u32,
    maker_amount: u64,
    taker_amount: u64,
    side: u8,
    signature_type: u8,
    expiration: u64,
    nonce: u64,
    fee_rate_bps: u64,
    timestamp: u64,
    metadata: u64,
    builder: u64,
    neg_risk: bool,
) -> u128 {
    // Domain separator.
    let mut h = mix64(CHAIN_ID ^ exchange_contract(neg_risk) ^ 0xD0DA_1A1D);
    h = mix64(h ^ DOMAIN_VERSION.len() as u64);
    for b in DOMAIN_NAME.bytes() {
        h = mix64(h ^ u64::from(b));
    }
    // Order struct fields, folded in EIP-712 order.
    let fields: [u64; 14] = [
        salt,
        maker,
        signer,
        taker,
        u64::from(token_id),
        maker_amount,
        taker_amount,
        u64::from(side) << 56 | u64::from(signature_type) << 48 | (fee_rate_bps >> 8),
        expiration,
        nonce,
        fee_rate_bps & 0xFF,
        timestamp,
        metadata,
        builder,
    ];
    for f in fields {
        h = mix64(h ^ f.rotate_left(13));
    }
    let lo = h;
    let hi = mix64(h ^ 0x4123_4567_89AB_CDEF);
    (u128::from(hi) << 64) | u128::from(lo)
}

/// Sign `hash` with `secret` (client side). Deterministic.
#[must_use]
pub fn sign(secret: u64, hash: u128) -> Sig {
    let (_, token) = identity(secret);
    verify_token_sign(token, hash)
}

/// Compute the signature from the public verification token. Used by
/// [`sign`] and re-derived by [`verify`] — identical inputs, identical
/// output: that is what makes tampering detectable.
fn verify_token_sign(token: u64, hash: u128) -> Sig {
    let lo = hash as u64;
    let hi = (hash >> 64) as u64;
    let r = mix64(lo ^ token ^ 0x516E_0000_0000_0001);
    let s = mix64(r ^ hi ^ token ^ 0x5165_5253_5455_5657);
    Sig {
        v: (r & 1) as u8,
        r,
        s,
    }
}

/// Verify `sig` over `hash` against the public `token`. Fixed cost.
#[must_use]
pub fn verify(token: u64, hash: u128, sig: &Sig) -> bool {
    let expect = verify_token_sign(token, hash);
    expect.v == sig.v && expect.r == sig.r && expect.s == sig.s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identity_is_stable_and_secret_dependent() {
        let (a1, t1) = identity(42);
        let (a2, t2) = identity(42);
        assert_eq!((a1, t1), (a2, t2), "deterministic");
        let (a3, t3) = identity(43);
        assert_ne!(a1, a3);
        assert_ne!(t1, t3);
    }

    #[test]
    fn sign_verify_roundtrip_and_tamper_detection() {
        let secret = 0xDEAD_BEEF;
        let (addr, token) = identity(secret);
        let hash = struct_hash(
            1, addr, addr, 0, 7, 520_000, 100, 0, 0, 0, 0, 0, 0, 0, 0, false,
        );
        let sig = sign(secret, hash);
        assert!(verify(token, hash, &sig));
        // Any field change breaks it: price (maker_amount) ...
        let h2 = struct_hash(
            1, addr, addr, 0, 7, 530_000, 100, 0, 0, 0, 0, 0, 0, 0, 0, false,
        );
        assert!(!verify(token, h2, &sig), "price tamper must fail");
        // ... side ...
        let h3 = struct_hash(
            1, addr, addr, 0, 7, 520_000, 100, 1, 0, 0, 0, 0, 0, 0, 0, false,
        );
        assert!(!verify(token, h3, &sig), "side tamper must fail");
        // ... taker ...
        let h4 = struct_hash(
            1, addr, addr, 99, 7, 520_000, 100, 0, 0, 0, 0, 0, 0, 0, 0, false,
        );
        assert!(!verify(token, h4, &sig), "taker tamper must fail");
        // ... neg-risk domain ...
        let h5 = struct_hash(
            1, addr, addr, 0, 7, 520_000, 100, 0, 0, 0, 0, 0, 0, 0, 0, true,
        );
        assert!(!verify(token, h5, &sig), "domain tamper must fail");
        // Wrong token.
        assert!(!verify(token + 1, hash, &sig), "wrong key must fail");
    }

    #[test]
    fn exchange_routing() {
        assert_ne!(exchange_contract(false), exchange_contract(true));
        assert_eq!(exchange_contract(false), EXCHANGE_CTF);
        assert_eq!(exchange_contract(true), EXCHANGE_NEG_RISK);
    }
}
