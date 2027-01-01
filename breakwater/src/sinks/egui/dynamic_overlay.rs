use std::path::Path;

use breakwater_egui_overlay::{DynamicOverlay, VERSIONS, VersionsV2};
use color_eyre::eyre::{self, Context};
use tracing::instrument;

#[derive(Default)]
pub enum UiOverlay {
    #[default]
    BuiltIn,
    Dynamic {
        _lib: libloading::Library,
        overlay: DynamicOverlay,
    },
}

/// Safety:
/// UiOverlay never leaves the main thread but tokio does not know that :-)
unsafe impl Send for UiOverlay {}

/// Safety:
/// UiOverlay never leaves the main thread but tokio does not know that :-)
unsafe impl Sync for UiOverlay {}

impl UiOverlay {
    #[allow(clippy::too_many_arguments)]
    pub fn draw_ui(
        &self,
        viewport_idx: u32,
        ctx: &egui::Context,
        advertised_endpoints: &[String],
        connections: u32,
        ips_v6: u32,
        ips_v4: u32,
        bytes_per_s: u64,
    ) {
        match self {
            UiOverlay::BuiltIn => {
                (breakwater_egui_overlay::DEFAULT_OVERLAY.draw_ui)(
                    breakwater_egui_overlay::DEFAULT_OVERLAY.data,
                    viewport_idx,
                    ctx,
                    advertised_endpoints,
                    connections,
                    ips_v6,
                    ips_v4,
                    bytes_per_s,
                );
            }
            UiOverlay::Dynamic { overlay, .. } => {
                (overlay.draw_ui)(
                    overlay.data,
                    viewport_idx,
                    ctx,
                    advertised_endpoints,
                    connections,
                    ips_v6,
                    ips_v4,
                    bytes_per_s,
                );
            }
        }
    }
}

impl Drop for UiOverlay {
    fn drop(&mut self) {
        match self {
            UiOverlay::BuiltIn => {}
            UiOverlay::Dynamic { overlay, .. } => {
                if !overlay.drop.is_null() {
                    unsafe { (*overlay.drop)(overlay.data) }
                }
            }
        }
    }
}

/// loads a dynamic library for a custom overlay and checks its versions
#[instrument(err)]
pub fn load_and_check(dylib_path: impl AsRef<Path> + std::fmt::Debug) -> eyre::Result<UiOverlay> {
    unsafe {
        let dylib = libloading::Library::new(dylib_path.as_ref().as_os_str())
            .context("failed to load dynamic library")?;
        let dylib_versions: libloading::Symbol<extern "C" fn() -> VersionsV2> = dylib
            .get(b"versions_v2")
            .context("failed to locate 'versions_v2()' function")?;

        let dylib_versions = dylib_versions();

        if dylib_versions != VERSIONS {
            tracing::error!(
                "dylib versions ({dylib_versions:?}) do not match our versions ({VERSIONS:?})"
            );
            eyre::bail!("dynamic overlay version check failed");
        }

        let dylib_new: libloading::Symbol<fn() -> DynamicOverlay> = dylib
            .get(b"new")
            .context("failed to locate 'new()' function")?;

        let overlay = dylib_new();

        if !overlay.new.is_null() {
            (*overlay.new)(overlay.data);
        }

        Ok(UiOverlay::Dynamic {
            _lib: dylib,
            overlay,
        })
    }
}
