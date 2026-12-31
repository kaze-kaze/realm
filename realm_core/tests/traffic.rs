use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::time::{Instant, sleep, timeout};

use realm_core::endpoint::{ConnectOpts, Endpoint, RemoteAddr};
use realm_core::traffic::{Flow, Traffic};
use realm_core::{tcp, udp};

fn endpoint(remote: SocketAddr, opts: ConnectOpts) -> (Endpoint, Traffic) {
    let traffic = Traffic::default();
    let endpoint = Endpoint {
        laddr: "127.0.0.1:0".parse().unwrap(),
        raddr: RemoteAddr::SocketAddr(remote),
        conn_opts: ConnectOpts {
            traffic: Some(traffic.clone()),
            ..opts
        },
        bind_opts: Default::default(),
        extra_raddrs: Vec::new(),
    };
    (endpoint, traffic)
}

fn tcp_relay(remote: SocketAddr, opts: ConnectOpts) -> (SocketAddr, Traffic) {
    let (endpoint, traffic) = endpoint(remote, opts);
    let lis = tcp::bind(&endpoint).unwrap();
    let addr = lis.local_addr().unwrap();
    tokio::spawn(tcp::run(lis, endpoint));
    (addr, traffic)
}

async fn tcp_pair(opts: ConnectOpts) -> (TcpStream, TcpStream, Traffic) {
    let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (relay, traffic) = tcp_relay(backend.local_addr().unwrap(), opts);
    let client = TcpStream::connect(relay).await.unwrap();
    let (server, _) = backend.accept().await.unwrap();
    (client, server, traffic)
}

async fn send(from: &mut TcpStream, to: &mut TcpStream, len: usize) {
    let mut buf = vec![0; len];
    let sent = vec![7; len];
    let (write, read) = tokio::join!(from.write_all(&sent), to.read_exact(&mut buf));
    write.unwrap();
    read.unwrap();
}

fn read(flow: &Flow) -> (u64, u64) {
    (flow.up.load(Relaxed), flow.down.load(Relaxed))
}

/// The peer can read the bytes before the relay has counted them.
async fn expect(flow: &Flow, want: (u64, u64)) {
    let deadline = Instant::now() + Duration::from_secs(1);
    while read(flow) != want && Instant::now() < deadline {
        sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(read(flow), want);
}

async fn limit(test: impl Future<Output = ()>) {
    timeout(Duration::from_secs(5), test).await.unwrap();
}

#[tokio::test]
async fn tcp_bytes_are_counted_while_the_connection_is_open() {
    limit(async {
        let (mut client, mut server, traffic) = tcp_pair(Default::default()).await;
        send(&mut client, &mut server, 1000).await;
        expect(&traffic.tcp, (1000, 0)).await;
        send(&mut server, &mut client, 300).await;
        expect(&traffic.tcp, (1000, 300)).await;
        send(&mut client, &mut server, 7).await;
        expect(&traffic.tcp, (1007, 300)).await;
        assert_eq!(read(&traffic.udp), (0, 0));
    })
    .await;
}

#[tokio::test]
async fn tcp_bytes_survive_a_reset() {
    limit(async {
        let (mut client, mut server, traffic) = tcp_pair(Default::default()).await;
        let (mut sent, mut received) = (0, 0);
        let mut buf = vec![0; 1 << 16];
        while received < 100_000 {
            tokio::select! {
                n = client.write(&[7; 5000]) => sent += n.unwrap(),
                n = server.read(&mut buf) => received += n.unwrap(),
            }
        }
        client.set_zero_linger().unwrap();
        drop(client);
        // With full buffers macOS can lose the reset, also without a relay in between.
        let quiet = Duration::from_millis(500);
        while let Ok(Ok(n @ 1..)) = timeout(quiet, server.read(&mut buf)).await {
            received += n;
        }
        let (up, down) = read(&traffic.tcp);
        assert!(
            (received..=sent).contains(&(up as usize)),
            "{received} <= {up} <= {sent}"
        );
        assert_eq!(down, 0);
    })
    .await;
}

#[tokio::test]
async fn connections_on_one_listener_add_up() {
    limit(async {
        let backend = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (relay, traffic) = tcp_relay(backend.local_addr().unwrap(), Default::default());
        tokio::spawn(async move {
            loop {
                let (mut server, _) = backend.accept().await.unwrap();
                tokio::spawn(async move {
                    server.read_exact(&mut [0; 5000]).await.unwrap();
                    server.write_all(&[7; 200]).await.unwrap();
                    server.read(&mut [0]).await
                });
            }
        });
        let clients = (0..20).map(|_| async {
            let mut client = TcpStream::connect(relay).await.unwrap();
            client.write_all(&[7; 5000]).await.unwrap();
            client.read_exact(&mut [0; 200]).await.unwrap();
        });
        futures::future::join_all(clients).await;
        expect(&traffic.tcp, (100_000, 4000)).await;
    })
    .await;
}

#[tokio::test]
async fn zero_half_close_keeps_the_other_direction() {
    limit(async {
        let (mut client, mut server, traffic) = tcp_pair(ConnectOpts {
            half_close_timeout: Some(0),
            ..Default::default()
        })
        .await;
        send(&mut server, &mut client, 3).await;
        client.shutdown().await.unwrap();
        assert_eq!(server.read(&mut [0]).await.unwrap(), 0);
        expect(&traffic.tcp, (0, 3)).await;
    })
    .await;
}

#[tokio::test]
async fn udp_bytes_are_counted_by_direction() {
    limit(async {
        let server = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (endpoint, traffic) = endpoint(server.local_addr().unwrap(), Default::default());
        let lis = udp::bind(&endpoint).unwrap();
        let relay = lis.local_addr().unwrap();
        tokio::spawn(udp::run(lis, endpoint));

        let client = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut buf = vec![0; 1 << 16];
        // beyond 1500 bytes a datagram takes a second buffer in the relay
        for (up, down) in [(11, 23), (1600, 4000)] {
            client.send_to(&vec![7; up], relay).await.unwrap();
            let (n, peer) = server.recv_from(&mut buf).await.unwrap();
            assert_eq!(n, up);
            server.send_to(&vec![7; down], peer).await.unwrap();
            assert_eq!(client.recv(&mut buf).await.unwrap(), down);
        }
        expect(&traffic.udp, (1611, 4023)).await;
        assert_eq!(read(&traffic.tcp), (0, 0));
    })
    .await;
}
