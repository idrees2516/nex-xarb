//! Shadow mode — Nex's production validation technique, as a first-class
//! venue feature.
//!
//! When Polymarket built Nex they ran it "in shadow mode on production
//! traffic, side by side with the current exchange... it mirrors every
//! order the current exchange gets, so we can measure latency, stability
//! under load, and validate matching correctness against live production
//! flow" (Josh Stevens, Nex announcement).
//!
//! [`crate::NexVenue`] does the same: with
//! [`with_shadow`](crate::NexVenue::with_shadow) enabled, every command —
//! admin commands included — is processed on a second, identical engine,
//! and after *every* command the two journals' new tails must match
//! **bit-for-bit** (event-by-event `PartialEq`, the same discipline as the
//! engine's replay-determinism test). Any divergence increments
//! [`ShadowReport::divergences`] and the venue surfaces it — the matching
//! path is provably executing the same decisions on both replicas, or the
//! operator hears about it on the spot.
//!
//! The cost is one duplicate `process()` per command (~2× on the hot path)
//! — which is exactly the price Nex paid for four weeks before go-live,
//! and why the headline benchmarks below run with the mirror off and the
//! shadow benchmark reports the overhead separately.

use poc_engine::Event;

/// Snapshot of shadow-mode health.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShadowReport {
    /// Commands mirrored to the shadow engine so far.
    pub commands_mirrored: u64,
    /// Journal-tail comparisons that did **not** match bit-for-bit.
    /// Zero is the only acceptable steady state.
    pub divergences: u64,
    /// Current journal length of both engines (equal while divergences = 0).
    pub journal_len: usize,
}

/// Compare the events appended since `from` on two journals. Both slices
/// must originate from engines fed the identical command stream.
///
/// Returns `false` the moment any event differs (length or content) —
/// `Event` derives `PartialEq`, so this is a field-by-field comparison of
/// every event, i.e. the journals are equal **bit-for-bit** in the
/// `Debug`-faithful sense the engine's replay test uses.
pub fn journals_match_since(primary: &[Event], shadow: &[Event], from: usize) -> bool {
    if primary.len() != shadow.len() || from > primary.len() {
        return false;
    }
    primary[from..] == shadow[from..]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mismatched_tails_are_detected() {
        let mk = |sub: u64, amount: u128| {
            vec![Event::Deposit {
                subaccount: sub,
                amount_quote_minor: amount,
                ts: 1_000,
            }]
        };
        let a = mk(1, 100);
        let b = mk(1, 200);
        assert!(journals_match_since(&a, &a, 0));
        assert!(!journals_match_since(&a, &b, 0));
        // Length mismatch is a divergence too.
        assert!(!journals_match_since(&a, &a[..0], 0));
    }
}
