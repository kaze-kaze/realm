//! Keep the relayed bytes of every listener in a file.
//!
//! The file holds totals that only grow. It is replaced as a whole, so its size
//! depends on the number of listeners, not on time. Nothing in here may stop the relay.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::{ErrorKind, Result, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::pin::pin;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use futures::channel::oneshot;
use futures::future::{Either, select};
use serde::{Serialize, Deserialize};
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use realm_core::traffic::{Flow, Traffic};

use crate::conf::{EndpointInfo, warn};

const SAVE_INTERVAL: Duration = Duration::from_secs(30);
/// A stuck disk must not keep the process from stopping.
#[cfg(unix)]
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const VERSION: u32 = 1;

#[derive(Serialize, Deserialize)]
struct Totals {
    version: u32,
    listeners: BTreeMap<SocketAddr, Listener>,
}

#[derive(Serialize, Deserialize)]
struct Listener {
    tcp: Bytes,
    udp: Bytes,
}

#[derive(Serialize, Deserialize)]
struct Bytes {
    up: u64,
    down: u64,
}

impl Bytes {
    fn read(flow: &Flow) -> Self {
        Self {
            up: flow.up.load(Relaxed),
            down: flow.down.load(Relaxed),
        }
    }

    fn store(&self, flow: &Flow) {
        flow.up.store(self.up, Relaxed);
        flow.down.store(self.down, Relaxed);
    }
}

pub struct Stats {
    path: PathBuf,
    listeners: BTreeMap<SocketAddr, Traffic>,
    failing: bool,
}

impl Stats {
    /// Let the endpoints count what they relay. Those on one address share an entry.
    pub fn attach(path: PathBuf, endpoints: &mut [EndpointInfo]) -> Self {
        let mut listeners = BTreeMap::<_, Traffic>::new();
        for EndpointInfo { endpoint, .. } in endpoints {
            let traffic = listeners.entry(endpoint.laddr).or_default();
            endpoint.conn_opts.traffic = Some(traffic.clone());
        }
        Self {
            path,
            listeners,
            failing: false,
        }
    }

    /// Continue from the file of the last run and keep it up to date.
    ///
    /// Call this in the runtime, once every listener is bound and before any of them
    /// relays: a process that cannot bind must leave the file alone, and a signal that
    /// arrives from now on saves the totals before the process exits.
    pub fn start(mut self) {
        let stop = stop_signal();
        self.load();
        self.save();
        tokio::spawn(self.run(stop));
    }

    async fn run(mut self, mut stop: oneshot::Receiver<()>) {
        let mut tick = interval_at(Instant::now() + SAVE_INTERVAL, SAVE_INTERVAL);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut stoppable = true;
        loop {
            let stopping = if stoppable {
                match select(pin!(tick.tick()), &mut stop).await {
                    Either::Left(_) => false,
                    Either::Right((Ok(()), _)) => true,
                    // no signal handler: only the timer is left
                    Either::Right((Err(_), _)) => {
                        stoppable = false;
                        continue;
                    }
                }
            } else {
                tick.tick().await;
                false
            };
            let saved = tokio::task::spawn_blocking(move || {
                self.save();
                self
            });
            match saved.await {
                Ok(stats) => self = stats,
                Err(e) => return warn(format!("stats: {}", e)),
            }
            if stopping {
                std::process::exit(0);
            }
        }
    }

    fn sibling(&self, extension: &str) -> PathBuf {
        let mut path = OsString::from(&self.path);
        path.push(extension);
        path.into()
    }

    fn load(&self) {
        let text = match fs::read(&self.path) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return,
            Err(e) => {
                return warn(format!(
                    "stats: failed to read {}: {}, counting from 0",
                    self.path.display(),
                    e
                ));
            }
        };
        let error = match serde_json::from_slice::<Totals>(&text) {
            Ok(totals) if totals.version == VERSION => {
                for (addr, traffic) in &self.listeners {
                    if let Some(old) = totals.listeners.get(addr) {
                        old.tcp.store(&traffic.tcp);
                        old.udp.store(&traffic.udp);
                    }
                }
                return;
            }
            Ok(totals) => format!("unknown version {}", totals.version),
            Err(e) => e.to_string(),
        };
        let bad = self.sibling(".bad");
        let moved = match fs::rename(&self.path, &bad) {
            Ok(()) => format!("moved to {}", bad.display()),
            Err(e) => format!("failed to move it away: {}", e),
        };
        warn(format!(
            "stats: {} is not usable: {}; {}, counting from 0",
            self.path.display(),
            error,
            moved
        ));
    }

    /// Only a change between working and failing is reported.
    fn save(&mut self) {
        let result = self.write();
        if result.is_err() != self.failing {
            self.failing = result.is_err();
            warn(match result {
                Ok(()) => format!("stats: {} is written again", self.path.display()),
                Err(e) => format!("stats: failed to write {}: {}", self.path.display(), e),
            });
        }
    }

    fn write(&self) -> Result<()> {
        let listeners = self.listeners.iter().map(|(addr, traffic)| {
            let tcp = Bytes::read(&traffic.tcp);
            let udp = Bytes::read(&traffic.udp);
            (*addr, Listener { tcp, udp })
        });
        let totals = Totals {
            version: VERSION,
            listeners: listeners.collect(),
        };
        let tmp = self.sibling(".tmp");
        let mut file = File::create(&tmp)?;
        file.write_all(&serde_json::to_vec(&totals)?)?;
        file.sync_all()?;
        fs::rename(&tmp, &self.path)
    }
}

/// Resolves on SIGTERM or SIGINT. The process exits [`STOP_TIMEOUT`] later at the
/// latest. Without a handler the sender is dropped.
#[cfg(unix)]
fn stop_signal() -> oneshot::Receiver<()> {
    use tokio::signal::unix::{SignalKind, signal};

    let (sender, receiver) = oneshot::channel();
    match (signal(SignalKind::terminate()), signal(SignalKind::interrupt())) {
        (Ok(mut term), Ok(mut int)) => {
            tokio::spawn(async move {
                select(pin!(term.recv()), pin!(int.recv())).await;
                let _ = sender.send(());
                tokio::time::sleep(STOP_TIMEOUT).await;
                std::process::exit(0);
            });
        }
        (Err(e), _) | (_, Err(e)) => warn(format!("stats: no last save when stopped: {}", e)),
    }
    receiver
}

#[cfg(not(unix))]
fn stop_signal() -> oneshot::Receiver<()> {
    oneshot::channel().1
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Also without a signal handler, when the timer alone keeps the task going.
    #[tokio::test(start_paused = true)]
    async fn the_totals_are_saved_every_30_seconds() {
        let path = std::env::temp_dir().join(format!("realm-stats-{}-timer", std::process::id()));
        let addr = "192.0.2.1:1".parse().unwrap();
        let traffic = Traffic::default();
        let stats = Stats {
            path: path.clone(),
            listeners: BTreeMap::from([(addr, traffic.clone())]),
            failing: false,
        };
        let task = tokio::spawn(stats.run(oneshot::channel().1));

        tokio::time::sleep(Duration::from_secs(29)).await;
        assert!(!path.exists());
        for total in [5, 9] {
            traffic.tcp.up.store(total, Relaxed);
            tokio::time::sleep(Duration::from_secs(30)).await;
            let saved: Totals = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
            assert_eq!(saved.listeners[&addr].tcp.up, total);
        }
        task.abort();
        fs::remove_file(path).unwrap();
    }
}
