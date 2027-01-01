use std::{process::Stdio, sync::Arc, time::Duration};

use async_trait::async_trait;
use breakwater_parser::{FrameBuffer, PixelColorBytes};
use chrono::Local;
use color_eyre::eyre::{self, Context, bail};
use tokio::{
    io::AsyncWriteExt,
    process::{Child, ChildStdin, Command},
    sync::broadcast,
    time,
};
use tracing::instrument;

use crate::sinks::{DisplaySink, DisplaySinkType, Sink};

/// How long ffmpeg may take to encode the remaining frames and finish the video during shutdown
const FFMPEG_EXIT_TIMEOUT: Duration = Duration::from_secs(30);

/// The exit code of ffmpeg if it was stopped by a signal. It still finishes the video in this case.
const FFMPEG_EXIT_CODE_SIGNAL: i32 = 255;

#[derive(Clone, Debug, clap::Args)]
#[command(next_help_heading = "ffmpeg sink options")]
pub struct FfmpegSinkCliArgs {
    /// Enable rtmp streaming to configured address, e.g. `rtmp://127.0.0.1:1935/live/test`
    #[clap(long = "ffmpeg-rtmp-address")]
    pub rtmp_address: Option<String>,

    /// Enable dump of video stream into file. File location will be `<VIDEO_SAVE_FOLDER>/pixelflut_dump_{timestamp}.mp4`
    // Writing to both at once isn't implemented yet
    #[clap(long = "ffmpeg-video-save-folder", conflicts_with = "rtmp_address")]
    pub video_save_folder: Option<String>,
}

impl FfmpegSinkCliArgs {
    /// Validates the arguments under the assumption that the ffmpeg sink is enabled.
    pub fn validate(&self) -> Result<(), String> {
        if self.rtmp_address.is_none() && self.video_save_folder.is_none() {
            return Err(
                "the ffmpeg sink requires either '--ffmpeg-rtmp-address' or '--ffmpeg-video-save-folder' to be specified"
                    .to_owned(),
            );
        }

        Ok(())
    }
}

pub struct FfmpegSink<FB: FrameBuffer + PixelColorBytes> {
    cli_args: FfmpegSinkCliArgs,
    fb: Arc<FB>,
    fps: u32,
    terminate_signal_rx: broadcast::Receiver<()>,
    /// Starts the [`FFMPEG_EXIT_TIMEOUT`]. A receiver only gets the signals sent after its creation, so
    /// this can't be created later on.
    timeout_terminate_signal_rx: broadcast::Receiver<()>,
}

impl<FB: FrameBuffer + PixelColorBytes + Sync + Send> FfmpegSink<FB> {
    #[instrument(skip_all)]
    pub fn new(
        fb: Arc<FB>,
        cli_args: &FfmpegSinkCliArgs,
        fps: u32,
        terminate_signal_rx: broadcast::Receiver<()>,
    ) -> Self {
        Self {
            cli_args: cli_args.clone(),
            fb,
            fps,
            timeout_terminate_signal_rx: terminate_signal_rx.resubscribe(),
            terminate_signal_rx,
        }
    }
}

impl<FB: FrameBuffer + PixelColorBytes + Sync + Send> DisplaySinkType<FB> for FfmpegSink<FB> {
    fn sink_type() -> Sink {
        Sink::Ffmpeg
    }
}

#[async_trait]
impl<FB: FrameBuffer + PixelColorBytes + Sync + Send> DisplaySink<FB> for FfmpegSink<FB> {
    #[instrument(skip(self), err)]
    async fn run(&mut self) -> eyre::Result<()> {
        let mut ffmpeg_args: Vec<String> = self
            .ffmpeg_input_args()
            .into_iter()
            .flat_map(|(arg, value)| [format!("-{arg}"), value])
            .collect();
        // The silent audio never ends, so without `-shortest` ffmpeg would keep running after the last
        // frame. By default, it buffers up to 10 seconds for that, which makes live streams stall.
        // Without any buffer, the audio can end before the video.
        ffmpeg_args.extend(["-shortest", "-shortest_buf_duration", "0.1"].map(str::to_owned));

        #[expect(clippy::redundant_else)]
        match &self.cli_args.rtmp_address {
            Some(rtmp_address) => {
                if let Some(video_save_folder) = &self.cli_args.video_save_folder {
                    // Write to rtmp and file
                    ffmpeg_args.extend(
                        self.ffmpeg_rtmp_sink_args()
                            .into_iter()
                            .flat_map(|(arg, value)| [format!("-{arg}"), value])
                            .collect::<Vec<_>>(),
                    );
                    ffmpeg_args.extend([
                        "-f".to_string(),
                        "tee".to_string(),
                        "-map".to_string(),
                        "0:v".to_string(),
                        "-map".to_string(),
                        "1:a".to_string(),
                        format!(
                            "{video_file}|[f=flv]{rtmp_address}",
                            video_file = Self::video_file(video_save_folder),
                            rtmp_address = rtmp_address.clone(),
                        ),
                    ]);

                    todo!(
                        "Writing to file and rtmp sink simultaneously currently not supported, sorry!"
                    );
                } else {
                    // Only write to rtmp
                    ffmpeg_args.extend(
                        self.ffmpeg_rtmp_sink_args()
                            .into_iter()
                            .flat_map(|(arg, value)| [format!("-{arg}"), value])
                            .collect::<Vec<_>>(),
                    );
                    ffmpeg_args.extend(["-f".to_string(), "flv".to_string(), rtmp_address.clone()]);
                }
            }
            None => match &self.cli_args.video_save_folder {
                // Only write to file
                Some(video_save_folder) => {
                    ffmpeg_args.extend([Self::video_file(video_save_folder)]);
                }
                None => {
                    bail!(
                        "ffmpeg sink can only be used when either RTMP or video file is activated"
                    );
                }
            },
        }

        let ffmpeg_command = format!("ffmpeg {}", ffmpeg_args.join(" "));
        tracing::debug!(command = ffmpeg_command, "executing ffmpeg");
        let mut command = Command::new("ffmpeg");
        command
            .kill_on_drop(false)
            .args(ffmpeg_args.clone())
            .stdin(Stdio::piped());
        // Ctrl+C sends SIGINT to the whole process group. Keep ffmpeg out of it, as pressing Ctrl+C
        // twice would make the recording unreadable.
        #[cfg(unix)]
        command.process_group(0);
        let mut ffmpeg = command
            .spawn()
            .with_context(|| format!("failed to start ffmpeg command '{ffmpeg_command}'"))?;

        let timeout_terminate_signal_rx = &mut self.timeout_terminate_signal_rx;
        let shutdown_timeout = async {
            let _ = timeout_terminate_signal_rx.recv().await;
            tracing::info!("waiting for ffmpeg to finish the video");
            time::sleep(FFMPEG_EXIT_TIMEOUT).await;
        };
        tokio::select! {
            result = feed_ffmpeg(&mut ffmpeg, &*self.fb, self.fps, &mut self.terminate_signal_rx) => result,
            () = shutdown_timeout => {
                // Killing ffmpeg would make a recording unreadable, so let it continue on its own
                if self.cli_args.rtmp_address.is_some() {
                    ffmpeg.kill().await.context("failed to kill ffmpeg")?;
                }
                bail!("ffmpeg didn't finish within {FFMPEG_EXIT_TIMEOUT:?}");
            }
        }
    }
}

/// Sends frames to ffmpeg until the shutdown, then waits until it finished the video.
async fn feed_ffmpeg<FB: FrameBuffer + PixelColorBytes>(
    ffmpeg: &mut Child,
    fb: &FB,
    fps: u32,
    terminate_signal_rx: &mut broadcast::Receiver<()>,
) -> eyre::Result<()> {
    let mut stdin = ffmpeg
        .stdin
        .take()
        .expect("child did not have a handle to stdin");

    let mut interval = time::interval(Duration::from_micros(1_000_000 / u64::from(fps)));
    while terminate_signal_rx.try_recv().is_err() {
        if let Err(error) = stdin.write_all(fb.pixel_color_bytes()).await {
            // systemd stops ffmpeg as well, and it can exit before we get to know about the shutdown
            if time::timeout(Duration::from_secs(1), terminate_signal_rx.recv())
                .await
                .is_err()
            {
                return Err(error).context("failed to write to ffmpeg stdin");
            }
            break;
        }
        interval.tick().await;
    }

    finish_ffmpeg(ffmpeg, stdin).await
}

/// Tells ffmpeg that there are no more frames and waits until it finished the video.
async fn finish_ffmpeg(ffmpeg: &mut Child, stdin: ChildStdin) -> eyre::Result<()> {
    drop(stdin);

    let status = ffmpeg.wait().await.context("failed to wait for ffmpeg")?;
    if !status.success() && status.code() != Some(FFMPEG_EXIT_CODE_SIGNAL) {
        bail!("ffmpeg failed with {status}");
    }

    Ok(())
}

impl<FB: FrameBuffer + PixelColorBytes> FfmpegSink<FB> {
    fn ffmpeg_input_args(&self) -> Vec<(String, String)> {
        let video_size = format!("{}x{}", self.fb.get_width(), self.fb.get_height());
        [
            ("f", "rawvideo"),
            ("pixel_format", "rgb0"),
            ("video_size", video_size.as_str()),
            // Without this ffmpeg assumes 25 fps
            ("framerate", self.fps.to_string().as_str()),
            ("i", "-"),
            ("f", "lavfi"),
            ("i", "anullsrc=channel_layout=stereo:sample_rate=44100"),
        ]
        .map(|(s1, s2)| (s1.to_string(), s2.to_string()))
        .into()
    }

    fn ffmpeg_rtmp_sink_args(&self) -> Vec<(String, String)> {
        [
            ("vcodec", "libx264"),
            ("acodec", "aac"),
            ("pix_fmt", "yuv420p"),
            ("preset", "veryfast"),
            ("r", self.fps.to_string().as_str()),
            ("g", (self.fps * 2).to_string().as_str()),
            ("ar", "44100"),
            ("b:v", "6000k"),
            ("b:a", "128k"),
            ("threads", "4"),
            // ("f", "flv"),
        ]
        .map(|(s1, s2)| (s1.to_string(), s2.to_string()))
        .into()
    }

    fn video_file(video_save_folder: &str) -> String {
        format!(
            "{video_save_folder}/pixelflut_dump_{}.mp4",
            Local::now().format("%Y-%m-%d_%H-%M-%S")
        )
    }
}

#[cfg(all(test, unix))]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::success("exit 0", true)]
    #[case::stopped_by_signal("exit 255", true)]
    #[case::failure("exit 1", false)]
    #[tokio::test]
    async fn finish_ffmpeg_returns_exit_status(#[case] exit: &str, #[case] expected_ok: bool) {
        // Like ffmpeg, this only exits once its stdin is closed
        let mut ffmpeg = Command::new("sh")
            .args(["-c", &format!("cat > /dev/null; {exit}")])
            .stdin(Stdio::piped())
            .spawn()
            .expect("sh should start");
        let stdin = ffmpeg.stdin.take().expect("stdin is piped");

        assert_eq!(finish_ffmpeg(&mut ffmpeg, stdin).await.is_ok(), expected_ok);
    }
}
