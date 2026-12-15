//! Nanosecond latency statistics — the "internal exchange timings" the
//! venue records for every Nex command, mirroring how Polymarket measured
//! Nex (per-command p50/p95/p99 inside the exchange, not end-to-end).
//!
//! The sequencer stamps every command with two `Instant::now()` reads
//! (~40–50 ns of measurement overhead on Linux vDSO, included in every
//! number we publish — the same discipline as Nex's internal timings).

use std::time::Duration;

/// A growable ns-latency sample set with percentile extraction.
#[derive(Debug, Clone, Default)]
pub struct Histogram {
    samples: Vec<u64>,
    sum: u128,
    max: u64,
}

impl Histogram {
    /// An empty histogram with capacity for `cap` samples.
    #[must_use]
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            samples: Vec::with_capacity(cap),
            sum: 0,
            max: 0,
        }
    }

    /// Record one sample (ns).
    #[inline]
    pub fn record(&mut self, ns: u64) {
        self.samples.push(ns);
        self.sum += u128::from(ns);
        if ns > self.max {
            self.max = ns;
        }
    }

    /// Record a measured duration.
    #[inline]
    pub fn record_duration(&mut self, d: Duration) {
        self.record(d.as_nanos() as u64);
    }

    /// Number of samples.
    #[must_use]
    pub fn count(&self) -> usize {
        self.samples.len()
    }

    /// Arithmetic mean, ns (0 when empty).
    #[must_use]
    pub fn mean(&self) -> u64 {
        if self.samples.is_empty() {
            return 0;
        }
        (self.sum / self.samples.len() as u128) as u64
    }

    /// Maximum observed, ns.
    #[must_use]
    pub fn max(&self) -> u64 {
        self.max
    }

    /// Sum of all samples, ns (for implied-throughput math).
    #[must_use]
    pub fn sum_ns(&self) -> u128 {
        self.sum
    }

    /// The `q`-quantile (0.0–1.0), ns (0 when empty). Nearest-rank.
    #[must_use]
    pub fn percentile(&self, q: f64) -> u64 {
        if self.samples.is_empty() {
            return 0;
        }
        let mut sorted = self.samples.clone();
        sorted.sort_unstable();
        let idx = ((q * sorted.len() as f64).ceil() as usize).clamp(1, sorted.len());
        sorted[idx - 1]
    }

    /// p50, ns.
    #[must_use]
    pub fn p50(&self) -> u64 {
        self.percentile(0.50)
    }

    /// p95, ns.
    #[must_use]
    pub fn p95(&self) -> u64 {
        self.percentile(0.95)
    }

    /// p99, ns.
    #[must_use]
    pub fn p99(&self) -> u64 {
        self.percentile(0.99)
    }

    /// Take every sample out, leaving the histogram empty but reusable.
    pub fn drain(&mut self) -> Vec<u64> {
        self.sum = 0;
        self.max = 0;
        std::mem::take(&mut self.samples)
    }
}

/// Per-operation-kind latency sets for the Nex command surface, plus the
/// command/event counters the throughput report needs.
#[derive(Debug, Clone)]
pub struct NexStats {
    /// `PlaceOrder` internal timings.
    pub place: Histogram,
    /// `CancelOrder` internal timings.
    pub cancel: Histogram,
    /// `CancelOrders` (batch) internal timings.
    pub cancel_orders: Histogram,
    /// `CancelMarketOrders` internal timings.
    pub cancel_market: Histogram,
    /// `CancelAll` (atomic) internal timings.
    pub cancel_all: Histogram,
    /// Total Nex commands executed.
    pub commands: u64,
    /// Total engine events produced.
    pub events: u64,
    /// Total fan-out messages published.
    pub fanout: u64,
}

impl Default for NexStats {
    fn default() -> Self {
        Self::new(0)
    }
}

impl NexStats {
    /// Pre-allocated stats for an expected command count.
    #[must_use]
    pub fn new(expected: usize) -> Self {
        Self {
            place: Histogram::with_capacity(expected),
            cancel: Histogram::with_capacity(expected / 4 + 16),
            cancel_orders: Histogram::with_capacity(expected / 16 + 16),
            cancel_market: Histogram::with_capacity(expected / 32 + 16),
            cancel_all: Histogram::with_capacity(expected / 32 + 16),
            commands: 0,
            events: 0,
            fanout: 0,
        }
    }

    /// Reset all samples and counters (keeps allocations).
    pub fn reset(&mut self) {
        self.place.drain();
        self.cancel.drain();
        self.cancel_orders.drain();
        self.cancel_market.drain();
        self.cancel_all.drain();
        self.commands = 0;
        self.events = 0;
        self.fanout = 0;
    }

    /// Total wall-time-equivalent throughput if the recorded samples ran
    /// back to back (commands/s).
    #[must_use]
    pub fn implied_throughput(&self) -> f64 {
        let total_ns: u128 = self.place.sum
            + self.cancel.sum
            + self.cancel_orders.sum
            + self.cancel_market.sum
            + self.cancel_all.sum;
        if total_ns == 0 || self.commands == 0 {
            return 0.0;
        }
        self.commands as f64 * 1_000_000_000.0 / total_ns as f64
    }
}
