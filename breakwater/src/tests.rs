#![allow(clippy::octal_escapes)]

use std::{
    fmt::Write,
    net::{IpAddr, Ipv4Addr},
    sync::Arc,
};

use breakwater_parser::{
    FrameBuffer, HELP_TEXT, OriginalParser, OriginalParserFrameBuffer, ParserImplementation,
    RefactoredParser, SharedMemoryFrameBuffer, SimdParser,
};
use rstest::{fixture, rstest};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::mpsc,
};

use crate::{
    cli_args::DEFAULT_NETWORK_BUFFER_SIZE,
    server::{Server, handle_connection},
    statistics::StatisticsEvent,
    test_helpers::mock_tcp_stream::MockTcpStream,
};

#[fixture]
fn ip() -> IpAddr {
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

#[fixture]
fn fb() -> Arc<SharedMemoryFrameBuffer> {
    // We keep the framebuffer so small, so that we can easily test all pixels in a test run
    Arc::new(
        SharedMemoryFrameBuffer::new(640, 480, None)
            .expect("Failed to create shared memory framebuffer"),
    )
}

#[fixture]
fn statistics_channel() -> (
    mpsc::Sender<StatisticsEvent>,
    mpsc::Receiver<StatisticsEvent>,
) {
    mpsc::channel(10000)
}

#[rstest]
#[timeout(std::time::Duration::from_secs(1))]
#[case("", "")]
#[case("\n", "")]
#[case("not a pixelflut command", "")]
#[case("not a pixelflut command with newline\n", "")]
#[case("SIZE", "SIZE 640 480\n")]
#[case("SIZE\n", "SIZE 640 480\n")]
#[case("SIZE\nSIZE\n", "SIZE 640 480\nSIZE 640 480\n")]
#[case("SIZE", "SIZE 640 480\n")]
#[case("HELP", std::str::from_utf8(HELP_TEXT).unwrap())]
#[case("HELP\n", std::str::from_utf8(HELP_TEXT).unwrap())]
#[case("bla bla bla\nSIZE\nblub\nbla", "SIZE 640 480\n")]
#[tokio::test]
async fn test_correct_responses_to_general_commands(
    #[case] input: &str,
    #[case] expected: &str,
    #[values(
        ParserImplementation::Original,
        ParserImplementation::Refactored,
        ParserImplementation::Simd
    )]
    parser: ParserImplementation,
) {
    assert_returns(parser, input.as_bytes(), expected).await;
}

#[rstest]
// Without alpha
#[case("PX 0 0 ffffff\nPX 0 0\n", "PX 0 0 ffffff\n")]
#[case("PX 0 0 abcdef\nPX 0 0\n", "PX 0 0 abcdef\n")]
#[case("PX 0 42 abcdef\nPX 0 42\n", "PX 0 42 abcdef\n")]
#[case("PX 42 0 abcdef\nPX 42 0\n", "PX 42 0 abcdef\n")]
// With alpha
#[case("PX 0 0 ffffff00\nPX 0 0\n", if cfg!(feature = "alpha") {"PX 0 0 000000\n"} else {"PX 0 0 ffffff\n"})]
#[case("PX 0 0 ffffffff\nPX 0 0\n", "PX 0 0 ffffff\n")]
#[case("PX 0 1 abcdef00\nPX 0 1\n", if cfg!(feature = "alpha") {"PX 0 1 000000\n"} else {"PX 0 1 abcdef\n"})]
#[case("PX 1 0 abcdefff\nPX 1 0\n", "PX 1 0 abcdef\n")]
#[case("PX 0 0 ffffff88\nPX 0 0\n", if cfg!(feature = "alpha") {"PX 0 0 888888\n"} else {"PX 0 0 ffffff\n"})]
#[case("PX 0 0 ffffff11\nPX 0 0\n", if cfg!(feature = "alpha") {"PX 0 0 111111\n"} else {"PX 0 0 ffffff\n"})]
#[case("PX 0 0 abcdef80\nPX 0 0\n", if cfg!(feature = "alpha") {"PX 0 0 556677\n"} else {"PX 0 0 abcdef\n"})]
// 0xab = 171, 0x88 = 136
// (171 * 136) / 255 = 91 = 0x5b
#[case("PX 0 0 abcdef88\nPX 0 0\n", if cfg!(feature = "alpha") {"PX 0 0 5b6d7f\n"} else {"PX 0 0 abcdef\n"})]
// Short commands
#[case("PX 0 0 00\nPX 0 0\n", "PX 0 0 000000\n")]
#[case("PX 0 0 ff\nPX 0 0\n", "PX 0 0 ffffff\n")]
#[case("PX 0 1 12\nPX 0 1\n", "PX 0 1 121212\n")]
#[case("PX 0 1 34\nPX 0 1\n", "PX 0 1 343434\n")]
// Tests invalid bounds
#[case("PX 9999 0 abcdef\nPX 9999 0\n", "")] // Parsable but outside screen size
#[case("PX 0 9999 abcdef\nPX 9999 0\n", "")]
#[case("PX 9999 9999 abcdef\nPX 9999 9999\n", "")]
#[case("PX 99999 0 abcdef\nPX 0 99999\n", "")] // Not even parsable because to many digits
#[case("PX 0 99999 abcdef\nPX 0 99999\n", "")]
#[case("PX 99999 99999 abcdef\nPX 99999 99999\n", "")]
// Test invalid inputs
#[case("PX 0 abcdef\nPX 0 0\n", "PX 0 0 000000\n")]
#[case("PX 0 1 2 abcdef\nPX 0 0\n", "PX 0 0 000000\n")]
#[case("PX -1 0 abcdef\nPX 0 0\n", "PX 0 0 000000\n")]
#[case("bla bla bla\nPX 0 0\n", "PX 0 0 000000\n")]
// Test offset
#[case(
    "OFFSET 10 10\nPX 0 0 ffffff\nPX 0 0\nPX 42 42\n",
    "PX 0 0 ffffff\nPX 42 42 000000\n"
)] // The get pixel result is also offseted
#[case("OFFSET 0 0\nPX 0 42 abcdef\nPX 0 42\n", "PX 0 42 abcdef\n")]
#[tokio::test]
async fn test_setting_pixel(
    #[case] input: &str,
    #[case] expected: &str,
    #[values(
        ParserImplementation::Original,
        ParserImplementation::Refactored,
        ParserImplementation::Simd
    )]
    parser: ParserImplementation,
) {
    assert_returns(parser, input.as_bytes(), expected).await;
}

#[rstest]
#[case("PX 0 0 aaaaaa\n")]
#[case("PX 0 0 aa\n")]
#[tokio::test]
async fn test_safe<FB: OriginalParserFrameBuffer>(
    #[case] input: &str,
    #[values(
        ParserImplementation::Original,
        ParserImplementation::Refactored,
        ParserImplementation::Simd
    )]
    parser: ParserImplementation,
    fb: Arc<FB>,
    statistics_channel: (
        mpsc::Sender<StatisticsEvent>,
        mpsc::Receiver<StatisticsEvent>,
    ),
) {
    let mut stream = MockTcpStream::from_string(input);
    run_connection(parser, &mut stream, fb.clone(), statistics_channel.0).await;

    // Test if it panics
    assert_eq!(fb.get(0, 0).unwrap() & 0x00ff_ffff, 0xaa_aaaa);
}

#[rstest]
#[case(5, 5, 0, 0)]
#[case(6, 6, 0, 0)]
#[case(7, 7, 0, 0)]
#[case(8, 8, 0, 0)]
#[case(9, 9, 0, 0)]
#[case(10, 10, 0, 0)]
#[case(10, 10, 100, 200)]
#[case(10, 10, 510, 520)]
#[case(100, 100, 0, 0)]
#[case(100, 100, 300, 400)]
#[case(479, 361, 721, 391)]
#[case(500, 500, 0, 0)]
#[case(500, 500, 300, 400)]
// Yes, this exceeds the framebuffer size
#[case(10, 10, fb().get_width() - 5, fb().get_height() - 5)]
#[tokio::test]
async fn test_drawing_rect<FB: OriginalParserFrameBuffer>(
    #[case] width: usize,
    #[case] height: usize,
    #[case] offset_x: usize,
    #[case] offset_y: usize,
    #[values(
        ParserImplementation::Original,
        ParserImplementation::Refactored,
        ParserImplementation::Simd
    )]
    parser: ParserImplementation,
    fb: Arc<FB>,
    statistics_channel: (
        mpsc::Sender<StatisticsEvent>,
        mpsc::Receiver<StatisticsEvent>,
    ),
) {
    let mut color: u32 = 0;
    let mut fill_commands = String::new();
    let mut read_commands = String::new();
    let mut combined_commands = String::new();
    let mut combined_commands_expected = String::new();
    let mut read_other_pixels_commands = String::new();
    let mut read_other_pixels_commands_expected = String::new();

    for x in 0..fb.get_width() {
        for y in 0..fb.get_height() {
            // Inside the rect
            if x >= offset_x && x <= offset_x + width && y >= offset_y && y <= offset_y + height {
                let _ = writeln!(fill_commands, "PX {x} {y} {color:06x}");
                let _ = writeln!(read_commands, "PX {x} {y}");

                color += 1; // Use another color for the next test case
                let _ = writeln!(combined_commands, "PX {x} {y} {color:06x}\nPX {x} {y}");
                let _ = writeln!(combined_commands_expected, "PX {x} {y} {color:06x}");

                color += 1;
            } else {
                // Non touched pixels must remain black
                let _ = writeln!(read_other_pixels_commands, "PX {x} {y}");
                let _ = writeln!(read_other_pixels_commands_expected, "PX {x} {y} 000000");
            }
        }
    }

    // Color the pixels
    let mut stream = MockTcpStream::from_string(&fill_commands);
    run_connection(
        parser,
        &mut stream,
        Arc::clone(&fb),
        statistics_channel.0.clone(),
    )
    .await;
    assert_eq!("", stream.get_output());

    // Read the pixels again
    let mut stream = MockTcpStream::from_string(&read_commands);
    run_connection(
        parser,
        &mut stream,
        Arc::clone(&fb),
        statistics_channel.0.clone(),
    )
    .await;
    assert_eq!(fill_commands, stream.get_output());

    // We can also do coloring and reading in a single connection
    let mut stream = MockTcpStream::from_string(&combined_commands);
    run_connection(
        parser,
        &mut stream,
        Arc::clone(&fb),
        statistics_channel.0.clone(),
    )
    .await;
    assert_eq!(combined_commands_expected, stream.get_output());

    // Check that nothing else was colored
    let mut stream = MockTcpStream::from_string(&read_other_pixels_commands);
    run_connection(
        parser,
        &mut stream,
        Arc::clone(&fb),
        statistics_channel.0.clone(),
    )
    .await;
    assert_eq!(read_other_pixels_commands_expected, stream.get_output());
}

#[cfg(feature = "binary-set-pixel")]
#[rstest]
// No newline in between needed
#[case("PB\0\0\0\0\0\0\0\0PX 0 0\n", "PX 0 0 000000\n")]
#[case("PB\0\0\0\01234PX 0 0\n", "PX 0 0 313233\n")]
#[case("PB\0\0\0\0\0\0\0\0PB\0\0\0\01234PX 0 0\n", "PX 0 0 313233\n")]
#[case(
    "PB\0\0\0\0\0\0\0\0PX 0 0\nPB\0\0\0\01234PX 0 0\n",
    "PX 0 0 000000\nPX 0 0 313233\n"
)]
#[case("PB \0*\0____PX 32 42\n", "PX 32 42 5f5f5f\n")]
// Also test that there can be newlines in between
#[case(
    "PB\0\0\0\0\0\0\0\0\nPX 0 0\nPB\0\0\0\01234\n\n\nPX 0 0\n",
    "PX 0 0 000000\nPX 0 0 313233\n"
)]
#[tokio::test]
async fn test_binary_set_pixel<FB: OriginalParserFrameBuffer>(
    #[case] input: &str,
    #[case] expected: &str,
    #[values(ParserImplementation::Original, ParserImplementation::Refactored)]
    parser: ParserImplementation,
    fb: Arc<FB>,
    statistics_channel: (
        mpsc::Sender<StatisticsEvent>,
        mpsc::Receiver<StatisticsEvent>,
    ),
) {
    let mut stream = MockTcpStream::from_string(input);
    run_connection(parser, &mut stream, fb, statistics_channel.0).await;

    assert_eq!(expected, stream.get_output());
}

#[cfg(feature = "binary-sync-pixels")]
#[tokio::test]
async fn test_binary_sync_pixels() {
    // Test byte conversion works
    assert_returns(
        ParserImplementation::Original,
        "PX 0 0 42\nPX 0 0\n".as_bytes(),
        "PX 0 0 424242\n",
    )
    .await;

    // Don't set any pixels
    let mut input = Vec::new();
    input.extend("PXMULTI".as_bytes());
    input.extend([
        0, 0, /* startX */
        0, 0, /* startY */
        0, 0, 0, 0, /* length */
    ]);
    input.extend("PX 0 0\n".as_bytes());
    assert_returns(ParserImplementation::Original, &input, "PX 0 0 000000\n").await;

    // Set first 10 pixels
    let mut input = Vec::new();
    input.extend("PXMULTI".as_bytes());
    input.extend(0_u16.to_le_bytes()); // x
    input.extend(0_u16.to_le_bytes()); // y
    input.extend(10_u32.to_le_bytes()); // length
    for pixel in 0..10_u32 {
        // Some alpha stuff going on (which I don't fully understand)
        input.extend((pixel << 8).to_be_bytes());
    }
    input.extend(
        "PX 0 0\nPX 1 0\nPX 2 0\nPX 3 0\nPX 4 0\nPX 5 0\nPX 6 0\nPX 7 0\nPX 8 0\nPX 9 0\n"
            .as_bytes(),
    );
    assert_returns(ParserImplementation::Original, &input, "PX 0 0 000000\nPX 1 0 000001\nPX 2 0 000002\nPX 3 0 000003\nPX 4 0 000004\nPX 5 0 000005\nPX 6 0 000006\nPX 7 0 000007\nPX 8 0 000008\nPX 9 0 000009\n").await;
}

#[cfg(feature = "binary-sync-pixels")]
#[rstest]
#[tokio::test]
/// Try painting the very last pixel of the screen. There is only space for a single pixel left.
async fn test_binary_sync_pixels_last_pixel<FB: OriginalParserFrameBuffer>(fb: Arc<FB>) {
    let mut input = Vec::new();
    let x = fb.get_width() as u16 - 1;
    let y = fb.get_height() as u16 - 1;
    input.extend("PXMULTI".as_bytes());
    input.extend(x.to_le_bytes()); // x
    input.extend(y.to_le_bytes()); // y
    input.extend(1_u32.to_le_bytes()); // length
    input.extend(0x1234_5678_u32.to_be_bytes());

    input.extend(format!("PX 0 0\nPX {} {y}\nPX {x} {y}\n", x - 1).as_bytes());
    assert_returns(
        ParserImplementation::Original,
        &input,
        &format!(
            "PX 0 0 000000\nPX {} {y} 000000\nPX {x} {y} 123456\n",
            x - 1
        ),
    )
    .await;
}

#[cfg(feature = "binary-sync-pixels")]
#[rstest]
#[tokio::test]
/// Try painting some pixels in the middle of the screen
async fn test_binary_sync_pixels_in_the_middle<FB: OriginalParserFrameBuffer>(fb: Arc<FB>) {
    let mut input = Vec::new();
    let mut expected = String::new();

    let x = 42_u16;
    let y = 13_u16;
    let num_pixels = fb.get_width() as u32 + 10;
    input.extend("PXMULTI".as_bytes());
    input.extend(x.to_le_bytes()); // x
    input.extend(y.to_le_bytes()); // y
    input.extend(num_pixels.to_le_bytes()); // length

    for rgba in 0..num_pixels {
        input.extend((rgba << 8).to_be_bytes());
    }

    let mut rgba = 0_u32;
    for x in 42..fb.get_width() {
        input.extend(format!("PX {x} 13\n").as_bytes());
        let _ = writeln!(expected, "PX {x} 13 {rgba:06x}");
        rgba += 1;
    }

    for x in 0..52 {
        input.extend(format!("PX {x} 14\n").as_bytes());
        let _ = writeln!(expected, "PX {x} 14 {rgba:06x}");
        rgba += 1;
    }

    input.extend("PX 52 14\n".as_bytes());
    expected += "PX 52 14 000000\n";

    assert_returns(ParserImplementation::Original, &input, &expected).await;
}

#[cfg(feature = "binary-sync-pixels")]
#[rstest]
#[tokio::test]
/// Try painting too much pixels, so it overflows the framebuffer.
async fn test_binary_sync_pixels_exceeding_screen<FB: OriginalParserFrameBuffer>(fb: Arc<FB>) {
    let mut input = Vec::new();
    let x = fb.get_width() as u16 - 1;
    let y = fb.get_height() as u16 - 1;
    input.extend("PXMULTI".as_bytes());
    input.extend(x.to_le_bytes()); // x
    input.extend(y.to_le_bytes()); // y
    input.extend(2_u32.to_le_bytes()); // length
    input.extend(0x1234_5678_u32.to_be_bytes());
    input.extend(0x8765_4321_u32.to_be_bytes());

    input.extend(format!("PX {x} {y}\n").as_bytes());
    // As we exceeded the screen nothing should have been set
    assert_returns(
        ParserImplementation::Original,
        &input,
        &format!("PX {x} {y} 000000\n"),
    )
    .await;
}

#[cfg(feature = "binary-sync-pixels")]
#[rstest]
#[tokio::test]
/// Try painting more pixels that fit in the buffer. This checks if the parse correctly keeps track of the command
/// across multiple parse calls as the pixel screen send is bigger than the buffer.
async fn test_binary_sync_pixels_larger_than_buffer<FB: OriginalParserFrameBuffer>(fb: Arc<FB>) {
    // let fb = Arc::new(FrameBuffer::new(50, 30)); // For testing

    let num_pixels = (fb.get_width() * fb.get_height()) as u32;
    let pixel_bytes =  num_pixels * 4 /* bytes per pixel */;
    assert!(
        pixel_bytes > DEFAULT_NETWORK_BUFFER_SIZE as u32 * 3,
        "The number of bytes we send must be bigger than the network buffer size so that we test the wrapping. \
        We actually pick a bit more, just to be safe and do a few cycles. Additionally, in tests the number of bytes \
        read into the socket is actually around 2074 (and differs each run), so we should be really good here"
    );

    let mut input = Vec::new();
    let mut expected = String::new();
    input.extend("PXMULTI".as_bytes());
    input.extend(0_u16.to_le_bytes()); // x
    input.extend(0_u16.to_le_bytes()); // y
    input.extend(num_pixels.to_le_bytes()); // length

    for rgba in 0..num_pixels {
        input.extend((rgba << 8).to_be_bytes());
        // input.extend((0xdeadbeef_u32).to_be_bytes()); // For testing
    }

    let mut rgba = 0_u32;
    // Watch out, we first iterate over y, than x
    for y in 0..fb.get_height() {
        for x in 0..fb.get_width() {
            // rgba = 0xdeadbe_u32; // For testing
            input.extend(format!("PX {x} {y}\n").as_bytes());
            let _ = writeln!(expected, "PX {x} {y} {rgba:06x}");
            rgba += 1;
        }
    }

    let mut stream = MockTcpStream::from_bytes(input);
    run_connection(
        ParserImplementation::Original,
        &mut stream,
        fb,
        statistics_channel().0,
    )
    .await;

    assert_eq!(expected, stream.get_output());
}

#[cfg(feature = "alpha")]
#[rstest]
#[case::blue_over_red("PX 0 0 ff0000\nPX 0 0 0000ff80\n", "7f0080")]
#[case::different_channels("PX 0 0 123456\nPX 0 0 abcdef80\n", "5e80a2")]
#[case::twice("PX 0 0 ffffff\nPX 0 0 00000080\nPX 0 0 00000080\n", "3f3f3f")]
#[case::transparent("PX 0 0 123456\nPX 0 0 abcdef00\n", "123456")]
#[tokio::test]
async fn test_alpha_blending(
    #[case] input: &str,
    #[case] expected_color: &str,
    #[values(
        ParserImplementation::Original,
        ParserImplementation::Refactored,
        ParserImplementation::Simd
    )]
    parser: ParserImplementation,
) {
    let input = format!("{input}PX 0 0\n");
    let expected = format!("PX 0 0 {expected_color}\n");
    assert_returns(parser, input.as_bytes(), &expected).await;
}

/// An invalid command must not prevent the command in the next line from being executed
#[rstest]
#[case::pixel_without_y("PX 12\n")]
#[case::pixel_without_coordinates("PX \n")]
#[case::offset_without_y("OFFSET 12\n")]
#[case::offset_without_coordinates("OFFSET \n")]
#[tokio::test]
async fn test_command_after_invalid_command(
    #[case] invalid: &str,
    #[values(
        ParserImplementation::Original,
        ParserImplementation::Refactored,
        ParserImplementation::Simd
    )]
    parser: ParserImplementation,
) {
    let input = format!("{invalid}PX 0 0 ffffff\nPX 0 0\n");
    assert_returns(parser, input.as_bytes(), "PX 0 0 ffffff\n").await;
}

#[rstest]
#[case("PX 0 0 ffffff\nPX 0 0\n", "PX 0 0 ffffff\n")]
#[case("SIZE\nPX 0 0 ffffff\nPX 0 0\n", "SIZE 640 480\nPX 0 0 ffffff\n")]
#[case("PX 0 0 ffffff\nSIZE\nPX 0 0\n", "SIZE 640 480\nPX 0 0 ffffff\n")]
// Invalid commands before the split one, longer than what the server keeps for the next read
#[case(
    "PX -10 10 ffffff\nPX 10 -5 ffffff\nPX 7 7 ffffff\nPX 7 7\n",
    "PX 7 7 ffffff\n"
)]
#[case("PX -1 0 abcdef\nPX 10 200 ffffff\nPX 10 200\n", "PX 10 200 ffffff\n")]
#[case(
    "this is not a pixelflut command\nPX 0 0 ffffff\nPX 0 0\n",
    "PX 0 0 ffffff\n"
)]
#[tokio::test]
async fn test_split_commands(
    #[case] input: &str,
    #[case] expected: &str,
    #[values(
        ParserImplementation::Original,
        ParserImplementation::Refactored,
        ParserImplementation::Simd
    )]
    parser: ParserImplementation,
) {
    assert_returns_if_split(parser, input.as_bytes(), 0, expected).await;
}

#[cfg(feature = "binary-set-pixel")]
#[rstest]
#[tokio::test]
async fn test_split_binary_set_pixel(
    #[values(ParserImplementation::Original, ParserImplementation::Refactored)]
    parser: ParserImplementation,
) {
    // 300 is 0x012c and 44 is 0x2c. If the parser took the missing bytes of the split `PB` command
    // as zeros, it would draw to one of the white pixels.
    let mut input = b"PX 0 0 ffffff\nPX 44 0 ffffff\nPX 300 0 ffffff\nPX 300 44 ffffff\n".to_vec();
    input.extend(b"PB");
    input.extend(300_u16.to_le_bytes()); // x
    input.extend(300_u16.to_le_bytes()); // y
    input.extend([0x11, 0x22, 0x33, 0xff]);
    input.extend(b"PX 0 0\nPX 44 0\nPX 300 0\nPX 300 44\nPX 300 300\n");

    assert_returns_if_split(
        parser,
        &input,
        0,
        "PX 0 0 ffffff\nPX 44 0 ffffff\nPX 300 0 ffffff\nPX 300 44 ffffff\nPX 300 300 112233\n",
    )
    .await;
}

#[cfg(feature = "binary-sync-pixels")]
#[tokio::test]
async fn test_split_after_binary_sync_pixels_header() {
    let mut input = b"PXMULTI".to_vec();
    input.extend(3_u16.to_le_bytes()); // x
    input.extend(4_u16.to_le_bytes()); // y
    input.extend(2_u32.to_le_bytes()); // length
    // Splitting the header itself isn't supported yet
    let header_len = input.len();
    input.extend([0x11, 0x22, 0x33, 0]);
    input.extend([0x44, 0x55, 0x66, 0]);
    input.extend(b"PX 0 0 ffffff\nPX 3 4\nPX 4 4\nPX 0 0\n");

    assert_returns_if_split(
        ParserImplementation::Original,
        &input,
        header_len,
        "PX 3 4 112233\nPX 4 4 445566\nPX 0 0 ffffff\n",
    )
    .await;
}

/// A client that disconnects without reading our response must not occupy one of the
/// `--connections-per-ip` forever, and also not be counted as connected in the statistics.
#[rstest]
#[tokio::test]
async fn test_client_disconnects_before_response(
    ip: IpAddr,
    fb: Arc<SharedMemoryFrameBuffer>,
    statistics_channel: (
        mpsc::Sender<StatisticsEvent>,
        mpsc::Receiver<StatisticsEvent>,
    ),
) {
    let (statistics_tx, mut statistics_rx) = statistics_channel;
    let (connection_dropped_tx, mut connection_dropped_rx) = mpsc::unbounded_channel();

    // The server can still read the request, but writing the response fails
    let (mut client, stream) = tokio::io::duplex(64);
    client
        .write_all(b"PX 0 0\n")
        .await
        .expect("the request fits into the buffer");
    drop(client);

    handle_connection(
        stream,
        ip,
        OriginalParser::new(fb),
        statistics_tx,
        DEFAULT_NETWORK_BUFFER_SIZE,
        Some(connection_dropped_tx),
    )
    .await
    .expect("a disconnected client is not an error");

    assert_eq!(connection_dropped_rx.recv().await, Some(ip));

    let mut last_event = None;
    while let Some(event) = statistics_rx.recv().await {
        last_event = Some(event);
    }
    assert!(
        matches!(last_event, Some(StatisticsEvent::ConnectionClosed { .. })),
        "last event was {last_event:?}"
    );
}

/// The bytes read since the last statistics event must not get lost when the connection closes
#[rstest]
#[tokio::test]
async fn test_all_bytes_are_counted(
    fb: Arc<SharedMemoryFrameBuffer>,
    statistics_channel: (
        mpsc::Sender<StatisticsEvent>,
        mpsc::Receiver<StatisticsEvent>,
    ),
) {
    let (statistics_tx, mut statistics_rx) = statistics_channel;
    let input = "PX 0 0 ffffff\n".repeat(1000);

    run_connection(
        ParserImplementation::Original,
        MockTcpStream::from_string(&input),
        fb,
        statistics_tx,
    )
    .await;

    let mut counted = 0;
    while let Some(event) = statistics_rx.recv().await {
        if let StatisticsEvent::BytesRead { bytes, .. } = event {
            counted += bytes;
        }
    }
    assert_eq!(counted, input.len() as u64);
}

#[rstest]
#[timeout(std::time::Duration::from_secs(5))]
#[tokio::test]
async fn test_dropping_server_closes_client_connections(
    fb: Arc<SharedMemoryFrameBuffer>,
    statistics_channel: (
        mpsc::Sender<StatisticsEvent>,
        mpsc::Receiver<StatisticsEvent>,
    ),
) {
    let (statistics_tx, _statistics_rx) = statistics_channel;
    // Let the OS pick a free port
    let mut server = Server::new(
        &["127.0.0.1:0"],
        fb,
        statistics_tx,
        DEFAULT_NETWORK_BUFFER_SIZE,
        None,
        ParserImplementation::Original,
    )
    .await
    .expect("failed to start server");
    let addr = server.local_addrs().expect("failed to get server address")[0];
    let server_task = tokio::spawn(async move { server.start().await });

    // A response proves that the connection task is running
    let mut client = TcpStream::connect(addr).await.expect("failed to connect");
    client.write_all(b"SIZE\n").await.unwrap();
    let mut response = [0; 13];
    client.read_exact(&mut response).await.unwrap();
    assert_eq!(&response, b"SIZE 640 480\n");

    server_task.abort();
    assert!(server_task.await.unwrap_err().is_cancelled());

    // The connection must be closed, otherwise this read blocks until the test times out
    let mut buf = [0; 1];
    assert!(matches!(client.read(&mut buf).await, Ok(0) | Err(_)));
}

async fn assert_returns(parser: ParserImplementation, input: &[u8], expected: &str) {
    let mut stream = MockTcpStream::from_bytes(input.to_owned());
    run_connection(parser, &mut stream, fb(), statistics_channel().0).await;

    assert_eq!(expected, stream.get_output());
}

/// Sends the `input` in two parts and checks that the response doesn't depend on where it was
/// split. Tries all positions starting at `first_split`.
async fn assert_returns_if_split(
    parser: ParserImplementation,
    input: &[u8],
    first_split: usize,
    expected: &str,
) {
    for split in first_split..input.len() {
        let (first, second) = input.split_at(split);
        let mut response = Vec::new();
        // The server reads the two parts one after the other
        let stream = tokio::io::join(first.chain(second), &mut response);
        run_connection(parser, stream, fb(), statistics_channel().0).await;

        assert_eq!(
            expected,
            String::from_utf8_lossy(&response),
            "input was split after {split} bytes"
        );
    }
}

/// Handles a connection with the given parser, which the server picks per connection
async fn run_connection<FB: OriginalParserFrameBuffer>(
    parser: ParserImplementation,
    stream: impl AsyncReadExt + AsyncWriteExt + Send + Unpin,
    fb: Arc<FB>,
    statistics_tx: mpsc::Sender<StatisticsEvent>,
) {
    match parser {
        ParserImplementation::Original => {
            handle_connection(
                stream,
                ip(),
                OriginalParser::new(fb),
                statistics_tx,
                DEFAULT_NETWORK_BUFFER_SIZE,
                None,
            )
            .await
        }
        ParserImplementation::Refactored => {
            handle_connection(
                stream,
                ip(),
                RefactoredParser::new(fb),
                statistics_tx,
                DEFAULT_NETWORK_BUFFER_SIZE,
                None,
            )
            .await
        }
        ParserImplementation::Simd => {
            handle_connection(
                stream,
                ip(),
                SimdParser::new(fb),
                statistics_tx,
                DEFAULT_NETWORK_BUFFER_SIZE,
                None,
            )
            .await
        }
    }
    .unwrap();
}
