//! One decoding entry point for every media type the gallery supports.

use std::{
    fs,
    io::{BufReader, Read, Seek, SeekFrom},
    path::Path,
};

use image::{
    DynamicImage, ImageDecoder as _, ImageReader, RgbaImage, imageops, metadata::Orientation,
};
use jpeg_decoder::{Decoder as JpegDecoder, PixelFormat};

use crate::{
    scan::{self, MediaKind},
    shell,
};

/// Largest preview handed to the full-screen viewer. Keeps memory bounded
/// while still looking sharp on a 1440p/4K display.
pub const PREVIEW_MAX: u32 = 2048;

/// Smallest long edge a preview is decoded at. Very small windows still get a
/// sharp image when the user maximizes them later.
pub const PREVIEW_MIN: u32 = 640;

/// Divisors `jpeg-decoder` can apply to the full resolution while decoding.
const JPEG_SCALES: [u32; 4] = [1, 2, 4, 8];

#[derive(Clone, Copy, PartialEq, Eq)]
enum FitMode {
    /// Preserve the aspect ratio and fit inside `max` on the long edge.
    Fit,
    /// Center-crop to a square that is at least `max` on the short edge.
    Square,
}

/// Formats GPUI's built-in `img(path)` reader cannot decode, so the preview
/// overlay has to use [`load_image`] instead.
pub fn preview_needs_custom_decode(path: &Path) -> bool {
    matches!(extension(path).as_deref(), Some("heic" | "heif" | "dng"))
}

/// Decode any supported media file, downscaling to fit `max` on the long edge.
pub fn load_image(path: &Path, max: u32) -> Result<RgbaImage, String> {
    let max = max.max(1);
    match scan::kind_for_path(path) {
        Some(MediaKind::Image) => decode_image(path, max),
        Some(MediaKind::Video) => shell::video_thumbnail(path, max),
        None => Err("unsupported file type".to_string()),
    }
}

/// Decode a file into a square, center-cropped thumbnail. Unlike [`load_image`],
/// this never preserves the source aspect ratio, so GPUI never paints a
/// thumbnail outside its grid cell.
pub fn load_thumbnail(path: &Path, max: u32) -> Result<RgbaImage, String> {
    let max = max.max(1);
    match scan::kind_for_path(path) {
        Some(MediaKind::Image) if !preview_needs_custom_decode(path) => {
            if matches!(extension(path).as_deref(), Some("jpg" | "jpeg")) {
                if let Some(image) = decode_jpeg_scaled(path, max, FitMode::Square) {
                    return Ok(image);
                }
            }
            let image = decode_standard_dynamic(path)?;
            Ok(square(image.into_rgba8(), max))
        }
        _ => {
            let image = load_image(path, max)?;
            Ok(square(image, max))
        }
    }
}

fn decode_image(path: &Path, max: u32) -> Result<RgbaImage, String> {
    match extension(path).as_deref() {
        Some("heic" | "heif") => decode_heic(path, max),
        Some("dng") => decode_dng(path, max),
        Some("jpg" | "jpeg") => match decode_jpeg_scaled(path, max, FitMode::Fit) {
            Some(image) => Ok(image),
            None => decode_standard(path, max),
        },
        _ => decode_standard(path, max),
    }
}

fn extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| extension.to_ascii_lowercase())
}

fn decode_standard_dynamic(path: &Path) -> Result<DynamicImage, String> {
    let reader = ImageReader::open(path)
        .map_err(|error| error.to_string())?
        .with_guessed_format()
        .map_err(|error| error.to_string())?;
    let mut decoder = reader.into_decoder().map_err(|error| error.to_string())?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).map_err(|error| error.to_string())?;
    image.apply_orientation(orientation);
    Ok(image)
}

fn decode_standard(path: &Path, max: u32) -> Result<RgbaImage, String> {
    let image = decode_standard_dynamic(path)?;
    Ok(image.thumbnail(max, max).into_rgba8())
}

/// Decode JPEG at a reduced DCT scale, then apply EXIF orientation and either
/// fit or square-crop the result.
///
/// `jpeg-decoder` only exposes IDCT scales of 1/1, 1/2, 1/4 and 1/8. We pick
/// the smallest scale whose output still covers `max` (allowing a small 10%
/// margin so phone photos are not decoded at twice the necessary resolution)
/// and request the exact output dimensions, which forces that IDCT scale.
///
/// Returns `None` when the file is not a JPEG layout the fast path supports
/// (for example CMYK or grayscale output), so callers can fall back to the
/// orientation-aware full decoder.
fn decode_jpeg_scaled(path: &Path, max: u32, mode: FitMode) -> Option<RgbaImage> {
    let file = fs::File::open(path).ok()?;
    let mut reader = BufReader::new(file);
    // Read EXIF from the JPEG header instead of letting the `image` decoder
    // pull the entire file into memory just to look at APP1.
    let orientation = read_jpeg_orientation(&mut reader).unwrap_or(Orientation::NoTransforms);
    reader.seek(SeekFrom::Start(0)).ok()?;

    let mut decoder = JpegDecoder::new(reader);
    decoder.read_info().ok()?;
    let info = decoder.info()?;
    if info.pixel_format != PixelFormat::RGB24 {
        // Grayscale/CMYK output has a different pixel stride; let the normal
        // decoder handle those formats.
        return None;
    }

    let full_width = info.width as u32;
    let full_height = info.height as u32;
    if full_width == 0 || full_height == 0 {
        return None;
    }

    let relevant = match mode {
        FitMode::Fit => full_width.max(full_height),
        FitMode::Square => full_width.min(full_height),
    };
    let divisor = choose_jpeg_divisor(relevant, max.max(1));
    let requested_width = scaled_dimension(full_width, divisor).min(u16::MAX as u32) as u16;
    let requested_height = scaled_dimension(full_height, divisor).min(u16::MAX as u32) as u16;

    let (width, height) = decoder.scale(requested_width, requested_height).ok()?;
    // Do not force a color transform: `ColorTransform::RGB` means the file's
    // components are already RGB, which skips the YCbCr->RGB conversion for
    // ordinary JPEGs and paints everything with a red/sepia cast. The decoder's
    // detection honours the component IDs and Adobe APP14 marker per file.
    let rgb = decoder.decode().ok()?;

    let width = width as u32;
    let height = height as u32;
    if width == 0 || height == 0 || rgb.len() < width as usize * height as usize * 3 {
        return None;
    }

    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for pixel in rgb.chunks_exact(3) {
        rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
    }
    let image = RgbaImage::from_raw(width, height, rgba)?;
    let image = apply_orientation(image, orientation);

    Some(match mode {
        FitMode::Fit => fit(image, max),
        FitMode::Square => square(image, max),
    })
}

/// Pick the largest IDCT divisor that still produces at least 90% of the
/// requested size on the dimension that matters for `mode`.
fn choose_jpeg_divisor(relevant: u32, target: u32) -> u32 {
    let minimum = (target as u64 * 9 / 10).max(1) as u32;
    let mut chosen = JPEG_SCALES[0];
    for divisor in JPEG_SCALES.into_iter().skip(1) {
        if relevant / divisor >= minimum {
            chosen = divisor;
        } else {
            break;
        }
    }
    chosen
}

fn scaled_dimension(length: u32, divisor: u32) -> u32 {
    let divisor = divisor.max(1);
    (length + divisor - 1) / divisor
}

/// Scan the JPEG marker segments up to the first scan for an APP1 Exif chunk.
/// This reads only the header (a few kilobytes for normal files) instead of
/// the whole file, which is what the `image` crate's JPEG decoder does.
fn read_jpeg_orientation<R: Read>(reader: &mut R) -> Option<Orientation> {
    let mut start = [0u8; 2];
    reader.read_exact(&mut start).ok()?;
    if start != [0xFF, 0xD8] {
        return None;
    }

    // A malformed file must not keep us looping forever.
    for _ in 0..1024 {
        let mut marker = [0u8; 1];
        loop {
            reader.read_exact(&mut marker).ok()?;
            if marker[0] == 0xFF {
                break;
            }
        }

        let mut code = [0u8; 1];
        loop {
            reader.read_exact(&mut code).ok()?;
            if code[0] != 0xFF {
                break;
            }
        }

        match code[0] {
            // Markers without a length payload.
            0xD8 | 0x01 | 0xD0..=0xD7 => continue,
            // End of image or start of scan: Exif must appear before this.
            0xD9 | 0xDA => return None,
            _ => {}
        }

        let mut length_bytes = [0u8; 2];
        reader.read_exact(&mut length_bytes).ok()?;
        let length = u16::from_be_bytes(length_bytes) as usize;
        if length < 2 {
            return None;
        }
        let payload_length = length - 2;

        if code[0] == 0xE1 {
            let mut payload = vec![0u8; payload_length];
            reader.read_exact(&mut payload).ok()?;
            if let Some(tiff) = payload.strip_prefix(b"Exif\0\0") {
                if let Some(orientation) = Orientation::from_exif_chunk(tiff) {
                    return Some(orientation);
                }
            }
        } else if payload_length > 0 {
            let copied = std::io::copy(
                &mut reader.by_ref().take(payload_length as u64),
                &mut std::io::sink(),
            )
            .ok()?;
            if copied != payload_length as u64 {
                return None;
            }
        }
    }

    None
}

fn apply_orientation(image: RgbaImage, orientation: Orientation) -> RgbaImage {
    if orientation == Orientation::NoTransforms {
        return image;
    }
    let mut image = DynamicImage::ImageRgba8(image);
    image.apply_orientation(orientation);
    image.into_rgba8()
}

/// Center-crop to a square and downscale to `max` on both edges.
fn square(image: RgbaImage, max: u32) -> RgbaImage {
    let (width, height) = image.dimensions();
    let side = width.min(height).max(1);
    let left = (width - side) / 2;
    let top = (height - side) / 2;

    let cropped = if side == width && side == height {
        image
    } else {
        imageops::crop_imm(&image, left, top, side, side).to_image()
    };

    if cropped.width() <= max {
        cropped
    } else {
        imageops::thumbnail(&cropped, max, max)
    }
}

fn decode_heic(path: &Path, max: u32) -> Result<RgbaImage, String> {
    let options = heic_rs::DecodeOptions::default().with_layout(heic_rs::PixelLayout::Rgba8);
    let image = heic_rs::io::decode_file(path, &options).map_err(|error| error.to_string())?;
    let image = RgbaImage::from_raw(image.width, image.height, image.data)
        .ok_or_else(|| "HEIC decoder returned malformed pixels".to_string())?;
    Ok(fit(image, max))
}

fn decode_dng(path: &Path, max: u32) -> Result<RgbaImage, String> {
    let raw = flashraw::FlashRaw::open_path(path).map_err(|error| error.to_string())?;

    let preview = select_preview(&raw, max);
    let image = if let Some(preview) = preview {
        let decoded = raw
            .decode_preview_rgb(preview)
            .map_err(|error| error.to_string())?;
        let mut rgba = Vec::with_capacity(decoded.rgb.len() / 3 * 4);
        for pixel in decoded.rgb.chunks_exact(3) {
            rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]);
        }
        let image = RgbaImage::from_raw(decoded.width, decoded.height, rgba)
            .ok_or_else(|| "DNG preview returned malformed pixels".to_string())?;
        orient(image, preview.orientation)
    } else {
        // No embedded preview: develop the sensor data. This is much slower,
        // but it is the only way to show the picture.
        let frame = raw
            .decode(flashraw::DecodeOptions {
                output: flashraw::OutputFormat::Rgba8,
                ..Default::default()
            })
            .map_err(|error| error.to_string())?;
        let width = frame.width();
        let height = frame.height();
        let data = frame
            .as_u8()
            .ok_or_else(|| "DNG decoder returned a non-RGB frame".to_string())?;
        RgbaImage::from_raw(width, height, data.to_vec())
            .ok_or_else(|| "DNG decoder returned malformed pixels".to_string())?
    };

    Ok(fit(image, max))
}

/// Pick the smallest embedded preview that is still big enough for the
/// requested size. Using a preview avoids developing the sensor data.
fn select_preview<'a>(
    raw: &'a flashraw::FlashRaw<'_>,
    max: u32,
) -> Option<&'a flashraw::PreviewInfo> {
    let previews = raw.previews();
    let mut best_large: Option<usize> = None;
    let mut best_large_dim = u32::MAX;
    let mut largest: Option<usize> = None;
    let mut largest_dim = 0;

    for (index, preview) in previews.iter().enumerate() {
        if !matches!(
            preview.encoding,
            flashraw::PreviewEncoding::Jpeg | flashraw::PreviewEncoding::Rgb8
        ) {
            continue;
        }
        let dimension = preview.width.max(preview.height);
        if dimension >= max && dimension < best_large_dim {
            best_large = Some(index);
            best_large_dim = dimension;
        }
        if dimension > largest_dim {
            largest = Some(index);
            largest_dim = dimension;
        }
    }

    best_large.or(largest).and_then(|index| previews.get(index))
}

fn orient(image: RgbaImage, orientation: flashraw::Orientation) -> RgbaImage {
    let Some(orientation) = image::metadata::Orientation::from_exif(orientation.exif() as u8)
    else {
        return image;
    };
    let mut image = image::DynamicImage::ImageRgba8(image);
    image.apply_orientation(orientation);
    image.into_rgba8()
}

fn fit(image: RgbaImage, max: u32) -> RgbaImage {
    let (width, height) = image.dimensions();
    if width <= max && height <= max {
        return image;
    }
    let scale = (max as f32 / width.max(1) as f32)
        .min(max as f32 / height.max(1) as f32)
        .min(1.0);
    let target_width = ((width as f32 * scale).round() as u32).max(1);
    let target_height = ((height as f32 * scale).round() as u32).max(1);
    imageops::thumbnail(&image, target_width, target_height)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_preview_formats_are_detected() {
        assert!(preview_needs_custom_decode(Path::new("a.heic")));
        assert!(preview_needs_custom_decode(Path::new("a.HEIF")));
        assert!(preview_needs_custom_decode(Path::new("a.dng")));
        assert!(!preview_needs_custom_decode(Path::new("a.jpg")));
        assert!(!preview_needs_custom_decode(Path::new("a.mp4")));
    }

    #[test]
    fn thumbnails_are_square() {
        let image = RgbaImage::new(400, 200);
        let thumbnail = square(image, 64);
        assert_eq!(thumbnail.dimensions(), (64, 64));

        let image = RgbaImage::new(80, 120);
        let thumbnail = square(image, 256);
        assert_eq!(thumbnail.dimensions(), (80, 80));
    }

    #[test]
    fn scaled_jpeg_decode_preserves_colors() {
        use image::{ImageFormat, Rgba};

        let path = std::env::temp_dir().join(format!(
            "image-viewer-color-test-{}.jpg",
            std::process::id()
        ));
        // A single cool color: skipping the YCbCr->RGB conversion turns this
        // into a warm, reddish pixel, which is exactly what thumbnails used
        // to show. (Mixed hues can average back out, so keep it uniform.)
        let source = RgbaImage::from_fn(64, 64, |_, _| Rgba([40, 120, 210, 255]));
        DynamicImage::ImageRgba8(source)
            .save_with_format(&path, ImageFormat::Jpeg)
            .expect("write test jpeg");

        let scaled = decode_jpeg_scaled(&path, 64, FitMode::Fit).expect("scaled jpeg decode");
        let reference = decode_standard_dynamic(&path)
            .expect("reference decode")
            .into_rgba8();
        let _ = fs::remove_file(&path);

        assert_eq!(scaled.dimensions(), reference.dimensions());

        let pixels = (scaled.width() * scaled.height()) as f64;
        let mut scaled_mean = [0.0f64; 3];
        let mut reference_mean = [0.0f64; 3];
        for (scaled, reference) in scaled.pixels().zip(reference.pixels()) {
            for channel in 0..3 {
                scaled_mean[channel] += scaled.0[channel] as f64;
                reference_mean[channel] += reference.0[channel] as f64;
            }
        }

        // A missing YCbCr->RGB conversion moves these means far apart, while
        // the decoded image only differs from the source by JPEG lossiness.
        for channel in 0..3 {
            let difference =
                (scaled_mean[channel] / pixels - reference_mean[channel] / pixels).abs();
            assert!(
                difference < 12.0,
                "channel {channel} drifted by {difference:.1}"
            );
        }
    }

    #[test]
    fn reads_exif_orientation_from_jpeg_header() {
        let mut tiff = Vec::new();
        // Little-endian TIFF header pointing at IFD0 immediately after it.
        tiff.extend_from_slice(b"II");
        tiff.extend_from_slice(&42u16.to_le_bytes());
        tiff.extend_from_slice(&8u32.to_le_bytes());
        // One entry: orientation (0x0112), type SHORT (3), count 1, value 6.
        tiff.extend_from_slice(&1u16.to_le_bytes());
        tiff.extend_from_slice(&0x0112u16.to_le_bytes());
        tiff.extend_from_slice(&3u16.to_le_bytes());
        tiff.extend_from_slice(&1u32.to_le_bytes());
        tiff.extend_from_slice(&6u16.to_le_bytes());
        tiff.extend_from_slice(&0u16.to_le_bytes());
        // No next IFD.
        tiff.extend_from_slice(&0u32.to_le_bytes());

        let payload_length = (6 + tiff.len()) as u16;
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        jpeg.extend_from_slice(&(payload_length + 2).to_be_bytes());
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend_from_slice(&tiff);

        assert_eq!(
            read_jpeg_orientation(&mut jpeg.as_slice()),
            Some(Orientation::Rotate90)
        );
    }

    #[test]
    fn jpeg_scale_selection_respects_target() {
        // A 6000x4000 photo can use the 1/8 scale for 256px thumbnails.
        assert_eq!(choose_jpeg_divisor(4000, 256), 8);
        // A 1200x800 photo needs 1/2 to keep the short edge above 256.
        assert_eq!(choose_jpeg_divisor(800, 256), 2);
        // Never ask for a larger image than the source.
        assert_eq!(choose_jpeg_divisor(200, 2048), 1);
        // Previews use the long edge, so a 6000x4000 photo is decoded at 1/2.
        assert_eq!(choose_jpeg_divisor(6000, 2048), 2);
    }
}
