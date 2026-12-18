//! A long-term merged canvas, or a band of one.
//!
//! The collector keeps one for the whole canvas, and a worker that owns a band keeps one for its
//! band. Every pixel keeps its full write timestamp (the high bits of [`TimeTrackingPixel`]), set by
//! the worker relative to the shared epoch. Merging is therefore last-write-wins per pixel, and
//! merge order doesn't matter, so bands can be folded in whenever they arrive without any frame
//! numbering or windowing. The one exception is two writes with the same timestamp: the band merged
//! first wins, so it depends on the (`HashMap`) order the bands are taken in. That's fine, as such
//! writes are closer together than the workers' clocks are in sync anyway. A never-written pixel
//! has timestamp `0` (the oldest possible), so a blank or restarted worker's band can never clobber
//! live content, and the canvas keeps its contents across traffic gaps.

use std::{ops::Range, sync::Arc};

use breakwater_parser::{FrameBuffer, MultiPixelSet, TimeTrackingPixel, pixels_as_bytes};

/// A flat run of canvas pixels — no width/height; merging is purely per-index.
pub struct Canvas {
    /// The canvas pixel index `pixels[0]` stands for.
    first_pixel: usize,
    pixels: Vec<TimeTrackingPixel>,
    /// Reused scratch for [`Self::draw_to_framebuffer`]'s RGB byte layout, so the per-tick draw
    /// doesn't allocate a fresh multi-megabyte buffer at the frame rate.
    rgb_scratch: Vec<u8>,
}

impl Canvas {
    /// A never-written canvas holding the canvas pixels `pixels`.
    pub fn new(pixels: Range<usize>) -> Self {
        Self {
            first_pixel: pixels.start,
            pixels: vec![TimeTrackingPixel::default(); pixels.len()],
            rgb_scratch: Vec::new(),
        }
    }

    /// The canvas pixel indices this canvas holds.
    pub fn pixel_range(&self) -> Range<usize> {
        self.first_pixel..self.first_pixel + self.pixels.len()
    }

    /// Folds `band`, whose first pixel is canvas pixel `first_pixel`, in, keeping for each pixel
    /// whichever write has the larger timestamp. On a tie the canvas keeps its pixel. The part of the
    /// band outside this canvas is skipped.
    pub fn merge(&mut self, first_pixel: usize, band: &[TimeTrackingPixel]) {
        let own = self.pixel_range();
        let start = first_pixel.max(own.start);
        let end = (first_pixel + band.len()).min(own.end);
        if start >= end {
            return;
        }

        let canvas_pixels = &mut self.pixels[start - own.start..end - own.start];
        let band = &band[start - first_pixel..end - first_pixel];
        for (canvas_pixel, &band_pixel) in canvas_pixels.iter_mut().zip(band) {
            if band_pixel.timestamp() > canvas_pixel.timestamp() {
                *canvas_pixel = band_pixel;
            }
        }
    }

    /// The pixels as their raw bytes (8 per pixel), e.g. to send them as a band.
    pub fn as_bytes(&self) -> &[u8] {
        pixels_as_bytes(&self.pixels)
    }

    /// Draws the pixels' colors into `fb`, at this canvas's position.
    pub fn draw_to_framebuffer<FB: FrameBuffer + MultiPixelSet>(&mut self, fb: &Arc<FB>) {
        self.rgb_scratch.clear();
        self.rgb_scratch.extend(
            self.pixels
                .iter()
                .flat_map(|pixel| pixel.rgb().to_le_bytes()),
        );
        fb.set_multi_from_start_index(self.first_pixel, &self.rgb_scratch);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Builds a frame from `(rgb, timestamp)` pairs.
    fn frame(pixels: &[(u32, u64)]) -> Vec<TimeTrackingPixel> {
        pixels
            .iter()
            .map(|&(rgb, timestamp)| TimeTrackingPixel::new(rgb, timestamp))
            .collect()
    }

    /// The `(rgb, timestamp)` pairs of the canvas, to compare against.
    fn contents(canvas: &Canvas) -> Vec<(u32, u64)> {
        canvas
            .pixels
            .iter()
            .map(|pixel| (pixel.rgb(), pixel.timestamp()))
            .collect()
    }

    #[test]
    fn merges_latest_timestamp_per_pixel() {
        let mut canvas = Canvas::new(0..2);

        // Pixel 0: A timestamp 1320, B timestamp 5032 -> B wins.
        // Pixel 1: A timestamp 4200, B timestamp 0 (never written) -> A stays.
        canvas.merge(0, &frame(&[(0xaa_0000, 1_320), (0xaa_0001, 4_200)]));
        canvas.merge(0, &frame(&[(0x00_00bb, 5_032), (0x00_00bc, 0)]));

        assert_eq!(contents(&canvas), [(0x00_00bb, 5_032), (0xaa_0001, 4_200)]);
    }

    #[test]
    fn blank_frame_never_overwrites_live_content() {
        let mut canvas = Canvas::new(0..1);
        canvas.merge(0, &frame(&[(0x12_3456, 50)]));

        // A never-written pixel has timestamp 0 (oldest possible), so it can't clobber live content
        // (the restarted-worker / blank-canvas case).
        canvas.merge(0, &frame(&[(0, 0)]));

        assert_eq!(contents(&canvas), [(0x12_3456, 50)]);
    }

    #[test]
    fn older_write_does_not_replace_newer() {
        let mut canvas = Canvas::new(0..1);
        // Merge the newer write first, then an older one — order must not matter.
        canvas.merge(0, &frame(&[(0x00_00bb, 5_032)]));
        canvas.merge(0, &frame(&[(0xaa_0000, 1_320)]));

        assert_eq!(contents(&canvas), [(0x00_00bb, 5_032)]);
    }

    #[test]
    fn band_merges_at_its_offset_only() {
        let mut canvas = Canvas::new(0..3);
        canvas.merge(
            0,
            &frame(&[(0x11_1111, 10), (0x22_2222, 10), (0x33_3333, 10)]),
        );

        canvas.merge(1, &frame(&[(0xbb_bbbb, 20)]));

        assert_eq!(
            contents(&canvas),
            [(0x11_1111, 10), (0xbb_bbbb, 20), (0x33_3333, 10)]
        );
    }

    /// A band canvas only takes the part of a band that overlaps it, e.g. from a sender that still
    /// uses an older band map.
    #[test]
    fn band_canvas_clips_foreign_pixels() {
        // Holds canvas pixels 2..4.
        let mut canvas = Canvas::new(2..4);
        assert_eq!(canvas.pixel_range(), 2..4);

        // Pixels 1..3 overlap at pixel 2 only.
        canvas.merge(1, &frame(&[(0xaa_aaaa, 10), (0xbb_bbbb, 10)]));
        assert_eq!(contents(&canvas), [(0xbb_bbbb, 10), (0, 0)]);

        // Pixels 3..6 overlap at pixel 3 only.
        canvas.merge(
            3,
            &frame(&[(0xcc_cccc, 10), (0xdd_dddd, 10), (0xee_eeee, 10)]),
        );
        assert_eq!(contents(&canvas), [(0xbb_bbbb, 10), (0xcc_cccc, 10)]);

        // No overlap at all.
        canvas.merge(0, &frame(&[(0xff_ffff, 20), (0xff_ffff, 20)]));
        canvas.merge(4, &frame(&[(0xff_ffff, 20)]));
        assert_eq!(contents(&canvas), [(0xbb_bbbb, 10), (0xcc_cccc, 10)]);
    }
}
