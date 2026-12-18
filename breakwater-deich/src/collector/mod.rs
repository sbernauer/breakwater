//! The collector role: coordinates the workers, gathers their merged bands, and on a fixed render
//! cadence merges them into a long-term [`Canvas`] that the sinks display.
//!
//! Every worker registers here with its merge weight. The collector splits the canvas rows into
//! bands in proportion to the weights (see [`assign_bands`]) and pushes the resulting band map to
//! every worker whenever a worker joins or leaves. Each band's owner merges that band from every
//! worker's framebuffer and sends the result here; without any weight, the collector owns all rows
//! and the workers send it their whole framebuffer.
//!
//! There is no frame numbering, window or shared schedule, and the collector never waits for a
//! complete set of bands. Because the canvas merges by absolute per-pixel timestamp
//! (last-write-wins), the collector simply keeps the newest band per worker (see [`BandInbox`]) and
//! folds it in on the next render tick — order and arrival timing don't matter. See [`Canvas`] for
//! the correctness argument and its one exception, writes with the same timestamp.

pub mod stats;

use std::{
    collections::{BTreeMap, HashMap},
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
        ClusterInformation, ReceivedBands, RowBand, STATS_REPORT_INTERVAL, StatisticsEvent,
        StatisticsInformationEvent, StatisticsSaveMode, WorkerInformation,
    },
};
use breakwater_parser::{SimpleFrameBuffer, TimeTrackingPixel, get_current_ns_since_unix_epoch};
use color_eyre::eyre::{self, Context};
use tokio::{
    net::{
        TcpListener, TcpStream,
        tcp::{OwnedReadHalf, OwnedWriteHalf},
    },
    sync::{broadcast, mpsc, watch},
    task::{JoinSet, spawn_blocking},
    time::{MissedTickBehavior, interval, sleep},
};
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::{
    band::{BandInbox, Member, ReceivedBand, assign_bands, unreachable_bands},
    canvas::Canvas,
    cli_args::CollectorCliArgs,
    collector::stats::CollectorStatistics,
    metrics::{self, BandReceiveMetrics, METRICS_LOG_INTERVAL, StatisticsMetrics},
    protocol::{
        self, ACCEPT_ERROR_BACKOFF, BandMap, Connection, Rows, WorkerConfig, WorkerData,
        WorkerStatistics, frame_period,
    },
};

/// The connected workers' merge weights and band addresses, and the band map computed from them.
struct Membership {
    height: u32,
    members: Mutex<BTreeMap<Uuid, Member>>,
    band_map_tx: watch::Sender<BandMap>,
}

impl Membership {
    fn new(height: u32) -> Self {
        Self {
            height,
            members: Mutex::default(),
            band_map_tx: watch::Sender::new(assign_bands(height, &BTreeMap::new())),
        }
    }

    /// Adds a worker and publishes the band map with it. Returns a receiver of the band map whose
    /// current value already includes the worker.
    ///
    /// Warns once a worker's band becomes unreachable for the others, see [`unreachable_bands`].
    fn join(&self, worker_id: Uuid, member: Member) -> watch::Receiver<BandMap> {
        let mut members = self.members.lock().expect("membership lock poisoned");
        let unreachable_before = unreachable_bands(&members);
        members.insert(worker_id, member);
        for unreachable in unreachable_bands(&members) {
            if !unreachable_before.contains(&unreachable) {
                warn!(
                    worker_id = %unreachable,
                    band_address = %members[&unreachable].band_address,
                    "Workers on other hosts can't send this worker its band, as it connected to the \
                    collector at a loopback address. Point its --collector-address at an address \
                    of this host that the other workers can reach"
                );
            }
        }
        self.publish(&members);
        self.band_map_tx.subscribe()
    }

    /// Removes a worker, if it joined, and publishes the band map without it.
    fn leave(&self, worker_id: Uuid) {
        let mut members = self.members.lock().expect("membership lock poisoned");
        if members.remove(&worker_id).is_some() {
            self.publish(&members);
        }
    }

    /// The current band map and every worker's merge weight, taken together so that they match.
    fn snapshot(&self) -> (BandMap, HashMap<Uuid, u32>) {
        let members = self.members.lock().expect("membership lock poisoned");
        let weights = members
            .iter()
            .map(|(&worker_id, member)| (worker_id, member.merge_weight))
            .collect();
        (self.band_map_tx.borrow().clone(), weights)
    }

    /// Publishes the band map for `members`, if it changed. Called with the members locked, so
    /// concurrent joins and leaves publish in the order they happened.
    fn publish(&self, members: &BTreeMap<Uuid, Member>) {
        let band_map = assign_bands(self.height, members);
        self.band_map_tx.send_if_modified(|current| {
            if *current == band_map {
                return false;
            }
            info!(%band_map, "Band map changed");
            *current = band_map;
            true
        });
    }
}

/// A worker's connection to us, as shown on the web UI's network map. The counters are cumulative
/// over the connection, the web UI computes the rates.
#[derive(Clone, Debug)]
struct WorkerLink {
    peer: SocketAddr,
    connected_since_ns: u64,
    frames: u64,
    frame_bytes: u64,
    recv_ns: u64,
    latency_ns: u64,
    /// From the worker's latest statistics.
    received_bands: ReceivedBands,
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
            received_bands: ReceivedBands::default(),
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
        merge_weight: u32,
        band: Option<Rows>,
        statistics: Option<&StatisticsInformationEvent>,
    ) -> WorkerInformation {
        WorkerInformation {
            id: worker_id.to_string(),
            address: self.peer,
            connected_since_ns: self.connected_since_ns,
            merge_weight,
            band: band.map(RowBand::from),
            frames: self.frames,
            frame_bytes: self.frame_bytes,
            recv_ns: self.recv_ns,
            latency_ns: self.latency_ns,
            received_bands: self.received_bands.clone(),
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

/// The connected workers' links, keyed by UUID. Written by the worker connections on (dis)connect
/// and per band, read by [`publish_statistics`] — a `std` (sync) `Mutex` because every critical
/// section is a short map op that never crosses an `.await`.
type Links = Arc<Mutex<HashMap<Uuid, WorkerLink>>>;

/// How the render loop keeps up, for the web UI's network map. The counters are cumulative.
#[derive(Default)]
struct RenderCounters {
    renders: AtomicU64,
    render_ns: AtomicU64,
}

/// Collector-wide statistics, shared between the worker-connection tasks (which feed it) and
/// [`publish_statistics`] (which reads it).
type SharedStatistics = Arc<Mutex<CollectorStatistics>>;

/// Runs the collector until Ctrl-C (or a sink error): accepts worker connections, hands out the band
/// map, stores the newest bands, renders the merged canvas, and publishes aggregated statistics.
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

    let inbox = Arc::new(BandInbox::<Uuid>::default());
    let membership = Arc::new(Membership::new(config.height));
    let links = Links::default();

    let statistics_save_mode = StatisticsSaveMode::from(args.statistics_save_file);
    let statistics: SharedStatistics =
        Arc::new(Mutex::new(restore_statistics(&statistics_save_mode)?));

    let metrics = Arc::new(
        BandReceiveMetrics::new("collector", "worker")
            .context("failed to register collector metrics")?,
    );
    metrics::serve(args.prometheus_listen_address)?;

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
        inbox.clone(),
        membership.clone(),
        links.clone(),
        statistics.clone(),
        metrics.clone(),
        config,
    ));
    let render_counters = Arc::new(RenderCounters::default());
    let render_task = tokio::spawn(render_loop(
        inbox.clone(),
        render_counters.clone(),
        render_fb.clone(),
        config,
    ));
    let publish_task = tokio::spawn(publish_statistics(
        statistics.clone(),
        membership,
        links,
        render_counters,
        config.fps,
        statistics_information_tx,
        statistics_save_mode,
    ));
    let metrics_task = tokio::spawn(log_metrics(metrics.clone(), inbox));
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

/// Persistent per-IP statistics: seeds the grand totals from the save file (if any) so the "big
/// numbers" survive restarts; the live per-worker view is rebuilt as workers (re)connect.
fn restore_statistics(save_mode: &StatisticsSaveMode) -> eyre::Result<CollectorStatistics> {
    match save_mode {
        StatisticsSaveMode::Enabled { save_file, .. } => {
            let save_point = StatisticsInformationEvent::load_from_file(save_file)?;
            info!(%save_file, "Restored statistics from save file");
            Ok(CollectorStatistics::from_save_point(save_point))
        }
        StatisticsSaveMode::Disabled => Ok(CollectorStatistics::default()),
    }
}

/// Accepts worker connections forever, spawning a handler per connection. Never returns; a failed
/// accept is logged and retried. The handlers belong to this future, so aborting its task closes
/// every worker connection.
async fn accept_workers(
    listener: TcpListener,
    inbox: Arc<BandInbox<Uuid>>,
    membership: Arc<Membership>,
    links: Links,
    statistics: SharedStatistics,
    metrics: Arc<BandReceiveMetrics>,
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
        // (`::ffff:10.0.0.11`). Turn them back into plain IPv4 addresses for the logs, the band map
        // and the network map, just like the Pixelflut server does for its clients.
        let peer = SocketAddr::new(peer.ip().to_canonical(), peer.port());

        // The JoinSet keeps finished tasks until they are joined, so reap them here.
        while connections.try_join_next().is_some() {}

        let inbox = inbox.clone();
        let membership = membership.clone();
        let links = links.clone();
        let statistics = statistics.clone();
        let metrics = metrics.clone();
        connections.spawn(async move {
            let result = handle_worker(
                stream,
                peer,
                config,
                &inbox,
                &membership,
                &links,
                &statistics,
                &metrics,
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
/// it (and drops it from the band map, the links and its statistics baseline).
#[expect(
    clippy::too_many_arguments,
    reason = "the collector's shared state, passed down once"
)]
async fn handle_worker(
    stream: TcpStream,
    peer: SocketAddr,
    config: WorkerConfig,
    inbox: &BandInbox<Uuid>,
    membership: &Membership,
    links: &Links,
    statistics: &SharedStatistics,
    metrics: &BandReceiveMetrics,
) -> io::Result<()> {
    let (connection, hello) = protocol::accept(stream).await?;
    let worker_id = hello.worker_id;

    if !inbox.register(worker_id) {
        warn!(
            %worker_id,
            %peer,
            "Worker id is already connected; refusing this duplicate connection"
        );
        // Returning drops `connection`, which closes it.
        return Ok(());
    }

    // Other workers reach this one's band port at the IP its control connection comes from.
    let member = Member {
        merge_weight: hello.merge_weight,
        band_address: SocketAddr::new(peer.ip(), hello.band_port),
    };
    links
        .lock()
        .expect("links lock poisoned")
        .insert(worker_id, WorkerLink::new(peer));
    info!(
        %worker_id,
        %peer,
        merge_weight = member.merge_weight,
        connected_workers = inbox.sender_count(),
        "Worker connected"
    );

    let result = serve_worker(
        connection, worker_id, member, config, inbox, membership, links, statistics, metrics,
    )
    .await;

    // Before deregistering: until then no new connection with this id can register and create the
    // series again, which this would remove.
    metrics.forget(worker_id);
    membership.leave(worker_id);
    links
        .lock()
        .expect("links lock poisoned")
        .remove(&worker_id);
    inbox.deregister(&worker_id);
    // Drop this worker's baseline so its next session accumulates from zero; its already-folded
    // grand totals stay.
    statistics
        .lock()
        .expect("collector statistics lock poisoned")
        .forget(worker_id);
    info!(
        %worker_id,
        %peer,
        connected_workers = inbox.sender_count(),
        "Worker disconnected"
    );
    result
}

/// Sends the worker its config, adds it to the band map, then at the same time sends it every band
/// map change and reads its messages, until the connection drops.
#[expect(
    clippy::too_many_arguments,
    reason = "the connection's shared state, passed down once"
)]
async fn serve_worker(
    mut connection: Connection<TcpStream>,
    worker_id: Uuid,
    member: Member,
    config: WorkerConfig,
    inbox: &BandInbox<Uuid>,
    membership: &Membership,
    links: &Links,
    statistics: &SharedStatistics,
    metrics: &BandReceiveMetrics,
) -> io::Result<()> {
    connection.send_config(config).await?;
    // Only join now: the worker can't use a band map before it has its config.
    let band_map_rx = membership.join(worker_id, member);

    let (reader, writer) = connection.into_split();
    tokio::select! {
        result = receive_from_worker(reader, worker_id, config, inbox, links, statistics, metrics) => result,
        result = send_band_maps(writer, band_map_rx) => result,
    }
}

/// Sends the worker the current band map, and then every change of it, until sending fails.
async fn send_band_maps(
    mut connection: Connection<OwnedWriteHalf>,
    mut band_map_rx: watch::Receiver<BandMap>,
) -> io::Result<()> {
    loop {
        let band_map = band_map_rx.borrow_and_update().clone();
        connection.send_band_map(&band_map).await?;
        band_map_rx
            .changed()
            .await
            .expect("the membership outlives every worker connection");
    }
}

/// Reads the worker's messages forever: handing each band to the render loop and recording each
/// statistics snapshot, until the connection drops.
async fn receive_from_worker(
    mut connection: Connection<OwnedReadHalf>,
    worker_id: Uuid,
    config: WorkerConfig,
    inbox: &BandInbox<Uuid>,
    links: &Links,
    statistics: &SharedStatistics,
    metrics: &BandReceiveMetrics,
) -> io::Result<()> {
    // Cache this worker's metric handles once, so the per-band path skips the label lookup.
    let recorder = metrics.recorder(worker_id);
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
                if let Some(link) = links
                    .lock()
                    .expect("links lock poisoned")
                    .get_mut(&worker_id)
                {
                    link.record_frame(recv_duration, latency, bytes);
                }
                // Hand the band to the render loop, and receive the next one into the buffer of the
                // band it superseded, if the render loop hasn't merged that one yet.
                buffer = inbox.put(&worker_id, ReceivedBand { pixels, buffer });
            }
            WorkerData::Statistics(worker_statistics) => {
                let WorkerStatistics {
                    clients,
                    received_bands,
                } = *worker_statistics;
                // Fold this snapshot's increase into the grand totals; the publisher reads the
                // result on its next tick.
                statistics
                    .lock()
                    .expect("collector statistics lock poisoned")
                    .record(worker_id, clients);
                if let Some(link) = links
                    .lock()
                    .expect("links lock poisoned")
                    .get_mut(&worker_id)
                {
                    link.received_bands = received_bands;
                }
            }
        }
    }
}

/// Renders at the configured frame rate: folds every band that arrived since the last tick into the
/// long-term canvas (exact latest-write-per-pixel), draws the canvas to the framebuffer the sinks
/// read, and returns the merged bands' buffers to the pool.
///
/// The canvas is persistent for the whole process lifetime, so it survives traffic gaps, worker
/// restarts and band map changes: with no new bands it keeps its last contents, and a restarted
/// worker's or new band owner's blank pixels can't overwrite live ones (a blank pixel is never
/// "newer" than real content).
async fn render_loop(
    inbox: Arc<BandInbox<Uuid>>,
    render_counters: Arc<RenderCounters>,
    render_fb: Arc<SimpleFrameBuffer>,
    config: WorkerConfig,
) {
    let mut canvas = Canvas::new(0..config.pixel_count());
    let mut ticker = interval(frame_period(config.fps));
    // Under load, pace renders a period apart rather than bursting to catch up on missed ticks.
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);

    loop {
        ticker.tick().await;

        // Take the new bands out under a short lock, then merge outside it so worker connections
        // never block on rendering.
        let bands = inbox.take_all();
        // Nothing new: the sinks' framebuffer still shows the current canvas.
        if bands.is_empty() {
            continue;
        }

        // Merging and drawing take milliseconds, so they run on the blocking pool instead of
        // stalling a runtime worker thread.
        let render_fb = render_fb.clone();
        let started = Instant::now();
        let (rendered_canvas, merged_bands) = spawn_blocking(move || {
            for band in &bands {
                canvas.merge(band.pixels.start, band.pixels());
            }
            canvas.draw_to_framebuffer(&render_fb);
            (canvas, bands)
        })
        .await
        .expect("rendering the canvas panicked");
        render_counters.renders.fetch_add(1, Relaxed);
        render_counters
            .render_ns
            .fetch_add(started.elapsed().as_nanos() as u64, Relaxed);

        canvas = rendered_canvas;
        inbox.recycle(merged_bands);
    }
}

/// Logs a per-interval summary of collector ingress (bytes/s and the implied link utilisation) plus
/// the live worker count. Per-worker receive time and end-to-end latency live in the Prometheus
/// histograms; this is just the at-a-glance "is the collector link keeping up" line. Never returns.
async fn log_metrics(metrics: Arc<BandReceiveMetrics>, inbox: Arc<BandInbox<Uuid>>) {
    let mut ticker = interval(METRICS_LOG_INTERVAL);
    let interval_secs = METRICS_LOG_INTERVAL.as_secs().max(1);
    let mut previous_bytes = 0u64;

    loop {
        ticker.tick().await;

        let bytes = metrics.ingress_bytes_total();
        let delta = bytes.saturating_sub(previous_bytes);
        previous_bytes = bytes;
        let mb_per_s = delta as f64 / interval_secs as f64 / 1_000_000.0;
        let connected = inbox.sender_count();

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
    membership: Arc<Membership>,
    links: Links,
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
                // Copy the band map and the links out first, so that we never hold two locks at once.
                let (band_map, weights) = membership.snapshot();
                let links: Vec<(Uuid, WorkerLink)> = links
                    .lock()
                    .expect("links lock poisoned")
                    .iter()
                    .map(|(&worker_id, link)| (worker_id, link.clone()))
                    .collect();
                let statistics = statistics
                    .lock()
                    .expect("collector statistics lock poisoned");
                let mut event = statistics.published_event();
                event.cluster = Some(ClusterInformation {
                    timestamp_ns: get_current_ns_since_unix_epoch(),
                    fps,
                    workers: links
                        .into_iter()
                        .map(|(worker_id, link)| {
                            link.information(
                                worker_id,
                                weights.get(&worker_id).copied().unwrap_or_default(),
                                band_map.rows_of(worker_id),
                                statistics.latest(worker_id),
                            )
                        })
                        .collect(),
                    collector_band: band_map.collector_rows().next().map(RowBand::from),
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

        let band = Rows { first: 2, count: 3 };
        let first = link.information(w1, 4, Some(band), statistics.latest(w1));
        assert_eq!(first.id, w1.to_string());
        assert_eq!(first.merge_weight, 4);
        assert!(matches!(first.band, Some(RowBand { first: 2, count: 3 })));
        assert_eq!(first.frames, 2);
        assert_eq!(first.frame_bytes, 128);
        assert_eq!(first.recv_ns, 8_000_000);
        assert_eq!(first.latency_ns, 16_000_000);
        assert_eq!(first.bytes_per_s, 100);
        assert_eq!(first.connections_for_ip, HashMap::from([(v4, 1)]));
        assert_eq!(first.bytes_per_s_for_ip, HashMap::from([(v4, 100)]));

        let second = link.information(w2, 0, None, statistics.latest(w2));
        assert!(second.band.is_none());
        assert_eq!(second.connections_for_ip, HashMap::from([(v6, 1)]));
        assert_eq!(second.bytes_per_s_for_ip, HashMap::from([(v6, 200)]));

        // A worker that hasn't sent statistics yet has no clients.
        let fresh = link.information(Uuid::from_u128(3), 1, None, None);
        assert_eq!(fresh.connections, 0);
        assert!(fresh.connections_for_ip.is_empty());
    }
}
