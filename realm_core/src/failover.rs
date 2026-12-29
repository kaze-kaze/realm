//! Active-standby failover.
//!
//! `remote` is the primary peer and `extra_remotes` are backups in priority order.
//! Together with `balance`, new sessions are spread over the peers that are alive
//! instead (see `Failover::balanced_peer`).
//!
//! The control plane is one probe task per endpoint and protocol. It publishes a
//! packed [`Snapshot`] into a single atomic. The data plane only loads that atomic
//! when a tcp connection is dialed or a udp batch is dispatched, so relaying itself
//! (splice, batched udp) is untouched.
//!
//! Decisions are made on probe results only, never on user traffic:
//! - a peer goes down after `fall` failures in the last `window` probes;
//! - a down peer comes back after `rise` consecutive successes, with a clean record;
//! - traffic only moves to a peer whose latest probe succeeded;
//! - failing back to a higher priority peer waits `hold` after the last switch,
//!   unless the current peer is down;
//! - when no peer is usable, the current choice is kept.
//!
//! Another program can ask new sessions to avoid a peer that is alive, by naming it in
//! `avoid_file`. Such a peer is used while no other one is alive, and keeps the
//! sessions it has. Leaving it waits for `hold` as well.

use std::fmt::{Display, Formatter};
use std::future::Future;
use std::io::{Error, ErrorKind};
use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
// no 64-bit atomics: 32-bit mips targets lack them
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::future::join_all;
use futures::stream::{FuturesUnordered, StreamExt};
use tokio::net::UdpSocket;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep_until, timeout_at};

use crate::endpoint::{ConnectOpts, RemoteAddr};

/// Max peers, `remote` included. Bounded by the packed snapshot.
pub const MAX_PEERS: usize = 8;

/// A probe round makes at most this many attempts (tcp connections, udp datagrams),
/// spread evenly over `timeout` and only while nothing has answered.
const TRIES: u32 = 3;

/// An avoid list is dropped when its number has not changed for this long.
const AVOID_TTL: Duration = Duration::from_secs(60);

/// Failover options.
#[derive(Debug, Clone)]
pub struct FailoverOpts {
    /// Health check targets, one per peer, in the order of `[remote, extra_remotes..]`.
    /// Empty means probing the data address of each peer.
    pub probe: Vec<SocketAddr>,
    /// Tcp: bytes to send after connecting. Empty sends nothing.
    pub tcp_send: Vec<u8>,
    /// Tcp: expected prefix of the reply. Empty accepts a completed handshake.
    pub tcp_expect: Vec<u8>,
    /// Udp: payload prefix. A per-round nonce is appended and the peer must echo the datagram.
    pub udp_send: Vec<u8>,
    /// Udp: what to send and which answer counts.
    pub udp_probe: UdpProbe,
    pub interval: Duration,
    pub timeout: Duration,
    /// A peer goes down after `fall` failures in the last `window` probes.
    pub fall: u8,
    pub window: u8,
    /// A down peer comes back after `rise` consecutive successes.
    pub rise: u8,
    /// Minimum time before failing back to a higher priority peer.
    pub hold: Duration,
    /// List of the peers that new sessions should avoid, written by another program and
    /// read in every probe round: `v1 <number>`, then one `ip:port` per line.
    pub avoid_file: Option<PathBuf>,
}

impl Default for FailoverOpts {
    fn default() -> Self {
        Self {
            probe: Vec::new(),
            tcp_send: Vec::new(),
            tcp_expect: Vec::new(),
            udp_send: Vec::new(),
            udp_probe: UdpProbe::Echo,
            interval: Duration::from_secs(3),
            timeout: Duration::from_millis(1500),
            fall: 3,
            window: 5,
            rise: 5,
            hold: Duration::from_secs(30),
            avoid_file: None,
        }
    }
}

impl Display for FailoverOpts {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "interval={:?}, timeout={:?}, fall={}/{}, rise={}, hold={:?}",
            self.interval, self.timeout, self.fall, self.window, self.rise, self.hold
        )?;
        if self.udp_probe == UdpProbe::Quic {
            write!(f, ", udp-probe=quic")?;
        }
        if let Some(path) = &self.avoid_file {
            write!(f, ", avoid-file={}", path.display())?;
        }
        Ok(())
    }
}

/// What the udp probe sends and which answer counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum UdpProbe {
    /// `udp_send` plus a nonce; the target must echo the datagram.
    #[default]
    Echo,
    /// A QUIC packet of a version no server speaks. Every QUIC server answers it with
    /// a Version Negotiation packet, so a QUIC service is probed on its own port and
    /// needs no echo responder next to it.
    Quic,
}

/// Protocol a failover state serves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
    Tcp,
    Udp,
}

impl Display for Proto {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Proto::Tcp => write!(f, "tcp"),
            Proto::Udp => write!(f, "udp"),
        }
    }
}

/// Packed health view: bits 0..8 up, bits 8..16 ready (up and latest probe ok), bits 16..24 active peer,
/// bits 24..32 avoided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Snapshot(u32);

impl Snapshot {
    fn pack(active: usize, up: u8, ready: u8) -> Self {
        Self((active as u32) << 16 | (ready as u32) << 8 | up as u32)
    }

    const fn with_avoided(self, avoid: u8) -> Self {
        Self(self.0 & 0x00ff_ffff | (avoid as u32) << 24)
    }

    /// Peer that new sessions use.
    #[inline]
    pub const fn active(self) -> usize {
        (self.0 >> 16) as u8 as usize
    }

    /// Peer is considered alive.
    #[inline]
    pub const fn is_up(self, i: usize) -> bool {
        self.0 >> i & 1 == 1
    }

    /// Peer is alive and its latest probe succeeded.
    #[inline]
    pub const fn is_ready(self, i: usize) -> bool {
        self.0 >> (8 + i) & 1 == 1
    }

    /// Peer is on the avoid list, alive or not.
    #[inline]
    pub const fn is_avoided(self, i: usize) -> bool {
        self.0 >> (24 + i) & 1 == 1
    }

    /// Peer takes new sessions: it is alive and not avoided, or every peer that is
    /// alive is avoided.
    #[inline]
    pub const fn is_open(self, i: usize) -> bool {
        self.open() >> i & 1 == 1
    }

    const fn open(self) -> u8 {
        let up = self.0 as u8;
        match up & !((self.0 >> 24) as u8) {
            0 => up,
            clean => clean,
        }
    }

    /// At least one peer is alive.
    #[inline]
    pub const fn any_up(self) -> bool {
        self.0 & 0xff != 0
    }
}

/// Runtime failover state of one endpoint and protocol.
pub struct Failover {
    peers: Box<[SocketAddr]>,
    state: Arc<AtomicU32>,
    /// `balance` is on: peers share new sessions, none of them stands by.
    #[cfg(feature = "balance")]
    balanced: bool,
    /// Peers with a weight above zero, as a bitmap: all of them without `balance`.
    #[cfg(feature = "balance")]
    weighted: u8,
}

impl Failover {
    /// Create the state and spawn its probe task. Must run inside a tokio runtime.
    pub fn start(
        proto: Proto,
        label: String,
        peers: Vec<SocketAddr>,
        opts: &FailoverOpts,
        conn_opts: &ConnectOpts,
    ) -> Self {
        assert!(
            (1..=MAX_PEERS).contains(&peers.len()),
            "[failover]{}: expect 1..={} peers, got {}",
            label,
            MAX_PEERS,
            peers.len()
        );
        let targets = if opts.probe.is_empty() {
            peers.clone()
        } else {
            opts.probe.clone()
        };
        assert_eq!(
            targets.len(),
            peers.len(),
            "[failover]{}: probe targets must match peers one to one",
            label
        );

        #[cfg(feature = "balance")]
        let balanced = conn_opts.balancer.strategy() != realm_lb::Strategy::Off;
        #[cfg(not(feature = "balance"))]
        let balanced = false;

        let mut fsm = Fsm::new(peers.len(), opts);
        let peers: Box<[SocketAddr]> = peers.into();
        // read before the first session: a restart must not send it to an avoided peer
        let avoid = opts.avoid_file.clone().map(|path| {
            let mut list = AvoidList::new(path, peers.clone());
            let before = fsm.snapshot();
            fsm.set_avoid(list.poll(Instant::now()));
            fsm.start_clean();
            log_changes(proto, &label, &peers, before, fsm.snapshot());
            list
        });
        let state = Arc::new(AtomicU32::new(fsm.snapshot().0));

        tokio::spawn(monitor(
            Monitor {
                proto,
                label,
                peers: peers.clone(),
                targets,
                opts: opts.clone(),
                conn_opts: probe_conn_opts(conn_opts),
                state: state.clone(),
                balanced,
                avoid,
            },
            fsm,
        ));

        Self {
            peers,
            state,
            #[cfg(feature = "balance")]
            balanced,
            #[cfg(feature = "balance")]
            weighted: weighted(&conn_opts.balancer),
        }
    }

    #[inline]
    pub fn snapshot(&self) -> Snapshot {
        Snapshot(self.state.load(Relaxed))
    }

    #[inline]
    pub fn peer(&self, i: usize) -> SocketAddr {
        self.peers[i]
    }

    /// Peer to dial after the peers in `tried` failed, if any is ready: by priority,
    /// or with `balance` on (`ring`) the next one around after the last that was tried,
    /// those of weight 0 last. Avoided peers come after all others.
    pub fn retry_peer(&self, snap: Snapshot, tried: &[usize], ring: bool) -> Option<usize> {
        #[cfg(feature = "balance")]
        let weighted = self.weighted;
        #[cfg(not(feature = "balance"))]
        let weighted = u8::MAX;

        let n = self.peers.len();
        let first = match tried.last() {
            Some(&last) if ring => last + 1,
            _ => 0,
        };
        (0..n)
            .map(|k| (first + k) % n)
            .filter(|i| snap.is_ready(*i) && !tried.contains(i))
            // the first one of the smallest key
            .min_by_key(|&i| (snap.is_avoided(i), weighted >> i & 1 == 0))
    }

    /// Peers that new sessions of a dead or avoided peer are shared by, as a bitmap.
    /// A peer of weight 0 is only used while no peer with a weight is open.
    #[cfg(feature = "balance")]
    fn candidates(&self, snap: Snapshot) -> u8 {
        let (open, ready) = (snap.open(), (snap.0 >> 8) as u8);
        [self.weighted & open & ready, self.weighted & open, open & ready]
            .into_iter()
            .find(|&x| x != 0)
            .unwrap_or(open)
    }

    /// Peer an existing udp association should use: stay unless its peer is down
    /// and the active peer is alive. When every peer is down there is nothing
    /// better to move to, so the association stays where it is.
    #[inline]
    pub const fn repick(snap: Snapshot, cur: usize) -> usize {
        let active = snap.active();
        if snap.is_up(cur) || !snap.is_up(active) {
            cur
        } else {
            active
        }
    }

    /// With `balance` on: the peer for a new session from `src`.
    ///
    /// It is the balancer's choice while that peer is open, even right after one
    /// failed probe, so `iphash` stays sticky. When it is down or avoided, what it
    /// would get is shared by the others in their own proportions instead of all
    /// of it falling on its neighbour: round robin is asked again until it names one
    /// of the [`Failover::candidates`], ip hash names the one of them that comes next
    /// for `src`, the same one every time, which keeps a client on one peer.
    pub(crate) fn balanced_peer(&self, conn_opts: &ConnectOpts, src: &IpAddr, snap: Snapshot) -> Option<usize> {
        #[cfg(feature = "balance")]
        if self.balanced {
            /// Enough to get past dead peers of a round robin whose weights sum up
            /// to this; beyond it the neighbour takes over as before.
            const TRIES: u32 = 32;
            let n = self.peers.len();
            let ask = |ip: &IpAddr| {
                let ctx = realm_lb::BalanceCtx { src_ip: ip };
                conn_opts.balancer.next(ctx).map(|t| t.0 as usize % n)
            };
            let want = ask(src)?;
            if snap.is_open(want) || !snap.any_up() {
                return Some(want);
            }
            let among = self.candidates(snap);
            if let realm_lb::Balancer::IpHash(iphash) = &conn_opts.balancer {
                let next = iphash.next_among(src, |i| i < n && among >> i & 1 == 1);
                return Some(next.map_or(want, |t| t.0 as usize));
            }
            for _ in 0..TRIES {
                match ask(src) {
                    Some(i) if among >> i & 1 == 1 => return Some(i),
                    _ => {}
                }
            }
            return Some(pick_among(n, among, want));
        }
        let _ = (conn_opts, src, snap);
        None
    }

    /// Balanced counterpart of [`Failover::repick`]: an association stays on its
    /// peer until that peer is down, then moves to `next`, the peer a new session
    /// of its client would get now. With no peer alive it stays where it is.
    #[inline]
    pub const fn repick_balanced(snap: Snapshot, cur: usize, next: usize) -> usize {
        if snap.is_up(cur) || !snap.is_up(next) {
            cur
        } else {
            next
        }
    }

    /// `src` is a peer other than `cur`, i.e. a late reply after the association moved.
    #[inline]
    pub fn is_stale(&self, src: &SocketAddr, cur: usize) -> bool {
        self.peers.iter().enumerate().any(|(i, p)| i != cur && p == src)
    }
}

#[cfg(feature = "balance")]
fn weighted(balancer: &realm_lb::Balancer) -> u8 {
    (0..MAX_PEERS).fold(0, |x, i| x | (balancer.has_weight(i) as u8) << i)
}

/// The first peer of the bitmap `among` from `want` on, wrapping around.
#[cfg(feature = "balance")]
fn pick_among(n: usize, among: u8, want: usize) -> usize {
    let mut ring = (0..n).map(|k| (want + k) % n);
    ring.find(|i| among >> i & 1 == 1).unwrap_or(want % n)
}

/// Collect `[raddr, extra_raddrs..]` as socket addresses.
///
/// Failover peers must be `ip:port` literals: health is tracked per address,
/// and a dns failure must never look like a peer failure.
pub fn literal_peers(raddr: &RemoteAddr, extra_raddrs: &[RemoteAddr]) -> Vec<SocketAddr> {
    std::iter::once(raddr)
        .chain(extra_raddrs)
        .map(|r| match r {
            RemoteAddr::SocketAddr(addr) => *addr,
            RemoteAddr::DomainName(..) => panic!("[failover]peer {} must be an ip:port literal", r),
        })
        .collect()
}

/// The avoid list of one endpoint and protocol.
struct AvoidList {
    path: PathBuf,
    peers: Box<[SocketAddr]>,
    /// Number of the last list read.
    number: Option<u64>,
    mask: u8,
    /// When the list expires, `None` while there is no valid one.
    until: Option<Instant>,
}

impl AvoidList {
    fn new(path: PathBuf, peers: Box<[SocketAddr]>) -> Self {
        Self {
            path,
            peers,
            number: None,
            mask: 0,
            until: None,
        }
    }

    /// Read the file and return the peers to avoid, as a bitmap. A list lasts for
    /// [`AVOID_TTL`] after its number changed. A file that is missing or broken
    /// changes nothing until then.
    fn poll(&mut self, now: Instant) -> u8 {
        let text = std::fs::read_to_string(&self.path).ok();
        if let Some((number, mask)) = text.and_then(|x| parse_avoid(&x, &self.peers)) {
            if self.number != Some(number) {
                // the first list may be left over from before a restart
                let first = self.number.is_none();
                let age = if first { self.file_age() } else { Duration::ZERO };
                self.number = Some(number);
                self.mask = mask;
                self.until = Some(now + AVOID_TTL.saturating_sub(age));
            }
        }
        if self.until.is_some_and(|t| now >= t) {
            self.until = None;
            self.mask = 0;
        }
        self.mask
    }

    /// Zero if the file was written in the future.
    fn file_age(&self) -> Duration {
        let written = std::fs::metadata(&self.path).and_then(|x| x.modified());
        written.ok().and_then(|t| t.elapsed().ok()).unwrap_or_default()
    }
}

/// `v1 <number>`, then one `ip:port` per line: the number, and which of `peers` are
/// named as a bitmap. Other addresses are fine, one file can serve many endpoints.
fn parse_avoid(text: &str, peers: &[SocketAddr]) -> Option<(u64, u8)> {
    let mut lines = text.lines();
    let number = lines.next()?.strip_prefix("v1 ")?.parse().ok()?;
    let mut mask = 0;
    for line in lines {
        let addr: SocketAddr = line.parse().ok()?;
        if let Some(i) = peers.iter().position(|p| *p == addr) {
            mask |= 1 << i;
        }
    }
    Some((number, mask))
}

/// Result of one probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Probe {
    Ok,
    Fail,
    /// Local error (socket, bind), says nothing about the peer.
    Unknown,
}

#[derive(Debug, Clone, Copy)]
struct Health {
    /// Shift register, 1 = failed probe, newest at bit 0.
    fails: u8,
    /// Consecutive successes.
    streak: u8,
    up: bool,
    /// Latest probe succeeded.
    fresh: bool,
}

/// Pure decision logic, driven by probe rounds.
#[derive(Debug, Clone)]
pub(crate) struct Fsm {
    peers: Vec<Health>,
    /// Avoided peers, as a bitmap.
    avoid: u8,
    active: usize,
    switched_at: Option<Instant>,
    mask: u8,
    fall: u32,
    rise: u8,
    hold: Duration,
}

impl Fsm {
    pub(crate) fn new(n: usize, opts: &FailoverOpts) -> Self {
        let window = opts.window.clamp(1, 8);
        Self {
            peers: vec![
                Health {
                    fails: 0,
                    streak: 0,
                    up: true,
                    fresh: false,
                };
                n
            ],
            avoid: 0,
            active: 0,
            switched_at: None,
            mask: (u16::MAX >> (16 - window as u32)) as u8,
            fall: opts.fall.clamp(1, window) as u32,
            rise: opts.rise.max(1),
            hold: opts.hold,
        }
    }

    fn set_avoid(&mut self, mask: u8) {
        self.avoid = mask;
    }

    /// Begin with the first peer that is not avoided. This is not a switch.
    fn start_clean(&mut self) {
        self.active = (0..self.peers.len()).find(|&i| self.avoid >> i & 1 == 0).unwrap_or(0);
    }

    pub(crate) fn update(&mut self, results: &[Probe], now: Instant) {
        for (p, r) in self.peers.iter_mut().zip(results) {
            match r {
                Probe::Unknown => {}
                Probe::Ok => {
                    p.fails = (p.fails << 1) & self.mask;
                    p.streak = p.streak.saturating_add(1);
                    p.fresh = true;
                    if !p.up && p.streak >= self.rise {
                        p.up = true;
                        // `rise` may be shorter than `window`: do not let the
                        // failures that took it down count against it again
                        p.fails = 0;
                    }
                }
                Probe::Fail => {
                    p.fails = ((p.fails << 1) | 1) & self.mask;
                    p.streak = 0;
                    p.fresh = false;
                    if p.up && p.fails.count_ones() >= self.fall {
                        p.up = false;
                    }
                }
            }
        }
        self.select(now);
    }

    fn ready(&self, i: usize) -> bool {
        self.peers[i].up && self.peers[i].fresh
    }

    fn select(&mut self, now: Instant) {
        let (n, cur, snap) = (self.peers.len(), self.active, self.snapshot());
        let best = (0..n).find(|&i| self.ready(i) && snap.is_open(i));
        let next = if snap.is_up(cur) {
            // stay, unless there is a peer of higher priority or `cur` is avoided. A clean
            // peer that missed one probe leaves `best` empty: nobody goes to an avoided one
            let rested = self.switched_at.is_none_or(|t| now.duration_since(t) >= self.hold);
            best.filter(|&i| rested && (i < cur || !snap.is_open(cur)))
        } else {
            // an avoided peer is better than one that is down
            best.or_else(|| (0..n).find(|&i| self.ready(i)))
        };
        // nothing usable: keep the current choice
        if let Some(next) = next.filter(|&i| i != cur) {
            self.active = next;
            self.switched_at = Some(now);
        }
    }

    pub(crate) fn snapshot(&self) -> Snapshot {
        let (mut up, mut ready) = (0u8, 0u8);
        for i in 0..self.peers.len() {
            up |= (self.peers[i].up as u8) << i;
            ready |= (self.ready(i) as u8) << i;
        }
        Snapshot::pack(self.active, up, ready).with_avoided(self.avoid)
    }
}

struct Monitor {
    proto: Proto,
    label: String,
    peers: Box<[SocketAddr]>,
    targets: Vec<SocketAddr>,
    opts: FailoverOpts,
    conn_opts: ConnectOpts,
    state: Arc<AtomicU32>,
    balanced: bool,
    avoid: Option<AvoidList>,
}

/// Log the peers that went up or down, on or off the avoid list.
fn log_changes(proto: Proto, label: &str, peers: &[SocketAddr], before: Snapshot, after: Snapshot) {
    let log = |i: usize, state: &str| {
        log::warn!("[failover][{}]{} peer#{} {} is {}", proto, label, i, peers[i], state);
    };
    for i in 0..peers.len() {
        let (up, avoided) = (after.is_up(i), after.is_avoided(i));
        if before.is_up(i) != up {
            log(i, if up { "up" } else { "down" });
        }
        if before.is_avoided(i) != avoided {
            log(i, if avoided { "avoided" } else { "no longer avoided" });
        }
    }
}

async fn monitor(m: Monitor, mut fsm: Fsm) {
    let Monitor {
        proto,
        label,
        peers,
        targets,
        opts,
        conn_opts,
        state,
        balanced,
        mut avoid,
    } = m;

    let mut tick = interval(opts.interval);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        tick.tick().await;

        let results = join_all(targets.iter().map(|t| probe(proto, *t, &opts, &conn_opts))).await;
        log::debug!("[failover][{}]{} probe: {:?}", proto, label, results);

        let now = Instant::now();
        let before = fsm.snapshot();
        if let Some(list) = &mut avoid {
            let valid = list.until.is_some();
            fsm.set_avoid(list.poll(now));
            if valid && list.until.is_none() {
                log::warn!("[failover][{}]{} avoid list expired", proto, label);
            }
        }
        fsm.update(&results, now);
        let after = fsm.snapshot();

        if before != after {
            log_changes(proto, &label, &peers, before, after);
            // balanced peers have no active one to switch
            if !balanced && before.active() != after.active() {
                let (from, to) = (before.active(), after.active());
                log::warn!(
                    "[failover][{}]{} switch peer#{} {} => peer#{} {}",
                    proto,
                    label,
                    from,
                    peers[from],
                    to,
                    peers[to]
                );
            }
            state.store(after.0, Relaxed);
        }
    }
}

async fn probe(proto: Proto, target: SocketAddr, opts: &FailoverOpts, conn_opts: &ConnectOpts) -> Probe {
    match proto {
        Proto::Tcp => probe_tcp(target, opts, conn_opts).await,
        Proto::Udp => probe_udp(target, opts, conn_opts).await,
    }
}

/// Connect, optionally send a request, and require the expected reply prefix.
///
/// A lost syn is only retransmitted after a second. So while nothing has answered,
/// another connection is started at each third of `timeout`, at most [`TRIES`] per
/// round. The first answer decides, be it a reply, a refusal or a local error.
async fn probe_tcp(target: SocketAddr, opts: &FailoverOpts, conn_opts: &ConnectOpts) -> Probe {
    let start = Instant::now();
    let mut attempts = FuturesUnordered::new();
    for k in 1..=TRIES {
        attempts.push(tcp_attempt(target, opts, conn_opts));
        let until = start + opts.timeout * k / TRIES;
        if let Ok(Some(res)) = timeout_at(until, attempts.next()).await {
            return res;
        }
    }
    log::debug!("[failover][tcp]probe {}: timeout", target);
    Probe::Fail
}

fn probe_conn_opts(conn_opts: &ConnectOpts) -> ConnectOpts {
    // Sharing a fixed `through` port would take replies away from UDP associations.
    let mut opts = conn_opts.clone();
    if let Some(addr) = opts.bind_address.as_mut() {
        addr.set_port(0);
    }
    opts.tcp_user_timeout = 0;
    opts
}

/// One probe connection, without a deadline of its own.
async fn tcp_attempt(target: SocketAddr, opts: &FailoverOpts, conn_opts: &ConnectOpts) -> Probe {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let socket = match crate::tcp::socket::prepare(&target, conn_opts, None) {
        Ok(x) => x,
        Err(e) => {
            log::debug!("[failover][tcp]probe {}: local error: {}", target, e);
            return Probe::Unknown;
        }
    };

    let run = async {
        let mut stream = socket.connect(target).await?;
        if !opts.tcp_send.is_empty() {
            stream.write_all(&opts.tcp_send).await?;
        }
        let want = &opts.tcp_expect[..];
        let mut buf = vec![0u8; want.len()];
        let mut n = 0;
        while n < want.len() {
            let end = n + stream.read(&mut buf[n..]).await?;
            if end == n || buf[n..end] != want[n..end] {
                return Ok(false);
            }
            n = end;
        }
        Ok::<_, Error>(true)
    };

    match run.await {
        Ok(true) => Probe::Ok,
        Ok(false) => {
            log::debug!("[failover][tcp]probe {}: unexpected reply", target);
            Probe::Fail
        }
        Err(e) if is_local(&e) => {
            log::debug!("[failover][tcp]probe {}: local error: {}", target, e);
            Probe::Unknown
        }
        Err(e) => {
            log::debug!("[failover][tcp]probe {}: {}", target, e);
            Probe::Fail
        }
    }
}

/// This host ran out of local ports towards the target. That says nothing about the
/// peer, and new connections still spill over to the next peer one by one.
fn is_local(e: &Error) -> bool {
    matches!(e.kind(), ErrorKind::AddrNotAvailable | ErrorKind::AddrInUse)
}

/// Version field of the QUIC probe: `0x?a?a?a?a` is reserved for forcing version
/// negotiation (RFC 9000, 15), no server ever speaks it.
const QUIC_PROBE_VERSION: [u8; 4] = [0x1a, 0x2a, 0x3a, 0x4a];
/// Servers ignore smaller datagrams of an unknown version (RFC 9000, 14.1).
const QUIC_PROBE_SIZE: usize = 1200;

/// A QUIC long header packet (RFC 8999, 5.1) of [`QUIC_PROBE_VERSION`] with the
/// nonce as its two connection ids.
fn quic_probe(nonce: &[u8; 16]) -> Vec<u8> {
    let mut pkt = Vec::with_capacity(QUIC_PROBE_SIZE);
    pkt.push(0xc0);
    pkt.extend_from_slice(&QUIC_PROBE_VERSION);
    pkt.push(8);
    pkt.extend_from_slice(&nonce[..8]);
    pkt.push(8);
    pkt.extend_from_slice(&nonce[8..]);
    pkt.resize(QUIC_PROBE_SIZE, 0);
    pkt
}

/// `reply` is the Version Negotiation packet (RFC 8999, 6) for this probe: a long
/// header of version 0 that returns both connection ids, swapped.
fn is_quic_version_negotiation(reply: &[u8], nonce: &[u8; 16]) -> bool {
    const HEADER: usize = 23;
    const VERSION: usize = 4;
    reply.len() >= HEADER + VERSION
        && (reply.len() - HEADER).is_multiple_of(VERSION)
        && reply[0] & 0x80 != 0
        && reply[1..5] == [0u8; 4]
        && reply[5] == 8
        && reply[6..14] == nonce[8..]
        && reply[14] == 8
        && reply[15..23] == nonce[..8]
}

/// Send a probe datagram and wait for its answer: `udp_send + nonce` that must come
/// back as is, or a QUIC packet that draws a Version Negotiation. Resend only while
/// unanswered, at most [`TRIES`] datagrams within `timeout`.
async fn probe_udp(target: SocketAddr, opts: &FailoverOpts, conn_opts: &ConnectOpts) -> Probe {
    let sock = match crate::udp::socket::associate(&target, conn_opts) {
        Ok(x) => x,
        Err(e) => {
            log::debug!("[failover][udp]probe {}: local error: {}", target, e);
            return Probe::Unknown;
        }
    };
    if let Err(e) = sock.connect(target).await {
        log::debug!("[failover][udp]probe {}: {}", target, e);
        return if is_local(&e) { Probe::Unknown } else { Probe::Fail };
    }

    let nonce = nonce();
    let quic = opts.udp_probe == UdpProbe::Quic;
    let msg = if quic {
        quic_probe(&nonce)
    } else {
        let mut msg = Vec::with_capacity(opts.udp_send.len() + 16);
        msg.extend_from_slice(&opts.udp_send);
        msg.extend_from_slice(&nonce);
        msg
    };
    // echo: one extra byte so that a longer datagram never matches
    let mut buf = vec![0u8; if quic { 1500 } else { msg.len() + 1 }];
    let answered = |reply: &[u8]| {
        if quic {
            is_quic_version_negotiation(reply, &nonce)
        } else {
            reply == &msg[..]
        }
    };

    let start = Instant::now();
    for k in 1..=TRIES {
        let until = start + opts.timeout * k / TRIES;
        if let Some(result) = udp_attempt(&sock, target, sock.send(&msg), &mut buf, answered, until).await {
            return result;
        }
    }
    log::debug!("[failover][udp]probe {}: no answer", target);
    Probe::Fail
}

/// A send and its replies share one deadline. No result means the round can retry.
async fn udp_attempt(
    sock: &UdpSocket,
    target: SocketAddr,
    send: impl Future<Output = std::io::Result<usize>>,
    buf: &mut [u8],
    answered: impl Fn(&[u8]) -> bool,
    until: Instant,
) -> Option<Probe> {
    match timeout_at(until, send).await {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => {
            log::debug!("[failover][udp]probe {}: send error: {}", target, e);
            if is_local(&e) {
                return Some(Probe::Unknown);
            }
            sleep_until(until).await;
            return None;
        }
        Err(_) => return None,
    }

    loop {
        match timeout_at(until, sock.recv(buf)).await {
            Ok(Ok(n)) if answered(&buf[..n]) => return Some(Probe::Ok),
            Ok(Ok(_)) => continue,
            Ok(Err(e)) => {
                log::debug!("[failover][udp]probe {}: {}", target, e);
                sleep_until(until).await;
                return None;
            }
            Err(_) => return None,
        }
    }
}

/// Unique per probe round within this process.
fn nonce() -> [u8; 16] {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let seq = SEQ.fetch_add(1, Relaxed);
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let mut b = [0u8; 16];
    b[..12].copy_from_slice(&now.to_le_bytes()[..12]);
    b[12..].copy_from_slice(&seq.to_le_bytes());
    b
}

/// Error for a dial that ran out of its share of the deadline.
pub(crate) fn timed_out() -> Error {
    Error::new(ErrorKind::TimedOut, "connect timeout")
}

#[cfg(test)]
mod tests {
    use super::*;
    use Probe::{Fail as F, Ok as O, Unknown as U};

    fn opts() -> FailoverOpts {
        FailoverOpts {
            hold: Duration::from_secs(30),
            ..Default::default()
        }
    }

    /// Feed rounds of `[primary, backup]` results, one second apart.
    fn run<const N: usize>(fsm: &mut Fsm, t: &mut Instant, rounds: &[[Probe; N]]) {
        for r in rounds {
            *t += Duration::from_secs(1);
            fsm.update(r, *t);
        }
    }

    fn version_negotiation(nonce: &[u8], versions: &[u8]) -> Vec<u8> {
        let mut vn = vec![0x8f, 0, 0, 0, 0, 8];
        vn.extend_from_slice(&nonce[8..]);
        vn.push(8);
        vn.extend_from_slice(&nonce[..8]);
        vn.extend_from_slice(versions);
        vn
    }

    #[test]
    fn quic_probe_and_its_answer() {
        let nonce: [u8; 16] = std::array::from_fn(|i| i as u8 + 1);
        let pkt = quic_probe(&nonce);
        assert_eq!(pkt.len(), 1200);
        assert_eq!(pkt[0] & 0xc0, 0xc0);
        assert_eq!(pkt[1..5], QUIC_PROBE_VERSION);
        assert_eq!((pkt[5], &pkt[6..14]), (8, &nonce[..8]));
        assert_eq!((pkt[14], &pkt[15..23]), (8, &nonce[8..]));

        let versions = [0, 0, 0, 1];
        let mut vn = version_negotiation(&nonce, &versions);
        assert!(is_quic_version_negotiation(&vn, &nonce));

        // not an answer to this probe
        let mut other = nonce;
        other[0] ^= 1;
        assert!(!is_quic_version_negotiation(&vn, &other));
        // an echo of the probe is not a quic server
        assert!(!is_quic_version_negotiation(&pkt, &nonce));
        // short header, wrong version, truncated
        let mut bad = vn.clone();
        bad[0] = 0x4f;
        assert!(!is_quic_version_negotiation(&bad, &nonce));
        let mut bad = vn.clone();
        bad[4] = 1;
        assert!(!is_quic_version_negotiation(&bad, &nonce));
        for n in [22, 23, 24, 25, 26] {
            assert!(!is_quic_version_negotiation(&vn[..n], &nonce));
        }
        vn.push(0);
        assert!(!is_quic_version_negotiation(&vn, &nonce));
        vn.extend_from_slice(&[0, 0, 2]);
        assert!(is_quic_version_negotiation(&vn, &nonce));
    }

    #[tokio::test]
    async fn probe_connections_leave_the_data_timeout_and_source_port_unset() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = listener.local_addr().unwrap();
        let conn_opts = ConnectOpts {
            bind_address: Some(source),
            tcp_user_timeout: 30,
            ..Default::default()
        };
        let probe = probe_conn_opts(&conn_opts);
        assert_eq!(probe.bind_address, Some(SocketAddr::new(source.ip(), 0)));
        assert_eq!(probe.tcp_user_timeout, 0);
        assert_eq!(conn_opts.bind_address, Some(source));
        assert_eq!(conn_opts.tcp_user_timeout, 30);
    }

    #[tokio::test]
    async fn tcp_attempt_rejects_wrong_prefix_before_the_rest_arrives() {
        use tokio::io::AsyncWriteExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            stream.write_all(b"!").await.unwrap();
            std::future::pending::<()>().await;
        });
        let opts = FailoverOpts {
            tcp_expect: b"OK".to_vec(),
            ..Default::default()
        };
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            tcp_attempt(target, &opts, &ConnectOpts::default()),
        )
        .await;
        server.abort();
        let _ = server.await;
        assert_eq!(result.unwrap(), F);
    }

    #[tokio::test]
    async fn udp_attempt_times_out_while_sending() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = socket.local_addr().unwrap();
        let until = Instant::now() + Duration::from_millis(20);
        let mut buf = [0; 1];
        let attempt = udp_attempt(&socket, target, std::future::pending(), &mut buf, |_| false, until);
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), attempt).await.unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn udp_probe_treats_a_local_send_error_as_unknown() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = socket.local_addr().unwrap();
        let until = Instant::now() + Duration::from_secs(1);
        let send = std::future::ready(Err(ErrorKind::AddrNotAvailable.into()));
        assert_eq!(
            udp_attempt(&socket, target, send, &mut [0], |_| false, until).await,
            Some(U)
        );
    }

    #[tokio::test]
    async fn udp_probe_retries_peer_and_path_send_errors_at_the_deadline() {
        let socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = socket.local_addr().unwrap();
        for kind in [
            ErrorKind::ConnectionRefused,
            ErrorKind::NetworkUnreachable,
            ErrorKind::HostUnreachable,
        ] {
            let until = Instant::now() + Duration::from_millis(20);
            let send = std::future::ready(Err(kind.into()));
            assert_eq!(
                udp_attempt(&socket, target, send, &mut [0], |_| false, until).await,
                None
            );
            assert!(Instant::now() >= until);
        }
    }

    #[cfg(feature = "balance")]
    #[test]
    fn balanced_pick() {
        // the wanted peer if it is one of them, else the next one, wrapping around
        assert_eq!(pick_among(3, 0b111, 1), 1);
        assert_eq!(pick_among(3, 0b101, 1), 2);
        assert_eq!(pick_among(3, 0b011, 2), 0);
        assert_eq!(pick_among(3, 0b100, 0), 2);
        // none: keep the wanted one
        assert_eq!(pick_among(3, 0b000, 1), 1);
        // a weight list longer than the peers cannot index out of range
        assert_eq!(pick_among(2, 0b11, 5), 1);

        let fo = four_peers(true);
        let among = |up: u8, ready: u8| fo.candidates(Snapshot::pack(0, up, ready));
        // a ready peer wins over one that is only alive
        assert_eq!(among(0b110, 0b100), 0b100);
        // nothing ready: at least an alive one
        assert_eq!(among(0b100, 0b000), 0b100);
        assert_eq!(among(0b000, 0b000), 0b000);
    }

    fn four_peers(balanced: bool) -> Failover {
        let _ = balanced;
        Failover {
            peers: (1..=4).map(|p| SocketAddr::from(([127, 0, 0, 1], p))).collect(),
            state: Arc::new(AtomicU32::new(0)),
            #[cfg(feature = "balance")]
            balanced,
            #[cfg(feature = "balance")]
            weighted: u8::MAX,
        }
    }

    #[test]
    fn retry_peers() {
        let fo = four_peers(false);
        let snap = |ready: u8| Snapshot::pack(0, ready, ready);
        // by priority, never one that was tried or is not ready
        assert_eq!(fo.retry_peer(snap(0b1111), &[0], false), Some(1));
        assert_eq!(fo.retry_peer(snap(0b1111), &[0, 1], false), Some(2));
        assert_eq!(fo.retry_peer(snap(0b1001), &[3], false), Some(0));
        assert_eq!(fo.retry_peer(snap(0b1001), &[0], false), Some(3));
        assert_eq!(fo.retry_peer(snap(0b0001), &[0], false), None);
        // an avoided one last
        let avoid = snap(0b0111).with_avoided(0b0010);
        assert_eq!(fo.retry_peer(avoid, &[0], false), Some(2));
        assert_eq!(fo.retry_peer(avoid, &[0, 2], false), Some(1));
        // balanced: around the ring from the last one tried
        assert_eq!(fo.retry_peer(snap(0b1111), &[2], true), Some(3));
        assert_eq!(fo.retry_peer(snap(0b1111), &[2, 3], true), Some(0));
        assert_eq!(fo.retry_peer(snap(0b0111), &[2], true), Some(0));
        assert_eq!(fo.retry_peer(snap(0b0100), &[2], true), None);
    }

    /// What a dead peer would get is shared by the others, not handed to its neighbour.
    #[cfg(feature = "balance")]
    #[test]
    fn balanced_share_of_a_dead_peer() {
        use realm_lb::{Balancer, Strategy};
        use std::net::Ipv4Addr;

        let fo = four_peers(true);
        let snap = |up: u8| Snapshot::pack(0, up, up);
        let any: IpAddr = Ipv4Addr::new(10, 0, 0, 1).into();
        let count = |opts: &ConnectOpts, up: u8, rounds: usize| {
            let mut n = [0usize; 4];
            for _ in 0..rounds {
                n[fo.balanced_peer(opts, &any, snap(up)).unwrap()] += 1;
            }
            n
        };

        let mut opts = ConnectOpts {
            balancer: Balancer::new(Strategy::RoundRobin, &[1, 1, 1, 1]),
            ..Default::default()
        };
        assert_eq!(count(&opts, 0b1111, 400), [100, 100, 100, 100]);
        assert_eq!(count(&opts, 0b1110, 300), [0, 100, 100, 100]);
        assert_eq!(count(&opts, 0b1100, 300), [0, 0, 150, 150]);
        assert_eq!(count(&opts, 0b1000, 300), [0, 0, 0, 300]);
        // nothing alive: the balancer's own choice, as if all were
        assert_eq!(count(&opts, 0b0000, 400), [100, 100, 100, 100]);

        // weights keep their meaning among the peers that are left
        opts.balancer = Balancer::new(Strategy::RoundRobin, &[1, 3, 1, 1]);
        assert_eq!(count(&opts, 0b1110, 500), [0, 300, 100, 100]);
        assert_eq!(count(&opts, 0b1101, 300), [100, 0, 100, 100]);

        // ip hash: a client keeps its peer while that is alive, and has one fixed
        // substitute while it is not
        opts.balancer = Balancer::new(Strategy::IpHash, &[1, 1, 1, 1]);
        let clients: Vec<IpAddr> = (0..4000u32)
            .map(|i| Ipv4Addr::from(0x0a00_0000 + i * 7919).into())
            .collect();
        let on = |up: u8| -> Vec<usize> {
            clients
                .iter()
                .map(|ip| fo.balanced_peer(&opts, ip, snap(up)).unwrap())
                .collect()
        };
        let (home, one_down, two_down) = (on(0b1111), on(0b1110), on(0b1010));
        assert_eq!(one_down, on(0b1110));
        let mut moved = [0usize; 4];
        for i in 0..clients.len() {
            if home[i] != 0 {
                assert_eq!(one_down[i], home[i]);
            } else {
                assert_ne!(one_down[i], 0);
                moved[one_down[i]] += 1;
            }
            // a second peer dies: only its clients move again
            if one_down[i] != 2 {
                assert_eq!(two_down[i], one_down[i]);
            } else {
                assert!(two_down[i] == 1 || two_down[i] == 3);
            }
        }
        let total: usize = moved.iter().sum();
        assert!(total > 400, "peer 0 had {} of 4000 clients", total);
        for n in &moved[1..] {
            assert!(n * 5 > total, "clients of the dead peer went to {:?}", moved);
        }

        // ip hash with weights: peers that are alive but failed their latest probe
        // only take over when no ready peer is left
        opts.balancer = Balancer::new(Strategy::IpHash, &[1, 2, 3, 2]);
        let ready = |up: u8, ready: u8| -> Vec<usize> {
            let snap = Snapshot::pack(0, up, ready);
            let mut n = vec![0usize; 4];
            for ip in &clients {
                n[fo.balanced_peer(&opts, ip, snap).unwrap()] += 1;
            }
            n
        };
        let n = ready(0b0111, 0b0011);
        assert!(n[0] > 0 && n[1] > 0 && n[3] == 0);
        assert!(n[2] > clients.len() / 4, "clients of an alive peer stay: {:?}", n);
        let n = ready(0b0110, 0b0000);
        assert!(n[0] == 0 && n[1] > 0 && n[2] > 0 && n[3] == 0);
    }

    /// `Failover` over one peer per weight, and the options that carry its balancer.
    #[cfg(feature = "balance")]
    fn weighted_peers(strategy: realm_lb::Strategy, weights: &[u8]) -> (Failover, ConnectOpts) {
        let opts = ConnectOpts {
            balancer: realm_lb::Balancer::new(strategy, weights),
            ..Default::default()
        };
        let fo = Failover {
            peers: (1..=weights.len() as u16)
                .map(|p| SocketAddr::from(([127, 0, 0, 1], p)))
                .collect(),
            state: Arc::new(AtomicU32::new(0)),
            balanced: true,
            weighted: weighted(&opts.balancer),
        };
        (fo, opts)
    }

    /// Sessions per peer over `clients` different clients.
    #[cfg(feature = "balance")]
    fn spread<const N: usize>(fo: &Failover, opts: &ConnectOpts, snap: Snapshot, clients: u32) -> [usize; N] {
        let mut n = [0; N];
        for i in 0..clients {
            let src = std::net::Ipv4Addr::from(0x7f00_0000 + i * 7919).into();
            n[fo.balanced_peer(opts, &src, snap).unwrap()] += 1;
        }
        n
    }

    /// Two peers share the load and a third one, of weight 0, takes over only while
    /// both are down: fall 2 of 3, rise 16.
    #[cfg(feature = "balance")]
    #[test]
    fn weight_zero_peer_is_standby_only() {
        const NORMAL: [usize; 3] = [2000, 1000, 0];

        let (fo, opts) = weighted_peers(realm_lb::Strategy::RoundRobin, &[2, 1, 0]);
        let new = |snap: Snapshot| spread::<3>(&fo, &opts, snap, 3000);
        // where an existing udp association on peer 0, 1, 2 goes
        let assoc = |snap: Snapshot| -> [usize; 3] {
            let src = IpAddr::from([127, 0, 0, 1]);
            std::array::from_fn(|cur| {
                Failover::repick_balanced(snap, cur, fo.balanced_peer(&opts, &src, snap).unwrap())
            })
        };
        let mut fsm = Fsm::new(
            3,
            &FailoverOpts {
                fall: 2,
                window: 3,
                rise: 16,
                ..Default::default()
            },
        );
        let mut t = Instant::now();
        let mut rounds = |round: [Probe; 3], times: usize| {
            for _ in 0..times {
                t += Duration::from_secs(1);
                fsm.update(&round, t);
            }
            fsm.snapshot()
        };

        // before the first probe round, and all healthy
        assert_eq!(new(rounds([O, O, O], 0)), NORMAL);
        let s = rounds([O, O, O], 3);
        assert_eq!(new(s), NORMAL);
        assert_eq!(assoc(s), [0, 1, 2]);

        // one failed probe keeps the share of peer 0, the second takes it down
        assert_eq!(new(rounds([F, O, O], 1)), NORMAL);
        let s = rounds([F, O, O], 1);
        assert!(!s.is_up(0) && s.is_up(1) && s.is_up(2));
        assert_eq!(new(s), [0, 3000, 0]);
        assert_eq!(assoc(s), [1, 1, 2]);

        // peer 1 fails one probe as well: still alive, so still ahead of peer 2
        let s = rounds([F, F, O], 1);
        assert!(!s.is_up(0) && s.is_up(1) && !s.is_ready(1) && s.is_ready(2));
        assert_eq!(new(s), [0, 3000, 0]);

        // both down: peer 2 takes every new session and every association
        let s = rounds([F, F, O], 1);
        assert!(!s.is_up(0) && !s.is_up(1) && s.is_up(2));
        assert_eq!(new(s), [0, 0, 3000]);
        assert_eq!(assoc(s), [2, 2, 2]);

        // both answer again: up after `rise`, an association on peer 2 stays there
        assert_eq!(new(rounds([O, O, O], 15)), [0, 0, 3000]);
        let s = rounds([O, O, O], 1);
        assert_eq!(new(s), NORMAL);
        assert_eq!(assoc(s), [0, 1, 2]);

        // peer 1 down alone, then peer 0 fails one probe
        let s = rounds([O, F, O], 2);
        assert_eq!(new(s), [3000, 0, 0]);
        assert_eq!(assoc(s), [0, 0, 2]);
        let s = rounds([F, F, O], 1);
        assert!(s.is_up(0) && !s.is_ready(0) && !s.is_up(1));
        assert_eq!(new(s), [3000, 0, 0]);
        assert_eq!(new(rounds([O, O, O], 16)), NORMAL);

        // all down: the balancer's own choice, nothing moves
        let s = rounds([F, F, F], 2);
        assert!(!s.any_up());
        assert_eq!(new(s), NORMAL);
        assert_eq!(assoc(s), [0, 1, 2]);
    }

    /// A peer with a weight that is alive but failed its latest probe comes before a
    /// ready one of weight 0.
    #[cfg(feature = "balance")]
    #[test]
    fn weighted_with_one_failed_probe_beats_weightless() {
        for strategy in [realm_lb::Strategy::RoundRobin, realm_lb::Strategy::IpHash] {
            let (fo, opts) = weighted_peers(strategy, &[5, 1, 0]);
            let new = |up, ready| spread::<3>(&fo, &opts, Snapshot::pack(0, up, ready), 600);
            assert_eq!(new(0b110, 0b100), [0, 600, 0], "{}", strategy);
            assert_eq!(new(0b101, 0b100), [600, 0, 0], "{}", strategy);
            assert_eq!(new(0b100, 0b100), [0, 0, 600], "{}", strategy);
            assert_eq!(new(0b100, 0b000), [0, 0, 600], "{}", strategy);
        }
    }

    #[cfg(feature = "balance")]
    #[test]
    fn retry_prefers_weighted_then_clean() {
        let (fo, _) = weighted_peers(realm_lb::Strategy::RoundRobin, &[5, 1, 0]);
        let all = Snapshot::pack(0, 0b111, 0b111);
        // not the next one around the ring, which has no weight
        assert_eq!(fo.retry_peer(all, &[1], true), Some(0));
        assert_eq!(fo.retry_peer(all, &[1, 0], true), Some(2));
        assert_eq!(fo.retry_peer(all, &[0], true), Some(1));
        // a retry only goes to a ready peer, of weight 0 if there is no other
        assert_eq!(fo.retry_peer(Snapshot::pack(0, 0b111, 0b110), &[1], true), Some(2));
        assert_eq!(fo.retry_peer(Snapshot::pack(0, 0b100, 0b100), &[2], true), None);
        // avoided: after the others, whatever its weight
        let avoid = all.with_avoided(0b001);
        assert_eq!(fo.retry_peer(avoid, &[1], true), Some(2));
        assert_eq!(fo.retry_peer(avoid, &[1, 2], true), Some(0));
        assert_eq!(fo.retry_peer(all.with_avoided(0b111), &[1], true), Some(0));
    }

    #[cfg(feature = "balance")]
    #[test]
    fn balanced_skips_avoided() {
        use realm_lb::Strategy;

        let all = Snapshot::pack(0, 0b111, 0b111);
        let (fo, opts) = weighted_peers(Strategy::RoundRobin, &[5, 1, 0]);
        let new = |avoid| spread::<3>(&fo, &opts, all.with_avoided(avoid), 6000);
        assert_eq!(new(0b000), [5000, 1000, 0]);
        assert_eq!(new(0b001), [0, 6000, 0]);
        assert_eq!(new(0b011), [0, 0, 6000]);
        // nothing else left: as if none was avoided
        assert_eq!(new(0b111), [5000, 1000, 0]);

        // ip hash: only the clients of the avoided peer move
        let (fo, opts) = weighted_peers(Strategy::IpHash, &[1, 1, 1]);
        for i in 0..300u32 {
            let src = std::net::Ipv4Addr::from(0x7f00_0000 + i * 7919).into();
            let on = |avoid| fo.balanced_peer(&opts, &src, all.with_avoided(avoid)).unwrap();
            assert_ne!(on(0b001), 0);
            assert!(on(0b000) == 0 || on(0b001) == on(0b000));
        }
    }

    /// An avoid list in a file of its own, removed at the end of the test.
    struct ListFile(PathBuf);

    impl ListFile {
        fn new(name: &str) -> Self {
            Self(std::env::temp_dir().join(format!("realm-avoid-{}-{}", std::process::id(), name)))
        }

        /// Replace the list by one that was written at `written`.
        fn write(&self, text: &str, written: SystemTime) {
            std::fs::write(&self.0, text).unwrap();
            let file = std::fs::File::options().write(true).open(&self.0).unwrap();
            file.set_modified(written).unwrap();
        }

        fn write_aged(&self, text: &str, secs: u64) {
            self.write(text, SystemTime::now() - Duration::from_secs(secs));
        }

        fn list(&self) -> AvoidList {
            AvoidList::new(self.0.clone(), two_peers().into())
        }
    }

    impl Drop for ListFile {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn two_peers() -> Vec<SocketAddr> {
        vec!["192.0.2.1:80".parse().unwrap(), "192.0.2.2:80".parse().unwrap()]
    }

    #[test]
    fn parse_avoid_accepts_and_rejects() {
        let parse = |text| parse_avoid(text, &two_peers());
        assert_eq!(parse("v1 7\n192.0.2.1:80\n"), Some((7, 0b01)));
        assert_eq!(parse("v1 7\n192.0.2.2:80\n192.0.2.1:80"), Some((7, 0b11)));
        assert_eq!(parse("v1 7\n"), Some((7, 0)));
        // not a peer of this endpoint: another port, another host
        assert_eq!(
            parse("v1 7\n192.0.2.1:81\n198.51.100.1:80\n192.0.2.2:80\n"),
            Some((7, 0b10))
        );
        for text in ["", "v2 7", "v1 x", "v1 7\nabc", "192.0.2.1:80\n"] {
            assert_eq!(parse(text), None, "{:?}", text);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn list_expires_after_60_s_without_new_number() {
        use tokio::time::advance;
        let secs = Duration::from_secs;

        let file = ListFile::new("expires");
        let mut list = file.list();
        // no file yet
        assert_eq!(list.poll(Instant::now()), 0);

        file.write_aged("v1 7\n192.0.2.1:80\n", 0);
        assert_eq!(list.poll(Instant::now()), 0b01);
        advance(secs(59)).await;
        assert_eq!(list.poll(Instant::now()), 0b01);
        advance(secs(2)).await;
        assert_eq!(list.poll(Instant::now()), 0);

        // a smaller number is a new one as well, its age does not matter any more
        file.write_aged("v1 3\n192.0.2.2:80\n", 90);
        assert_eq!(list.poll(Instant::now()), 0b10);
        // neither a broken file nor a missing one ends the list early
        advance(secs(30)).await;
        file.write_aged("v1 4\n192.0", 0);
        assert_eq!(list.poll(Instant::now()), 0b10);
        std::fs::remove_file(&file.0).unwrap();
        assert_eq!(list.poll(Instant::now()), 0b10);
        advance(secs(31)).await;
        assert_eq!(list.poll(Instant::now()), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn old_file_is_ignored_at_start() {
        let secs = Duration::from_secs;

        let file = ListFile::new("old");
        file.write_aged("v1 7\n192.0.2.1:80\n", 90);
        let mut list = file.list();
        assert_eq!(list.poll(Instant::now()), 0);
        assert_eq!(list.poll(Instant::now()), 0);
        file.write_aged("v1 8\n192.0.2.1:80\n", 0);
        assert_eq!(list.poll(Instant::now()), 0b01);

        // 20 seconds old: 40 seconds left
        file.write_aged("v1 7\n192.0.2.1:80\n", 20);
        let mut list = file.list();
        let start = Instant::now();
        assert_eq!(list.poll(start), 0b01);
        assert_eq!(list.poll(start + secs(38)), 0b01);
        assert_eq!(list.poll(start + secs(41)), 0);

        // a time in the future counts as now
        file.write("v1 7\n192.0.2.1:80\n", SystemTime::now() + secs(3600));
        let mut list = file.list();
        assert_eq!(list.poll(start), 0b01);
        assert_eq!(list.poll(start + secs(61)), 0);
    }

    /// A restart while the primary is avoided: the first session goes to the backup,
    /// before any probe has answered.
    #[tokio::test]
    async fn fresh_file_is_used_before_first_probe() {
        let file = ListFile::new("fresh");
        file.write_aged("v1 7\n192.0.2.1:80\n", 20);
        // targets that never answer
        let tcp = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let udp = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        for (proto, silent) in [
            (Proto::Tcp, tcp.local_addr().unwrap()),
            (Proto::Udp, udp.local_addr().unwrap()),
        ] {
            let opts = FailoverOpts {
                probe: vec![silent; 2],
                tcp_expect: b"OK".to_vec(),
                avoid_file: Some(file.0.clone()),
                ..Default::default()
            };
            let start = |conn_opts: &ConnectOpts| Failover::start(proto, "test".into(), two_peers(), &opts, conn_opts);

            let s = start(&ConnectOpts::default()).snapshot();
            assert_eq!(s.active(), 1);
            assert!(s.is_up(0) && s.is_avoided(0) && !s.is_avoided(1));

            #[cfg(feature = "balance")]
            {
                let (_, conn_opts) = weighted_peers(realm_lb::Strategy::RoundRobin, &[1, 1]);
                let fo = start(&conn_opts);
                assert_eq!(spread(&fo, &conn_opts, fo.snapshot(), 100), [0, 100]);
            }
        }
    }

    /// Probe results and the active peer stay the same, only the list changes: the next
    /// round publishes it.
    #[cfg(feature = "balance")]
    #[tokio::test]
    async fn avoid_change_alone_is_published() {
        async fn wait_for(fo: &Failover, ok: fn(Snapshot) -> bool) -> Snapshot {
            let poll = async {
                while !ok(fo.snapshot()) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                fo.snapshot()
            };
            tokio::time::timeout(Duration::from_secs(5), poll).await.unwrap()
        }

        let file = ListFile::new("published");
        // a completed handshake is enough for the probes
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let opts = FailoverOpts {
            probe: vec![listener.local_addr().unwrap(); 2],
            interval: Duration::from_millis(50),
            avoid_file: Some(file.0.clone()),
            ..Default::default()
        };
        let (_, conn_opts) = weighted_peers(realm_lb::Strategy::RoundRobin, &[1, 1]);
        let fo = Failover::start(Proto::Tcp, "test".into(), two_peers(), &opts, &conn_opts);

        let before = wait_for(&fo, |s| s.is_ready(0) && s.is_ready(1)).await;
        file.write_aged("v1 7\n192.0.2.2:80\n", 0);
        assert_eq!(wait_for(&fo, |s| s.is_avoided(1)).await, before.with_avoided(0b10));
    }

    #[test]
    fn snapshot_layout() {
        let s = Snapshot::pack(5, 0b1010_0001, 0b0000_0001);
        assert_eq!(s.active(), 5);
        assert!(s.is_up(0) && !s.is_up(1) && s.is_up(5) && s.is_up(7));
        assert!(s.is_ready(0) && !s.is_ready(5));
        assert!((0..8).all(|i| !s.is_avoided(i) && s.is_open(i) == s.is_up(i)));

        let avoid = s.with_avoided(0b1000_0011);
        assert_eq!((avoid.active(), avoid.is_up(7), avoid.is_ready(0)), (5, true, true));
        assert!(avoid.is_avoided(0) && avoid.is_avoided(1) && !avoid.is_avoided(5) && avoid.is_avoided(7));
        assert!(!avoid.is_open(0) && !avoid.is_open(1) && avoid.is_open(5) && !avoid.is_open(7));
        // every peer that is alive is avoided: none of them is
        let avoid = s.with_avoided(0b1010_0001);
        assert!((0..8).all(|i| avoid.is_open(i) == s.is_up(i)));
    }

    #[test]
    fn start_optimistic_but_not_ready() {
        let fsm = Fsm::new(2, &opts());
        let s = fsm.snapshot();
        assert_eq!(s.active(), 0);
        assert!(s.is_up(0) && s.is_up(1));
        assert!(!s.is_ready(0) && !s.is_ready(1));
    }

    #[test]
    fn isolated_failures_never_switch() {
        let mut fsm = Fsm::new(2, &opts());
        let mut t = Instant::now();
        run(
            &mut fsm,
            &mut t,
            &[[F, O], [O, O], [O, O], [F, O], [O, O], [F, O], [O, O], [O, O]],
        );
        assert!(fsm.snapshot().is_up(0));
        assert_eq!(fsm.snapshot().active(), 0);
    }

    #[test]
    fn successes_in_between_do_not_forgive() {
        // a flapping peer: never 3 failures in a row, still 3 of the last 5
        let mut fsm = Fsm::new(2, &opts());
        let mut t = Instant::now();
        run(&mut fsm, &mut t, &[[F, O], [F, O], [O, O], [O, O]]);
        assert!(fsm.snapshot().is_up(0));
        run(&mut fsm, &mut t, &[[F, O]]);
        assert!(!fsm.snapshot().is_up(0));
        assert_eq!(fsm.snapshot().active(), 1);
    }

    #[test]
    fn failures_age_out_of_the_window() {
        let mut fsm = Fsm::new(2, &opts());
        let mut t = Instant::now();
        // F F O O O: the next failure sees only F O O O F
        run(
            &mut fsm,
            &mut t,
            &[[F, O], [F, O], [O, O], [O, O], [O, O], [F, O], [O, O]],
        );
        assert!(fsm.snapshot().is_up(0));
        assert_eq!(fsm.snapshot().active(), 0);
    }

    #[test]
    fn rise_starts_with_a_clean_record() {
        let mut fsm = Fsm::new(2, &FailoverOpts { rise: 2, ..opts() });
        let mut t = Instant::now();
        run(&mut fsm, &mut t, &[[F, O], [F, O], [F, O]]);
        assert!(!fsm.snapshot().is_up(0));
        // back after 2 successes; the 3 old failures are still inside the window
        run(&mut fsm, &mut t, &[[O, O], [O, O]]);
        assert!(fsm.snapshot().is_up(0));
        run(&mut fsm, &mut t, &[[F, O], [F, O]]);
        assert!(fsm.snapshot().is_up(0));
        run(&mut fsm, &mut t, &[[F, O]]);
        assert!(!fsm.snapshot().is_up(0));
    }

    #[test]
    fn switch_needs_fresh_backup() {
        let mut fsm = Fsm::new(2, &opts());
        let mut t = Instant::now();
        // backup never answered: primary goes down but traffic stays
        run(&mut fsm, &mut t, &[[F, F], [F, U], [F, F]]);
        let s = fsm.snapshot();
        assert!(!s.is_up(0));
        assert_eq!(s.active(), 0);
        // backup answers once: move now
        run(&mut fsm, &mut t, &[[F, O]]);
        assert_eq!(fsm.snapshot().active(), 1);
    }

    #[test]
    fn unknown_changes_nothing() {
        let mut fsm = Fsm::new(2, &opts());
        let mut t = Instant::now();
        run(&mut fsm, &mut t, &[[O, O], [F, O], [U, O], [U, O], [U, O], [F, O]]);
        assert!(fsm.snapshot().is_up(0));
        run(&mut fsm, &mut t, &[[U, O], [F, O]]);
        assert!(!fsm.snapshot().is_up(0));
    }

    #[test]
    fn failback_needs_rise_and_hold() {
        let mut fsm = Fsm::new(2, &opts());
        let mut t = Instant::now();
        run(&mut fsm, &mut t, &[[O, O], [F, O], [F, O], [F, O]]);
        assert_eq!(fsm.snapshot().active(), 1);

        // 4 successes: still down
        run(&mut fsm, &mut t, &[[O, O]; 4]);
        assert!(!fsm.snapshot().is_up(0));
        // 5th success: up, but hold (30s) not elapsed
        run(&mut fsm, &mut t, &[[O, O]]);
        assert!(fsm.snapshot().is_up(0));
        assert_eq!(fsm.snapshot().active(), 1);

        run(&mut fsm, &mut t, &[[O, O]; 24]);
        assert_eq!(fsm.snapshot().active(), 1);
        run(&mut fsm, &mut t, &[[O, O]]);
        assert_eq!(fsm.snapshot().active(), 0);
    }

    #[test]
    fn current_down_ignores_hold() {
        let mut fsm = Fsm::new(2, &opts());
        let mut t = Instant::now();
        run(&mut fsm, &mut t, &[[O, O], [F, O], [F, O], [F, O]]);
        assert_eq!(fsm.snapshot().active(), 1);
        // primary back, then backup dies right away: go back without waiting for hold
        run(&mut fsm, &mut t, &[[O, F]; 5]);
        assert_eq!(fsm.snapshot().active(), 0);
    }

    #[test]
    fn all_down_keeps_current() {
        let mut fsm = Fsm::new(2, &opts());
        let mut t = Instant::now();
        run(&mut fsm, &mut t, &[[O, O], [F, F], [F, F], [F, F], [F, F]]);
        let s = fsm.snapshot();
        assert!(!s.is_up(0) && !s.is_up(1));
        assert_eq!(s.active(), 0);
        // the first peer to come back (rise) takes traffic
        run(&mut fsm, &mut t, &[[F, O]; 5]);
        assert_eq!(fsm.snapshot().active(), 1);
    }

    #[test]
    fn avoided_primary_moves_to_clean_spare() {
        let mut fsm = Fsm::new(2, &opts());
        let mut t = Instant::now();
        // no switch so far: nothing to wait for
        run(&mut fsm, &mut t, &[[O, O]]);
        fsm.set_avoid(0b01);
        run(&mut fsm, &mut t, &[[O, O]]);
        let s = fsm.snapshot();
        assert_eq!(s.active(), 1);
        assert!(s.is_avoided(0) && s.is_up(0));

        // off the list: back after hold (30s)
        fsm.set_avoid(0);
        run(&mut fsm, &mut t, &[[O, O]; 29]);
        assert_eq!(fsm.snapshot().active(), 1);
        run(&mut fsm, &mut t, &[[O, O]]);
        assert_eq!(fsm.snapshot().active(), 0);

        // on it again right after that switch: hold counts here as well
        fsm.set_avoid(0b01);
        run(&mut fsm, &mut t, &[[O, O]; 29]);
        assert_eq!(fsm.snapshot().active(), 0);
        run(&mut fsm, &mut t, &[[O, O]]);
        assert_eq!(fsm.snapshot().active(), 1);
    }

    #[test]
    fn spare_down_uses_avoided_at_once() {
        let mut fsm = Fsm::new(2, &opts());
        let mut t = Instant::now();
        fsm.set_avoid(0b01);
        run(&mut fsm, &mut t, &[[O, O], [O, F], [O, F]]);
        assert_eq!(fsm.snapshot().active(), 1);
        run(&mut fsm, &mut t, &[[O, F]]);
        assert!(!fsm.snapshot().is_up(1));
        assert_eq!(fsm.snapshot().active(), 0);
    }

    #[test]
    fn one_failed_probe_of_spare_does_not_return() {
        let mut fsm = Fsm::new(2, &opts());
        let mut t = Instant::now();
        fsm.set_avoid(0b01);
        run(&mut fsm, &mut t, &[[O, O]; 40]);
        assert_eq!(fsm.snapshot().active(), 1);
        run(&mut fsm, &mut t, &[[O, F]]);
        let s = fsm.snapshot();
        assert!(s.is_up(1) && !s.is_ready(1) && s.is_ready(0));
        assert_eq!(s.active(), 1);
    }

    /// The only clean peer misses one probe while an avoided one is active: wait for it,
    /// do not go to the other avoided one and then wait for `hold` there.
    #[test]
    fn one_failed_probe_of_the_clean_peer_does_not_swap_avoided_ones() {
        let mut fsm = Fsm::new(3, &opts());
        let mut t = Instant::now();
        fsm.set_avoid(0b001);
        run(&mut fsm, &mut t, &[[O, O, O]; 40]);
        assert_eq!(fsm.snapshot().active(), 1);
        fsm.set_avoid(0b011);
        run(&mut fsm, &mut t, &[[O, O, F]]);
        assert_eq!(fsm.snapshot().active(), 1);
        run(&mut fsm, &mut t, &[[O, O, O]]);
        assert_eq!(fsm.snapshot().active(), 2);
    }

    #[test]
    fn all_avoided_behaves_like_none_avoided() {
        let opts = FailoverOpts {
            rise: 2,
            hold: Duration::from_secs(5),
            ..opts()
        };
        let (mut none, mut all) = (Fsm::new(3, &opts), Fsm::new(3, &opts));
        all.set_avoid(0b111);
        let mut t = Instant::now();
        let mut seen = [0usize; 3];
        let mut x = 1u32;
        for _ in 0..5000 {
            t += Duration::from_secs(1);
            let round: [Probe; 3] = std::array::from_fn(|_| {
                x = x.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                [F, O, O, O][(x >> 30) as usize]
            });
            none.update(&round, t);
            all.update(&round, t);
            assert_eq!(none.snapshot().active(), all.snapshot().active());
            seen[all.snapshot().active()] += 1;
        }
        assert!(seen.iter().all(|&n| n > 100), "{:?}", seen);
    }

    fn probe_opts(timeout: u64) -> FailoverOpts {
        FailoverOpts {
            tcp_send: b"ping".to_vec(),
            tcp_expect: b"OK".to_vec(),
            timeout: Duration::from_millis(timeout),
            ..Default::default()
        }
    }

    /// Hold the first `silent` connections without answering, answer the rest.
    async fn probe_server(silent: u32) -> (SocketAddr, Arc<AtomicU32>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let lis = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = lis.local_addr().unwrap();
        let accepted = Arc::new(AtomicU32::new(0));
        let count = accepted.clone();
        tokio::spawn(async move {
            let mut held = Vec::new();
            loop {
                let (mut s, _) = lis.accept().await.unwrap();
                if count.fetch_add(1, Relaxed) < silent {
                    held.push(s);
                    continue;
                }
                tokio::spawn(async move {
                    let mut buf = [0u8; 4];
                    if s.read_exact(&mut buf).await.is_ok() {
                        let _ = s.write_all(b"OK").await;
                    }
                });
            }
        });
        (addr, accepted)
    }

    #[tokio::test]
    async fn tcp_probe_retries_only_while_silent() {
        let conn_opts = ConnectOpts::default();

        // answered at once: one connection
        let (addr, accepted) = probe_server(0).await;
        assert_eq!(probe_tcp(addr, &probe_opts(900), &conn_opts).await, O);
        assert_eq!(accepted.load(Relaxed), 1);

        // the first connection stays silent: the second one, started at a third of the timeout, answers
        let (addr, accepted) = probe_server(1).await;
        let t = Instant::now();
        assert_eq!(probe_tcp(addr, &probe_opts(900), &conn_opts).await, O);
        assert!(t.elapsed() >= Duration::from_millis(290));
        assert_eq!(accepted.load(Relaxed), 2);

        // nobody answers: all tries are used and the round fails at the timeout
        let (addr, accepted) = probe_server(u32::MAX).await;
        let t = Instant::now();
        assert_eq!(probe_tcp(addr, &probe_opts(900), &conn_opts).await, F);
        assert!(t.elapsed() >= Duration::from_millis(890));
        assert_eq!(accepted.load(Relaxed), TRIES);
    }

    #[tokio::test]
    async fn tcp_probe_refusal_is_an_answer() {
        let lis = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = lis.local_addr().unwrap();
        drop(lis);
        let t = Instant::now();
        assert_eq!(probe_tcp(addr, &probe_opts(6000), &ConnectOpts::default()).await, F);
        // no waiting for further tries (windows itself retries a refused connect for ~2s)
        assert!(t.elapsed() < Duration::from_millis(4000));
    }

    #[test]
    fn repick_and_stale() {
        let fo = Failover {
            peers: vec!["127.0.0.1:1".parse().unwrap(), "127.0.0.1:2".parse().unwrap()].into(),
            state: Arc::new(AtomicU32::new(0)),
            #[cfg(feature = "balance")]
            balanced: false,
            #[cfg(feature = "balance")]
            weighted: u8::MAX,
        };
        let both_up = Snapshot::pack(0, 0b11, 0b11);
        let primary_down = Snapshot::pack(1, 0b10, 0b10);
        // sticky while up, move only off a down peer
        assert_eq!(Failover::repick(both_up, 1), 1);
        assert_eq!(Failover::repick(primary_down, 0), 1);
        // every peer down: an association on the non-active peer does not move
        let all_down = Snapshot::pack(0, 0b00, 0b00);
        assert_eq!(Failover::repick(all_down, 1), 1);
        assert_eq!(Failover::repick(all_down, 0), 0);
        assert_eq!(fo.retry_peer(both_up, &[0], false), Some(1));
        assert_eq!(fo.retry_peer(primary_down, &[1], false), None);

        let a: SocketAddr = "127.0.0.1:1".parse().unwrap();
        let b: SocketAddr = "127.0.0.1:2".parse().unwrap();
        let other: SocketAddr = "127.0.0.1:3".parse().unwrap();
        assert!(fo.is_stale(&a, 1));
        assert!(!fo.is_stale(&b, 1));
        assert!(!fo.is_stale(&other, 1));
    }
}
