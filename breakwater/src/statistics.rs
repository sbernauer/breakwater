use std::{
    cmp::max,
    collections::{HashMap, hash_map::Entry},
    fs::File,
    io,
    net::{IpAddr, SocketAddr},
    time::Duration,
};

use color_eyre::eyre::{self, Context};
use serde::{Deserialize, Serialize};
use simple_moving_average::{SMA, SingleSumSMA};
use tokio::{
    sync::{broadcast, mpsc},
    time::interval,
};
use tracing::info;

use crate::cli_args::StatisticsSaveFileCliArgs;

pub const STATS_REPORT_INTERVAL: Duration = Duration::from_secs(1);
pub const STATS_SLIDING_WINDOW_SIZE: usize = 5;
pub const STATISTICS_SEND_ERR: &str = "failed to send on statistics channel";
pub const STATISTICS_INFO_SEND_ERR: &str = "failed to send on statistics information channel";
#[cfg(feature = "vnc")]
pub const STATISTICS_INFO_RECV_ERR: &str = "failed to receive on statistics information channel";

#[derive(Debug)]
pub enum StatisticsEvent {
    ConnectionCreated {
        ip: IpAddr,
    },
    ConnectionClosed {
        ip: IpAddr,
    },
    ConnectionDenied {
        ip: IpAddr,
    },
    BytesRead {
        ip: IpAddr,
        bytes: u64,
    },
    #[cfg(feature = "vnc")]
    VncFrameRendered,
}

pub enum StatisticsSaveMode {
    Disabled,
    Enabled {
        save_file: String,
        interval: Duration,
    },
}

impl From<StatisticsSaveFileCliArgs> for StatisticsSaveMode {
    fn from(cli_args: StatisticsSaveFileCliArgs) -> Self {
        if cli_args.disable_statistics_save_file {
            StatisticsSaveMode::Disabled
        } else {
            StatisticsSaveMode::Enabled {
                save_file: cli_args.statistics_save_file,
                interval: *cli_args.statistics_save_interval,
            }
        }
    }
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct StatisticsInformationEvent {
    pub frame: u64,
    pub connections: u32,
    pub ips_v6: u32,
    pub ips_v4: u32,
    pub bytes: u64,
    pub fps: u64,
    pub bytes_per_s: u64,

    pub connections_for_ip: HashMap<IpAddr, u32>,
    pub denied_connections_for_ip: HashMap<IpAddr, u32>,
    pub bytes_for_ip: HashMap<IpAddr, u64>,
    pub bytes_per_s_for_ip: HashMap<IpAddr, u64>,

    pub statistic_events: u64,

    /// The workers of a distributed setup and the traffic between them, for the web UI's network
    /// map. Only set by the breakwater-deich collector, `None` everywhere else.
    ///
    /// This struct is also sent from deich workers to the collector with postcard, which can't skip
    /// fields, so this must not use `skip_serializing_if`. The `default` keeps save files from before
    /// this field loadable.
    #[serde(default)]
    pub cluster: Option<ClusterInformation>,
}

/// A snapshot of a distributed setup: the workers and what flows through them.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ClusterInformation {
    /// The collector's clock (ns since the UNIX epoch) when it took this snapshot. The web UI
    /// computes rates from the cumulative worker counters over the time between two snapshots.
    pub timestamp_ns: u64,
    /// The frame rate the workers send their bands at, and the collector renders at.
    pub fps: u32,
    pub workers: Vec<WorkerInformation>,
    /// The rows the collector merges itself, because no worker has a merge weight. `None` while the
    /// workers merge every row.
    pub collector_band: Option<RowBand>,
    /// How often the collector merged new bands into its canvas and drew it.
    pub renders: u64,
    /// Total time spent on these renders. Its increase over the elapsed time is how busy rendering
    /// keeps the collector: close to 100%, it renders less often than `fps`.
    pub render_ns: u64,
}

/// One worker as the collector sees it.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WorkerInformation {
    pub id: String,
    /// The worker's end of its connection to the collector.
    pub address: SocketAddr,
    /// When the worker connected (ns since the UNIX epoch). Changes when the worker reconnects,
    /// which also resets the cumulative counters below.
    pub connected_since_ns: u64,

    /// The worker's share of the rows to merge, relative to the other workers' weights.
    pub merge_weight: u32,
    /// The rows the worker merges from every worker's framebuffer and sends to the collector. `None`
    /// if it merges none.
    pub band: Option<RowBand>,

    /// Number of bands received from this worker: its merged band, or, if the collector merges rows
    /// itself, its pixels of those rows.
    pub frames: u64,
    /// Bytes of these bands.
    pub frame_bytes: u64,
    /// Total time spent reading these bands off the wire. Its increase over the elapsed time is how
    /// busy the link from this worker is.
    pub recv_ns: u64,
    /// Sum of the latencies from the worker starting to send a band until the collector has received
    /// it. Only meaningful if the clocks of worker and collector are in sync.
    pub latency_ns: u64,

    /// The bands the other workers sent this worker for its rows, from its latest statistics.
    pub received_bands: ReceivedBands,

    /// The worker's Pixelflut clients, from its latest statistics.
    pub connections: u32,
    pub bytes_per_s: u64,
    pub connections_for_ip: HashMap<IpAddr, u32>,
    pub bytes_per_s_for_ip: HashMap<IpAddr, u64>,
}

/// The bands a worker received from the other workers for its rows, as cumulative counters per
/// sender. The web UI computes the rates over the time between two snapshots, on the receiving
/// worker's clock.
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
pub struct ReceivedBands {
    /// The receiving worker's clock (ns since the UNIX epoch) when it took this snapshot.
    pub timestamp_ns: u64,
    /// The workers that have a band connection to it open.
    pub senders: Vec<BandSenderInformation>,
}

/// The bands one worker received from another.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BandSenderInformation {
    /// The sending worker's id.
    pub id: String,
    /// When the receiver started counting (ns since the UNIX epoch). Changes when the counters below
    /// start over, which they do whenever the sender had no connection open for a moment, e.g.
    /// after a band map change.
    pub connected_since_ns: u64,
    pub bands: u64,
    /// Bytes of these bands.
    pub bytes: u64,
    /// Total time spent reading these bands off the wire.
    pub recv_ns: u64,
    /// Sum of the latencies from the sender starting to send a band until it was received. Only
    /// meaningful if the clocks of both workers are in sync.
    pub latency_ns: u64,
}

/// A band of canvas rows: `count` rows starting at row `first`.
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub struct RowBand {
    pub first: u32,
    pub count: u32,
}

#[expect(clippy::struct_field_names)]
pub struct Statistics {
    statistics_rx: mpsc::Receiver<StatisticsEvent>,
    statistics_information_tx: broadcast::Sender<StatisticsInformationEvent>,
    statistic_events: u64,

    frame: u64,
    connections_for_ip: HashMap<IpAddr, u32>,
    denied_connections_for_ip: HashMap<IpAddr, u32>,
    bytes_for_ip: HashMap<IpAddr, u64>,

    bytes_per_s_window: SingleSumSMA<u64, u64, STATS_SLIDING_WINDOW_SIZE>,
    bytes_per_s_for_ip_window: HashMap<IpAddr, SingleSumSMA<u64, u64, STATS_SLIDING_WINDOW_SIZE>>,
    fps_window: SingleSumSMA<u64, u64, STATS_SLIDING_WINDOW_SIZE>,

    statistics_save_mode: StatisticsSaveMode,
    save_point: StatisticsInformationEvent,
}

impl StatisticsInformationEvent {
    pub fn save_to_file(&self, file_name: &str) -> eyre::Result<()> {
        // TODO Check if we can use tokio's File here. This needs some integration with serde_json though
        // This operation is also called very infrequently
        let file = File::create(file_name)
            .with_context(|| format!("failed to create statistics save file at {file_name}"))?;
        serde_json::to_writer(file, &self)
            .with_context(|| format!("failed to write statistics to file at {file_name}"))?;

        Ok(())
    }

    /// Loads a save point from the given file.
    ///
    /// Returns an all-zero save point if the file does not exist (e.g. on first start), but raises
    /// an error if the file exists but can not be read or parsed. Otherwise a corrupted or outdated
    /// save file (e.g. after adding a new mandatory field) would be silently ignored and
    /// subsequently overwritten, losing all previously collected statistics.
    pub fn load_from_file(file_name: &str) -> eyre::Result<Self> {
        let file = match File::open(file_name) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                info!(
                    file_name,
                    "no statistics save file found, starting with empty statistics"
                );
                return Ok(Self::default());
            }
            Err(e) => {
                return Err(e)
                    .with_context(|| format!("failed to load statistics from file '{file_name}'"));
            }
        };
        serde_json::from_reader(file)
            .with_context(|| format!("failed to deserialize statistics from file '{file_name}'. \
            It could totally be the case that it was written by an older version of breakwater and is therefore missing new required fields. \
            Please either delete the statistics file (in case you don't care about it) or manually migrate it to the new version."))
    }
}

impl Statistics {
    pub fn new(
        statistics_rx: mpsc::Receiver<StatisticsEvent>,
        statistics_information_tx: broadcast::Sender<StatisticsInformationEvent>,
        statistics_save_mode: StatisticsSaveMode,
    ) -> eyre::Result<Self> {
        let save_point = match &statistics_save_mode {
            StatisticsSaveMode::Disabled => StatisticsInformationEvent::default(),
            StatisticsSaveMode::Enabled { save_file, .. } => {
                StatisticsInformationEvent::load_from_file(save_file)?
            }
        };

        Ok(Statistics {
            statistics_rx,
            statistics_information_tx,
            statistic_events: save_point.statistic_events,
            frame: save_point.frame,
            connections_for_ip: HashMap::new(),
            denied_connections_for_ip: HashMap::new(),
            bytes_for_ip: save_point.bytes_for_ip.clone(),
            bytes_per_s_window: SingleSumSMA::new(),
            bytes_per_s_for_ip_window: HashMap::new(),
            fps_window: SingleSumSMA::new(),
            statistics_save_mode,
            save_point,
        })
    }

    pub async fn run(&mut self) -> eyre::Result<()> {
        let mut statistics_information_event = self.save_point.clone();

        let mut stats_report = interval(STATS_REPORT_INTERVAL);
        let (mut stats_save, save_file) = match &self.statistics_save_mode {
            StatisticsSaveMode::Disabled => (interval(Duration::MAX), None),
            StatisticsSaveMode::Enabled {
                save_file,
                interval: interval_duration,
            } => (interval(*interval_duration), Some(save_file.clone())),
        };

        // We don't want to save the stats immediately, so we need to tick once.
        stats_save.tick().await;

        loop {
            tokio::select! {
                // Cancellation safety: mpsc::Receiver::recv is cancellation safe
                maybe_event = self.statistics_rx.recv() => {
                    let Some(event) = maybe_event else {
                        // `self.statistics_rx` is closed, program is terminating
                        return Ok(());
                    };
                    self.process_statistics_event(&event);
                },
                // Cancellation safety: This method is cancellation safe. If tick is used as the branch in a tokio::select!
                // and another branch completes first, then no tick has been consumed.
                _ = stats_report.tick() => {
                    statistics_information_event = self.calculate_statistics_information_event(
                        &statistics_information_event,
                        STATS_REPORT_INTERVAL,
                    );
                    self.statistics_information_tx
                        .send(statistics_information_event.clone())
                        .map_err(Box::new)
                        .context(STATISTICS_INFO_SEND_ERR)?;
                },
                // Cancellation safety: This method is cancellation safe. If tick is used as the branch in a tokio::select!
                // and another branch completes first, then no tick has been consumed.
                _ = stats_save.tick() => {
                    if let Some(save_file) = &save_file {
                        statistics_information_event.save_to_file(save_file)?;
                    }
                },
            };
        }
    }

    fn process_statistics_event(&mut self, event: &StatisticsEvent) {
        self.statistic_events += 1;
        match event {
            StatisticsEvent::ConnectionCreated { ip } => {
                *self.connections_for_ip.entry(*ip).or_insert(0) += 1;
            }
            StatisticsEvent::ConnectionClosed { ip } => {
                if let Entry::Occupied(mut o) = self.connections_for_ip.entry(*ip) {
                    let connections = o.get_mut();
                    *connections -= 1;
                    if *connections == 0 {
                        o.remove_entry();
                    }
                }
            }
            StatisticsEvent::ConnectionDenied { ip } => {
                *self.denied_connections_for_ip.entry(*ip).or_insert(0) += 1;
            }
            StatisticsEvent::BytesRead { ip, bytes } => {
                *self.bytes_for_ip.entry(*ip).or_insert(0) += bytes;
            }
            #[cfg(feature = "vnc")]
            StatisticsEvent::VncFrameRendered => self.frame += 1,
        }
    }

    fn calculate_statistics_information_event(
        &mut self,
        prev: &StatisticsInformationEvent,
        elapsed: Duration,
    ) -> StatisticsInformationEvent {
        let elapsed_ms = max(1, elapsed.as_millis()) as u64;
        let frame = self.frame;
        let connections = self.connections_for_ip.values().sum();
        let [ips_v6, ips_v4] = self
            .connections_for_ip
            .keys()
            .fold([0, 0], |[v6, v4], e| match e {
                IpAddr::V6(_) => [v6 + 1, v4],
                IpAddr::V4(_) => [v6, v4 + 1],
            });
        let bytes = self.bytes_for_ip.values().sum();
        self.bytes_per_s_window
            .add_sample((bytes - prev.bytes) * 1000 / elapsed_ms);
        for (ip, bytes) in &self.bytes_for_ip {
            if let Some(prev_bytes) = prev.bytes_for_ip.get(ip) {
                self.bytes_per_s_for_ip_window
                    .entry(*ip)
                    .or_insert_with(SingleSumSMA::new)
                    .add_sample((bytes - prev_bytes) * 1000 / elapsed_ms);
            }
        }
        // Drop windows that have decayed to zero, so the map stays bounded to recently-active IPs
        // rather than every IP ever seen. We tried this HashMap differently than others, as this
        // metric is concerned about traffic levels, not a cumulative sum - where all entries matter
        // forever.
        self.bytes_per_s_for_ip_window
            .retain(|_, window| window.get_average() > 0);

        self.fps_window
            .add_sample((frame - prev.frame) * 1000 / elapsed_ms);
        let statistic_events = self.statistic_events;

        StatisticsInformationEvent {
            frame,
            connections,
            ips_v6,
            ips_v4,
            bytes,
            fps: self.fps_window.get_average(),
            bytes_per_s: self.bytes_per_s_window.get_average(),
            connections_for_ip: self.connections_for_ip.clone(),
            denied_connections_for_ip: self.denied_connections_for_ip.clone(),
            bytes_for_ip: self.bytes_for_ip.clone(),
            bytes_per_s_for_ip: self
                .bytes_per_s_for_ip_window
                .iter()
                .map(|(ip, bytes_per_s)| (*ip, bytes_per_s.get_average()))
                .collect(),
            statistic_events,
            cluster: None,
        }
    }
}
