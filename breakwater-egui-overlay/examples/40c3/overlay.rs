//! 40C3 Pixelflut overlay. See docs/custom-overlay.md for build and loading instructions.

use breakwater_egui_overlay::{
    DEFAULT_OVERLAY, DynamicOverlay, OverlayFrame, OverlayTarget, VERSIONS, Versions,
};
use egui::{
    Align2, Color32, ColorImage, Context, FontData, FontDefinitions, FontFamily, FontId, Id,
    LayerId, Order, Painter, Pos2, Rect, TextureHandle, TextureOptions, Vec2, emath::TSTransform,
    pos2, vec2,
};

const HD: Vec2 = vec2(1920.0, 1080.0);
const MARGIN: f32 = 32.0;
const DARK: Color32 = Color32::from_rgb(0x03, 0x12, 0x02);
const PALE: Color32 = Color32::from_rgb(0xdf, 0xee, 0xd5);
const MAGENTA: Color32 = Color32::from_rgb(0xeb, 0x5d, 0x9d);
const UNLIT: Color32 = Color32::from_rgb(0x58, 0x47, 0x44);
const HEART_SCALE_GBIT: f64 = 40.0;
const FLAG_NOTICE: &str = "PLEASE RESPECT 40C3’S POLICY\nPROHIBITING NATIONAL FLAGS.";

#[unsafe(no_mangle)]
pub extern "C" fn versions() -> Versions {
    VERSIONS
}

#[unsafe(no_mangle)]
pub extern "C" fn new() -> DynamicOverlay {
    DynamicOverlay {
        draw_ui,
        ..DEFAULT_OVERLAY
    }
}

fn load_fonts_and_heart(ctx: &Context) -> TextureHandle {
    let id = Id::unique("40c3-blinkenheart");
    if let Some(texture) = ctx.data(|d| d.get_temp(id)) {
        return texture;
    }

    let mut fonts = FontDefinitions::default();
    for (name, bytes) in [
        (
            "Jersey",
            include_bytes!("assets/jersey-10-latin-400-normal.ttf").as_slice(),
        ),
        (
            "Hack Bold",
            include_bytes!("assets/Hack-Bold.ttf").as_slice(),
        ),
    ] {
        fonts
            .font_data
            .insert(name.into(), FontData::from_static(bytes).into());
        fonts.families.insert(
            FontFamily::Name(name.into()),
            vec![name.into(), "Hack".into()],
        );
    }
    ctx.set_fonts(fonts);

    let image = image::load_from_memory(include_bytes!("assets/blinkenheart.png"))
        .expect("bundled 40C3 Blinkenheart PNG")
        .to_rgba8();
    let size = [image.width() as usize, image.height() as usize];
    let texture = ctx.load_texture(
        "Blinkenheart",
        ColorImage::from_rgba_unmultiplied(size, &image),
        TextureOptions::LINEAR,
    );
    ctx.data_mut(|d| d.insert_temp(id, texture.clone()));
    texture
}

struct Readout {
    address: String,
    ipv6: String,
    connections: String,
    rx: String,
    heart_fill: f32,
}

impl Readout {
    fn new(frame: &OverlayFrame<'_>) -> Self {
        let bits = frame.bytes_per_s as f64 * 8.0;
        Self {
            address: if frame.advertised_endpoints.is_empty() {
                "No address".into()
            } else {
                frame.advertised_endpoints.join("\n")
            },
            ipv6: frame.ips_v6.to_string(),
            connections: frame.connections.to_string(),
            rx: rate(bits),
            heart_fill: heart_fill(bits),
        }
    }
}

fn rate(bits: f64) -> String {
    for (unit, divisor) in [("T", 1e12), ("G", 1e9), ("M", 1e6), ("k", 1e3)] {
        if bits >= divisor {
            return format!("{:.2} {unit}bit/s", bits / divisor);
        }
    }
    format!("{bits:.0} bit/s")
}

fn heart_fill(bits_per_s: f64) -> f32 {
    (bits_per_s / (HEART_SCALE_GBIT * 1e9)).min(1.0) as f32
}

extern "C" fn draw_ui(_: *mut std::ffi::c_void, ctx: &Context, frame: &OverlayFrame<'_>) {
    let heart = load_fonts_and_heart(ctx);
    let stats = Readout::new(frame);
    for target in frame.targets {
        draw_target(ctx, target, &heart, &stats);
    }
}

fn draw_target(ctx: &Context, target: &OverlayTarget, heart: &TextureHandle, stats: &Readout) {
    if !target.source.is_positive() || !target.destination.is_positive() {
        return;
    }

    // Only subdivide exact grids of HD projectors. Fit all other targets as a single display.
    let grid = target.source.size() / HD;
    let grid = if grid == grid.floor() {
        grid
    } else {
        Vec2::splat(1.0)
    };
    let tile = target.destination.size() / grid;
    let scale = (tile / HD).min_elem();
    let bounds = Rect::from_min_size(Pos2::ZERO, tile / scale);
    for y in 0..grid.y as usize {
        for x in 0..grid.x as usize {
            let cell = vec2(x as f32, y as f32);
            let origin = target.destination.min + cell * tile;
            let layer = LayerId::new(Order::Foreground, Id::unique(("40c3", target.index, x, y)));
            let p = Painter::new(ctx.clone(), layer, bounds);
            draw_header(&p, target.source.min + cell * HD, &stats.address);
            if target.index == 0 && x == 0 && y == 0 && std::env::var_os("FLAG_POLICY").is_some() {
                let notice = Rect::from_min_max(pos2(20.0, 100.0), pos2(HD.x / 2.0, 252.0));
                p.rect_filled(notice, 0, Color32::BLACK);
                fit(
                    &p,
                    notice.shrink2(vec2(20.0, 12.0)),
                    Align2::LEFT_CENTER,
                    FLAG_NOTICE,
                    bold(54.0),
                    Color32::WHITE,
                );
            }
            draw_card(&p, heart, stats);
            ctx.transform_layer_shapes(layer, TSTransform::new(origin.to_vec2(), scale));
        }
    }
}

fn jersey(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("Jersey".into()))
}

fn bold(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name("Hack Bold".into()))
}

// Keep long addresses and growing counters inside their own parts of the overlay.
fn fit(p: &Painter, area: Rect, align: Align2, text: &str, mut font: FontId, color: Color32) {
    let mut galley = p.layout_no_wrap(text.into(), font.clone(), color);
    let scale = (area.size() / galley.size()).min_elem();
    if scale < 1.0 {
        font.size *= scale;
        galley = p.layout_no_wrap(text.into(), font, color);
    }
    p.galley(
        align.align_size_within_rect(galley.size(), area).min,
        galley,
        color,
    );
}

fn draw_header(p: &Painter, offset: Pos2, address: &str) {
    let label = format!("OFFSET {} {}", offset.x as u32, offset.y as u32);
    let galley = p.layout_no_wrap(label, bold(23.0), PALE);
    let tag = Rect::from_min_size(pos2(MARGIN, MARGIN), vec2(galley.size().x + 62.0, 48.0));
    p.rect_filled(tag, 0, DARK);
    let corner = tag.min + vec2(16.0, 15.0);
    p.line_segment([corner, corner + vec2(20.0, 0.0)], (4.0, MAGENTA));
    p.line_segment([corner, corner + vec2(0.0, 20.0)], (4.0, MAGENTA));
    p.rect_filled(
        Rect::from_center_size(corner + vec2(13.0, 13.0), Vec2::splat(8.0)),
        0,
        MAGENTA,
    );
    p.galley(
        tag.left_center() + vec2(48.0, -galley.size().y / 2.0),
        galley,
        PALE,
    );

    let bar =
        Align2::CENTER_TOP.anchor_size(pos2(p.clip_rect().center().x, MARGIN), vec2(852.0, 68.0));
    let title = bar.with_max_x(bar.left() + 212.0);
    p.rect_filled(bar, 0, DARK);
    p.rect_filled(title, 0, MAGENTA);
    p.text(
        title.center(),
        Align2::CENTER_CENTER,
        "PIXELFLUT",
        jersey(53.0),
        DARK,
    );
    let area = bar.with_min_x(title.right()).shrink2(vec2(16.0, 3.0));
    fit(p, area, Align2::CENTER_CENTER, address, bold(40.0), PALE);
}

fn draw_card(p: &Painter, heart: &TextureHandle, stats: &Readout) {
    let anchor = p.clip_rect().right_bottom() - vec2(MARGIN, MARGIN + 70.0);
    let card = Align2::RIGHT_BOTTOM.anchor_size(anchor, vec2(498.0, 212.0));
    let body = card.with_max_y(card.top() + 152.0);
    p.rect_filled(body, 0, DARK);
    let windows = Rect::from_min_size(body.min + vec2(18.0, 16.0), vec2(126.0, 120.0));
    let uv = Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0));
    p.image(heart.id(), windows, uv, UNLIT);
    let lit = windows.with_min_y(windows.bottom() - windows.height() * stats.heart_fill);
    p.with_clip_rect(lit)
        .image(heart.id(), windows, uv, MAGENTA);

    let rx = Rect::from_min_size(body.min + vec2(166.0, 66.0), vec2(314.0, 76.0));
    p.text(
        body.min + vec2(166.0, 41.0),
        Align2::LEFT_CENTER,
        "RX",
        jersey(57.0),
        MAGENTA,
    );
    p.text(
        body.right_top() + vec2(-22.0, 41.0),
        Align2::RIGHT_CENTER,
        format!("0–{HEART_SCALE_GBIT} Gbit/s"),
        FontId::monospace(22.0),
        PALE,
    );
    fit(p, rx, Align2::LEFT_CENTER, &stats.rx, jersey(68.0), PALE);

    let row = card.with_min_y(body.bottom() + 4.0);
    for (cell, label, value) in [
        (
            row.with_max_x(row.left() + 250.0),
            "Distinct IPv6",
            &stats.ipv6,
        ),
        (
            row.with_min_x(row.left() + 254.0),
            "Connections",
            &stats.connections,
        ),
    ] {
        p.rect_filled(cell, 0, MAGENTA);
        let inner = cell.shrink2(vec2(12.0, 6.0));
        let name = p.text(
            inner.left_center(),
            Align2::LEFT_CENTER,
            label,
            jersey(34.0),
            DARK,
        );
        fit(
            p,
            inner.with_min_x(name.right() + 6.0),
            Align2::RIGHT_CENTER,
            value,
            bold(27.0),
            DARK,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heart_saturates_at_40_gbit_without_capping_rx() {
        for (bits, expected) in [(0.0, 0.0), (20e9, 0.5), (40e9, 1.0), (50e9, 1.0)] {
            assert!((heart_fill(bits) - expected).abs() < f32::EPSILON);
        }
        assert_eq!(rate(50e9), "50.00 Gbit/s");
    }

    fn render(targets: &[OverlayTarget]) -> Vec<egui::epaint::ClippedShape> {
        let ctx = Context::default();
        let frame = OverlayFrame {
            targets,
            advertised_endpoints: &["test:1337".into()],
            connections: 42,
            ips_v6: 17,
            ips_v4: 8,
            bytes_per_s: 125_000_000,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, HD * 2.0)),
                ..Default::default()
            },
            |ui| draw_ui(std::ptr::null_mut(), ui.ctx(), &frame),
        );
        output.textures_delta.clear();
        output.shapes
    }

    #[test]
    fn one_origin_and_one_bottom_right_readout_per_projector() {
        let crops = [pos2(1920.0, 1080.0), Pos2::ZERO].map(|pos| Rect::from_min_size(pos, HD));
        let targets = std::array::from_fn::<_, 2, _>(|index| OverlayTarget {
            index,
            source: crops[index],
            destination: crops[index],
        });
        let shapes = render(&targets);
        for crop in crops {
            let labels: Vec<_> = shapes
                .iter()
                .filter_map(|s| match &s.shape {
                    egui::Shape::Text(t) if s.clip_rect == crop => {
                        Some((t.galley.text(), t.pos - crop.min))
                    }
                    _ => None,
                })
                .collect();
            let origins: Vec<_> = labels
                .iter()
                .filter(|(s, _)| s.starts_with("OFFSET"))
                .collect();
            assert_eq!(origins.len(), 1);
            assert_eq!(
                origins[0].0,
                format!("OFFSET {} {}", crop.left(), crop.top())
            );
            assert!(origins[0].1.x < 100.0 && origins[0].1.y < 100.0);
            assert!(labels.iter().any(|&(text, _)| text == "test:1337"));
            assert_eq!(
                labels.iter().any(|&(text, _)| text == FLAG_NOTICE),
                crop == crops[0] && std::env::var_os("FLAG_POLICY").is_some()
            );
            for text in ["RX", "0–40 Gbit/s", "1.00 Gbit/s", "17", "42"] {
                assert!(labels.iter().any(|&(s, pos)| s == text
                    && pos.x > 1390.0
                    && (766.0..978.0).contains(&pos.y)));
            }
        }
    }

    #[test]
    fn scaled_grid_uses_canvas_offsets_and_window_positions() {
        let shapes = render(&[OverlayTarget {
            index: 0,
            source: Rect::from_min_size(pos2(0.0, 2160.0), vec2(1920.0, 2160.0)),
            destination: Rect::from_min_size(pos2(480.0, 0.0), vec2(960.0, 1080.0)),
        }]);
        let labels: Vec<_> = shapes
            .iter()
            .filter_map(|s| match &s.shape {
                egui::Shape::Text(t) => Some((t.galley.text(), s.clip_rect)),
                _ => None,
            })
            .collect();
        for (y, offset) in [(0.0, "OFFSET 0 2160"), (540.0, "OFFSET 0 3240")] {
            let tile = Rect::from_min_size(pos2(480.0, y), HD * 0.5);
            assert!(labels.contains(&(offset, tile)));
            assert!(labels.contains(&("RX", tile)));
            assert_eq!(
                labels.contains(&(FLAG_NOTICE, tile)),
                y == 0.0 && std::env::var_os("FLAG_POLICY").is_some()
            );
        }
    }

    #[test]
    fn secondary_square_window_keeps_text_inside_the_canvas() {
        let destination = Rect::from_min_size(pos2(420.0, 0.0), Vec2::splat(1080.0));
        let shapes = render(&[OverlayTarget {
            index: 1,
            source: Rect::from_min_size(pos2(100.0, 200.0), destination.size()),
            destination,
        }]);
        let mut labels = Vec::new();
        for shape in &shapes {
            if let egui::Shape::Text(text) = &shape.shape {
                assert!(destination.contains(text.pos));
                labels.push(text.galley.text());
            }
        }
        assert!(labels.contains(&"OFFSET 100 200"));
        assert!(labels.contains(&"RX"));
        assert!(!labels.contains(&FLAG_NOTICE));
    }
}
