#![cfg(all(unix, not(target_os = "android")))]

use std::fs::{self, File};
use std::io::{ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

const LIMIT: Duration = Duration::from_secs(5);

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A port that is free for tcp and udp.
fn both() -> (TcpListener, UdpSocket) {
    loop {
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        if let Ok(udp) = UdpSocket::bind(tcp.local_addr().unwrap()) {
            return (tcp, udp);
        }
    }
}

struct Relay(Child);

impl Drop for Relay {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Relay {
    fn signal(&self, name: &str) {
        let pid = self.0.id().to_string();
        assert!(Command::new("kill").args([name, &pid]).status().unwrap().success());
    }

    fn wait(&mut self) -> ExitStatus {
        let start = Instant::now();
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                return status;
            }
            assert!(start.elapsed() < LIMIT, "realm is still running");
            sleep(ms(5));
        }
    }

    /// The signal must save the totals and end the process at once, although a
    /// connection is still open.
    fn stop(mut self, name: &str) {
        self.signal(name);
        let start = Instant::now();
        assert_eq!(self.wait().code(), Some(0));
        assert!(start.elapsed() < ms(1000), "stopped after {:?}", start.elapsed());
    }
}

struct Setup {
    dir: PathBuf,
    listen: String,
    tcp: TcpListener,
    udp: UdpSocket,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl Setup {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("realm-stats-{}-{}", std::process::id(), name));
        fs::create_dir_all(&dir).unwrap();
        let (tcp, udp) = both();
        tcp.set_nonblocking(true).unwrap();
        udp.set_read_timeout(Some(LIMIT)).unwrap();
        Self {
            dir,
            listen: both().0.local_addr().unwrap().to_string(),
            tcp,
            udp,
        }
    }

    fn file(&self) -> PathBuf {
        self.dir.join("stats.json")
    }

    fn endpoint(&self, listen: &str, network: Value) -> Value {
        json!({ "listen": listen, "remote": self.tcp.local_addr().unwrap().to_string(), "network": network })
    }

    fn start_with(&self, file: Option<&Path>, endpoints: &[Value]) -> Relay {
        let mut conf = json!({ "network": { "use_udp": true }, "endpoints": endpoints });
        if let Some(file) = file {
            conf["stats"] = json!({ "file": file });
        }
        let path = self.dir.join("realm.json");
        fs::write(&path, conf.to_string()).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_realm"))
            .arg("-c")
            .arg(path)
            .env_remove(realm::ENV_CONFIG)
            .stdout(Stdio::null())
            .stderr(File::create(self.dir.join("stderr")).unwrap())
            .spawn()
            .unwrap();
        Relay(child)
    }

    fn start(&self) -> Relay {
        self.start_with(Some(&self.file()), &[self.endpoint(&self.listen, json!({}))])
    }

    /// Relay 1000 bytes up and 300 down. The totals of the last run are loaded
    /// before the first connection is accepted, so realm is up after this.
    fn tcp(&self) -> (TcpStream, TcpStream) {
        let start = Instant::now();
        let retry = |e: std::io::Error| {
            assert!(start.elapsed() < LIMIT, "{e}");
            sleep(ms(5));
        };
        let mut client = loop {
            match TcpStream::connect(&self.listen) {
                Ok(client) => break client,
                Err(e) => retry(e),
            }
        };
        client.write_all(&[7; 1000]).unwrap();
        let mut server = loop {
            match self.tcp.accept() {
                Ok((server, _)) => break server,
                Err(e) => retry(e),
            }
        };
        server.set_nonblocking(false).unwrap();
        for sock in [&client, &server] {
            sock.set_read_timeout(Some(LIMIT)).unwrap();
        }
        server.read_exact(&mut [0; 1000]).unwrap();
        server.write_all(&[7; 300]).unwrap();
        client.read_exact(&mut [0; 300]).unwrap();
        // the relay counts a byte right after the peer could read it
        sleep(ms(50));
        (client, server)
    }

    /// Relay 11 bytes up and 23 down.
    fn udp(&self) {
        let client = UdpSocket::bind("127.0.0.1:0").unwrap();
        client.set_read_timeout(Some(LIMIT)).unwrap();
        client.send_to(&[7; 11], &self.listen).unwrap();
        let mut buf = [0; 64];
        let (n, peer) = self.udp.recv_from(&mut buf).unwrap();
        assert_eq!(n, 11);
        self.udp.send_to(&[7; 23], peer).unwrap();
        assert_eq!(client.recv(&mut buf).unwrap(), 23);
        sleep(ms(50));
    }

    fn read(&self) -> Value {
        serde_json::from_slice(&fs::read(self.file()).unwrap()).unwrap()
    }

    fn stderr(&self) -> String {
        fs::read_to_string(self.dir.join("stderr")).unwrap()
    }
}

fn entry(tcp: (u64, u64), udp: (u64, u64)) -> Value {
    json!({ "tcp": { "up": tcp.0, "down": tcp.1 }, "udp": { "up": udp.0, "down": udp.1 } })
}

fn totals(listeners: &[(&str, Value)]) -> Value {
    let listeners: serde_json::Map<_, _> = listeners.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    json!({ "version": 1, "listeners": listeners })
}

#[test]
fn totals_survive_a_restart() {
    let setup = Setup::new("restart");
    let unused = both().0.local_addr().unwrap().to_string();
    for (run, signal) in [(1, "-TERM"), (2, "-INT")] {
        let relay = setup.start_with(
            Some(&setup.file()),
            &[
                setup.endpoint(&setup.listen, json!({})),
                setup.endpoint(&unused, json!({})),
            ],
        );
        let _open = setup.tcp();
        setup.udp();
        relay.stop(signal);
        let used = entry((run * 1000, run * 300), (run * 11, run * 23));
        assert_eq!(
            setup.read(),
            totals(&[(&setup.listen, used), (&unused, entry((0, 0), (0, 0)))])
        );
        assert_eq!(setup.stderr(), "");
    }
}

#[test]
fn two_endpoints_on_one_address_share_an_entry() {
    let setup = Setup::new("share");
    let relay = setup.start_with(
        Some(&setup.file()),
        &[
            setup.endpoint(&setup.listen, json!({ "use_udp": false })),
            setup.endpoint(&setup.listen, json!({ "no_tcp": true })),
        ],
    );
    let _open = setup.tcp();
    setup.udp();
    relay.stop("-TERM");
    assert_eq!(setup.read(), totals(&[(&setup.listen, entry((1000, 300), (11, 23)))]));
}

#[test]
fn an_old_file_is_continued() {
    let setup = Setup::new("old");
    let old = totals(&[
        ("192.0.2.1:1", entry((1, 2), (3, 4))),
        (&setup.listen, entry((5, 6), (7, 8))),
    ]);
    fs::write(setup.file(), old.to_string()).unwrap();
    // udp is off now: its total stays, an address that is gone does not
    let relay = setup.start_with(
        Some(&setup.file()),
        &[setup.endpoint(&setup.listen, json!({ "use_udp": false }))],
    );
    let _open = setup.tcp();
    relay.stop("-TERM");
    assert_eq!(setup.read(), totals(&[(&setup.listen, entry((1005, 306), (7, 8)))]));
}

#[test]
fn a_broken_file_is_set_aside() {
    let setup = Setup::new("broken");
    for broken in ["{", r#"{"version":2,"listeners":{}}"#] {
        fs::write(setup.file(), broken).unwrap();
        let relay = setup.start();
        let _open = setup.tcp();
        relay.stop("-TERM");
        assert_eq!(setup.read(), totals(&[(&setup.listen, entry((1000, 300), (0, 0)))]));
        assert_eq!(fs::read_to_string(setup.dir.join("stats.json.bad")).unwrap(), broken);
        assert!(setup.stderr().contains("counting from 0"), "{}", setup.stderr());
    }
}

#[test]
fn a_killed_process_leaves_a_whole_file() {
    let setup = Setup::new("killed");
    let relay = setup.start();
    let open = setup.tcp();
    relay.stop("-TERM");
    drop(open);
    let mut relay = setup.start();
    let _open = setup.tcp();
    relay.signal("-KILL");
    assert_eq!(relay.wait().signal(), Some(9));
    // the next save was still to come
    assert_eq!(setup.read(), totals(&[(&setup.listen, entry((1000, 300), (0, 0)))]));
}

#[test]
fn an_unwritable_path_does_not_stop_the_relay() {
    let mut setup = Setup::new("unwritable");
    let dir = setup.dir.clone();
    // a missing directory, and a path that is a directory itself
    for file in [dir.join("later/stats.json"), dir.join("taken")] {
        fs::create_dir_all(dir.join("taken")).unwrap();
        let relay = setup.start_with(Some(&file), &[setup.endpoint(&setup.listen, json!({}))]);
        let _open = setup.tcp();
        assert_eq!(
            setup.stderr().matches("failed to write").count(),
            1,
            "{}",
            setup.stderr()
        );
        assert!(dir.join("taken").is_dir());
        fs::create_dir_all(dir.join("later")).unwrap();
        fs::remove_dir(dir.join("taken")).unwrap();
        relay.stop("-TERM");
        assert_eq!(
            setup.stderr().matches("is written again").count(),
            1,
            "{}",
            setup.stderr()
        );
        let saved: Value = serde_json::from_slice(&fs::read(&file).unwrap()).unwrap();
        assert_eq!(saved, totals(&[(&setup.listen, entry((1000, 300), (0, 0)))]));
        let _ = fs::remove_file(&file);
        setup.listen = both().0.local_addr().unwrap().to_string();
    }
}

#[test]
fn a_failed_bind_leaves_the_file_alone() {
    let setup = Setup::new("bind");
    let _taken = TcpListener::bind(&setup.listen).unwrap();
    fs::write(setup.file(), "untouched").unwrap();
    assert_eq!(setup.start().wait().code(), Some(1));
    assert_eq!(fs::read_to_string(setup.file()).unwrap(), "untouched");
    for extension in ["tmp", "bad"] {
        let error = fs::metadata(setup.dir.join(format!("stats.json.{extension}"))).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotFound);
    }
}

#[test]
fn without_stats_a_signal_kills_as_before() {
    let setup = Setup::new("off");
    let mut relay = setup.start_with(None, &[setup.endpoint(&setup.listen, json!({}))]);
    let _open = setup.tcp();
    relay.signal("-TERM");
    assert_eq!(relay.wait().signal(), Some(15));
}
