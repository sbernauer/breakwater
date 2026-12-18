//! The collector role: accepts worker connections, keeps each worker's newest band, and on a fixed
//! render cadence merges the new ones into a long-term [`Canvas`] that the sinks display.
//!
//! There is no frame numbering, window or shared schedule. Because the canvas merges by absolute
//! per-pixel timestamp (last-write-wins) and a worker sends the same rows in every band, a newer
//! band supersedes the worker's earlier ones. So the collector can simply keep only the newest band
//! per worker and fold it in once on the next render tick — order and arrival timing don't matter.
//! See [`Canvas`] for the correctness argument and its one exception, writes with the same
//! timestamp.

pub mod canvas;
pub mod stats;

use std::{
    collections::HashMap,
    io,
    net::SocketAddr,
    ops::Range,
    sync::{Arc, Mutex},
    time::Duration,
};

use breakwater::{
    sinks::start_sinks,
    statistics::{
        STATS_REPORT_INTERVAL, StatisticsEvent, StatisticsInformationEvent, StatisticsSaveMode,
    },
};
use breakwater_parser::{SimpleFrameBuffer, TimeTrackingPixel, get_current_ns_since_unix_epoch};
use color_eyre::eyre::{self, Context};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{broadcast, mpsc},
    task::{JoinSet, spawn_blocking},
    time::{MissedTickBehavior, interval, sleep},
};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::{
    cli_args::CollectorCliArgs,
    collector::{canvas::Canvas, stats::CollectorStatistics},
    metrics::{self, CollectorMetrics, METRICS_LOG_INTERVAL, StatisticsMetrics},
    protocol::{self, Connection, WorkerConfig, WorkerData, frame_period},
};

/// Pause after a failed accept. When the collector is out of file descriptors, the pending
/// connection stays in the backlog and `accept` fails again at once, so without a pause the loop
/// would spin and flood the log. Workers retry every second anyway.
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_secs(1);

/// A band a worker sent, received into the start of a pooled buffer.
struct ReceivedBand {
    /// Where the band's pixels go in the canvas.
    pixels: Range<usize>,
    /// Holds the band's pixels in `buffer[..pixels.len()]`. Anything past them is left over from an
    /// earlier band.
    buffer: Vec<TimeTrackingPixel>,
}

impl ReceivedBand {
    fn pixels(&self) -> &[TimeTrackingPixel] {
        &self.buffer[..self.pixels.len()]
    }
}

/// A worker's newest band that the render loop hasn't merged yet (`None` if there is none).
type UnmergedBand = Option<ReceivedBand>;

/// The connected workers, keyed by UUID. A duplicate UUID is refused at connect time, so each entry
/// maps to exactly one live connection. A connection that goes silent is dropped after
/// [`protocol::WORKER_TIMEOUT`], which frees its UUID. Read by the render loop every tick and
/// written by the worker connections on (dis)connect and per band — a `std` (sync) `Mutex` because
/// every critical section is a short map op that never crosses an `.await`.
type Workers = Arc<Mutex<HashMap<Uuid, UnmergedBand>>>;

/// Buffers of bands the render loop has merged, for the worker connections to receive their next
/// band into, so a band costs no allocation. A buffer is only allocated while the pool is empty, so
/// the pool never holds more buffers than were in use at the peak: about three per worker (one being
/// received, one waiting to be merged and one being merged).
type BufferPool = Arc<Mutex<Vec<Vec<TimeTrackingPixel>>>>;

/// Collector-wide statistics, shared between the worker-connection tasks (which feed it) and
/// [`publish_statistics`] (which reads it).
type SharedStatistics = Arc<Mutex<CollectorStatistics>>;

/// Runs the collector until Ctrl-C (or a sink error): accepts worker connections, stores their
/// latest frames, renders the merged canvas, and publishes aggregated statistics.
pub async fn run(args: CollectorCliArgs) -> eyre::Result<()> {
    let config = WorkerConfig {
        width: args.width,
        height: args.height,
        fps: args.fps,
        // Our startup time: the zero point for every worker's per-pixel timestamps.
        epoch_ns_since_unix_epoch: get_current_ns_since_unix_epoch(),
    };

    let listener = TcpListener::bind(args.listen_address)
        .await
        .with_context(|| format!("failed to bind collector to {}", args.listen_address))?;
    info!(
        listen_address = %args.listen_address,
        ?config,
        frame_size = config.frame_size_bytes(),
        "Collector listening for workers"
    );

    let workers: Workers = Arc::new(Mutex::new(HashMap::new()));
    let buffer_pool = BufferPool::default();

    // Persistent per-IP statistics: seed the grand totals from the save file (if any) so the "big
    // numbers" survive restarts; the live per-worker view is rebuilt as workers (re)connect.
    let statistics_save_mode = StatisticsSaveMode::from(args.statistics_save_file);
    let statistics = match &statistics_save_mode {
        StatisticsSaveMode::Enabled { save_file, .. } => {
            let save_point = StatisticsInformationEvent::load_from_file(save_file)?;
            info!(%save_file, "Restored statistics from save file");
            CollectorStatistics::from_save_point(save_point)
        }
        StatisticsSaveMode::Disabled => CollectorStatistics::default(),
    };
    let statistics: SharedStatistics = Arc::new(Mutex::new(statistics));

    let metrics =
        Arc::new(CollectorMetrics::new().context("failed to register collector metrics")?);
    metrics::serve(args.prometheus.prometheus_listen_address)?;

    // The breakwater sinks expect the memory layout of a [`SimpleFrameBuffer`], so the render loop
    // draws the merged canvas into one for them to consume.
    let render_fb = Arc::new(SimpleFrameBuffer::new(
        args.width as usize,
        args.height as usize,
    ));

    // If we make the channel too big, stats will start to lag behind.
    let (statistics_tx, mut statistics_rx) = mpsc::channel::<StatisticsEvent>(100);
    let (statistics_information_tx, statistics_information_rx) =
        broadcast::channel::<StatisticsInformationEvent>(2);

    // Expose the aggregated per-IP statistics as Prometheus metrics, using the same metric names as
    // breakwater. Subscribe before the sender is moved into `publish_statistics` below.
    let mut statistics_metrics = StatisticsMetrics::new(statistics_information_tx.subscribe())
        .context("failed to register statistics metrics")?;

    // Support tasks: every handle is kept (no detached tasks) so shutdown is deterministic. The
    // collector produces no raw statistics events itself; only sinks (e.g. the VNC sink's rendered
    // -frame counter) might, so we drain them. Sinks can still emit during their own teardown, so
    // the drain is aborted *last*, after the sink tasks are joined.
    let drain_task = tokio::spawn(async move { while statistics_rx.recv().await.is_some() {} });
    let accept_task = tokio::spawn(accept_workers(
        listener,
        workers.clone(),
        statistics.clone(),
        metrics.clone(),
        buffer_pool.clone(),
        config,
    ));
    let render_task = tokio::spawn(render_loop(
        workers.clone(),
        buffer_pool,
        render_fb.clone(),
        config,
    ));
    let publish_task = tokio::spawn(publish_statistics(
        statistics.clone(),
        statistics_information_tx,
        statistics_save_mode,
    ));
    let metrics_task = tokio::spawn(log_metrics(metrics.clone(), workers.clone()));
    let statistics_metrics_task = tokio::spawn(async move { statistics_metrics.run().await });

    let (sink_tasks, ffmpeg_thread_present) = start_sinks(
        &args.sinks,
        render_fb.clone(),
        &args.advertised_endpoints,
        config.fps,
        statistics_tx,
        statistics_information_rx,
    )
    .await
    .context("failed to start sinks")?;

    // `start_sinks` returns once shutdown is triggered (a sink erred, or Ctrl-C). Stop the support
    // tasks, join the sinks, then stop the stats drain last (see above).
    accept_task.abort();
    render_task.abort();
    publish_task.abort();
    metrics_task.abort();
    statistics_metrics_task.abort();

    for sink_task in sink_tasks {
        sink_task
            .await
            .context("failed to join sink task")?
            .context("failed to stop sink")?;
    }

    drain_task.abort();

    if ffmpeg_thread_present {
        info!(
            "successfully shut down (there might still be a ffmpeg process running - it's complicated)"
        );
    } else {
        info!("successfully shut down");
    }

    Ok(())
}

/// Accepts worker connections forever, spawning a handler per connection. Never returns; a failed
/// accept is logged and retried. The handlers belong to this future, so aborting its task closes
/// every worker connection.
async fn accept_workers(
    listener: TcpListener,
    workers: Workers,
    statistics: SharedStatistics,
    metrics: Arc<CollectorMetrics>,
    buffer_pool: BufferPool,
    config: WorkerConfig,
) {
    let mut connections = JoinSet::new();

    loop {
        let (stream, peer) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                warn!(%error, "Failed to accept worker connection; retrying");
                sleep(ACCEPT_ERROR_BACKOFF).await;
                continue;
            }
        };

        // The JoinSet keeps finished tasks until they are joined, so reap them here.
        while connections.try_join_next().is_some() {}

        let workers = workers.clone();
        let statistics = statistics.clone();
        let metrics = metrics.clone();
        let buffer_pool = buffer_pool.clone();
        connections.spawn(async move {
            let result = handle_worker(
                stream,
                peer,
                config,
                &workers,
                &statistics,
                &metrics,
                &buffer_pool,
            )
            .await;
            match result {
                // The read loop only ever returns on error; a clean disconnect shows up as EOF.
                Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => {
                    debug!(%peer, "Worker connection closed");
                }
                Err(error) => warn!(%peer, %error, "Worker connection error"),
                Ok(()) => {}
            }
        });
    }
}

/// Reads the worker's hello, registers it, serves it until the connection drops, then deregisters
/// it (and drops its statistics baseline).
async fn handle_worker(
    stream: TcpStream,
    peer: SocketAddr,
    config: WorkerConfig,
    workers: &Workers,
    statistics: &SharedStatistics,
    metrics: &CollectorMetrics,
    buffer_pool: &BufferPool,
) -> io::Result<()> {
    let (mut connection, worker_id) = protocol::accept(stream).await?;

    if !register(workers, worker_id, peer) {
        warn!(
            %worker_id,
            %peer,
            "Worker id is already connected; refusing this duplicate connection"
        );
        // Returning drops `connection`, which closes it.
        return Ok(());
    }

    let result = serve_worker(
        &mut connection,
        worker_id,
        config,
        workers,
        statistics,
        metrics,
        buffer_pool,
    )
    .await;

    // Before deregistering: until then no new connection with this id can register and create the
    // series again, which this would remove.
    metrics.forget(worker_id);
    deregister(workers, worker_id, peer);
    // Drop this worker's baseline so its next session accumulates from zero; its already-folded
    // grand totals stay.
    statistics
        .lock()
        .expect("collector statistics lock poisoned")
        .forget(worker_id);
    result
}

/// Sends the worker its config, then reads its messages forever: handing each band to the render
/// loop and recording each statistics snapshot, until the connection drops.
async fn serve_worker(
    connection: &mut Connection<TcpStream>,
    worker_id: Uuid,
    config: WorkerConfig,
    workers: &Workers,
    statistics: &SharedStatistics,
    metrics: &CollectorMetrics,
    buffer_pool: &BufferPool,
) -> io::Result<()> {
    connection.send_config(config).await?;
    // Cache this worker's metric handles once, so the per-band path skips the label lookup.
    let recorder = metrics.recorder(worker_id);
    let mut buffer = take_buffer(buffer_pool);

    loop {
        match connection.recv_worker_data(config, &mut buffer).await? {
            WorkerData::Band {
                pixels,
                recv_duration,
                latency,
            } => {
                let bytes = pixels.len() * size_of::<TimeTrackingPixel>();
                recorder.observe_band(recv_duration, latency, bytes as u64);
                // Hand the band to the render loop. A newer band supersedes the worker's earlier
                // ones, so if the render loop hasn't merged the previous one yet, it's dropped and
                // we receive the next band into its buffer.
                let superseded = workers
                    .lock()
                    .expect("workers lock poisoned")
                    .get_mut(&worker_id)
                    .and_then(|slot| slot.replace(ReceivedBand { pixels, buffer }));
                buffer = superseded.map_or_else(|| take_buffer(buffer_pool), |band| band.buffer);
            }
            WorkerData::Statistics(event) => {
                // Fold this snapshot's increase into the grand totals; the publisher reads the
                // result on its next tick.
                statistics
                    .lock()
                    .expect("collector statistics lock poisoned")
                    .record(worker_id, *event);
            }
        }
    }
}

/// Takes a buffer from the pool, or a new empty one if the pool is empty. Receiving a band grows the
/// buffer as needed.
fn take_buffer(buffer_pool: &BufferPool) -> Vec<TimeTrackingPixel> {
    let pooled = buffer_pool.lock().expect("buffer pool lock poisoned").pop();
    pooled.unwrap_or_default()
}

/// Renders at the configured frame rate: folds every band that arrived since the last tick into the
/// long-term canvas (exact latest-write-per-pixel), draws the canvas to the framebuffer the sinks
/// read, and returns the merged bands' buffers to the pool.
///
/// The canvas is persistent for the whole process lifetime, so it survives traffic gaps and worker
/// restarts: with no new frames it keeps its last contents, and a restarted worker's blank frame
/// can't overwrite live pixels (a blank pixel is never "newer" than real content).
async fn render_loop(
    workers: Workers,
    buffer_pool: BufferPool,
    render_fb: Arc<SimpleFrameBuffer>,
    config: WorkerConfig,
) {
    let mut canvas = Canvas::new(config.width as usize, config.height as usize);
    let mut ticker = interval(frame_period(config.fps));
    // Under load, pace renders a period apart rather than bursting to catch up on missed ticks.
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        ticker.tick().await;

        // Take the new bands out under a short lock, then merge outside it so worker connections
        // never block on rendering.
        let bands: Vec<ReceivedBand> = workers
            .lock()
            .expect("workers lock poisoned")
            .values_mut()
            .filter_map(Option::take)
            .collect();
        // Nothing new: the sinks' framebuffer still shows the current canvas.
        if bands.is_empty() {
            continue;
        }

        // Merging and drawing take milliseconds, so they run on the blocking pool instead of
        // stalling a runtime worker thread.
        let render_fb = render_fb.clone();
        let (rendered_canvas, merged_bands) = spawn_blocking(move || {
            for band in &bands {
                canvas.merge(band.pixels.start, band.pixels());
            }
            canvas.draw_to_framebuffer(&render_fb);
            (canvas, bands)
        })
        .await
        .expect("rendering the canvas panicked");

        canvas = rendered_canvas;
        buffer_pool
            .lock()
            .expect("buffer pool lock poisoned")
            .extend(merged_bands.into_iter().map(|band| band.buffer));
    }
}

/// Logs a per-interval summary of collector ingress (bytes/s and the implied link utilisation) plus
/// the live worker count. Per-worker receive time and end-to-end latency live in the Prometheus
/// histograms; this is just the at-a-glance "is the collector link keeping up" line. Never returns.
async fn log_metrics(metrics: Arc<CollectorMetrics>, workers: Workers) {
    let mut ticker = interval(METRICS_LOG_INTERVAL);
    let interval_secs = METRICS_LOG_INTERVAL.as_secs().max(1);
    let mut previous_bytes = 0u64;

    loop {
        ticker.tick().await;

        let bytes = metrics.ingress_bytes_total();
        let delta = bytes.saturating_sub(previous_bytes);
        previous_bytes = bytes;
        let mb_per_s = delta as f64 / interval_secs as f64 / 1_000_000.0;
        let connected = workers.lock().expect("workers lock poisoned").len();

        info!(
            connected_workers = connected,
            ingress_mb_s = format!("{mb_per_s:.1}"),
            ingress_gbit_s = format!("{:.2}", mb_per_s * 8.0 / 1000.0),
            "Collector ingress metrics (last interval)"
        );
    }
}

/// Runs for the whole process lifetime, doing two things on their own intervals:
/// - every [`STATS_REPORT_INTERVAL`], publishes the aggregated event on the broadcast channel the
///   sinks already consume — so the overlay renders the merged, per-IP view with no extra work;
/// - every configured save interval (when enabled), persists the grand totals to the save file so
///   the "big numbers" survive a collector restart.
async fn publish_statistics(
    statistics: SharedStatistics,
    statistics_information_tx: broadcast::Sender<StatisticsInformationEvent>,
    save_mode: StatisticsSaveMode,
) {
    let mut report = interval(STATS_REPORT_INTERVAL);
    // Mirror breakwater's `Statistics`: when saving is disabled, an effectively-never timer keeps
    // the `select!` arm valid without firing.
    let (mut save, save_file) = match &save_mode {
        StatisticsSaveMode::Disabled => (interval(Duration::MAX), None),
        StatisticsSaveMode::Enabled {
            save_file,
            interval: save_interval,
        } => (interval(*save_interval), Some(save_file.clone())),
    };

    loop {
        tokio::select! {
            _ = report.tick() => {
                let event = statistics
                    .lock()
                    .expect("collector statistics lock poisoned")
                    .published_event();
                // A send error just means no sink is currently subscribed; nothing to do about it.
                let _ = statistics_information_tx.send(event);
            }
            _ = save.tick() => {
                if let Some(save_file) = &save_file {
                    let save_point = statistics
                        .lock()
                        .expect("collector statistics lock poisoned")
                        .save_point();
                    if let Err(error) = save_point.save_to_file(save_file) {
                        warn!(%save_file, %error, "Failed to save statistics");
                    }
                }
            }
        }
    }
}

/// Registers a worker (with no frame yet). Returns `false` (without inserting) if its UUID is
/// already connected.
fn register(workers: &Workers, worker_id: Uuid, peer: SocketAddr) -> bool {
    let mut workers = workers.lock().expect("workers lock poisoned");
    if workers.contains_key(&worker_id) {
        return false;
    }

    workers.insert(worker_id, None);
    info!(
        %worker_id,
        %peer,
        connected_workers = workers.len(),
        "Worker connected"
    );
    true
}

fn deregister(workers: &Workers, worker_id: Uuid, peer: SocketAddr) {
    let mut workers = workers.lock().expect("workers lock poisoned");
    // Duplicates are refused at connect time, so the entry is guaranteed to be ours to remove.
    workers.remove(&worker_id);
    info!(
        %worker_id,
        %peer,
        connected_workers = workers.len(),
        "Worker disconnected"
    );
}
