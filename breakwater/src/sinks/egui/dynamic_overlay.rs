use std::path::Path;

use breakwater_egui_overlay::{DEFAULT_OVERLAY, DynamicOverlay, OverlayFrame, Versions};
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
    pub fn load(path: Option<&Path>) -> eyre::Result<Self> {
        match path {
            Some(path) => load_and_check(path).context("failed to load dynamic overlay"),
            None => Ok(Self::BuiltIn),
        }
    }

    pub fn draw_ui(&self, ctx: &egui::Context, frame: &OverlayFrame<'_>) {
        let overlay = match self {
            Self::BuiltIn => &DEFAULT_OVERLAY,
            Self::Dynamic { overlay, .. } => overlay,
        };
        (overlay.draw_ui)(overlay.data, ctx, frame);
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

/// loads a dynamic library for a custom overlay and checks its version
#[instrument(err)]
pub fn load_and_check(dylib_path: impl AsRef<Path> + std::fmt::Debug) -> eyre::Result<UiOverlay> {
    unsafe {
        let dylib = libloading::Library::new(dylib_path.as_ref().as_os_str())
            .context("failed to load dynamic library")?;
        let dylib_versions: libloading::Symbol<extern "C" fn() -> Versions> = dylib
            .get(b"versions")
            .context("failed to locate 'versions()' function")?;

        let dylib_versions = dylib_versions();

        if dylib_versions != breakwater_egui_overlay::VERSIONS {
            tracing::error!(
                "dylib versions ({dylib_versions:?}) do not match our versions ({:?})",
                breakwater_egui_overlay::VERSIONS
            );
            eyre::bail!("dynamic overlay version check failed");
        }

        let dylib_new: libloading::Symbol<extern "C" fn() -> DynamicOverlay> = dylib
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
