//! Upstream `image.attach` / `image.attach_bytes` / `image.detach`
//! (`tui_gateway/methods_prompt.py`): stage an image into the session
//! authority, exactly like `file.attach` stages via
//! `Attachment::capture*` into `authority.staged`. `prompt.submit` hands
//! a copy of the staged snapshot to the turn it admits; admission does
//! not clear the staged set (the pre-existing `file.attach` retention:
//! the staged map is the session allowlist later submissions re-check),
//! so an entry stays staged — and counts toward the staged caps — until
//! `image.detach` removes it or a route handoff clears the staged set.
//! The path variant reads a host file, so it
//! is local-native only; the bytes variant and detach work for any peer
//! that may attach files to the session (members included, behind the
//! `attach_files` publication gate `file.attach` uses).
//!
//! `pdf.attach` renders PDF pages through the optional stock document plugin and
//! stages each page as an image under the same caps and route fence.
//!
//! Upstream `media.attach` / `media.attach_bytes` stage an audio clip the
//! same way, beside the images and under the same route fence, member
//! publication and caps, and `image.detach` removes a staged clip like any
//! other snapshot. A clip is a WAV or MP3 the engine can measure. Its bytes
//! decide its type and length; a name, extension or data-URL wrapper that
//! says otherwise is refused. Video is not staged here.
use super::*;
use base64::{Engine, engine::general_purpose::STANDARD};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Accepted source formats. BMP is converted to PNG before staging.
const IMAGE_EXTENSIONS: &[&str] = &[".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"];

/// Strict contract keys (pinned `ImageAttachParams` / `ImageAttachBytesParams`
/// / `ImageDetachParams`, all `additionalProperties: false`), like the
/// worker handlers' exact-key rule.
pub(super) fn image_params(params: &Value, allowed: &[&str], required: &[&str]) -> std::result::Result<(), RpcError> {
    let object = params
        .as_object()
        .ok_or_else(|| RpcError::invalid("params must be an object"))?;
    if object.keys().any(|key| !allowed.contains(&key.as_str()))
        || required.iter().any(|name| !object.contains_key(*name))
    {
        return Err(RpcError::invalid(
            "params carry missing or unexpected keys",
        ));
    }
    // `profile` is string-or-null in every schema; the dispatch gate above
    // already refused a foreign profile label.
    optional_string(params, "profile")?;
    Ok(())
}

fn required_text(params: &Value, name: &str, message: &str) -> std::result::Result<String, RpcError> {
    let value = required_string(params, name)?.trim();
    if value.is_empty() {
        Err(RpcError::invalid(message.to_owned()))
    } else {
        Ok(value.to_owned())
    }
}

fn too_large(size: usize) -> RpcError {
    RpcError::invalid(format!(
        "image too large ({size} bytes; cap is {} MiB)",
        mercury_engine::MAX_ATTACHMENT_BYTES / (1024 * 1024)
    ))
}

// The substrate snapshot cap is the one honest limit for every entry
// point; `Attachment::capture_bytes` enforces it again at staging.
enum PayloadError {
    Invalid(&'static str),
    Empty,
    TooLarge(usize),
}

fn decode_base64_payload(text: &str) -> std::result::Result<Vec<u8>, PayloadError> {
    let cleaned: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let cap = mercury_engine::MAX_ATTACHMENT_BYTES as usize;
    // Valid base64 carries at most two padding characters, at the end.
    // Refuse more before any size arithmetic: an all-`=` oversize payload
    // would otherwise underflow the estimate below.
    let padding = cleaned.len() - cleaned.trim_end_matches('=').len();
    if padding > 2 {
        return Err(PayloadError::Invalid("data is not valid base64"));
    }
    if cleaned.len() > 4 * cap.div_ceil(3) {
        let estimate = cleaned
            .len()
            .saturating_mul(3)
            .saturating_div(4)
            .saturating_sub(padding);
        return Err(PayloadError::TooLarge(estimate));
    }
    let data = STANDARD
        .decode(&cleaned)
        .map_err(|_| PayloadError::Invalid("data is not valid base64"))?;
    if data.is_empty() {
        return Err(PayloadError::Empty);
    }
    if data.len() > cap {
        return Err(PayloadError::TooLarge(data.len()));
    }
    Ok(data)
}

/// Upstream `_decode_attach_payload(mime_prefix="image/")`: an optional
/// `data:image/...;base64,` wrapper and all whitespace are stripped, the
/// size cap refuses before decoding when the base64 text is already too
/// long, and decoding is strict. The payload carries no client data into
/// errors: refusal messages are static apart from the byte count.
fn decode_image_base64(raw: &str) -> std::result::Result<Vec<u8>, RpcError> {
    let mut text = raw.trim();
    if text.get(..5).is_some_and(|head| head.eq_ignore_ascii_case("data:")) {
        let rest = &text[5..];
        let valid = rest.find(',').is_some_and(|comma| {
            let header = &rest[..comma];
            header.starts_with("image/")
                && header.ends_with(";base64")
                && header[6..header.len() - 7]
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-'))
        });
        if !valid {
            return Err(RpcError::invalid("data is not valid base64"));
        }
        text = &rest[rest.find(',').unwrap() + 1..];
    }
    decode_base64_payload(text).map_err(|error| match error {
        PayloadError::Invalid(message) => RpcError::invalid(message),
        PayloadError::Empty => RpcError::invalid("image is empty"),
        PayloadError::TooLarge(size) => too_large(size),
    })
}

/// The media type a `data:image/...;base64,` wrapper declares, lowercased,
/// when the wrapper has the valid shape `decode_image_base64` accepts.
/// `None` for a bare payload (nothing declared). Callers compare it
/// against the magic-byte media type, exactly like the OpenAI adapter.
fn data_url_declared_media(raw: &str) -> Option<String> {
    let text = raw.trim();
    text.get(..5).filter(|head| head.eq_ignore_ascii_case("data:"))?;
    let (header, _) = text[5..].split_once(',')?;
    let header = header.to_ascii_lowercase();
    let declared = header.strip_suffix(";base64")?;
    declared.starts_with("image/").then(|| declared.to_owned())
}

/// The media type an extension honestly declares, for mismatch checks.
fn extension_media(ext: &str) -> Option<&'static str> {
    match ext {
        ".png" => Some("image/png"),
        ".jpg" | ".jpeg" => Some("image/jpeg"),
        ".gif" => Some("image/gif"),
        ".webp" => Some("image/webp"),
        ".bmp" => Some("image/bmp"),
        _ => None,
    }
}

/// Check declarations against the upload before replacing a BMP with a PNG snapshot.
fn prepare_image(mut name: String, data: Vec<u8>, ext: &str, declared: Option<String>) -> std::result::Result<(String, Vec<u8>), RpcError> {
    let bmp = data.starts_with(b"BM");
    let media = if bmp {
        "image/bmp"
    } else {
        Attachment::validate_bytes(&name, &data).map_err(|e| RpcError::invalid(e.to_string()))?
    };
    if !media.starts_with("image/") {
        return Err(RpcError::invalid(format!("unsupported image: {name}")));
    }
    if extension_media(ext) != Some(media) || declared.as_deref().is_some_and(|mime| mime != media) {
        return Err(RpcError::invalid(format!("declared image type does not match the image content: {name}")));
    }
    if !bmp {
        return Ok((name, data));
    }
    let png = mercury_engine::transcode_bmp_to_png(&data)
        .ok_or_else(|| RpcError::invalid("unsupported image: unreadable BMP"))?;
    if extension_of(&name).as_deref() == Some(".bmp") {
        name.truncate(name.len() - 4);
    }
    name.push_str(".png");
    Ok((name, png))
}

/// Upstream `_sniff_image_ext`: the filename suffix wins, else magic bytes
/// (WebP is the RIFF container), else `.png`.
fn sniff_image_ext(data: &[u8], hint_name: &str) -> String {
    if let Some(ext) = extension_of(hint_name) {
        return ext;
    }
    let head = &data[..data.len().min(16)];
    if head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP") {
        return ".webp".into();
    }
    for (signature, ext) in [
        (&b"\x89PNG\r\n\x1a\n"[..], ".png"),
        (&b"\xff\xd8\xff"[..], ".jpg"),
        (&b"GIF87a"[..], ".gif"),
        (&b"GIF89a"[..], ".gif"),
        (&b"BM"[..], ".bmp"),
    ] {
        if head.starts_with(signature) {
            return ext.into();
        }
    }
    ".png".into()
}

fn extension_of(name: &str) -> Option<String> {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let dot = base.rfind('.')?;
    (dot > 0 && dot + 1 < base.len()).then(|| base[dot..].to_ascii_lowercase())
}

/// Upstream `_sanitize_attachment_name`: basename only, control characters
/// replaced, surrounding dots trimmed, `"attachment"` when nothing remains.
pub(super) fn sanitize_image_name(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("");
    let clean: String = base
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .collect();
    let clean = clean.trim().trim_matches('.');
    let clean: String = clean.chars().take(1024).collect();
    if clean.is_empty() {
        "attachment".into()
    } else {
        clean
    }
}

/// Width/height from the image header, mirroring upstream `_image_meta`
/// (PIL when readable). `None` omits width/height/token_estimate entirely.
pub(super) fn image_dimensions(data: &[u8]) -> Option<(u32, u32)> {
    let be32 = |at: usize| -> Option<u32> {
        data.get(at..at + 4)
            .map(|bytes| u32::from_be_bytes(bytes.try_into().unwrap()))
    };
    let le16 = |at: usize| -> Option<u32> {
        data.get(at..at + 2)
            .map(|bytes| u32::from(u16::from_le_bytes(bytes.try_into().unwrap())))
    };
    let le24 = |at: usize| -> Option<u32> {
        data.get(at..at + 3)
            .map(|bytes| u32::from_le_bytes([bytes[0], bytes[1], bytes[2], 0]))
    };
    if data.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((be32(16)?, be32(20)?));
    }
    if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        return Some((le16(6)?, le16(8)?));
    }
    if data.starts_with(b"RIFF") && data.get(8..12) == Some(b"WEBP") {
        return match data.get(12..16) {
            Some(b"VP8X") => Some((le24(24)? + 1, le24(27)? + 1)),
            Some(b"VP8 ") => Some((le16(26)? & 0x3fff, le16(28)? & 0x3fff)),
            Some(b"VP8L") => {
                let bits = u32::from_le_bytes(data.get(21..25)?.try_into().ok()?);
                Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1))
            }
            _ => None,
        };
    }
    if data.starts_with(&[0xff, 0xd8]) {
        let mut at = 2;
        while at + 1 < data.len() {
            if data[at] != 0xff {
                at += 1;
                continue;
            }
            let mut marker_at = at + 1;
            while data.get(marker_at) == Some(&0xff) {
                marker_at += 1;
            }
            let marker = *data.get(marker_at)?;
            if marker == 0xd8 || marker == 0xd9 || marker == 0x01 || (0xd0..=0xd7).contains(&marker) {
                at = marker_at + 1;
                continue;
            }
            let segment = usize::from(
                u16::from_be_bytes([
                    *data.get(marker_at + 1)?,
                    *data.get(marker_at + 2)?,
                ]),
            );
            if segment < 2 {
                return None;
            }
            if matches!(marker, 0xc0 | 0xc1 | 0xc2) {
                let height = u32::from_be_bytes([0, 0, *data.get(marker_at + 4)?, *data.get(marker_at + 5)?]);
                let width = u32::from_be_bytes([0, 0, *data.get(marker_at + 6)?, *data.get(marker_at + 7)?]);
                return Some((width, height));
            }
            at = marker_at + 1 + segment;
        }
    }
    None
}

/// The upstream `_attached_image_result` reply: `{attached, path, count,
/// ...extra, ..._image_meta}`. Mercury stages a content-addressed snapshot,
/// so `path` is the staged snapshot path `file.attach` returns and
/// `prompt.submit` hands to the admitted turn, and `count` is the staged
/// set size.
fn attached_image_result(path: &str, name: &str, count: usize, data: &[u8], extra: &[(&str, Value)]) -> Value {
    let mut result = json!({
        "attached": true,
        "path": path,
        "count": count,
        "name": name,
    });
    for (key, value) in extra {
        result[key] = value.clone();
    }
    if let Some((width, height)) = image_dimensions(data) {
        result["width"] = json!(width);
        result["height"] = json!(height);
        // 512px tiles at ~85 tokens/tile (upstream's cross-provider hint).
        let tiles = if width > 0 && height > 0 {
            u64::from(width).div_ceil(512) * u64::from(height).div_ceil(512)
        } else {
            0
        };
        result["token_estimate"] = json!(tiles * 85);
    }
    result
}

impl Shared {
    /// Stage one image into `authority.staged` under the same
    /// native-route fence and member publication `attach_file` uses (the
    /// caller holds the admissions lock). `preview` is the attachment's
    /// identity computed without writing its blob; the staged caps are
    /// checked against it under the view lock, and `capture` (the blob
    /// write) runs only after they pass, so refused staging leaves no
    /// new blob file. Returns the staged snapshot path, the staged
    /// count, and the captured attachment.
    pub(super) fn stage_image(
        &self,
        session: &Arc<LiveSession>,
        peer: &Peer,
        summary: &SessionSummary,
        preview: &Attachment,
        capture: impl FnOnce() -> std::result::Result<Attachment, RpcError>,
    ) -> std::result::Result<(String, usize, Attachment), RpcError> {
        let mut view = lock(&session.view);
        crate::authority::require_attachment_route(&view, crate::peer_routes::initial_route_generation())?;
        self.member_session_publication(peer.member, summary, &["view_session", "attach_files"], || {
            let preview_key = preview.blob_path(&session.dir).to_string_lossy().into_owned();
            if let Some(error) = crate::authority::staged_cap_error(&view.authority.staged, &preview_key, preview) {
                return Err(error);
            }
            let attachment = capture()?;
            let key = attachment.blob_path(&session.dir).to_string_lossy().into_owned();
            // The capture closures re-derive the same identity from the
            // same in-memory bytes; re-check if one ever diverged.
            if attachment != *preview
                && let Some(error) = crate::authority::staged_cap_error(&view.authority.staged, &key, &attachment)
            {
                return Err(error);
            }
            if view.authority.staged.get(&key) != Some(&attachment) {
                let mut next = view.authority.clone();
                next.staged.insert(key.clone(), attachment.clone());
                next.persist(&session.writer, None)
                    .map_err(RpcError::internal)?;
                view.authority = next;
            }
            Ok((key, view.authority.staged.len(), attachment))
        })
    }

    /// Upstream `image.attach_bytes`: queue an image uploaded as base64
    /// (remote client); the reply mirrors `image.attach`.
    /// `content_base64` (or the `data` alias) carries the bytes;
    /// `filename` / `ext` only hint the extension — magic bytes decide the
    /// stored media type, and non-image content refuses.
    pub(super) async fn native_image_attach_bytes(&self, params: &Value, peer: &Peer) -> RpcResult {
        image_params(
            params,
            &["session_id", "profile", "content_base64", "data", "filename", "ext"],
            &["session_id"],
        )?;
        let raw = [optional_string(params, "content_base64")?, optional_string(params, "data")?]
            .into_iter()
            .flatten()
            .find(|value| !value.trim().is_empty())
            .map(str::to_owned)
            .ok_or_else(|| RpcError::invalid("content_base64 required"))?;
        let data = decode_image_base64(&raw)?;
        let filename = optional_string(params, "filename")?.unwrap_or("").to_owned();
        let ext_hint = optional_string(params, "ext")?
            .unwrap_or("")
            .trim()
            .to_ascii_lowercase();
        let ext_hint = if ext_hint.is_empty() || ext_hint.starts_with('.') {
            ext_hint
        } else {
            format!(".{ext_hint}")
        };
        let hint_name = if !filename.trim().is_empty() {
            filename.clone()
        } else if !ext_hint.is_empty() {
            format!("x{ext_hint}")
        } else {
            String::new()
        };
        let ext = sniff_image_ext(&data, &hint_name);
        if !IMAGE_EXTENSIONS.contains(&ext.as_str()) {
            return Err(RpcError::invalid("unsupported image extension"));
        }
        let name = if filename.trim().is_empty() {
            format!("image{ext}")
        } else {
            sanitize_image_name(&filename)
        };
        let (name, data) = prepare_image(name, data, &ext, data_url_declared_media(&raw))?;
        let preview = Attachment::preview_bytes(name.clone(), &data)
            .map_err(|e| RpcError::invalid(e.to_string()))?;
        let session = self.attached(params, peer).await?;
        let _admissions = lock(&self.admissions);
        self.require_admission()?;
        let summary = lock(&session.summary).clone();
        let (path, count, _) = self.stage_image(&session, peer, &summary, &preview, || {
            Attachment::capture_bytes(&session.dir, name.clone(), &data)
                .map_err(|e| RpcError::invalid(e.to_string()))
        })?;
        Ok(attached_image_result(
            &path,
            &name,
            count,
            &data,
            &[
                ("remainder", json!("")),
                ("text", json!(format!("[User attached image: {name}]"))),
                ("bytes", json!(data.len())),
            ],
        ))
    }

    /// Upstream `image.attach`: queue a gateway-visible image file for the
    /// next turn. The path names a file on this host, so only a
    /// local-native peer may ask — classified native-only like
    /// `kanban.run` and refused again here for members, scoped grants, and
    /// remote peers. Mercury stages a snapshot copy (like `file.attach`),
    /// so the reply `path` is the staged snapshot, not the host path.
    pub(super) async fn native_image_attach(&self, params: &Value, peer: &Peer) -> RpcResult {
        image_params(params, &["session_id", "profile", "path"], &["session_id", "path"])?;
        if peer.grant().is_some() || peer.member.is_some() || !peer.local_native {
            return Err(RpcError::new(
                4403,
                "permission_denied",
                "This needs the private profile client",
            ));
        }
        let raw = required_text(params, "path", "path required")?;
        let source = Path::new(&raw);
        if !source.is_file() {
            return Err(RpcError::invalid(format!("image not found: {raw}")));
        }
        let file_name = source
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default()
            .to_owned();
        let ext = extension_of(&file_name).unwrap_or_default();
        if !IMAGE_EXTENSIONS.contains(&ext.as_str()) {
            return Err(RpcError::invalid(format!("unsupported image: {file_name}")));
        }
        let session = self.attached(params, peer).await?;
        // Read and validate the host file in memory before any blob
        // write, so the extension-versus-magic check and the staged caps
        // both run ahead of capture.
        let (_, data) = Attachment::read_selected(source)
            .map_err(|e| RpcError::invalid(e.to_string()))?;
        let (file_name, data) = prepare_image(file_name, data, &ext, None)?;
        let preview = Attachment::preview_bytes(file_name.clone(), &data)
            .map_err(|e| RpcError::invalid(e.to_string()))?;
        let _admissions = lock(&self.admissions);
        self.require_admission()?;
        let summary = lock(&session.summary).clone();
        let (path, count, attachment) = self.stage_image(&session, peer, &summary, &preview, || {
            Attachment::capture_bytes(&session.dir, file_name.clone(), &data)
                .map_err(|e| RpcError::invalid(e.to_string()))
        })?;
        let name = attachment.name.clone();
        Ok(attached_image_result(
            &path,
            &name,
            count,
            &data,
            &[
                ("remainder", json!("")),
                ("text", json!(format!("[User attached image: {name}]"))),
            ],
        ))
    }

    /// Upstream `image.detach`: drop a queued image before the turn is
    /// sent. `path` is the staged snapshot path the attach reply returned;
    /// an unmatched path answers `detached: false`, never an error.
    pub(super) async fn native_image_detach(&self, params: &Value, peer: &Peer) -> RpcResult {
        image_params(params, &["session_id", "profile", "path"], &["session_id", "path"])?;
        let raw = required_text(params, "path", "path required")?;
        let session = self.attached(params, peer).await?;
        let _admissions = lock(&self.admissions);
        self.require_admission()?;
        let summary = lock(&session.summary).clone();
        let mut view = lock(&session.view);
        crate::authority::require_attachment_route(&view, crate::peer_routes::initial_route_generation())?;
        self.member_session_publication(peer.member, &summary, &["view_session", "attach_files"], || {
            let detached = view.authority.staged.contains_key(&raw);
            if detached {
                let mut next = view.authority.clone();
                next.staged.remove(&raw);
                next.persist(&session.writer, None)
                    .map_err(RpcError::internal)?;
                view.authority = next;
            }
            Ok(json!({
                "detached": detached,
                "count": view.authority.staged.len(),
            }))
        })
    }

}

fn clip_extension_media(ext: &str) -> Option<&'static str> {
    match ext {
        ".wav" => Some("audio/wav"),
        ".mp3" => Some("audio/mpeg"),
        _ => None,
    }
}

/// The wrapper's declared type and the base64 text of a payload. A bare payload declares nothing.
fn unwrap_data_url(raw: &str) -> std::result::Result<(Option<String>, &str), RpcError> {
    let text = raw.trim();
    if !text.get(..5).is_some_and(|head| head.eq_ignore_ascii_case("data:")) {
        return Ok((None, text));
    }
    let invalid = || RpcError::invalid("data is not valid base64");
    let (header, encoded) = text[5..].split_once(',').ok_or_else(invalid)?;
    let header = header.to_ascii_lowercase();
    let declared = header.strip_suffix(";base64").ok_or_else(invalid)?;
    let subtype = declared.strip_prefix("audio/").ok_or_else(invalid)?;
    if !subtype.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '+' | '-')) {
        return Err(invalid());
    }
    Ok((Some(declared.to_owned()), encoded))
}

/// The types a wrapper may call a clip of this media type.
fn declares(declared: &str, media: &str) -> bool {
    match media {
        "audio/wav" => matches!(declared, "audio/wav" | "audio/x-wav" | "audio/wave" | "audio/vnd.wave"),
        "audio/mpeg" => matches!(declared, "audio/mpeg" | "audio/mp3"),
        _ => false,
    }
}

impl Shared {
    /// The methods that stage an image or a clip for the next turn, or drop one.
    pub(super) async fn staging_method(&self, method: &str, params: &Value, peer: &Peer) -> RpcResult {
        match method {
            "image.attach" => self.native_image_attach(params, peer).await,
            "image.attach_bytes" => self.native_image_attach_bytes(params, peer).await,
            "image.detach" => self.native_image_detach(params, peer).await,
            "media.attach" => self.native_media_attach(params, peer).await,
            _ => self.native_media_attach_bytes(params, peer).await,
        }
    }

    /// Stage `data` as the clip `name`. `declared` is a type a wrapper claimed for it.
    async fn stage_clip(&self, params: &Value, peer: &Peer, name: String, data: &[u8], declared: Option<&str>) -> RpcResult {
        let invalid = |error: anyhow::Error| RpcError::invalid(error.to_string());
        let media = Attachment::validate_bytes(&name, data).map_err(invalid)?;
        if !media.starts_with("audio/") {
            return Err(RpcError::invalid(format!("unsupported audio: {name}")));
        }
        let honest_name = extension_of(&name).is_none_or(|ext| clip_extension_media(&ext) == Some(media));
        if !honest_name || declared.is_some_and(|declared| !declares(declared, media)) {
            return Err(RpcError::invalid(format!("declared audio type does not match the clip: {name}")));
        }
        let preview = Attachment::preview_bytes(name.clone(), data).map_err(invalid)?;
        let session = self.attached(params, peer).await?;
        let _admissions = lock(&self.admissions);
        self.require_admission()?;
        let summary = lock(&session.summary).clone();
        let (path, count, clip) = self.stage_image(&session, peer, &summary, &preview, || {
            Attachment::capture_bytes(&session.dir, name.clone(), data).map_err(invalid)
        })?;
        Ok(json!({
            "attached": true,
            "kind": "audio",
            "path": path,
            "mime": media,
            "name": name,
            "count": count,
            "bytes": data.len(),
            "seconds": clip.clip_seconds(),
            "remainder": "",
        }))
    }

    /// Upstream `media.attach`: stage a clip from a file on this host, so only the local-native
    /// peer may ask. The reply `path` is the staged snapshot, not the host path.
    pub(super) async fn native_media_attach(&self, params: &Value, peer: &Peer) -> RpcResult {
        image_params(params, &["session_id", "profile", "path"], &["session_id", "path"])?;
        if peer.grant().is_some() || peer.member.is_some() || !peer.local_native {
            return Err(RpcError::new(4403, "permission_denied", "This needs the private profile client"));
        }
        let raw = required_text(params, "path", "path required")?;
        let source = Path::new(&raw);
        if !source.is_file() {
            return Err(RpcError::invalid(format!("audio not found: {raw}")));
        }
        let name = source.file_name().and_then(|name| name.to_str()).unwrap_or_default().to_owned();
        if extension_of(&name).and_then(|ext| clip_extension_media(&ext)).is_none() {
            return Err(RpcError::invalid(format!("unsupported audio: {name}")));
        }
        let opened = std::fs::File::open(source).map_err(|error| RpcError::invalid(error.to_string()))?;
        let data = Attachment::read_validated(&name, opened).map_err(|error| RpcError::invalid(error.to_string()))?;
        self.stage_clip(params, peer, name, &data, None).await
    }

    /// Upstream `media.attach_bytes`: stage a clip uploaded as base64 (`content_base64` or the
    /// `data` alias, with an optional `data:audio/...;base64,` wrapper), for any peer that may
    /// attach files to the session. `filename` and `ext` only name the clip.
    pub(super) async fn native_media_attach_bytes(&self, params: &Value, peer: &Peer) -> RpcResult {
        image_params(params, &["session_id", "profile", "content_base64", "data", "filename", "ext"], &["session_id"])?;
        let raw = [optional_string(params, "content_base64")?, optional_string(params, "data")?]
            .into_iter()
            .flatten()
            .find(|value| !value.trim().is_empty())
            .ok_or_else(|| RpcError::invalid("content_base64 required"))?;
        let (declared, encoded) = unwrap_data_url(raw)?;
        let data = decode_base64_payload(encoded).map_err(|error| match error {
            PayloadError::Invalid(message) => RpcError::invalid(message),
            PayloadError::Empty => RpcError::invalid("audio is empty"),
            PayloadError::TooLarge(size) => RpcError::invalid(format!(
                "audio too large ({size} bytes; cap is {} MiB)",
                mercury_engine::MAX_ATTACHMENT_BYTES / (1024 * 1024)
            )),
        })?;
        let filename = optional_string(params, "filename")?.unwrap_or("").trim();
        let ext = optional_string(params, "ext")?.unwrap_or("").trim().trim_start_matches('.').to_ascii_lowercase();
        let name = match (filename.is_empty(), ext.is_empty()) {
            (false, _) => sanitize_image_name(filename),
            (true, false) => sanitize_image_name(&format!("audio.{ext}")),
            // Unnamed: the bytes name it, and anything that is not a clip is refused below.
            (true, true) if data.starts_with(b"RIFF") => "audio.wav".into(),
            (true, true) => "audio.mp3".into(),
        };
        self.stage_clip(params, peer, name, &data, declared.as_deref()).await
    }
}

// Upstream `pdf.attach`: render a PDF's pages to PNG through the optional
// stock document plugin (which uses the host's `pdftoppm` renderer; a
// missing renderer answers 5028) and queue each page as an image in the
// session's staged set, exactly like `image.attach` / `image.attach_bytes`
// stage one image. Core owns the attachment limits, staging, cleanup,
// credentials and provider selection; the plugin only checks renderer
// availability and renders pages. The host-`path` variant names a file on
// this host, so it is local-native only; the base64 variant stages through
// the session like `image.attach_bytes` (members behind the `attach_files`
// publication gate). Every page is previewed and folded against the staged
// caps before any page is captured, so a refused call stages nothing.
// Renderer output and paths never reach error text.

/// Upstream `_PDF_ATTACH_MAX_BYTES` / `_PDF_ATTACH_MAX_PAGES`.
const PDF_MAX_PAGES: u32 = 25;
const PDF_RENDER_TIMEOUT: Duration = Duration::from_secs(120);
const RENDERER_MISSING: &str = "pdftoppm not installed (poppler-utils package required)";

fn render_failed(message: &'static str) -> RpcError {
    RpcError::new(5028, "render_failed", message)
}

/// Decode a base64 PDF payload under the PDF cap. An optional
/// `data:application/pdf;base64,` wrapper and all whitespace are
/// stripped, mirroring the image payload decoder; the cap refuses
/// before decoding when the base64 text is already too long. Error
/// texts are static apart from a byte count.
fn decode_pdf_base64(raw: &str) -> std::result::Result<Vec<u8>, RpcError> {
    let mut text = raw.trim();
    if text
        .get(..5)
        .is_some_and(|head| head.eq_ignore_ascii_case("data:"))
    {
        let rest = &text[5..];
        let valid = rest.find(',').is_some_and(|comma| {
            let header = &rest[..comma];
            const MIME: &str = "application/pdf";
            const SUFFIX: &str = ";base64";
            header.len() == MIME.len() + SUFFIX.len()
                && header
                    .get(..MIME.len())
                    .is_some_and(|head| head.eq_ignore_ascii_case(MIME))
                && header
                    .get(MIME.len()..)
                    .is_some_and(|tail| tail.eq_ignore_ascii_case(SUFFIX))
        });
        if !valid {
            return Err(RpcError::invalid("data is not valid base64"));
        }
        text = &rest[rest.find(',').unwrap() + 1..];
    }
    let cleaned: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    let cap = PDF_INLINE_MAX_BYTES;
    let padding = cleaned.len() - cleaned.trim_end_matches('=').len();
    if padding > 2 {
        return Err(RpcError::invalid("data is not valid base64"));
    }
    if cleaned.len() > 4 * cap.div_ceil(3) {
        let estimate = cleaned
            .len()
            .saturating_mul(3)
            .saturating_div(4)
            .saturating_sub(padding);
        return Err(RpcError::invalid(format!(
            "PDF too large ({estimate} bytes; cap is {} MiB)",
            PDF_INLINE_MAX_BYTES / (1024 * 1024)
        )));
    }
    let data = STANDARD
        .decode(&cleaned)
        .map_err(|_| RpcError::invalid("data is not valid base64"))?;
    if data.is_empty() {
        return Err(RpcError::invalid("decoded PDF is empty"));
    }
    if data.len() > cap {
        return Err(RpcError::invalid(format!(
            "PDF too large ({} bytes; cap is {} MiB)",
            data.len(),
            PDF_INLINE_MAX_BYTES / (1024 * 1024)
        )));
    }
    if !data.starts_with(b"%PDF-") {
        return Err(RpcError::invalid("payload is not a PDF"));
    }
    Ok(data)
}

/// Upstream `_pdf_page_range`: 1-based inclusive bounds under the
/// per-call page cap. Only JSON integers count; floats and strings
/// refuse instead of truncating.
fn pdf_page_range(params: &Value) -> std::result::Result<(u32, u32), RpcError> {
    let integer = |name: &str| -> std::result::Result<Option<u64>, RpcError> {
        match params.get(name) {
            None | Some(Value::Null) => Ok(None),
            Some(value) => value
                .as_u64()
                .map(Some)
                .ok_or_else(|| RpcError::invalid("first_page and last_page must be integers")),
        }
    };
    let first = integer("first_page")?.unwrap_or(1);
    if first < 1 {
        return Err(RpcError::invalid("first_page must be >= 1"));
    }
    let first = u32::try_from(first)
        .map_err(|_| RpcError::invalid("page range exceeds cap of 25 pages per attach call"))?;
    let last = match integer("last_page")? {
        Some(last) => u32::try_from(last)
            .map_err(|_| RpcError::invalid("page range exceeds cap of 25 pages per attach call"))?,
        None => first.checked_add(PDF_MAX_PAGES - 1).ok_or_else(|| {
            RpcError::invalid("page range exceeds cap of 25 pages per attach call")
        })?,
    };
    if last < first {
        return Err(RpcError::invalid("last_page must be >= first_page"));
    }
    if last - first + 1 > PDF_MAX_PAGES {
        return Err(RpcError::invalid(
            "page range exceeds cap of 25 pages per attach call",
        ));
    }
    Ok((first, last))
}

/// Fold every previewed page against the staged caps the way
/// sequential staging would, but before anything is captured: a page
/// set that cannot fit whole refuses here and stages nothing.
fn previews_fit(
    session_dir: &Path,
    staged: &BTreeMap<String, Attachment>,
    previews: &[Attachment],
) -> std::result::Result<BTreeMap<String, Attachment>, RpcError> {
    let mut virtual_staged = staged.clone();
    for preview in previews {
        let key = preview
            .blob_path(session_dir)
            .to_string_lossy()
            .into_owned();
        if let Some(error) = crate::authority::staged_cap_error(&virtual_staged, &key, preview) {
            return Err(error);
        }
        virtual_staged.insert(key, preview.clone());
    }
    Ok(virtual_staged)
}

struct PdfSource {
    /// The PDF to render: the caller's host file (canonicalized) for
    /// the path variant, the tempdir materialization for bytes.
    render_path: PathBuf,
    display_name: String,
}

impl Shared {
    // Hold the same publication gate as an image upload for the entire batch.
    fn stage_pdf_pages(
        &self,
        session: &Arc<LiveSession>,
        peer: &Peer,
        rendered: &[crate::stock_plugins::RenderedPage],
        previews: &[Attachment],
    ) -> std::result::Result<usize, RpcError> {
        let summary = lock(&session.summary).clone();
        let mut view = lock(&session.view);
        crate::authority::require_attachment_route(&view, crate::peer_routes::initial_route_generation())?;
        let mut created = Vec::new();
        let result = self.member_session_publication(peer.member, &summary, &["view_session", "attach_files"], || {
            let mut next = view.authority.clone();
            next.staged = previews_fit(&session.dir, &next.staged, previews)?;
            for (page, preview) in rendered.iter().zip(previews) {
                let opened = std::fs::File::open(&page.path)
                    .map_err(|_| RpcError::invalid("rendered PDF page could not be read"))?;
                let data = Attachment::read_validated(&preview.name, opened)
                    .map_err(|_| RpcError::invalid("rendered PDF page could not be read"))?;
                let (attachment, fresh) = Attachment::capture_bytes_with_status(&session.dir, preview.name.clone(), &data)
                    .map_err(|_| RpcError::internal("could not store rendered PDF page"))?;
                if fresh { created.push(attachment.blob_path(&session.dir)); }
                if attachment != *preview {
                    return Err(RpcError::invalid("rendered PDF page changed before staging"));
                }
            }
            if next.staged != view.authority.staged {
                next.persist(&session.writer, None).map_err(RpcError::internal)?;
                view.authority = next;
            }
            Ok(view.authority.staged.len())
        });
        if result.is_err() {
            for path in created {
                let _ = std::fs::remove_file(path);
            }
        }
        result
    }

    /// Upstream `pdf.attach`: render the PDF's pages to PNG and queue
    /// them as images for the next turn, staged through the same
    /// session authority as `image.attach*`.
    pub(super) async fn native_pdf_attach(&self, params: &Value, peer: &Peer) -> RpcResult {
        let Some(plugin) = self.document_plugin else {
            return Err(RpcError::new(
                -32601,
                "method_not_found",
                "Method not implemented by the Rust gateway: pdf.attach",
            ));
        };
        image_params(
            params,
            &[
                "session_id",
                "profile",
                "path",
                "content_base64",
                "data",
                "filename",
                "first_page",
                "last_page",
            ],
            &["session_id"],
        )?;
        let raw_path = optional_string(params, "path")?
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let raw_b64 = [
            optional_string(params, "content_base64")?,
            optional_string(params, "data")?,
        ]
        .into_iter()
        .flatten()
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(str::to_owned);
        if raw_path.is_none() && raw_b64.is_none() {
            return Err(RpcError::invalid("path or content_base64 required"));
        }
        // The path variant reads a host file: local-native only, and
        // refused before the session resolves or the filesystem is
        // touched, exactly like `image.attach`.
        if raw_b64.is_none()
            && (peer.grant().is_some() || peer.member.is_some() || !peer.local_native)
        {
            return Err(RpcError::new(
                4403,
                "permission_denied",
                "This needs the private profile client",
            ));
        }
        let session = self.attached(params, peer).await?;
        let (first_page, last_page) = pdf_page_range(params)?;
        if !(plugin.available)() {
            return Err(render_failed(RENDERER_MISSING));
        }
        let temp = tempfile::tempdir()
            .map_err(|_| RpcError::internal("could not create a staging directory"))?;
        let temp_dir = temp.path().to_owned();
        let (source, rendered) = {
            let dir = temp_dir.clone();
            let params = params.clone();
            tokio::task::spawn_blocking(move || {
                let source = blocking_source(raw_path, raw_b64, &params, &dir)?;
                let rendered = (plugin.render)(
                    &source.render_path,
                    &dir,
                    first_page,
                    last_page,
                    PDF_RENDER_TIMEOUT,
                )
                .map_err(|error| render_failed(error.message))?;
                Ok::<_, RpcError>((source, rendered))
            })
            .await
            .map_err(|error| RpcError::internal(error.to_string()))??
        };
        // Preview every rendered page (bounded read, magic-byte
        // validation, dimensions) before staging any of them.
        let mut previews: Vec<Attachment> = Vec::with_capacity(rendered.len());
        let mut dimensions: Vec<Option<(u32, u32)>> = Vec::with_capacity(rendered.len());
        for page in &rendered {
            let name = format!("pdf_p{}.png", page.page);
            let opened = std::fs::File::open(&page.path)
                .map_err(|_| RpcError::invalid("rendered PDF page could not be read"))?;
            let data = Attachment::read_validated(&name, opened)
                .map_err(|_| RpcError::invalid("rendered PDF page could not be read"))?;
            let media = Attachment::validate_bytes(&name, &data)
                .map_err(|_| RpcError::invalid("rendered PDF page is not a readable image"))?;
            if media != "image/png" {
                return Err(RpcError::invalid(
                    "rendered PDF page is not a readable image",
                ));
            }
            previews.push(
                Attachment::preview_bytes(name, &data)
                    .map_err(|_| RpcError::invalid("rendered PDF page is not a readable image"))?,
            );
            dimensions.push(image_dimensions(&data));
        }
        let _admissions = lock(&self.admissions);
        self.require_admission()?;
        let count = self.stage_pdf_pages(&session, peer, &rendered, &previews)?;
        let mut pages: Vec<Value> = Vec::with_capacity(rendered.len());
        for (index, (page, attachment)) in rendered.iter().zip(&previews).enumerate() {
            let staged_path = attachment.blob_path(&session.dir).to_string_lossy().into_owned();
            let mut entry = json!({
                "path": staged_path,
                "page": page.page,
                "name": attachment.name.clone(),
            });
            if let Some((width, height)) = dimensions[index] {
                entry["width"] = json!(width);
                entry["height"] = json!(height);
                let tiles = if width > 0 && height > 0 {
                    usize::try_from(width).unwrap_or(usize::MAX).div_ceil(512)
                        * usize::try_from(height).unwrap_or(usize::MAX).div_ceil(512)
                } else {
                    0
                };
                entry["token_estimate"] = json!(tiles * 85);
            }
            pages.push(entry);
        }
        let pages_attached = pages.len();
        Ok(json!({
            "attached": true,
            "filename": source.display_name,
            "pages_attached": pages_attached,
            "pages": pages,
            "count": count,
            "text": format!(
                "[User attached PDF: {} ({pages_attached} page(s))]",
                source.display_name
            ),
        }))
    }
}

/// Materialize the PDF to render and its display name. The bytes
/// variant decodes under the PDF cap into the tempdir; the path
/// variant canonicalizes the host file (so `pdftoppm` never sees a
/// leading-dash relative path) after the regular-file, suffix, and
/// size checks. Error texts are fixed: the caller's path never echoes.
fn blocking_source(
    raw_path: Option<String>,
    raw_b64: Option<String>,
    params: &Value,
    temp_dir: &Path,
) -> std::result::Result<PdfSource, RpcError> {
    if let Some(raw) = raw_b64 {
        let data = decode_pdf_base64(&raw)?;
        let render_path = temp_dir.join("input.pdf");
        std::fs::write(&render_path, &data)
            .map_err(|_| RpcError::internal("could not stage the uploaded PDF"))?;
        let filename = optional_string(params, "filename")?
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let display_name = match filename {
            Some(name) => sanitize_image_name(name),
            None => "uploaded.pdf".to_owned(),
        };
        return Ok(PdfSource {
            render_path,
            display_name,
        });
    }
    let Some(raw) = raw_path else {
        return Err(RpcError::invalid("path or content_base64 required"));
    };
    let meta = std::fs::metadata(&raw).map_err(|_| RpcError::invalid("PDF not found"))?;
    if !meta.is_file() {
        return Err(RpcError::invalid("PDF not found"));
    }
    let canonical = std::fs::canonicalize(&raw).map_err(|_| RpcError::invalid("PDF not found"))?;
    let display_name = canonical
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    let is_pdf = canonical
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("pdf"));
    if !is_pdf {
        return Err(RpcError::invalid("not a PDF file"));
    }
    if meta.len() > PDF_MAX_BYTES {
        return Err(RpcError::invalid(format!(
            "PDF too large ({} bytes; cap is {} MiB)",
            meta.len(),
            PDF_MAX_BYTES / (1024 * 1024)
        )));
    }
    Ok(PdfSource {
        render_path: canonical,
        display_name: sanitize_image_name(&display_name),
    })
}


#[cfg(test)]
mod tests {
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
        data.extend_from_slice(&13u32.to_be_bytes());
        data.extend_from_slice(b"IHDR");
        data.extend_from_slice(&width.to_be_bytes());
        data.extend_from_slice(&height.to_be_bytes());
        data
    }

    #[test]
    fn base64_decode_strips_wrapper_and_whitespace_and_refuses_oversize_before_decoding() {
        let encoded = STANDARD.encode(png(2, 3));
        let wrapped = format!("data:image/png;base64,{} ", encoded);
        assert_eq!(decode_image_base64(&wrapped).unwrap(), png(2, 3));
        let spaced = format!("{} {}", &encoded[..4], &encoded[4..]);
        assert_eq!(decode_image_base64(&spaced).unwrap(), png(2, 3));
        assert_eq!(
            decode_image_base64("data:text/plain;base64,aGVsbG8=").unwrap_err().message,
            "data is not valid base64"
        );
        assert_eq!(
            decode_image_base64("!!!").unwrap_err().message,
            "data is not valid base64"
        );
        assert_eq!(decode_image_base64("").unwrap_err().message, "image is empty");
        let oversize = "A".repeat(4 * mercury_engine::MAX_ATTACHMENT_BYTES as usize / 3 + 8);
        let error = decode_image_base64(&oversize).unwrap_err();
        assert!(error.message.contains("image too large"), "{}", error.message);
    }

    #[test]
    fn base64_decode_refuses_all_padding_oversize_without_underflowing() {
        // Regression: an all-`=` payload longer than the cap made the
        // size estimate `len * 3 / 4 - padding` underflow (panic in
        // debug, wrap in release). It must refuse instead.
        let oversize = "=".repeat(4 * mercury_engine::MAX_ATTACHMENT_BYTES as usize / 3 + 8);
        let error = decode_image_base64(&oversize).unwrap_err();
        assert_eq!(error.message, "data is not valid base64");
        let wrapped = format!("data:image/png;base64,{oversize}");
        assert_eq!(decode_image_base64(&wrapped).unwrap_err().message, "data is not valid base64");
        // More than two padding characters refuse at any size; honest
        // padding still decodes.
        assert_eq!(decode_image_base64("aGVsbG8===").unwrap_err().message, "data is not valid base64");
        assert_eq!(decode_image_base64("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(data_url_declared_media("data:image/PNG;base64,AA==").as_deref(), Some("image/png"));
        assert_eq!(data_url_declared_media("aGVsbG8="), None);
    }

    #[test]
    fn dimensions_parse_each_container_and_omit_unknown() {
        assert_eq!(image_dimensions(&png(2, 3)), Some((2, 3)));
        let mut gif = b"GIF89a".to_vec();
        gif.extend_from_slice(&5u16.to_le_bytes());
        gif.extend_from_slice(&7u16.to_le_bytes());
        assert_eq!(image_dimensions(&gif), Some((5, 7)));
        // SOI, APP0 (len 4), then SOF0 (len 8): height 9, width 11.
        let jpeg = [
            0xff, 0xd8, 0xff, 0xe0, 0x00, 0x04, 0x00, 0x00, 0xff, 0xc0, 0x00, 0x08, 0x08, 0x00,
            0x09, 0x00, 0x0b,
        ];
        assert_eq!(image_dimensions(&jpeg), Some((11, 9)));
        // VP8X extended header: chunk size, flags+reserved (4 bytes),
        // then canvas width-1 and height-1 as LE24 at offsets 24 and 27.
        let mut webp = b"RIFF\x00\x00\x00\x00WEBPVP8X".to_vec();
        webp.extend_from_slice(&10u32.to_le_bytes());
        webp.extend_from_slice(&[0, 0, 0, 0]);
        webp.extend_from_slice(&599u32.to_le_bytes()[..3]);
        webp.extend_from_slice(&299u32.to_le_bytes()[..3]);
        assert_eq!(image_dimensions(&webp), Some((600, 300)));
        assert_eq!(image_dimensions(b"not an image"), None);
        let result = attached_image_result("/tmp/x", "x.png", 1, &png(2, 3), &[]);
        assert_eq!(result["token_estimate"], 85);
        let result = attached_image_result("/tmp/x", "x.png", 1, b"junk", &[]);
        assert!(result.get("width").is_none());
    }

    #[test]
    fn sniff_prefers_the_filename_hint_then_magic_then_png() {
        assert_eq!(sniff_image_ext(&png(1, 1), "photo.JPG"), ".jpg");
        assert_eq!(sniff_image_ext(&png(1, 1), ""), ".png");
        assert_eq!(sniff_image_ext(b"plain text", "notes"), ".png");
        assert_eq!(sanitize_image_name("/tmp/../evil.png"), "evil.png");
        assert_eq!(sanitize_image_name(".."), "attachment");
    }

}

#[cfg(test)]
mod pdf_tests {
    use super::*;

    #[test]
    fn page_range_defaults_and_caps() {
        assert_eq!(pdf_page_range(&json!({})).unwrap(), (1, 25));
        assert_eq!(pdf_page_range(&json!({"first_page":3})).unwrap(), (3, 27));
        assert_eq!(
            pdf_page_range(&json!({"first_page":2,"last_page":5})).unwrap(),
            (2, 5)
        );
        assert!(pdf_page_range(&json!({"first_page":0})).is_err());
        assert!(pdf_page_range(&json!({"first_page":5,"last_page":4})).is_err());
        assert!(pdf_page_range(&json!({"first_page":1,"last_page":26})).is_err());
        assert!(pdf_page_range(&json!({"first_page":1.5})).is_err());
        assert!(pdf_page_range(&json!({"first_page":"1"})).is_err());
        assert!(pdf_page_range(&json!({"last_page":true})).is_err());
        assert!(pdf_page_range(&json!({"first_page":u64::MAX})).is_err());
        assert!(pdf_page_range(&json!({"first_page":2,"last_page":u64::MAX})).is_err());
        assert!(pdf_page_range(&json!({"first_page":u64::from(u32::MAX)})).is_err());
        assert_eq!(
            pdf_page_range(&json!({"first_page":null,"last_page":null})).unwrap(),
            (1, 25)
        );
    }

    #[test]
    fn decode_refuses_non_pdf_and_bad_base64() {
        let text = STANDARD.encode(b"not a pdf at all");
        let refused = decode_pdf_base64(&text).unwrap_err();
        assert_eq!(refused.message, "payload is not a PDF", "{refused:?}");
        assert!(decode_pdf_base64("!!!").is_err());
        assert!(decode_pdf_base64("").is_err());
        let pdf = STANDARD.encode(b"%PDF-1.4 fixture");
        assert!(decode_pdf_base64(&pdf).unwrap().starts_with(b"%PDF-"));
        let wrapped = format!("data:application/pdf;base64,{pdf}");
        assert!(decode_pdf_base64(&wrapped).is_ok());
        let wrong_wrap = format!("data:image/png;base64,{pdf}");
        assert!(decode_pdf_base64(&wrong_wrap).is_err());
    }

    #[test]
    fn previews_fold_refuses_over_cap_sets_before_staging() {
        let dir = tempfile::tempdir().unwrap();
        let png = |seed: u8, size: usize| {
            let mut data = b"\x89PNG\r\n\x1a\n".to_vec();
            data.resize(size.max(8), seed);
            Attachment::preview_bytes("page.png".into(), &data).unwrap()
        };
        let previews: Vec<Attachment> = (0..3).map(|index| png(index, 3 * 1024 * 1024)).collect();
        // Two 3 MiB pages fit the 8 MiB combined cap; the third does not.
        assert!(previews_fit(dir.path(), &BTreeMap::new(), &previews[..2]).is_ok());
        let refused = previews_fit(dir.path(), &BTreeMap::new(), &previews).unwrap_err();
        assert!(refused.message.contains("combined limit"), "{refused:?}");
        // Identical pages fold to one staged snapshot, never a refusal.
        let duplicate = png(7, 1024);
        assert!(
            previews_fit(
                dir.path(),
                &BTreeMap::new(),
                &[duplicate.clone(), duplicate]
            )
            .is_ok()
        );
    }
}
