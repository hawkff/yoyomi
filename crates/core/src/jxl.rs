//! JPEG XL images through jxl-rs, the decoder Chrome and Firefox ship.

use std::slice;

use image::RgbaImage;
use jxl::api::{
    AlphaMode, Event, JxlColorEncoding, JxlColorProfile, JxlColorType, JxlDataFormat, JxlDecoder, JxlDecoderOptions, JxlOutputBuffer,
    JxlParallelRunner, JxlParallelRunnerFun, JxlPixelFormat, JxlTransferFunction,
};

use crate::{Cancel, Error, MAX_PAGE_PIXELS, Result, check_size};

/// The signature of a JPEG XL file in its box container; a bare codestream
/// starts with `FF 0A`.
const CONTAINER: &[u8] = b"\0\0\0\x0cJXL \r\n\x87\n";

pub(crate) fn is_jxl(bytes: &[u8]) -> bool {
    bytes.starts_with(b"\xff\x0a") || bytes.starts_with(CONTAINER)
}

/// The size of the image after its orientation.
pub(crate) fn size(bytes: &[u8]) -> Result<(u32, u32)> {
    let (decoder, _) = header(bytes)?;
    dimensions(&decoder)
}

/// Decodes the first frame to RGBA in sRGB, oriented, with straight alpha.
/// The header size passes `check_size` before the pixels are allocated, and
/// jxl-rs refuses frames with more samples than four channels at the limit.
pub(crate) fn decode(bytes: &[u8], cancel: &Cancel) -> Result<RgbaImage> {
    let (mut decoder, mut input) = header(bytes)?;
    let (width, height) = dimensions(&decoder)?;
    check_size(width, height)?;
    let gray = decoder.current_pixel_format().is_some_and(|format| format.color_type.is_grayscale());
    let extra_channels = decoder.basic_info().map_or(0, |info| info.extra_channels.len());
    // Opaque images get an alpha of 255.
    let (color_type, channels) = if gray { (JxlColorType::GrayscaleAlpha, 2) } else { (JxlColorType::Rgba, 4) };
    let format =
        JxlPixelFormat { color_type, color_data_format: Some(JxlDataFormat::U8 { bit_depth: 8 }), extra_channel_format: vec![None; extra_channels] };
    decoder.set_pixel_format(format).map_err(jxl_error)?;
    let row = width as usize * channels;
    let mut pixels = vec![0; row * height as usize];
    let mut output = JxlOutputBuffer::new(&mut pixels, height as usize, row);
    let mut threads = Threads(std::thread::available_parallelism().map_or(1, |n| n.get()));
    loop {
        cancel.check()?;
        match decoder.process(&mut input, Some(slice::from_mut(&mut output)), Some(&mut threads)).map_err(jxl_error)? {
            Event::FrameComplete { .. } => break,
            Event::NeedMoreInput { .. } | Event::Complete => return Err(Error::Decode("JPEG XL image ends early".into())),
            Event::BasicInfo | Event::FrameHeader => {}
        }
    }
    let pixels = if gray { pixels.as_chunks::<2>().0.iter().flat_map(|&[gray, alpha]| [gray, gray, gray, alpha]).collect() } else { pixels };
    let mut image = RgbaImage::from_raw(width, height, pixels).ok_or_else(|| Error::Decode("JPEG XL pixels do not fill the image".into()))?;
    if decoder.output_color_profile().is_some_and(is_linear) {
        to_srgb(&mut image);
    }
    Ok(image)
}

/// jxl-rs keeps a linear profile of the file rather than turn it into sRGB.
fn is_linear(profile: &JxlColorProfile) -> bool {
    use JxlColorEncoding::{GrayscaleColorSpace, RgbColorSpace};
    use JxlTransferFunction::Linear;
    matches!(
        profile,
        JxlColorProfile::Simple(RgbColorSpace { transfer_function: Linear, .. } | GrayscaleColorSpace { transfer_function: Linear, .. })
    )
}

/// Encodes linear colors with the sRGB curve.
fn to_srgb(image: &mut RgbaImage) {
    let curve: [u8; 256] = std::array::from_fn(|value| {
        let linear = value as f64 / 255.0;
        let encoded = if linear <= 0.003_130_8 { linear * 12.92 } else { 1.055 * linear.powf(1.0 / 2.4) - 0.055 };
        (encoded * 255.0).round() as u8
    });
    for pixel in image.pixels_mut() {
        for channel in &mut pixel.0[..3] {
            *channel = curve[usize::from(*channel)];
        }
    }
}

/// Runs the decoder's tasks on scoped threads, one per core, which takes a
/// 1600 x 2400 page from 65 ms to 14 ms on 8 cores.
struct Threads(usize);

impl JxlParallelRunner for Threads {
    fn run(&mut self, num: usize, fun: &JxlParallelRunnerFun<'_>) -> jxl::error::Result<()> {
        std::thread::scope(|scope| {
            let others: Vec<_> = (1..num).map(|i| scope.spawn(move || fun(i))).collect();
            others.into_iter().fold(fun(0), |result, other| result.and(other.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))))
        })
    }

    fn num_threads(&self) -> usize {
        self.0
    }
}

/// A decoder past the image header, and the input after it.
fn header(bytes: &[u8]) -> Result<(JxlDecoder, &[u8])> {
    let mut options = JxlDecoderOptions::default();
    options.sample_limit = Some(4 * MAX_PAGE_PIXELS as usize);
    options.alpha_mode = AlphaMode::Unpremultiplied;
    let mut decoder = JxlDecoder::new(options);
    let mut input = bytes;
    match decoder.process(&mut input, None, None).map_err(jxl_error)? {
        Event::BasicInfo => Ok((decoder, input)),
        _ => Err(Error::Decode("JPEG XL header ends early".into())),
    }
}

fn dimensions(decoder: &JxlDecoder) -> Result<(u32, u32)> {
    let (width, height) = decoder.basic_info().ok_or_else(|| Error::Decode("JPEG XL header ends early".into()))?.size;
    match (u32::try_from(width), u32::try_from(height)) {
        (Ok(width), Ok(height)) => Ok((width, height)),
        _ => Err(Error::Limit(format!("page exceeds {MAX_PAGE_PIXELS} decoded pixels ({width}x{height})"))),
    }
}

fn jxl_error(error: jxl::error::Error) -> Error {
    Error::Decode(format!("JPEG XL: {error}"))
}
