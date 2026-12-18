//! Sends this worker's bands to the other workers that own them.

use std::{
    convert::Infallible,
    io,
    net::SocketAddr,
    sync::Arc,
    time::{Duration, Instant},
};

use breakwater_parser::{TimeTrackingFrameBuffer, get_current_ns_since_unix_epoch};
use tokio::{
    sync::watch,
    task::JoinSet,
    time::{MissedTickBehavior, interval, sleep},
};
use tracing::warn;
use uuid::Uuid;

use crate::{
    metrics::WorkerMetrics,
    protocol::{self, BandMap, BandOwner, Rows, WorkerConfig, frame_period},
};

/// Pause before reconnecting to a band owner after its connection failed.
const RECONNECT_BACKOFF: Duration = Duration::from_secs(1);

/// Sends every band another worker owns to that worker at the frame rate, one connection each.
/// Whenever the band map changes, all connections are closed and opened anew for the new map. That
/// keeps this simple, and the map only changes when a worker with a merge weight joins or leaves.
/// Never returns.
pub async fn send_bands(
    fb: Arc<TimeTrackingFrameBuffer>,
    config: WorkerConfig,
    worker_id: Uuid,
    mut band_map_rx: watch::Receiver<BandMap>,
    metrics: Arc<WorkerMetrics>,
) {
    loop {
        let owners: Vec<(Rows, Uuid, SocketAddr)> = band_map_rx
            .borrow_and_update()
            .bands
            .iter()
            .filter_map(|band| match band.owner {
                BandOwner::Worker {
                    worker_id: owner_id,
                    address,
                } if owner_id != worker_id => Some((band.rows, owner_id, address)),
                _ => None,
            })
            .collect();

        // Dropping the set at the end of this iteration aborts its tasks, which closes their
        // connections.
        let mut senders = JoinSet::new();
        for (rows, owner_id, address) in owners {
            senders.spawn(send_band(
                fb.clone(),
                config,
                worker_id,
                rows,
                owner_id,
                address,
                metrics.clone(),
            ));
        }

        if band_map_rx.changed().await.is_err() {
            // The band map sender is gone, so the session is ending and drops this future anyway.
            return std::future::pending().await;
        }
    }
}

/// Sends the `rows` of `fb` to the owner at `address` at the frame rate, reconnecting after a
/// failure. Never returns.
async fn send_band(
    fb: Arc<TimeTrackingFrameBuffer>,
    config: WorkerConfig,
    worker_id: Uuid,
    rows: Rows,
    owner_id: Uuid,
    address: SocketAddr,
    metrics: Arc<WorkerMetrics>,
) {
    loop {
        let Err(error) = stream_band(&fb, config, worker_id, rows, address, &metrics).await;
        warn!(
            %owner_id,
            %address,
            %error,
            "Sending a band to its owner failed; reconnecting"
        );
        sleep(RECONNECT_BACKOFF).await;
    }
}

/// Connects to the owner at `address` and sends it the `rows` of `fb` every frame period, until that
/// fails.
async fn stream_band(
    fb: &TimeTrackingFrameBuffer,
    config: WorkerConfig,
    worker_id: Uuid,
    rows: Rows,
    address: SocketAddr,
    metrics: &WorkerMetrics,
) -> io::Result<Infallible> {
    let mut connection = protocol::connect_band(address, worker_id).await?;
    let bytes = rows.bytes(config.width);
    let mut ticker = interval(frame_period(config.fps));
    // The owner only cares about the latest band, so don't burst to catch up after a slow send.
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        ticker.tick().await;
        let started = Instant::now();
        connection
            .send_band(
                get_current_ns_since_unix_epoch(),
                rows,
                config.width,
                &fb.as_raw_bytes()[bytes.clone()],
            )
            .await?;
        metrics.observe_band_send(started.elapsed());
    }
}
