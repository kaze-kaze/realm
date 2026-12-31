use std::io::Result;
use std::time::Duration;
use futures::try_join;

use kaminari::{AsyncAccept, AsyncConnect, IOStream};
use kaminari::mix::{MixAccept, MixConnect};

use realm_io::{CopyBuffer, bidi_copy_buf_with_timeout, buf_size};

use crate::time::timeoutfut;
use crate::traffic::Flow;

pub async fn run_relay<S: IOStream>(
    src: S,
    dst: S,
    ac: &MixAccept,
    cc: &MixConnect,
    connect_timeout: usize,
    half_close_timeout: Option<Duration>,
    flow: Option<&Flow>,
) -> Result<()> {
    macro_rules! hs_relay {
        ($ac: expr, $cc: expr) => {
            handshake_and_relay(src, dst, $ac, $cc, connect_timeout, half_close_timeout, flow).await
        };
    }

    #[cfg(feature = "transport-boost")]
    {
        use MixConnect::*;
        if let Some(ac) = ac.as_plain() {
            return match cc {
                Plain(cc) => hs_relay!(ac, cc),
                Ws(cc) => hs_relay!(ac, cc),
                Tls(cc) => hs_relay!(ac, cc),
                Wss(cc) => hs_relay!(ac, cc),
            };
        }
    }

    #[cfg(feature = "transport-boost")]
    {
        use MixAccept::*;
        if let Some(cc) = cc.as_plain() {
            return match ac {
                Plain(ac) => hs_relay!(ac, cc),
                Ws(ac) => hs_relay!(ac, cc),
                Tls(ac) => hs_relay!(ac, cc),
                Wss(ac) => hs_relay!(ac, cc),
            };
        }
    }

    hs_relay!(ac, cc)
}

async fn handshake_and_relay<S, AC, CC>(
    src: S,
    dst: S,
    ac: &AC,
    cc: &CC,
    connect_timeout: usize,
    half_close_timeout: Option<Duration>,
    flow: Option<&Flow>,
) -> Result<()>
where
    S: IOStream,
    AC: AsyncAccept<S>,
    CC: AsyncConnect<S>,
{
    let mut buf1 = vec![0; buf_size()];
    let mut buf2 = vec![0; buf_size()];

    let handshake = async { try_join!(ac.accept(src, &mut buf1), cc.connect(dst, &mut buf2)) };
    let (mut src, mut dst) = timeoutfut(handshake, connect_timeout).await??;

    let buf1 = CopyBuffer::new(buf1).with_counter(flow.map(|f| f.up.clone()));
    let buf2 = CopyBuffer::new(buf2).with_counter(flow.map(|f| f.down.clone()));

    bidi_copy_buf_with_timeout(&mut src, &mut dst, buf1, buf2, half_close_timeout)
        .await
        .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use kaminari::mix::{MixClientConf, MixServerConf};
    use kaminari::opt::get_ws_conf;
    use tokio::io::duplex;
    use tokio::time::{Instant, timeout};

    #[tokio::test(start_paused = true)]
    async fn stalled_websocket_handshake_uses_tcp_timeout() {
        let ac = MixAccept::new(MixServerConf {
            ws: get_ws_conf("ws;host=localhost;path=/"),
            tls: None,
        });
        let cc = MixConnect::new(MixClientConf { ws: None, tls: None });
        assert!(matches!(ac, MixAccept::Ws(_)));

        let (_client, src) = duplex(64);
        let (_server, dst) = duplex(64);
        let start = Instant::now();
        let err = timeout(Duration::from_secs(2), run_relay(src, dst, &ac, &cc, 1, None, None))
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(start.elapsed() >= Duration::from_secs(1));

        let (_client, src) = duplex(64);
        let (_server, dst) = duplex(64);
        assert!(
            timeout(Duration::from_secs(2), run_relay(src, dst, &ac, &cc, 0, None, None))
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn ws_counts_the_payload_only() {
        use std::sync::atomic::Ordering::Relaxed;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let ws = || get_ws_conf("ws;host=localhost;path=/");
        let plain_in = MixAccept::new(MixServerConf { ws: None, tls: None });
        let ws_out = MixConnect::new(MixClientConf { ws: ws(), tls: None });
        let ws_in = MixAccept::new(MixServerConf { ws: ws(), tls: None });
        let plain_out = MixConnect::new(MixClientConf { ws: None, tls: None });

        let (mut client, a) = duplex(4096);
        let (b, c) = duplex(4096);
        let (d, mut server) = duplex(4096);
        let flows = [Flow::default(), Flow::default()];
        let exchange = async {
            client.write_all(&[7; 1000]).await.unwrap();
            server.read_exact(&mut [0; 1000]).await.unwrap();
            server.write_all(&[7; 300]).await.unwrap();
            client.read_exact(&mut [0; 300]).await.unwrap();
        };
        let relays = async {
            tokio::join!(
                run_relay(a, b, &plain_in, &ws_out, 1, None, Some(&flows[0])),
                run_relay(c, d, &ws_in, &plain_out, 1, None, Some(&flows[1])),
            )
        };
        tokio::select! {
            _ = relays => panic!("a relay ended early"),
            done = timeout(Duration::from_secs(2), exchange) => done.unwrap(),
        }
        for flow in flows {
            assert_eq!((flow.up.load(Relaxed), flow.down.load(Relaxed)), (1000, 300));
        }
    }
}
