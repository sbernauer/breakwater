use std::{net::SocketAddr, path::PathBuf};

use breakwater::{
    cli_args::{NetworkListenerCliArgs, StatisticsSaveFileCliArgs},
    sinks::cli_args::SinkCliArgs,
};
use breakwater_parser::ParserImplementation;

#[derive(clap::Parser, Debug)]
#[clap(author, version, about, long_about = None)]
pub struct CliArgs {
    #[command(subcommand)]
    pub role: Role,
}

impl CliArgs {
    /// Checks what clap can't express itself, see [`SinkCliArgs::validate`]. Only the collector has
    /// sinks. `cmd` and `matches` are the top-level ones; the sink options belong to the collector
    /// subcommand, so its command and matches are validated.
    pub fn validate(
        &self,
        cmd: &mut clap::Command,
        matches: &clap::ArgMatches,
    ) -> Result<(), clap::Error> {
        let Role::Collector(args) = &self.role else {
            return Ok(());
        };
        let (name, sub_matches) = matches.subcommand().expect("a role subcommand is required");
        let sub_cmd = cmd
            .find_subcommand_mut(name)
            .expect("clap only matches existing subcommands");
        args.sinks.validate(sub_cmd, sub_matches)
    }
}

#[derive(clap::Subcommand, Debug)]
pub enum Role {
    /// Run a worker: A Pixelflut server that sends its framebuffer, band by band, to the workers
    /// merging those bands, and merges a band itself. Canvas geometry, frame rate and the bands are
    /// dictated by the collector.
    Worker(Box<WorkerCliArgs>),

    /// Run the collector: Hands out the bands to merge, gathers the merged bands and displays the
    /// canvas.
    Collector(Box<CollectorCliArgs>),
}

#[derive(clap::Args, Debug)]
pub struct WorkerCliArgs {
    #[clap(flatten)]
    pub network_listener: NetworkListenerCliArgs,

    /// Address of the collector to fetch the config and bands from and send the merged band to.
    #[clap(long, default_value = "[::1]:1235")]
    pub collector_address: SocketAddr,

    /// This worker's share of the canvas rows to merge, relative to the other workers' weights.
    ///
    /// The worker merges its rows from every worker's framebuffer and sends the result to the
    /// collector. That costs it about one framebuffer of incoming traffic per frame, e.g. 4 Gbit/s
    /// at 1920x1080 and 30 fps, plus the CPU to merge it. So give workers with spare network and CPU
    /// a larger weight. With 0 the worker merges nothing and only sends its framebuffer. If no
    /// worker has a weight above 0, the collector merges everything itself.
    #[clap(long, default_value_t = 1)]
    pub merge_weight: u32,

    /// Address to accept the other workers' bands on, if `--merge-weight` is above 0.
    ///
    /// The other workers connect to this port at the IP this worker's connection to the collector
    /// comes from. So on the collector's host, point `--collector-address` at the address the other
    /// workers reach the host at, not at localhost.
    #[clap(long, default_value = "[::]:1236")]
    pub band_listen_address: SocketAddr,

    /// File storing this worker's persistent UUID, created on first run. The UUID identifies the
    /// worker to the collector across restarts, which keeps per-worker stats stable over time.
    #[clap(long, default_value = "worker-id")]
    pub worker_id_file: PathBuf,

    /// The used parser implementation
    #[clap(long, value_enum, default_value_t)]
    pub parser: ParserImplementation,

    /// Address to serve Prometheus metrics on. They are also summarized in the log regularly.
    #[clap(long, default_value = "[::]:9100", help_heading = "Prometheus options")]
    pub prometheus_listen_address: SocketAddr,
}

#[derive(clap::Args, Debug)]
pub struct CollectorCliArgs {
    /// Listen address the workers connect to.
    #[clap(short, long, default_value = "[::]:1235")]
    pub listen_address: SocketAddr,

    /// Specify one or more pixelflut endpoints to display to spectators.
    ///
    /// We recommend `<hostname or IP>:<port>`, e.g. `pixelflut.example.com:1234`, `1.2.3.4:1234`
    /// or `[2001:db8::1]:1234`. The value is only ever displayed, so anything goes.
    ///
    /// breakwater-deich can't detect the endpoint itself, as it's typically behind a virtual IP or
    /// some other network setup it doesn't know about. Without this option, spectators are shown
    /// no endpoint.
    #[clap(long = "advertised-endpoint", value_name = "HOST:PORT")]
    pub advertised_endpoints: Vec<String>,

    /// Width of the canvas. Sent to every worker as part of its config.
    #[clap(long, default_value_t = 1920)]
    pub width: u32,

    /// Height of the canvas. Sent to every worker as part of its config.
    #[clap(long, default_value_t = 1080)]
    pub height: u32,

    /// Frames per second the workers send their bands at, and the collector renders at. Sent to
    /// every worker as part of its config.
    ///
    /// Every frame, each worker sends its whole framebuffer with 8 bytes per pixel, e.g. 16.6 MB at
    /// 1920x1080, split into bands to the workers merging them. So at 30 fps every worker sends
    /// about 4 Gbit/s, and receives about as much with equal merge weights. The collector receives
    /// about one framebuffer per frame, the merged bands.
    #[clap(long, default_value_t = 30, value_parser = clap::value_parser!(u32).range(1..=60))]
    pub fps: u32,

    /// Address to serve Prometheus metrics on. They are also summarized in the log regularly.
    ///
    /// The default differs from the workers' one, so that a worker can run on the collector's host.
    #[clap(long, default_value = "[::]:9101", help_heading = "Prometheus options")]
    pub prometheus_listen_address: SocketAddr,

    #[clap(flatten)]
    pub statistics_save_file: StatisticsSaveFileCliArgs,

    #[clap(flatten)]
    pub sinks: SinkCliArgs,
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, FromArgMatches, Parser};

    use super::*;

    /// Parses and validates `argv` the same way `main` does.
    fn validate(argv: &[&str]) -> Result<(), clap::Error> {
        let mut cmd = CliArgs::command();
        let matches = cmd.try_get_matches_from_mut(argv)?;
        CliArgs::from_arg_matches(&matches)?.validate(&mut cmd, &matches)
    }

    // The ffmpeg sink is the only one that exists without any feature, so these tests run with
    // every feature set.
    #[test]
    fn collector_rejects_sink_option_without_its_sink() {
        let error = validate(&[
            "breakwater-deich",
            "collector",
            "--ffmpeg-rtmp-address",
            "rtmp://127.0.0.1:1935/live/test",
        ])
        .expect_err("the ffmpeg sink is not enabled");

        assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        assert!(
            error.to_string().contains("breakwater-deich collector"),
            "the error should show the collector's usage, got: {error}"
        );
    }

    /// A worker runs on the collector's host too, so their default listen addresses must differ.
    #[test]
    fn a_worker_and_the_collector_can_share_a_host_with_their_defaults() {
        let parse = |role| match CliArgs::parse_from(["breakwater-deich", role]).role {
            Role::Worker(args) => [
                args.network_listener.listen_addresses,
                vec![args.band_listen_address, args.prometheus_listen_address],
            ]
            .concat(),
            Role::Collector(args) => vec![args.listen_address, args.prometheus_listen_address],
        };
        let worker = parse("worker");
        let collector = parse("collector");

        for address in &collector {
            assert!(
                !worker.iter().any(|w| w.port() == address.port()),
                "the collector's {address} clashes with a worker's default"
            );
        }
    }

    #[test]
    fn collector_accepts_sink_option_with_its_sink() {
        validate(&[
            "breakwater-deich",
            "collector",
            "--enable-sink",
            "ffmpeg",
            "--ffmpeg-rtmp-address",
            "rtmp://127.0.0.1:1935/live/test",
        ])
        .expect("the ffmpeg sink is enabled");
    }
}
