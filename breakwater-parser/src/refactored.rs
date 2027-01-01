use std::sync::Arc;

use fearless_simd::{Level, Simd, dispatch};
use fearless_simd_macros::simd;

use crate::{
    HELP_TEXT, Parser,
    framebuffer::FrameBuffer,
    original::{
        HELP_PATTERN, OFFSET_PATTERN, PB_COMMAND_LEN, PB_PATTERN, PX_PATTERN, SIZE_PATTERN,
        parse_pixel_coordinates, simd_unhex,
    },
};

const PARSER_LOOKAHEAD: usize = "PX 1234 1234 rrggbbaa\n".len(); // Longest possible command

/// A feature this build enables, but RefactoredParser doesn't implement
pub(crate) const UNSUPPORTED_ENABLED_FEATURE: Option<&str> = if cfg!(feature = "binary-sync-pixels")
{
    Some("binary-sync-pixels")
} else {
    None
};

pub struct RefactoredParser<FB: FrameBuffer> {
    connection_x_offset: usize,
    connection_y_offset: usize,
    fb: Arc<FB>,
    /// The best SIMD instruction set of the CPU we are running on. `Level::new()` detects it at most
    /// once per connection.
    simd_level: Level,
}

impl<FB: FrameBuffer> RefactoredParser<FB> {
    pub fn new(fb: Arc<FB>) -> Self {
        Self {
            connection_x_offset: 0,
            connection_y_offset: 0,
            fb,
            simd_level: Level::new(),
        }
    }

    #[simd]
    #[inline(always)]
    fn handle_pixel<S: Simd>(
        &self,
        simd: S,
        buffer: &[u8],
        current_ts: FB::Timestamp,
        mut idx: usize,
        response: &mut Vec<u8>,
    ) -> (usize, usize) {
        let previous = idx;
        idx += 3;

        let (mut x, mut y, present) = parse_pixel_coordinates(buffer.as_ptr(), &mut idx);

        if present {
            x += self.connection_x_offset;
            y += self.connection_y_offset;

            // Separator between coordinates and color
            if unsafe { *buffer.get_unchecked(idx) } == b' ' {
                idx += 1;

                // TODO: Determine what clients use more: RGB, RGBA or gg variant.
                // If RGBA is used more often move the RGB code below the RGBA code

                // Must be followed by 6 bytes RGB and newline or ...
                if unsafe { *buffer.get_unchecked(idx + 6) } == b'\n' {
                    idx += 7;
                    self.handle_rgb(simd, idx, buffer, current_ts, x, y);
                    (idx, idx)
                }
                // ... or must be followed by 8 bytes RGBA and newline
                else if unsafe { *buffer.get_unchecked(idx + 8) } == b'\n' {
                    idx += 9;
                    self.handle_rgba(simd, idx, buffer, current_ts, x, y);
                    (idx, idx)
                }
                // ... for the efficient/lazy clients
                else if unsafe { *buffer.get_unchecked(idx + 2) } == b'\n' {
                    idx += 3;
                    self.handle_gray(simd, idx, buffer, current_ts, x, y);
                    (idx, idx)
                } else {
                    (idx, previous)
                }
            }
            // End of command to read Pixel value
            else if unsafe { *buffer.get_unchecked(idx) } == b'\n' {
                idx += 1;
                self.handle_get_pixel(response, x, y);
                (idx, idx)
            } else {
                (idx, previous)
            }
        } else {
            (idx, previous)
        }
    }

    #[inline(always)]
    fn handle_binary_pixel(
        &self,
        buffer: &[u8],
        current_ts: FB::Timestamp,
        mut idx: usize,
    ) -> (usize, usize) {
        idx += 2;

        let command_bytes = unsafe { (buffer.as_ptr().add(idx) as *const u64).read_unaligned() };

        let x = u16::from_le((command_bytes) as u16);
        let y = u16::from_le((command_bytes >> 16) as u16);
        let rgba = u32::from_le((command_bytes >> 32) as u32);

        // TODO: Support alpha channel (behind alpha feature flag)
        self.fb
            .set(x as usize, y as usize, rgba | 0xff00_0000, current_ts);

        idx += 8;
        (idx, idx)
    }

    #[inline(always)]
    fn handle_offset(&mut self, idx: &mut usize, buffer: &[u8]) {
        let (x, y, present) = parse_pixel_coordinates(buffer.as_ptr(), idx);

        // End of command to set offset
        if present && unsafe { *buffer.get_unchecked(*idx) } == b'\n' {
            self.connection_x_offset = x;
            self.connection_y_offset = y;
        }
    }

    #[inline(always)]
    fn handle_size(&self, response: &mut Vec<u8>) {
        response.extend_from_slice(
            format!("SIZE {} {}\n", self.fb.get_width(), self.fb.get_height()).as_bytes(),
        );
    }

    #[inline(always)]
    fn handle_help(response: &mut Vec<u8>) {
        response.extend_from_slice(HELP_TEXT);
    }

    #[simd]
    #[inline(always)]
    fn handle_rgb<S: Simd>(
        &self,
        simd: S,
        idx: usize,
        buffer: &[u8],
        current_ts: FB::Timestamp,
        x: usize,
        y: usize,
    ) {
        let rgba: u32 = simd_unhex(simd, unsafe { buffer.as_ptr().add(idx - 7) });

        self.fb.set(x, y, rgba | 0xff00_0000, current_ts);
    }

    #[cfg(not(feature = "alpha"))]
    #[simd]
    #[inline(always)]
    fn handle_rgba<S: Simd>(
        &self,
        simd: S,
        idx: usize,
        buffer: &[u8],
        current_ts: FB::Timestamp,
        x: usize,
        y: usize,
    ) {
        let rgba: u32 = simd_unhex(simd, unsafe { buffer.as_ptr().add(idx - 9) });

        self.fb.set(x, y, rgba | 0xff00_0000, current_ts);
    }

    #[cfg(feature = "alpha")]
    #[simd]
    #[inline(always)]
    fn handle_rgba<S: Simd>(
        &self,
        simd: S,
        idx: usize,
        buffer: &[u8],
        current_ts: FB::Timestamp,
        x: usize,
        y: usize,
    ) {
        let rgba: u32 = simd_unhex(simd, unsafe { buffer.as_ptr().add(idx - 9) });

        let alpha = (rgba >> 24) & 0xff;

        if alpha == 0 || x >= self.fb.get_width() || y >= self.fb.get_height() {
            return;
        }

        let alpha_comp = 0xff - alpha;
        let current = unsafe { self.fb.get_unchecked(x, y) };
        let red = (rgba >> 16) & 0xff;
        let green = (rgba >> 8) & 0xff;
        let blue = rgba & 0xff;

        let red: u32 = (((current >> 24) & 0xff) * alpha_comp + red * alpha) / 0xff;
        let green: u32 = (((current >> 16) & 0xff) * alpha_comp + green * alpha) / 0xff;
        let blue: u32 = (((current >> 8) & 0xff) * alpha_comp + blue * alpha) / 0xff;

        self.fb.set(
            x,
            y,
            (red << 16) | (green << 8) | blue | 0xff00_0000,
            current_ts,
        );
    }

    #[simd]
    #[inline(always)]
    fn handle_gray<S: Simd>(
        &self,
        simd: S,
        idx: usize,
        buffer: &[u8],
        current_ts: FB::Timestamp,
        x: usize,
        y: usize,
    ) {
        // FIXME: Read that two bytes directly instead of going through the whole SIMD vector setup.
        // Or - as an alternative - still do the SIMD part but only load two bytes.
        let base: u32 = simd_unhex(simd, unsafe { buffer.as_ptr().add(idx - 3) }) & 0xff;

        let rgba: u32 = (base << 16) | (base << 8) | base;

        self.fb.set(x, y, rgba, current_ts);
    }

    #[inline(always)]
    fn handle_get_pixel(&self, response: &mut Vec<u8>, x: usize, y: usize) {
        if let Some(rgb) = self.fb.get(x, y) {
            response.extend_from_slice(
                format!(
                    "PX {} {} {:06x}\n",
                    // We don't want to return the actual (absolute) coordinates, the client should also get the result offseted
                    x - self.connection_x_offset,
                    y - self.connection_y_offset,
                    rgb.to_be() >> 8
                )
                .as_bytes(),
            );
        }
    }
}

impl<FB: FrameBuffer> Parser for RefactoredParser<FB> {
    fn parse(&mut self, buffer: &[u8], response: &mut Vec<u8>) -> usize {
        // Dispatch once per call, so that the whole parsing loop is compiled for (and can use all
        // instructions of) the detected SIMD level
        let level = self.simd_level;
        dispatch!(level, simd => self.parse_simd(simd, buffer, response))
    }

    fn parser_lookahead(&self) -> usize {
        PARSER_LOOKAHEAD
    }
}

impl<FB: FrameBuffer> RefactoredParser<FB> {
    // Only called by `dispatch!`, which already enables the target features of the SIMD level, so
    // this doesn't need `#[simd]`. This mirrors OriginalParser, see there why `#[simd]` is left
    // out. Functions called from here only get the target features if they are `#[inline(always)]`
    // or `#[simd]`.
    #[inline(always)]
    fn parse_simd<S: Simd>(&mut self, simd: S, buffer: &[u8], response: &mut Vec<u8>) -> usize {
        // As this is a potentially(?) expensive operation we only call it one in this parsing loop
        // All the pixels likely where in the same TCP packets (+- 1/2 or so) it doesn't matter after all
        // Encode the timestamp exactly once here, not per pixel: it's constant for the whole parse
        // call, so computing it per write would just waste throughput on the hot path.
        let current_ts = self.fb.current_ts();

        let mut bytes_parsed = 0;

        let mut i = 0; // We can't use a for loop here because Rust don't lets use skip characters by incrementing i
        let loop_end = buffer.len().saturating_sub(PARSER_LOOKAHEAD); // Let's extract the .len() call and the subtraction into it's own variable so we only compute it once

        while i < loop_end {
            let current_command =
                unsafe { (buffer.as_ptr().add(i) as *const u64).read_unaligned() };
            if current_command & 0x00ff_ffff == PX_PATTERN {
                (i, bytes_parsed) = self.handle_pixel(simd, buffer, current_ts, i, response);
            } else if cfg!(feature = "binary-set-pixel")
                && current_command & 0x0000_ffff == PB_PATTERN
            {
                // The rest of the command is still missing, keep it for the next call
                if loop_end - i < PB_COMMAND_LEN {
                    return i;
                }

                (i, bytes_parsed) = self.handle_binary_pixel(buffer, current_ts, i);
            } else if current_command & 0x00ff_ffff_ffff_ffff == OFFSET_PATTERN {
                i += 7;
                self.handle_offset(&mut i, buffer);
                bytes_parsed = i;
            } else if current_command & 0xffff_ffff == SIZE_PATTERN {
                i += 4;
                bytes_parsed = i;
                self.handle_size(response);
            } else if current_command & 0xffff_ffff == HELP_PATTERN {
                i += 4;
                bytes_parsed = i;
                Self::handle_help(response);
            } else {
                i += 1;
            }
        }

        bytes_parsed
    }
}
