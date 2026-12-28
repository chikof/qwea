use std::collections::HashSet;
use std::io::Cursor;
use std::path::Path;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::imageops::FilterType;
use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder as _, ImageFormat, ImageReader, Limits};
use serde::{Deserialize, Serialize};

use crate::agent_error::AgentError;
use crate::content_block::{ContentBlock, Message};

/// Longest side sent to the model; the API scales larger images down itself.
const MAX_SIDE: u32 = 1568;
/// Largest file sent; the API takes 5 MB of base64.
const MAX_BYTES: usize = 3_500_000;
/// Images of one request, together as base64: the router takes 32 MiB, the API 100 images for
/// models with a 200k window. Older ones are sent as notes.
const REQUEST_BYTES: u64 = 24 * 1024 * 1024;
const REQUEST_IMAGES: usize = 100;
/// Memory one image may take while it is decoded.
const MAX_DECODED: u64 = 512 * 1024 * 1024;

/// An image of the conversation. It stays in a file of the session, so the history and the log
/// hold only its path; it is read again for every request.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(tag = "type", rename = "file")]
pub struct ImageFile {
    /// Where it is.
    pub path: Box<str>,
    /// `image/png` and the like.
    pub media_type: Box<str>,
}

impl ImageFile {
    /// Its size, when it is a plain file of a size that [`prepare`] makes. The path comes from
    /// the session log, which can be edited to name any file.
    fn size(&self) -> Option<u64> {
        std::fs::symlink_metadata(Path::new(&*self.path))
            .ok()
            .filter(|m| m.is_file() && m.len() <= 2 * MAX_BYTES as u64)
            .map(|m| m.len())
    }

    /// The contents as base64; `None` when it is not an image of its type anymore.
    pub(crate) fn base64(&self) -> Option<String> {
        self.size()?;
        let bytes = std::fs::read(Path::new(&*self.path)).ok()?;
        (format_of(&bytes)?.to_mime_type() == &*self.media_type).then(|| STANDARD.encode(bytes))
    }

    /// What stands in for the image where it cannot be sent.
    pub(crate) fn note(&self) -> String {
        format!("[image {}]", self.path)
    }
}

/// The paths of the images of `messages` that go into one request: the newest that fit.
pub(crate) fn sendable(messages: &[Message]) -> HashSet<&str> {
    let mut paths = HashSet::new();
    let mut room = REQUEST_BYTES;
    let images = messages.iter().rev().flat_map(|m| m.content.iter().rev());
    let images = images.flat_map(|b| match b {
        ContentBlock::Image { source } => std::slice::from_ref(source),
        ContentBlock::ToolResult { content, .. } => &content.images,
        _ => &[],
    });
    for i in images {
        let Some(size) = i.size() else { continue };
        let Some(rest) = room.checked_sub(size.div_ceil(3) * 4) else {
            break;
        };
        if paths.len() == REQUEST_IMAGES {
            break;
        }
        room = rest;
        paths.insert(&*i.path);
    }
    paths
}

/// The format of an image the model can get, from its first bytes.
pub(crate) fn format_of(bytes: &[u8]) -> Option<ImageFormat> {
    image::guess_format(bytes).ok().filter(|f| {
        matches!(
            f,
            ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif | ImageFormat::WebP
        )
    })
}

/// An image as the model gets it.
#[derive(Debug)]
pub(crate) struct Prepared {
    pub(crate) bytes: Vec<u8>,
    pub(crate) extension: &'static str,
    pub(crate) media_type: &'static str,
}

/// Check the image in `bytes` and scale it down when it is too large. Takes from a few
/// milliseconds up to a second for a huge photo.
pub(crate) fn prepare(bytes: Vec<u8>) -> Result<Prepared, AgentError> {
    let failed = |e: String| AgentError::Image(e.into());
    let format =
        format_of(&bytes).ok_or_else(|| failed("not a PNG, JPEG, GIF or WebP file".to_owned()))?;
    let mut reader = ImageReader::with_format(Cursor::new(&bytes), format);
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_DECODED);
    reader.limits(limits);
    let decode = || {
        let mut decoder = reader.into_decoder()?;
        // Phones store photos sideways with a mark that the model does not see.
        let turn = decoder.orientation()?;
        let mut img = DynamicImage::from_decoder(decoder)?;
        img.apply_orientation(turn);
        Ok::<_, image::ImageError>((img, turn == Orientation::NoTransforms))
    };
    let (img, upright) = decode().map_err(|e| failed(e.to_string()))?;
    if upright && img.width().max(img.height()) <= MAX_SIDE && bytes.len() <= MAX_BYTES {
        return Ok(Prepared {
            bytes,
            extension: format.extensions_str().first().copied().unwrap_or("png"),
            media_type: format.to_mime_type(),
        });
    }
    let img = if img.width().max(img.height()) > MAX_SIDE {
        img.resize(MAX_SIDE, MAX_SIDE, FilterType::Triangle)
    } else {
        img
    };
    let mut out = Vec::new();
    img.write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
        .map_err(|e| failed(e.to_string()))?;
    if out.len() <= MAX_BYTES {
        return Ok(Prepared {
            bytes: out,
            extension: "png",
            media_type: "image/png",
        });
    }
    out.clear();
    JpegEncoder::new_with_quality(&mut out, 85)
        .encode_image(&img.to_rgb8())
        .map_err(|e| failed(e.to_string()))?;
    Ok(Prepared {
        bytes: out,
        extension: "jpg",
        media_type: "image/jpeg",
    })
}

#[cfg(test)]
mod test {
    use std::io::Cursor;

    use image::{DynamicImage, ImageFormat};

    use super::{ImageFile, prepare, sendable};
    use crate::content_block::{ContentBlock, Message, Role};

    fn png(w: u32, h: u32) -> Vec<u8> {
        let mut out = Vec::new();
        DynamicImage::new_rgb8(w, h)
            .write_to(&mut Cursor::new(&mut out), ImageFormat::Png)
            .expect("encode");
        out
    }

    #[test]
    fn small_images_are_kept_and_large_ones_scaled() {
        let small = png(20, 10);
        let p = prepare(small.clone()).expect("small");
        assert_eq!((p.extension, p.media_type), ("png", "image/png"));
        assert!(p.bytes == small);
        let p = prepare(png(4000, 1000)).expect("large");
        let img = image::load_from_memory(&p.bytes).expect("decode");
        assert_eq!((img.width(), img.height()), (1568, 392));
    }

    #[test]
    fn photos_are_turned_upright() {
        let mut jpeg = Vec::new();
        DynamicImage::new_rgb8(40, 20)
            .write_to(&mut Cursor::new(&mut jpeg), ImageFormat::Jpeg)
            .expect("encode");
        // An EXIF block after the start marker: orientation 6, a quarter turn.
        let mut exif = vec![0xff, 0xe1, 0, 34];
        exif.extend_from_slice(
            b"Exif\0\0MM\0\x2a\0\0\0\x08\0\x01\x01\x12\0\x03\0\0\0\x01\0\x06\0\0\0\0\0\0",
        );
        jpeg.splice(2..2, exif);
        let p = prepare(jpeg).expect("prepare");
        let img = image::load_from_memory(&p.bytes).expect("decode");
        assert_eq!((img.width(), img.height()), (20, 40));
    }

    #[test]
    fn only_real_images_and_the_newest_that_fit_are_sent() {
        let dir = std::env::temp_dir().join(format!("qwea-images-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let file = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).expect("write");
            ImageFile {
                path: path.to_str().expect("utf8").into(),
                media_type: "image/png".into(),
            }
        };
        let good = file("good.png", &png(4, 4));
        assert!(good.base64().is_some());
        assert!(file("secret.png", b"KEY=1").base64().is_none());
        std::os::unix::fs::symlink(&*good.path, dir.join("link.png")).expect("symlink");
        for path in ["link.png", "gone.png"] {
            let i = ImageFile {
                path: dir.join(path).to_str().expect("utf8").into(),
                media_type: "image/png".into(),
            };
            assert!(i.base64().is_none(), "{path}");
        }
        let zero = ImageFile {
            path: "/dev/zero".into(),
            media_type: "image/png".into(),
        };
        assert!(zero.base64().is_none());

        let mut big = png(4, 4);
        big.resize(3_400_000, 0);
        let content: Vec<_> = (0..10)
            .map(|i| ContentBlock::Image {
                source: file(&format!("{i}.png"), &big),
            })
            .collect();
        let messages = [Message {
            role: Role::User,
            content,
        }];
        let sent = sendable(&messages);
        assert_eq!(sent.len(), 5, "24 MiB hold five of 4.5 MB");
        assert!(sent.iter().any(|p| p.ends_with("/9.png")));
        assert!(!sent.iter().any(|p| p.ends_with("/4.png")));
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn broken_and_foreign_files_are_refused() {
        prepare(png(200, 200)[..60].to_vec()).expect_err("cut");
        prepare(b"hello".to_vec()).expect_err("text");
        prepare(Vec::new()).expect_err("empty");
    }
}
