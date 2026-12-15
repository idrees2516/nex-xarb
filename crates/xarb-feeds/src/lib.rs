//! xarb-feeds — live market-data and execution clients of the XARB trading
//! layer.
//!
//!   • [`binance`] — the single-symbol HFT feed (zero-DOM scanner, SPSC
//!     ring, pinned thread) — the v0.4 hot-path reference
//!   • [`multi`] — the multi-symbol combined Binance WebSocket feed driving
//!     the v0.5 universe engine in live mode (per-symbol realized vol,
//!     REST degradation fallback, live re-subscribe)
//!   • [`clob_ws`] — Polymarket CLOB WebSocket on both tokens of a market
//!   • [`clob_rest`] — the Polymarket CLOB REST client (L1/L2 auth, FOK
//!     order placement, tick/fee discovery)
//!   • [`eip712`] — EIP-712 order signing, byte-compatible with the
//!     official Polymarket client
//!   • [`gamma`] — rolling up/down window discovery over the gamma API
//!   • [`fapi`] — Binance USDT-M futures hedge leg (HMAC-SHA256 orders)

pub mod binance;
pub mod clob_rest;
pub mod clob_ws;
pub mod eip712;
pub mod fapi;
pub mod gamma;
pub mod multi;

pub use binance::{parse_frame, Ev, FeedOut};
pub use clob_rest::ClobClient;
pub use clob_ws::{PmOut, PmSnapshot, SideSnap};
pub use eip712::Creds;
pub use multi::{BinanceMulti, MultiQuote};
