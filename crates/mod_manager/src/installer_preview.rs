//! Bounded inert previews of package members: installer `info.xml`, artwork, text and hex.

use crate::error::{Error, Result};
use crate::fs::relative_path;
use crate::op::CancelToken;
use crate::package::Package;
use crate::text::fold;
use image::imageops::FilterType;
use image::{ImageDecoder, ImageFormat, ImageReader, RgbImage};
use std::collections::BTreeMap;
use std::io::{Cursor, Read};

const INFO_LIMIT: u64 = 2 * 1024 * 1024;
const IMAGE_LIMIT: u64 = 8 * 1024 * 1024;
const MEGAPIXEL_LIMIT: u64 = 16_000_000;
const THUMBNAIL_SIDE: u32 = 1024;
const TEXT_READ: u64 = 65536;
const TEXT_CHARACTERS: usize = 32768;
const HEX_BYTES: usize = 4096;

#[derive(Debug, Clone, PartialEq)]
pub enum PreviewKind {
    Text,
    Hex,
    Image,
}

#[derive(Debug, Clone)]
pub struct Preview {
    pub source: String,
    pub bytes: usize,
    pub kind: PreviewKind,
    pub text: String,
    pub pixels: Option<RgbImage>,
    pub truncated: bool,
}

fn read_member(
    package: &Package,
    source: &str,
    limit: u64,
    cancel: &CancelToken,
    message: &str,
) -> Result<Vec<u8>> {
    cancel.check()?;
    let bytes = package.read_with(source, cancel, |stream| {
        let mut data = Vec::new();
        stream.take(limit + 1).read_to_end(&mut data)?;
        Ok(data)
    })?;
    if bytes.len() as u64 > limit {
        return Err(Error::invalid(message));
    }
    Ok(bytes)
}

/// Strict `utf-16` (BOM required here) or `utf-8-sig`; with `last` false a trailing partial
/// character is dropped like Python's incremental decoder. `None` on undecodable bytes.
fn decode_text(data: &[u8], last: bool) -> Option<String> {
    if data.starts_with(&[0xff, 0xfe]) || data.starts_with(&[0xfe, 0xff]) {
        let big = data[0] == 0xfe;
        let mut body = &data[2..];
        if body.len() % 2 == 1 {
            if last {
                return None;
            }
            body = &body[..body.len() - 1];
        }
        let units: Vec<u16> = body
            .chunks_exact(2)
            .map(|pair| {
                if big {
                    u16::from_be_bytes([pair[0], pair[1]])
                } else {
                    u16::from_le_bytes([pair[0], pair[1]])
                }
            })
            .collect();
        let mut text = String::new();
        let mut decoded = char::decode_utf16(units.iter().copied()).peekable();
        while let Some(item) = decoded.next() {
            match item {
                Ok(c) => text.push(c),
                Err(_) if !last && decoded.peek().is_none() => {}
                Err(_) => return None,
            }
        }
        return Some(text);
    }
    let body = data.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(data);
    match std::str::from_utf8(body) {
        Ok(text) => Some(text.to_owned()),
        Err(error) if error.error_len().is_none() && !last => {
            Some(String::from_utf8_lossy(&body[..error.valid_up_to()]).into_owned())
        }
        Err(_) => None,
    }
}

pub fn metadata(package: &Package, cancel: &CancelToken) -> Result<BTreeMap<String, String>> {
    let source = format!("{}fomod/info.xml", package.prefix);
    let key = fold(&source);
    if !package.files().contains_key(&key) {
        return Ok(BTreeMap::new());
    }
    if package.sizes()[&key] > INFO_LIMIT {
        return Err(Error::invalid("Installer info.xml exceeds 2 MiB."));
    }
    let bytes = read_member(
        package,
        &source,
        INFO_LIMIT,
        cancel,
        "Installer info.xml grew beyond 2 MiB.",
    )?;
    let text = decode_text(&bytes, true).ok_or_else(invalid_xml)?;
    let upper = text.to_uppercase();
    let declaration = upper.split("<!").skip(1).any(|v| {
        let v = v.trim_start();
        v.starts_with("DOCTYPE") || v.starts_with("ENTITY")
    });
    if text.contains('\0') || declaration {
        return Err(Error::invalid(
            "Installer info.xml cannot contain DTD/entity declarations or nulls.",
        ));
    }
    let document = roxmltree::Document::parse(&text).map_err(|_| invalid_xml())?;
    let root = document.root_element();
    if root.tag_name().namespace().is_some() || root.tag_name().name() != "fomod" {
        return Err(Error::invalid("Installer info.xml has an unsupported root."));
    }
    let mut result = BTreeMap::new();
    let mut stack = vec![(root, 0usize)];
    let mut count = 0;
    while let Some((node, depth)) = stack.pop() {
        cancel.check()?;
        count += 1;
        if depth > 40 || count > 30_000 {
            return Err(Error::invalid(
                "Installer info.xml exceeds its element/depth limits.",
            ));
        }
        let tag = node.tag_name();
        if tag.namespace().is_none()
            && ["Name", "Author", "Version", "Id", "Website", "Description"].contains(&tag.name())
        {
            let tag = tag.name().to_owned();
            let text = node.text().unwrap_or_default();
            let limit = if tag == "Description" { 65536 } else { 4096 };
            if result.contains_key(&tag)
                || node.children().any(|c| c.is_element())
                || text.chars().count() > limit
            {
                return Err(Error::invalid(
                    "Installer info.xml fields must be unique bounded plain text.",
                ));
            }
            result.insert(tag, text.trim().to_string());
        }
        stack.extend(node.children().filter(|c| c.is_element()).map(|c| (c, depth + 1)));
    }
    Ok(result)
}

fn invalid_xml() -> Error {
    Error::invalid("Installer info.xml is invalid UTF-8/BOM-marked UTF-16 XML.")
}

/// Installer artwork at `prefix + source`, decoded within the 8 MiB / 16 megapixel bounds.
pub fn image(package: &Package, source: &str, cancel: &CancelToken) -> Result<RgbImage> {
    image_member(
        package,
        &format!("{}{}", package.prefix, relative_path(source, false)?),
        cancel,
    )
}

fn image_member(package: &Package, source: &str, cancel: &CancelToken) -> Result<RgbImage> {
    match package.sizes().get(&fold(source)) {
        Some(size) if *size <= IMAGE_LIMIT => {}
        _ => {
            return Err(Error::invalid(
                "Installer artwork must be an existing package member within 8 MiB.",
            ));
        }
    }
    let bytes = read_member(
        package,
        source,
        IMAGE_LIMIT,
        cancel,
        "Installer artwork grew beyond its 8 MiB limit.",
    )?;
    let result = decode_image(&bytes)?;
    cancel.check()?;
    Ok(result)
}

/// First frame as RGB, shrunk to fit 1024x1024.
pub fn decode_image(bytes: &[u8]) -> Result<RgbImage> {
    let unsafe_image = |detail: String| {
        Error::invalid(format!("Installer artwork could not be safely decoded: {detail}"))
    };
    let reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .map_err(|e| unsafe_image(e.to_string()))?;
    let format = reader.format();
    let decoder = reader.into_decoder().map_err(|e| unsafe_image(e.to_string()))?;
    let (width, height) = decoder.dimensions();
    if !matches!(
        format,
        Some(
            ImageFormat::Png
                | ImageFormat::Jpeg
                | ImageFormat::Bmp
                | ImageFormat::Gif
                | ImageFormat::WebP
                | ImageFormat::Dds
        )
    ) || (width as u64).saturating_mul(height as u64) > MEGAPIXEL_LIMIT
    {
        return Err(unsafe_image(
            "Artwork supports PNG/JPEG/BMP/GIF/WebP/DDS first frames within 16 megapixels."
                .into(),
        ));
    }
    let decoded = image::DynamicImage::from_decoder(decoder)
        .map_err(|e| unsafe_image(e.to_string()))?;
    Ok(thumbnail(decoded.to_rgb8()))
}

/// PIL `thumbnail((1024, 1024))`: shrink keeping the aspect ratio, never enlarge.
pub fn thumbnail(image: RgbImage) -> RgbImage {
    let (width, height) = image.dimensions();
    if width <= THUMBNAIL_SIDE && height <= THUMBNAIL_SIDE {
        return image;
    }
    let scale = (THUMBNAIL_SIDE as f64 / width as f64).min(THUMBNAIL_SIDE as f64 / height as f64);
    let scaled = |side: u32| ((side as f64 * scale).round() as u32).max(1);
    image::imageops::resize(&image, scaled(width), scaled(height), FilterType::CatmullRom)
}

/// Inert preview of one package member: artwork, bounded text, or a hex dump.
pub fn package_preview(package: &Package, source: &str, cancel: &CancelToken) -> Result<Preview> {
    let source = relative_path(source, false)?;
    let key = fold(&source);
    if !package.files().contains_key(&key) {
        return Err(Error::invalid("Select an existing package file to preview."));
    }
    package.validate_sources(std::slice::from_ref(&source), cancel)?;
    let size = package.sizes()[&key] as usize;
    let extension = std::path::Path::new(&source)
        .extension()
        .map(|v| fold(&v.to_string_lossy()));
    if matches!(
        extension.as_deref(),
        Some("png" | "jpg" | "jpeg" | "bmp" | "gif" | "webp" | "dds")
    ) {
        let pixels = image_member(package, &source, cancel)?;
        package.validate_sources(std::slice::from_ref(&source), cancel)?;
        return Ok(Preview {
            source,
            bytes: size,
            kind: PreviewKind::Image,
            text: String::new(),
            pixels: Some(pixels),
            truncated: false,
        });
    }
    if size as u64 > IMAGE_LIMIT {
        return Err(Error::invalid(
            "Inert previews accept members up to 8 MiB; larger files remain unopened.",
        ));
    }
    cancel.check()?;
    let data = package.read_with(&source, cancel, |stream| {
        let mut data = Vec::new();
        stream.take(TEXT_READ).read_to_end(&mut data)?;
        Ok(data)
    })?;
    cancel.check()?;
    package.validate_sources(std::slice::from_ref(&source), cancel)?;
    Ok(preview_text(&source, size, &data))
}

/// Text (control characters demote to hex) or a hex dump of a member's first bytes.
pub fn preview_text(source: &str, size: usize, data: &[u8]) -> Preview {
    let text = decode_text(data, size <= data.len())
        .filter(|text| !text.chars().any(|c| c < ' ' && !"\t\n\r".contains(c)))
        .unwrap_or_default();
    if !text.is_empty() || data.is_empty() {
        return Preview {
            source: source.into(),
            bytes: size,
            kind: PreviewKind::Text,
            truncated: size > data.len() || text.chars().count() > TEXT_CHARACTERS,
            text: text.chars().take(TEXT_CHARACTERS).collect(),
            pixels: None,
        };
    }
    let lines: Vec<_> = data[..data.len().min(HEX_BYTES)]
        .chunks(16)
        .enumerate()
        .map(|(i, chunk)| {
            let bytes: Vec<_> = chunk.iter().map(|b| format!("{b:02x}")).collect();
            format!("{:08x}  {}", i * 16, bytes.join(" "))
        })
        .collect();
    Preview {
        source: source.into(),
        bytes: size,
        kind: PreviewKind::Hex,
        text: lines.join("\n"),
        pixels: None,
        truncated: size > HEX_BYTES,
    }
}
