//! The worker role: runs a Pixelflut server into a time-tracking framebuffer and sends each band of
//! it to the band's owner. With a merge weight above 0 it owns a band itself: it merges that band
//! from every worker's framebuffer and sends the result to the collector.
//!
//! The collector owns the canvas geometry, frame rate, timestamp epoch and band map, so the worker
//! fetches its config from the collector before it can allocate the framebuffer and start serving.
//! Each `run_session` runs until the collector connection drops; the worker then tears everything
//! down and starts a fresh session, which transparently picks up a changed config (geometry, fps, or
//! a new epoch after a collector restart). A changed band map doesn't end the session: the worker
//! re-points its band connections and switches its own band, so its Pixelflut clients and its
//! framebuffer stay.

mod owner;
mod sender;

use std::{
    fs, io,
    net::SocketAddr,
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

use breakwater::{
    server::Server,
    statistics::{Statistics, StatisticsEvent, StatisticsInformationEvent, StatisticsSaveMode},
};
use breakwater_parser::{TimeTrackingFrameBuffer, get_current_ns_since_unix_epoch};
use color_eyre::eyre::{self, Context};
use tokio::{
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{broadcast, mpsc, watch},
    task::spawn_blocking,
    time::{MissedTickBehavior, interval},
};
use tracing::{info, warn};
use uuid::Uuid;

use crate::{
    band::BandInbox,
    canvas::Canvas,
    cli_args::WorkerCliArgs,
    metrics::{self, METRICS_LOG_INTERVAL, WorkerMetrics},
    protocol::{
        self, BandMap, Connection, Rows, WorkerConfig, WorkerHello, WorkerStatistics, frame_period,
    },
    worker::owner::ReceivedBandCounters,
};

/// Backoff between worker sessions (also used while waiting for the collector to become reachable).
const SESSION_BACKOFF: Duration = Duration::from_secs(1);

/// Runs the worker until Ctrl-C, restarting the session whenever the collector connection drops.
pub async fn run(args: WorkerCliArgs) -> eyre::Result<()> {
    let worker_id = load_or_create_worker_id(&args.worker_id_file)?;
    info!(%worker_id, "Starting worker");

    // Created once for the whole process so the metrics accumulate across sessions.
    let metrics = Arc::new(WorkerMetrics::new().context("failed to register worker metrics")?);
    metrics::serve(args.prometheus.prometheus_listen_address)?;

    tokio::select! {
        // `session_loop` never returns on its own — it just keeps (re)starting sessions.
        result = session_loop(&args, worker_id, &metrics) => result,
        // Neither does the metrics logger; it just runs alongside.
        () = log_metrics(&metrics) => unreachable!("metrics log loop never returns"),
        result = tokio::signal::ctrl_c() => {
            result.context("failed to wait for CTRL + C")?;
            info!("Received CTRL + C, shutting down");
            Ok(())
        }
    }
}

/// Logs a per-interval summary of the worker's metrics: pushes to the collector (mean push time and
/// frames lagged), merging its band (mean merge time) and the bands it received to merge, diffing
/// the cumulative Prometheus counters between ticks. Never returns.
async fn log_metrics(metrics: &WorkerMetrics) {
    let mut ticker = interval(METRICS_LOG_INTERVAL);
    let interval_secs = METRICS_LOG_INTERVAL.as_secs_f64();
    let mut previous_send = (0u64, 0.0);
    let mut previous_merge = (0u64, 0.0);
    let mut previous_lagged = 0u64;
    let mut previous_band_bytes = 0u64;

    loop {
        ticker.tick().await;
        let send = metrics.send_totals();
        let merge = metrics.merge_totals();
        let lagged = metrics.lagged_total();
        let band_bytes = metrics.bands.ingress_bytes_total();
        let band_gbit_s = (band_bytes - previous_band_bytes) as f64 * 8.0 / interval_secs / 1e9;
        info!(
            frames = send.0 - previous_send.0,
            mean_send_ms = format!("{:.1}", mean_ms(previous_send, send)),
            lagged = lagged - previous_lagged,
            mean_merge_ms = format!("{:.1}", mean_ms(previous_merge, merge)),
            band_ingress_gbit_s = format!("{band_gbit_s:.2}"),
            "Worker metrics (last interval)"
        );
        (previous_send, previous_merge) = (send, merge);
        (previous_lagged, previous_band_bytes) = (lagged, band_bytes);
    }
}

/// The mean duration in ms of the samples between two cumulative (count, seconds) totals.
fn mean_ms((previous_count, previous_sum): (u64, f64), (count, sum): (u64, f64)) -> f64 {
    let samples = count - previous_count;
    if samples == 0 {
        return 0.0;
    }
    (sum - previous_sum) / samples as f64 * 1000.0
}

/// Runs sessions back-to-back forever; a session ending (connection lost, config change, error) is
/// just logged and followed by a fresh one after a short backoff.
async fn session_loop(
    args: &WorkerCliArgs,
    worker_id: Uuid,
    metrics: &Arc<WorkerMetrics>,
) -> eyre::Result<()> {
    loop {
        match run_session(args, worker_id, metrics).await {
            Ok(()) => info!("Collector connection ended; restarting worker session"),
            Err(error) => warn!(%error, "Worker session failed; restarting"),
        }
        tokio::time::sleep(SESSION_BACKOFF).await;
    }
}

/// One worker session: connect to the collector, build the framebuffer from its config, serve
/// Pixelflut into it, and send its bands — until the collector connection drops (or the server
/// stops).
///
/// The server, stats aggregator and band loops all run as `select!` arms (not detached tasks), so
/// when the session ends — here, or because the whole worker is cancelled on Ctrl-C — they're all
/// dropped together. Dropping the server also aborts its client connections, so none of them keeps
/// drawing into this session's framebuffer, and dropping the band loops closes their connections.
/// No teardown bookkeeping, no leaked tasks.
async fn run_session(
    args: &WorkerCliArgs,
    worker_id: Uuid,
    metrics: &Arc<WorkerMetrics>,
) -> eyre::Result<()> {
    // Listen for bands before saying hello, so the port the collector hands out to the other
    // workers is the one we listen on, also when the OS picks it.
    let band_listener = if args.merge_weight > 0 {
        let listener = TcpListener::bind(args.band_listen_address)
            .await
            .with_context(|| {
                format!(
                    "failed to bind the band listener to {}",
                    args.band_listen_address
                )
            })?;
        Some(listener)
    } else {
        None
    };
    let band_port = match &band_listener {
        Some(listener) => listener
            .local_addr()
            .context("failed to get the band listener's address")?
            .port(),
        None => 0,
    };
    let hello = WorkerHello {
        worker_id,
        merge_weight: args.merge_weight,
        band_port,
    };

    let (connection, config) = connect_to_collector(args.collector_address, hello).await;
    info!(?config, "Received configuration from collector");

    let fb = Arc::new(TimeTrackingFrameBuffer::new(
        config.width as usize,
        config.height as usize,
        config.epoch_ns_since_unix_epoch,
    ));
    let (statistics_tx, statistics_rx) = mpsc::channel::<StatisticsEvent>(100);

    // Worker-local aggregator: it folds the server's raw per-connection events into a periodic,
    // per-IP snapshot (~once per second) that we forward to the collector, which in turn merges the
    // snapshots across all workers. Persisting/merging across workers is the collector's job, so the
    // worker runs the aggregator with saving disabled.
    let (statistics_information_tx, _) = broadcast::channel::<StatisticsInformationEvent>(2);
    let mut statistics = Statistics::new(
        statistics_rx,
        statistics_information_tx.clone(),
        StatisticsSaveMode::Disabled,
    )
    .context("failed to create statistics aggregator")?;

    let mut server = Server::new(
        &args.network_listener.listen_addresses,
        fb.clone(),
        statistics_tx,
        args.network_listener.network_buffer_size,
        args.network_listener.connections_per_ip,
        args.parser,
    )
    .await
    .context("failed to start pixelflut server")?;

    // The collector sends the band map right after the config. Until it arrives, the map is empty,
    // so nothing is sent.
    let (band_map_tx, band_map_rx) = watch::channel(BandMap::default());
    let inbox = Arc::new(BandInbox::default());
    let received_bands = Arc::new(ReceivedBandCounters::default());
    let (control_rx, mut control_tx) = connection.into_split();

    tokio::select! {
        result = server.start() => result.context("pixelflut server stopped")?,
        result = statistics.run() => result.context("statistics aggregator stopped")?,
        result = receive_band_maps(control_rx, worker_id, band_map_tx) => {
            result.context("receiving band maps from the collector failed")?;
        }
        result = push_to_collector(
            &mut control_tx,
            &fb,
            config,
            worker_id,
            band_map_rx.clone(),
            &inbox,
            &received_bands,
            statistics_information_tx.subscribe(),
            metrics,
        ) => {
            result.context("band and statistics sync to the collector stopped")?;
        }
        () = sender::send_bands(fb.clone(), config, worker_id, band_map_rx, metrics.clone()) => {
            unreachable!("sending bands never stops");
        }
        () = owner::accept_bands(
            band_listener,
            config,
            inbox.clone(),
            received_bands.clone(),
            metrics.clone(),
        ) => {
            unreachable!("accepting bands never stops");
        }
    }

    Ok(())
}

/// Hands every band map the collector sends to the session, until the collector closes the
/// connection.
async fn receive_band_maps(
    mut connection: Connection<OwnedReadHalf>,
    worker_id: Uuid,
    band_map_tx: watch::Sender<BandMap>,
) -> io::Result<()> {
    loop {
        let band_map = match connection.recv_band_map().await {
            Ok(band_map) => band_map,
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        };
        info!(
            own_rows = ?band_map.rows_of(worker_id),
            %band_map,
            "Received band map"
        );
        band_map_tx.send_replace(band_map);
    }
}

/// Every frame period, sends the collector the rows it merges itself (straight from the
/// framebuffer) and this worker's merged band, if it owns one. Statistics snapshots (~once per
/// second) are forwarded as they arrive, together with the bands received from the other workers.
/// Runs until sending fails.
///
/// Per-pixel timestamps are absolute (set by the framebuffer at write time), so nothing needs
/// re-basing and the receivers resolve ordering themselves. Every message to the collector goes out
/// from this one task, so their writes can never interleave — a statistics message can't slip
/// between a band's marker and its raw pixels.
#[expect(
    clippy::too_many_arguments,
    reason = "the session's shared state, passed down once"
)]
async fn push_to_collector(
    connection: &mut Connection<OwnedWriteHalf>,
    fb: &Arc<TimeTrackingFrameBuffer>,
    config: WorkerConfig,
    worker_id: Uuid,
    band_map_rx: watch::Receiver<BandMap>,
    inbox: &BandInbox<SocketAddr>,
    received_bands: &ReceivedBandCounters,
    mut statistics_rx: broadcast::Receiver<StatisticsInformationEvent>,
    metrics: &WorkerMetrics,
) -> io::Result<()> {
    let period = frame_period(config.fps);
    let mut ticker = interval(period);
    // If a push runs long (slow network), don't burst to catch up — just space the next one a full
    // period out. The collector only cares about the latest band anyway.
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    // The band this worker merges, if it owns one. Only this loop touches it, so it needs no lock.
    let mut own_band: Option<Canvas> = None;

    loop {
        tokio::select! {
            _ = ticker.tick() => {
                let (collector_rows, own_rows) = {
                    let band_map = band_map_rx.borrow();
                    let collector_rows: Vec<Rows> = band_map.collector_rows().collect();
                    (collector_rows, band_map.rows_of(worker_id))
                };
                if collector_rows.is_empty() && own_rows.is_none() {
                    own_band = None;
                    continue;
                }

                let started = Instant::now();
                for rows in collector_rows {
                    let bytes = &fb.as_raw_bytes()[rows.bytes(config.width)];
                    connection
                        .send_band(get_current_ns_since_unix_epoch(), rows, config.width, bytes)
                        .await?;
                }
                own_band = match own_rows {
                    Some(rows) => {
                        let band = merge_own_band(own_band, rows, fb, config, inbox, metrics).await;
                        connection
                            .send_band(get_current_ns_since_unix_epoch(), rows, config.width, band.as_bytes())
                            .await?;
                        Some(band)
                    }
                    None => None,
                };
                let elapsed = started.elapsed();

                metrics.observe_send(elapsed);
                // A push spanning N whole frame-periods means the N-1 slots after the first went
                // unsent — i.e. we couldn't keep up with the target FPS.
                let spanned = (elapsed.as_nanos() / period.as_nanos().max(1)) as u64;
                metrics.add_lagged(spanned.saturating_sub(1));
            }
            event = statistics_rx.recv() => match event {
                Ok(clients) => {
                    let statistics = WorkerStatistics {
                        clients,
                        received_bands: received_bands.snapshot(),
                    };
                    connection.send_statistics(statistics).await?;
                }
                // Lagged: snapshots are emitted ~once per second into a small buffer with a single
                // consumer, so lagging shouldn't happen; if it somehow does, skip the dropped ones.
                // Closed: the aggregator is gone, but the whole session is torn down at that point
                // (it runs as a sibling `select!` arm), so this is effectively unreachable. Either
                // way: keep streaming bands rather than failing the sync.
                Err(broadcast::error::RecvError::Lagged(_) | broadcast::error::RecvError::Closed) => {}
            },
        }
    }
}

/// Merges the bands the other workers sent since the last tick, plus this worker's own pixels of
/// `rows`, into `band`, and returns it. If `band` holds other rows (or there is none yet), it
/// starts a blank one: it fills up within a few frame periods, as every worker sends its pixels of
/// the band every frame, and blank pixels never win a merge at the collector, which keeps showing
/// the old content meanwhile.
///
/// Merging a band from every worker takes milliseconds, so it runs on the blocking pool instead of
/// stalling a runtime worker thread (and with it Pixelflut clients).
async fn merge_own_band(
    band: Option<Canvas>,
    rows: Rows,
    fb: &Arc<TimeTrackingFrameBuffer>,
    config: WorkerConfig,
    inbox: &BandInbox<SocketAddr>,
    metrics: &WorkerMetrics,
) -> Canvas {
    let pixels = rows.pixels(config.width);
    let mut band = match band {
        Some(band) if band.pixel_range() == pixels => band,
        _ => Canvas::new(pixels.clone()),
    };

    let received = inbox.take_all();
    let fb = fb.clone();
    let started = Instant::now();
    let (band, received) = spawn_blocking(move || {
        for received_band in &received {
            band.merge(received_band.pixels.start, received_band.pixels());
        }
        band.merge(pixels.start, &fb.pixels()[pixels.clone()]);
        (band, received)
    })
    .await
    .expect("merging the band panicked");
    metrics.observe_merge(started.elapsed());

    inbox.recycle(received);
    band
}

/// Connects to the collector, retrying with a backoff until it succeeds.
async fn connect_to_collector(
    collector_address: SocketAddr,
    hello: WorkerHello,
) -> (Connection<TcpStream>, WorkerConfig) {
    loop {
        match protocol::connect(collector_address, hello).await {
            Ok(result) => return result,
            Err(error) => {
                warn!(
                    %collector_address,
                    %error,
                    "Waiting for the collector to become reachable"
                );
                tokio::time::sleep(SESSION_BACKOFF).await;
            }
        }
    }
}

/// Loads this worker's persistent UUID from `path`, generating and saving a fresh one on first run.
fn load_or_create_worker_id(path: &Path) -> eyre::Result<Uuid> {
    match fs::read_to_string(path) {
        Ok(contents) => contents
            .trim()
            .parse()
            .with_context(|| format!("failed to parse worker id from {}", path.display())),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let worker_id = Uuid::new_v4();
            fs::write(path, worker_id.to_string())
                .with_context(|| format!("failed to persist worker id to {}", path.display()))?;
            info!(%worker_id, path = %path.display(), "Generated and persisted a new worker id");
            Ok(worker_id)
        }
        Err(error) => {
            Err(error).with_context(|| format!("failed to read worker id from {}", path.display()))
        }
    }
}
