//! Counters of the bytes that are really relayed.

use std::sync::Arc;

use realm_io::AtomicU64;

/// Payload bytes of one protocol on one listener. A clone shares the counters.
#[derive(Debug, Default, Clone)]
pub struct Flow {
    /// From the client to the remote peer.
    pub up: Arc<AtomicU64>,
    /// From the remote peer to the client.
    pub down: Arc<AtomicU64>,
}

/// What one listener has relayed. A clone shares the counters.
///
/// A byte counts once it is written to the socket of the other side: no packet
/// headers, no PROXY header, no health probes, nothing that was dropped.
#[derive(Debug, Default, Clone)]
pub struct Traffic {
    pub tcp: Flow,
    pub udp: Flow,
}
