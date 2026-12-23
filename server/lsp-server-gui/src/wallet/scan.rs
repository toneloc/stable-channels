//! Reads QR codes from a picture.

use std::io::{Cursor, Read};
use std::path::Path;

use image::imageops::{resize, thumbnail, FilterType};
use image::{DynamicImage, GrayAlphaImage, GrayImage, ImageReader, Luma, RgbaImage};

/// A larger file is not read.
const MOST_BYTES: u64 = 20 * 1024 * 1024;
/// A larger picture would take too much memory.
const MOST_PIXELS: u64 = 50_000_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ScanError {
	TooLarge,
	NotAPicture,
	NoCode,
	NothingCopied,
}

impl std::fmt::Display for ScanError {
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		f.write_str(match self {
			Self::TooLarge => "This picture is too large. Choose one under 20 MB.",
			Self::NotAPicture => "Could not read the selected image. Choose a PNG or JPEG.",
			Self::NoCode => "No QR code was found in that image.",
			Self::NothingCopied => "There is nothing to paste.",
		})
	}
}

/// Blocks.
pub fn read_file(path: &Path) -> Result<Vec<String>, ScanError> {
	let about = std::fs::metadata(path).map_err(|_| ScanError::NotAPicture)?;
	if !about.is_file() {
		return Err(ScanError::NotAPicture);
	}
	let mut bytes = Vec::new();
	let file = std::fs::File::open(path).map_err(|_| ScanError::NotAPicture)?;
	file.take(MOST_BYTES + 1).read_to_end(&mut bytes).map_err(|_| ScanError::NotAPicture)?;
	read(&bytes)
}

/// The texts of all codes in a PNG or JPEG. Blocks.
pub fn read(bytes: &[u8]) -> Result<Vec<String>, ScanError> {
	if bytes.len() as u64 > MOST_BYTES {
		return Err(ScanError::TooLarge);
	}
	let open = || ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(|_| ScanError::NotAPicture);
	let (width, height) = open()?.into_dimensions().map_err(|_| ScanError::NotAPicture)?;
	fits(width, height)?;
	find(open()?.decode().map_err(|_| ScanError::NotAPicture)?)
}

/// The same for bare pixels: red, green, blue and alpha. Blocks.
pub fn read_pixels(width: u32, height: u32, rgba: Vec<u8>) -> Result<Vec<String>, ScanError> {
	fits(width, height)?;
	find(RgbaImage::from_raw(width, height, rgba).ok_or(ScanError::NotAPicture)?.into())
}

fn fits(width: u32, height: u32) -> Result<(), ScanError> {
	if u64::from(width) * u64::from(height) > MOST_PIXELS {
		return Err(ScanError::TooLarge);
	}
	Ok(())
}

fn find(picture: DynamicImage) -> Result<Vec<String>, ScanError> {
	let picture = on_white(&picture.into_luma_alpha8());
	let (width, height) = picture.dimensions();
	let found = codes(&picture);
	if !found.is_empty() {
		return Ok(found);
	}
	// The reader misses codes that are very small or very large.
	let longest = width.max(height);
	let other = match longest {
		1..=500 => Some(resize(&picture, width * 4, height * 4, FilterType::Nearest)),
		1_200.. => {
			let part = |side: u32| (u64::from(side) * 1_000 / u64::from(longest)).max(1) as u32;
			Some(thumbnail(&picture, part(width), part(height)))
		},
		_ => None,
	};
	let found = other.map(|picture| codes(&picture)).unwrap_or_default();
	if found.is_empty() {
		return Err(ScanError::NoCode);
	}
	Ok(found)
}

/// Clear pixels count as white, whatever colour is behind them.
fn on_white(picture: &GrayAlphaImage) -> GrayImage {
	GrayImage::from_fn(picture.width(), picture.height(), |x, y| {
		let [gray, alpha] = picture.get_pixel(x, y).0.map(u32::from);
		Luma([((gray * alpha + 255 * (255 - alpha)) / 255) as u8])
	})
}

fn codes(picture: &GrayImage) -> Vec<String> {
	let (width, height) = picture.dimensions();
	// Dark on light first, then light on dark.
	for flip in [0, 255] {
		let mut prepared = rqrr::PreparedImage::prepare_from_greyscale(width as usize, height as usize, |x, y| {
			picture.get_pixel(x as u32, y as u32).0[0] ^ flip
		});
		let found: Vec<_> = prepared.detect_grids().iter().filter_map(|code| Some(code.decode().ok()?.1)).collect();
		if !found.is_empty() {
			return found;
		}
	}
	Vec::new()
}

#[cfg(test)]
mod tests {
	use image::{DynamicImage, GrayImage, ImageFormat, Luma, Rgba, RgbaImage};
	use qrcode::{Color, QrCode};

	use super::*;

	const ADDRESS: &str = "bitcoin:bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4?amount=0.001";

	/// Each dark or light square is `scale` pixels wide.
	fn code(text: &str, scale: u32) -> GrayImage {
		let code = QrCode::new(text).unwrap();
		let (width, colors) = (code.width() as u32, code.to_colors());
		GrayImage::from_fn((width + 8) * scale, (width + 8) * scale, |x, y| {
			let (x, y) = ((x / scale).wrapping_sub(4), (y / scale).wrapping_sub(4));
			let dark = x < width && y < width && colors[(y * width + x) as usize] == Color::Dark;
			Luma([if dark { 0 } else { 255 }])
		})
	}

	fn bytes(picture: impl Into<DynamicImage>, format: ImageFormat) -> Vec<u8> {
		let mut bytes = std::io::Cursor::new(Vec::new());
		picture.into().write_to(&mut bytes, format).unwrap();
		bytes.into_inner()
	}

	fn png(picture: impl Into<DynamicImage>) -> Vec<u8> {
		bytes(picture, ImageFormat::Png)
	}

	#[test]
	fn a_code_reads_back_from_png_and_jpeg() {
		let found = Ok(vec![ADDRESS.to_string()]);
		assert_eq!(read(&png(code(ADDRESS, 6))), found);
		assert_eq!(read(&bytes(code(ADDRESS, 6), ImageFormat::Jpeg)), found);
		let invoice = format!("LNBC{}", "1QPZRY9X8".repeat(60));
		assert_eq!(read(&png(code(&invoice, 4))), Ok(vec![invoice]));
	}

	#[test]
	fn tiny_large_and_inverted_codes_are_read() {
		let found = Ok(vec![ADDRESS.to_string()]);
		assert_eq!(read(&png(code(ADDRESS, 1))), found, "one pixel a square");
		assert_eq!(read(&png(code(ADDRESS, 60))), found, "a large photo");
		let mut inverted = code(ADDRESS, 6);
		image::imageops::invert(&mut inverted);
		assert_eq!(read(&png(inverted)), found, "light on dark");
	}

	#[test]
	fn a_code_on_a_transparent_background_is_read() {
		let code = code(ADDRESS, 6);
		let clear = RgbaImage::from_fn(code.width(), code.height(), |x, y| {
			Rgba([0, 0, 0, 255 - code.get_pixel(x, y).0[0]])
		});
		assert_eq!(read(&png(clear.clone())), Ok(vec![ADDRESS.to_string()]));
		// The clipboard hands over bare pixels.
		let (width, height) = clear.dimensions();
		assert_eq!(read_pixels(width, height, clear.into_raw()), Ok(vec![ADDRESS.to_string()]));
		assert_eq!(read_pixels(100, 100, vec![0; 7]), Err(ScanError::NotAPicture));
	}

	#[test]
	fn a_tilted_photo_is_read() {
		let straight = code(ADDRESS, 8);
		let (middle, (sin, cos)) = (straight.width() as f64 / 2.0, 0.2_f64.sin_cos());
		let tilted = GrayImage::from_fn(700, 600, |x, y| {
			let (x, y) = (f64::from(x) - 350.0, f64::from(y) - 300.0);
			let (x, y) = (x * cos + y * sin + middle, y * cos - x * sin + middle);
			let inside = x >= 0.0 && y >= 0.0 && x < middle * 2.0 && y < middle * 2.0;
			// A grey, unevenly lit print.
			Luma([if inside { 40 + (straight.get_pixel(x as u32, y as u32).0[0] / 2) + (x / 12.0) as u8 } else { 150 }])
		});
		assert_eq!(read(&bytes(tilted, ImageFormat::Jpeg)), Ok(vec![ADDRESS.to_string()]));
	}

	#[test]
	fn every_code_in_the_picture_is_returned() {
		let (one, two) = (code("https://example.com", 5), code(ADDRESS, 5));
		let mut both = GrayImage::from_pixel(one.width() + two.width(), two.height(), Luma([255]));
		image::imageops::replace(&mut both, &one, 0, 0);
		image::imageops::replace(&mut both, &two, i64::from(one.width()), 0);
		let mut found = read(&png(both)).unwrap();
		found.sort();
		assert_eq!(found, [ADDRESS, "https://example.com"]);
	}

	#[test]
	fn other_pictures_and_files_are_told_apart() {
		assert_eq!(read(&png(GrayImage::from_pixel(300, 300, Luma([200])))), Err(ScanError::NoCode));
		assert_eq!(read(b"%PDF-1.7 not a picture"), Err(ScanError::NotAPicture));
		assert_eq!(read(b""), Err(ScanError::NotAPicture));
		let whole = png(code(ADDRESS, 6));
		assert_eq!(read(&whole[..whole.len() / 2]), Err(ScanError::NotAPicture), "a file cut short");
	}

	#[test]
	fn too_large_is_refused_before_it_is_opened() {
		// A small file that says it is 60,000 pixels wide and high.
		let mut huge = png(GrayImage::new(8, 8));
		huge[16..24].copy_from_slice(&[0, 0, 0xea, 0x60, 0, 0, 0xea, 0x60]);
		let sum = crc(&huge[12..29]);
		huge[29..33].copy_from_slice(&sum.to_be_bytes());
		assert_eq!(read(&huge), Err(ScanError::TooLarge));

		let folder = tempfile::tempdir().unwrap();
		let path = folder.path().join("large.png");
		std::fs::File::create(&path).unwrap().set_len(MOST_BYTES + 1).unwrap();
		assert_eq!(read_file(&path), Err(ScanError::TooLarge));
		assert_eq!(read_file(folder.path()), Err(ScanError::NotAPicture), "a folder");
		assert_eq!(read_file(&folder.path().join("gone.png")), Err(ScanError::NotAPicture));
		std::fs::write(&path, png(code(ADDRESS, 6))).unwrap();
		assert_eq!(read_file(&path), Ok(vec![ADDRESS.to_string()]));
	}

	fn crc(bytes: &[u8]) -> u32 {
		!bytes.iter().fold(!0_u32, |sum, byte| {
			(0..8).fold(sum ^ u32::from(*byte), |sum, _| if sum & 1 == 1 { (sum >> 1) ^ 0xedb8_8320 } else { sum >> 1 })
		})
	}
}
