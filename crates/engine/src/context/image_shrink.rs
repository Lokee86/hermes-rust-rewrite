//! Shrink inline images when a provider refuses a request for its size in bytes.
//!
//! A request body can exceed a provider's byte cap while the token estimate stays comfortably
//! inside the context window: inline images cost a fixed token estimate whatever their base64
//! length. This module re-encodes the inline images of the wire request to JPEG, remembers the
//! result per route so later tool rounds and retried requests reuse the same bytes, and decides
//! how many times a byte-cap refusal may retry before the caller compacts or reports the turn as
//! too large. Stored attachments, the base messages and the conversation history are never
//! modified: every write happens in the route-specific request copy built from them.

use crate::provider::Provider;
use base64::{Engine, engine::general_purpose::STANDARD};
use fancy_regex::Regex;
use image::{
    DynamicImage,
    codecs::jpeg::JpegEncoder,
    imageops::{self, FilterType},
};
use ring::digest::{SHA256, digest};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet, VecDeque},
    sync::LazyLock,
};

const IMAGE_SHRINK_TARGET_BYTES: usize = 4 * 1024 * 1024;
const MIN_413_IMAGE_BYTES: usize = 256 * 1024;
const MIN_413_PER_IMAGE_BYTES: usize = 128 * 1024;
const DEFAULT_413_TOTAL_IMAGE_BUDGET: usize = 4 * 1024 * 1024;
const AGGRESSIVE_413_TOTAL_IMAGE_BUDGET: usize = 1536 * 1024;
const PAYLOAD_LIMIT_MIN_BYTES: usize = 64 * 1024;
const PAYLOAD_LIMIT_MAX_BYTES: usize = 512 * 1024 * 1024;
const SHRUNK_IMAGE_CACHE_MAX: usize = 32;
const MAX_SHRINK_ATTEMPTS: u8 = 2;
const MAX_IMAGE_DIMENSION: u32 = 8000;
const MAX_ENCODE_STEPS: u8 = 8;
const JPEG_QUALITY: u8 = 80;
const JPEG_PREFIX: &str = "data:image/jpeg;base64,";

/// Describe a parsed limit in the largest binary unit that divides it exactly.
fn describe_limit(limit: usize) -> String {
    if limit % (1024 * 1024) == 0 {
        format!("{} MB", limit / (1024 * 1024))
    } else if limit % 1024 == 0 {
        format!("{} KB", limit / 1024)
    } else {
        format!("{limit} bytes")
    }
}

/// The status and parsed cap from a byte-cap refusal, without echoing the provider's text.
fn limit_detail(error: &anyhow::Error) -> String {
    let status = crate::provider::error_status(error);
    let limit = parse_payload_limit_bytes(&format!("{error:#}"));
    let mut detail = Vec::new();
    if let Some(status) = status { detail.push(format!("HTTP {status}")); }
    if let Some(limit) = limit { detail.push(format!("limit {}", describe_limit(limit))); }
    if detail.is_empty() { String::new() } else { format!(" ({})", detail.join(", ")) }
}

/// A turn whose single newest user message alone reaches the provider's declared byte cap.
pub(crate) fn single_turn_too_large_message(error: &anyhow::Error) -> String {
    format!(
        "This message alone exceeds the provider's request size limit{}, so older context was not compressed. Shorten it or attach fewer images.",
        limit_detail(error),
    )
}

/// A request that stays over the byte cap after reducing inline images and older context.
pub(crate) fn request_too_large_message(error: &anyhow::Error) -> String {
    format!(
        "This request is too large for the provider even after reducing its inline images and older context{}. Shorten the message or start a new conversation.",
        limit_detail(error),
    )
}

static BYTE_SIZE: LazyLock<Regex> = LazyLock::new(|| {
    // Do not read the tail of a malformed grouping or decimal comma as a second size.
    Regex::new(r"(?i)(?<![0-9][,.])\b((?:[1-9][0-9]{0,2}(?:,[0-9]{3})+|[0-9]+)(?:\.[0-9]+)?)\s*(bytes?|kib|kb|mib|mb|gib|gb)\b")
        .expect("byte size")
});

/// Parse a provider-declared request-body byte cap from an error message, or `None`.
///
/// When a message names both the sent size and the cap (e.g. `"18.5 MB exceeds 10 MB"`), the
/// smaller plausible size is the cap because the refusal fires only above it.
pub(crate) fn parse_payload_limit_bytes(message: &str) -> Option<usize> {
    let mut smallest: Option<usize> = None;
    for captured in BYTE_SIZE.captures_iter(message).flatten() {
        let Some(value) = captured.get(1).and_then(|value| value.as_str().replace(',', "").parse::<f64>().ok()) else { continue };
        let Some(unit) = captured.get(2).map(|value| value.as_str().to_ascii_lowercase()) else { continue };
        let multiplier = if unit.starts_with('g') {
            1024 * 1024 * 1024
        } else if unit.starts_with('m') {
            1024 * 1024
        } else if unit.starts_with('k') {
            1024
        } else {
            1
        };
        let size = (value * multiplier as f64) as usize;
        if (PAYLOAD_LIMIT_MIN_BYTES..=PAYLOAD_LIMIT_MAX_BYTES).contains(&size) {
            smallest = Some(smallest.map_or(size, |current| current.min(size)));
        }
    }
    smallest
}

fn url_digest(url: &str) -> [u8; 32] {
    let value = digest(&SHA256, url.as_bytes());
    let mut key = [0u8; 32];
    key.copy_from_slice(value.as_ref());
    key
}

struct ShrunkEntry {
    digest: [u8; 32],
    url: String,
}

/// Route-scoped memory of shrunk data URLs, bounded and preferring entries still in a request.
#[derive(Default)]
pub(crate) struct ImageShrinks {
    routes: HashMap<[u8; 32], VecDeque<ShrunkEntry>>,
}

impl ImageShrinks {
    /// Replay remembered shrinks for this route onto the request copy, returning how many
    /// image parts changed.
    pub(crate) fn apply(&self, messages: &mut [Value], provider: &Provider) -> usize {
        let Some(entries) = self.routes.get(&provider.route_identity()) else { return 0 };
        let mut replaced = 0;
        for (slot, url) in image_slots(messages) {
            let digest = url_digest(&url);
            if let Some(entry) = entries.iter().find(|entry| entry.digest == digest) {
                write_url(messages, slot, &entry.url);
                replaced += 1;
            }
        }
        replaced
    }

    /// Remember replacements keyed by the URL the request carried before shrinking. A second
    /// pass on an already shrunk image updates the original key in place, and entries still
    /// present in `active` are kept while older unused entries are evicted.
    pub(crate) fn record(&mut self, provider: &Provider, replacements: &[(String, String)], active: &[String]) {
        let usable: Vec<&(String, String)> = replacements.iter()
            .filter(|(original, shrunk)| !original.is_empty() && !shrunk.is_empty() && original != shrunk)
            .collect();
        if usable.is_empty() { return; }
        let entries = self.routes.entry(provider.route_identity()).or_default();
        let mut touched: HashSet<[u8; 32]> = HashSet::new();
        // Each slot was shrunk from the input of this pass. Only outputs from an
        // earlier pass can be chain links. Visit each old entry once, before
        // inserting direct mappings, even if several slots share the same bytes.
        let mut chained = HashSet::new();
        for entry in entries.iter_mut() {
            if let Some((original, shrunk)) = usable.iter().rev().copied()
                .find(|(source, _)| source == &entry.url)
            {
                chained.insert(original.as_str());
                entry.url.clone_from(shrunk);
                touched.insert(entry.digest);
            }
        }
        for (original, shrunk) in usable {
            if chained.contains(original.as_str()) { continue; }
            let digest = url_digest(original);
            if let Some(entry) = entries.iter_mut().find(|entry| entry.digest == digest) {
                entry.url.clone_from(shrunk);
                touched.insert(digest);
            } else {
                entries.push_back(ShrunkEntry { digest, url: shrunk.clone() });
                touched.insert(digest);
            }
        }
        let active_digests: HashSet<[u8; 32]> = active.iter().map(|url| url_digest(url)).collect();
        let active_urls: HashSet<&str> = active.iter().map(String::as_str).collect();
        let existing = std::mem::take(entries);
        for entry in &existing {
            if active_digests.contains(&entry.digest) || active_urls.contains(entry.url.as_str()) {
                touched.insert(entry.digest);
            }
        }
        let mut kept = VecDeque::with_capacity(existing.len());
        let mut moved = VecDeque::new();
        for entry in existing {
            if touched.contains(&entry.digest) { moved.push_back(entry); } else { kept.push_back(entry); }
        }
        kept.extend(moved);
        let cap = SHRUNK_IMAGE_CACHE_MAX.max(touched.len());
        let excess = kept.len().saturating_sub(cap);
        kept.drain(..excess);
        *entries = kept;
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Slot {
    Content { message: usize, part: usize },
    ToolMedia { message: usize, part: usize },
}

fn content_image_url(part: &Value) -> Option<String> {
    let url = match part["type"].as_str() {
        Some("image_url" | "input_image") => match &part["image_url"] {
            Value::String(url) => url.as_str(),
            Value::Object(object) => object.get("url")?.as_str()?,
            _ => return None,
        },
        _ => return None,
    };
    url.starts_with("data:").then(|| url.to_owned())
}

fn tool_media_image_url(part: &Value) -> Option<String> {
    if part["type"] != "media" { return None; }
    let mime = part["mime"].as_str().filter(|mime| mime.starts_with("image/"))?;
    let data = part["data"].as_str()?;
    Some(format!("data:{mime};base64,{data}"))
}

/// Inline image parts of a canonical request: message content images and tool media images.
fn image_slots(messages: &[Value]) -> Vec<(Slot, String)> {
    let mut slots = Vec::new();
    for (message, value) in messages.iter().enumerate() {
        if let Some(parts) = value["content"].as_array() {
            for (part, value) in parts.iter().enumerate() {
                if let Some(url) = content_image_url(value) {
                    slots.push((Slot::Content { message, part }, url));
                }
            }
        }
        if let Some(parts) = value["tool_media"]["parts"].as_array() {
            for (part, value) in parts.iter().enumerate() {
                if let Some(url) = tool_media_image_url(value) {
                    slots.push((Slot::ToolMedia { message, part }, url));
                }
            }
        }
    }
    slots
}

fn data_url_parts(url: &str) -> Option<(&str, &str)> {
    let rest = url.strip_prefix("data:")?;
    let (header, data) = rest.split_once(',')?;
    let mime = header.strip_suffix(";base64")?;
    mime.starts_with("image/").then_some((mime, data))
}

/// Replace one image part's payload in place, preserving its position and type shape. A slot
/// collected from `image_slots` always has a writable shape.
fn write_url(messages: &mut [Value], slot: Slot, url: &str) {
    match slot {
        Slot::Content { message, part } => {
            let Some(part) = messages.get_mut(message).and_then(|value| value["content"].get_mut(part)) else { return };
            let Some(image) = part.get_mut("image_url") else { return };
            if image.is_object() {
                image["url"] = Value::String(url.to_owned());
            } else if image.is_string() {
                *image = Value::String(url.to_owned());
            }
        }
        Slot::ToolMedia { message, part } => {
            let Some(part) = messages
                .get_mut(message)
                .and_then(|value| value["tool_media"]["parts"].get_mut(part))
            else { return };
            let Some((mime, data)) = data_url_parts(url) else { return };
            part["mime"] = Value::String(mime.to_owned());
            part["data"] = Value::String(data.to_owned());
        }
    }
}

enum ShrinkOutcome {
    Unchanged,
    Shrunk(String),
    Failed,
}

fn bytes_fit(over_bytes: bool, candidate_len: usize, original_len: usize) -> bool {
    !over_bytes || candidate_len < original_len
}

fn shrink_data_url(url: &str, target_bytes: usize) -> ShrinkOutcome {
    if !url.starts_with("data:") { return ShrinkOutcome::Unchanged; }
    let over_bytes = url.len() > target_bytes;
    let failed_here = if over_bytes { ShrinkOutcome::Failed } else { ShrinkOutcome::Unchanged };
    let Some(raw) = data_url_parts(url).and_then(|(_, data)| STANDARD.decode(data).ok()) else {
        return failed_here;
    };
    let Ok(image) = image::load_from_memory(&raw) else { return failed_here };
    let width = image.width();
    let height = image.height();
    let over_dims = width > MAX_IMAGE_DIMENSION || height > MAX_IMAGE_DIMENSION;
    if !over_bytes && !over_dims { return ShrinkOutcome::Unchanged; }
    let candidate = encode_within(image, target_bytes);
    if bytes_fit(over_bytes, candidate.len(), url.len()) {
        ShrinkOutcome::Shrunk(candidate)
    } else {
        ShrinkOutcome::Failed
    }
}

fn encode_within(image: DynamicImage, target_bytes: usize) -> String {
    let source_width = image.width();
    let source_height = image.height();
    let longest = source_width.max(source_height).max(1);
    let mut scale = (MAX_IMAGE_DIMENSION as f64 / longest as f64).min(1.0);
    let rgb = image.to_rgb8();
    let mut best: Option<String> = None;
    for _ in 0..MAX_ENCODE_STEPS {
        let width = ((source_width as f64 * scale).round() as u32).max(1);
        let height = ((source_height as f64 * scale).round() as u32).max(1);
        let resized = imageops::resize(&rgb, width, height, FilterType::Triangle);
        let mut encoded = Vec::new();
        let mut encoder = JpegEncoder::new_with_quality(&mut encoded, JPEG_QUALITY);
        encoder.encode_image(&resized).expect("encode jpeg");
        let url = format!("{JPEG_PREFIX}{}", STANDARD.encode(&encoded));
        best = best.into_iter().chain(std::iter::once(url)).min_by_key(|candidate| candidate.len());
        if best.as_ref().is_some_and(|current| current.len() <= target_bytes) { break; }
        let ratio = (target_bytes as f64 / best.as_ref().expect("encoded candidate").len() as f64).sqrt();
        scale = (scale * ratio).min(scale * 0.9);
    }
    best.expect("encoded at least once")
}

/// A per-image ceiling that fits `lengths` within `total_budget` without taxing small parts.
fn water_fill(lengths: &[usize], total_budget: usize, min_per_image: usize) -> Option<usize> {
    let mut pending: Vec<usize> = lengths.to_vec();
    pending.sort_unstable();
    let mut remaining = total_budget;
    for (index, size) in pending.iter().enumerate() {
        let share = remaining / (pending.len() - index);
        if *size <= share {
            remaining -= size;
        } else {
            let target = min_per_image.max(share.min(IMAGE_SHRINK_TARGET_BYTES));
            return (pending[pending.len() - 1] > target).then_some(target);
        }
    }
    None
}

/// Per-image target for HTTP 413 shrink recovery, or `None` when inline images are not a
/// meaningful part of the oversized request.
pub(crate) fn compute_payload_image_target_bytes(
    lengths: &[usize],
    total_serialized_bytes: usize,
    error_msg: &str,
    aggressive: bool,
) -> Option<usize> {
    let total_img: usize = lengths.iter().sum();
    if total_img == 0 { return None; }
    let limit_bytes = parse_payload_limit_bytes(error_msg);
    let non_image = total_serialized_bytes.saturating_sub(total_img);
    let crosses_cap = limit_bytes.is_some_and(|limit| non_image < limit && limit <= total_serialized_bytes);
    if !crosses_cap
        && (total_img < MIN_413_IMAGE_BYTES
            || (total_img < 1024 * 1024 && total_img * 20 < total_serialized_bytes * 3))
    {
        return None;
    }
    let mut min_per_image = MIN_413_PER_IMAGE_BYTES;
    let total_budget = if let Some(limit) = limit_bytes {
        let safe_body = limit * 70 / 100;
        if non_image >= limit && total_img < safe_body { return None; }
        if !aggressive {
            let headroom = if non_image < safe_body {
                safe_body - non_image
            } else {
                limit.saturating_sub(non_image) * 85 / 100
            };
            if crosses_cap && headroom > 0 {
                min_per_image = min_per_image.min((headroom / lengths.len()).max(16 * 1024));
            }
            let budget_from_cap = (min_per_image * lengths.len()).max(headroom);
            budget_from_cap.min(total_img * 65 / 100)
        } else {
            if crosses_cap {
                min_per_image = min_per_image
                    .min((((limit - non_image) * 60 / 100) / lengths.len()).max(16 * 1024));
            }
            AGGRESSIVE_413_TOTAL_IMAGE_BUDGET.min(total_img * 40 / 100)
        }
    } else if aggressive {
        AGGRESSIVE_413_TOTAL_IMAGE_BUDGET.min(total_img * 40 / 100)
    } else {
        DEFAULT_413_TOTAL_IMAGE_BUDGET.min(total_img * 45 / 100)
    };
    water_fill(lengths, total_budget, min_per_image)
}

/// Whether a shrink pass made progress: any change is progress, unless an image stayed
/// unshrinkable, in which case the total inline image bytes must have dropped materially.
fn partial_image_progress(before: usize, after: usize, changed: usize, failed: usize) -> bool {
    if failed > 0 {
        changed > 0 && after * 100 < before * 95
    } else {
        changed > 0
    }
}

/// Re-encode oversized inline images in `messages` toward `target_bytes`. Returns the applied
/// `(original, shrunk)` replacements, or `None` when nothing was accepted.
fn shrink_pass(messages: &mut [Value], target_bytes: usize) -> Option<Vec<(String, String)>> {
    let slots = image_slots(messages);
    if slots.is_empty() { return None; }
    let mut before = 0usize;
    let mut after = 0usize;
    let mut changed = 0usize;
    let mut failed = 0usize;
    let mut pending: Vec<(Slot, String, String)> = Vec::new();
    for (slot, url) in slots {
        before += url.len();
        match shrink_data_url(&url, target_bytes) {
            ShrinkOutcome::Shrunk(shrunk) => {
                changed += 1;
                after += shrunk.len();
                pending.push((slot, url, shrunk));
            }
            ShrinkOutcome::Unchanged => after += url.len(),
            ShrinkOutcome::Failed => {
                failed += 1;
                after += url.len();
            }
        }
    }
    if !partial_image_progress(before, after, changed, failed) { return None; }
    let mut replacements = Vec::with_capacity(pending.len());
    for (slot, original, shrunk) in pending {
        write_url(messages, slot, &shrunk);
        replacements.push((original, shrunk));
    }
    Some(replacements)
}

fn serialized_bytes(messages: &[Value]) -> usize {
    serde_json::to_vec(messages).expect("request messages serialize").len()
}

fn serialized_value_bytes(value: &Value) -> usize {
    serde_json::to_vec(value).expect("request message serialize").len()
}

/// True when a byte cap is declared and the single newest user message alone reaches it.
fn single_turn_exceeds(messages: &[Value], error: &str) -> bool {
    let Some(limit) = parse_payload_limit_bytes(error) else { return false };
    let Some(user) = messages.iter().rev().find(|message| message["role"] == "user") else { return false };
    serialized_value_bytes(user) >= limit
}

/// How many times one request may be resent after a size refusal on a single route. The
/// recovery step bounds itself; this is the caller's guard against a recovery that keeps
/// reporting progress.
pub(crate) const MAX_SIZE_REFUSAL_RETRIES: u8 = 3;

/// Count one accepted size-refusal retry and fail once the route's allowance is spent.
pub(crate) fn count_size_refusal_retry(retries: &mut u8) -> anyhow::Result<()> {
    *retries += 1;
    if *retries > MAX_SIZE_REFUSAL_RETRIES {
        anyhow::bail!(
            "The provider refused the request for its size after {MAX_SIZE_REFUSAL_RETRIES} recovery attempts."
        );
    }
    Ok(())
}

/// Whether compaction reduced the request enough to be worth resending: it either crossed
/// below the provider's declared cap or dropped at least 5% of the serialized bytes.
pub(crate) fn compaction_reduced(before: usize, after: usize, error: &anyhow::Error) -> bool {
    if after == 0 || after >= before { return false; }
    if let Some(limit) = parse_payload_limit_bytes(&format!("{error:#}")) {
        if after < limit { return true; }
    }
    after * 100 < before * 95
}

/// Measure the serialized messages after replaying this route's cached shrinks on a copy.
/// The caller's messages keep their original image payloads.
pub(crate) fn wire_bytes(messages: &[Value], shrinks: &ImageShrinks, provider: &Provider) -> usize {
    let mut copy = messages.to_vec();
    shrinks.apply(&mut copy, provider);
    serialized_bytes(&copy)
}

pub(crate) enum BodyCapStep {
    /// Inline images were shrunk and cached: resend the request.
    Retry,
    /// No image recovery is left; the caller may compact once and resend.
    Compact,
    /// The newest user message alone reaches the declared cap; fail without compacting.
    SingleTurnTooLarge,
}

fn payload_image_target_bytes(
    lengths: &[usize],
    total_serialized_bytes: usize,
    error_msg: &str,
    attempts: u8,
) -> Option<usize> {
    compute_payload_image_target_bytes(lengths, total_serialized_bytes, error_msg, attempts > 0)
}

/// Decide the next recovery step for a request the provider refused for its size in bytes.
pub(crate) fn body_cap_step(
    shrinks: &mut ImageShrinks,
    messages: &mut [Value],
    provider: &Provider,
    error: &anyhow::Error,
    attempts: &mut u8,
) -> BodyCapStep {
    let text = format!("{error:#}");
    if *attempts < MAX_SHRINK_ATTEMPTS {
        let total = serialized_bytes(messages);
        let slots = image_slots(messages);
        let lengths: Vec<usize> = slots.iter().map(|(_, url)| url.len()).collect();
        if let Some(target) = payload_image_target_bytes(&lengths, total, &text, *attempts) {
            *attempts += 1;
            let active: Vec<String> = slots.into_iter().map(|(_, url)| url).collect();
            if let Some(replacements) = shrink_pass(messages, target) {
                shrinks.record(provider, &replacements, &active);
                return BodyCapStep::Retry;
            }
        }
    }
    if single_turn_exceeds(messages, &text) { return BodyCapStep::SingleTurnTooLarge; }
    BodyCapStep::Compact
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::Config;
    use serde_json::json;

    fn provider(base_url: &str, model: &str) -> Provider {
        Provider::new(Config {
            base_url: base_url.into(), model: model.into(), api_key: String::new(),
            kind: Default::default(), cliproxyapi: None, commandcode_env_zdr: None,
        }).unwrap()
    }

    fn provider_with_group(base_url: &str, model: &str, group: &str) -> Provider {
        Provider::new_with_options(Config {
            base_url: base_url.into(), model: model.into(), api_key: String::new(),
            kind: Default::default(), cliproxyapi: None, commandcode_env_zdr: None,
        }, crate::models::GenerationOptions {
            provider_group: Some(group.into()),
            ..Default::default()
        }).unwrap()
    }

    fn noise_png(width: u32, height: u32, seed: u64) -> Vec<u8> {
        use image::{
            ExtendedColorType, ImageEncoder, Rgb, RgbImage,
            codecs::png::{CompressionType, FilterType as PngFilter, PngEncoder},
        };
        let mut state = seed.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
        let mut rgb = RgbImage::new(width, height);
        for pixel in rgb.pixels_mut() {
            state = state.wrapping_mul(1664525).wrapping_add(1013904223);
            let value = (state >> 24) as u8;
            *pixel = Rgb([value, value.wrapping_add(37), value.wrapping_mul(3)]);
        }
        let mut bytes = Vec::new();
        PngEncoder::new_with_quality(&mut bytes, CompressionType::Uncompressed, PngFilter::NoFilter)
            .write_image(rgb.as_raw(), width, height, ExtendedColorType::Rgb8).unwrap();
        bytes
    }

    fn png_url(width: u32, height: u32, seed: u64) -> String {
        format!("data:image/png;base64,{}", STANDARD.encode(noise_png(width, height, seed)))
    }

    fn png_data(width: u32, height: u32, seed: u64) -> String {
        STANDARD.encode(noise_png(width, height, seed))
    }

    fn solid_gif(width: u32, height: u32) -> Vec<u8> {
        use image::{ExtendedColorType, ImageEncoder, codecs::gif::GifEncoder};
        let pixels = vec![128u8; (width as usize) * (height as usize) * 3];
        let mut bytes = Vec::new();
        GifEncoder::new(&mut bytes).write_image(&pixels, width, height, ExtendedColorType::Rgb8).unwrap();
        bytes
    }

    #[test]
    fn parses_declared_body_caps_and_ignores_unrelated_numbers() {
        for (message, expected) in [
            ("Error code: 413 - {'status': 413, 'message': \"Request in excess of 10MB. That's too big.\"}", Some(10 * 1024 * 1024)),
            ("Payload exceeds maximum size of 20 MiB", Some(20 * 1024 * 1024)),
            ("Request body larger than 5.5 MB", Some((5.5 * 1024.0 * 1024.0) as usize)),
            ("Request entity too large: max body size is 4194304 bytes", Some(4_194_304)),
            ("Content length 18900000 bytes exceeds limit of 10485760 bytes", Some(10_485_760)),
            ("18.5 MB exceeds 10 MB maximum", Some(10 * 1024 * 1024)),
            ("Content length 18,900,000 bytes exceeds 10,485,760 bytes", Some(10_485_760)),
            ("Body cap 1,5 MB", None),
            ("Body cap 0,125 MB", None),
            ("Body cap 1,024.5 KiB", Some(1_049_088)),
            ("Body cap 1,23,456 KB", None),
            ("Body exceeds 4096 KB cap", Some(4096 * 1024)),
            ("Body cap 0.25 GB", Some(256 * 1024 * 1024)),
            ("lowercase 10 mb", Some(10 * 1024 * 1024)),
            ("Request too large: １０ MB", None),
            ("请求过大：１０ MB", None),
            ("请求过大：10 MB", Some(10 * 1024 * 1024)),
            ("exactly 64 KB cap", Some(64 * 1024)),
            ("exactly 512 MB cap", Some(512 * 1024 * 1024)),
            ("63 KB cap", None),
            ("513 MB cap", None),
            ("", None),
            ("413 Request Entity Too Large", None),
            ("Error 413: payload too large (request id 123456)", None),
            ("Prompt is 250000 tokens over 200000 token window", None),
            ("chunk size 1 KB invalid", None),
            ("limit 5000 GB invalid", None),
        ] {
            assert_eq!(parse_payload_limit_bytes(message), expected, "{message}");
        }
    }

    #[test]
    fn water_fill_spares_small_parts_and_caps_the_target() {
        assert_eq!(
            water_fill(&[50_000, 9_000_000, 8_000_000], 7_000_000, 128 * 1024),
            Some((7_000_000 - 50_000) / 2),
        );
        assert_eq!(water_fill(&[100_000, 100_000], 10_000, 128 * 1024), None);
        assert_eq!(water_fill(&[600_000, 1_000_000], 1_000_000, 1_000_000), None);
        assert_eq!(water_fill(&[10_000_000], 5_000_000, 0), Some(IMAGE_SHRINK_TARGET_BYTES));
        assert_eq!(water_fill(&[100, 200], 1_000, 0), None);
        assert_eq!(water_fill(&[50, 10_000, 10_000], 1_001, 0), Some(475),
            "a multi-image split keeps the integer remainder out of the share");
    }

    #[test]
    fn computes_payload_image_targets_for_byte_caps() {
        let mib = 1024 * 1024;
        for (lengths, total, message, aggressive, expected) in [
            (vec![8_000_000, 10_000_000], 18_001_000, "Request in excess of 10MB. That's too big.", false, Some(3_669_516)),
            (vec![8_000_000, 10_000_000], 18_001_000, "Request in excess of 10MB. That's too big.", true, Some(786_432)),
            (vec![2_800_000; 4], 11_201_000, "Request in excess of 10MB. That's too big.", false, Some(1_820_000)),
            (vec![500_000], 600_000, "413", false, Some(225_000)),
            (vec![500_000], 600_000, "413", true, Some(200_000)),
            (vec![400_000; 5], 2_000_500, "413", false, Some(180_000)),
            (vec![400_000; 5], 2_000_500, "413", true, Some(160_000)),
            (vec![2_000], 12_000_000, "413", false, None),
            (vec![500_000], 4_000_000, "413", false, None),
            (vec![500_000], 3_000_000, "413", false, Some(225_000)),
            (vec![mib], 8_000_000, "413", false, Some(471_859)),
            (vec![256 * 1024], 400_000, "413", false, Some(131_072)),
            (vec![200 * 1024], 1_126_400, "Request body exceeds 1MB", false, Some(107_929)),
            (vec![200 * 1024], mib + 200 * 1024, "Request in excess of 1MB", false, None),
            (vec![200 * 1024], 1_126_400, "Request in excess of 2MB", false, None),
            (vec![1_500_000], 13_500_000, "Request in excess of 10MB. That's too big.", false, None),
            (vec![700_000], 1_600_000, "Request body exceeds 1MB", false, Some(126_289)),
            (vec![800 * 1024], 1_200_000 + 800 * 1024, "Request in excess of 1MB", false, Some(131_072)),
            (vec![400_000, 400_000], 1_600_000, "Request in excess of 1MB", false, Some(105_644)),
            (vec![100_000], mib - 1 + 100_000, "Request in excess of 1MB", false, None),
            (vec![100_000], mib - 10_000 + 100_000, "Request in excess of 1MB", false, Some(16_384)),
            (vec![30_000], mib - 10_000 + 30_000, "Request in excess of 1MB", true, Some(16_384)),
            (vec![140_000, 140_000], 380_000, "Request in excess of 400 KB", true, Some(131_072)),
            (vec![245_000; 3], 735_000 + mib, "Request in excess of 1MB", true, Some(131_072)),
        ] {
            assert_eq!(
                compute_payload_image_target_bytes(&lengths, total, message, aggressive),
                expected,
                "len={} total={total} {message} aggressive={aggressive}", lengths.len(),
            );
        }
        assert_eq!(compute_payload_image_target_bytes(&[], 5_000_000, "413", false), None);
        assert_eq!(compute_payload_image_target_bytes(&[0, 0], 5_000_000, "413", false), None);
    }

    #[test]
    fn payload_image_target_bytes_covers_exact_budget_boundaries() {
        let mib = 1024 * 1024;
        // The no-limit non-aggressive budget is capped at 4 MiB in total, and falls below it
        // as soon as 45% of the inline image bytes fits under that cap.
        assert_eq!(compute_payload_image_target_bytes(&[10_000_000, 10_000_000], 20_000_000, "413", false),
            Some(2_097_152), "default 4 MiB total image budget");
        assert_eq!(compute_payload_image_target_bytes(&[4_000_000, 4_000_000], 8_000_000, "413", false),
            Some(1_800_000), "just below the default total budget");
        // An inline image share below 15% of the request is left alone; exactly 15% is kept.
        assert_eq!(compute_payload_image_target_bytes(&[300_000], 2_000_000, "413", false),
            Some(135_000), "exactly 15% image share");
        assert_eq!(compute_payload_image_target_bytes(&[300_000], 2_000_001, "413", false),
            None, "just below 15% image share");
        assert_eq!(compute_payload_image_target_bytes(&[300_000], 1_999_999, "413", false),
            Some(135_000), "just above 15% image share");
        // Non-image bytes exactly at the declared limit leave no room to shrink into.
        let limit = mib;
        assert_eq!(compute_payload_image_target_bytes(&[500_000], limit + 500_000, "Request in excess of 1MB", false),
            None, "non-image data exactly at the declared limit");
        assert_eq!(compute_payload_image_target_bytes(&[500_000], limit - 1 + 500_000, "Request in excess of 1MB", false),
            Some(131_072), "one byte of headroom below the limit");
        assert_eq!(compute_payload_image_target_bytes(&[500_000], limit + 1 + 500_000, "Request in excess of 1MB", false),
            None, "non-image data over the declared limit");
        // 70% of the declared limit is where non-aggressive headroom switches formulas.
        let safe_body = limit * 70 / 100;
        assert_eq!(compute_payload_image_target_bytes(&[300_000, 300_000], safe_body - 1 + 600_000,
            "Request in excess of 1MB", false), Some(16_384), "just below 70% headroom");
        assert_eq!(compute_payload_image_target_bytes(&[300_000, 300_000], safe_body + 600_000,
            "Request in excess of 1MB", false), Some(133_693), "at 70% headroom");
        // Non-image bytes exactly at the limit with images exactly at the 70% safe-body threshold.
        assert_eq!(compute_payload_image_target_bytes(&[safe_body], limit + safe_body,
            "Request in excess of 1MB", false), Some(131_072),
            "image bytes exactly at the 70% safe-body threshold");
        // 1 MiB cap and eight equal 128 KiB images with no other bytes: 734,003 / 8 = 91,750.
        assert_eq!(compute_payload_image_target_bytes(&[131_072; 8], 8 * 131_072,
            "Request in excess of 1MB", false), Some(91_750),
            "the per-image division is not a remainder");
        // 1 KiB and 1 MiB images with one byte of headroom under the 1 MiB cap. The small image
        // leaves its unused share to the large image, and the 128 KiB floor is multiplied by
        // the image count.
        assert_eq!(compute_payload_image_target_bytes(&[1_024, 1_048_576], limit - 1 + 1_024 + 1_048_576,
            "Request in excess of 1MB", false), Some(261_120),
            "the floor is multiplied by the image count before the large image takes the remainder");
        // Aggressive path: 1 MiB cap, 896 KiB non-image, two 96 KiB images.
        // ((128 KiB * 60 / 100) / 2) = 39,321 bytes per image.
        assert_eq!(compute_payload_image_target_bytes(&[98_304, 98_304], 896 * 1024 + 2 * 98_304,
            "Request in excess of 1MB", true), Some(39_321),
            "the aggressive target divides by the image count");
        // Aggressive mode's per-image floor is 16 KiB.
        let diff_for_floor = 27_308;
        let non_image = limit - diff_for_floor;
        assert_eq!(compute_payload_image_target_bytes(&[40_000], non_image + 40_000, "Request in excess of 1MB", true),
            Some(16_384), "aggressive per-image floor");
        let non_image = limit - (diff_for_floor + 1);
        assert_eq!(compute_payload_image_target_bytes(&[40_000], non_image + 40_000, "Request in excess of 1MB", true),
            Some(16_385), "one byte above the aggressive per-image floor");
    }

    #[test]
    fn route_keys_keep_case_sensitive_path_model_and_provider_group() {
        let plain = provider("http://127.0.0.1:1/TenantA/v1", "Model-A");
        let same = provider("http://127.0.0.1:1/TenantA/v1", "Model-A");
        assert_eq!(plain.route_identity(), same.route_identity());
        assert_ne!(plain.route_identity(), provider("http://127.0.0.1:1/tenanta/v1", "Model-A").route_identity(),
            "path case is part of the route");
        assert_ne!(plain.route_identity(), provider("http://127.0.0.1:1/TenantA/v1", "model-a").route_identity(),
            "model case is part of the route");
        assert_ne!(plain.route_identity(), provider_with_group("http://127.0.0.1:1/TenantA/v1", "Model-A", "group-a").route_identity(),
            "provider group is part of the route");
        assert_ne!(
            provider_with_group("http://127.0.0.1:1/TenantA/v1", "Model-A", "group-a").route_identity(),
            provider_with_group("http://127.0.0.1:1/TenantA/v1", "Model-A", "group-b").route_identity(),
        );
        let command_code = Provider::new(Config {
            base_url: "http://127.0.0.1:1/TenantA/v1".into(), model: "Model-A".into(), api_key: "fixture-token".into(),
            kind: crate::ProviderKind::CommandCode, cliproxyapi: None, commandcode_env_zdr: None,
        }).unwrap();
        assert_ne!(plain.route_identity(), command_code.route_identity(), "provider kind/setup is part of the route");
    }

    #[test]
    fn collects_inline_images_from_content_and_tool_media_only() {
        let messages = vec![
            json!({"role":"system","content":"prompt"}),
            json!({"role":"user","content":[
                {"type":"text","text":"look"},
                {"type":"image_url","image_url":{"url":"data:image/png;base64,AAAA"}},
                {"type":"image_url","image_url":"data:image/jpeg;base64,BBBB"},
                {"type":"input_image","image_url":"data:image/webp;base64,CCCC"},
                {"type":"image_url","image_url":{"url":"https://example.invalid/pic.png"}},
                {"type":"image_url","image_url":{"width":1}},
                {"type":"image_url","image_url":5},
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":"DDDD"}},
            ]}),
            json!({"role":"tool","tool_call_id":"c1","content":"See media",
                "tool_media":{"parts":[
                    {"type":"text","text":"caption"},
                    {"type":"media","mime":"image/png","name":"a.png","data":"EEEE"},
                    {"type":"media","mime":"audio/wav","name":"b.wav","data":"FFFF"},
                    {"type":"media","mime":"image/png","name":"c.png"},
                ]}}),
        ];
        let slots = image_slots(&messages);
        let urls: Vec<String> = slots.iter().map(|(_, url)| url.clone()).collect();
        assert_eq!(urls, vec![
            "data:image/png;base64,AAAA".to_owned(),
            "data:image/jpeg;base64,BBBB".to_owned(),
            "data:image/webp;base64,CCCC".to_owned(),
            "data:image/png;base64,EEEE".to_owned(),
        ]);
        assert_eq!(slots[0].0, Slot::Content { message: 1, part: 1 });
        assert_eq!(slots[3].0, Slot::ToolMedia { message: 2, part: 1 });
        assert!(image_slots(&[json!({"role":"user","content":"text"})]).is_empty());
    }

    #[test]
    fn data_url_parts_requires_an_image_base64_data_url() {
        assert_eq!(data_url_parts("data:image/png;base64,AAAA"), Some(("image/png", "AAAA")));
        assert_eq!(data_url_parts("data:image/jpeg;base64,AA,BB"), Some(("image/jpeg", "AA,BB")));
        for bad in ["data:image/png,AAAA", "data:text/plain;base64,AAAA", "https://example.invalid/a.png", "data:image/png;base64"] {
            assert_eq!(data_url_parts(bad), None, "{bad}");
        }
    }

    #[test]
    fn writes_image_urls_in_place_for_both_shapes() {
        let mut messages = vec![
            json!({"role":"user","content":[
                {"type":"image_url","image_url":{"url":"data:image/png;base64,OLD"}},
                {"type":"image_url","image_url":"data:image/png;base64,OLD2"},
                {"type":"image_url","image_url":7},
                {"type":"text","text":"keep"},
            ]}),
            json!({"role":"tool","tool_call_id":"c1","content":"See media",
                "tool_media":{"parts":[{"type":"media","mime":"image/png","name":"a.png","data":"OLD3"}]}}),
        ];
        write_url(&mut messages, Slot::Content { message: 0, part: 0 }, "data:image/jpeg;base64,NEW");
        assert_eq!(messages[0]["content"][0]["image_url"]["url"], "data:image/jpeg;base64,NEW");
        write_url(&mut messages, Slot::Content { message: 0, part: 1 }, "data:image/jpeg;base64,NEW2");
        assert_eq!(messages[0]["content"][1]["image_url"], "data:image/jpeg;base64,NEW2");
        write_url(&mut messages, Slot::Content { message: 0, part: 2 }, "data:image/jpeg;base64,X");
        assert_eq!(messages[0]["content"][2]["image_url"], 7, "a non-image shape is left alone");
        write_url(&mut messages, Slot::Content { message: 0, part: 3 }, "data:image/jpeg;base64,X");
        assert_eq!(messages[0]["content"][3], json!({"type":"text","text":"keep"}));
        write_url(&mut messages, Slot::Content { message: 5, part: 0 }, "data:image/jpeg;base64,X");
        assert_eq!(messages.len(), 2, "an out-of-range message is ignored");
        write_url(&mut messages, Slot::ToolMedia { message: 1, part: 0 }, "data:image/jpeg;base64,NEW3");
        assert_eq!(messages[1]["tool_media"]["parts"][0], json!({"type":"media","mime":"image/jpeg","name":"a.png","data":"NEW3"}));
        write_url(&mut messages, Slot::ToolMedia { message: 1, part: 0 }, "https://example.invalid/x.png");
        assert_eq!(messages[1]["tool_media"]["parts"][0]["mime"], "image/jpeg");
        assert_eq!(messages[1]["tool_media"]["parts"][0]["data"], "NEW3");
        write_url(&mut messages, Slot::ToolMedia { message: 1, part: 4 }, "data:image/jpeg;base64,X");
        write_url(&mut messages, Slot::ToolMedia { message: 9, part: 0 }, "data:image/jpeg;base64,X");
        assert_eq!(messages[1]["tool_media"]["parts"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn accept_gates_compare_bytes_only_when_over_budget_and_bound_dimensions() {
        assert!(bytes_fit(false, 500, 100));
        assert!(bytes_fit(true, 99, 100));
        assert!(!bytes_fit(true, 100, 100));
        assert!(!bytes_fit(true, 101, 100));
    }

    #[test]
    fn shrinks_noisy_png_to_jpeg_within_its_target() {
        let url = png_url(240, 180, 5);
        let target = url.len() / 2;
        match shrink_data_url(&url, target) {
            ShrinkOutcome::Shrunk(shrunk) => {
                assert!(shrunk.starts_with(JPEG_PREFIX), "re-encoded as jpeg");
                assert!(shrunk.len() < url.len(), "smaller than the original");
                let (_, data) = data_url_parts(&shrunk).unwrap();
                let image = image::load_from_memory(&STANDARD.decode(data).unwrap()).unwrap();
                assert!(image.width() <= MAX_IMAGE_DIMENSION && image.height() <= MAX_IMAGE_DIMENSION);
            }
            _ => panic!("the oversized PNG should shrink"),
        }
    }

    #[test]
    fn leaves_small_valid_images_and_non_data_urls_alone() {
        let url = png_url(80, 60, 7);
        assert!(matches!(shrink_data_url(&url, url.len() + 1), ShrinkOutcome::Unchanged));
        assert!(matches!(shrink_data_url(&url, url.len()), ShrinkOutcome::Unchanged));
        assert!(matches!(shrink_data_url("https://example.invalid/pic.png", 5), ShrinkOutcome::Unchanged));
    }

    #[test]
    fn corrupt_payloads_fail_over_budget_and_stay_unchanged_under_it() {
        let corrupt = "data:image/png;base64,AAAA";
        assert!(matches!(shrink_data_url(corrupt, 10), ShrinkOutcome::Failed));
        assert!(matches!(shrink_data_url(corrupt, 1_000), ShrinkOutcome::Unchanged));
        let tight = png_url(1, 1, 9);
        assert!(matches!(shrink_data_url(&tight, 10), ShrinkOutcome::Failed), "a jpeg re-encode larger than a tiny png is rejected");
    }

    #[test]
    fn dimension_only_oversize_is_resized_even_if_bytes_grow() {
        let url = png_url(9000, 2, 11);
        assert!(data_url_parts(&url).is_some());
        match shrink_data_url(&url, 10_000_000) {
            ShrinkOutcome::Shrunk(shrunk) => {
                assert!(shrunk.starts_with(JPEG_PREFIX));
                let (_, data) = data_url_parts(&shrunk).unwrap();
                let image = image::load_from_memory(&STANDARD.decode(data).unwrap()).unwrap();
                assert!(image.width() <= MAX_IMAGE_DIMENSION, "width {}", image.width());
                assert_eq!(image.height(), 2);
            }
            _ => panic!("dimensions above the limit must be resized"),
        }
    }

    #[test]
    fn dimension_limit_accepts_exactly_max_and_resizes_one_pixel_over() {
        let at_limit = png_url(MAX_IMAGE_DIMENSION, 2, 61);
        assert!(matches!(shrink_data_url(&at_limit, 10_000_000), ShrinkOutcome::Unchanged),
            "exactly 8000 pixels needs no resize and fits the budget");
        let at_limit_vertical = png_url(2, MAX_IMAGE_DIMENSION, 62);
        assert!(matches!(shrink_data_url(&at_limit_vertical, 10_000_000), ShrinkOutcome::Unchanged),
            "exactly 8000 pixels high needs no resize either");
        let at_limit_image = image::load_from_memory(&noise_png(MAX_IMAGE_DIMENSION, 2, 63)).unwrap();
        let encoded = encode_within(at_limit_image, usize::MAX);
        let (_, data) = data_url_parts(&encoded).unwrap();
        let image = image::load_from_memory(&STANDARD.decode(data).unwrap()).unwrap();
        assert_eq!(image.width(), MAX_IMAGE_DIMENSION, "exactly 8000 is not downscaled");
        assert_eq!(image.height(), 2);
        let one_over = png_url(MAX_IMAGE_DIMENSION + 1, 2, 65);
        match shrink_data_url(&one_over, 10_000_000) {
            ShrinkOutcome::Shrunk(shrunk) => {
                let (_, data) = data_url_parts(&shrunk).unwrap();
                let image = image::load_from_memory(&STANDARD.decode(data).unwrap()).unwrap();
                assert_eq!(image.width(), MAX_IMAGE_DIMENSION, "one pixel over is scaled to 8000");
                assert_eq!(image.height(), 2);
            }
            _ => panic!("one pixel over the dimension limit is resized"),
        }
        let one_over_vertical = png_url(2, MAX_IMAGE_DIMENSION + 1, 67);
        match shrink_data_url(&one_over_vertical, 10_000_000) {
            ShrinkOutcome::Shrunk(shrunk) => {
                let (_, data) = data_url_parts(&shrunk).unwrap();
                let image = image::load_from_memory(&STANDARD.decode(data).unwrap()).unwrap();
                assert_eq!(image.width(), 2);
                assert_eq!(image.height(), MAX_IMAGE_DIMENSION, "one pixel over is scaled to 8000 high");
            }
            _ => panic!("one pixel over the height limit is resized"),
        }
    }

    #[test]
    fn multi_step_encoding_keeps_the_smallest_candidate() {
        use image::{codecs::jpeg::JpegEncoder, imageops, imageops::FilterType};
        let image = image::load_from_memory(&noise_png(320, 240, 71)).unwrap();
        let rgb = image.to_rgb8();
        let first = encode_within(image.clone(), usize::MAX);
        let target = first.len() / 8;
        let best = encode_within(image.clone(), target);
        let dimensions = |url: &str| {
            let (_, data) = data_url_parts(url).unwrap();
            let decoded = image::load_from_memory(&STANDARD.decode(data).unwrap()).unwrap();
            (decoded.width(), decoded.height())
        };
        let mut candidates = Vec::new();
        let mut scale: f64 = 1.0;
        for _ in 0..MAX_ENCODE_STEPS {
            let width = ((320.0 * scale).round() as u32).max(1);
            let height = ((240.0 * scale).round() as u32).max(1);
            let resized = imageops::resize(&rgb, width, height, FilterType::Triangle);
            let mut encoded = Vec::new();
            JpegEncoder::new_with_quality(&mut encoded, JPEG_QUALITY).encode_image(&resized).unwrap();
            candidates.push((format!("{JPEG_PREFIX}{}", STANDARD.encode(&encoded)), width, height));
            let smallest = candidates.iter().min_by_key(|(url, _, _)| url.len()).unwrap();
            if smallest.0.len() <= target { break; }
            let ratio = (target as f64 / smallest.0.len() as f64).sqrt();
            scale = (scale * ratio).min(scale * 0.9);
        }
        let expected = candidates.iter().min_by_key(|(url, _, _)| url.len()).unwrap();
        assert_eq!(&best, &expected.0, "the smallest candidate by URL length wins");
        assert_eq!(dimensions(&best), (expected.1, expected.2),
            "the winning candidate keeps its selected dimensions");
        assert!(best.len() < first.len(), "a later scaled candidate beats the first: {} < {}", best.len(), first.len());
        assert!(best.len() <= target, "multi-step scaling reaches the target: {} <= {target}", best.len());
        assert_eq!(dimensions(&first), (320, 240));
        let (width, height) = dimensions(&best);
        assert!(width < 320 && height < 240, "the winning candidate was produced after a downscale");
    }

    #[test]
    fn jpeg_scale_cap_uses_ninety_percent_for_the_next_dimensions() {
        use image::{codecs::jpeg::JpegEncoder, imageops, imageops::FilterType};
        let image = image::load_from_memory(&noise_png(320, 240, 73)).unwrap();
        let first = encode_within(image.clone(), usize::MAX);
        let target = first.len() - 1;
        let best = encode_within(image.clone(), target);
        let resized = imageops::resize(&image.to_rgb8(), 288, 216, FilterType::Triangle);
        let mut encoded = Vec::new();
        JpegEncoder::new_with_quality(&mut encoded, JPEG_QUALITY).encode_image(&resized).unwrap();
        let expected = format!("{JPEG_PREFIX}{}", STANDARD.encode(&encoded));
        assert_eq!(best, expected,
            "a target just below the first encode uses the 0.9 scale cap for the next dimensions");
        let (_, data) = data_url_parts(&best).unwrap();
        let decoded = image::load_from_memory(&STANDARD.decode(data).unwrap()).unwrap();
        assert_eq!((decoded.width(), decoded.height()), (288, 216));
    }

    #[test]
    fn gif_images_are_decoded_and_dimension_oversize_is_resized() {
        let url = format!("data:image/gif;base64,{}", STANDARD.encode(solid_gif(9000, 2)));
        match shrink_data_url(&url, 10_000_000) {
            ShrinkOutcome::Shrunk(shrunk) => {
                assert!(shrunk.starts_with(JPEG_PREFIX));
                let (_, data) = data_url_parts(&shrunk).unwrap();
                let image = image::load_from_memory(&STANDARD.decode(data).unwrap()).unwrap();
                assert!(image.width() <= MAX_IMAGE_DIMENSION);
                assert_eq!(image.height(), 2);
            }
            _ => panic!("an oversized gif must be decoded and resized"),
        }
    }

    #[test]
    fn an_impossible_target_stays_bounded_and_still_smaller() {
        let url = png_url(240, 180, 13);
        match shrink_data_url(&url, 1) {
            ShrinkOutcome::Shrunk(shrunk) => assert!(shrunk.len() < url.len()),
            _ => panic!("eight bounded encode steps must still improve on the source"),
        }
    }

    #[test]
    fn partial_progress_needs_material_drop_only_when_an_image_failed() {
        for (before, after, changed, failed, expected) in [
            (1_000, 970, 1, 0, true),
            (1_000, 1_000, 0, 0, false),
            (1_000, 999, 1, 0, true),
            (1_000, 949, 1, 1, true),
            (1_000, 945, 1, 1, true),
            (1_000, 950, 1, 1, false),
            (1_000, 940, 2, 2, true),
            (1_000, 960, 1, 1, false),
            (1_000, 100, 0, 1, false),
        ] {
            assert_eq!(partial_image_progress(before, after, changed, failed), expected,
                "before={before} after={after} changed={changed} failed={failed}");
        }
    }

    #[test]
    fn shrink_pass_replaces_content_and_tool_images_in_place() {
        let big = png_url(240, 180, 15);
        let small = png_url(80, 60, 17);
        let tool_data = png_data(240, 180, 19);
        let mut messages = vec![
            json!({"role":"system","content":"prompt"}),
            json!({"role":"user","content":[
                {"type":"text","text":"look"},
                {"type":"image_url","image_url":{"url":big.clone()}},
                {"type":"image_url","image_url":small.clone()},
            ]}),
            json!({"role":"tool","tool_call_id":"call-1","content":"See media",
                "tool_media":{"parts":[{"type":"media","mime":"image/png","name":"shot.png","data":tool_data.clone()}]}}),
        ];
        let replacements = shrink_pass(&mut messages, big.len() / 2).expect("two images shrink");
        assert_eq!(replacements.len(), 2);
        assert_eq!(replacements[0].0, big);
        assert!(replacements[0].1.starts_with(JPEG_PREFIX));
        assert_eq!(replacements[1].0, format!("data:image/png;base64,{tool_data}"));
        assert!(replacements[1].1.starts_with(JPEG_PREFIX));
        assert_eq!(messages[0]["content"], "prompt");
        assert_eq!(messages[1]["content"][0], json!({"type":"text","text":"look"}));
        let first = messages[1]["content"][1]["image_url"]["url"].as_str().unwrap();
        assert_eq!(first, replacements[0].1);
        assert_eq!(messages[1]["content"][2]["image_url"], small, "a small image is left alone");
        assert_eq!(messages[2]["tool_call_id"], "call-1");
        assert_eq!(messages[2]["content"], "See media");
        let part = &messages[2]["tool_media"]["parts"][0];
        assert_eq!(part["mime"], "image/jpeg");
        assert_eq!(part["name"], "shot.png");
        assert_eq!(format!("data:image/jpeg;base64,{}", part["data"].as_str().unwrap()), replacements[1].1);
    }

    #[test]
    fn shrink_pass_accepts_a_material_partial_drop_beside_a_corrupt_image() {
        let big = png_url(240, 180, 21);
        let corrupt = format!("data:image/png;base64,{}", "AAAA".repeat(15_000));
        let mut messages = vec![json!({"role":"user","content":[
            {"type":"image_url","image_url":{"url":big.clone()}},
            {"type":"image_url","image_url":{"url":corrupt.clone()}},
        ]})];
        let replacements = shrink_pass(&mut messages, big.len() / 2).expect("material drop is accepted");
        assert_eq!(replacements.len(), 1);
        assert_eq!(replacements[0].0, big);
        assert_eq!(messages[0]["content"][1]["image_url"]["url"], corrupt, "the corrupt image is untouched");
    }

    #[test]
    fn shrink_pass_rejects_when_nothing_shrinks_or_every_oversized_image_fails() {
        let corrupt = format!("data:image/png;base64,{}", "AAAA".repeat(15_000));
        let mut all_bad = vec![json!({"role":"user","content":[
            {"type":"image_url","image_url":{"url":corrupt.clone()}},
        ]})];
        assert!(shrink_pass(&mut all_bad, 100).is_none());
        assert_eq!(all_bad[0]["content"][0]["image_url"]["url"], corrupt);
        let small = png_url(80, 60, 23);
        let mut untouched = vec![json!({"role":"user","content":[
            {"type":"image_url","image_url":{"url":small.clone()}},
        ]})];
        assert!(shrink_pass(&mut untouched, 10_000_000).is_none());
        assert_eq!(untouched[0]["content"][0]["image_url"]["url"], small);
        let mut text_only = vec![json!({"role":"user","content":"no images"})];
        assert!(shrink_pass(&mut text_only, 100).is_none());
    }

    #[test]
    fn shrink_pass_counts_shrunk_unchanged_and_failed_images_at_the_five_percent_boundary() {
        let target = 86_000;
        let shrinkable = png_url(240, 180, 51);
        let shrunk = match shrink_data_url(&shrinkable, target) {
            ShrinkOutcome::Shrunk(shrunk) => shrunk,
            _ => panic!("the noisy PNG should shrink"),
        };
        let unchanged = png_url(80, 60, 53);
        assert!(matches!(shrink_data_url(&unchanged, target), ShrinkOutcome::Unchanged));
        let saved = shrinkable.len() - shrunk.len();
        assert!(saved > 0);
        let prefix = "data:image/png;base64,";
        let failed_len = 20 * saved - shrinkable.len() - unchanged.len();
        assert!(failed_len > prefix.len());
        let failed = format!("{prefix}{}", "A".repeat(failed_len - prefix.len()));
        assert!(matches!(shrink_data_url(&failed, target), ShrinkOutcome::Failed));
        let before = shrinkable.len() + unchanged.len() + failed.len();
        let after = shrunk.len() + unchanged.len() + failed.len();
        assert_eq!((before - after) * 100, before * 5, "the fixture is exactly a 5% saving");
        assert!(!partial_image_progress(before, after, 1, 1),
            "the failed image's bytes and failure count are part of partial progress");

        let originals = vec![shrinkable.clone(), unchanged.clone(), failed.clone()];
        let mut refused = image_messages(&originals);
        assert!(shrink_pass(&mut refused, target).is_none(), "exactly 5% saving is refused");
        assert_eq!(refused, image_messages(&originals), "a refused pass writes nothing");

        let shorter_failed = format!("{prefix}{}", "A".repeat(failed_len - 1 - prefix.len()));
        let before_ok = shrinkable.len() + unchanged.len() + shorter_failed.len();
        let after_ok = shrunk.len() + unchanged.len() + shorter_failed.len();
        assert!(partial_image_progress(before_ok, after_ok, 1, 1),
            "a larger saving with the same failed image is accepted");
        let originals = vec![shrinkable.clone(), unchanged.clone(), shorter_failed.clone()];
        let mut accepted = image_messages(&originals);
        let replacements = shrink_pass(&mut accepted, target).expect("more than 5% saving is accepted");
        assert_eq!(replacements.len(), 1);
        assert_eq!(replacements[0], (shrinkable, shrunk));
        assert_eq!(accepted[0]["content"][0]["image_url"]["url"], replacements[0].1);
        assert_eq!(accepted[0]["content"][1]["image_url"]["url"], unchanged,
            "the unchanged image is part of the total and stays unchanged");
        assert_eq!(accepted[0]["content"][2]["image_url"]["url"], shorter_failed,
            "the failed image is part of the total and stays unchanged");
    }

    fn urls(prefix: &str, count: usize, fill: &str) -> Vec<String> {
        (0..count).map(|i| format!("data:image/png;base64,{prefix}{i:02}_").repeat(1) + fill).collect()
    }

    fn image_messages(urls: &[String]) -> Vec<Value> {
        vec![json!({"role":"user","content":
            urls.iter().map(|url| json!({"type":"image_url","image_url":{"url":url}})).collect::<Vec<_>>()
        })]
    }

    fn replacement_pairs(originals: &[String], shrunk: &[String]) -> Vec<(String, String)> {
        originals.iter().cloned().zip(shrunk.iter().cloned()).collect()
    }

    #[test]
    fn cache_records_applies_and_scopes_by_route() {
        let route = provider("http://127.0.0.1:1/TenantA/v1", "Model-A");
        let same = provider("http://127.0.0.1:1/TenantA/v1", "Model-A");
        let other_path_case = provider("http://127.0.0.1:1/tenanta/v1", "Model-A");
        let other_model_case = provider("http://127.0.0.1:1/TenantA/v1", "model-a");
        let other_group = provider_with_group("http://127.0.0.1:1/TenantA/v1", "Model-A", "group-a");
        let other_endpoint = provider("http://127.0.0.1:2/TenantA/v1", "Model-A");
        let other_model = provider("http://127.0.0.1:1/TenantA/v1", "Model-B");
        let orig = vec!["data:image/png;base64,ORIG_ONE".to_owned(), "data:image/png;base64,ORIG_TWO".to_owned()];
        let shrunk = vec!["data:image/jpeg;base64,ONE".to_owned(), "data:image/jpeg;base64,TWO".to_owned()];
        let mut cache = ImageShrinks::default();
        cache.record(&route, &replacement_pairs(&orig, &shrunk), &[]);
        let mut messages = image_messages(&orig);
        assert_eq!(cache.apply(&mut messages, &same), 2, "the same resolved route replays cached shrinks");
        assert_eq!(messages[0]["content"][0]["image_url"]["url"], "data:image/jpeg;base64,ONE");
        assert_eq!(messages[0]["content"][1]["image_url"]["url"], "data:image/jpeg;base64,TWO");
        assert_eq!(cache.apply(&mut messages, &same), 0, "already shrunk urls are not remapped");
        for (label, other) in [
            ("path case", &other_path_case),
            ("model case", &other_model_case),
            ("provider group", &other_group),
            ("endpoint", &other_endpoint),
            ("model", &other_model),
        ] {
            let mut first_attempt = image_messages(&orig);
            assert_eq!(cache.apply(&mut first_attempt, other), 0,
                "{label} must not inherit another route's shrunk images");
            assert_eq!(first_attempt[0]["content"][0]["image_url"]["url"], orig[0],
                "{label} keeps the first original");
            assert_eq!(first_attempt[0]["content"][1]["image_url"]["url"], orig[1],
                "{label} keeps the second original");
        }
        let mut elsewhere = image_messages(&orig);
        assert_eq!(cache.apply(&mut elsewhere, &route), 2);
        let mut tool = vec![json!({"role":"tool","tool_call_id":"c1","content":"See media",
            "tool_media":{"parts":[{"type":"media","mime":"image/png","name":"a.png","data":"ORIG_TOOL"}]}})];
        let tool_url = format!("data:image/png;base64,ORIG_TOOL");
        let tool_shrunk = "data:image/jpeg;base64,TOOL".to_owned();
        cache.record(&route, &[(tool_url.clone(), tool_shrunk.clone())], &[]);
        assert_eq!(cache.apply(&mut tool, &route), 1);
        assert_eq!(tool[0]["tool_media"]["parts"][0]["mime"], "image/jpeg");
        assert_eq!(tool[0]["tool_media"]["parts"][0]["data"], "TOOL");
        let empty = ImageShrinks::default();
        assert_eq!(empty.apply(&mut image_messages(&orig), &route), 0);
    }

    #[test]
    fn cache_ignores_empty_or_unchanged_replacements() {
        let route = provider("http://127.0.0.1:1/v1", "model-a");
        let mut cache = ImageShrinks::default();
        cache.record(&route, &[], &[]);
        assert!(cache.routes.is_empty());
        cache.record(&route, &[
            (String::new(), "data:image/jpeg;base64,X".into()),
            ("data:image/png;base64,A".into(), String::new()),
            ("data:image/png;base64,SAME".into(), "data:image/png;base64,SAME".into()),
        ], &[]);
        assert!(cache.routes.is_empty());
    }

    #[test]
    fn cache_updates_same_original_and_chains_passes_in_place() {
        let route = provider("http://127.0.0.1:1/v1", "model-a");
        let mut cache = ImageShrinks::default();
        let orig = "data:image/png;base64,ORIG".to_owned();
        cache.record(&route, &[(orig.clone(), "data:image/jpeg;base64,ONE".into())], &[]);
        cache.record(&route, &[(orig.clone(), "data:image/jpeg;base64,TWO".into())], &[]);
        assert_eq!(cache.routes.values().next().unwrap().len(), 1);
        let mut messages = image_messages(&[orig.clone()]);
        assert_eq!(cache.apply(&mut messages, &route), 1);
        assert_eq!(messages[0]["content"][0]["image_url"]["url"], "data:image/jpeg;base64,TWO");

        let originals: Vec<String> = urls("ORIG", 20, &"A".repeat(200));
        let pass1: Vec<String> = urls("P1", 20, &"B".repeat(100));
        let pass2: Vec<String> = urls("P2", 20, &"C".repeat(50));
        let mut cache = ImageShrinks::default();
        cache.record(&route, &replacement_pairs(&originals, &pass1), &[]);
        assert_eq!(cache.routes.values().next().unwrap().len(), 20);
        cache.record(&route, &replacement_pairs(&pass1, &pass2), &[]);
        assert_eq!(cache.routes.values().next().unwrap().len(), 20, "chained pass reuses original keys");
        let mut rebuilt = image_messages(&originals);
        assert_eq!(cache.apply(&mut rebuilt, &route), 20);
        let applied: Vec<&str> = rebuilt[0]["content"].as_array().unwrap().iter()
            .map(|part| part["image_url"]["url"].as_str().unwrap()).collect();
        assert_eq!(applied, pass2.iter().map(String::as_str).collect::<Vec<_>>());
    }

    #[test]
    fn overlapping_inputs_in_one_pass_replay_independently_of_slot_order() {
        let route = provider("http://127.0.0.1:1/v1", "model-a");
        let first = String::from("data:image/png;base64,ORIGINAL");
        let second = String::from("data:image/jpeg;base64,SMALL");
        let last = String::from("data:image/jpeg;base64,TINY");
        let originals = [first, second.clone()];
        let outputs = [second, last];
        let mut replacements = replacement_pairs(&originals, &outputs);
        for _ in 0..2 {
            let mut cache = ImageShrinks::default();
            cache.record(&route, &replacements, &originals);
            let mut rebuilt = image_messages(&originals);
            assert_eq!(cache.apply(&mut rebuilt, &route), 2);
            assert_eq!(rebuilt, image_messages(&outputs));
            replacements.reverse();
        }
    }

    #[test]
    fn repeated_second_pass_inputs_only_update_their_original_keys() {
        let route = provider("http://127.0.0.1:1/v1", "model-a");
        let originals = urls("ORIGINAL", 2, "LARGE");
        let shared = vec![String::from("data:image/jpeg;base64,SHARED"); 2];
        let reduced = vec![String::from("data:image/jpeg;base64,TINY"); 2];
        let mut cache = ImageShrinks::default();
        cache.record(&route, &replacement_pairs(&originals, &shared), &originals);
        cache.record(&route, &replacement_pairs(&shared, &reduced), &shared);

        assert_eq!(cache.routes.values().next().unwrap().len(), 2);
        let mut rebuilt = image_messages(&originals);
        assert_eq!(cache.apply(&mut rebuilt, &route), 2);
        assert_eq!(rebuilt, image_messages(&reduced));
        let mut independent = image_messages(&shared);
        assert_eq!(cache.apply(&mut independent, &route), 0);
        assert_eq!(independent, image_messages(&shared));
    }

    #[test]
    fn cache_keeps_a_large_batch_and_evicts_oldest_unused_entries() {
        let route = provider("http://127.0.0.1:1/v1", "model-a");
        let originals: Vec<String> = urls("BIG", 40, &"X".repeat(200));
        let shrunk: Vec<String> = urls("SM", 40, &"Y".repeat(50));
        let mut cache = ImageShrinks::default();
        cache.record(&route, &replacement_pairs(&originals, &shrunk), &[]);
        assert_eq!(cache.routes.values().next().unwrap().len(), 40, "a batch bigger than 32 protects its own entries");
        let mut all = image_messages(&originals);
        assert_eq!(cache.apply(&mut all, &route), 40);

        let more_orig: Vec<String> = urls("MORE", 15, &"M".repeat(200));
        let more_shrunk: Vec<String> = urls("MS", 15, &"N".repeat(50));
        let active: Vec<String> = shrunk.iter().chain(more_orig.iter()).cloned().collect();
        cache.record(&route, &replacement_pairs(&more_orig, &more_shrunk), &active);
        assert_eq!(cache.routes.values().next().unwrap().len(), 55, "live images are never evicted");
        let all_orig: Vec<String> = originals.iter().chain(more_orig.iter()).cloned().collect();
        let mut all_55 = image_messages(&all_orig);
        assert_eq!(cache.apply(&mut all_55, &route), 55);

        let extra: Vec<String> = vec!["data:image/png;base64,EXTRA".into()];
        cache.record(&route, &[(extra[0].clone(), "data:image/jpeg;base64,EXTRA_S".into())], &[]);
        assert_eq!(cache.routes.values().next().unwrap().len(), SHRUNK_IMAGE_CACHE_MAX);
        assert!(cache.routes.values().all(|entries| entries.len() <= SHRUNK_IMAGE_CACHE_MAX));
        let mut rebuilt = image_messages(&all_orig);
        assert_eq!(cache.apply(&mut rebuilt, &route), 31, "nine oldest unused entries were evicted");
        let first_unmapped = rebuilt[0]["content"].as_array().unwrap().iter().take(9).enumerate()
            .all(|(index, part)| part["image_url"]["url"] == originals[index]);
        assert!(first_unmapped, "the oldest nine keep their original urls");
        let mut extra_msg = image_messages(&extra);
        assert_eq!(cache.apply(&mut extra_msg, &route), 1);
    }

    #[test]
    fn cache_protects_live_entries_by_digest_and_by_shrunk_value() {
        let route = provider("http://127.0.0.1:1/v1", "model-a");
        let originals: Vec<String> = urls("OLD", 40, &"X".repeat(100));
        let shrunk: Vec<String> = urls("OLD_S", 40, &"Y".repeat(50));
        let more_orig: Vec<String> = urls("NEW", 5, &"Z".repeat(100));
        let more_shrunk: Vec<String> = urls("NEW_S", 5, &"W".repeat(50));
        let expected: Vec<usize> = (0..10).chain(23..40).collect();

        let mut by_digest = ImageShrinks::default();
        by_digest.record(&route, &replacement_pairs(&originals, &shrunk), &[]);
        by_digest.record(&route, &replacement_pairs(&more_orig, &more_shrunk), &originals[..10]);
        assert_eq!(by_digest.routes.values().next().unwrap().len(), 32);
        let mut rebuilt = image_messages(&originals);
        assert_eq!(by_digest.apply(&mut rebuilt, &route), 27);
        let mapped: Vec<usize> = rebuilt[0]["content"].as_array().unwrap().iter().enumerate()
            .filter(|(index, part)| part["image_url"]["url"].as_str().unwrap() != originals[*index])
            .map(|(index, _)| index).collect();
        assert_eq!(mapped, expected);

        let mut by_value = ImageShrinks::default();
        by_value.record(&route, &replacement_pairs(&originals, &shrunk), &[]);
        by_value.record(&route, &replacement_pairs(&more_orig, &more_shrunk), &shrunk[..10]);
        assert_eq!(by_value.routes.values().next().unwrap().len(), 32);
        let mut rebuilt = image_messages(&originals);
        assert_eq!(by_value.apply(&mut rebuilt, &route), 27);
        let mapped: Vec<usize> = rebuilt[0]["content"].as_array().unwrap().iter().enumerate()
            .filter(|(index, part)| part["image_url"]["url"].as_str().unwrap() != originals[*index])
            .map(|(index, _)| index).collect();
        assert_eq!(mapped, expected);
        assert_eq!(rebuilt[0]["content"][0]["image_url"]["url"], shrunk[0]);
        assert_eq!(rebuilt[0]["content"][10]["image_url"]["url"], originals[10]);
        let mut extra = image_messages(&more_orig);
        assert_eq!(by_value.apply(&mut extra, &route), 5);
    }

    #[test]
    fn payload_image_target_bytes_uses_the_aggressive_formula_from_the_second_attempt() {
        let lengths = [8_000_000, 10_000_000];
        let error = "Request in excess of 10MB. That's too big.";
        assert_eq!(payload_image_target_bytes(&lengths, 18_001_000, error, 0), Some(3_669_516));
        assert_eq!(payload_image_target_bytes(&lengths, 18_001_000, error, 1), Some(786_432));
        assert_eq!(payload_image_target_bytes(&lengths, 18_001_000, error, 2), Some(786_432));
    }

    #[test]
    fn terminal_byte_cap_messages_keep_status_and_parsed_limit() {
        for (limit, expected) in [
            (10 * 1024 * 1024, "10 MB"),
            (512 * 1024, "512 KB"),
            (1536 * 1024, "1536 KB"),
            (70_000, "70000 bytes"),
        ] {
            assert_eq!(describe_limit(limit), expected);
        }
        let both = crate::provider::provider_error(&json!({
            "status":413, "error":{"message":"Request in excess of 10MB. That's too big."}
        }));
        assert_eq!(
            single_turn_too_large_message(&both),
            "This message alone exceeds the provider's request size limit (HTTP 413, limit 10 MB), so older context was not compressed. Shorten it or attach fewer images.",
        );
        assert_eq!(
            request_too_large_message(&both),
            "This request is too large for the provider even after reducing its inline images and older context (HTTP 413, limit 10 MB). Shorten the message or start a new conversation.",
        );
        let limit_only = anyhow::anyhow!("Request body larger than 2MB");
        assert_eq!(
            single_turn_too_large_message(&limit_only),
            "This message alone exceeds the provider's request size limit (limit 2 MB), so older context was not compressed. Shorten it or attach fewer images.",
        );
        assert_eq!(
            request_too_large_message(&limit_only),
            "This request is too large for the provider even after reducing its inline images and older context (limit 2 MB). Shorten the message or start a new conversation.",
        );
        let status_only = crate::provider::provider_error(&json!({
            "status":413, "error":{"message":"Payload too large"}
        }));
        assert_eq!(
            single_turn_too_large_message(&status_only),
            "This message alone exceeds the provider's request size limit (HTTP 413), so older context was not compressed. Shorten it or attach fewer images.",
        );
        assert_eq!(
            request_too_large_message(&status_only),
            "This request is too large for the provider even after reducing its inline images and older context (HTTP 413). Shorten the message or start a new conversation.",
        );
        let neither = anyhow::anyhow!("Request body too large");
        assert_eq!(
            single_turn_too_large_message(&neither),
            "This message alone exceeds the provider's request size limit, so older context was not compressed. Shorten it or attach fewer images.",
        );
        assert_eq!(
            request_too_large_message(&neither),
            "This request is too large for the provider even after reducing its inline images and older context. Shorten the message or start a new conversation.",
        );
    }

    #[test]
    fn single_turn_guard_finds_the_newest_user_message_against_a_declared_cap() {
        let text = "x".repeat(70_000);
        let message = json!({"role":"user","content":text});
        let size = serialized_value_bytes(&message);
        let exact = format!("Request in excess of {size} bytes");
        let below = format!("Request in excess of {} bytes", size + 1);
        let messages = vec![json!({"role":"system","content":"prompt"}), message.clone()];
        assert!(single_turn_exceeds(&messages, &exact), "equal to the cap counts");
        assert!(!single_turn_exceeds(&messages, &below));
        assert!(!single_turn_exceeds(&messages, "Request body too large"), "no declared size");
        assert!(!single_turn_exceeds(&[json!({"role":"system","content":"prompt"})], &exact), "no user message");
        let older = vec![
            json!({"role":"user","content":"y".repeat(200_000)}),
            json!({"role":"assistant","content":"ok"}),
            json!({"role":"user","content":"short follow-up"}),
        ];
        assert!(!single_turn_exceeds(&older, &exact), "an older huge turn does not block a short new one");
        assert!(single_turn_exceeds(&older[..1], &exact), "the huge turn itself is over the cap");
        let big = json!({"role":"user","content":"z".repeat(1_100_000)});
        assert!(single_turn_exceeds(&[big.clone(), json!({"role":"user","content":big})], "Request in excess of 1MB"));
    }

    #[test]
    fn compaction_progress_needs_five_percent_or_crossing_the_declared_cap() {
        let no_limit = anyhow::anyhow!("Request body too large");
        let cap = anyhow::anyhow!("Request in excess of 1MB. That's too big.");
        let bytes_cap = anyhow::anyhow!("Request body exceeds 1000000 bytes");
        for (before, after, error, expected) in [
            (1_000_000, 0, &cap, false),
            (1_000_000, 1_000_000, &cap, false),
            (1_000_000, 1_000_001, &cap, false),
            (1_100_000, 1_048_576, &cap, false),
            (1_100_000, 1_048_575, &cap, true),
            (1_100_000, 1_045_000, &cap, true),
            (1_060_000, 1_010_000, &bytes_cap, false),
            (1_100_000, 1_040_000, &bytes_cap, true),
            (1_000_000, 949_000, &no_limit, true),
            (1_000_000, 945_000, &no_limit, true),
            (1_000_000, 950_000, &no_limit, false),
        ] {
            assert_eq!(compaction_reduced(before, after, error), expected,
                "before={before} after={after} error={error:#}");
        }
    }

    #[test]
    fn wire_bytes_measures_cached_shrinks_without_changing_messages() {
        let route = provider("http://127.0.0.1:1/v1", "model-a");
        let orig = "data:image/png;base64,ORIGINAL_PAYLOAD".to_owned();
        let shrunk = "data:image/jpeg;base64,SMALL".to_owned();
        let mut cache = ImageShrinks::default();
        cache.record(&route, &[(orig.clone(), shrunk.clone())], &[]);
        let messages = image_messages(&[orig.clone()]);
        let before = serialized_bytes(&messages);
        let after = wire_bytes(&messages, &cache, &route);
        assert_eq!(messages[0]["content"][0]["image_url"]["url"], orig, "the caller's messages stay original");
        let mut expected = messages.clone();
        cache.apply(&mut expected, &route);
        assert_eq!(expected[0]["content"][0]["image_url"]["url"], shrunk);
        assert_eq!(after, serialized_bytes(&expected));
        assert!(after < before);
    }

    fn cap_error(message: &str) -> anyhow::Error {
        anyhow::anyhow!("Provider stream error - {message}")
    }

    #[test]
    fn body_cap_step_shrinks_once_then_falls_through_and_bounds_attempts() {
        let route = provider("http://127.0.0.1:1/v1", "model-a");
        let mut cache = ImageShrinks::default();
        let first = png_url(240, 180, 31);
        let second = png_url(240, 180, 33);
        let mut messages = vec![json!({"role":"user","content":[
            {"type":"image_url","image_url":{"url":first}},
            {"type":"image_url","image_url":{"url":second}},
        ]})];
        let error = cap_error("Error code: 413 - {'status': 413, 'message': \"Request in excess of 400 KB.\"}");
        let mut attempts = 0u8;
        assert!(matches!(body_cap_step(&mut cache, &mut messages, &route, &error, &mut attempts), BodyCapStep::Retry));
        assert_eq!(attempts, 1);
        assert!(cache.routes.values().next().unwrap().len() == 2, "both images were recorded");
        let urls: Vec<&str> = messages[0]["content"].as_array().unwrap().iter()
            .map(|part| part["image_url"]["url"].as_str().unwrap()).collect();
        assert!(urls.iter().all(|url| url.starts_with(JPEG_PREFIX)));
        let shrunk_bytes = serialized_bytes(&messages);

                let step = body_cap_step(&mut cache, &mut messages, &route, &error, &mut attempts);
        assert!(matches!(step, BodyCapStep::Compact), "shrunk images no longer meet the image budget floor");
        assert_eq!(attempts, 1);
        assert!(shrunk_bytes > 0);

        let mut corrupt_messages = vec![json!({"role":"user","content":[
            {"type":"image_url","image_url":{"url": format!("data:image/png;base64,{}", "AAAA".repeat(35_000))}},
            {"type":"image_url","image_url":{"url": format!("data:image/png;base64,{}", "BBBB".repeat(35_000))}},
        ]})];
        let mut corrupt_attempts = 0u8;
        let step = body_cap_step(&mut cache, &mut corrupt_messages, &route, &error, &mut corrupt_attempts);
        assert!(matches!(step, BodyCapStep::Compact), "a failed shrink pass still counts its attempt");
        assert_eq!(corrupt_attempts, 1);

        let mut at_cap = 2u8;
        let mut huge = vec![json!({"role":"user","content":"x".repeat(70_000)})];
        let exact = anyhow::anyhow!("Request in excess of 70000 bytes");
        let step = body_cap_step(&mut cache, &mut huge, &route, &exact, &mut at_cap);
        assert!(matches!(step, BodyCapStep::SingleTurnTooLarge));
        assert_eq!(at_cap, 2, "a capped attempt budget is not incremented again");
    }

    #[test]
    fn body_cap_step_fails_fast_for_a_single_turn_over_a_declared_cap() {
        let route = provider("http://127.0.0.1:1/v1", "model-a");
        let mut cache = ImageShrinks::default();
        let mut attempts = 0u8;
        let mut messages = vec![
            json!({"role":"system","content":"prompt"}),
            json!({"role":"user","content":"x".repeat(70_000)}),
        ];
        let error = anyhow::anyhow!("Request in excess of 70,000 bytes");
        let step = body_cap_step(&mut cache, &mut messages, &route, &error, &mut attempts);
        assert!(matches!(step, BodyCapStep::SingleTurnTooLarge));
        assert_eq!(attempts, 0);
        assert!(message_after_step_unchanged(&messages));

        let mut tiny = vec![json!({"role":"user","content":"short"})];
        let step = body_cap_step(&mut cache, &mut tiny, &route, &error, &mut attempts);
        assert!(matches!(step, BodyCapStep::Compact));
    }

    #[test]
    fn size_refusal_retry_cap_allows_three_retries_then_fails() {
        let mut retries = 0u8;
        for attempt in 1..=MAX_SIZE_REFUSAL_RETRIES {
            count_size_refusal_retry(&mut retries).expect("retry within the allowance");
            assert_eq!(retries, attempt);
        }
        let error = count_size_refusal_retry(&mut retries).expect_err("retry beyond the allowance");
        assert!(error.to_string().contains("3 recovery attempts"), "{error}");
        assert_eq!(retries, MAX_SIZE_REFUSAL_RETRIES + 1);
    }

    fn message_after_step_unchanged(messages: &[Value]) -> bool {
        messages.len() == 2 && messages[1]["content"].as_str().is_some_and(|text| text.len() == 70_000)
    }
}
