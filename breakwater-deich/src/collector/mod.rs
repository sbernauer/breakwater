//! The collector role: accepts worker connections, keeps each worker's newest framebuffer, and on a
//! fixed render cadence merges the new ones into a long-term [`Canvas`] that the sinks display.
//!
//! There is no frame numbering, window or shared schedule. Because the canvas merges by absolute
//! per-pixel timestamp (last-write-wins) and each worker sends a *full* framebuffer that supersedes
//! its earlier ones, the collector can simply keep only the newest frame per worker and fold it in
//! once on the next render tick — order and arrival timing don't matter. See [`Canvas`] for the
//! correctness argument and its one exception, writes with the same timestamp.

pub mod canvas;
pub mod stats;

use std::{
    collections::HashMap,
    io,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};

use breakwater::{
    sinks::start_sinks,
    statistics::{
        ClusterInformation, STATS_REPORT_INTERVAL, StatisticsEvent, StatisticsInformationEvent,
        StatisticsSaveMode, WorkerInformation,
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

/// A worker's newest full framebuffer that the render loop hasn't merged yet (`None` if there is
/// none).
type UnmergedFrame = Option<Vec<TimeTrackingPixel>>;

/// A connected worker: its newest unmerged frame, plus how its connection to us is doing.
struct ConnectedWorker {
    frame: UnmergedFrame,
    link: WorkerLink,
}

/// A worker's connection to us, as shown on the web UI's network map. The counters are cumulative
/// over the connection, the web UI computes the rates.
#[derive(Clone, Copy, Debug)]
struct WorkerLink {
    peer: SocketAddr,
    connected_since_ns: u64,
    frames: u64,
    frame_bytes: u64,
    recv_ns: u64,
    latency_ns: u64,
}

impl WorkerLink {
    fn new(peer: SocketAddr) -> Self {
        Self {
            peer,
            connected_since_ns: get_current_ns_since_unix_epoch(),
            frames: 0,
            frame_bytes: 0,
            recv_ns: 0,
            latency_ns: 0,
        }
    }

    fn record_frame(&mut self, recv_duration: Duration, latency: Duration, bytes: u64) {
        self.frames += 1;
        self.frame_bytes += bytes;
        self.recv_ns = self.recv_ns.saturating_add(recv_duration.as_nanos() as u64);
        self.latency_ns = self.latency_ns.saturating_add(latency.as_nanos() as u64);
    }

    /// Describes the worker for [`ClusterInformation`]. `statistics` is the worker's latest
    /// statistics snapshot, `None` if it hasn't sent one yet.
    fn information(
        &self,
        worker_id: Uuid,
        statistics: Option<&StatisticsInformationEvent>,
    ) -> WorkerInformation {
        WorkerInformation {
            id: worker_id.to_string(),
            address: self.peer,
            connected_since_ns: self.connected_since_ns,
            frames: self.frames,
            frame_bytes: self.frame_bytes,
            recv_ns: self.recv_ns,
            latency_ns: self.latency_ns,
            connections: statistics.map_or(0, |s| s.connections),
            bytes_per_s: statistics.map_or(0, |s| s.bytes_per_s),
            connections_for_ip: statistics
                .map(|s| s.connections_for_ip.clone())
                .unwrap_or_default(),
            bytes_per_s_for_ip: statistics
                .map(|s| s.bytes_per_s_for_ip.clone())
                .unwrap_or_default(),
        }
    }
}

/// The connected workers, keyed by UUID. A duplicate UUID is refused at connect time, so each entry
/// maps to exactly one live connection. A connection that goes silent is dropped after
/// [`protocol::WORKER_TIMEOUT`], which frees its UUID. Read by the render loop every tick and
/// written by the worker connections on (dis)connect and per frame — a `std` (sync) `Mutex` because
/// every critical section is a short map op that never crosses an `.await`.
type Workers = Arc<Mutex<HashMap<Uuid, ConnectedWorker>>>;

/// Frame buffers the render loop has merged, for the worker connections to receive their next frame
/// into, so a frame costs no allocation. A buffer is only allocated while the pool is empty, so the
/// pool never holds more buffers than were in use at the peak: about three per worker (one being
/// received, one waiting to be merged and one being merged).
type FramePool = Arc<Mutex<Vec<Vec<TimeTrackingPixel>>>>;

/// How the render loop keeps up, for the web UI's network map. The counters are cumulative.
#[derive(Default)]
struct RenderCounters {
    renders: AtomicU64,
    render_ns: AtomicU64,
}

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
    let frame_pool = FramePool::default();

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
        frame_pool.clone(),
        config,
    ));
    let render_counters = Arc::new(RenderCounters::default());
    let render_task = tokio::spawn(render_loop(
        workers.clone(),
        render_counters.clone(),
        frame_pool,
        render_fb.clone(),
        config,
    ));
    let publish_task = tokio::spawn(publish_statistics(
        statistics.clone(),
        workers.clone(),
        render_counters,
        config.fps,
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
    frame_pool: FramePool,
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
        // On a dual-stack listener, IPv4 workers show up as IPv4-mapped IPv6 addresses
        // (`::ffff:10.0.0.11`). Turn them back into plain IPv4 addresses for the logs and the
        // network map, just like the Pixelflut server does for its clients.
        let peer = SocketAddr::new(peer.ip().to_canonical(), peer.port());

        // The JoinSet keeps finished tasks until they are joined, so reap them here.
        while connections.try_join_next().is_some() {}

        let workers = workers.clone();
        let statistics = statistics.clone();
        let metrics = metrics.clone();
        let frame_pool = frame_pool.clone();
        connections.spawn(async move {
            let result = handle_worker(
                stream,
                peer,
                config,
                &workers,
                &statistics,
                &metrics,
                &frame_pool,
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
    frame_pool: &FramePool,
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
        frame_pool,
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

/// Sends the worker its config, then reads its messages forever: handing each framebuffer to the
/// render loop and recording each statistics snapshot, until the connection drops.
async fn serve_worker(
    connection: &mut Connection<TcpStream>,
    worker_id: Uuid,
    config: WorkerConfig,
    workers: &Workers,
    statistics: &SharedStatistics,
    metrics: &CollectorMetrics,
    frame_pool: &FramePool,
) -> io::Result<()> {
    connection.send_config(config).await?;
    let pixel_count = config.pixel_count();
    let frame_size_bytes = config.frame_size_bytes() as u64;
    // Cache this worker's metric handles once, so the per-frame path skips the label lookup.
    let recorder = metrics.recorder(worker_id);
    let mut frame = take_frame_buffer(frame_pool, pixel_count);

    loop {
        match connection.recv_worker_data(&mut frame).await? {
            WorkerData::Framebuffer {
                recv_duration,
                latency,
            } => {
                recorder.observe_frame(recv_duration, latency, frame_size_bytes);
                // Hand the frame to the render loop. A full frame supersedes the worker's earlier
                // ones, so if the render loop hasn't merged the previous one yet, it's dropped and
                // we receive the next frame into its buffer.
                let superseded = workers
                    .lock()
                    .expect("workers lock poisoned")
                    .get_mut(&worker_id)
                    .and_then(|worker| {
                        worker
                            .link
                            .record_frame(recv_duration, latency, frame_size_bytes);
                        worker.frame.replace(frame)
                    });
                frame = superseded.unwrap_or_else(|| take_frame_buffer(frame_pool, pixel_count));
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

/// Takes a frame buffer from the pool, or allocates one if the pool is empty.
fn take_frame_buffer(frame_pool: &FramePool, pixel_count: usize) -> Vec<TimeTrackingPixel> {
    let pooled = frame_pool.lock().expect("frame pool lock poisoned").pop();
    pooled.unwrap_or_else(|| vec![TimeTrackingPixel::default(); pixel_count])
}

/// Renders at the configured frame rate: folds every framebuffer that arrived since the last tick
/// into the long-term canvas (exact latest-write-per-pixel), draws the canvas to the framebuffer the
/// sinks read, and returns the merged frames' buffers to the pool.
///
/// The canvas is persistent for the whole process lifetime, so it survives traffic gaps and worker
/// restarts: with no new frames it keeps its last contents, and a restarted worker's blank frame
/// can't overwrite live pixels (a blank pixel is never "newer" than real content).
async fn render_loop(
    workers: Workers,
    render_counters: Arc<RenderCounters>,
    frame_pool: FramePool,
    render_fb: Arc<SimpleFrameBuffer>,
    config: WorkerConfig,
) {
    let mut canvas = Canvas::new(config.width as usize, config.height as usize);
    let mut ticker = interval(frame_period(config.fps));
    // Under load, pace renders a period apart rather than bursting to catch up on missed ticks.
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        ticker.tick().await;

        // Take the new frames out under a short lock, then merge outside it so worker connections
        // never block on rendering.
        let frames: Vec<Vec<TimeTrackingPixel>> = workers
            .lock()
            .expect("workers lock poisoned")
            .values_mut()
            .filter_map(|worker| worker.frame.take())
            .collect();
        // Nothing new: the sinks' framebuffer still shows the current canvas.
        if frames.is_empty() {
            continue;
        }

        // Merging and drawing take milliseconds, so they run on the blocking pool instead of
        // stalling a runtime worker thread.
        let render_fb = render_fb.clone();
        let started = Instant::now();
        let (rendered_canvas, merged_frames) = spawn_blocking(move || {
            for frame in &frames {
                canvas.merge(frame);
            }
            canvas.draw_to_framebuffer(&render_fb);
            (canvas, frames)
        })
        .await
        .expect("rendering the canvas panicked");
        render_counters.renders.fetch_add(1, Relaxed);
        render_counters
            .render_ns
            .fetch_add(started.elapsed().as_nanos() as u64, Relaxed);

        canvas = rendered_canvas;
        frame_pool
            .lock()
            .expect("frame pool lock poisoned")
            .extend(merged_frames);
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
///   sinks already consume — so the overlay renders the merged, per-IP view with no extra work. The
///   event also carries the per-worker view as [`ClusterInformation`], for the web UI's network map;
/// - every configured save interval (when enabled), persists the grand totals to the save file so
///   the "big numbers" survive a collector restart.
async fn publish_statistics(
    statistics: SharedStatistics,
    workers: Workers,
    render_counters: Arc<RenderCounters>,
    fps: u32,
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
                // Copy the links out first, so that we never hold both locks at once.
                let links: Vec<(Uuid, WorkerLink)> = workers
                    .lock()
                    .expect("workers lock poisoned")
                    .iter()
                    .map(|(&worker_id, worker)| (worker_id, worker.link))
                    .collect();
                let statistics = statistics
                    .lock()
                    .expect("collector statistics lock poisoned");
                let mut event = statistics.published_event();
                event.cluster = Some(ClusterInformation {
                    timestamp_ns: get_current_ns_since_unix_epoch(),
                    fps,
                    workers: links
                        .iter()
                        .map(|(worker_id, link)| {
                            link.information(*worker_id, statistics.latest(*worker_id))
                        })
                        .collect(),
                    renders: render_counters.renders.load(Relaxed),
                    render_ns: render_counters.render_ns.load(Relaxed),
                });
                drop(statistics);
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

    workers.insert(
        worker_id,
        ConnectedWorker {
            frame: None,
            link: WorkerLink::new(peer),
        },
    );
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

#[cfg(test)]
mod tests {
    use std::net::IpAddr;

    use super::*;

    #[test]
    fn worker_information_keeps_the_clients_of_each_worker_apart() {
        let (w1, w2) = (Uuid::from_u128(1), Uuid::from_u128(2));
        let (v4, v6): (IpAddr, IpAddr) = ("1.2.3.4".parse().unwrap(), "::1".parse().unwrap());
        let clients = |ip: IpAddr, bytes_per_s: u64| StatisticsInformationEvent {
            connections: 1,
            bytes_per_s,
            connections_for_ip: HashMap::from([(ip, 1)]),
            bytes_per_s_for_ip: HashMap::from([(ip, bytes_per_s)]),
            ..Default::default()
        };
        let mut statistics = CollectorStatistics::default();
        statistics.record(w1, clients(v4, 100));
        statistics.record(w2, clients(v6, 200));

        let mut link = WorkerLink::new("[::1]:4000".parse().unwrap());
        link.record_frame(Duration::from_millis(5), Duration::from_millis(7), 64);
        link.record_frame(Duration::from_millis(3), Duration::from_millis(9), 64);

        let first = link.information(w1, statistics.latest(w1));
        assert_eq!(first.id, w1.to_string());
        assert_eq!(first.frames, 2);
        assert_eq!(first.frame_bytes, 128);
        assert_eq!(first.recv_ns, 8_000_000);
        assert_eq!(first.latency_ns, 16_000_000);
        assert_eq!(first.bytes_per_s, 100);
        assert_eq!(first.connections_for_ip, HashMap::from([(v4, 1)]));
        assert_eq!(first.bytes_per_s_for_ip, HashMap::from([(v4, 100)]));

        let second = link.information(w2, statistics.latest(w2));
        assert_eq!(second.connections_for_ip, HashMap::from([(v6, 1)]));
        assert_eq!(second.bytes_per_s_for_ip, HashMap::from([(v6, 200)]));

        // A worker that hasn't sent statistics yet has no clients.
        let fresh = link.information(Uuid::from_u128(3), None);
        assert_eq!(fresh.connections, 0);
        assert!(fresh.connections_for_ip.is_empty());
    }
}
