use std::sync::Arc;

use breakwater_egui_overlay::{OverlayFrame, OverlayTarget};
use breakwater_parser::{FrameBuffer, PixelColorBytes};
use eframe::wgpu::{TexelCopyBufferLayout, TexelCopyTextureInfo, Texture};
use egui::{Color32, ColorImage, LayerId, Rect, TextureId, TextureOptions, Vec2};
use tokio::sync::broadcast;

use super::{ViewportConfig, dynamic_overlay::UiOverlay};
use crate::statistics::StatisticsInformationEvent;

pub struct EguiView<FB: FrameBuffer + PixelColorBytes> {
    canvas_texture: Texture,
    canvas_texture_id: TextureId,

    fb: Arc<FB>,
    viewports: Vec<ViewportConfig>,
    terminate_rx: broadcast::Receiver<()>,
    stats_rx: broadcast::Receiver<StatisticsInformationEvent>,
    advertised_endpoints: Vec<String>,

    ui: Arc<UiOverlay>,
    latest_stats: StatisticsInformationEvent,
}

impl<FB: FrameBuffer + PixelColorBytes + Send + Sync + 'static> EguiView<FB> {
    pub fn new<'a>(
        cc: &'a eframe::CreationContext<'a>,
        fb: Arc<FB>,
        viewports: Vec<ViewportConfig>,
        terminate_rx: broadcast::Receiver<()>,
        stats_rx: broadcast::Receiver<StatisticsInformationEvent>,
        advertised_endpoints: Vec<String>,
        ui: Arc<UiOverlay>,
    ) -> Self {
        let render_state = cc.wgpu_render_state.as_ref().expect("wgpu renderer active");

        let canvas_texture_id;
        {
            let tex_manager = cc.egui_ctx.tex_manager();
            let mut tex_manager = tex_manager.write();

            canvas_texture_id = tex_manager.alloc(
                "canvas texture".into(),
                ColorImage::filled([fb.get_width(), fb.get_height()], Color32::BLACK).into(),
                TextureOptions::NEAREST,
            );

            let mut delta = tex_manager.take_delta();

            let mut renderer = render_state.renderer.write();
            for id in delta.free.drain() {
                renderer.free_texture(&id);
            }
            for (id, deltas) in delta.set.drain() {
                for delta in deltas {
                    if delta.image.width() != 0 && delta.image.height() != 0 {
                        renderer.update_texture(
                            &render_state.device,
                            &render_state.queue,
                            id,
                            &delta,
                        );
                    }
                }
            }
        }

        let canvas_texture = render_state
            .renderer
            .read()
            .texture(&canvas_texture_id)
            .expect("where did our texture go??")
            .texture
            .as_ref()
            .expect("this should be a real texture")
            .clone();

        Self {
            canvas_texture_id,
            canvas_texture,

            fb,
            viewports,
            terminate_rx,
            stats_rx,
            advertised_endpoints,

            ui,
            latest_stats: StatisticsInformationEvent::default(),
        }
    }

    fn draw_viewport(&self, ctx: &egui::Context, index: usize, viewport: ViewportConfig) {
        let source = viewport.egui_rect();
        let destination = draw_canvas(
            ctx,
            self.canvas_texture_id,
            self.canvas_texture.size(),
            source,
        );
        let targets = [OverlayTarget {
            index,
            source,
            destination,
        }];
        let frame = overlay_frame(&targets, &self.advertised_endpoints, &self.latest_stats);
        self.ui.draw_ui(ctx, &frame);
    }
}

pub(in crate::sinks) fn overlay_frame<'a>(
    targets: &'a [OverlayTarget],
    advertised_endpoints: &'a [String],
    stats: &StatisticsInformationEvent,
) -> OverlayFrame<'a> {
    OverlayFrame {
        targets,
        advertised_endpoints,
        connections: stats.connections,
        ips_v6: stats.ips_v6,
        ips_v4: stats.ips_v4,
        bytes_per_s: stats.bytes_per_s,
    }
}

pub(in crate::sinks) fn draw_canvas(
    ctx: &egui::Context,
    texture: TextureId,
    size: eframe::wgpu::Extent3d,
    source: Rect,
) -> Rect {
    let bg = ctx.layer_painter(LayerId::background());
    let bg_rect = bg.clip_rect();
    let scale = (bg_rect.size() / source.size()).min_elem();
    let destination = Rect::from_center_size(bg_rect.center(), source.size() * scale);
    let canvas = Vec2::new(size.width as f32, size.height as f32);
    let uv = Rect::from_min_max(
        (source.min.to_vec2() / canvas).to_pos2(),
        (source.max.to_vec2() / canvas).to_pos2(),
    );
    bg.rect_filled(bg_rect, 0.0, Color32::BLACK);
    bg.image(texture, destination, uv, Color32::WHITE);
    destination
}

impl<FB: FrameBuffer + PixelColorBytes + Send + Sync + 'static> eframe::App for EguiView<FB> {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx();
        #[allow(clippy::single_match_else)]
        match self.terminate_rx.try_recv() {
            Err(broadcast::error::TryRecvError::Empty) => {}
            _ => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                return;
            }
        }

        loop {
            match self.stats_rx.try_recv() {
                Err(broadcast::error::TryRecvError::Empty) => break,
                Ok(stats) => self.latest_stats = stats,
                Err(broadcast::error::TryRecvError::Closed) => {
                    unreachable!("where stats?");
                }
                Err(broadcast::error::TryRecvError::Lagged(_)) => {}
            }
        }

        ui.layer_painter(LayerId::background()).add(
            eframe::egui_wgpu::Callback::new_paint_callback(
                ui.clip_rect(),
                CanvasUpload {
                    fb: self.fb.clone(),
                    texture: self.canvas_texture.clone(),
                },
            ),
        );

        for (i, vp) in self.viewports.iter().copied().enumerate() {
            if i == 0 {
                self.draw_viewport(ctx, i, vp);
            } else {
                let child_requested_close = ctx.show_viewport_immediate(
                    egui::ViewportId::from_hash_of(format!("viewport-{i}")),
                    egui::ViewportBuilder::default()
                        .with_title(format!("Viewport {i} | Breakwater")),
                    |ui, class| {
                        assert!(
                            class == egui::ViewportClass::Immediate,
                            "This egui backend doesn't support multiple viewports"
                        );

                        if ui.input(|i| i.viewport().close_requested()) {
                            // should close
                            return true;
                        }

                        self.draw_viewport(ui.ctx(), i, vp);

                        // should close
                        false
                    },
                );

                if child_requested_close {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        ctx.request_repaint();
    }
}

struct CanvasUpload<FB> {
    texture: Texture,
    fb: Arc<FB>,
}

impl<FB: FrameBuffer + PixelColorBytes + Sync + Send> eframe::egui_wgpu::CallbackTrait
    for CanvasUpload<FB>
{
    fn prepare(
        &self,
        _device: &eframe::wgpu::Device,
        queue: &eframe::wgpu::Queue,
        _screen_descriptor: &eframe::egui_wgpu::ScreenDescriptor,
        _egui_encoder: &mut eframe::wgpu::CommandEncoder,
        _callback_resources: &mut eframe::egui_wgpu::CallbackResources,
    ) -> Vec<eframe::wgpu::CommandBuffer> {
        upload_canvas(queue, &self.texture, self.fb.pixel_color_bytes());

        vec![]
    }

    fn paint(
        &self,
        _info: egui::PaintCallbackInfo,
        _render_pass: &mut eframe::wgpu::RenderPass<'static>,
        _callback_resources: &eframe::egui_wgpu::CallbackResources,
    ) {
    }
}

pub(in crate::sinks) fn upload_canvas(
    queue: &eframe::wgpu::Queue,
    texture: &Texture,
    pixels: &[u8],
) {
    queue.write_texture(
        TexelCopyTextureInfo {
            texture,
            mip_level: 0,
            origin: eframe::wgpu::Origin3d::ZERO,
            aspect: eframe::wgpu::TextureAspect::All,
        },
        pixels,
        TexelCopyBufferLayout {
            offset: 0,
            bytes_per_row: Some(texture.width() * 4),
            rows_per_image: Some(texture.height()),
        },
        texture.size(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secondary_viewport_draws_stats_inside_the_letterboxed_canvas() {
        let ctx = egui::Context::default();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::new(1920.0, 1080.0));
        let source = Rect::from_min_size(egui::pos2(300.0, 2160.0), Vec2::splat(1080.0));
        let size = eframe::wgpu::Extent3d {
            width: 1920,
            height: 6480,
            depth_or_array_layers: 1,
        };
        let endpoints = ["test:1337".to_owned()];
        let stats = StatisticsInformationEvent {
            bytes_per_s: 125_000_000,
            ..Default::default()
        };
        let draw = |time| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    let destination = draw_canvas(ui.ctx(), TextureId::User(0), size, source);
                    assert_eq!(
                        destination,
                        Rect::from_center_size(screen.center(), source.size())
                    );
                    let targets = [OverlayTarget {
                        index: 1,
                        source,
                        destination,
                    }];
                    UiOverlay::BuiltIn
                        .draw_ui(ui.ctx(), &overlay_frame(&targets, &endpoints, &stats));
                },
            );
            output.textures_delta.clear();
            output.shapes
        };
        let _ = draw(0.0);
        let _ = draw(0.5);
        let shapes = draw(1.0);
        let mut labels = shapes.iter().filter_map(|s| match &s.shape {
            egui::Shape::Text(t) => Some(t),
            _ => None,
        });
        let address = labels.find(|t| t.galley.text() == endpoints[0]).unwrap();
        assert!((420.0..500.0).contains(&address.pos.x));
        assert!(labels.any(|t| t.galley.text().trim() == "1.00 Gbit/s"));
    }
}
