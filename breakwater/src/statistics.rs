use std::{
    cmp::max,
    collections::{HashMap, hash_map::Entry},
    fs::{self, File, OpenOptions},
    io::{self, Write},
    net::IpAddr,
    path::{Path, PathBuf},
    time::Duration,
};

use color_eyre::eyre::{self, Context};
use serde::{Deserialize, Serialize};
use simple_moving_average::{SMA, SingleSumSMA};
use tokio::{
    sync::{broadcast, mpsc},
    task::{JoinHandle, spawn_blocking},
    time::interval,
};
use tracing::info;

use crate::cli_args::StatisticsSaveFileCliArgs;

pub const STATS_REPORT_INTERVAL: Duration = Duration::from_secs(1);
pub const STATS_SLIDING_WINDOW_SIZE: usize = 5;
pub const STATISTICS_SEND_ERR: &str = "failed to send on statistics channel";
pub const STATISTICS_INFO_SEND_ERR: &str = "failed to send on statistics information channel";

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
        let json = serde_json::to_vec(self).context("failed to serialize statistics")?;
        write_file(Path::new(file_name), &json)
            .with_context(|| format!("failed to write statistics to file at {file_name}"))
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

/// Writes the file. If possible, the old content stays intact if we fail or get killed midway.
fn write_file(path: &Path, content: &[u8]) -> io::Result<()> {
    // Renaming would replace a symlink instead of the file it points to
    let path = fs::canonicalize(path).unwrap_or_else(|_| path.to_owned());
    let mut tmp_path = path.clone().into_os_string();
    tmp_path.push(".tmp");
    let tmp_path = PathBuf::from(tmp_path);

    let result = create_replacement(&path, &tmp_path).and_then(|mut tmp_file| {
        tmp_file.write_all(content)?;
        // Without this, the file could be empty after a power loss
        tmp_file.sync_all()?;
        fs::rename(&tmp_path, &path)
    });
    let Err(err) = result else {
        return Ok(());
    };

    let _ = fs::remove_file(&tmp_path);
    match err.kind() {
        // The file can't be replaced, e.g. because it is mounted into a container. We might still be
        // able to write to it. Don't try that after other errors: If e.g. the disk is full or broken,
        // it would destroy the old content.
        io::ErrorKind::AlreadyExists
        | io::ErrorKind::CrossesDevices
        | io::ErrorKind::InvalidFilename
        | io::ErrorKind::PermissionDenied
        | io::ErrorKind::ReadOnlyFilesystem
        | io::ErrorKind::ResourceBusy
        | io::ErrorKind::Unsupported => fs::write(&path, content),
        _ => Err(err),
    }
}

/// Creates an empty file that can replace the existing file (if any). It has the same owner and
/// permissions, but no ACLs or extended attributes. Fails if that's not possible.
fn create_replacement(path: &Path, tmp_path: &Path) -> io::Result<File> {
    if path.is_symlink() {
        // The target doesn't exist, otherwise we would have got its path
        return Err(io::ErrorKind::Unsupported.into());
    }

    // Could be left over if we got killed
    let _ = fs::remove_file(tmp_path);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);

    // Renaming would replace read-only files as well, so check that we are allowed to write to it
    let existing = match OpenOptions::new().write(true).open(path) {
        Ok(existing) => existing.metadata()?,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return options.open(tmp_path),
        Err(err) => return Err(err),
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
        options.mode(existing.mode());
    }
    let tmp_file = options.open(tmp_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let new = tmp_file.metadata()?;
        if (new.dev(), new.uid(), new.gid()) != (existing.dev(), existing.uid(), existing.gid()) {
            return Err(io::ErrorKind::Unsupported.into());
        }
    }
    // The umask might have removed some permissions
    tmp_file.set_permissions(existing.permissions())?;

    Ok(tmp_file)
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
            denied_connections_for_ip: save_point.denied_connections_for_ip.clone(),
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

        let mut save_task: Option<JoinHandle<()>> = None;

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
                    // Saving can take a while, e.g. on a busy disk. All connections send us their statistics, so
                    // they would have to wait as well. Skip this save if the last one is still running.
                    if let Some(save_file) = &save_file
                        && save_task.as_ref().is_none_or(JoinHandle::is_finished)
                    {
                        let save_file = save_file.clone();
                        let statistics = statistics_information_event.clone();
                        save_task = Some(tokio::spawn(async move {
                            // This panics if the OS can't start another thread, so don't call it outside of
                            // this task
                            let result = spawn_blocking(move || statistics.save_to_file(&save_file)).await;
                            // Don't stop because of e.g. a full disk
                            if let Err(err) = result.context("the save task failed").flatten() {
                                tracing::error!(?err, "failed to save statistics, retrying at the next interval");
                            }
                        }));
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A directory that is removed at the end of the test, also if it fails
    struct TestDir(PathBuf);

    impl TestDir {
        fn new(test: &str) -> Self {
            let path =
                std::env::temp_dir().join(format!("breakwater-{test}-{}", std::process::id()));
            fs::create_dir(&path).expect("the temporary directory should be writable");
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn save_point(bytes: u64) -> StatisticsInformationEvent {
        StatisticsInformationEvent {
            bytes,
            ..Default::default()
        }
    }

    fn load_bytes(save_file: &str) -> u64 {
        StatisticsInformationEvent::load_from_file(save_file)
            .expect("the save file should be readable")
            .bytes
    }

    #[test]
    fn save_does_not_touch_old_content() {
        let dir = TestDir::new("old-content");
        let save_file = dir.0.join("statistics.json").display().to_string();
        let old = dir.0.join("old.json").display().to_string();
        save_point(1)
            .save_to_file(&save_file)
            .expect("the directory should be writable");
        fs::hard_link(&save_file, &old).expect("the directory should be writable");

        save_point(2)
            .save_to_file(&save_file)
            .expect("the directory should be writable");

        assert_eq!(load_bytes(&save_file), 2);
        assert_eq!(load_bytes(&old), 1);
    }

    #[test]
    fn save_does_not_replace_read_only_file() {
        let dir = TestDir::new("read-only-file");
        let path = dir.0.join("statistics.json");
        let save_file = path.display().to_string();
        save_point(1)
            .save_to_file(&save_file)
            .expect("the directory should be writable");
        let writable = fs::metadata(&path)
            .expect("the file should exist")
            .permissions();
        let mut read_only = writable.clone();
        read_only.set_readonly(true);
        fs::set_permissions(&path, read_only).expect("we own the file");
        // Root can write to it anyway
        let is_root = OpenOptions::new().write(true).open(&path).is_ok();

        let result = save_point(2).save_to_file(&save_file);
        // Windows can't remove read-only files
        fs::set_permissions(&path, writable).expect("we own the file");

        assert_eq!(result.is_ok(), is_root);
        assert_eq!(load_bytes(&save_file), if is_root { 2 } else { 1 });
    }

    #[test]
    fn saves_if_temporary_file_can_not_be_created() {
        let dir = TestDir::new("blocked-temporary-file");
        let save_file = dir.0.join("statistics.json").display().to_string();
        // We can't remove a directory like a file
        fs::create_dir(format!("{save_file}.tmp")).expect("the directory should be writable");

        save_point(1)
            .save_to_file(&save_file)
            .expect("the save file is writable");

        assert_eq!(load_bytes(&save_file), 1);
    }

    #[cfg(unix)]
    #[test]
    fn save_creates_target_of_symlink() {
        let dir = TestDir::new("missing-target");
        let target = dir.0.join("target.json");
        let save_file = dir.0.join("statistics.json");
        std::os::unix::fs::symlink(&target, &save_file).expect("the directory should be writable");

        save_point(1)
            .save_to_file(&save_file.display().to_string())
            .expect("the directory should be writable");

        assert!(save_file.is_symlink());
        assert_eq!(load_bytes(&target.display().to_string()), 1);
    }

    #[cfg(unix)]
    #[test]
    fn saves_to_file_that_can_not_be_replaced() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TestDir::new("read-only-directory");
        let save_file = dir.0.join("statistics.json").display().to_string();
        save_point(1)
            .save_to_file(&save_file)
            .expect("the directory should be writable");

        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o555))
            .expect("we own the directory");
        let result = save_point(2).save_to_file(&save_file);
        // Otherwise the directory can't be removed
        fs::set_permissions(&dir.0, fs::Permissions::from_mode(0o755))
            .expect("we own the directory");

        result.expect("the file itself is still writable");
        assert_eq!(load_bytes(&save_file), 2);
    }

    #[cfg(unix)]
    #[test]
    fn save_keeps_symlink_and_permissions() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let dir = TestDir::new("symlink");
        let target = dir.0.join("target.json");
        let save_file = dir.0.join("statistics.json");
        fs::write(&target, "").expect("the directory should be writable");
        fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).expect("we own the file");
        symlink(&target, &save_file).expect("the directory should be writable");

        save_point(1)
            .save_to_file(&save_file.display().to_string())
            .expect("the directory should be writable");

        assert!(save_file.is_symlink());
        assert_eq!(load_bytes(&target.display().to_string()), 1);
        let permissions = fs::metadata(&target)
            .expect("the file should still exist")
            .permissions();
        assert_eq!(permissions.mode() & 0o777, 0o600);
    }

    #[tokio::test]
    async fn keeps_running_if_saving_fails() {
        // The senders and receivers need to stay alive, otherwise `run` stops as well
        let (_statistics_tx, statistics_rx) = mpsc::channel(1);
        let (statistics_information_tx, _statistics_information_rx) = broadcast::channel(1);
        let mut statistics = Statistics::new(
            statistics_rx,
            statistics_information_tx,
            StatisticsSaveMode::Enabled {
                save_file: "/this/directory/does/not/exist/statistics.json".to_string(),
                interval: Duration::from_millis(1),
            },
        )
        .expect("a missing save file is not an error");

        // `run` only returns if it stops, so hitting the timeout means that it's still running
        let result = tokio::time::timeout(Duration::from_millis(100), statistics.run()).await;
        assert!(result.is_err(), "statistics stopped: {result:?}");
    }

    #[test]
    fn restores_statistics_from_save_file() {
        let ip = IpAddr::from([127, 0, 0, 1]);
        let save_point = StatisticsInformationEvent {
            denied_connections_for_ip: HashMap::from([(ip, 3)]),
            bytes_for_ip: HashMap::from([(ip, 42)]),
            ..Default::default()
        };
        let save_file = std::env::temp_dir()
            .join(format!("breakwater-test-{}.json", std::process::id()))
            .display()
            .to_string();
        save_point
            .save_to_file(&save_file)
            .expect("the temporary directory should be writable");

        let statistics = Statistics::new(
            mpsc::channel(1).1,
            broadcast::channel(1).0,
            StatisticsSaveMode::Enabled {
                save_file: save_file.clone(),
                interval: Duration::from_secs(10),
            },
        );
        // Clean up before checking anything
        std::fs::remove_file(&save_file).expect("the save file should still exist");

        let statistics = statistics.expect("the save file should be readable");
        assert_eq!(statistics.bytes_for_ip, save_point.bytes_for_ip);
        assert_eq!(
            statistics.denied_connections_for_ip,
            save_point.denied_connections_for_ip
        );
    }
}
