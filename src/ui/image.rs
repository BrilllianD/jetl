//! Half-block image cells for the image tab: a decoded picture becomes ratatui lines.
//! Pixel colours are content, not UI chrome, so they take the 256-colour fallback
//! like terminal cells do.

use std::io::Cursor;

use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

use crate::config::color::to_ansi256;

/// Largest accepted width or height in pixels.
const MAX_SIDE: u32 = 16384;
/// Decoder allocation cap in bytes.
const MAX_ALLOC: u64 = 256 * 1024 * 1024;

/// A decoded picture, always 8-bit RGBA.
#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    rgba: ::image::RgbaImage,
}

impl Image {
    pub fn width(&self) -> u32 {
        self.rgba.width()
    }

    pub fn height(&self) -> u32 {
        self.rgba.height()
    }

    /// `None` when a side is 0 or `rgba` is not `width * height * 4` bytes.
    #[cfg(test)]
    pub fn from_rgba(width: u32, height: u32, rgba: Vec<u8>) -> Option<Image> {
        if width == 0 || height == 0 {
            return None;
        }
        let px = u64::from(width).checked_mul(u64::from(height))?.checked_mul(4)?;
        let expected = usize::try_from(px).ok()?;
        if rgba.len() != expected {
            return None;
        }
        ::image::RgbaImage::from_raw(width, height, rgba).map(|rgba| Image { rgba })
    }
}

/// Whether the 8-bit RGBA copy of a `w` x `h` picture stays under the allocation cap.
/// The decoder limit covers only the decoder's own buffer, not `into_rgba8()`.
fn rgba_fits(w: u32, h: u32) -> bool {
    u64::from(w) * u64::from(h) * 4 <= MAX_ALLOC
}

/// A reader over `bytes` with its format guessed from the magic bytes.
fn reader(bytes: &[u8]) -> Result<::image::ImageReader<Cursor<&[u8]>>, String> {
    ::image::ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(|e| e.to_string())
}

/// Decode a PNG, JPEG or GIF (first frame) by its magic bytes. Other formats are refused
/// even if a decoder for them gets compiled in, and the header's size is checked against
/// the RGBA cap before any pixel is decoded.
pub fn decode(bytes: &[u8]) -> Result<Image, String> {
    use ::image::ImageFormat;
    let probe = reader(bytes)?;
    if !matches!(probe.format(), Some(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif)) {
        return Err("not a PNG, JPEG or GIF image".to_string());
    }
    let (w, h) = probe.into_dimensions().map_err(|e| e.to_string())?;
    if w > MAX_SIDE || h > MAX_SIDE || !rgba_fits(w, h) {
        return Err(format!("image {w}x{h} is too large"));
    }
    let mut reader = reader(bytes)?;
    let mut limits = ::image::Limits::default();
    limits.max_image_width = Some(MAX_SIDE);
    limits.max_image_height = Some(MAX_SIDE);
    limits.max_alloc = Some(MAX_ALLOC);
    reader.limits(limits);
    let rgba = reader.decode().map_err(|e| e.to_string())?.into_rgba8();
    Ok(Image { rgba })
}

/// Size the picture takes in a `cols` x `2*rows` pixel box: aspect kept, never upscaled.
fn fit(w: u32, h: u32, cols: u16, rows: u16) -> Option<(u32, u32)> {
    if cols == 0 || rows == 0 {
        return None;
    }
    let (bw, bh) = (u64::from(cols), 2 * u64::from(rows));
    let (w, h) = (u64::from(w), u64::from(h));
    let (tw, th) = if w <= bw && h <= bh {
        (w, h)
    } else if h * bw >= w * bh {
        ((w * bh / h).max(1), bh)
    } else {
        (bw, (h * bw / w).max(1))
    };
    Some((tw as u32, th as u32))
}

/// `None` when the pixel is mostly transparent.
fn pixel_color(p: ::image::Rgba<u8>, ansi256: bool) -> Option<Color> {
    let [r, g, b, a] = p.0;
    if a < 128 {
        return None;
    }
    let c = Color::Rgb(r, g, b);
    Some(if ansi256 { to_ansi256(c) } else { c })
}

/// Half-block lines: line `i` shows pixel rows `2i` (top) and `2i+1` (bottom).
/// Left and top aligned; the caller centres.
pub fn cells(img: &Image, cols: u16, rows: u16, ansi256: bool) -> Vec<Line<'static>> {
    let Some((tw, th)) = fit(img.width(), img.height(), cols, rows) else {
        return Vec::new();
    };
    let scaled;
    let px = if (tw, th) == (img.width(), img.height()) {
        &img.rgba
    } else {
        scaled = ::image::imageops::resize(&img.rgba, tw, th, ::image::imageops::FilterType::Triangle);
        &scaled
    };
    (0..th.div_ceil(2))
        .map(|i| {
            let spans: Vec<Span<'static>> = (0..tw)
                .map(|x| {
                    let top = pixel_color(*px.get_pixel(x, 2 * i), ansi256);
                    let bottom = if 2 * i + 1 < th { pixel_color(*px.get_pixel(x, 2 * i + 1), ansi256) } else { None };
                    match (top, bottom) {
                        (Some(t), Some(b)) => Span::styled("▀", Style::default().fg(t).bg(b)),
                        (Some(t), None) => Span::styled("▀", Style::default().fg(t)),
                        (None, Some(b)) => Span::styled("▄", Style::default().fg(b)),
                        (None, None) => Span::styled(" ", Style::default()),
                    }
                })
                .collect();
            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use ::image::ImageFormat;

    use super::*;

    fn encode(img: &::image::RgbaImage, f: ImageFormat) -> Vec<u8> {
        let mut buf = Vec::new();
        img.write_to(&mut Cursor::new(&mut buf), f).unwrap();
        buf
    }

    #[test]
    fn decode_refuses_formats_outside_the_allowlist() {
        let mut bmp = b"BM".to_vec();
        bmp.resize(64, 0);
        assert_eq!(decode(&bmp), Err("not a PNG, JPEG or GIF image".to_string()));
    }

    #[test]
    fn from_rgba_checks_length() {
        let i = Image::from_rgba(2, 2, vec![0; 16]).unwrap();
        assert_eq!((i.width(), i.height()), (2, 2));
        assert!(Image::from_rgba(2, 2, vec![0; 15]).is_none());
        assert!(Image::from_rgba(2, 2, vec![0; 17]).is_none());
        assert!(Image::from_rgba(0, 1, vec![]).is_none());
        assert!(Image::from_rgba(u32::MAX, u32::MAX, vec![]).is_none(), "overflow is None, not a panic");
    }

    #[test]
    fn decode_png_and_gif_round_trip() {
        let px: Vec<u8> = (0..16).map(|n| n * 10).collect();
        let src = ::image::RgbaImage::from_raw(2, 2, px.clone()).unwrap();
        let png = decode(&encode(&src, ImageFormat::Png)).unwrap();
        assert_eq!((png.width(), png.height()), (2, 2));
        assert_eq!(png.rgba.as_raw(), &px);
        let gif = decode(&encode(&src, ImageFormat::Gif)).unwrap();
        assert_eq!((gif.width(), gif.height()), (2, 2));
    }

    #[test]
    fn decode_jpeg_size() {
        let rgb = ::image::RgbImage::from_raw(2, 2, vec![200; 12]).unwrap();
        let mut buf = Vec::new();
        rgb.write_to(&mut Cursor::new(&mut buf), ImageFormat::Jpeg).unwrap();
        let i = decode(&buf).unwrap();
        assert_eq!((i.width(), i.height()), (2, 2));
    }

    #[test]
    fn decode_refuses_text() {
        assert!(decode(b"fn main() {}\n").is_err());
        assert!(decode(b"").is_err());
    }

    #[test]
    fn decode_refuses_oversized() {
        let src = ::image::RgbaImage::new(20000, 1);
        assert!(decode(&encode(&src, ImageFormat::Png)).is_err());
    }

    #[test]
    fn rgba_fits_boundary() {
        assert!(rgba_fits(8192, 8192));
        assert!(!rgba_fits(8192, 8193));
        assert!(rgba_fits(16384, 4096));
        assert!(!rgba_fits(16384, 16384));
    }

    #[test]
    fn decode_refuses_rgba_over_cap() {
        // Grey 12000x12000 is 144 MB (fits the decoder cap); its RGBA copy is 576 MB.
        let src = ::image::GrayImage::new(12000, 12000);
        let mut buf = Vec::new();
        src.write_to(&mut Cursor::new(&mut buf), ImageFormat::Png).unwrap();
        assert_eq!(decode(&buf), Err("image 12000x12000 is too large".to_string()));
    }

    fn img(w: u32, h: u32, px: &[[u8; 4]]) -> Image {
        Image::from_rgba(w, h, px.concat()).unwrap()
    }

    fn solid(w: u32, h: u32, px: [u8; 4]) -> Image {
        img(w, h, &vec![px; (w * h) as usize])
    }

    #[test]
    fn small_image_keeps_its_size() {
        let i = Image::from_rgba(3, 5, vec![255; 3 * 5 * 4]).unwrap();
        let lines = cells(&i, 10, 10, false);
        assert_eq!(lines.len(), 3);
        assert!(lines.iter().all(|l| l.spans.len() == 3));
    }

    fn cell<'a>(line: &'a Line<'static>, i: usize) -> (&'a str, Option<Color>, Option<Color>) {
        let s = &line.spans[i];
        (s.content.as_ref(), s.style.fg, s.style.bg)
    }

    fn four() -> Image {
        img(2, 2, &[[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255], [0, 0, 0, 0]])
    }

    #[test]
    fn two_by_two_truecolor() {
        let lines = cells(&four(), 10, 10, false);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].spans.len(), 2);
        assert_eq!(cell(&lines[0], 0), ("▀", Some(Color::Rgb(255, 0, 0)), Some(Color::Rgb(0, 0, 255))));
        assert_eq!(cell(&lines[0], 1), ("▀", Some(Color::Rgb(0, 255, 0)), None));
    }

    #[test]
    fn two_by_two_ansi256() {
        let lines = cells(&four(), 10, 10, true);
        assert_eq!(cell(&lines[0], 0), ("▀", Some(Color::Indexed(196)), Some(Color::Indexed(21))));
        assert_eq!(cell(&lines[0], 1), ("▀", Some(Color::Indexed(46)), None));
    }

    #[test]
    fn bottom_only_and_empty_cells() {
        let i = img(2, 2, &[[0, 0, 0, 0], [0, 0, 0, 0], [255, 255, 255, 255], [0, 0, 0, 127]]);
        let lines = cells(&i, 10, 10, false);
        assert_eq!(cell(&lines[0], 0), ("▄", Some(Color::Rgb(255, 255, 255)), None));
        assert_eq!(cell(&lines[0], 1), (" ", None, None));
        let lines = cells(&i, 10, 10, true);
        assert_eq!(cell(&lines[0], 0), ("▄", Some(Color::Indexed(231)), None));
    }

    #[test]
    fn alpha_128_is_opaque() {
        let i = img(1, 2, &[[10, 20, 30, 128], [40, 50, 60, 128]]);
        let lines = cells(&i, 10, 10, false);
        assert_eq!(cell(&lines[0], 0), ("▀", Some(Color::Rgb(10, 20, 30)), Some(Color::Rgb(40, 50, 60))));
    }

    #[test]
    fn odd_height_last_row() {
        let lines = cells(&solid(1, 3, [255, 0, 0, 255]), 10, 10, false);
        assert_eq!(lines.len(), 2);
        assert_eq!(cell(&lines[1], 0), ("▀", Some(Color::Rgb(255, 0, 0)), None));
    }

    #[test]
    fn fit_numbers() {
        let lines = cells(&solid(4, 8, [9, 99, 199, 255]), 10, 2, false);
        assert_eq!(lines.len(), 2);
        assert!(lines.iter().all(|l| l.spans.len() == 2));
        let lines = cells(&solid(8, 2, [9, 99, 199, 255]), 4, 10, false);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].spans.len(), 4);
        assert!(lines[0].spans.iter().all(|s| s.style.bg.is_none()));
        assert!(cells(&solid(4, 4, [9, 99, 199, 255]), 0, 5, false).is_empty());
        assert!(cells(&solid(4, 4, [9, 99, 199, 255]), 5, 0, false).is_empty());
        let lines = cells(&solid(1000, 1, [9, 99, 199, 255]), 3, 3, false);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].spans.len(), 3);
    }
}
