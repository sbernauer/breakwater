use breakwater_egui_overlay::OverlayTarget;
use color_eyre::eyre;
use eframe::{egui_wgpu, wgpu};
use egui::{Pos2, Rect, Vec2};

use super::{Output, UiOverlay, media::Pipeline};
use crate::{
    sinks::egui::view::{draw_canvas, overlay_frame, upload_canvas},
    statistics::StatisticsInformationEvent,
};

pub(super) struct Compositor<'a> {
    ctx: egui::Context,
    renderer: egui_wgpu::Renderer,
    canvas: wgpu::Texture,
    texture_id: egui::TextureId,
    size: [u32; 2],
    overlay: &'a UiOverlay,
    targets: Vec<OverlayTarget>,
    endpoints: &'a [String],
    fps: u32,
    pub pipeline: Pipeline,
}

impl<'a> Compositor<'a> {
    pub fn new(
        pipeline: Pipeline,
        size: [u32; 2],
        overlay: &'a UiOverlay,
        outputs: &[Output],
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
            targets: overlay_targets(outputs),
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
        let canvas_rect = Rect::from_min_size(Pos2::ZERO, Vec2::new(w as f32, h as f32));
        let input = egui::RawInput {
            screen_rect: Some(canvas_rect),
            time: Some(tick as f64 / f64::from(self.fps)),
            predicted_dt: 1.0 / self.fps as f32,
            max_texture_side: Some(device.limits().max_texture_dimension_2d as usize),
            ..Default::default()
        };
        let frame = overlay_frame(&self.targets, self.endpoints, stats);
        let mut output = self.ctx.run_ui(input, |root| {
            let ctx = root.ctx();
            draw_canvas(ctx, self.texture_id, self.canvas.size(), canvas_rect);
            self.overlay.draw_ui(ctx, &frame);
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

fn overlay_targets(outputs: &[Output]) -> Vec<OverlayTarget> {
    outputs
        .iter()
        .enumerate()
        .map(|(index, output)| {
            let rect = output.rect.egui_rect();
            OverlayTarget {
                index,
                source: rect,
                destination: rect,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn built_in_endpoint_has_the_same_position_in_every_crop() {
        let ctx = egui::Context::default();
        // Include a crop smaller than egui's initial area size (600×400).
        let outputs: Vec<Output> = (0..6)
            .map(|i| {
                let size = if i == 5 { "640x360" } else { "1920x1080" };
                format!("node{i}=0x{},{size}", i * 1080).parse().unwrap()
            })
            .collect();
        let endpoints = ["flood.c3pixelflut.de:1337".to_owned()];
        let targets = overlay_targets(&outputs);
        let frame = overlay_frame(&targets, &endpoints, &StatisticsInformationEvent::default());
        let draw = |time| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1920.0, 6480.0))),
                    time: Some(time),
                    ..Default::default()
                },
                |ui| UiOverlay::BuiltIn.draw_ui(ui.ctx(), &frame),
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
        for (index, output) in outputs.iter().enumerate() {
            assert_eq!(targets[index].index, index);
            assert_eq!(targets[index].source, output.rect.egui_rect());
            assert_eq!(targets[index].destination, targets[index].source);
            assert!(positions.contains(&(positions[0] + Vec2::new(0.0, output.rect.y as f32))));
        }
    }
}
