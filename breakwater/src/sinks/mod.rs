use std::sync::Arc;

use async_trait::async_trait;
use breakwater_parser::{FrameBuffer, PixelColorBytes};
use color_eyre::eyre::{self, Context};
use tokio::{
    sync::{broadcast, mpsc},
    task::JoinHandle,
};
use tracing::warn;

use crate::{
    sinks::{cli_args::SinkCliArgs, ffmpeg::FfmpegSink},
    statistics::{StatisticsEvent, StatisticsInformationEvent},
};

pub mod cli_args;
#[cfg(feature = "egui")]
pub mod egui;
pub mod ffmpeg;
#[cfg(feature = "ndi")]
pub mod ndi;
#[cfg(feature = "vnc")]
pub mod vnc;
#[cfg(feature = "web")]
pub mod web;
#[cfg(feature = "winit")]
pub mod winit;

// The stabilization of async functions in traits in Rust 1.75 did not include support for using traits containing async
// functions as dyn Trait, so we still need to use async_trait here.
#[async_trait]
pub trait DisplaySink<FB> {
    async fn run(&mut self) -> eyre::Result<()>;
}

/// We can not add the `sink_type` function to [`DisplaySink`], as it needs to stay dyn compatible.
pub trait DisplaySinkType<FB>: DisplaySink<FB> {
    fn sink_type() -> Sink;
}

/// The sinks that were created for the enabled `--enable-sink`s.
type BoxedSinks<FB> = Vec<Box<dyn DisplaySink<FB> + Send>>;

#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Sink {
    Ffmpeg,
    #[cfg(feature = "egui")]
    Egui,
    #[cfg(feature = "winit")]
    Winit,
    #[cfg(feature = "ndi")]
    Ndi,
    #[cfg(feature = "vnc")]
    Vnc,
    #[cfg(feature = "web")]
    Web,
}

pub async fn start_sinks<FB: FrameBuffer + PixelColorBytes + Send + Sync + 'static>(
    cli_args: &SinkCliArgs,
    fb: Arc<FB>,
    advertised_endpoints: &[String],
    fps: u32,
    statistics_tx: mpsc::Sender<StatisticsEvent>,
    statistics_information_rx: broadcast::Receiver<StatisticsInformationEvent>,
) -> eyre::Result<(Vec<JoinHandle<eyre::Result<()>>>, bool)> {
    let enabled_sinks = &cli_args.enabled_sinks;
    if enabled_sinks.is_empty() {
        warn!("No sinks enabled, not displaying/serving anything");
    }

    let (terminate_signal_tx, terminate_signal_rx) = broadcast::channel::<()>(1);

    let (sinks, ffmpeg_thread_present) = create_sinks(
        cli_args,
        &fb,
        advertised_endpoints,
        fps,
        &statistics_tx,
        &statistics_information_rx,
        &terminate_signal_rx,
    )?;

    let mut sink_tasks = Vec::new();
    for sink in sinks {
        sink_tasks.push(spawn_sink(sink, terminate_signal_tx.clone()));
    }

    // Egui needs some special handling around threads, so it differs a bit
    #[cfg(feature = "egui")]
    {
        use crate::sinks::egui::EguiSink;
        if enabled_sinks.contains(&EguiSink::<FB>::sink_type()) {
            let mut egui_sink = EguiSink::new(
                fb.clone(),
                &cli_args.egui_sink,
                advertised_endpoints.to_vec(),
                statistics_information_rx.resubscribe(),
                terminate_signal_rx.resubscribe(),
            )
            .context("failed to create egui sink")?;

            tokio::spawn(wait_for_shutdown(
                terminate_signal_tx.clone(),
                terminate_signal_rx,
            ));

            // Some platforms require opening windows from the main thread.
            // The tokio::main macro uses Runtime::block_on(future) which runs the future on
            // the current thread, which should be the main thread right now.
            egui_sink.run().await.context("failed to run egui sink")?;

            // The egui window was closed - bring the rest of the server down too.
            let _ = terminate_signal_tx.send(());
        } else {
            wait_for_shutdown(terminate_signal_tx, terminate_signal_rx).await?;
        }
    }

    #[cfg(not(feature = "egui"))]
    wait_for_shutdown(terminate_signal_tx, terminate_signal_rx).await?;

    Ok((sink_tasks, ffmpeg_thread_present))
}

/// Runs the sink in the background and signals termination once it exits.
fn spawn_sink<FB: 'static>(
    mut sink: Box<dyn DisplaySink<FB> + Send>,
    terminate_signal_tx: broadcast::Sender<()>,
) -> JoinHandle<eyre::Result<()>> {
    tokio::spawn(async move {
        // The sink gets its own task, so that we also continue here if it panics
        let result = tokio::spawn(async move { sink.run().await }).await;
        // A sink exiting - whether because it crashed or stopped normally - should bring the
        // whole server down, so signal termination to all other tasks (and the shutdown
        // handler). Best-effort: ignore the error if there are no receivers left.
        let _ = terminate_signal_tx.send(());
        result.context("sink panicked")?
    })
}

/// Creates all the sinks the user enabled via `--enable-sink`.
///
/// Also returns whether the ffmpeg sink is among them, as it might leave a ffmpeg process behind
/// during shutdown - which we want to tell the user about.
// Several of these parameters are only consumed by feature-gated sinks, so they appear unused when those
// features are disabled. We can't use `#[expect(...)]` here, as it would fail when all features are enabled.
#[allow(unused_variables, clippy::unnecessary_wraps)]
fn create_sinks<FB: FrameBuffer + PixelColorBytes + Send + Sync + 'static>(
    cli_args: &SinkCliArgs,
    fb: &Arc<FB>,
    advertised_endpoints: &[String],
    fps: u32,
    statistics_tx: &mpsc::Sender<StatisticsEvent>,
    statistics_information_rx: &broadcast::Receiver<StatisticsInformationEvent>,
    terminate_signal_rx: &broadcast::Receiver<()>,
) -> eyre::Result<(BoxedSinks<FB>, bool)> {
    let enabled_sinks = &cli_args.enabled_sinks;

    let mut sinks = BoxedSinks::<FB>::new();

    let mut ffmpeg_thread_present = false;
    if enabled_sinks.contains(&FfmpegSink::<FB>::sink_type()) {
        sinks.push(Box::new(FfmpegSink::new(
            fb.clone(),
            &cli_args.ffmpeg_sink,
            fps,
            terminate_signal_rx.resubscribe(),
        )));
        ffmpeg_thread_present = true;
    }

    #[cfg(feature = "winit")]
    {
        use crate::sinks::winit::WinitSink;
        if enabled_sinks.contains(&WinitSink::<FB>::sink_type()) {
            sinks.push(Box::new(WinitSink::new(
                fb.clone(),
                terminate_signal_rx.resubscribe(),
            )));
        }
    }

    #[cfg(feature = "vnc")]
    {
        use crate::sinks::vnc::VncSink;
        if enabled_sinks.contains(&VncSink::<FB>::sink_type()) {
            sinks.push(Box::new(
                VncSink::new(
                    fb.clone(),
                    &cli_args.vnc_sink,
                    fps,
                    statistics_tx.clone(),
                    statistics_information_rx.resubscribe(),
                    terminate_signal_rx.resubscribe(),
                )
                .context("failed to create VNC sink")?,
            ));
        }
    }

    #[cfg(feature = "ndi")]
    {
        use crate::sinks::ndi::NdiSink;
        if enabled_sinks.contains(&NdiSink::<FB>::sink_type()) {
            sinks.push(Box::new(
                NdiSink::new(
                    fb.clone(),
                    &cli_args.ndi_sink,
                    fps,
                    terminate_signal_rx.resubscribe(),
                )
                .context("failed to create NDI sink")?,
            ));
        }
    }

    #[cfg(feature = "web")]
    {
        use crate::sinks::web::WebSink;
        if enabled_sinks.contains(&WebSink::<FB>::sink_type()) {
            sinks.push(Box::new(
                WebSink::new(
                    fb.clone(),
                    &cli_args.web_sink,
                    advertised_endpoints.to_vec(),
                    fps,
                    statistics_information_rx.resubscribe(),
                    terminate_signal_rx.resubscribe(),
                )
                .context("failed to create web sink")?,
            ));
        }
    }

    Ok((sinks, ffmpeg_thread_present))
}

/// Blocks until either the user requests a shutdown via Ctrl+C or `SIGTERM`, or one of the sinks
/// signals termination (e.g. because it crashed). Afterwards all remaining sinks are told to
/// terminate.
async fn wait_for_shutdown(
    terminate_signal_tx: broadcast::Sender<()>,
    mut terminate_signal_rx: broadcast::Receiver<()>,
) -> eyre::Result<()> {
    tokio::select! {
        result = tokio::signal::ctrl_c() => {
            result.context("failed to wait for ctrl + c")?;
        }
        result = wait_for_sigterm() => {
            result?;
        }
        // A sink signalled termination, e.g. because it crashed.
        _ = terminate_signal_rx.recv() => {}
    }

    // Tell all remaining sinks to terminate. Best-effort: this fails if all other receivers are
    // already gone (e.g. the only sink crashed and dropped its receiver), which is fine here.
    let _ = terminate_signal_tx.send(());

    Ok(())
}

/// Resolves once we receive a `SIGTERM`, which is what e.g. `docker stop` and systemd send to ask a
/// process to shut down. Without handling it the process would simply be killed, so no sink would
/// get the chance to clean up.
#[cfg(unix)]
async fn wait_for_sigterm() -> eyre::Result<()> {
    use tokio::signal::unix::{SignalKind, signal};

    let mut sigterm = signal(SignalKind::terminate()).context("failed to listen for SIGTERM")?;
    sigterm.recv().await;

    Ok(())
}

/// There is no `SIGTERM` on non-unix platforms, so we simply never resolve.
#[cfg(not(unix))]
async fn wait_for_sigterm() -> eyre::Result<()> {
    std::future::pending::<()>().await;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct PanickingSink;

    #[async_trait]
    impl DisplaySink<()> for PanickingSink {
        async fn run(&mut self) -> eyre::Result<()> {
            panic!("this sink always panics");
        }
    }

    #[tokio::test]
    async fn panicking_sink_signals_termination() {
        let (terminate_signal_tx, mut terminate_signal_rx) = broadcast::channel(1);

        let sink_task = spawn_sink(Box::new(PanickingSink), terminate_signal_tx);

        terminate_signal_rx
            .recv()
            .await
            .expect("the sink should signal termination");
        let result = sink_task.await.expect("only the sink itself should panic");
        assert!(result.is_err(), "the panic should be reported as error");
    }
}
