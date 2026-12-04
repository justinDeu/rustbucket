//! Turning an image into what a provider takes, in a process of its own.
//!
//! Decoding, resizing and encoding run library code that an attacker can
//! feed: a repository file, an MCP server's result, a page's picture. A
//! solid-colour image of a hundred kilobytes decodes to hundreds of megabytes
//! and takes seconds to resize. Each shape was found by a review and capped,
//! and the next one is found after that. A cap per shape does not end it, so
//! the daemon does not run the library. It starts a short-lived process that
//! does, under limits the kernel enforces, and reads at most what the
//! provider could take from it.
//!
//! The process is the host's own binary started with a subcommand the host
//! names. This crate does not know where the binary is: the host builds an
//! [`ImageHelper`] and the engine hands every ingest a [`ImageConverter`]
//! that starts it, as it hands `web_fetch` an `HtmlHelper`. Without one an
//! image is refused: there is no safe way to read it. [`convert`] is the
//! library call. The helper's side ([`run_converter`]) and
//! [`InlineConverter`], which runs it in the calling process, are the only
//! callers. The daemon never uses the inline one: it is for tests, and for a
//! host whose inputs are its own.

use async_trait::async_trait;
use image::imageops::FilterType;
use image::{DynamicImage, GenericImageView, ImageDecoder, ImageFormat};
use rb_schema::model::ImageLimits;
use rb_tools::exec::{Exec, ExecOutcome, ExecPurpose, ProcessSpec, StdinSpec};
use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::io::{Cursor, Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Longest side an image may have to be decoded at all. A bigger one is a
/// decompression bomb or a map, and either way not a thing to show a model.
const MAX_DECODE_EDGE: u32 = 16_384;
/// Most pixels an image may have to be decoded.
const MAX_DECODE_PIXELS: u64 = 100_000_000;
/// Memory the decoder may allocate for one image.
const MAX_DECODE_ALLOC: u64 = 768 * 1024 * 1024;
/// The side below which shrinking an image further stops. An image still too
/// large then is sent as the smallest the ladder made.
const MIN_EDGE: u32 = 256;
/// JPEG qualities tried in turn, best first. The first that fits is kept.
const QUALITIES: [u8; 4] = [85, 70, 55, 40];

/// Largest image the converter reads. The file tools and the clients cap an
/// image file at the same size, so a larger one is not a picture they made.
pub const MAX_INPUT_BYTES: usize = 25 * 1024 * 1024;

/// What the converter's reply may add to the image: the header line.
const MAX_HEADER_BYTES: usize = 4096;

/// How long the daemon waits for a conversion before it kills the helper. A
/// debug build resizes slowly, and a photo of fifty megapixels is the most
/// anyone sends on purpose.
pub const CONVERT_TIMEOUT: Duration = Duration::from_secs(40);

/// CPU seconds the helper allows itself. The kernel ends it after that.
pub const HELPER_CPU_SECONDS: u64 = 30;

/// Address space the helper allows itself, in bytes. The kernel refuses an
/// allocation past it and the helper aborts. A picture at the decode limit
/// does not fit, which is the point.
pub const HELPER_ADDRESS_SPACE: u64 = 1024 * 1024 * 1024;

/// Why an image could not be converted.
#[derive(Debug)]
pub enum ConvertError {
    /// The bytes are not a PNG, JPEG, GIF or WebP.
    Unsupported,
    /// The bytes claim to be one and are not, or are too large to decode.
    Undecodable(String),
    /// No process could do it: none is configured, it did not start, it was
    /// stopped by a limit or it said something it should not have. Says why.
    Helper(String),
}

/// An image as the converter leaves it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Converted {
    pub bytes: Vec<u8>,
    pub media_type: String,
    pub width: u32,
    pub height: u32,
    /// What the bytes were before, when they changed.
    pub original: Option<ConvertedFrom>,
}

/// The picture a [`Converted`] was made from, when it is not the same bytes.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConvertedFrom {
    pub media_type: String,
    pub width: u32,
    pub height: u32,
}

fn media_type(format: ImageFormat) -> Option<&'static str> {
    match format {
        ImageFormat::Png => Some("image/png"),
        ImageFormat::Jpeg => Some("image/jpeg"),
        ImageFormat::Gif => Some("image/gif"),
        ImageFormat::WebP => Some("image/webp"),
        _ => None,
    }
}

/// The media type and size of `data` from its header, without decoding it.
/// `Err` for bytes that are not a supported picture.
pub fn inspect(data: &[u8]) -> Result<(&'static str, u32, u32), ConvertError> {
    let format = image::guess_format(data).map_err(|_| ConvertError::Unsupported)?;
    let media = media_type(format).ok_or(ConvertError::Unsupported)?;
    let (width, height) = image::ImageReader::with_format(Cursor::new(data), format)
        .into_dimensions()
        .map_err(|e| ConvertError::Undecodable(e.to_string()))?;
    Ok((media, width, height))
}

/// Decode `data` completely, under the decoder's own memory limit. Returns
/// the pixels and the rotation the file asked for.
fn decode(
    data: &[u8],
    format: ImageFormat,
) -> Result<(DynamicImage, Option<image::metadata::Orientation>), ConvertError> {
    let mut reader = image::ImageReader::with_format(Cursor::new(data), format);
    let mut decode_limits = image::Limits::default();
    decode_limits.max_alloc = Some(MAX_DECODE_ALLOC);
    reader.limits(decode_limits);
    let mut decoder = reader
        .into_decoder()
        .map_err(|e| ConvertError::Undecodable(e.to_string()))?;
    let orientation = decoder.orientation().ok();
    let decoded = DynamicImage::from_decoder(decoder)
        .map_err(|e| ConvertError::Undecodable(e.to_string()))?;
    Ok((decoded, orientation))
}

/// Whether the JPEG in `data` reaches its end-of-image marker: its segments
/// walk to a scan, the scan's data ends at a marker (`0xFF 0x00` is a data
/// byte and the restart markers are inside the scan), and the markers go on
/// until `0xFF 0xD9`. A cut file runs out of bytes first. Whatever follows
/// the marker (a trailer, a second picture) does not matter.
fn jpeg_is_complete(data: &[u8]) -> bool {
    let mut at = 2;
    while at + 1 < data.len() {
        if data[at] != 0xFF {
            return false;
        }
        let marker = data[at + 1];
        match marker {
            // Fill bytes before a marker.
            0xFF => at += 1,
            0xD9 => return true,
            // Markers without a length.
            0x01 | 0xD0..=0xD8 => at += 2,
            _ => {
                let Some(length) = data.get(at + 2..at + 4) else {
                    return false;
                };
                at += 2 + usize::from(u16::from_be_bytes([length[0], length[1]]));
                if marker == 0xDA {
                    // The scan's entropy-coded data, up to the next marker.
                    while at + 1 < data.len() {
                        if data[at] == 0xFF && !matches!(data[at + 1], 0x00 | 0xD0..=0xD7) {
                            break;
                        }
                        at += 1;
                    }
                }
            }
        }
    }
    false
}

/// Take `data` to what `limits` allow. Bytes that already fit pass through
/// unchanged, so the common small image keeps its hash, but they are decoded
/// first: a file with a good header and a bad body would otherwise reach the
/// provider, be refused there, and stay in the history to be refused again on
/// every later request. Runs unbounded library code: only [`run_converter`]
/// and [`InlineConverter`] call it.
pub fn convert(data: &[u8], limits: &ImageLimits) -> Result<Converted, ConvertError> {
    let (media, width, height) = inspect(data)?;
    if width == 0
        || height == 0
        || width.max(height) > MAX_DECODE_EDGE
        || u64::from(width) * u64::from(height) > MAX_DECODE_PIXELS
    {
        return Err(ConvertError::Undecodable(format!(
            "{width}x{height} pixels is too large"
        )));
    }
    let format = image::guess_format(data).map_err(|_| ConvertError::Unsupported)?;
    // The JPEG decoder takes a cut file and fills the rest with grey, which
    // the providers' decoders do not, so the end of the stream is checked.
    if format == ImageFormat::Jpeg && !jpeg_is_complete(data) {
        return Err(ConvertError::Undecodable(
            "the JPEG ends before its data does".to_string(),
        ));
    }
    let (mut decoded, orientation) = decode(data, format)?;
    if width.max(height) <= limits.max_edge && data.len() as u64 <= limits.max_bytes {
        return Ok(Converted {
            bytes: data.to_vec(),
            media_type: media.to_string(),
            width,
            height,
            original: None,
        });
    }
    // Re-encoding drops the EXIF block, so the rotation it asked for is
    // applied to the pixels first.
    if let Some(orientation) = orientation {
        decoded.apply_orientation(orientation);
    }
    let (bytes, out_media, out_width, out_height) = shrink(decoded, limits)?;
    Ok(Converted {
        bytes,
        media_type: out_media.to_string(),
        width: out_width,
        height: out_height,
        original: Some(ConvertedFrom {
            media_type: media.to_string(),
            width,
            height,
        }),
    })
}

/// Fit `decoded` to the limits: the longest side first, then bytes. A
/// picture with real transparency stays a PNG while that fits. Anything else
/// becomes a JPEG on a ladder of qualities, and only when the lowest still
/// does not fit does the picture itself get smaller.
fn shrink(
    decoded: DynamicImage,
    limits: &ImageLimits,
) -> Result<(Vec<u8>, &'static str, u32, u32), ConvertError> {
    let (width, height) = decoded.dimensions();
    let (mut target_w, mut target_h) = fit_edge(width, height, limits.max_edge);
    let mut current = if (target_w, target_h) == (width, height) {
        decoded
    } else {
        decoded.resize_exact(target_w, target_h, FilterType::Lanczos3)
    };
    let mut alpha = has_transparency(&current);
    let mut smallest: Option<(Vec<u8>, &'static str, u32, u32)> = None;
    loop {
        if alpha {
            let png = encode_png(&current)?;
            if png.len() as u64 <= limits.max_bytes {
                return Ok((png, "image/png", target_w, target_h));
            }
            // Too big as a PNG: lose the transparency, keep the size, and
            // try it as a JPEG before making the picture smaller.
            current = flatten_on_white(&current);
            alpha = false;
            continue;
        }
        let rgb = current.to_rgb8();
        for quality in QUALITIES {
            let jpeg = encode_jpeg(&rgb, quality)?;
            if jpeg.len() as u64 <= limits.max_bytes {
                return Ok((jpeg, "image/jpeg", target_w, target_h));
            }
            if smallest
                .as_ref()
                .is_none_or(|(best, ..)| jpeg.len() < best.len())
            {
                smallest = Some((jpeg, "image/jpeg", target_w, target_h));
            }
        }
        let next_w = target_w * 3 / 4;
        let next_h = target_h * 3 / 4;
        if next_w.max(next_h) < MIN_EDGE || next_w == 0 || next_h == 0 {
            return smallest.ok_or_else(|| ConvertError::Undecodable("could not encode".into()));
        }
        target_w = next_w;
        target_h = next_h;
        current = current.resize_exact(target_w, target_h, FilterType::Lanczos3);
    }
}

/// The size `width` x `height` scales to with its longest side at most
/// `edge`, keeping the aspect ratio.
fn fit_edge(width: u32, height: u32, edge: u32) -> (u32, u32) {
    let longest = width.max(height);
    if longest <= edge {
        return (width, height);
    }
    let scale = f64::from(edge) / f64::from(longest);
    let scaled = |side: u32| ((f64::from(side) * scale).round() as u32).max(1);
    (scaled(width), scaled(height))
}

/// Whether any pixel is not fully opaque.
fn has_transparency(image: &DynamicImage) -> bool {
    image.color().has_alpha() && image.to_rgba8().pixels().any(|pixel| pixel.0[3] < 255)
}

/// The image over white, with no alpha channel.
fn flatten_on_white(image: &DynamicImage) -> DynamicImage {
    let mut rgba = image.to_rgba8();
    for pixel in rgba.pixels_mut() {
        let alpha = u16::from(pixel.0[3]);
        for channel in &mut pixel.0[..3] {
            *channel = ((u16::from(*channel) * alpha + 255 * (255 - alpha)) / 255) as u8;
        }
        pixel.0[3] = 255;
    }
    DynamicImage::ImageRgba8(rgba).to_rgb8().into()
}

fn encode_png(image: &DynamicImage) -> Result<Vec<u8>, ConvertError> {
    let mut out = Vec::new();
    image
        .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .map_err(|e| ConvertError::Undecodable(e.to_string()))?;
    Ok(out)
}

fn encode_jpeg(rgb: &image::RgbImage, quality: u8) -> Result<Vec<u8>, ConvertError> {
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality)
        .encode_image(rgb)
        .map_err(|e| ConvertError::Undecodable(e.to_string()))?;
    Ok(out)
}

// ---- the process ------------------------------------------------------------

/// What the helper writes: this line, a newline, and the image's bytes.
#[derive(Debug, Serialize, Deserialize)]
enum Reply {
    Converted {
        media_type: String,
        width: u32,
        height: u32,
        original: Option<ConvertedFrom>,
    },
    Unsupported,
    Undecodable(String),
}

/// How to start the helper: a host value. The converter appends the limits
/// (longest side, byte target), writes the image to the helper's stdin and
/// reads the reply from its stdout.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImageHelper {
    program: PathBuf,
    args: Vec<OsString>,
}

impl ImageHelper {
    /// `program args...` followed by the two limits, as the host's binary
    /// takes them: the arguments that select its converter subcommand.
    pub fn new<A: Into<OsString>>(
        program: impl Into<PathBuf>,
        args: impl IntoIterator<Item = A>,
    ) -> Self {
        Self {
            program: program.into(),
            args: args.into_iter().map(Into::into).collect(),
        }
    }
}

/// Converts the images a session takes in. See the module's notes.
#[async_trait]
pub trait ImageConverter: Send + Sync + std::fmt::Debug {
    /// `data` taken to what `limits` allow. `cwd` is where a process the
    /// conversion starts begins.
    async fn convert(
        &self,
        cwd: &Path,
        data: &[u8],
        limits: &ImageLimits,
    ) -> Result<Converted, ConvertError>;
}

/// The converter the daemon uses: [`ImageHelper`] started through the
/// engine's `Exec`, so a host's sandbox wrapper sees it
/// (`ExecPurpose::Helper`), under the limits [`run_converter`] sets and the
/// wall time and output bound this side keeps.
#[derive(Clone)]
pub struct ProcessConverter {
    exec: Exec,
    helper: ImageHelper,
    wall: Duration,
}

impl std::fmt::Debug for ProcessConverter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProcessConverter")
            .field("helper", &self.helper)
            .field("wall", &self.wall)
            .finish_non_exhaustive()
    }
}

impl ProcessConverter {
    pub fn new(exec: Exec, helper: ImageHelper) -> Self {
        Self {
            exec,
            helper,
            wall: CONVERT_TIMEOUT,
        }
    }

    /// How long a conversion may take before the helper is killed.
    pub fn wall(mut self, wall: Duration) -> Self {
        self.wall = wall;
        self
    }
}

#[async_trait]
impl ImageConverter for ProcessConverter {
    async fn convert(
        &self,
        cwd: &Path,
        data: &[u8],
        limits: &ImageLimits,
    ) -> Result<Converted, ConvertError> {
        if data.len() > MAX_INPUT_BYTES {
            return Err(ConvertError::Undecodable(format!(
                "the file is {} MB, over the {} MB limit",
                data.len() / (1024 * 1024),
                MAX_INPUT_BYTES / (1024 * 1024)
            )));
        }
        // What a converted image is at most: the byte target, or the floor of
        // the shrinking ladder when the target cannot be met.
        let cap = (limits.max_bytes as usize).max(1024 * 1024) + MAX_HEADER_BYTES;
        let spec = ProcessSpec::new(&self.helper.program, cwd, ExecPurpose::Helper)
            .args(self.helper.args.iter().cloned().chain([
                OsString::from(limits.max_edge.to_string()),
                OsString::from(limits.max_bytes.to_string()),
            ]))
            .stdin(StdinSpec::Bytes(data.to_vec()))
            .timeout(self.wall)
            .max_output_bytes(cap);
        let outcome = self.exec.capture(spec, None).await.map_err(|e| {
            ConvertError::Helper(format!("the image converter could not start ({e})"))
        })?;
        let capture = match outcome {
            ExecOutcome::Completed(capture) => capture,
            ExecOutcome::TimedOut(_) | ExecOutcome::Cancelled(_) => {
                return Err(ConvertError::Helper(format!(
                    "the image converter did not finish within {} s",
                    self.wall.as_secs_f64().ceil()
                )));
            }
        };
        if !capture.exit.success() {
            return Err(ConvertError::Helper(
                rb_tools::process_limits::describe_exit("image converter", capture.exit),
            ));
        }
        if capture.stdout.truncated {
            return Err(ConvertError::Helper(
                "the image converter wrote more than an image can be".to_string(),
            ));
        }
        read_reply(capture.stdout.bytes)
    }
}

/// The reply of the helper: what it says it made, checked against the bytes.
fn read_reply(mut output: Vec<u8>) -> Result<Converted, ConvertError> {
    let wrong = |why: &str| ConvertError::Helper(format!("the image converter said {why}"));
    let split = output
        .iter()
        .position(|byte| *byte == b'\n')
        .ok_or_else(|| wrong("nothing"))?;
    let bytes = output.split_off(split + 1);
    output.pop();
    let reply: Reply =
        serde_json::from_slice(&output).map_err(|_| wrong("something unreadable"))?;
    match reply {
        Reply::Unsupported => Err(ConvertError::Unsupported),
        Reply::Undecodable(why) => Err(ConvertError::Undecodable(why)),
        Reply::Converted { original, .. } => {
            // The size and kind come from the bytes, not from the helper.
            let (media, width, height) =
                inspect(&bytes).map_err(|_| wrong("an image that is none"))?;
            Ok(Converted {
                bytes,
                media_type: media.to_string(),
                width,
                height,
                original,
            })
        }
    }
}

/// A converter that runs [`convert`] in the calling process, on a blocking
/// thread. The daemon does not use it: it is for tests, and for a host whose
/// inputs are its own.
#[derive(Clone, Copy, Debug, Default)]
pub struct InlineConverter;

#[async_trait]
impl ImageConverter for InlineConverter {
    async fn convert(
        &self,
        _cwd: &Path,
        data: &[u8],
        limits: &ImageLimits,
    ) -> Result<Converted, ConvertError> {
        let (data, limits) = (data.to_vec(), *limits);
        tokio::task::spawn_blocking(move || convert(&data, &limits))
            .await
            .map_err(|e| ConvertError::Helper(format!("the image converter failed ({e})")))?
    }
}

/// The helper's side: the body of the subcommand the host starts.
///
/// Sets hard limits on the process, reads the image from stdin, converts it
/// and writes the reply to stdout. Refuses to convert when a limit cannot be
/// set. Call it before anything else in the process starts: threads and a
/// runtime count against the address space it is about to limit.
pub fn run_converter(max_edge: u32, max_bytes: u64) -> anyhow::Result<()> {
    rb_tools::process_limits::lower(HELPER_CPU_SECONDS, HELPER_ADDRESS_SPACE)?;
    let mut data = Vec::new();
    std::io::stdin()
        .lock()
        // The daemon sends no more than it reads. A caller that sends more
        // is cut here, before it can fill the address space.
        .take(MAX_INPUT_BYTES as u64 + 1)
        .read_to_end(&mut data)?;
    let limits = ImageLimits {
        max_edge,
        max_bytes,
        ..ImageLimits::DEFAULT
    };
    let (reply, bytes) = if data.len() > MAX_INPUT_BYTES {
        (
            Reply::Undecodable("the file is too large".to_string()),
            Vec::new(),
        )
    } else {
        match convert(&data, &limits) {
            Ok(done) => (
                Reply::Converted {
                    media_type: done.media_type,
                    width: done.width,
                    height: done.height,
                    original: done.original,
                },
                done.bytes,
            ),
            Err(ConvertError::Unsupported) => (Reply::Unsupported, Vec::new()),
            Err(ConvertError::Undecodable(why)) => (Reply::Undecodable(why), Vec::new()),
            Err(ConvertError::Helper(why)) => (Reply::Undecodable(why), Vec::new()),
        }
    };
    let mut stdout = std::io::stdout().lock();
    stdout.write_all(serde_json::to_string(&reply)?.as_bytes())?;
    stdout.write_all(b"\n")?;
    stdout.write_all(&bytes)?;
    stdout.flush()?;
    Ok(())
}

#[cfg(test)]
pub(super) mod fixtures {
    use super::*;

    /// A picture that compresses badly, so a small byte target forces work.
    pub fn noisy(width: u32, height: u32) -> DynamicImage {
        let mut state = 0x2545_f491_u32;
        let image = image::RgbImage::from_fn(width, height, |_, _| {
            state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            image::Rgb([(state >> 24) as u8, (state >> 16) as u8, (state >> 8) as u8])
        });
        DynamicImage::ImageRgb8(image)
    }

    pub fn png_bytes(image: &DynamicImage) -> Vec<u8> {
        encode_png(image).unwrap()
    }
}

#[cfg(test)]
mod tests {
    use super::fixtures::{noisy, png_bytes};
    use super::*;

    fn limits(max_edge: u32, max_bytes: u64) -> ImageLimits {
        ImageLimits {
            max_edge,
            max_bytes,
            ..ImageLimits::DEFAULT
        }
    }

    #[test]
    fn bytes_that_fit_pass_through_unchanged() {
        let data = png_bytes(&DynamicImage::ImageRgb8(image::RgbImage::new(32, 16)));
        let done = convert(&data, &ImageLimits::DEFAULT).unwrap();
        assert_eq!(done.bytes, data);
        assert_eq!(done.media_type, "image/png");
        assert_eq!((done.width, done.height), (32, 16));
        assert!(done.original.is_none());
    }

    #[test]
    fn a_large_image_is_downscaled_and_says_what_it_was() {
        let data = png_bytes(&noisy(400, 300));
        let done = convert(&data, &limits(200, 500 * 1024)).unwrap();
        assert_eq!((done.width, done.height), (200, 150));
        let from = done.original.expect("what it was");
        assert_eq!((from.width, from.height), (400, 300));
        assert_eq!(from.media_type, "image/png");
        let decoded = image::load_from_memory(&done.bytes).unwrap();
        assert_eq!(decoded.dimensions(), (200, 150));
    }

    #[test]
    fn an_image_over_the_byte_target_is_reencoded_to_fit() {
        let data = png_bytes(&noisy(300, 300));
        let target = 100 * 1024;
        assert!(data.len() as u64 > target);
        let done = convert(&data, &limits(1568, target)).unwrap();
        assert!(
            done.bytes.len() as u64 <= target,
            "{} bytes",
            done.bytes.len()
        );
        assert_eq!(done.media_type, "image/jpeg");
        assert!(done.original.is_some());
    }

    #[test]
    fn an_image_that_cannot_fit_is_shrunk_until_the_floor() {
        let data = png_bytes(&noisy(600, 600));
        let done = convert(&data, &limits(1568, 1024)).unwrap();
        assert!(
            done.width < 600 && done.width >= 256 * 3 / 4,
            "{}",
            done.width
        );
        assert!(done.bytes.len() < data.len());
    }

    #[test]
    fn transparency_keeps_a_png_while_it_fits() {
        let mut rgba = image::RgbaImage::new(400, 400);
        for (x, _, pixel) in rgba.enumerate_pixels_mut() {
            *pixel = image::Rgba([200, 30, 30, if x < 200 { 0 } else { 255 }]);
        }
        let data = png_bytes(&DynamicImage::ImageRgba8(rgba));
        let done = convert(&data, &limits(100, 500 * 1024)).unwrap();
        assert_eq!(done.media_type, "image/png");
        assert_eq!((done.width, done.height), (100, 100));
        let decoded = image::load_from_memory(&done.bytes).unwrap().to_rgba8();
        assert_eq!(
            decoded.get_pixel(0, 50).0[3],
            0,
            "the left half stays clear"
        );
    }

    #[test]
    fn bytes_that_are_not_an_image_are_unsupported() {
        assert!(matches!(
            convert(b"hello world, not a picture", &ImageLimits::DEFAULT),
            Err(ConvertError::Unsupported)
        ));
        assert!(matches!(
            convert(b"<svg></svg>", &ImageLimits::DEFAULT),
            Err(ConvertError::Unsupported)
        ));
    }

    /// Regression: a small picture with a good header and a cut body used to
    /// pass through on its header alone and reach the provider.
    #[test]
    fn a_small_truncated_image_is_refused_in_every_format() {
        let picture = noisy(64, 48);
        for format in [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::Gif] {
            let mut data = Vec::new();
            picture
                .write_to(&mut Cursor::new(&mut data), format)
                .unwrap();
            data.truncate(data.len() / 2);
            assert!(data.len() < 500 * 1024);
            assert!(
                matches!(
                    convert(&data, &ImageLimits::DEFAULT),
                    Err(ConvertError::Undecodable(_))
                ),
                "{format:?}"
            );
        }
    }

    #[test]
    fn a_jpeg_with_a_thumbnail_and_a_trailer_is_complete_until_it_is_cut() {
        let mut jpeg = Vec::new();
        noisy(64, 48)
            .write_to(&mut Cursor::new(&mut jpeg), ImageFormat::Jpeg)
            .unwrap();
        assert!(jpeg_is_complete(&jpeg));
        // Camera trailers and second pictures come after the marker.
        let mut trailed = jpeg.clone();
        trailed.extend_from_slice(b"SEFT trailer");
        assert!(jpeg_is_complete(&trailed));
        assert!(convert(&trailed, &ImageLimits::DEFAULT).is_ok());
        // An APP1 segment that holds a whole thumbnail, end marker and all,
        // does not stand in for the end of the picture.
        let thumbnail = [0xFF, 0xD8, 0xFF, 0xD9];
        let mut app1 = vec![0xFF, 0xE1];
        app1.extend_from_slice(&u16::try_from(thumbnail.len() + 2).unwrap().to_be_bytes());
        app1.extend_from_slice(&thumbnail);
        let mut with_exif = jpeg[..2].to_vec();
        with_exif.extend_from_slice(&app1);
        with_exif.extend_from_slice(&jpeg[2..]);
        assert!(jpeg_is_complete(&with_exif));
        with_exif.truncate(with_exif.len() - 40);
        assert!(!jpeg_is_complete(&with_exif));
    }

    #[test]
    fn a_picture_past_the_decode_limits_is_refused_from_its_header() {
        // 20000 x 1 is far under any byte limit and over the edge limit.
        let wide = png_bytes(&DynamicImage::ImageRgb8(image::RgbImage::new(20_000, 1)));
        let Err(ConvertError::Undecodable(why)) = convert(&wide, &ImageLimits::DEFAULT) else {
            panic!("a picture 20000 pixels wide is taken");
        };
        assert!(why.contains("too large"), "{why}");
    }

    // ---- the process ----

    /// A converter whose helper is a shell script. The converter appends the
    /// two limits, which the script reads as `$1` and `$2`.
    fn scripted(body: &str) -> ProcessConverter {
        ProcessConverter::new(Exec::local(), ImageHelper::new("sh", ["-c", body, "sh"]))
    }

    async fn run(converter: &ProcessConverter, data: &[u8]) -> Result<Converted, ConvertError> {
        converter
            .convert(&std::env::temp_dir(), data, &ImageLimits::DEFAULT)
            .await
    }

    fn reason(error: ConvertError) -> String {
        match error {
            ConvertError::Helper(why) => why,
            other => panic!("{other:?}"),
        }
    }

    #[tokio::test]
    async fn the_image_goes_in_on_stdin_and_the_limits_are_the_arguments() {
        // A helper that answers with the arguments it got, as the picture's
        // header says, and with the picture it was sent.
        let picture = png_bytes(&DynamicImage::ImageRgb8(image::RgbImage::new(4, 2)));
        let dir = tempfile::tempdir().unwrap();
        let args = dir.path().join("args");
        let body = format!(
            "echo \"$1 $2\" > '{}'; echo '{{\"Converted\":{{\"media_type\":\"image/png\",\"width\":1,\"height\":1,\"original\":null}}}}'; cat",
            args.display()
        );
        let done = run(&scripted(&body), &picture).await.unwrap();
        assert_eq!(done.bytes, picture);
        assert_eq!(
            std::fs::read_to_string(&args).unwrap().trim(),
            "1568 512000"
        );
        // The size comes from the bytes, not from what the helper claimed.
        assert_eq!((done.width, done.height), (4, 2));
    }

    #[tokio::test]
    async fn what_the_helper_says_about_the_bytes_is_refusal_or_the_original() {
        let say = |reply: &str| scripted(&format!("cat >/dev/null; echo '{reply}'"));
        assert!(matches!(
            run(&say("\"Unsupported\""), b"x").await,
            Err(ConvertError::Unsupported)
        ));
        let Err(ConvertError::Undecodable(why)) =
            run(&say("{\"Undecodable\":\"too big\"}"), b"x").await
        else {
            panic!("not refused");
        };
        assert_eq!(why, "too big");
        let kept = r#"{"Converted":{"media_type":"image/jpeg","width":1,"height":1,"original":{"media_type":"image/png","width":9,"height":8}}}"#;
        let picture = png_bytes(&DynamicImage::ImageRgb8(image::RgbImage::new(2, 2)));
        let body = format!("cat >/dev/null; echo '{kept}'; printf %s '{}'", "x");
        // A helper whose bytes are no picture is not believed.
        assert!(
            reason(run(&scripted(&body), &picture).await.unwrap_err()).contains("that is none")
        );
    }

    #[tokio::test]
    async fn how_a_helper_that_died_ended_is_the_reason() {
        for (body, because) in [
            ("kill -s KILL $$", "was killed"),
            ("kill -s XCPU $$", "ran out of CPU time"),
            ("kill -s ABRT $$", "ran out of memory"),
            ("cat >/dev/null; exit 3", "exit status 3"),
        ] {
            let why = reason(run(&scripted(body), b"x").await.unwrap_err());
            assert!(why.starts_with("the image converter"), "{body}: {why}");
            assert!(why.contains(because), "{body}: {why}");
        }
    }

    #[tokio::test]
    async fn a_helper_that_says_nothing_or_gibberish_is_reported() {
        let why = reason(run(&scripted("cat >/dev/null"), b"x").await.unwrap_err());
        assert!(why.contains("said nothing"), "{why}");
        let why = reason(
            run(&scripted("cat >/dev/null; echo 'not json'"), b"x")
                .await
                .unwrap_err(),
        );
        assert!(why.contains("unreadable"), "{why}");
    }

    #[tokio::test]
    async fn a_helper_that_is_missing_is_reported() {
        let converter = ProcessConverter::new(
            Exec::local(),
            ImageHelper::new("/nonexistent/rustbucket", ["convert-image"]),
        );
        let why = reason(run(&converter, b"x").await.unwrap_err());
        assert!(why.contains("could not start"), "{why}");
    }

    #[tokio::test]
    async fn a_helper_that_hangs_is_killed_at_the_deadline() {
        let converter = scripted("cat >/dev/null; exec sleep 60").wall(Duration::from_millis(700));
        let why = reason(run(&converter, b"x").await.unwrap_err());
        assert!(why.contains("did not finish within 1 s"), "{why}");
    }

    #[tokio::test]
    async fn a_helper_that_writes_more_than_an_image_can_be_is_refused() {
        // Three mebibytes against a cap of one and a bit.
        let body = "cat >/dev/null; head -c 3145728 /dev/zero";
        let why = reason(run(&scripted(body), b"x").await.unwrap_err());
        assert!(why.contains("wrote more than"), "{why}");
    }

    #[tokio::test]
    async fn an_image_over_the_input_limit_never_starts_a_helper() {
        let converter = ProcessConverter::new(
            Exec::local(),
            ImageHelper::new("/nonexistent/rustbucket", ["convert-image"]),
        );
        let big = vec![0u8; MAX_INPUT_BYTES + 1];
        let Err(ConvertError::Undecodable(why)) = run(&converter, &big).await else {
            panic!("a helper was started");
        };
        assert!(why.contains("over the 25 MB limit"), "{why}");
    }
}
