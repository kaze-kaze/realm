use std::net::IpAddr;
use std::sync::Arc;
use std::fmt::{Display, Formatter};

use crate::{Token, Balance};
use crate::ip_hash::IpHash;
use crate::round_robin::RoundRobin;

/// Balance strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    Off,
    IpHash,
    RoundRobin,
}

impl From<&str> for Strategy {
    fn from(s: &str) -> Self {
        use Strategy::*;
        match s {
            "off" => Off,
            "iphash" => IpHash,
            "roundrobin" => RoundRobin,
            _ => panic!("unknown strategy: {}", s),
        }
    }
}

impl Display for Strategy {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Strategy::Off => write!(f, "off"),
            Strategy::IpHash => write!(f, "iphash"),
            Strategy::RoundRobin => write!(f, "roundrobin"),
        }
    }
}

/// Balance context to select next peer.
#[derive(Debug)]
pub struct BalanceCtx<'a> {
    pub src_ip: &'a IpAddr,
}

/// Combinated load balancer.
#[derive(Debug, Clone, Default)]
pub enum Balancer {
    #[default]
    Off,
    IpHash(Arc<IpHash>),
    RoundRobin(Arc<RoundRobin>),
}

impl Balancer {
    /// Constructor.
    pub fn new(strategy: Strategy, weights: &[u8]) -> Self {
        match strategy {
            Strategy::Off => Self::Off,
            Strategy::IpHash => Self::IpHash(Arc::new(IpHash::new(weights))),
            Strategy::RoundRobin => Self::RoundRobin(Arc::new(RoundRobin::new(weights))),
        }
    }

    /// Get current balance strategy.
    pub fn strategy(&self) -> Strategy {
        match self {
            Balancer::Off => Strategy::Off,
            Balancer::IpHash(_) => Strategy::IpHash,
            Balancer::RoundRobin(_) => Strategy::RoundRobin,
        }
    }

    /// Get total peers.
    pub fn total(&self) -> u8 {
        match self {
            Balancer::Off => 0,
            Balancer::IpHash(iphash) => iphash.total(),
            Balancer::RoundRobin(rr) => rr.total(),
        }
    }

    /// Peer `i` has a weight above zero. One that no weight was given for counts as well.
    pub fn has_weight(&self, i: usize) -> bool {
        match self {
            Balancer::Off => true,
            Balancer::IpHash(iphash) => iphash.has_weight(i),
            Balancer::RoundRobin(rr) => rr.has_weight(i),
        }
    }

    /// Select next peer.
    pub fn next(&self, ctx: BalanceCtx) -> Option<Token> {
        match self {
            Balancer::Off => Some(Token(0)),
            Balancer::IpHash(iphash) => iphash.next(ctx.src_ip),
            Balancer::RoundRobin(rr) => rr.next(&()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn has_weight() {
        for strategy in [Strategy::IpHash, Strategy::RoundRobin] {
            let balancer = Balancer::new(strategy, &[5, 0, 1]);
            assert_eq!([0, 1, 2, 3].map(|i| balancer.has_weight(i)), [true, false, true, true]);
        }
        assert!(Balancer::new(Strategy::Off, &[]).has_weight(0));
    }
}
