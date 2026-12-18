//! Accepts the bands the other workers send this worker to merge.

use std::{convert::Infallible, io, net::SocketAddr, sync::Arc};

use breakwater_parser::TimeTrackingPixel;
use tokio::{
    net::{TcpListener, TcpStream},
    task::JoinSet,
    time::sleep,
};
use tracing::{debug, warn};

use crate::{
    band::{BandInbox, ReceivedBand},
    metrics::{BandRecorder, WorkerMetrics},
    protocol::{self, ACCEPT_ERROR_BACKOFF, Connection, WorkerConfig, WorkerData},
};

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
        let metrics = metrics.clone();
        connections.spawn(async move {
            match receive_bands(stream, peer, config, &inbox, &metrics).await {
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
    metrics: &WorkerMetrics,
) -> io::Result<Infallible> {
    let (mut connection, sender_id) = protocol::accept_band(stream).await?;
    if !inbox.register(peer) {
        return Err(io::Error::other(format!(
            "a band connection from {peer} is already open"
        )));
    }
    debug!(%peer, %sender_id, "Band sender connected");

    let recorder = metrics.bands.recorder(sender_id);
    let Err(error) = receive_into_inbox(&mut connection, peer, config, inbox, &recorder).await;
    metrics.bands.forget(sender_id);
    inbox.deregister(&peer);
    Err(error)
}

async fn receive_into_inbox(
    connection: &mut Connection<TcpStream>,
    peer: SocketAddr,
    config: WorkerConfig,
    inbox: &BandInbox<SocketAddr>,
    recorder: &BandRecorder,
) -> io::Result<Infallible> {
    let mut buffer = inbox.take_buffer();
    loop {
        match connection.recv_worker_data(config, &mut buffer).await? {
            WorkerData::Band {
                pixels,
                recv_duration,
                latency,
            } => {
                let bytes = (pixels.len() * size_of::<TimeTrackingPixel>()) as u64;
                recorder.observe_band(recv_duration, latency, bytes);
                buffer = inbox.put(&peer, ReceivedBand { pixels, buffer });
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
