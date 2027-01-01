use std::sync::Arc;

use fearless_simd::{
    Bytes, Level, Select, Simd, SimdBase, SimdFrom, SimdNarrow, dispatch, i8x16, u8x16, u16x8,
};
use fearless_simd_macros::simd;

use crate::{
    ALT_HELP_TEXT, HELP_TEXT, MAX_HELP_CALLS_PER_CONNECTION, Parser, framebuffer::FrameBuffer,
};

/// The framebuffer capabilities [`OriginalParser`] requires.
///
/// With `binary-sync-pixels` the parser memcpys whole pixel runs into the framebuffer via
/// [`MultiPixelSet`](crate::framebuffer::MultiPixelSet), so the framebuffer must expose that.
/// Otherwise plain [`FrameBuffer`] access is enough. Every framebuffer with these capabilities
/// implements it automatically.
#[cfg(feature = "binary-sync-pixels")]
pub trait OriginalParserFrameBuffer: FrameBuffer + crate::framebuffer::MultiPixelSet {}
#[cfg(feature = "binary-sync-pixels")]
impl<FB: FrameBuffer + crate::framebuffer::MultiPixelSet> OriginalParserFrameBuffer for FB {}
#[cfg(not(feature = "binary-sync-pixels"))]
pub trait OriginalParserFrameBuffer: FrameBuffer {}
#[cfg(not(feature = "binary-sync-pixels"))]
impl<FB: FrameBuffer> OriginalParserFrameBuffer for FB {}

pub const PARSER_LOOKAHEAD: usize = "PX 1234 1234 rrggbbaa\n".len(); // Longest possible command

pub(crate) const PX_PATTERN: u64 = string_to_number(b"PX \0\0\0\0\0");
pub(crate) const PB_PATTERN: u64 = string_to_number(b"PB\0\0\0\0\0\0");
pub(crate) const OFFSET_PATTERN: u64 = string_to_number(b"OFFSET \0\0");
pub(crate) const SIZE_PATTERN: u64 = string_to_number(b"SIZE\0\0\0\0");
pub(crate) const HELP_PATTERN: u64 = string_to_number(b"HELP\0\0\0\0");
#[cfg(feature = "binary-sync-pixels")]
pub(crate) const PXMULTI_PATTERN: u64 = string_to_number(b"PXMULTI\0");

/// Length of the `PB` command, it has no newline at the end
pub(crate) const PB_COMMAND_LEN: usize = "PBxxyyrgba".len();

pub struct OriginalParser<FB: FrameBuffer> {
    connection_x_offset: usize,
    connection_y_offset: usize,
    /// How often the client requested the help on this connection. It is tracked per connection.
    help_count: u8,
    fb: Arc<FB>,
    /// The best SIMD instruction set of the CPU we are running on. `Level::new()` detects it at most
    /// once per connection.
    simd_level: Level,
    #[cfg(feature = "binary-sync-pixels")]
    remaining_pixel_sync: Option<RemainingPixelSync>,
}

#[cfg(feature = "binary-sync-pixels")]
#[derive(Debug)]
pub struct RemainingPixelSync {
    /// `None` if the command exceeds the screen. In this case we only skip its pixels.
    current_index: Option<usize>,
    bytes_remaining: usize,
}

impl<FB: FrameBuffer> OriginalParser<FB> {
    pub fn new(fb: Arc<FB>) -> Self {
        Self {
            connection_x_offset: 0,
            connection_y_offset: 0,
            help_count: 0,
            fb,
            simd_level: Level::new(),
            #[cfg(feature = "binary-sync-pixels")]
            remaining_pixel_sync: None,
        }
    }
}

impl<FB: OriginalParserFrameBuffer> Parser for OriginalParser<FB> {
    fn parse(&mut self, buffer: &[u8], response: &mut Vec<u8>) -> usize {
        // Dispatch once per call, so that the whole parsing loop is compiled for (and can use all
        // instructions of) the detected SIMD level.
        let level = self.simd_level;
        dispatch!(level, simd => self.parse_simd(simd, buffer, response))
    }

    fn parser_lookahead(&self) -> usize {
        PARSER_LOOKAHEAD
    }
}

impl<FB: OriginalParserFrameBuffer> OriginalParser<FB> {
    // Only called by `dispatch!`, which already enables the target features of the SIMD level, so
    // this doesn't need `#[simd]`. That would wrap the parsing loop in another `vectorize` call,
    // which changes how LLVM optimizes it (OriginalParser needed 2.3% more cycles in an E2E test of
    // the generic build). Functions called from here only get the target features if they are
    // `#[inline(always)]` or `#[simd]`.
    #[inline(always)]
    #[expect(clippy::too_many_lines)]
    fn parse_simd<S: Simd>(&mut self, simd: S, buffer: &[u8], response: &mut Vec<u8>) -> usize {
        // As this is a potentially(?) expensive operation we only call it one in this parsing loop
        // All the pixels likely where in the same TCP packets (+- 1/2 or so) it doesn't matter after all
        // Encode the timestamp exactly once here, not per pixel: it's constant for the whole parse
        // call, so computing it per write would just waste throughput on the hot path.
        let current_ts = self.fb.current_ts();

        let mut bytes_parsed = 0;

        let mut i = 0; // We can't use a for loop here because Rust don't lets use skip characters by incrementing i
        let loop_end = buffer.len().saturating_sub(PARSER_LOOKAHEAD); // Let's extract the .len() call and the subtraction into it's own variable so we only compute it once

        #[cfg(feature = "binary-sync-pixels")]
        if let Some(remaining) = &self.remaining_pixel_sync {
            let buffer = &buffer[0..loop_end];

            if remaining.bytes_remaining <= buffer.len() {
                // Easy going here
                if let Some(current_index) = remaining.current_index {
                    self.fb.set_multi_from_start_index(current_index, unsafe {
                        core::slice::from_raw_parts(buffer.as_ptr(), remaining.bytes_remaining)
                    });
                }
                i += remaining.bytes_remaining;
                bytes_parsed = i;
                self.remaining_pixel_sync = None;
            } else {
                // The client requested to write more bytes that are currently in the buffer, we need to remember
                // what the client is doing.

                // We need to round down to the 4 bytes of a pixel alignment
                let pixel_bytes = buffer.len() / 4 * 4;

                let current_index = remaining.current_index.map(|current_index| {
                    current_index
                        + self.fb.set_multi_from_start_index(current_index, unsafe {
                            core::slice::from_raw_parts(buffer.as_ptr(), pixel_bytes)
                        })
                });

                self.remaining_pixel_sync = Some(RemainingPixelSync {
                    current_index,
                    bytes_remaining: remaining.bytes_remaining.saturating_sub(pixel_bytes),
                });

                // Nothing to do left, we can early return
                return i + pixel_bytes;
            }
        }

        while i < loop_end {
            let current_command =
                unsafe { (buffer.as_ptr().add(i) as *const u64).read_unaligned() };
            if current_command & 0x00ff_ffff == PX_PATTERN {
                i += 3;

                let (mut x, mut y, present) = parse_pixel_coordinates(buffer.as_ptr(), &mut i);

                if present {
                    x += self.connection_x_offset;
                    y += self.connection_y_offset;

                    // Separator between coordinates and color
                    if unsafe { *buffer.get_unchecked(i) } == b' ' {
                        i += 1;

                        // TODO: Determine what clients use more: RGB, RGBA or gg variant.
                        // If RGBA is used more often move the RGB code below the RGBA code

                        // Must be followed by 6 bytes RGB and newline or ...
                        if unsafe { *buffer.get_unchecked(i + 6) } == b'\n' {
                            i += 7; // We can advance one byte more than normal as we use continue and therefore not get incremented at the end of the loop
                            bytes_parsed = i;

                            let rgba: u32 = simd_unhex(simd, unsafe { buffer.as_ptr().add(i - 7) });

                            self.fb.set(x, y, rgba | 0xff00_0000, current_ts);
                            continue;
                        }

                        // ... or must be followed by 8 bytes RGBA and newline
                        #[cfg(not(feature = "alpha"))]
                        if unsafe { *buffer.get_unchecked(i + 8) } == b'\n' {
                            i += 9; // We can advance one byte more than normal as we use continue and therefore not get incremented at the end of the loop
                            bytes_parsed = i;

                            let rgba: u32 = simd_unhex(simd, unsafe { buffer.as_ptr().add(i - 9) });

                            self.fb.set(x, y, rgba | 0xff00_0000, current_ts);
                            continue;
                        }
                        #[cfg(feature = "alpha")]
                        if unsafe { *buffer.get_unchecked(i + 8) } == b'\n' {
                            i += 9; // We can advance one byte more than normal as we use continue and therefore not get incremented at the end of the loop
                            bytes_parsed = i;

                            let rgba = simd_unhex(simd, unsafe { buffer.as_ptr().add(i - 9) });

                            let alpha = (rgba >> 24) & 0xff;

                            if alpha == 0 || x >= self.fb.get_width() || y >= self.fb.get_height() {
                                continue;
                            }

                            let alpha_comp = 0xff - alpha;
                            let current = unsafe { self.fb.get_unchecked(x, y) };
                            let red = (rgba >> 16) & 0xff;
                            let green = (rgba >> 8) & 0xff;
                            let blue = rgba & 0xff;

                            let red: u32 =
                                (((current >> 16) & 0xff) * alpha_comp + red * alpha) / 0xff;
                            let green: u32 =
                                (((current >> 8) & 0xff) * alpha_comp + green * alpha) / 0xff;
                            let blue: u32 = ((current & 0xff) * alpha_comp + blue * alpha) / 0xff;

                            self.fb.set(
                                x,
                                y,
                                (red << 16) | (green << 8) | blue | 0xff00_0000,
                                current_ts,
                            );
                            continue;
                        }

                        // ... for the efficient/lazy clients
                        if unsafe { *buffer.get_unchecked(i + 2) } == b'\n' {
                            i += 3; // We can advance one byte more than normal as we use continue and therefore not get incremented at the end of the loop
                            bytes_parsed = i;

                            let base =
                                simd_unhex(simd, unsafe { buffer.as_ptr().add(i - 3) }) & 0xff;

                            let rgba: u32 = (base << 16) | (base << 8) | base;

                            self.fb.set(x, y, rgba | 0xff00_0000, current_ts);

                            continue;
                        }
                    }

                    // End of command to read Pixel value
                    if unsafe { *buffer.get_unchecked(i) } == b'\n' {
                        i += 1;
                        bytes_parsed = i;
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
                        continue;
                    }
                }

                // Invalid command. We might already be at the next one, so don't skip a character.
                continue;
            }
            #[cfg(feature = "binary-set-pixel")]
            if current_command & 0x0000_ffff == PB_PATTERN {
                // The rest of the command is still missing, keep it for the next call
                if loop_end - i < PB_COMMAND_LEN {
                    return i;
                }

                let command_bytes =
                    unsafe { (buffer.as_ptr().add(i + 2) as *const u64).read_unaligned() };

                let x = u16::from_le((command_bytes) as u16);
                let y = u16::from_le((command_bytes >> 16) as u16);
                let rgba = u32::from_le((command_bytes >> 32) as u32);

                // TODO: Support alpha channel (behind alpha feature flag)
                self.fb
                    .set(x as usize, y as usize, rgba | 0xff00_0000, current_ts);
                i += PB_COMMAND_LEN;
                bytes_parsed = i;
                continue;
            }
            #[cfg(feature = "binary-sync-pixels")]
            if current_command & 0x00ff_ffff_ffff_ffff == PXMULTI_PATTERN {
                i += "PXMULTI".len();
                let header = unsafe { (buffer.as_ptr().add(i) as *const u64).read_unaligned() };
                i += 8;

                let start_x = u16::from_le((header) as u16);
                let start_y = u16::from_le((header >> 16) as u16);
                let len = u32::from_le((header >> 32) as u32);
                let len_in_bytes = len as usize * 4;
                let bytes_left_in_buffer = loop_end.saturating_sub(i);

                if len_in_bytes <= bytes_left_in_buffer {
                    // Easy going here
                    self.fb
                        .set_multi(start_x as usize, start_y as usize, unsafe {
                            core::slice::from_raw_parts(buffer.as_ptr().add(i), len_in_bytes)
                        });

                    i += len_in_bytes;
                    bytes_parsed = i;
                    continue;
                }

                // We need to round down to the 4 bytes of a pixel alignment
                let pixel_bytes: usize = bytes_left_in_buffer / 4 * 4;

                // The client requested to write more bytes that are currently in the buffer, we need to remember
                // what the client is doing.
                let start_index = start_x as usize + start_y as usize * self.fb.get_width();
                // `set_multi` only knows the pixels we already got, so it can't check this for us
                let exceeds_screen = start_index + len as usize > self.fb.get_size();
                let current_index = (!exceeds_screen).then(|| {
                    start_index
                        + self.fb.set_multi_from_start_index(start_index, unsafe {
                            core::slice::from_raw_parts(buffer.as_ptr().add(i), pixel_bytes)
                        })
                });

                self.remaining_pixel_sync = Some(RemainingPixelSync {
                    current_index,
                    bytes_remaining: len_in_bytes - pixel_bytes,
                });

                // Nothing to do left, we can early return
                return i + pixel_bytes;
            }
            if current_command & 0x00ff_ffff_ffff_ffff == OFFSET_PATTERN {
                i += 7;

                let (x, y, present) = parse_pixel_coordinates(buffer.as_ptr(), &mut i);

                // End of command to set offset
                if present && unsafe { *buffer.get_unchecked(i) } == b'\n' {
                    i += 1;
                    bytes_parsed = i;
                    self.connection_x_offset = x;
                    self.connection_y_offset = y;
                }

                // If the command was invalid, we might already be at the next one, so don't skip a character.
                continue;
            }
            if current_command & 0xffff_ffff == SIZE_PATTERN {
                i += 4;
                bytes_parsed = i;

                response.extend_from_slice(
                    format!("SIZE {} {}\n", self.fb.get_width(), self.fb.get_height()).as_bytes(),
                );
                continue;
            }
            if current_command & 0xffff_ffff == HELP_PATTERN {
                i += 4;
                bytes_parsed = i;

                match self.help_count {
                    0..MAX_HELP_CALLS_PER_CONNECTION => {
                        response.extend_from_slice(HELP_TEXT);
                        self.help_count += 1;
                    }
                    MAX_HELP_CALLS_PER_CONNECTION => {
                        response.extend_from_slice(ALT_HELP_TEXT);
                        self.help_count += 1;
                    }
                    _ => {
                        // The client has requested the help to often, let's just ignore it
                    }
                }
                continue;
            }

            i += 1;
        }

        bytes_parsed
    }
}

const fn string_to_number(input: &[u8]) -> u64 {
    ((input[7] as u64) << 56)
        | ((input[6] as u64) << 48)
        | ((input[5] as u64) << 40)
        | ((input[4] as u64) << 32)
        | ((input[3] as u64) << 24)
        | ((input[2] as u64) << 16)
        | ((input[1] as u64) << 8)
        | (input[0] as u64)
}

/// Parses 8 hex characters into a u32, the first two characters end up in the least significant
/// byte. Invalid characters result in some garbage color, but never in undefined behavior.
///
/// All characters are processed at once in the lower 8 u8 lanes of a vector, which only needs SSE2
/// on x86. This is a lot faster than working on 8 u32 lanes (which needs variable shifts and a
/// horizontal reduction) and also faster than doing the same in a general purpose register, as the
/// parsing loop already keeps the integer ALUs busy.
#[simd]
#[inline(always)]
pub(crate) fn simd_unhex<S: Simd>(simd: S, value: *const u8) -> u32 {
    let mut chars = [0; 16];
    chars[..8].copy_from_slice(&unsafe { (value as *const [u8; 8]).read_unaligned() });
    let chars = u8x16::simd_from(simd, chars);

    // The lower nibble of `0-9` (0x30-0x39) already is their value, `A-F` (0x41-0x46) and `a-f`
    // (0x61-0x66) additionally need 9 added. With AVX-512 the addition is masked by the comparison.
    let letters = i8x16::from_bytes(chars).simd_gt(0x40);
    let nibbles = (chars & 0xf) + letters.select(u8x16::splat(simd, 9), u8x16::splat(simd, 0));

    // Every u16 lane holds the two characters forming one byte of the result, the first one being
    // the high nibble. Multiplying by 0x1001 adds the lane shifted by 12 bits, which puts the high
    // nibble right above the low one in the upper byte (and shifts the rest out of the lane).
    // Only the lower half of the narrowed vector is used, so `pairs` is just a dummy upper half.
    let pairs = u16x8::from_bytes(nibbles);
    let bytes = ((pairs * 0x1001) >> 8).narrow(pairs);
    u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
}

#[inline(always)]
fn parse_coordinate(buffer: *const u8, current_index: &mut usize) -> (usize, bool) {
    let digits = unsafe { (buffer.add(*current_index) as *const usize).read_unaligned() };

    let mut result = 0;
    let mut visited = false;
    // The compiler will unroll this loop, but this way, it is more maintainable
    for pos in 0..4 {
        let digit = (digits >> (pos * 8)) & 0xff;
        if digit >= b'0' as usize && digit <= b'9' as usize {
            result = 10 * result + digit - b'0' as usize;
            *current_index += 1;
            visited = true;
        } else {
            break;
        }
    }

    (result, visited)
}

#[inline(always)]
pub(crate) fn parse_pixel_coordinates(
    buffer: *const u8,
    current_index: &mut usize,
) -> (usize, usize, bool) {
    let (x, x_visited) = parse_coordinate(buffer, current_index);
    *current_index += 1;
    let (y, y_visited) = parse_coordinate(buffer, current_index);
    (x, y, x_visited && y_visited)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SimpleFrameBuffer;

    #[test]
    fn help_is_rate_limited_across_parse_calls() {
        let mut parser = OriginalParser::new(Arc::new(SimpleFrameBuffer::new(640, 480)));

        // Every parse call simulates a separate read from the socket, which (as the server does
        // it) is followed by PARSER_LOOKAHEAD zeroed bytes
        let mut buffer = b"HELP\n".to_vec();
        buffer.resize(buffer.len() + PARSER_LOOKAHEAD, 0);

        let expected: [&[u8]; 6] = [HELP_TEXT, HELP_TEXT, HELP_TEXT, ALT_HELP_TEXT, b"", b""];
        for (call, expected) in expected.into_iter().enumerate() {
            let mut response = Vec::new();
            parser.parse(&buffer, &mut response);
            assert_eq!(
                response, expected,
                "Unexpected response to HELP on parse call {call}"
            );
        }
    }

    /// Parses every pair of hex digits on its own, the first pair ends up in the least significant
    /// byte
    fn unhex_reference(chars: [u8; 8]) -> u32 {
        let bytes: [u8; 4] = std::array::from_fn(|pair| {
            let pair = std::str::from_utf8(&chars[pair * 2..pair * 2 + 2]).expect("Not utf-8");
            u8::from_str_radix(pair, 16).expect("Not a hex number")
        });
        u32::from_le_bytes(bytes)
    }

    /// Runs the test for every SIMD level the CPU supports. The scalar fallback only exists on
    /// targets without a SIMD baseline (or with the `force_support_fallback` feature of
    /// `fearless_simd`), so it can't be tested here.
    fn for_all_simd_levels(test: impl Fn(&dyn Fn(*const u8) -> u32)) {
        let level = Level::new();
        #[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
        {
            if let Some(simd) = level.as_sse2() {
                test(&|value| simd_unhex(simd, value));
            }
            if let Some(simd) = level.as_sse4_2() {
                test(&|value| simd_unhex(simd, value));
            }
            if let Some(simd) = level.as_avx2() {
                test(&|value| simd_unhex(simd, value));
            }
            if let Some(simd) = level.as_avx512() {
                test(&|value| simd_unhex(simd, value));
            }
        }
        #[cfg(target_arch = "aarch64")]
        if let Some(simd) = level.as_neon() {
            test(&|value| simd_unhex(simd, value));
        }
    }

    /// Only valid hex digits need to be parsed correctly, invalid ones can result in any color
    #[test]
    fn simd_unhex_matches_reference() {
        for_all_simd_levels(simd_unhex_matches_reference_with);
    }

    fn simd_unhex_matches_reference_with(unhex: &dyn Fn(*const u8) -> u32) {
        const HEX_DIGITS: &[u8] = b"0123456789abcdefABCDEF";

        // xorshift64, we don't want a dependency just to get some random bytes
        let mut state = 0x1234_5678_9abc_def0_u64;
        for _ in 0..1_000_000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;

            let chars = state
                .to_le_bytes()
                .map(|byte| HEX_DIGITS[byte as usize % HEX_DIGITS.len()]);

            assert_eq!(
                unhex(chars.as_ptr()),
                unhex_reference(chars),
                "Different result for {chars:?}"
            );
        }
    }

    #[test]
    fn simd_unhex_parses_hex() {
        for_all_simd_levels(simd_unhex_parses_hex_with);
    }

    fn simd_unhex_parses_hex_with(unhex: &dyn Fn(*const u8) -> u32) {
        assert_eq!(unhex(b"12345678".as_ptr()), 0x7856_3412);
        assert_eq!(unhex(b"abcdefAB".as_ptr()), 0xabef_cdab);
        assert_eq!(unhex(b"ABCDEFab".as_ptr()), 0xabef_cdab);
        assert_eq!(unhex(b"00ff00ff".as_ptr()), 0xff00_ff00);
        // RGB followed by the newline and the next command
        assert_eq!(unhex(b"c0ffee\nP".as_ptr()) & 0x00ff_ffff, 0x00ee_ffc0);
    }
}
