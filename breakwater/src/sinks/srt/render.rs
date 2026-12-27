use color_eyre::eyre;
use eframe::{egui_wgpu, wgpu};
use egui::{Pos2, Rect, Vec2};

use super::{Output, UiOverlay, ViewportConfig, media::Pipeline};
use crate::{
    sinks::egui::view::{draw_canvas, upload_canvas},
    statistics::StatisticsInformationEvent,
};

pub(super) struct Compositor<'a> {
    ctx: egui::Context,
    renderer: egui_wgpu::Renderer,
    canvas: wgpu::Texture,
    texture_id: egui::TextureId,
    size: [u32; 2],
    overlay: &'a UiOverlay,
    outputs: &'a [Output],
    endpoints: &'a [String],
    fps: u32,
    pub pipeline: Pipeline,
}

impl<'a> Compositor<'a> {
    pub fn new(
        pipeline: Pipeline,
        size: [u32; 2],
        overlay: &'a UiOverlay,
        outputs: &'a [Output],
        endpoints: &'a [String],
        fps: u32,
    ) -> Self {
        let device = &pipeline.device;
        let format = wgpu::TextureFormat::Rgba8Unorm;
        let mut renderer =
            egui_wgpu::Renderer::new(device, format, egui_wgpu::RendererOptions::default());
        let canvas = device.create_texture(&wgpu::TextureDescriptor {
            label: Some("canvas"),
            size: wgpu::Extent3d {
                width: size[0],
                height: size[1],
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        let texture_id = renderer.register_native_texture(
            device,
            &canvas.create_view(&wgpu::TextureViewDescriptor::default()),
            wgpu::FilterMode::Nearest,
        );
        Self {
            ctx: egui::Context::default(),
            renderer,
            canvas,
            texture_id,
            size,
            overlay,
            outputs,
            endpoints,
            fps,
            pipeline,
        }
    }

    pub fn frame(
        &mut self,
        pixels: &[u8],
        stats: &StatisticsInformationEvent,
        tick: i64,
    ) -> eyre::Result<()> {
        let pipeline = &mut self.pipeline;
        let device = &pipeline.device;
        let queue = &pipeline.queue;
        upload_canvas(queue, &self.canvas, pixels);
        let [w, h] = self.size;
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(
                Pos2::ZERO,
                Vec2::new(w as f32, h as f32),
            )),
            time: Some(tick as f64 / f64::from(self.fps)),
            predicted_dt: 1.0 / self.fps as f32,
            max_texture_side: Some(device.limits().max_texture_dimension_2d as usize),
            ..Default::default()
        };
        let mut output = self.ctx.run_ui(input, |root| {
            let ctx = root.ctx();
            draw_canvas(
                ctx,
                self.texture_id,
                self.canvas.size(),
                ViewportConfig {
                    x: 0,
                    y: 0,
                    width: w as usize,
                    height: h as usize,
                },
            );
            draw_overlay(self.overlay, ctx, self.outputs, self.endpoints, stats);
        });
        let screen = egui_wgpu::ScreenDescriptor {
            size_in_pixels: self.size,
            pixels_per_point: output.pixels_per_point,
        };
        let jobs = self.ctx.tessellate(output.shapes, screen.pixels_per_point);
        for (id, deltas) in output.textures_delta.set.drain() {
            for delta in deltas {
                if delta.image.width() > 0 && delta.image.height() > 0 {
                    self.renderer.update_texture(device, queue, id, &delta);
                }
            }
        }
        let mut encoder = device.create_command_encoder(&wgpu::CommandEncoderDescriptor::default());
        let extra = self
            .renderer
            .update_buffers(device, queue, &mut encoder, &jobs, &screen);
        let pass = encoder.begin_render_pass(&wgpu::RenderPassDescriptor {
            color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                view: &pipeline.view,
                resolve_target: None,
                ops: wgpu::Operations {
                    load: wgpu::LoadOp::Clear(wgpu::Color::BLACK),
                    store: wgpu::StoreOp::Store,
                },
                depth_slice: None,
            })],
            ..Default::default()
        });
        self.renderer
            .render(&mut pass.forget_lifetime(), &jobs, &screen);
        pipeline.submit(encoder, extra)?;
        for id in output.textures_delta.free.drain() {
            self.renderer.free_texture(&id);
        }
        pipeline.encode(tick)
    }
}

fn draw_overlay(
    overlay: &UiOverlay,
    ctx: &egui::Context,
    outputs: &[Output],
    endpoints: &[String],
    stats: &StatisticsInformationEvent,
) {
    if matches!(overlay, UiOverlay::BuiltIn) {
        for (index, output) in outputs.iter().enumerate() {
            let r = output.rect;
            let rect = Rect::from_min_size(
                Pos2::new(r.x as f32, r.y as f32),
                Vec2::new(r.width as f32, r.height as f32),
            );
            breakwater_egui_overlay::draw_stats(
                ctx,
                Some((index, rect)),
                endpoints,
                stats.connections,
                stats.ips_v6,
                stats.ips_v4,
                stats.bytes_per_s,
            );
        }
    } else {
        // Plugins own the whole canvas and may keep animation state between calls.
        overlay.draw_ui(
            0,
            ctx,
            endpoints,
            stats.connections,
            stats.ips_v6,
            stats.ips_v4,
            stats.bytes_per_s,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_endpoint_has_the_same_position_in_every_crop() {
        let ctx = egui::Context::default();
        let outputs: Vec<Output> = (0..6)
            .map(|i| format!("node{i}=0x{},1920x1080", i * 1080).parse().unwrap())
            .collect();
        let endpoints = ["flood.c3pixelflut.de:1337".to_owned()];
        let draw = |time| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1920.0, 6480.0))),
                    time: Some(time),
                    ..Default::default()
                },
                |ui| {
                    draw_overlay(
                        &UiOverlay::BuiltIn,
                        ui.ctx(),
                        &outputs,
                        &endpoints,
                        &StatisticsInformationEvent::default(),
                    );
                },
            );
            output.textures_delta.clear();
            output.shapes
        };
        // Let egui measure the areas and grids before checking the rendered labels.
        let _ = draw(0.0);
        let _ = draw(0.5);
        let output = draw(1.0);
        let positions: Vec<_> = output
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) if t.galley.text() == endpoints[0] => Some(t.pos),
                _ => None,
            })
            .collect();
        assert_eq!(positions.len(), outputs.len());
        for output in outputs {
            assert!(positions.contains(&(positions[0] + Vec2::new(0.0, output.rect.y as f32))));
        }
    }
}
