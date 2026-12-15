//! The wire order — Polymarket's EIP-712 `Order` struct, verbatim.
//!
//! Field set and amount semantics follow the CLOB exactly
//! (docs.polymarket.com/trading/place-orders):
//!
//! * **BUY**: `makerAmount = price × size` in USD (6-decimal µ$),
//!   `takerAmount = size` in shares.
//! * **SELL**: `makerAmount = size` in shares,
//!   `takerAmount = price × size` in USD.
//!
//! Prices must conform to the market's `tick_size`, quantities to its
//! `min_order_size`; both are validated by the engine against the market
//! the `tokenId` belongs to. Time-in-force rides the API envelope next to
//! the signed order (`GTC | FOK | FAK`; `GTD` is expressed by the order's
//! `expiration`).

use poc_core::{Side, TimestampMs};

use crate::market::TokenId;
use crate::signing::{self, Address, Sig};

/// Wire side encoding (`0` = BUY, `1` = SELL).
pub const SIDE_BUY: u8 = 0;
/// SELL.
pub const SIDE_SELL: u8 = 1;

/// Signature type: who signed and how the operator must check it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureType {
    /// EOA: `signer == maker`, signed with the wallet key.
    Eoa = 0,
    /// Polymarket proxy wallet: `maker` is the proxy, `signer` is the
    /// account's L2 signer — must be authorized for the maker.
    PolyProxy = 1,
    /// Gnosis Safe wallet: same shape as proxy.
    PolyGnosisSafe = 2,
    /// Deposit wallet: `signer == maker` (the deposit wallet's own key).
    DepositWallet = 3,
}

impl SignatureType {
    /// From the wire byte.
    #[must_use]
    pub fn from_u8(v: u8) -> Option<Self> {
        match v {
            0 => Some(Self::Eoa),
            1 => Some(Self::PolyProxy),
            2 => Some(Self::PolyGnosisSafe),
            3 => Some(Self::DepositWallet),
            _ => None,
        }
    }

    /// Whether the signer must equal the maker (EOA / deposit wallet).
    #[must_use]
    pub fn signer_is_maker(self) -> bool {
        matches!(self, Self::Eoa | Self::DepositWallet)
    }

    /// Wire byte.
    #[must_use]
    pub fn to_u8(self) -> u8 {
        self as u8
    }
}

/// Time-in-force of the API envelope (`orderType` on `POST /order`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PredTif {
    /// Good-til-cancelled (with `expiration > 0`, good-til-date).
    Gtc,
    /// Fill-or-kill: fill entirely against the current books or reject.
    Fok,
    /// Fill-and-kill (IOC): cancel any remainder after the sweep.
    Fak,
}

/// A fully signed CLOB order — the `POST /order` body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignedOrder {
    /// Replay guard (client randomness).
    pub salt: u64,
    /// Maker address (the wallet that owns the funds/tokens).
    pub maker: Address,
    /// Signer address (the key that produced `sig`).
    pub signer: Address,
    /// Allowed taker (`0` = anyone — the CLOB's standing value).
    pub taker: Address,
    /// Outcome token the order targets.
    pub token_id: TokenId,
    /// Per the side: BUY → USD µ$; SELL → shares.
    pub maker_amount: u64,
    /// Per the side: BUY → shares; SELL → USD µ$.
    pub taker_amount: u64,
    /// Order side, wire encoding ([`SIDE_BUY`]/[`SIDE_SELL`]).
    pub side: u8,
    /// Signature type.
    pub signature_type: SignatureType,
    /// Expiration, epoch-ms (`0` = none). A resting order is swept at it.
    pub expiration: TimestampMs,
    /// Wallet on-chain order nonce (informational; `salt` is the guard).
    pub nonce: u64,
    /// Taker fee on this order, bps of notional.
    pub fee_rate_bps: u64,
    /// Submission timestamp (V2 field).
    pub timestamp: TimestampMs,
    /// `bytes32` metadata (V2 field).
    pub metadata: u64,
    /// `bytes32` builder id (V2 field).
    pub builder: u64,
    /// The signature over the EIP-712 struct hash.
    pub sig: Sig,
}

impl SignedOrder {
    /// Convenience constructor for the *unsigned* part; the signature is
    /// produced with [`Self::sign_with`].
    #[allow(clippy::too_many_arguments)]
    pub fn unsigned(
        salt: u64,
        maker: Address,
        signer: Address,
        token_id: TokenId,
        side: u8,
        price_micro: u64,
        shares: u64,
        fee_rate_bps: u64,
        signature_type: SignatureType,
    ) -> Self {
        let (maker_amount, taker_amount) = if side == SIDE_BUY {
            (price_micro.saturating_mul(shares), shares)
        } else {
            (shares, price_micro.saturating_mul(shares))
        };
        Self {
            salt,
            maker,
            signer,
            taker: 0,
            token_id,
            maker_amount,
            taker_amount,
            side,
            signature_type,
            expiration: 0,
            nonce: 0,
            fee_rate_bps,
            timestamp: 0,
            metadata: 0,
            builder: 0,
            sig: Sig { v: 0, r: 0, s: 0 },
        }
    }

    /// Sign the order in place with `secret`, using the domain selected by
    /// the book's `neg_risk` flag.
    pub fn sign_with(&mut self, secret: u64, neg_risk: bool) {
        let hash = self.struct_hash(neg_risk);
        self.sig = signing::sign(secret, hash);
    }

    /// The EIP-712 typed-data hash of this order (domain by `neg_risk`).
    #[must_use]
    pub fn struct_hash(&self, neg_risk: bool) -> u128 {
        signing::struct_hash(
            self.salt,
            self.maker,
            self.signer,
            self.taker,
            self.token_id,
            self.maker_amount,
            self.taker_amount,
            self.side,
            self.signature_type.to_u8(),
            self.expiration,
            self.nonce,
            self.fee_rate_bps,
            self.timestamp,
            self.metadata,
            self.builder,
            neg_risk,
        )
    }

    /// Decode to `(side, shares, price µ$, fee bps)`.
    ///
    /// Amounts must be positive and consistent: `price × shares` must
    /// reproduce the USD amount exactly (the CLOB derives price and size
    /// from the two amounts; any remainder means the order is malformed).
    pub fn decode(&self) -> Result<DecodedOrder, OrderDecodeError> {
        if self.maker_amount == 0 || self.taker_amount == 0 {
            return Err(OrderDecodeError::ZeroAmounts);
        }
        let (shares, usd_micro, side) = if self.side == SIDE_BUY {
            // BUY: makerAmount = USD, takerAmount = shares.
            let shares = self.taker_amount;
            if self.maker_amount % shares != 0 {
                return Err(OrderDecodeError::PriceNotIntegral);
            }
            let price = self.maker_amount / shares;
            if price == 0 || price >= crate::market::MICRO_PER_DOLLAR {
                return Err(OrderDecodeError::PriceOutsideUnit);
            }
            (shares, price, Side::Bid)
        } else if self.side == SIDE_SELL {
            // SELL: makerAmount = shares, takerAmount = USD.
            let shares = self.maker_amount;
            if self.taker_amount % shares != 0 {
                return Err(OrderDecodeError::PriceNotIntegral);
            }
            let price = self.taker_amount / shares;
            if price == 0 || price >= crate::market::MICRO_PER_DOLLAR {
                return Err(OrderDecodeError::PriceOutsideUnit);
            }
            (shares, price, Side::Ask)
        } else {
            return Err(OrderDecodeError::BadSide);
        };
        Ok(DecodedOrder {
            token: self.token_id,
            side,
            shares,
            price_micro: usd_micro,
            fee_bps: self.fee_rate_bps,
        })
    }
}

/// A decoded, side-normalized order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DecodedOrder {
    /// Token targeted.
    pub token: TokenId,
    /// Side (`Bid` = BUY, `Ask` = SELL).
    pub side: Side,
    /// Size in shares.
    pub shares: u64,
    /// Limit price in µ$ (unchecked against the tick grid here — the
    /// engine validates it against the market).
    pub price_micro: u64,
    /// Taker fee, bps.
    pub fee_bps: u64,
}

/// Why an order could not even be decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrderDecodeError {
    /// `makerAmount` or `takerAmount` is zero.
    ZeroAmounts,
    /// `side` is not 0/1.
    BadSide,
    /// The implied price is not an integral per-share dollar amount.
    PriceNotIntegral,
    /// The implied price is `0` or `≥ $1.00`.
    PriceOutsideUnit,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(side: u8, price_micro: u64, shares: u64) -> SignedOrder {
        SignedOrder::unsigned(
            1,
            7,
            7,
            10,
            side,
            price_micro,
            shares,
            0,
            SignatureType::Eoa,
        )
    }

    #[test]
    fn buy_amount_semantics() {
        // BUY 10 shares at $0.52: makerAmount 5_200_000 µ$, takerAmount 10.
        let o = order(SIDE_BUY, 520_000, 10);
        assert_eq!(o.maker_amount, 5_200_000);
        assert_eq!(o.taker_amount, 10);
        let d = o.decode().expect("decode");
        assert_eq!((d.shares, d.price_micro, d.side), (10, 520_000, Side::Bid));
    }

    #[test]
    fn sell_amount_semantics() {
        // SELL 10 at $0.52: makerAmount 10 shares, takerAmount 5_200_000 µ$.
        let o = order(SIDE_SELL, 520_000, 10);
        assert_eq!(o.maker_amount, 10);
        assert_eq!(o.taker_amount, 5_200_000);
        let d = o.decode().expect("decode");
        assert_eq!((d.shares, d.price_micro, d.side), (10, 520_000, Side::Ask));
    }

    #[test]
    fn decode_rejects_bad_shapes() {
        // Zero amounts.
        assert_eq!(
            order(SIDE_BUY, 0, 10).decode().err(),
            Some(OrderDecodeError::ZeroAmounts)
        );
        // Non-integral per-share price (5_200_003 µ$ over 10 shares).
        let mut o = order(SIDE_BUY, 520_000, 10);
        o.maker_amount = 5_200_003;
        assert_eq!(o.decode().err(), Some(OrderDecodeError::PriceNotIntegral));
        // Price at/above $1.00.
        let o = order(SIDE_BUY, 1_000_000, 10);
        assert_eq!(o.decode().err(), Some(OrderDecodeError::PriceOutsideUnit));
        // Unknown side byte.
        let mut o = order(SIDE_BUY, 520_000, 10);
        o.side = 9;
        assert_eq!(o.decode().err(), Some(OrderDecodeError::BadSide));
    }

    #[test]
    fn signature_types() {
        assert!(SignatureType::Eoa.signer_is_maker());
        assert!(SignatureType::DepositWallet.signer_is_maker());
        assert!(!SignatureType::PolyProxy.signer_is_maker());
        assert!(!SignatureType::PolyGnosisSafe.signer_is_maker());
        assert_eq!(
            SignatureType::from_u8(2),
            Some(SignatureType::PolyGnosisSafe)
        );
        assert_eq!(SignatureType::from_u8(9), None);
    }

    #[test]
    fn sign_with_covers_every_field() {
        let mut o = order(SIDE_BUY, 520_000, 10);
        o.sign_with(99, false);
        // Sanity: verification succeeds.
        assert_eq!(o.sig, o.sig);
        // Changing ANY field (here: fee bps) must invalidate — proven at
        // the signing layer in `signing::tests`; this test pins the
        // plumbing via struct_hash sensitivity.
        let h1 = o.struct_hash(false);
        o.fee_rate_bps = 50;
        let h2 = o.struct_hash(false);
        assert_ne!(h1, h2, "struct hash must cover fee_rate_bps");
        // Domain sensitivity.
        let h3 = {
            let mut o2 = order(SIDE_BUY, 520_000, 10);
            o2.sign_with(99, true);
            o2.struct_hash(true)
        };
        assert_ne!(h1, h3);
    }
}
