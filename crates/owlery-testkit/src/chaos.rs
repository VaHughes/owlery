// SPDX-License-Identifier: GPL-3.0-or-later

//! A TCP proxy that can cut a live connection on demand.
//!
//! Owlery's headline reliability claim is that a transfer survives losing its
//! connection and resumes mid-file. There is no way to test that against a server
//! that stays up, and the blunt alternatives are worse: restarting sshd is racy
//! and takes every other test's connection with it, and `ss -K` or firewall rules
//! need root, which a test suite should never need.
//!
//! So: point ssh at this instead of the real port. It forwards everything, counts
//! the bytes flowing back from the server, and drops both sockets the moment it is
//! told to — which to ssh is indistinguishable from the network going away.
//!
//! It can also forward *slowly*, which is the other thing a loopback rig cannot
//! do for itself: anything measured in bytes per second is untestable against a
//! server on the same machine, because the whole file arrives before there is a
//! second to divide by.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// A running proxy. Point ssh at [`Chaos::addr`]; call [`Chaos::cut`] to kill
/// whatever is flowing through it.
pub struct Chaos {
    addr: SocketAddr,
    state: Arc<State>,
}

struct State {
    /// Bytes forwarded server -> client. That direction is the payload during a
    /// download, so it is the one worth triggering on.
    downstream: AtomicU64,
    cut: AtomicBool,
    /// Cut automatically once this many downstream bytes have passed. Zero means
    /// never — cutting at a byte count is far more repeatable than cutting after
    /// a sleep, which races the transfer on a fast loopback.
    cut_at: AtomicU64,
    /// Forward the payload direction no faster than this many bytes per second.
    /// Zero means as fast as it will go.
    limit: AtomicU64,
    /// Wakes the copy loops the instant a cut is asked for.
    ///
    /// Without this the loops only notice between reads, so cutting an idle
    /// connection would hang instead of dropping it — a stall and a drop are
    /// different failures, and a fixture that confuses them teaches the tests
    /// built on it the wrong lesson.
    cut_now: tokio::sync::Notify,
}

impl Chaos {
    /// Start forwarding to `upstream` on an ephemeral loopback port.
    pub async fn start(upstream: SocketAddr) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let addr = listener.local_addr()?;
        let state = Arc::new(State {
            downstream: AtomicU64::new(0),
            cut: AtomicBool::new(false),
            cut_at: AtomicU64::new(0),
            limit: AtomicU64::new(0),
            cut_now: tokio::sync::Notify::new(),
        });

        let accept_state = Arc::clone(&state);
        tokio::spawn(async move {
            while let Ok((client, _)) = listener.accept().await {
                let st = Arc::clone(&accept_state);
                tokio::spawn(async move {
                    if let Ok(server) = TcpStream::connect(upstream).await {
                        let _ = pump(client, server, st).await;
                    }
                });
            }
        });

        Ok(Self { addr, state })
    }

    /// Where to point ssh.
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// Kill every connection now, and refuse to carry any more.
    pub fn cut(&self) {
        self.state.cut.store(true, Ordering::SeqCst);
        self.state.cut_now.notify_waiters();
    }

    /// Kill connections once `n` bytes have flowed back from the server.
    ///
    /// Triggering on payload rather than on elapsed time is what makes the
    /// mid-file case reproducible: on loopback a small file finishes in
    /// milliseconds, so any sleep either cuts before the transfer starts or after
    /// it has already finished.
    pub fn cut_after_downstream_bytes(&self, n: u64) {
        self.state.cut_at.store(n, Ordering::SeqCst);
    }

    /// Forward server -> client at no more than `bytes_per_second`.
    ///
    /// Only that direction, because it is the one carrying a download's payload
    /// — pacing the other way would throttle the requests as well and make the
    /// resulting speed a property of the round trip rather than of the transfer.
    ///
    /// Paced by sleeping for as long as each forwarded chunk *should* have
    /// taken, which is coarse — a chunk arrives all at once and then nothing
    /// happens for a while — and coarse is fine here. What a test built on this
    /// needs is that a transfer takes a knowable number of seconds instead of
    /// finishing before the first measurement; it is not a traffic shaper and
    /// nothing should assert on its jitter.
    pub fn throttle(&self, bytes_per_second: u64) {
        self.state.limit.store(bytes_per_second, Ordering::SeqCst);
    }

    /// Let connections through again. Existing ones stay dead — this is what a
    /// server coming back looks like, which is exactly the case a retry has to
    /// handle.
    pub fn heal(&self) {
        self.state.cut.store(false, Ordering::SeqCst);
        self.state.cut_at.store(0, Ordering::SeqCst);
    }

    /// Bytes forwarded server -> client since start.
    pub fn downstream_bytes(&self) -> u64 {
        self.state.downstream.load(Ordering::SeqCst)
    }

    pub fn was_cut(&self) -> bool {
        self.state.cut.load(Ordering::SeqCst)
    }
}

/// Copy in both directions until one side ends or the cut flag trips.
///
/// Hand-rolled rather than `copy_bidirectional` because that offers no way to
/// abandon a copy part-way, and abandoning it part-way is the entire point.
/// Returning drops both sockets, which the peer sees as a reset.
async fn pump(client: TcpStream, server: TcpStream, st: Arc<State>) -> io::Result<()> {
    let (mut cr, mut cw) = client.into_split();
    let (mut sr, mut sw) = server.into_split();

    let up_state = Arc::clone(&st);
    let up = tokio::spawn(async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            // Register for the wake-up BEFORE testing the flag. The other order
            // races: a cut landing in between would be missed and the loop would
            // block in read() until traffic happened to arrive.
            let woken = up_state.cut_now.notified();
            if up_state.cut.load(Ordering::SeqCst) {
                return;
            }
            let n = tokio::select! {
                r = cr.read(&mut buf) => match r {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                },
                _ = woken => return,
            };
            if sw.write_all(&buf[..n]).await.is_err() {
                return;
            }
        }
    });

    let down_state = Arc::clone(&st);
    let down = tokio::spawn(async move {
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let woken = down_state.cut_now.notified();
            if down_state.cut.load(Ordering::SeqCst) {
                return;
            }
            let n = tokio::select! {
                r = sr.read(&mut buf) => match r {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                },
                _ = woken => return,
            };
            // Paced *before* the write, not after. Sleeping afterwards delivers
            // the whole chunk at wire speed and then idles, so a reader that has
            // what it wanted never waits at all — the throttle would be
            // invisible to exactly the thing it exists to slow down.
            let limit = down_state.limit.load(Ordering::SeqCst);
            if limit > 0 {
                let pause = std::time::Duration::from_secs_f64(n as f64 / limit as f64);
                tokio::select! {
                    () = tokio::time::sleep(pause) => {}
                    () = down_state.cut_now.notified() => return,
                }
            }
            if cw.write_all(&buf[..n]).await.is_err() {
                return;
            }
            let total = down_state.downstream.fetch_add(n as u64, Ordering::SeqCst) + n as u64;
            let at = down_state.cut_at.load(Ordering::SeqCst);
            if at > 0 && total >= at {
                down_state.cut.store(true, Ordering::SeqCst);
                down_state.cut_now.notify_waiters();
                return;
            }
        }
    });

    // Whichever direction ends first, tear the other down too: a half-open
    // connection is not what a dropped network looks like.
    tokio::select! {
        _ = up => {}
        _ = down => {}
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener as StdListener;

    /// A fixture that silently failed to forward, or silently failed to cut,
    /// would make every test built on it meaningless — passing for the wrong
    /// reason. So the proxy gets its own tests against a trivial echo server.
    async fn echo_server() -> SocketAddr {
        let l = StdListener::bind(("127.0.0.1", 0)).await.unwrap();
        let addr = l.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut s, _)) = l.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    while let Ok(n) = s.read(&mut buf).await {
                        if n == 0 || s.write_all(&buf[..n]).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn it_forwards_when_it_is_not_cutting() {
        let up = echo_server().await;
        let chaos = Chaos::start(up).await.unwrap();
        let mut c = TcpStream::connect(chaos.addr()).await.unwrap();
        c.write_all(b"hello").await.unwrap();
        let mut buf = [0u8; 5];
        c.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"hello");
        assert!(
            chaos.downstream_bytes() >= 5,
            "it should count what it forwards"
        );
    }

    #[tokio::test]
    async fn it_drops_the_connection_once_cut() {
        let up = echo_server().await;
        let chaos = Chaos::start(up).await.unwrap();
        let mut c = TcpStream::connect(chaos.addr()).await.unwrap();
        c.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        c.read_exact(&mut buf).await.unwrap();

        chaos.cut();
        // The peer must see the connection end, not hang: a read returns 0 or
        // errors. A fixture that merely stopped forwarding would look like a
        // stall, which is a different failure from a drop.
        let mut sink = [0u8; 16];
        let _ = c.write_all(b"anyone there").await;
        let r = tokio::time::timeout(std::time::Duration::from_secs(5), c.read(&mut sink)).await;
        match r {
            Ok(Ok(0)) | Ok(Err(_)) => {}
            other => panic!("expected the connection to be gone, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn it_forwards_slowly_when_throttled() {
        let up = echo_server().await;
        let chaos = Chaos::start(up).await.unwrap();
        // 10 KB at 10 KB/s is a second's worth of pacing.
        chaos.throttle(10_000);
        let mut c = TcpStream::connect(chaos.addr()).await.unwrap();

        let started = std::time::Instant::now();
        c.write_all(&vec![b'x'; 10_000]).await.unwrap();
        let mut got = 0usize;
        let mut buf = vec![0u8; 4096];
        while got < 10_000 {
            match c.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => got += n,
            }
        }
        assert_eq!(got, 10_000, "throttling must still deliver everything");
        // Most of the nominal second, with slack for chunking: a fixture that
        // silently failed to throttle would make the speed test built on it pass
        // for the wrong reason, which is why this is asserted rather than
        // assumed.
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(800),
            "10 KB through a 10 KB/s pipe arrived in {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn it_cuts_at_a_byte_threshold() {
        let up = echo_server().await;
        let chaos = Chaos::start(up).await.unwrap();
        chaos.cut_after_downstream_bytes(1000);
        let mut c = TcpStream::connect(chaos.addr()).await.unwrap();

        // Push until the proxy gives up on us.
        let blob = vec![b'x'; 256];
        let mut got = 0usize;
        let mut buf = vec![0u8; 4096];
        for _ in 0..200 {
            if c.write_all(&blob).await.is_err() {
                break;
            }
            match tokio::time::timeout(std::time::Duration::from_millis(500), c.read(&mut buf))
                .await
            {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => break,
                Ok(Ok(n)) => got += n,
            }
        }
        assert!(chaos.was_cut(), "the threshold should have tripped the cut");
        assert!(
            got >= 1000,
            "should have delivered the threshold before cutting, got {got}"
        );
    }
}
