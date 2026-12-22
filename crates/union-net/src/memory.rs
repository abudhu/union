//! Private, point-to-point Quinn path. Addresses are labels, never bound or resolved.
use std::{
    collections::VecDeque,
    io::{self, IoSliceMut},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    pin::Pin,
    sync::{Arc, Mutex},
    task::{Context, Poll, Waker},
    time::Duration,
};

use quinn::{
    AsyncUdpSocket, Endpoint, TokioRuntime, UdpPoller,
    udp::{RecvMeta, Transmit},
};
use tokio::{
    sync::{Notify, futures::OwnedNotified},
    time::{Instant, Sleep, sleep_until},
};

use super::{PairedListener, configure_view_server, server_config};
use crate::{EnrolledPeer, Identity, IdentityError, ListenerBindError, PeerCertificate, Role};

pub(crate) const HOST: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 1), 1111);
const CLIENT: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(192, 0, 2, 2), 2222);

pub(crate) fn identity(role: Role) -> Result<(Identity, EnrolledPeer), IdentityError> {
    let id = Identity::generate(role)?;
    let peer = id.public_peer();
    // The original in-memory identity, not a network candidate, supplies the pin.
    let pin = PeerCertificate::from_der(role, peer.der())?.confirm(peer.fingerprint())?;
    Ok((id, pin))
}

#[cfg(test)]
pub(crate) fn endpoints(
    identity: &Identity,
    pin: &EnrolledPeer,
    delay: Duration,
) -> Result<(PairedListener, Endpoint), ListenerBindError> {
    endpoints_with_alpn(identity, pin, delay, super::UNION_ALPN)
}

pub(crate) fn endpoints_with_alpn(
    identity: &Identity,
    pin: &EnrolledPeer,
    delay: Duration,
    alpn: &[u8],
) -> Result<(PairedListener, Endpoint), ListenerBindError> {
    let mut server = server_config(identity, pin, alpn)?;
    configure_view_server(&mut server, alpn);
    let (host, client) = paths(delay);
    let runtime = Arc::new(TokioRuntime);
    let host = Endpoint::new_with_abstract_socket(
        Default::default(),
        Some(server),
        host,
        runtime.clone(),
    )?;
    let client = Endpoint::new_with_abstract_socket(Default::default(), None, client, runtime)?;
    let listener = PairedListener {
        endpoint: host,
        expected_source: Some(*CLIENT.ip()),
        tap_source: None,
    };
    Ok((listener, client))
}

fn paths(delay: Duration) -> (Arc<Path>, Arc<Path>) {
    let host = Arc::new(Mutex::new(Queue::default()));
    let client = Arc::new(Mutex::new(Queue::default()));
    let path = |at, from, rx, tx| {
        Arc::new(Path {
            at: SocketAddr::V4(at),
            from: SocketAddr::V4(from),
            rx,
            tx,
            delay,
        })
    };
    (
        path(HOST, CLIENT, host.clone(), client.clone()),
        path(CLIENT, HOST, client, host),
    )
}

#[derive(Debug)]
struct Path {
    at: SocketAddr,
    from: SocketAddr,
    rx: Arc<Mutex<Queue>>,
    tx: Arc<Mutex<Queue>>,
    delay: Duration,
}

// One bounded FIFO per direction, each entry a single Quinn datagram.
// Smaller than an interactive stream grant: exercise socket backpressure too.
const MAX_PACKETS: usize = 256;

#[derive(Debug, Default)]
struct Queue {
    packets: VecDeque<(Instant, Box<[u8]>)>,
    ready: Option<Pin<Box<Sleep>>>,
    empty: Option<Waker>,
    space: Option<Arc<Notify>>,
}

#[derive(Debug)]
struct Writable {
    tx: Arc<Mutex<Queue>>,
    waiting: Option<Pin<Box<OwnedNotified>>>,
}

impl UdpPoller for Writable {
    fn poll_writable(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        loop {
            if let Some(waiting) = &mut self.waiting {
                std::task::ready!(waiting.as_mut().poll(cx));
                self.waiting = None;
            }
            let mut tx = self.tx.lock().unwrap();
            if tx.packets.len() < MAX_PACKETS {
                return Poll::Ready(Ok(()));
            }
            // Register under the queue lock so a dequeue cannot race the
            // subscription. Each Quinn poller owns its own cancellable wait.
            let wait = tx.space.get_or_insert_default().clone().notified_owned();
            drop(tx);
            self.waiting = Some(Box::pin(wait));
        }
    }
}

impl AsyncUdpSocket for Path {
    fn local_addr(&self) -> io::Result<SocketAddr> {
        Ok(self.at)
    }
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(Writable {
            tx: self.tx.clone(),
            waiting: None,
        })
    }
    fn try_send(&self, packet: &Transmit<'_>) -> io::Result<()> {
        assert_eq!(packet.destination, self.from);
        assert!(packet.segment_size.is_none());
        let mut tx = self.tx.lock().unwrap();
        if tx.packets.len() == MAX_PACKETS {
            return Err(io::ErrorKind::WouldBlock.into());
        }
        tx.packets
            .push_back((Instant::now() + self.delay, packet.contents.into()));
        let wake = tx.empty.take();
        drop(tx);
        if let Some(waker) = wake {
            waker.wake();
        }
        Ok(())
    }
    fn poll_recv(
        &self,
        cx: &mut Context<'_>,
        bufs: &mut [IoSliceMut<'_>],
        meta: &mut [RecvMeta],
    ) -> Poll<io::Result<usize>> {
        let mut rx = self.rx.lock().unwrap();
        let mut count = 0;
        for (buf, info) in bufs.iter_mut().zip(meta) {
            let Some(&(arrival, _)) = rx.packets.front() else {
                rx.empty = Some(cx.waker().clone());
                break;
            };
            if Instant::now() < arrival {
                let timer = rx
                    .ready
                    .get_or_insert_with(|| Box::pin(sleep_until(arrival)));
                if timer.as_mut().poll(cx).is_pending() {
                    break;
                }
            }
            rx.ready = None;
            let (_, data) = rx.packets.pop_front().unwrap();
            let len = data.len();
            buf[..len].copy_from_slice(&data);
            *info = RecvMeta {
                addr: self.from,
                len,
                stride: len,
                ..Default::default()
            };
            count += 1;
        }
        if count == 0 {
            Poll::Pending
        } else {
            let space = rx.space.take();
            drop(rx);
            if let Some(space) = space {
                space.notify_waiters();
            }
            Poll::Ready(Ok(count))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::poll_fn;

    #[tokio::test(start_paused = true)]
    async fn each_peer_refuses_a_different_ephemeral_leaf_in_the_expected_role() {
        for wrong in [Role::Client, Role::Host] {
            let (host, host_pin) = identity(Role::Host).unwrap();
            let (client, client_pin) = identity(Role::Client).unwrap();
            let (_, other) = identity(wrong).unwrap();
            let (host_pin, client_pin) = match wrong {
                Role::Client => (host_pin, other),
                Role::Host => (other, client_pin),
            };
            let (listener, endpoint) = endpoints(&host, &client_pin, Duration::ZERO).unwrap();
            let mut tls = crate::client_config(&client, &host_pin).unwrap();
            tls.transport_config(crate::tls::view_transport(Role::Client, crate::UNION_ALPN));
            let dial = endpoint
                .connect_with(tls, HOST.into(), Role::Host.dns_name())
                .unwrap();
            let (accepted, connected) = tokio::join!(listener.accept(), dial);
            let verifying_side = match wrong {
                Role::Client => accepted.unwrap(),
                Role::Host => connected,
            };
            assert!(matches!(
                verifying_side,
                Err(quinn::ConnectionError::TransportError(_))
            ));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_peer_backpressures_then_wakes_without_losing_datagrams() {
        let (sender, peer) = paths(Duration::ZERO);
        let send = |number: u16| {
            sender.try_send(&Transmit {
                destination: peer.at,
                contents: &number.to_be_bytes(),
                ecn: None,
                segment_size: None,
                src_ip: None,
            })
        };
        let blocked = (0..=1024)
            .find(|&n| match send(n) {
                Ok(()) => false,
                Err(e) => {
                    assert_eq!(e.kind(), io::ErrorKind::WouldBlock);
                    true
                }
            })
            .expect("path must bound outstanding packets");
        let mut poller = sender.clone().create_io_poller();
        let write = async {
            poll_fn(|cx| poller.as_mut().poll_writable(cx))
                .await
                .unwrap();
            send(blocked).unwrap();
        };
        let read = async {
            for n in 0..=blocked {
                let mut bytes = [0; 2];
                let mut meta = [RecvMeta::default()];
                let count =
                    poll_fn(|cx| peer.poll_recv(cx, &mut [IoSliceMut::new(&mut bytes)], &mut meta))
                        .await
                        .unwrap();
                assert_eq!(count, 1);
                assert_eq!(meta[0].len, 2);
                assert_eq!(u16::from_be_bytes(bytes), n);
            }
        };
        tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(biased; write, read);
        })
        .await
        .unwrap();
    }
}
