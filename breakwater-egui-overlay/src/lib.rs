pub use eframe;
pub use egui;
use egui::Margin;

use crate::colors::{COLOR_BACKGROUND, COLOR_HIGHLIGHT, COLOR_PRIMARY};

/// rustc version that compiled this crate
//
// Currently it's not supported to read the rust version from a cargo env,
// so we need to gather it ourselves.
// See https://github.com/rust-lang/cargo/issues/4408 for details
const RUSTC_VERSION: *const std::ffi::c_char = concat!(
    include_str!(concat!(env!("OUT_DIR"), "/RUSTC_VERSION.txt")),
    "\0"
)
.as_ptr()
.cast();

const BREAKWATER_VERSION: *const std::ffi::c_char =
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr().cast();

/// egui doesn't export its version, a test checks that this matches the `Cargo.lock`
const EGUI_VERSION: &std::ffi::CStr = c"0.38";

/// Breakwater only loads overlays with the same versions, as Rust types such as `egui::Context` are passed to them.
//
// Overlays return this struct by value from `versions_v2()`. When changing the fields, also increase the version of the
// struct and that function. Otherwise, breakwater might crash on overlays built before the change instead of rejecting
// them.
#[repr(C)]
#[derive(Clone)]
pub struct VersionsV2 {
    pub rustc: *const std::ffi::c_char,
    pub breakwater: *const std::ffi::c_char,
    pub egui: *const std::ffi::c_char,
}

impl std::fmt::Debug for VersionsV2 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use std::ffi::CStr;

        #[derive(Debug)]
        #[allow(dead_code)]
        struct VersionsV2<'a> {
            rustc: &'a CStr,
            breakwater: &'a CStr,
            egui: &'a CStr,
        }

        unsafe {
            VersionsV2 {
                rustc: CStr::from_ptr(self.rustc),
                breakwater: CStr::from_ptr(self.breakwater),
                egui: CStr::from_ptr(self.egui),
            }
            .fmt(f)
        }
    }
}

pub const VERSIONS: VersionsV2 = VersionsV2 {
    rustc: RUSTC_VERSION,
    breakwater: BREAKWATER_VERSION,
    egui: EGUI_VERSION.as_ptr(),
};

impl PartialEq for VersionsV2 {
    fn eq(&self, other: &Self) -> bool {
        use std::ffi::CStr;

        unsafe {
            CStr::from_ptr(self.rustc).eq(CStr::from_ptr(other.rustc))
                && CStr::from_ptr(self.breakwater).eq(CStr::from_ptr(other.breakwater))
                && CStr::from_ptr(self.egui).eq(CStr::from_ptr(other.egui))
        }
    }
}

pub type New = extern "C" fn(*mut std::ffi::c_void);
pub type Drop = extern "C" fn(*mut std::ffi::c_void);
#[allow(improper_ctypes_definitions)] // only called from rust
pub type DrawUi = extern "C" fn(
    data: *mut std::ffi::c_void,
    viewport_idx: u32,
    ctx: &egui::Context,
    advertised_endpoints: &[String],
    connections: u32,
    ips_v6: u32,
    ips_v4: u32,
    bytes_per_s: u64,
);

#[repr(C)]
pub struct DynamicOverlay {
    pub data: *mut std::ffi::c_void,
    pub new: *const New,
    pub draw_ui: DrawUi,
    pub drop: *const Drop,
}

/// 38c3 colors
#[allow(dead_code)]
mod colors {
    use egui::Color32;

    pub const COLOR_PRIMARY: Color32 = Color32::from_rgb(0xFF, 0x50, 0x53);
    pub const COLOR_HIGHLIGHT: Color32 = Color32::from_rgb(0xFE, 0xF2, 0xFF);
    pub const COLOR_ACCENT_A: Color32 = Color32::from_rgb(0xB2, 0xAA, 0xFF);
    pub const COLOR_ACCENT_B: Color32 = Color32::from_rgb(0x6A, 0x5F, 0xDB);
    pub const COLOR_ACCENT_C: Color32 = Color32::from_rgb(0x29, 0x11, 0x4C);
    pub const COLOR_ACCENT_D: Color32 = Color32::from_rgb(0x26, 0x1A, 0x66);
    pub const COLOR_ACCENT_E: Color32 = Color32::from_rgb(0x19, 0x0B, 0x2F);
    pub const COLOR_BACKGROUND: Color32 = Color32::from_rgb(0x0F, 0x00, 0x0A);
}

pub const DEFAULT_OVERLAY: DynamicOverlay = DynamicOverlay {
    data: std::ptr::null_mut(),
    new: std::ptr::null(),
    draw_ui: draw_ui as _,
    drop: std::ptr::null(),
};

#[allow(improper_ctypes_definitions)]
extern "C" fn draw_ui(
    _: *mut std::ffi::c_void,
    viewport_idx: u32,
    ctx: &egui::Context,
    advertised_endpoints: &[String],
    connections: u32,
    ips_v6: u32,
    ips_v4: u32,
    bytes_per_s: u64,
) {
    // only display on first viewport
    if viewport_idx > 0 {
        return;
    }

    let stats_frame = egui::Frame {
        fill: COLOR_BACKGROUND.gamma_multiply(0.7),
        stroke: egui::Stroke::new(1.0_f32, COLOR_PRIMARY),
        corner_radius: egui::CornerRadius::same(10),
        shadow: eframe::epaint::Shadow::default(),
        inner_margin: Margin::same(12),
        outer_margin: Margin::same(12),
    };

    egui::Area::new(egui::Id::unique("overlay_area"))
        .movable(true)
        .default_pos(egui::pos2(20.0, 20.0))
        .show(ctx, |ui| {
            stats_frame.show(ui, |ui| {
                ui.label(
                    egui::RichText::new("breakwater | Pixelflut")
                        .size(48.0)
                        .color(COLOR_HIGHLIGHT),
                );
                ui.separator();

                egui::Grid::new(egui::Id::unique("stats_header_grid")).show(ui, |ui| {
                    for ep in advertised_endpoints {
                        ui.label(
                            egui::RichText::new(ep)
                                .color(COLOR_HIGHLIGHT)
                                .size(32.0)
                                .strong(),
                        );
                        ui.end_row();
                    }
                });

                ui.separator();
                egui::Grid::new(egui::Id::unique("stats_metrics_grid")).show(ui, |ui| {
                    ui.label(
                        egui::RichText::new("Connections: ")
                            .color(COLOR_HIGHLIGHT)
                            .size(24.0),
                    );
                    ui.label(
                        egui::RichText::new(format!("{connections}"))
                            .color(COLOR_HIGHLIGHT)
                            .size(24.0)
                            .strong(),
                    );
                    ui.label(
                        egui::RichText::new("IPv6: ")
                            .color(COLOR_HIGHLIGHT)
                            .size(24.0),
                    );
                    ui.label(
                        egui::RichText::new(format!("{ips_v6}"))
                            .color(COLOR_HIGHLIGHT)
                            .size(24.0)
                            .strong(),
                    );
                    ui.end_row();
                    ui.label(
                        egui::RichText::new("RX: ")
                            .color(COLOR_HIGHLIGHT)
                            .size(24.0),
                    );
                    ui.label(
                        egui::RichText::new(format!(
                            "{:.2} GBit/s       ",
                            (bytes_per_s * 8) as f32 / 1024.0 / 1024.0 / 1024.0
                        ))
                        .color(COLOR_HIGHLIGHT)
                        .size(24.0)
                        .strong(),
                    );
                    ui.label(
                        egui::RichText::new("IPv4: ")
                            .color(COLOR_HIGHLIGHT)
                            .size(24.0),
                    );
                    ui.label(
                        egui::RichText::new(format!("{ips_v4}"))
                            .color(COLOR_HIGHLIGHT)
                            .size(24.0)
                            .strong(),
                    );
                    ui.end_row();
                });
            });
        });
}

#[cfg(test)]
mod tests {
    use super::EGUI_VERSION;

    #[test]
    fn egui_version_matches_lockfile() {
        let egui_version = EGUI_VERSION.to_str().expect("EGUI_VERSION should be UTF-8");
        let locked_version = include_str!("../../Cargo.lock")
            .lines()
            .skip_while(|line| *line != r#"name = "egui""#)
            .nth(1)
            .and_then(|line| line.strip_prefix(r#"version = ""#)?.strip_suffix('"'))
            .expect("Cargo.lock should contain egui");

        assert!(
            locked_version.starts_with(&format!("{egui_version}.")),
            "EGUI_VERSION is {egui_version}, but Cargo.lock contains egui {locked_version}. Please update EGUI_VERSION"
        );
    }
}
