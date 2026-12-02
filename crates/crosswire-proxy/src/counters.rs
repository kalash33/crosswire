//! Event counters the proxy keeps for status output and tests.

use std::sync::atomic::AtomicU64;

/// Monotonic counters, updated with relaxed ordering.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct Counters {
    /// Connections accepted (after the caps admitted them).
    pub accepted: AtomicU64,
    /// Connections closed at accept because `max_connections` was reached.
    pub refused_max_connections: AtomicU64,
    /// Connections closed at accept because their client IP was at
    /// `max_per_client_ip` (non-loopback peers only).
    pub refused_per_ip: AtomicU64,
    /// Connections closed at accept because `max_pending_connect` was
    /// reached.
    pub refused_pending_connect: AtomicU64,
    /// Requests refused with 407 for missing or wrong proxy credentials.
    pub auth_failures: AtomicU64,
    /// TLS handshakes the client aborted (an untrusted CA, usually).
    pub handshake_rejections: AtomicU64,
    /// Opaque tunnels opened.
    pub tunnels: AtomicU64,
    /// Exchanges relayed.
    pub exchanges: AtomicU64,
    /// Exchanges or markers not recorded because the sink was full: refused
    /// by the sink, or dropped because the recorder queue (1,024 records)
    /// was full.
    pub sink_full: AtomicU64,
    /// Bodies the relay buffered (reserving their budget) because a
    /// match-and-replace body rule may apply to them. Zero while no body
    /// rule applies: the fast path reserves nothing.
    pub rules_buffer_reservations: AtomicU64,
}
