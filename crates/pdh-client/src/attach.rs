//! Images attached to a turn: read, type and encode them the same way in
//! every client.

use std::path::Path;

use base64::Engine as _;
use pdh_protocol::Image;

/// The largest image a turn may carry.
pub const MAX_IMAGE_BYTES: usize = 5 * 1024 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum AttachError {
    #[error("image larger than 5 MB")]
    TooLarge,
    #[error("{0}: {1}")]
    Read(String, std::io::Error),
    #[error("could not encode the image: {0}")]
    Encode(String),
}

/// The media type for an image file, by extension.
pub fn media_type_for(path: &Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_lowercase)
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        _ => "image/webp",
    }
}

/// Whether `path` names an image file a turn can carry.
pub fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .map(str::to_lowercase)
        .is_some_and(|e| matches!(e.as_str(), "png" | "jpg" | "jpeg" | "gif" | "webp"))
}

/// An encoded image of `media_type` from its bytes.
pub fn image(media_type: &str, bytes: &[u8]) -> Result<Image, AttachError> {
    if bytes.len() > MAX_IMAGE_BYTES {
        return Err(AttachError::TooLarge);
    }
    Ok(Image {
        media_type: media_type.to_owned(),
        data: base64::engine::general_purpose::STANDARD.encode(bytes),
    })
}

/// Reads an image file.
pub fn image_file(path: &Path) -> Result<Image, AttachError> {
    let bytes =
        std::fs::read(path).map_err(|e| AttachError::Read(path.display().to_string(), e))?;
    image(media_type_for(path), &bytes)
}

/// PNG-encodes raw RGBA pixels (a clipboard image).
pub fn encode_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, AttachError> {
    let mut out = Vec::new();
    {
        let mut encoder = png::Encoder::new(&mut out, width, height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder
            .write_header()
            .map_err(|e| AttachError::Encode(e.to_string()))?;
        writer
            .write_image_data(rgba)
            .map_err(|e| AttachError::Encode(e.to_string()))?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    #[test]
    fn images_are_typed_capped_and_encoded() {
        assert_eq!(media_type_for(Path::new("a.JPG")), "image/jpeg");
        assert!(is_image_path(Path::new("/x/shot.png")));
        assert!(!is_image_path(Path::new("/x/notes.md")));
        let img = image("image/png", b"abc").unwrap();
        assert_eq!(img.data, "YWJj");
        assert!(matches!(
            image("image/png", &vec![0; MAX_IMAGE_BYTES + 1]),
            Err(AttachError::TooLarge)
        ));
        let png = encode_png(1, 1, &[255, 0, 0, 255]).unwrap();
        assert_eq!(&png[1..4], b"PNG");
    }
}
