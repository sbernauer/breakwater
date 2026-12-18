//! Per-band performance metrics of the worker and collector.
//!
//! Everything here is measured once per *band* (≈ fps × workers events/s per node), never per
//! pixel, so it stays entirely off the Pixelflut hot path — a couple of clock reads and a histogram
//! observe per band. Metrics register into the global Prometheus registry; [`serve`] exposes it for
//! scraping, and each role also logs a periodic summary (see the `log_metrics` loops in
//! `worker`/`collector`), so the numbers are available with or without Prometheus.
//!
//! Both roles receive bands — the collector the merged ones, a worker the ones it merges — and
//! measure them the same way, with [`BandReceiveMetrics`]. Only the worker sends and merges bands,
//! see [`WorkerMetrics`].

use std::{collections::HashMap, net::SocketAddr, sync::Mutex, time::Duration};

use breakwater::statistics::StatisticsInformationEvent;
use color_eyre::eyre::{self, Context};
use prometheus_exporter::prometheus::{
    Histogram, HistogramOpts, HistogramVec, IntCounter, IntGauge, IntGaugeVec, register_histogram,
    register_histogram_vec, register_int_counter, register_int_gauge, register_int_gauge_vec,
};
use tokio::sync::broadcast;
use tracing::info;
use uuid::Uuid;

/// How often each role logs a metrics summary.
pub const METRICS_LOG_INTERVAL: Duration = Duration::from_secs(10);

/// Buckets for frame-timing histograms (seconds). A coarse spread covers the fast path (sub-ms
/// frames) and the pathological tail, but the bulk is a fine 20 ms grid across 60–300 ms — the range
/// where real send/receive/latency times actually cluster.
///
/// Without that grid nearly every sample lands in a single 64–128 ms bucket, so `histogram_quantile`
/// interpolates across its whole 64 ms width: the quantile curve sits pinned near the bucket edge
/// and then jumps in coarse steps instead of tracking the real latency. The 20 ms grid resolves it.
fn frame_timing_buckets() -> Vec<f64> {
    let mut buckets = vec![0.001, 0.005, 0.01, 0.025, 0.05];
    // Fine 20 ms grid, 60 ms ..= 300 ms.
    let mut ms: u32 = 60;
    while ms <= 300 {
        buckets.push(f64::from(ms) / 1000.0);
        ms += 20;
    }
    buckets.extend([0.4, 0.5, 0.75, 1.0, 2.0]);
    buckets
}

/// Histogram options for a per-frame duration metric (in seconds), with the shared timing buckets.
fn frame_timing_opts(name: &str, help: &str) -> HistogramOpts {
    HistogramOpts::new(name, help).buckets(frame_timing_buckets())
}

/// Starts the Prometheus HTTP endpoint serving the global registry. Shared by both roles.
pub fn serve(listen_address: SocketAddr) -> eyre::Result<()> {
    prometheus_exporter::start(listen_address)
        .with_context(|| format!("failed to start Prometheus exporter on {listen_address}"))?;
    info!(%listen_address, "Serving Prometheus metrics");
    Ok(())
}

/// Worker-side metrics: pushes to the collector, bands sent to and received from the other workers,
/// and merging this worker's band.
pub struct WorkerMetrics {
    frame_send: Histogram,
    frames_lagged: IntCounter,
    band_send: Histogram,
    band_merge: Histogram,
    /// The bands the other workers send this worker to merge.
    pub bands: BandReceiveMetrics,
}

impl WorkerMetrics {
    pub fn new() -> eyre::Result<Self> {
        Ok(Self {
            frame_send: register_histogram!(frame_timing_opts(
                "deich_worker_frame_send_seconds",
                "Wall-clock time of one push to the collector: merging this worker's band and sending it, plus any rows the collector merges itself",
            ))?,
            frames_lagged: register_int_counter!(
                "deich_worker_frames_lagged_total",
                "Frames skipped versus the target FPS because a prior push overran its slot",
            )?,
            band_send: register_histogram!(frame_timing_opts(
                "deich_worker_band_send_seconds",
                "Wall-clock time to send one band to the worker that merges it (marker + pixels + flush)",
            ))?,
            band_merge: register_histogram!(frame_timing_opts(
                "deich_worker_band_merge_seconds",
                "Time to merge this worker's band from the bands the other workers sent and its own pixels",
            ))?,
            bands: BandReceiveMetrics::new("worker", "sender")?,
        })
    }

    pub fn observe_send(&self, duration: Duration) {
        self.frame_send.observe(duration.as_secs_f64());
    }

    pub fn add_lagged(&self, frames: u64) {
        self.frames_lagged.inc_by(frames);
    }

    pub fn observe_band_send(&self, duration: Duration) {
        self.band_send.observe(duration.as_secs_f64());
    }

    pub fn observe_merge(&self, duration: Duration) {
        self.band_merge.observe(duration.as_secs_f64());
    }

    /// Cumulative (send count, total send seconds); the log loop diffs these into a per-interval mean.
    pub fn send_totals(&self) -> (u64, f64) {
        totals(&self.frame_send)
    }

    /// Cumulative (merge count, total merge seconds), like [`Self::send_totals`].
    pub fn merge_totals(&self) -> (u64, f64) {
        totals(&self.band_merge)
    }

    pub fn lagged_total(&self) -> u64 {
        self.frames_lagged.get()
    }
}

/// A histogram's cumulative (sample count, sample sum).
fn totals(histogram: &Histogram) -> (u64, f64) {
    (histogram.get_sample_count(), histogram.get_sample_sum())
}

/// Metrics of the bands a node receives: per sending worker the time to read a band off the wire and
/// its end-to-end latency, plus the total bytes. The collector receives the workers' merged bands, a
/// worker the bands the other workers send it to merge.
pub struct BandReceiveMetrics {
    recv: HistogramVec,
    latency: HistogramVec,
    ingress_bytes: IntCounter,
    /// Open connections per sender. A sender's series are only removed once its last connection has
    /// closed: after a band map change, a worker's new band connection can open before its old one
    /// has closed, and removing the series then would drop the new connection's observations.
    connections: Mutex<HashMap<Uuid, usize>>,
}

impl BandReceiveMetrics {
    /// Registers the metrics as `deich_<role>_band_*`, with the sending worker in the label
    /// `sender_label`.
    pub fn new(role: &str, sender_label: &str) -> eyre::Result<Self> {
        Ok(Self {
            recv: register_histogram_vec!(
                frame_timing_opts(
                    &format!("deich_{role}_band_recv_seconds"),
                    "Time to read one band's pixels off the wire, per sending worker",
                ),
                &[sender_label],
            )?,
            latency: register_histogram_vec!(
                frame_timing_opts(
                    &format!("deich_{role}_band_latency_seconds"),
                    "Sender send-start to receiver recv-done latency of one band, per sending worker (needs clock sync)",
                ),
                &[sender_label],
            )?,
            ingress_bytes: register_int_counter!(
                format!("deich_{role}_band_ingress_bytes_total"),
                "Total band bytes received from all workers",
            )?,
            connections: Mutex::default(),
        })
    }

    /// Returns a recorder for one connection from `sender`, with its per-label histogram handles
    /// cached, so the per-band hot path avoids a label-map lookup. Call [`Self::forget`] when the
    /// connection closes.
    pub fn recorder(&self, sender: Uuid) -> BandRecorder {
        *self
            .connections
            .lock()
            .expect("band metrics lock poisoned")
            .entry(sender)
            .or_default() += 1;
        let label = sender.to_string();
        BandRecorder {
            recv: self.recv.with_label_values(&[&label]),
            latency: self.latency.with_label_values(&[&label]),
            ingress_bytes: self.ingress_bytes.clone(),
        }
    }

    /// Notes that a connection from `sender` closed. Once none is left, removes its per-label
    /// histograms, so a gone sender leaves no stale series behind. A worker without a persistent id
    /// gets a new one on every restart, so its series would otherwise pile up.
    pub fn forget(&self, sender: Uuid) {
        let mut connections = self.connections.lock().expect("band metrics lock poisoned");
        let Some(count) = connections.get_mut(&sender) else {
            return;
        };
        *count -= 1;
        if *count > 0 {
            return;
        }
        connections.remove(&sender);

        let label = sender.to_string();
        // This only fails if the sender never got its series, e.g. as it never sent a band.
        let _ = self.recv.remove_label_values(&[&label]);
        let _ = self.latency.remove_label_values(&[&label]);
    }

    pub fn ingress_bytes_total(&self) -> u64 {
        self.ingress_bytes.get()
    }
}

/// Per-connection recorder holding one sender's cached metric handles.
pub struct BandRecorder {
    recv: Histogram,
    latency: Histogram,
    ingress_bytes: IntCounter,
}

impl BandRecorder {
    pub fn observe_band(&self, recv: Duration, latency: Duration, bytes: u64) {
        self.recv.observe(recv.as_secs_f64());
        self.latency.observe(latency.as_secs_f64());
        self.ingress_bytes.inc_by(bytes);
    }
}

/// Collector-side per-IP client statistics — bytes, connections and denied connections per IP, plus
/// the connected-address counts. Exposed with the **same metric names and labels as breakwater**
/// (`breakwater_bytes`, `breakwater_connections`, …) so existing breakwater dashboards work against
/// the collector unchanged.
///
/// Fed by the aggregated [`StatisticsInformationEvent`] the collector already publishes: `bytes` and
/// `denied_connections` are the persistent grand totals (monotonic, survive restarts), while
/// `connections` is the live gauge. (breakwater's VNC-only `breakwater_frame` has no meaning here —
/// workers don't render — so it is deliberately omitted.)
pub struct StatisticsMetrics {
    statistics_information_rx: broadcast::Receiver<StatisticsInformationEvent>,

    ips_v6: IntGauge,
    ips_v4: IntGauge,
    statistic_events: IntGauge,

    connections_for_ip: IntGaugeVec,
    denied_connections_for_ip: IntGaugeVec,
    bytes_for_ip: IntGaugeVec,
}

impl StatisticsMetrics {
    pub fn new(
        statistics_information_rx: broadcast::Receiver<StatisticsInformationEvent>,
    ) -> eyre::Result<Self> {
        Ok(Self {
            statistics_information_rx,
            ips_v6: register_int_gauge!(
                "breakwater_ips_v6",
                "Total number of connected IPv6 addresses"
            )?,
            ips_v4: register_int_gauge!(
                "breakwater_ips_v4",
                "Total number of connected IPv4 addresses"
            )?,
            statistic_events: register_int_gauge!(
                "breakwater_statistic_events",
                "Number of statistics events send internally"
            )?,
            connections_for_ip: register_int_gauge_vec!(
                "breakwater_connections",
                "Number of client connections per IP address",
                &["ip"],
            )?,
            denied_connections_for_ip: register_int_gauge_vec!(
                "breakwater_denied_connections",
                "Number of denied connections per IP address because it tried to open too many connections",
                &["ip"],
            )?,
            bytes_for_ip: register_int_gauge_vec!(
                "breakwater_bytes",
                "Number of bytes received per IP address",
                &["ip"],
            )?,
        })
    }

    /// Updates the gauges from each published statistics event until the channel closes. A lag just
    /// means intermediate snapshots were dropped — the next event is fully authoritative, so we skip
    /// the gap and carry on.
    pub async fn run(&mut self) {
        loop {
            match self.statistics_information_rx.recv().await {
                Ok(event) => self.update(&event),
                Err(broadcast::error::RecvError::Lagged(_)) => {}
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    }

    fn update(&self, event: &StatisticsInformationEvent) {
        self.ips_v6.set(i64::from(event.ips_v6));
        self.ips_v4.set(i64::from(event.ips_v4));
        self.statistic_events.set(event.statistic_events as i64);

        // Reset the per-IP vectors before repopulating: an IP that dropped out of the event (e.g.
        // all its connections closed) would otherwise linger at its last value forever. This mirrors
        // breakwater's exporter.
        self.connections_for_ip.reset();
        for (ip, connections) in &event.connections_for_ip {
            self.connections_for_ip
                .with_label_values(&[&ip.to_string()])
                .set(i64::from(*connections));
        }
        self.denied_connections_for_ip.reset();
        for (ip, denied) in &event.denied_connections_for_ip {
            self.denied_connections_for_ip
                .with_label_values(&[&ip.to_string()])
                .set(i64::from(*denied));
        }
        self.bytes_for_ip.reset();
        for (ip, bytes) in &event.bytes_for_ip {
            self.bytes_for_ip
                .with_label_values(&[&ip.to_string()])
                .set(*bytes as i64);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// After a band map change, a sender's new connection can open before its old one closes. The
    /// old one closing must not take the series away from the new one.
    #[test]
    fn a_senders_series_stay_until_its_last_connection_closes() {
        // Registers globally, so no other test may use this role.
        let metrics = BandReceiveMetrics::new("test", "sender").unwrap();
        let sender = Uuid::new_v4();
        let label = sender.to_string();

        let old = metrics.recorder(sender);
        let new = metrics.recorder(sender);
        drop(old);
        metrics.forget(sender);
        new.observe_band(Duration::from_millis(1), Duration::from_millis(2), 8);
        assert_eq!(
            metrics.recv.with_label_values(&[&label]).get_sample_count(),
            1
        );

        metrics.forget(sender);
        // Removed: a lookup now starts a fresh, empty series.
        assert_eq!(
            metrics.recv.with_label_values(&[&label]).get_sample_count(),
            0
        );
    }
}
