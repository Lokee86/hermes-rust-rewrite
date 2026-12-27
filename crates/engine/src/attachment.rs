//! Session-owned snapshots of files explicitly attached in the desktop composer.
//! History stores references. Provider requests read only validated local blobs.
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use ring::digest::{SHA256, digest};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub(crate) mod audio;
pub use audio::MAX_CLIP_SECONDS;

pub const MAX_ATTACHMENTS: usize = 8;
pub const MAX_ATTACHMENT_BYTES: u64 = 4 * 1024 * 1024;
// Including one extra byte lets the read detect growth after the metadata check.
const ATTACHMENT_READ_LIMIT: u64 = MAX_ATTACHMENT_BYTES + 1;
const MAX_TEXT: usize = 128 * 1024;
pub const MAX_ATTACHMENT_TOTAL_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone, Eq, PartialEq, Serialize, Deserialize)]
pub struct Attachment {
    pub name: String,
    digest: String,
    pub media_type: String,
    bytes: usize,
    /// Playing time of an audio clip, rounded up to a whole second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    seconds: Option<u32>,
}

fn hash(data: &[u8]) -> String {
    use std::fmt::Write;
    let mut hex = String::with_capacity(64);
    for byte in digest(&SHA256, data).as_ref() {
        write!(hex, "{byte:02x}").unwrap();
    }
    hex
}

fn media_type(data: &[u8]) -> Result<&'static str> {
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Ok("image/png");
    }
    if data.starts_with(&[0xff, 0xd8, 0xff]) {
        return Ok("image/jpeg");
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Ok("image/gif");
    }
    if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        return Ok("image/webp");
    }
    let text = !data.contains(&0) && std::str::from_utf8(data).is_ok();
    match audio::probe(data) {
        Some(Ok(clip)) => return Ok(clip.media_type),
        // Text that happens to begin like a tag is still text.
        Some(Err(error)) if !text => return Err(error),
        _ => {}
    }
    ensure!(text, "Choose a UTF-8 text file, a PNG, JPEG, GIF or WebP image, or a WAV or MP3 clip");
    ensure!(
        data.len() <= MAX_TEXT,
        "Text attachments must be 128 KiB or smaller"
    );
    Ok("text/plain")
}
/// Return the first scanline offset, bit depth and palette length for uncompressed BMPs.
fn bmp_layout(data: &[u8]) -> Option<(usize, u16, u32)> {
    if !(54..=MAX_ATTACHMENT_BYTES as usize).contains(&data.len()) {
        return None;
    }
    // Check the declared pixel start before the decoder seeks to it. In particular,
    // a truncated palette must not be interpreted as the first scanline.
    let field = |at: usize| data[at..].first_chunk::<4>().copied().map(u32::from_le_bytes);
    let offset = field(10)?;
    let header = field(14)?;
    let bits = u16::from_le_bytes([data[28], data[29]]);
    if header < 40 || !matches!(bits, 8 | 24 | 32) || field(30)? != 0 {
        return None;
    }
    let colors = match (bits, field(46)?) {
        (8, 0) => 256,
        (8, count) if count > 256 => return None,
        (_, count) => count,
    };
    let start = 14u32.checked_add(header)?.checked_add(colors.checked_mul(4)?)?;
    if offset < start || offset as usize >= data.len() {
        return None;
    }
    Some((offset as usize, bits, colors))
}

/// Stage a bounded, uncompressed BMP as PNG, without advertising BMP to providers.
pub fn transcode_bmp_to_png(data: &[u8]) -> Option<Vec<u8>> {
    use image::ImageDecoder;
    use std::io::Cursor;

    let (offset, bits, colors) = bmp_layout(data)?;
    let decoder = image::codecs::bmp::BmpDecoder::new(Cursor::new(data)).ok()?;
    let (width, height) = decoder.dimensions();
    // BMP scanlines include padding to a four-byte boundary. Bound the full raster
    // before allocating it and reject indices outside a short color table.
    let stride = (width as usize).checked_mul(usize::from(bits / 8))?.checked_next_multiple_of(4)?;
    let size = stride.checked_mul(height as usize)?;
    if size == 0 { return None; }
    let raster = data.get(offset..)?.get(..size)?;
    // A full palette covers every byte. Only a shorter table has a first invalid index.
    if bits == 8 && let Ok(limit) = u8::try_from(colors)
        && raster.chunks_exact(stride).any(|row| row[..width as usize].iter().any(|&index| index >= limit)) {
        return None;
    }
    let picture = image::DynamicImage::from_decoder(decoder).ok()?;
    let mut output = Vec::new();
    picture.write_to(&mut Cursor::new(&mut output), image::ImageFormat::Png).ok()?;
    Some(output)
}

pub(crate) fn tool_type(data: &[u8]) -> Result<&'static str> {
    if data.starts_with(b"%PDF-") { return Ok("application/pdf"); }
    if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WAVE") { return Ok("audio/wav"); }
    if data.starts_with(b"ID3") || (data.first() == Some(&0xff) && data.get(1).is_some_and(|b| b & 0xe0 == 0xe0 && b & 6 != 0)) {
        return Ok("audio/mpeg");
    }
    media_type(data)
}

fn blob_dir(session: &Path) -> Result<PathBuf> {
    let path = session.join("attachments");
    if let Err(error) = fs::create_dir(&path) {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(error.into());
        }
    }
    ensure!(
        fs::symlink_metadata(&path)?.file_type().is_dir(),
        "Invalid attachment directory"
    );
    Ok(path)
}

impl Attachment {
    pub fn byte_len(&self) -> usize { self.bytes }

    /// A WAV or MP3 clip, sent to models that accept audio.
    pub fn is_audio(&self) -> bool { self.media_type.starts_with("audio/") }

    /// Playing time of an attached clip, when its header was read at capture.
    pub fn clip_seconds(&self) -> Option<u32> { self.seconds }

    pub fn content_digest(&self) -> &str { &self.digest }

    /// Where this attachment's blob lives (or will live once captured),
    /// without creating the blob directory or reading the blob.
    pub fn blob_path(&self, session: &Path) -> PathBuf {
        session.join("attachments").join(&self.digest)
    }

    /// Retained request size: about four bytes per text token, ten tokens per second of audio
    /// (OpenAI's audio guide: about 600 a minute), or a fixed image allowance.
    pub fn estimated_tokens(&self) -> usize {
        match (self.media_type.as_str(), self.seconds) {
            ("text/plain", _) => self.bytes.div_ceil(4),
            (_, Some(seconds)) => seconds as usize * 10,
            _ => crate::context::IMAGE_TOKENS,
        }
    }

    pub fn capture(session: &Path, selected: &Path) -> Result<Self> {
        let (name, data) = Self::read_selected(selected)?;
        Self::capture_bytes(session, name, &data)
    }

    /// Apply native file and size checks before an optional renderer sees the selection.
    pub fn read_selected(selected: &Path) -> Result<(String, Vec<u8>)> {
        ensure!(fs::metadata(selected)?.is_file(), "Select a regular file");
        let file = fs::File::open(selected).context("Could not read the selected file")?;
        let meta = file.metadata()?;
        ensure!(
            meta.is_file() && meta.len() <= MAX_ATTACHMENT_BYTES,
            "Attachments must be regular files of 4 MiB or smaller"
        );
        let name = selected
            .file_name()
            .and_then(|value| value.to_str())
            .context("The filename must be valid UTF-8")?
            .to_owned();
        ensure!(
            !name.chars().any(char::is_control) && name.len() <= 1024,
            "Unsupported filename"
        );
        let data = read_attachment_bytes(file)?;
        ensure!(
            data.len() as u64 <= MAX_ATTACHMENT_BYTES,
            "Attachment grew past 4 MiB while reading"
        );
        Ok((name, data))
    }

    pub fn capture_data_url(session: &Path, name: String, url: &str) -> Result<Self> {
        let data = Self::decode_data_url(url)?;
        Self::capture_bytes(session, name, &data)
    }

    /// Decode and validate a data URL exactly like `capture_data_url`,
    /// but without writing its blob. Lets callers check size caps first.
    pub fn preview_data_url(name: String, url: &str) -> Result<Self> {
        let data = Self::decode_data_url(url)?;
        Self::preview_bytes(name, &data)
    }

    fn decode_data_url(url: &str) -> Result<Vec<u8>> {
        let (header, encoded) = url.split_once(',').context("Invalid data URL")?;
        ensure!(header.starts_with("data:") && header.ends_with(";base64"), "Expected a base64 data URL");
        ensure!(encoded.len() <= 4 * (MAX_ATTACHMENT_BYTES as usize).div_ceil(3), "File exceeds the attachment limit");
        STANDARD.decode(encoded).context("Invalid attachment encoding")
    }

    pub fn validate_bytes(name: &str, data: &[u8]) -> Result<&'static str> {
        ensure!(data.len() <= MAX_ATTACHMENT_BYTES as usize, "Attachments must be 4 MiB or smaller");
        ensure!(!name.is_empty() && name.len() <= 1024 && !name.chars().any(char::is_control), "Unsupported filename");
        media_type(data)
    }

    /// Read a source attachment with a bounded read and validate its filename and media.
    pub fn read_validated(name: &str, file: impl Read) -> Result<Vec<u8>> {
        let data = read_attachment_bytes(file)?;
        Self::validate_bytes(name, &data)?;
        Ok(data)
    }

    pub fn capture_bytes(session: &Path, name: String, data: &[u8]) -> Result<Self> {
        Ok(Self::capture_bytes_with_status(session, name, data)?.0)
    }

    /// The flag identifies a newly created blob. A batch rollback must preserve prior files.
    pub fn capture_bytes_with_status(session: &Path, name: String, data: &[u8]) -> Result<(Self, bool)> {
        let media_type = Self::validate_bytes(&name, data)?.to_owned();
        Self::store(session, name, media_type, data)
    }

    /// Validate bytes and name exactly like `capture_bytes`, but without
    /// writing the blob: the identity a later `capture_bytes` of the
    /// same input produces. Lets callers check size caps first.
    pub fn preview_bytes(name: String, data: &[u8]) -> Result<Self> {
        let media_type = Self::validate_bytes(&name, data)?.to_owned();
        Ok(Self {
            name,
            digest: hash(data),
            seconds: clip_seconds(&media_type, data),
            media_type,
            bytes: data.len(),
        })
    }

    pub(crate) fn capture_tool_media(session: &Path, mime: &str, data: &[u8]) -> Result<Self> {
        ensure!(data.len() <= MAX_ATTACHMENT_BYTES as usize && !data.is_empty(), "Invalid tool attachment size");
        ensure!(tool_type(data)? == mime, "Tool attachment does not match its media type");
        let extension = match mime {
            "application/pdf" => "pdf", "audio/mpeg" => "mp3", "audio/wav" => "wav",
            "image/png" => "png", "image/jpeg" => "jpg", "image/gif" => "gif", "image/webp" => "webp",
            _ => bail!("Unsupported tool media type"),
        };
        Ok(Self::store(session, format!("tool-result.{extension}"), mime.into(), data)?.0)
    }

    fn store(session: &Path, name: String, media_type: String, data: &[u8]) -> Result<(Self, bool)> {
        let key = hash(data);
        let dir = blob_dir(session)?;
        let mut file = NamedTempFile::new_in(&dir)?;
        file.write_all(data)?;
        file.as_file().sync_all()?;
        let path = dir.join(&key);
        let created = match file.persist_noclobber(&path) {
            Ok(_) => true,
            // The same content is already saved, unless that copy has changed on disk: then the
            // fresh copy replaces it, so attaching the original file again repairs it.
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => {
                if !intact(&path, &key) { e.file.persist(&path).map_err(|e| e.error)?; }
                false
            }
            Err(e) => return Err(e.error.into()),
        };
        Ok((Self {
            name,
            digest: key,
            seconds: clip_seconds(&media_type, data),
            media_type,
            bytes: data.len(),
        }, created))
    }

    pub fn data(&self, session: &Path) -> Result<Vec<u8>> {
        let data = self.read_verified(session, media_type)?;
        // A clip's length is read from its bytes, never taken from the reference.
        ensure!(clip_seconds(&self.media_type, &data) == self.seconds, "The saved attachment has changed");
        Ok(data)
    }

    /// The verified bytes of a tool result this turn stored, for delivery to a client.
    pub fn tool_media(&self, session: &Path) -> Result<Vec<u8>> {
        self.tool_data(session)
    }

    pub(crate) fn tool_data(&self, session: &Path) -> Result<Vec<u8>> {
        self.read_verified(session, tool_type)
    }

    fn read_verified(&self, session: &Path, identify: fn(&[u8]) -> Result<&'static str>) -> Result<Vec<u8>> {
        ensure!(
            self.digest.len() == 64 && self.digest.bytes().all(|b| b.is_ascii_hexdigit()),
            "Invalid attachment reference"
        );
        let path = blob_dir(session)?.join(&self.digest);
        let meta = fs::symlink_metadata(&path).context("An attached file snapshot is missing")?;
        ensure!(
            meta.file_type().is_file()
                && meta.len() <= MAX_ATTACHMENT_BYTES
                && meta.len() == self.bytes as u64,
            "Invalid attachment snapshot"
        );
        let data = read_attachment_bytes(fs::File::open(&path)?)?;
        ensure!(
            hash(&data) == self.digest && identify(&data)? == self.media_type,
            "The saved attachment has changed"
        );
        Ok(data)
    }
    pub fn snapshot_path(&self, session: &Path) -> Result<PathBuf> {
        self.validate_snapshot(session)?;
        Ok(blob_dir(session)?.join(&self.digest))
    }

    pub fn validate_snapshot(&self, session: &Path) -> Result<()> {
        ensure!(!self.name.is_empty() && self.name.len() <= 1024 && !self.name.chars().any(char::is_control), "Invalid attachment name");
        self.data(session).map(|_| ())
    }
    pub fn validate_set(files: &[Self]) -> Result<()> {
        Self::validate_group(files.iter())
    }

    pub fn validate_group<'a>(files: impl Iterator<Item = &'a Self>) -> Result<()> {
        let mut total = 0usize;
        for (index, file) in files.enumerate() {
            ensure!(index < MAX_ATTACHMENTS, "Attach up to eight files per message");
            total = total.checked_add(file.bytes).context("Invalid attachment sizes")?;
            ensure!(total <= MAX_ATTACHMENT_TOTAL_BYTES, "Combined attachments must be 8 MiB or smaller");
        }
        Ok(())
    }
    pub(crate) fn user_content(session: &Path, prompt: &str, files: &[Self]) -> Result<Value> {
        if files.is_empty() {
            return Ok(json!(prompt));
        }
        Self::validate_set(files)?;
        let mut content = Vec::new();
        if !prompt.is_empty() {
            content.push(json!({"type":"text","text":prompt}));
        }
        for file in files {
            let data = file.data(session)?;
            if file.media_type == "text/plain" {
                let label = serde_json::to_string(&file.name)?;
                let source = std::str::from_utf8(&data)?;
                content
                    .push(json!({"type":"text","text":format!("Attached file {label}\n{source}")}));
            } else if file.is_audio() {
                let format = if file.media_type == "audio/wav" { "wav" } else { "mp3" };
                content.push(json!({"type":"input_audio","input_audio":{"data":STANDARD.encode(data),"format":format}}));
            } else {
                content.push(json!({"type":"image_url","image_url":{"url":format!("data:{};base64,{}", file.media_type, STANDARD.encode(data))}}));
            }
        }
        Ok(Value::Array(content))
    }
}

fn clip_seconds(media_type: &str, data: &[u8]) -> Option<u32> {
    let clip = media_type.starts_with("audio/").then(|| audio::probe(data)).flatten()?;
    clip.ok().map(|clip| clip.seconds)
}

/// Whether a request message carries an attached audio clip.
pub(crate) fn has_audio(message: &Value) -> bool {
    message["content"].as_array().is_some_and(|parts| parts.iter().any(|part| part["type"] == "input_audio"))
}

/// Replace every attached clip with a line saying why it was left out. A route that cannot take
/// audio is told so in the clip's place; the clip is never dropped without a trace.
pub(crate) fn omit_audio(messages: &mut [Value], reason: &str) {
    for message in messages {
        for part in message["content"].as_array_mut().into_iter().flatten() {
            if part["type"] == "input_audio" {
                *part = json!({"type":"text","text":format!("[audio omitted: {reason}]")});
            }
        }
    }
}

fn read_attachment_bytes(file: impl Read) -> std::io::Result<Vec<u8>> {
    let mut data = Vec::new();
    file.take(ATTACHMENT_READ_LIMIT).read_to_end(&mut data)?;
    Ok(data)
}

/// Whether a saved snapshot is a regular file holding exactly the content its name is the hash of.
fn intact(path: &Path, key: &str) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else { return false };
    meta.file_type().is_file() && meta.len() <= MAX_ATTACHMENT_BYTES
        && fs::File::open(path).and_then(read_attachment_bytes).is_ok_and(|data| hash(&data) == key)
}

pub(crate) fn anthropic_user_content(content: &Value) -> Result<Vec<Value>> {
    if let Some(text) = content.as_str() {
        return Ok(vec![json!({"type":"text","text":text})]);
    }
    content.as_array().context("Invalid user content")?.iter().map(|p| match p["type"].as_str() {
        Some("text") => Ok(p.clone()),
        Some("image_url") => {
            let (media,data)=p["image_url"]["url"].as_str().and_then(|s|s.strip_prefix("data:")).and_then(|s|s.split_once(";base64,")).context("Invalid image attachment")?;
            Ok(json!({"type":"image","source":{"type":"base64","media_type":media,"data":data}}))
        }
        // A route on this protocol has its clips replaced before the request is built.
        Some("input_audio") => bail!("This model's API does not accept audio"),
        _=>bail!("Unsupported attachment content"),
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    fn bmp_2x1_24() -> Vec<u8> {
        // 2x1, 24-bit: a red pixel, then a blue one.
        let mut data = b"BM".to_vec();
        data.extend_from_slice(&62u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&54u32.to_le_bytes());
        data.extend_from_slice(&40u32.to_le_bytes());
        data.extend_from_slice(&2i32.to_le_bytes());
        data.extend_from_slice(&1i32.to_le_bytes());
        data.extend_from_slice(&1u16.to_le_bytes());
        data.extend_from_slice(&24u16.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&8u32.to_le_bytes());
        data.extend_from_slice(&0i32.to_le_bytes());
        data.extend_from_slice(&0i32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&0u32.to_le_bytes());
        data.extend_from_slice(&[0x00, 0x00, 0xff, 0xff, 0x00, 0x00, 0x00, 0x00]);
        assert_eq!(data.len(), 62);
        data
    }
    #[test]
    fn bmp_rows_keep_padding_palette_order_and_top_down_pixels() {
        let mut data = bmp_2x1_24();
        data[2..6].copy_from_slice(&70u32.to_le_bytes());
        data[10..14].copy_from_slice(&62u32.to_le_bytes());
        data[22..26].copy_from_slice(&(-2i32).to_le_bytes());
        data[28..30].copy_from_slice(&8u16.to_le_bytes());
        data[46..50].copy_from_slice(&2u32.to_le_bytes());
        data.truncate(54);
        data.extend_from_slice(&[0, 0, 255, 0, 255, 0, 0, 0]);
        data.extend_from_slice(&[0, 1, 255, 255, 1, 0, 255, 255]);
        let png = transcode_bmp_to_png(&data).unwrap();
        let rgb = image::load_from_memory(&png).unwrap().to_rgb8();
        assert_eq!(rgb.dimensions(), (2, 2));
        assert_eq!(rgb.get_pixel(0, 0).0, [255, 0, 0]);
        assert_eq!(rgb.get_pixel(0, 1).0, [0, 0, 255]);
        data[62] = 2;
        assert!(transcode_bmp_to_png(&data).is_none(), "missing palette entry");
        data[62] = 0;
        data[10..14].copy_from_slice(&58u32.to_le_bytes());
        assert!(transcode_bmp_to_png(&data).is_none(), "palette overlaps the raster");

        let mut rgba = bmp_2x1_24();
        rgba[28..30].copy_from_slice(&32u16.to_le_bytes());
        rgba[54..].copy_from_slice(&[0, 0, 255, 0, 255, 0, 0, 0]);
        let png = transcode_bmp_to_png(&rgba).unwrap();
        let rgb = image::load_from_memory(&png).unwrap().to_rgb8();
        assert_eq!(rgb.get_pixel(1, 0).0, [0, 0, 255]);
    }

    #[test]
    fn bitmap_palette_defaults_and_boundaries_are_checked_before_decode() {
        let mut data = bmp_2x1_24();
        assert_eq!(bmp_layout(&data), Some((54, 24, 0)));
        // The decoder also rejects short headers. Check the earlier layout guard directly.
        let mut short = data.clone();
        short[14..18].copy_from_slice(&39u32.to_le_bytes());
        assert!(bmp_layout(&short).is_none());
        data[28..30].copy_from_slice(&8u16.to_le_bytes());
        data[10..14].copy_from_slice(&1078u32.to_le_bytes());
        data.resize(1082, 0);
        data[1076] = 255; // Red component of the last palette entry.
        data[1078] = 255;
        assert_eq!(bmp_layout(&data), Some((1078, 8, 256)));
        let png = transcode_bmp_to_png(&data).unwrap();
        assert_eq!(image::load_from_memory(&png).unwrap().to_rgb8().get_pixel(0, 0).0, [255, 0, 0]);
        data[46..50].copy_from_slice(&256u32.to_le_bytes());
        assert_eq!(bmp_layout(&data), Some((1078, 8, 256)));
        data[46..50].copy_from_slice(&257u32.to_le_bytes());
        data[10..14].copy_from_slice(&1082u32.to_le_bytes());
        data.resize(1086, 0);
        assert!(bmp_layout(&data).is_none());
        data[28..30].copy_from_slice(&24u16.to_le_bytes());
        data[46..50].copy_from_slice(&0u32.to_le_bytes());
        data.resize(MAX_ATTACHMENT_BYTES as usize, 0);
        assert_eq!(bmp_layout(&data), Some((1082, 24, 0)));
        data.push(0);
        assert!(bmp_layout(&data).is_none());
    }

    #[test]
    fn invalid_bmp_layouts_do_not_allocate_a_raster() {
        for (at, field) in [(10, 0), (10, 62), (10, 63), (14, 39), (14, u32::MAX),
            (18, 0), (18, i32::MAX as u32), (22, 0), (22, i32::MIN as u32),
            (26, 2 | (24 << 16)), (28, 16), (30, 1), (46, u32::MAX)] {
            let mut data = bmp_2x1_24();
            data[at..at + 4].copy_from_slice(&field.to_le_bytes());
            assert!(transcode_bmp_to_png(&data).is_none(), "field {at} = {field}");
        }
    }

    #[test]
    fn bmp_uploads_transcode_to_png_with_the_same_pixels() {
        let png = transcode_bmp_to_png(&bmp_2x1_24()).unwrap();
        let decoded = image::load_from_memory(&png).unwrap().to_rgb8();
        assert_eq!((decoded.width(), decoded.height()), (2, 1));
        assert_eq!(decoded.get_pixel(0, 0).0, [255, 0, 0]);
        assert_eq!(decoded.get_pixel(1, 0).0, [0, 0, 255]);
        let mut broken = bmp_2x1_24();
        broken.truncate(60);
        assert!(transcode_bmp_to_png(&broken).is_none());
        assert!(transcode_bmp_to_png(b"BMnot a bitmap").is_none());
        assert!(transcode_bmp_to_png(b"PNG").is_none());
    }
    #[test]
    fn snapshots_ignore_later_changes_and_reject_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let original = dir.path().join("example.txt");
        fs::write(&original, "captured").unwrap();
        let a = Attachment::capture(dir.path(), &original).unwrap();
        fs::write(&original, "replacement").unwrap();
        let content =
            Attachment::user_content(dir.path(), "Read", std::slice::from_ref(&a)).unwrap();
        assert_eq!(
            content[1]["text"],
            "Attached file \"example.txt\"\ncaptured"
        );
        fs::write(dir.path().join("attachments").join(&a.digest), "modified").unwrap();
        assert!(a.data(dir.path()).is_err());
    }
    #[test]
    fn a_clip_is_captured_measured_and_sent_as_it_was_attached() {
        use audio::fixtures::{mp3, wav};
        let dir = tempfile::tempdir().unwrap();
        let recording = dir.path().join("memo.wav");
        fs::write(&recording, wav(3, 8000)).unwrap();
        let from_file = Attachment::capture(dir.path(), &recording).unwrap();
        let from_bytes = Attachment::capture_bytes(dir.path(), "song.mp3".into(), &mp3(39)).unwrap();
        assert_eq!((from_file.media_type.as_str(), from_file.clip_seconds(), from_file.estimated_tokens()), ("audio/wav", Some(3), 30));
        assert_eq!((from_bytes.media_type.as_str(), from_bytes.clip_seconds()), ("audio/mpeg", Some(2)));
        assert_eq!(Attachment::preview_bytes("song.mp3".into(), &mp3(39)).unwrap(), from_bytes);

        let content = Attachment::user_content(dir.path(), "Listen", &[from_file.clone(), from_bytes]).unwrap();
        assert_eq!(content[1], json!({"type":"input_audio","input_audio":{"data":STANDARD.encode(wav(3, 8000)),"format":"wav"}}));
        assert_eq!(content[2]["input_audio"]["format"], "mp3");
        assert_eq!(
            anthropic_user_content(&content).unwrap_err().to_string(),
            "This model's API does not accept audio"
        );

        // Damaged, compressed, empty and overlong clips are refused at capture and leave no blob.
        let saved = || fs::read_dir(dir.path().join("attachments")).unwrap().count();
        let before = saved();
        let mut compressed = wav(1, 8000);
        compressed[20] = 2;
        let long = wav(MAX_CLIP_SECONDS + 1, 100);
        for (name, data) in [("cut.wav", &wav(1, 8000)[..40]), ("adpcm.wav", &compressed), ("long.wav", &long), ("noise.mp3", &[&mp3(2)[..], &[0x55; 4000]].concat())] {
            assert!(Attachment::capture_bytes(dir.path(), name.into(), data).is_err(), "{name}");
            assert!(Attachment::preview_bytes(name.into(), data).is_err(), "{name}");
        }
        assert_eq!(saved(), before);
        // Text that begins like an MP3 tag is still a text file.
        let notes = Attachment::capture_bytes(dir.path(), "notes.txt".into(), b"ID3 tags are described below").unwrap();
        assert_eq!((notes.media_type.as_str(), notes.clip_seconds()), ("text/plain", None));
        assert!(!notes.is_audio());
        assert_eq!(notes.estimated_tokens(), 7);
        // Neither valid UTF-8 with a NUL nor invalid UTF-8 without a NUL is a text fallback.
        for binary in [b"ID3\0".as_slice(), b"ID3\xff"] {
            assert_eq!(media_type(binary).unwrap_err().to_string(), "This MP3 file is damaged");
        }
    }

    #[test]
    fn omitting_a_clip_preserves_other_parts_and_clears_the_audio_requirement() {
        let text = json!({"type": "text", "text": "Describe the recording"});
        let clip = json!({"type": "input_audio", "input_audio": {"format": "mp3", "data": "AAAA"}});
        let mut messages = [json!({"role": "user", "content": [text, clip]})];
        assert!(has_audio(&messages[0]));
        omit_audio(&mut messages, "text only");
        assert!(!has_audio(&messages[0]));
        assert_eq!(messages[0]["content"], json!([
            text, {"type": "text", "text": "[audio omitted: text only]"}
        ]));
    }

    #[test]
    fn a_clip_reference_cannot_lie_about_its_length_or_reach_another_session() {
        use audio::fixtures::wav;
        let (ours, theirs) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let clip = Attachment::capture_bytes(ours.path(), "memo.wav".into(), &wav(3, 8000)).unwrap();
        clip.validate_snapshot(ours.path()).unwrap();
        for seconds in [None, Some(0), Some(1), Some(u32::MAX)] {
            let forged = Attachment { seconds, ..clip.clone() };
            assert!(forged.data(ours.path()).is_err(), "{seconds:?}");
            assert!(Attachment::user_content(ours.path(), "", &[forged]).is_err());
        }
        let renamed = Attachment { media_type: "audio/mpeg".into(), ..clip.clone() };
        assert!(renamed.data(ours.path()).is_err());
        // The reference names a snapshot in its own session only.
        assert!(clip.data(theirs.path()).is_err());
        assert!(Attachment::user_content(theirs.path(), "", std::slice::from_ref(&clip)).is_err());
        // A snapshot swapped for a different clip is noticed.
        fs::write(clip.blob_path(ours.path()), wav(9, 8000)).unwrap();
        assert!(clip.data(ours.path()).is_err());
    }

    #[test]
    fn image_is_sent_in_the_selected_providers_wire_format() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("image");
        fs::write(&file, b"\x89PNG\r\n\x1a\nfixture").unwrap();
        let attachment = Attachment::capture(dir.path(), &file).unwrap();
        let value = Attachment::user_content(dir.path(), "describe", &[attachment]).unwrap();
        assert!(
            value[1]["image_url"]["url"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        let blocks = anthropic_user_content(&value).unwrap();
        assert_eq!(blocks[1]["source"]["media_type"], "image/png");
    }

    #[test]
    fn attaching_the_original_again_repairs_a_changed_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let attach = || Attachment::capture_bytes_with_status(dir.path(), "notes.txt".into(), b"notes").unwrap();
        let (first, created) = attach();
        assert!(created);
        assert!(!attach().1, "an existing snapshot must survive a batch rollback");
        fs::write(first.snapshot_path(dir.path()).unwrap(), b"other").unwrap();
        let (repaired, created) = attach();
        assert!(!created, "repairing an existing snapshot does not make it disposable");
        assert_eq!(repaired.data(dir.path()).unwrap(), b"notes", "the fresh copy replaced the changed one");
    }

    #[test]
    fn a_snapshot_at_the_file_limit_is_intact() {
        let dir = tempfile::tempdir().unwrap();
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.resize(MAX_ATTACHMENT_BYTES as usize, 0);
        let source = dir.path().join("large.png");
        fs::write(&source, &data).unwrap();
        let attachment = Attachment::capture(dir.path(), &source).unwrap();
        assert_eq!(attachment.data(dir.path()).unwrap(), data);
        let path = attachment.snapshot_path(dir.path()).unwrap();
        assert!(intact(&path, &attachment.digest));
    }

    #[test]
    fn attachment_reads_keep_one_byte_beyond_the_file_limit() {
        let source = std::io::repeat(b'x').take(MAX_ATTACHMENT_BYTES + 2);
        assert_eq!(read_attachment_bytes(source).unwrap().len() as u64, MAX_ATTACHMENT_BYTES + 1);
    }

    #[test]
    fn validated_attachment_reads_reject_growth_past_the_limit() {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.resize(MAX_ATTACHMENT_BYTES as usize, 0);
        assert_eq!(Attachment::read_validated("large.png", data.as_slice()).unwrap(), data);
        data.push(0);
        let error = Attachment::read_validated("large.png", data.as_slice()).unwrap_err();
        assert_eq!(error.to_string(), "Attachments must be 4 MiB or smaller");
    }

    #[test]
    fn previews_identify_without_writing_a_blob() {
        let dir = tempfile::tempdir().unwrap();
        let preview = Attachment::preview_bytes("notes.txt".into(), b"notes").unwrap();
        assert!(!dir.path().join("attachments").exists());
        let captured = Attachment::capture_bytes(dir.path(), "notes.txt".into(), b"notes").unwrap();
        assert_eq!(preview, captured);
        assert_eq!(preview.blob_path(dir.path()), captured.snapshot_path(dir.path()).unwrap());
        assert_eq!(preview.content_digest(), hash(b"notes"));
        assert_eq!(preview.byte_len(), 5);
        let url = "data:text/plain;base64,bm90ZXM=";
        assert_eq!(Attachment::preview_data_url("notes.txt".into(), url).unwrap(), captured);
    }

    #[test]
    fn attachment_groups_enforce_both_size_and_file_count() {
        let dir = tempfile::tempdir().unwrap();
        let small = Attachment::capture_bytes(dir.path(), "notes.txt".into(), b"notes").unwrap();
        let large = Attachment { bytes: MAX_ATTACHMENT_BYTES as usize, ..small.clone() };

        assert!(Attachment::validate_set(&[large.clone(), large.clone()]).is_ok());
        assert!(Attachment::validate_set(&[large.clone(), large, small.clone()]).is_err());
        assert!(Attachment::validate_set(&vec![small.clone(); MAX_ATTACHMENTS]).is_ok());
        assert!(Attachment::validate_set(&vec![small; MAX_ATTACHMENTS + 1]).is_err());
    }
}
