//! Bidirectional stream copy with a **shared** idle timeout.
//!
//! Plain `tokio::io::copy_bidirectional` half-closes one write side on EOF and
//! then waits forever for the peer FIN. Relays that talk to push endpoints
//! (or any peer that never FINs) leave sockets in `FIN-WAIT-2` / `CLOSE-WAIT`
//! until the process hits `EMFILE`.
//!
//! A shared idle clock bounds that residue without killing long unidirectional
//! downloads: progress on either direction refreshes the clock.

use std::{
    io,
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::time::{Instant, timeout};

/// Default idle for SOCKS5 / TCP proxy / port-forward TCP relays.
pub(crate) const DEFAULT_RELAY_IDLE_TIMEOUT: Duration = Duration::from_secs(120);

struct TransferIdleClock {
    start: Instant,
    last_activity_ms: AtomicU64,
}

impl TransferIdleClock {
    fn new() -> Self {
        Self {
            start: Instant::now(),
            last_activity_ms: AtomicU64::new(0),
        }
    }

    fn now_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    fn touch(&self) {
        self.last_activity_ms
            .store(self.now_ms(), Ordering::Release);
    }

    fn idle_ms(&self) -> u64 {
        self.now_ms()
            .saturating_sub(self.last_activity_ms.load(Ordering::Acquire))
    }
}

async fn copy_one_direction_shared_idle<R, W>(
    reader: &mut R,
    writer: &mut W,
    clock: &TransferIdleClock,
    idle: Duration,
) -> io::Result<u64>
where
    R: AsyncRead + Unpin + ?Sized,
    W: AsyncWrite + Unpin + ?Sized,
{
    let idle_ms = idle.as_millis() as u64;
    let mut buf = vec![0u8; 16 * 1024];
    let mut total = 0u64;
    loop {
        // Slice the wait so the sibling direction can refresh shared activity.
        let wait = Duration::from_millis(idle_ms.saturating_sub(clock.idle_ms()).max(1));
        match timeout(wait, reader.read(&mut buf)).await {
            Ok(Ok(0)) => break,
            Ok(Ok(n)) => {
                clock.touch();
                writer.write_all(&buf[..n]).await?;
                total += n as u64;
            }
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                if clock.idle_ms() >= idle_ms {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "relay transfer idle timeout",
                    ));
                }
            }
        }
    }
    match writer.shutdown().await {
        Ok(()) => {}
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::NotConnected
                    | io::ErrorKind::BrokenPipe
                    | io::ErrorKind::ConnectionReset
            ) => {}
        Err(e) => return Err(e),
    }
    // Half-close counts as activity so the remaining direction still gets a
    // full idle window to drain or FIN.
    clock.touch();
    Ok(total)
}

/// Copy both directions until EOF or shared idle timeout.
pub(crate) async fn copy_bidirectional_with_idle<A, B>(
    a: &mut A,
    b: &mut B,
    idle: Duration,
) -> io::Result<(u64, u64)>
where
    A: AsyncRead + AsyncWrite + Unpin + ?Sized,
    B: AsyncRead + AsyncWrite + Unpin + ?Sized,
{
    let clock = TransferIdleClock::new();
    let (mut a_reader, mut a_writer) = tokio::io::split(a);
    let (mut b_reader, mut b_writer) = tokio::io::split(b);
    tokio::try_join!(
        copy_one_direction_shared_idle(&mut a_reader, &mut b_writer, &clock, idle),
        copy_one_direction_shared_idle(&mut b_reader, &mut a_writer, &clock, idle),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt;

    #[tokio::test(start_paused = true)]
    async fn idle_timeout_ends_relay_when_remote_never_fins() {
        let (mut client, mut client_peer) = tokio::io::duplex(64);
        let (_remote_app, mut outbound) = tokio::io::duplex(64);

        let relay = tokio::spawn(async move {
            copy_bidirectional_with_idle(&mut client_peer, &mut outbound, Duration::from_secs(5))
                .await
        });

        client.write_all(b"hi").await.unwrap();
        client.shutdown().await.unwrap();
        drop(client);

        let result = tokio::time::timeout(Duration::from_secs(6), relay)
            .await
            .expect("relay must finish after idle")
            .expect("relay task");
        let err = result.expect_err("idle silence must time out");
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    #[tokio::test(start_paused = true)]
    async fn active_unidirectional_download_does_not_trip_idle() {
        let (mut client, mut client_peer) = tokio::io::duplex(256);
        let (mut remote_app, mut outbound) = tokio::io::duplex(256);

        let relay = tokio::spawn(async move {
            copy_bidirectional_with_idle(&mut client_peer, &mut outbound, Duration::from_secs(5))
                .await
        });

        for round in 0..4u8 {
            remote_app.write_all(&[round; 8]).await.unwrap();
            let mut buf = [0u8; 8];
            tokio::io::AsyncReadExt::read_exact(&mut client, &mut buf)
                .await
                .unwrap();
            assert_eq!(buf, [round; 8]);
            tokio::time::advance(Duration::from_secs(3)).await;
        }

        assert!(
            !relay.is_finished(),
            "unidirectional download must outlive per-leg silence"
        );

        drop(client);
        drop(remote_app);
        let _ = tokio::time::timeout(Duration::from_secs(1), relay).await;
    }
}
