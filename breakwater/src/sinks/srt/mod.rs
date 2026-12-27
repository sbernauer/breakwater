//! One offscreen egui canvas, with synchronized, independently encoded SRT outputs.
use std::{
    collections::HashSet,
    ffi::CString,
    net::SocketAddr,
    path::PathBuf,
    str::FromStr,
    time::{Duration, Instant},
};

use breakwater_parser::{FrameBuffer, PixelColorBytes};
use color_eyre::eyre::{self, Context, ensure};
use eframe::wgpu;
use tokio::sync::broadcast;
use tracing::{info, warn};

use super::egui::{UiOverlay, ViewportConfig};
use crate::statistics::StatisticsInformationEvent;

mod media;
mod render;

#[derive(Clone, Copy, Debug, clap::ValueEnum, PartialEq, Eq)]
enum Encoder {
    Auto,
    Nvenc,
    Vulkan,
}

#[derive(Clone, Copy, Debug, clap::ValueEnum, PartialEq, Eq)]
enum Codec {
    H264,
    H265,
}

#[derive(Clone, Debug)]
struct Output {
    name: CString,
    rect: ViewportConfig,
}

impl FromStr for Output {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let (name, rect) = value.split_once('=').ok_or("expected NAME=XxY,WxH")?;
        if name.is_empty() || name.len() > 512 || name.contains(char::is_control) {
            return Err("SRT stream ID must be 1–512 bytes without control characters");
        }
        if !rect
            .split_once(',')
            .is_some_and(|(xy, wh)| xy.contains('x') && wh.contains('x'))
        {
            return Err("expected NAME=XxY,WxH");
        }
        let rect: ViewportConfig = rect.parse().map_err(|_| "expected NAME=XxY,WxH")?;
        if rect.width == 0
            || rect.height == 0
            || !rect.width.is_multiple_of(2)
            || !rect.height.is_multiple_of(2)
        {
            return Err("SRT crop width and height must be positive and even (4:2:0)");
        }
        Ok(Self {
            name: CString::new(name).map_err(|_| "invalid stream ID")?,
            rect,
        })
    }
}

#[derive(Clone, Debug, clap::Args)]
#[command(next_help_heading = "SRT sink options")]
pub struct SrtSinkCliArgs {
    /// One SRT stream ID and canvas rectangle per node. Repeat for multiple nodes.
    #[clap(long = "srt-output", value_name = "NAME=XxY,WxH")]
    outputs: Vec<Output>,
    /// Custom egui overlay library for the full canvas.
    #[clap(long = "srt-ui", id = "srt-ui", value_name = "PATH")]
    ui: Option<PathBuf>,
    /// SRT listener address. Set PIXELSTREAM_PASSPHRASE in the environment.
    #[clap(long = "srt-listen-address", default_value = "[::]:5600")]
    listen: SocketAddr,
    /// Minimum peer latency in milliseconds.
    #[clap(long = "srt-latency-ms", default_value_t = 50, value_parser = clap::value_parser!(i32).range(0..))]
    latency: i32,
    /// Auto tries NVENC for the entire group, then Vulkan Video.
    #[clap(long = "srt-encoder", value_enum, default_value = "auto")]
    encoder: Encoder,
    #[clap(long = "srt-codec", value_enum, default_value = "h264")]
    codec: Codec,
    /// Target bitrate per output in kbit/s.
    #[clap(long = "srt-bitrate", default_value_t = 30_000, value_parser = clap::value_parser!(u32).range(1..=10_000_000))]
    bitrate: u32,
    /// Maximum bitrate per output in kbit/s.
    #[clap(long = "srt-max-bitrate", default_value_t = 60_000, value_parser = clap::value_parser!(u32).range(1..))]
    max_bitrate: u32,
}

impl SrtSinkCliArgs {
    pub(super) fn validate(&self, width: usize, height: usize, fps: u32) -> eyre::Result<()> {
        ensure!(
            !self.outputs.is_empty(),
            "SRT requires at least one --srt-output"
        );
        ensure!((1..=90_000).contains(&fps), "SRT requires 1–90000 fps");
        ensure!(
            width.max(height) <= 9999,
            "SRT canvas must fit four-digit Pixelflut coordinates"
        );
        ensure!(
            self.bitrate <= self.max_bitrate,
            "--srt-bitrate exceeds --srt-max-bitrate"
        );
        let mut names = HashSet::new();
        for Output { name, rect } in &self.outputs {
            ensure!(names.insert(name), "duplicate SRT stream ID {name:?}");
            ensure!(
                rect.x.checked_add(rect.width).is_some_and(|x| x <= width)
                    && rect.y.checked_add(rect.height).is_some_and(|y| y <= height),
                "SRT output {name:?} lies outside the {width}x{height} canvas"
            );
        }
        Ok(())
    }
}

pub(super) async fn run(
    args: &SrtSinkCliArgs,
    fb: &(impl FrameBuffer + PixelColorBytes + Sync),
    fps: u32,
    endpoints: &[String],
    mut stats: broadcast::Receiver<StatisticsInformationEvent>,
    mut stop: broadcast::Receiver<()>,
) -> eyre::Result<()> {
    args.validate(fb.get_width(), fb.get_height(), fps)?;
    let secret = std::env::var("PIXELSTREAM_PASSPHRASE")
        .map_err(|_| eyre::eyre!("SRT requires PIXELSTREAM_PASSPHRASE"))?;
    ensure!(
        (10..=79).contains(&secret.len()),
        "PIXELSTREAM_PASSPHRASE must be 10–79 bytes"
    );
    let size = [fb.get_width() as u32, fb.get_height() as u32];
    let instance = wgpu::Instance::new(wgpu::InstanceDescriptor {
        backends: wgpu::Backends::VULKAN,
        ..wgpu::InstanceDescriptor::new_without_display_handle()
    });
    let mut adapters = instance.enumerate_adapters(wgpu::Backends::VULKAN).await;
    adapters.sort_by_key(|a| a.get_info().vendor != 0x10de);

    tokio::task::block_in_place(|| {
        let overlay = UiOverlay::load(args.ui.as_deref())?;
        let mut latest = StatisticsInformationEvent::default();
        let open = |adapter: &wgpu::Adapter, backend| -> eyre::Result<_> {
            let pipeline = media::Pipeline::new(adapter, args, size, fps, backend)?;
            let mut renderer =
                render::Compositor::new(pipeline, size, &overlay, &args.outputs, endpoints, fps);
            // CUDA import and some driver checks happen on first use.
            renderer.frame(fb.pixel_color_bytes(), &latest, 0)?;
            Ok(renderer)
        };
        let mut renderer = 'select: {
            let mut last_error =
                eyre::eyre!("no suitable Vulkan adapter found for {:?}", args.encoder);
            for backend in [Encoder::Nvenc, Encoder::Vulkan] {
                if args.encoder != Encoder::Auto && args.encoder != backend {
                    continue;
                }
                for adapter in &adapters {
                    let gpu = adapter.get_info();
                    if backend == Encoder::Nvenc && gpu.vendor != 0x10de {
                        continue;
                    }
                    match open(adapter, backend) {
                        Ok(renderer) => {
                            info!(?backend, gpu = gpu.name, "SRT encoder initialized");
                            break 'select renderer;
                        }
                        Err(err) => {
                            warn!(?backend, gpu = gpu.name, "SRT startup failed: {err:#}");
                            last_error = err;
                        }
                    }
                }
            }
            return Err(last_error);
        };
        renderer.pipeline.listen(args, &secret)?;
        info!(listen = %args.listen, outputs = args.outputs.len(), "SRT ready");
        let start = Instant::now();
        let mut tick = 1;
        while matches!(stop.try_recv(), Err(broadcast::error::TryRecvError::Empty)) {
            while !stats.is_empty() {
                if let Ok(event) = stats.try_recv() {
                    latest = event;
                }
            }
            let deadline = Duration::from_secs_f64(tick as f64 / f64::from(fps));
            std::thread::sleep(deadline.saturating_sub(start.elapsed()));
            // Skip overdue ticks for all encoders together. Never rebase PTS on reconnect.
            tick = tick.max(frame_index(start.elapsed(), fps));
            renderer
                .frame(fb.pixel_color_bytes(), &latest, tick)
                .context("SRT frame failed")?;
            tick += 1;
        }
        Ok(())
    })
}

fn frame_index(elapsed: Duration, fps: u32) -> i64 {
    (elapsed.as_nanos() * u128::from(fps) / 1_000_000_000) as i64
}

#[cfg(test)]
mod tests {
    use clap::{CommandFactory, FromArgMatches};

    use super::*;
    use crate::cli_args::CliArgs;

    fn parse(options: &[&str]) -> Result<SrtSinkCliArgs, clap::Error> {
        let mut cmd = CliArgs::command();
        let matches = cmd.try_get_matches_from_mut(
            [
                "breakwater",
                "--width",
                "1920",
                "--height",
                "6480",
                "--fps",
                "50",
            ]
            .into_iter()
            .chain(options.iter().copied()),
        )?;
        let args = CliArgs::from_arg_matches(&matches)?;
        args.sinks.validate(&mut cmd, &matches)?;
        Ok(args.sinks.srt_sink)
    }

    #[test]
    fn accepts_named_crops_at_canvas_edges() {
        let args = parse(&[
            "-s",
            "srt",
            "--srt-output",
            "top=0x0,1920x1080",
            "--srt-output",
            "bottom=0x5400,1920x1080",
        ])
        .unwrap();
        assert_eq!(args.outputs[1].rect.y, 5400);
        assert_eq!(args.codec, Codec::H264);
        assert_eq!(args.encoder, Encoder::Auto);
    }

    #[test]
    fn rejects_invalid_routes_and_conflicting_sinks() {
        let valid = "node=0x0,1920x1080";
        assert!(parse(&["-s", "srt"]).is_err());
        assert!(parse(&["--srt-output", valid]).is_err());
        assert!(parse(&["-s", "srt", "-s", "egui", "--srt-output", valid]).is_err());
        for invalid in [
            "node=0x1080,1920x1080",
            "=0x0,1920x1080",
            "b=0x0,0x1080",
            "b=0x0,1919x1080",
            "b=0x5401,1920x1080",
            "b=0x0x1920x1080",
            &format!("b={}x0,2x2", usize::MAX),
        ] {
            assert!(
                parse(&["-s", "srt", "--srt-output", valid, "--srt-output", invalid]).is_err(),
                "{invalid}"
            );
        }
    }

    #[test]
    fn preserves_gaps_and_keeps_counting_across_ts_wrap() {
        assert_eq!(frame_index(Duration::from_millis(19), 50), 0);
        assert_eq!(frame_index(Duration::from_millis(60), 50), 3);
        assert_eq!(frame_index(Duration::from_hours(27), 50), 4_860_000);
    }
}
