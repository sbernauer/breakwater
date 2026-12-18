//! Accepts the bands the other workers send this worker to merge.

use std::{
    collections::HashMap,
    convert::Infallible,
    io,
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::Duration,
};

use breakwater::statistics::{BandSenderInformation, ReceivedBands};
use breakwater_parser::{TimeTrackingPixel, get_current_ns_since_unix_epoch};
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::sleep,
};
use tracing::{debug, warn};
use uuid::Uuid;

use crate::{
    band::{BandInbox, ReceivedBand},
    metrics::{BandRecorder, WorkerMetrics},
    protocol::{self, ACCEPT_ERROR_BACKOFF, Connection, WorkerConfig, WorkerData},
};

/// The bands each sender sent this worker, for the web UI's network map. The counters are
/// cumulative, the web UI computes the rates.
///
/// A sender's counters stay while it has a connection open: after a band map change, its new
/// connection can open before its old one has closed.
#[derive(Default)]
pub struct ReceivedBandCounters {
    senders: Mutex<HashMap<Uuid, SenderCounters>>,
}

struct SenderCounters {
    connections: usize,
    information: BandSenderInformation,
}

impl ReceivedBandCounters {
    /// Counts a new connection from `sender`. Call [`Self::disconnect`] when it closes.
    fn connect(&self, sender: Uuid) {
        self.senders
            .lock()
            .expect("band counters lock poisoned")
            .entry(sender)
            .or_insert_with(|| SenderCounters {
                connections: 0,
                information: BandSenderInformation {
                    id: sender.to_string(),
                    connected_since_ns: get_current_ns_since_unix_epoch(),
                    bands: 0,
                    bytes: 0,
                    recv_ns: 0,
                    latency_ns: 0,
                },
            })
            .connections += 1;
    }

    fn record(&self, sender: Uuid, recv_duration: Duration, latency: Duration, bytes: u64) {
        if let Some(counters) = self
            .senders
            .lock()
            .expect("band counters lock poisoned")
            .get_mut(&sender)
        {
            let information = &mut counters.information;
            information.bands += 1;
            information.bytes += bytes;
            information.recv_ns = information
                .recv_ns
                .saturating_add(recv_duration.as_nanos() as u64);
            information.latency_ns = information
                .latency_ns
                .saturating_add(latency.as_nanos() as u64);
        }
    }

    /// Notes that a connection from `sender` closed. Once none is left, drops its counters.
    fn disconnect(&self, sender: Uuid) {
        let mut senders = self.senders.lock().expect("band counters lock poisoned");
        if let Some(counters) = senders.get_mut(&sender) {
            counters.connections -= 1;
            if counters.connections == 0 {
                senders.remove(&sender);
            }
        }
    }

    pub fn snapshot(&self) -> ReceivedBands {
        let senders = self.senders.lock().expect("band counters lock poisoned");
        ReceivedBands {
            timestamp_ns: get_current_ns_since_unix_epoch(),
            senders: senders
                .values()
                .map(|counters| counters.information.clone())
                .collect(),
        }
    }
}

/// Accepts band connections forever and keeps the newest band of each in `inbox`, from which the
/// push loop merges this worker's band. Without a listener (a merge weight of 0) it just waits
/// forever. The connections belong to this future, so dropping it closes them all. Never returns.
///
/// Connections are keyed by their peer address rather than the sender's id: after a band map
/// change, a sender's new connection may arrive before its old one is seen closing, and both may
/// deliver bands meanwhile, as merging is last-write-wins.
pub async fn accept_bands(
    listener: Option<TcpListener>,
    config: WorkerConfig,
    inbox: Arc<BandInbox<SocketAddr>>,
    counters: Arc<ReceivedBandCounters>,
    metrics: Arc<WorkerMetrics>,
) {
    let Some(listener) = listener else {
        return std::future::pending().await;
    };
    let mut connections = JoinSet::new();

    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                warn!(%error, "Failed to accept band connection; retrying");
                sleep(ACCEPT_ERROR_BACKOFF).await;
                continue;
            }
        };

        // The JoinSet keeps finished tasks until they are joined, so reap them here.
        while connections.try_join_next().is_some() {}

        let inbox = inbox.clone();
        let counters = counters.clone();
        let metrics = metrics.clone();
        connections.spawn(async move {
            match receive_bands(stream, peer, config, &inbox, &counters, &metrics).await {
                // The read loop only ever returns on error; a clean disconnect shows up as EOF.
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                    debug!(%peer, "Band connection closed");
                }
                Err(error) => warn!(%peer, %error, "Band connection error"),
            }
        });
    }
}

/// Reads the sender's hello, then keeps its newest band in `inbox` until the connection fails.
async fn receive_bands(
    stream: TcpStream,
    peer: SocketAddr,
    config: WorkerConfig,
    inbox: &BandInbox<SocketAddr>,
    counters: &ReceivedBandCounters,
    metrics: &WorkerMetrics,
) -> io::Result<Infallible> {
    let (mut connection, sender_id) = protocol::accept_band(stream).await?;
    let Some(registration) = Registration::new(peer, sender_id, inbox, counters, metrics) else {
        return Err(io::Error::other(format!(
            "a band connection from {peer} is already open"
        )));
    };
    debug!(%peer, %sender_id, "Band sender connected");

    receive_into_inbox(&mut connection, config, &registration).await
}

/// A band connection, registered with everything that tracks it. Dropping it deregisters it, also
/// when the session ends and aborts the connection's task.
struct Registration<'a> {
    peer: SocketAddr,
    sender_id: Uuid,
    recorder: BandRecorder,
    inbox: &'a BandInbox<SocketAddr>,
    counters: &'a ReceivedBandCounters,
    metrics: &'a WorkerMetrics,
}

impl<'a> Registration<'a> {
    /// Returns `None` if a connection from `peer` is already registered.
    fn new(
        peer: SocketAddr,
        sender_id: Uuid,
        inbox: &'a BandInbox<SocketAddr>,
        counters: &'a ReceivedBandCounters,
        metrics: &'a WorkerMetrics,
    ) -> Option<Self> {
        if !inbox.register(peer) {
            return None;
        }
        counters.connect(sender_id);
        Some(Self {
            peer,
            sender_id,
            recorder: metrics.bands.recorder(sender_id),
            inbox,
            counters,
            metrics,
        })
    }

    fn record(&self, recv_duration: Duration, latency: Duration, bytes: u64) {
        self.recorder.observe_band(recv_duration, latency, bytes);
        self.counters
            .record(self.sender_id, recv_duration, latency, bytes);
    }
}

impl Drop for Registration<'_> {
    fn drop(&mut self) {
        self.metrics.bands.forget(self.sender_id);
        self.counters.disconnect(self.sender_id);
        self.inbox.deregister(&self.peer);
    }
}

async fn receive_into_inbox(
    connection: &mut Connection<TcpStream>,
    config: WorkerConfig,
    registration: &Registration<'_>,
) -> io::Result<Infallible> {
    let inbox = registration.inbox;
    let mut buffer = inbox.take_buffer();
    loop {
        match connection.recv_worker_data(config, &mut buffer).await? {
            WorkerData::Band {
                pixels,
                recv_duration,
                latency,
            } => {
                let bytes = (pixels.len() * size_of::<TimeTrackingPixel>()) as u64;
                registration.record(recv_duration, latency, bytes);
                buffer = inbox.put(&registration.peer, ReceivedBand { pixels, buffer });
            }
            WorkerData::Statistics(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "unexpected statistics on a band connection",
                ));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bands_of(counters: &ReceivedBandCounters, sender: Uuid) -> Option<u64> {
        counters
            .snapshot()
            .senders
            .iter()
            .find(|information| information.id == sender.to_string())
            .map(|information| information.bands)
    }

    /// After a band map change, a sender's new connection can open before its old one closes. The
    /// old one closing must not restart the counters the new one adds to.
    #[test]
    fn a_senders_counters_stay_until_its_last_connection_closes() {
        let counters = ReceivedBandCounters::default();
        let sender = Uuid::from_u128(1);
        let band = |counters: &ReceivedBandCounters| {
            counters.record(
                sender,
                Duration::from_millis(1),
                Duration::from_millis(2),
                8,
            );
        };

        counters.connect(sender);
        band(&counters);
        counters.connect(sender);
        counters.disconnect(sender);
        band(&counters);
        assert_eq!(bands_of(&counters, sender), Some(2));
        let information = &counters.snapshot().senders[0];
        assert_eq!(information.bytes, 16);
        assert_eq!(information.recv_ns, 2_000_000);
        assert_eq!(information.latency_ns, 4_000_000);

        counters.disconnect(sender);
        assert_eq!(bands_of(&counters, sender), None);
        // Bands that arrive after the last connection closed aren't counted.
        band(&counters);
        assert_eq!(bands_of(&counters, sender), None);
    }
}
