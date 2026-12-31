use base64::Engine;
use std::collections::BTreeMap;

pub(crate) const MAX_TEXT: usize = 262144;
const MAX_HEADER_BYTES: usize = 64 * 1024;
const MAX_HEADER_COUNT: usize = 128;
const MAX_HEADER_LINE: usize = 8192;
const MAX_REPLY_TEXT: usize = 64 * 1024;
const MAX_ATTACHMENTS: usize = 8;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum MimeError {
    Malformed(&'static str),
    Unsupported(&'static str),
    TooLarge(&'static str),
}

impl std::fmt::Display for MimeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed(reason) => write!(f, "malformed mail: {reason}"),
            Self::Unsupported(reason) => write!(f, "unsupported mail: {reason}"),
            Self::TooLarge(reason) => write!(f, "mail too large: {reason}"),
        }
    }
}

impl std::error::Error for MimeError {}

#[derive(Clone, Debug, Default)]
pub(crate) struct Headers {
    entries: Vec<(String, String)>,
}

impl Headers {
    pub(crate) fn parse(raw: &[u8]) -> Result<Self, MimeError> {
        if raw.len() > MAX_HEADER_BYTES {
            return Err(MimeError::TooLarge("headers"));
        }
        let header_end = find_header_end(raw).unwrap_or(raw.len());
        let section = &raw[..header_end];
        let text = String::from_utf8_lossy(section);
        let mut entries: Vec<(String, String)> = Vec::new();
        for raw_line in text.split('\n') {
            let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
            if line.is_empty() {
                break;
            }
            if line.len() > MAX_HEADER_LINE {
                return Err(MimeError::TooLarge("header line"));
            }
            if line.starts_with(' ') || line.starts_with('\t') {
                let Some((_, value)) = entries.last_mut() else {
                    return Err(MimeError::Malformed("orphan header continuation"));
                };
                value.push(' ');
                value.push_str(line.trim());
                continue;
            }
            let Some((name, value)) = line.split_once(':') else {
                return Err(MimeError::Malformed("header without colon"));
            };
            let name = name.trim().to_ascii_lowercase();
            if name.is_empty()
                || name.len() > 128
                || !name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            {
                return Err(MimeError::Malformed("invalid header name"));
            }
            if entries.len() >= MAX_HEADER_COUNT {
                return Err(MimeError::TooLarge("header count"));
            }
            if matches!(name.as_str(), "from" | "message-id")
                && entries.iter().any(|(key, _)| key == &name)
            {
                return Err(MimeError::Malformed("duplicate identity header"));
            }
            entries.push((name, value.trim().to_owned()));
        }
        Ok(Self { entries })
    }

    pub(crate) fn first(&self, name: &str) -> Option<&str> {
        self.entries
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub(crate) fn all(&self, name: &str) -> impl Iterator<Item = &str> {
        self.entries
            .iter()
            .filter(move |(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// [`Headers::parse`] stops scanning at the first empty line anyway, so a substituted `None`
/// (which widens the scanned section to the whole buffer) is not observable.
#[cfg_attr(test, mutants::skip)]
fn find_header_end(raw: &[u8]) -> Option<usize> {
    if let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
        return Some(pos);
    }
    raw.windows(2).position(|window| window == b"\n\n")
}

pub(crate) fn split_message(raw: &[u8]) -> Result<(&[u8], &[u8]), MimeError> {
    if let Some(pos) = raw.windows(4).position(|window| window == b"\r\n\r\n") {
        return Ok((&raw[..pos], &raw[pos + 4..]));
    }
    if let Some(pos) = raw.windows(2).position(|window| window == b"\n\n") {
        return Ok((&raw[..pos], &raw[pos + 2..]));
    }
    Err(MimeError::Malformed("missing header separator"))
}

pub(crate) fn body_hash(raw: &[u8]) -> String {
    let body = split_message(raw).map(|(_, body)| body).unwrap_or(raw);
    hex(ring::digest::digest(&ring::digest::SHA256, body).as_ref())
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

pub(crate) fn sha256_hex(parts: &[&[u8]]) -> String {
    let mut context = ring::digest::Context::new(&ring::digest::SHA256);
    for part in parts {
        context.update(part);
    }
    hex(context.finish().as_ref())
}

fn strip_comments(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut depth = 0usize;
    let mut quoted = false;
    let mut escaped = false;
    for ch in value.chars() {
        if quoted {
            if escaped {
                escaped = false;
                if depth == 0 {
                    out.push(ch);
                }
            } else if ch == '\\' {
                escaped = true;
                if depth == 0 {
                    out.push(ch);
                }
            } else {
                if ch == '"' {
                    quoted = false;
                }
                if depth == 0 {
                    out.push(ch);
                }
            }
            continue;
        }
        match ch {
            '"' if depth == 0 => {
                quoted = true;
                out.push(ch);
            }
            '(' => depth += 1,
            ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out
}

pub(crate) fn parse_single_mailbox(value: &str) -> Option<String> {
    let value = strip_comments(value);
    let mut quote = false;
    let mut angle = false;
    let mut escaped = false;
    for ch in value.chars() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quote {
            escaped = true;
            continue;
        }
        if ch == '"' && !angle {
            quote = !quote;
            continue;
        }
        if quote {
            continue;
        }
        match ch {
            '<' => angle = true,
            '>' => angle = false,
            ',' | ';' => return None,
            _ => {}
        }
    }
    if quote {
        return None;
    }
    let trimmed = value.trim();
    let address = if let Some(start) = trimmed.rfind('<') {
        let end = trimmed[start + 1..].find('>')? + start + 1;
        if !trimmed[end + 1..].trim().is_empty() {
            return None;
        }
        trimmed[start + 1..end].trim()
    } else {
        trimmed.trim_matches('"')
    };
    normalize_address(address)
}

pub(crate) fn normalize_address(raw: &str) -> Option<String> {
    let address = raw.trim();
    if address.is_empty() || address.len() > 254 {
        return None;
    }
    if address.chars().any(|ch| {
        ch.is_control()
            || ch.is_whitespace()
            || matches!(
                ch,
                '<' | '>' | ',' | ';' | ':' | '"' | '(' | ')' | '[' | ']' | '\\'
            )
    }) {
        return None;
    }
    let (local, domain) = address.split_once('@')?;
    if domain.is_empty() || domain.contains('@') || local.is_empty() {
        return None;
    }
    if local.starts_with('.') || local.ends_with('.') || local.contains("..") {
        return None;
    }
    if domain.starts_with('.') || domain.ends_with('.') || domain.contains("..") {
        return None;
    }
    if !domain
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'.' || b == b'_')
    {
        return None;
    }
    Some(address.to_ascii_lowercase())
}

fn domain_of(value: &str) -> Option<String> {
    let value = value.trim().trim_matches('"').trim_start_matches('@');
    let domain = value.rsplit('@').next()?.trim().trim_end_matches('.');
    if domain.is_empty() {
        return None;
    }
    Some(domain.to_ascii_lowercase())
}

fn aligned(left: &str, right: &str) -> bool {
    left.eq_ignore_ascii_case(right)
}

pub(crate) fn authenticate(
    headers: &Headers,
    from_address: &str,
    authserv_id: Option<&str>,
    trust_authserv: bool,
) -> bool {
    if !trust_authserv {
        return false;
    }
    let Some(expected) = authserv_id.map(str::trim).filter(|value| !value.is_empty()) else {
        return false;
    };
    let Some(topmost) = headers.all("authentication-results").next() else {
        return false;
    };
    let cleaned = strip_comments(topmost);
    let Some((authserv, rest)) = cleaned.split_once(';') else {
        return false;
    };
    if !authserv
        .trim()
        .trim_end_matches('.')
        .eq_ignore_ascii_case(expected.trim_end_matches('.'))
    {
        return false;
    }
    let Some(from_domain) = domain_of(from_address) else {
        return false;
    };
    let mut dmarc_pass = false;
    let mut dmarc_fail = false;
    let mut spf_pass = false;
    let mut dkim_pass = false;
    for clause in rest.split(';') {
        let mut words = clause.split_whitespace();
        let Some(head) = words.next() else { continue };
        let Some((method, result)) = head.split_once('=') else {
            continue;
        };
        let method = method.to_ascii_lowercase();
        let result = result.to_ascii_lowercase();
        let mut props = BTreeMap::new();
        for word in words {
            if let Some((key, value)) = word.split_once('=') {
                props.insert(
                    key.to_ascii_lowercase(),
                    value.trim_matches('"').to_ascii_lowercase(),
                );
            }
        }
        match method.as_str() {
            "dmarc" => {
                if result == "fail" {
                    dmarc_fail = true;
                } else if result == "pass"
                    && props
                        .get("header.from")
                        .and_then(|value| domain_of(value))
                        .is_some_and(|domain| aligned(&domain, &from_domain))
                {
                    dmarc_pass = true;
                }
            }
            "spf"
                if result == "pass"
                    && props
                        .get("smtp.mailfrom")
                        .and_then(|value| domain_of(value))
                        .is_some_and(|domain| aligned(&domain, &from_domain)) =>
            {
                spf_pass = true;
            }
            "dkim"
                if result == "pass"
                    && props
                        .get("header.d")
                        .and_then(|value| domain_of(value))
                        .is_some_and(|domain| aligned(&domain, &from_domain)) =>
            {
                dkim_pass = true;
            }
            _ => {}
        }
    }
    if dmarc_fail {
        return false;
    }
    dmarc_pass || spf_pass || dkim_pass
}

pub(crate) fn filter_reason(headers: &Headers, own_address: &str) -> Option<&'static str> {
    let own = own_address.to_ascii_lowercase();
    if headers
        .first("from")
        .and_then(parse_single_mailbox)
        .is_some_and(|address| address == own)
    {
        return Some("own_submission");
    }
    if headers
        .first("return-path")
        .is_some_and(|value| value.trim() == "<>")
    {
        return Some("bounce");
    }
    if let Some(from) = headers.first("from").and_then(parse_single_mailbox) {
        let local = from.split('@').next().unwrap_or_default();
        if local.starts_with("mailer-daemon") || local.starts_with("postmaster") {
            return Some("bounce");
        }
    }
    if headers
        .first("content-type")
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("multipart/report"))
    {
        return Some("bounce");
    }
    if headers.first("list-id").is_some()
        || headers.first("list-post").is_some()
        || headers.first("list-unsubscribe").is_some()
    {
        return Some("mailing_list");
    }
    if let Some(auto) = headers.first("auto-submitted")
        && !auto.trim().eq_ignore_ascii_case("no")
    {
        return Some("automated");
    }
    if headers.first("precedence").is_some_and(|value| {
        matches!(
            value.trim().to_ascii_lowercase().as_str(),
            "bulk" | "list" | "junk"
        )
    }) {
        return Some("automated");
    }
    if headers.first("x-autoreply").is_some() || headers.first("x-autorespond").is_some() {
        return Some("automated");
    }
    if headers.first("x-loop").is_some() {
        return Some("loop");
    }
    None
}

pub(crate) fn normalize_message_id(raw: &str) -> Option<String> {
    let value = raw.trim();
    let value = value
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
        .unwrap_or(value)
        .trim();
    if value.is_empty()
        || value.len() > 512
        || value
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || matches!(ch, '<' | '>' | '"'))
    {
        return None;
    }
    Some(value.to_owned())
}

#[derive(Clone)]
pub(crate) struct ParsedAttachment {
    pub name: String,
    pub bytes: Vec<u8>,
}

pub(crate) struct ParsedMail {
    pub text: String,
    pub attachments: Vec<ParsedAttachment>,
}

pub(crate) struct MimeLimits {
    pub max_message_bytes: usize,
    pub max_attachment_bytes: usize,
    pub max_parts: usize,
    pub max_depth: usize,
    pub skip_attachments: bool,
}

impl Default for MimeLimits {
    fn default() -> Self {
        Self {
            max_message_bytes: 1024 * 1024,
            max_attachment_bytes: 4 * 1024 * 1024,
            max_parts: 32,
            max_depth: 8,
            skip_attachments: false,
        }
    }
}

struct Context<'a> {
    limits: &'a MimeLimits,
    parts: usize,
}

#[derive(Default)]
struct Part {
    plain: Vec<String>,
    html: Vec<String>,
    attachments: Vec<ParsedAttachment>,
}

pub(crate) fn parse_mail(raw: &[u8], limits: &MimeLimits) -> Result<ParsedMail, MimeError> {
    if raw.len() > limits.max_message_bytes {
        return Err(MimeError::TooLarge("message"));
    }
    let (header_bytes, body) = split_message(raw)?;
    let headers = Headers::parse(header_bytes)?;
    let mut context = Context { limits, parts: 0 };
    let part = parse_part(&headers, body, 0, &mut context)?;
    let text = if !part.plain.is_empty() {
        part.plain.join("\n\n")
    } else if !part.html.is_empty() {
        part.html.join("\n\n")
    } else {
        String::new()
    };
    if text.len() > MAX_TEXT {
        return Err(MimeError::TooLarge("text"));
    }
    if part.attachments.len() > MAX_ATTACHMENTS {
        return Err(MimeError::TooLarge("attachments"));
    }
    Ok(ParsedMail {
        text,
        attachments: part.attachments,
    })
}

fn parse_part(
    headers: &Headers,
    body: &[u8],
    depth: usize,
    context: &mut Context<'_>,
) -> Result<Part, MimeError> {
    if depth > context.limits.max_depth {
        return Err(MimeError::TooLarge("mime nesting"));
    }
    let content_type = headers
        .first("content-type")
        .map(parse_content_type)
        .transpose()?
        .unwrap_or_else(|| ("text".into(), "plain".into(), BTreeMap::new()));
    let (kind, subtype, params) = content_type;
    if kind == "multipart" {
        return parse_multipart(&params, &subtype, body, depth, context);
    }
    let encoding = headers
        .first("content-transfer-encoding")
        .map(|value| value.trim().to_ascii_lowercase())
        .unwrap_or_else(|| "7bit".into());
    let disposition = headers
        .first("content-disposition")
        .map(parse_content_disposition)
        .transpose()?;
    let filename = disposition
        .as_ref()
        .and_then(|(_, params)| {
            params
                .get("filename")
                .or_else(|| params.get("filename*"))
                .cloned()
        })
        .or_else(|| params.get("name").cloned());
    let is_text = kind == "text" && matches!(subtype.as_str(), "plain" | "html");
    let is_attachment = disposition
        .as_ref()
        .is_some_and(|(kind, _)| kind == "attachment")
        || filename.is_some()
        || !is_text;
    if is_text && !is_attachment {
        let decoded = decode_transfer(body, &encoding, context.limits.max_message_bytes)?;
        let charset = params
            .get("charset")
            .map(|value| value.to_ascii_lowercase())
            .unwrap_or_else(|| "us-ascii".into());
        let text = decode_charset(&decoded, &charset);
        let mut part = Part::default();
        if subtype == "plain" {
            part.plain.push(text);
        } else {
            part.html.push(sanitize_html(&text));
        }
        return Ok(part);
    }
    if context.limits.skip_attachments {
        return Ok(Part::default());
    }
    let bytes = decode_transfer(body, &encoding, context.limits.max_attachment_bytes)?;
    if bytes.is_empty() {
        return Err(MimeError::Malformed("empty attachment"));
    }
    let mut attachments = Vec::new();
    let name = sanitize_filename(filename.as_deref(), context.parts.max(1), &kind, &subtype);
    attachments.push(ParsedAttachment { name, bytes });
    Ok(Part {
        attachments,
        ..Part::default()
    })
}

fn parse_multipart(
    params: &BTreeMap<String, String>,
    subtype: &str,
    body: &[u8],
    depth: usize,
    context: &mut Context<'_>,
) -> Result<Part, MimeError> {
    let Some(boundary) = params.get("boundary").filter(|value| !value.is_empty()) else {
        return Err(MimeError::Malformed("multipart without boundary"));
    };
    if boundary.len() > 200 {
        return Err(MimeError::Malformed("multipart boundary too long"));
    }
    let children = split_multipart(body, boundary)?;
    let mut parsed = Vec::new();
    for child in children {
        context.parts += 1;
        if context.parts > context.limits.max_parts {
            return Err(MimeError::TooLarge("mime part count"));
        }
        let (child_headers, child_body) = split_message(child)?;
        let child_headers = Headers::parse(child_headers)?;
        parsed.push(parse_part(&child_headers, child_body, depth + 1, context)?);
    }
    if subtype == "alternative" {
        if let Some(chosen) = parsed.iter().find(|part| !part.plain.is_empty()) {
            return Ok(Part {
                plain: chosen.plain.clone(),
                html: chosen.html.clone(),
                attachments: chosen.attachments.clone(),
            });
        }
        if let Some(chosen) = parsed.iter().find(|part| !part.html.is_empty()) {
            return Ok(Part {
                plain: chosen.plain.clone(),
                html: chosen.html.clone(),
                attachments: chosen.attachments.clone(),
            });
        }
        let attachments = parsed
            .into_iter()
            .flat_map(|part| part.attachments)
            .collect();
        return Ok(Part {
            attachments,
            ..Part::default()
        });
    }
    let mut merged = Part::default();
    for part in parsed {
        merged.plain.extend(part.plain);
        merged.html.extend(part.html);
        merged.attachments.extend(part.attachments);
    }
    Ok(merged)
}

fn parse_content_type(
    value: &str,
) -> Result<(String, String, BTreeMap<String, String>), MimeError> {
    let value = strip_comments(value);
    let mut parts = value.split(';');
    let head = parts.next().unwrap_or_default().trim();
    let (kind, subtype) = head
        .split_once('/')
        .ok_or(MimeError::Malformed("invalid content type"))?;
    let kind = validate_token(kind)?.to_ascii_lowercase();
    let subtype = validate_token(subtype)?.to_ascii_lowercase();
    let mut params = BTreeMap::new();
    for part in parts {
        if let Some((key, value)) = part.split_once('=') {
            let key = key.trim().to_ascii_lowercase();
            let value = unquote(value.trim());
            if !key.is_empty() {
                params.insert(key, decode_rfc2231(&value));
            }
        }
    }
    Ok((kind, subtype, params))
}

fn parse_content_disposition(value: &str) -> Result<(String, BTreeMap<String, String>), MimeError> {
    let value = strip_comments(value);
    let mut parts = value.split(';');
    let head = parts.next().unwrap_or_default().trim();
    let kind = validate_token(head)?.to_ascii_lowercase();
    let mut params = BTreeMap::new();
    for part in parts {
        if let Some((key, value)) = part.split_once('=') {
            let key = key.trim().to_ascii_lowercase();
            let value = unquote(value.trim());
            if !key.is_empty() {
                params.insert(key, decode_rfc2231(&value));
            }
        }
    }
    Ok((kind, params))
}

fn validate_token(value: &str) -> Result<&str, MimeError> {
    let value = value.trim();
    if value.is_empty()
        || value.len() > 128
        || !value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'))
    {
        return Err(MimeError::Malformed("invalid mime token"));
    }
    Ok(value)
}

fn unquote(value: &str) -> String {
    let value = value.trim();
    if value.len() >= 2 && value.starts_with('"') && value.ends_with('"') {
        let inner = &value[1..value.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                out.push(ch);
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else {
                out.push(ch);
            }
        }
        out
    } else {
        value.to_owned()
    }
}

fn decode_rfc2231(value: &str) -> String {
    let Some((charset, rest)) = value.split_once("''") else {
        return value.to_owned();
    };
    let mut out = Vec::new();
    let bytes = rest.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[index + 1..index + 3])
            && let Ok(byte) = u8::from_str_radix(hex, 16)
        {
            out.push(byte);
            index = index.saturating_add(3);
            continue;
        }
        out.push(bytes[index]);
        index = index.saturating_add(1);
    }
    if charset.eq_ignore_ascii_case("utf-8") {
        String::from_utf8_lossy(&out).into_owned()
    } else {
        decode_charset(&out, charset)
    }
}

fn split_multipart<'a>(body: &'a [u8], boundary: &str) -> Result<Vec<&'a [u8]>, MimeError> {
    let mut marker = Vec::with_capacity(boundary.len() + 2);
    marker.extend_from_slice(b"--");
    marker.extend_from_slice(boundary.as_bytes());
    let mut markers: Vec<(usize, usize, bool)> = Vec::new();
    let mut start = 0usize;
    loop {
        let line_end = body[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map(|pos| start + pos)
            .unwrap_or(body.len());
        let mut line = &body[start..line_end];
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        if line.starts_with(&marker) {
            let rest = &line[marker.len()..];
            let closing = rest.starts_with(b"--");
            let trailing = if closing { &rest[2..] } else { rest };
            if trailing.iter().all(|b| *b == b' ' || *b == b'\t') {
                let next = body.len().min(line_end + 1);
                markers.push((start, next, closing));
            }
        }
        if line_end == body.len() {
            break;
        }
        start = line_end.saturating_add(1);
    }
    if markers.is_empty() {
        return Err(MimeError::Malformed("multipart boundary not found"));
    }
    let mut parts = Vec::new();
    let mut open: Option<usize> = None;
    for (line_start, next, closing) in markers {
        if let Some(part_start) = open.take() {
            let mut end = line_start;
            if end >= 2 && &body[end - 2..end] == b"\r\n" {
                end -= 2;
            } else if body[..end].ends_with(b"\n") {
                end -= 1;
            }
            if end > part_start {
                parts.push(&body[part_start..end]);
            }
        }
        if !closing {
            open = Some(next);
        }
    }
    Ok(parts)
}

fn decode_transfer(body: &[u8], encoding: &str, limit: usize) -> Result<Vec<u8>, MimeError> {
    match encoding {
        "base64" => {
            let cleaned: Vec<u8> = body
                .iter()
                .copied()
                .filter(|byte| !byte.is_ascii_whitespace())
                .collect();
            if cleaned.len() > limit.saturating_mul(2).saturating_add(8) {
                return Err(MimeError::TooLarge("base64 attachment"));
            }
            let mut padded = cleaned;
            while !padded.len().is_multiple_of(4) {
                padded.push(b'=');
            }
            let decoded = base64::engine::general_purpose::STANDARD
                .decode(&padded)
                .map_err(|_| MimeError::Malformed("invalid base64"))?;
            if decoded.len() > limit {
                return Err(MimeError::TooLarge("decoded attachment"));
            }
            Ok(decoded)
        }
        "quoted-printable" => decode_quoted_printable(body, limit),
        "7bit" | "8bit" | "binary" => {
            if body.len() > limit {
                return Err(MimeError::TooLarge("decoded attachment"));
            }
            Ok(body.to_vec())
        }
        _ => Err(MimeError::Unsupported("content-transfer-encoding")),
    }
}

fn decode_quoted_printable(body: &[u8], limit: usize) -> Result<Vec<u8>, MimeError> {
    let mut out = Vec::with_capacity(body.len());
    let mut index = 0;
    while index < body.len() {
        let byte = body[index];
        if byte == b'=' {
            if index + 1 < body.len() && body[index + 1] == b'\n' {
                index += 2;
                continue;
            }
            if index + 2 < body.len() && body[index + 1] == b'\r' && body[index + 2] == b'\n' {
                index += 3;
                continue;
            }
            if index + 2 < body.len() {
                let high = hex_value(body[index + 1]);
                let low = hex_value(body[index + 2]);
                if let (Some(high), Some(low)) = (high, low) {
                    out.push(high * 16 + low);
                    index += 3;
                    if out.len() > limit {
                        return Err(MimeError::TooLarge("decoded attachment"));
                    }
                    continue;
                }
            }
        }
        out.push(byte);
        index += 1;
        if out.len() > limit {
            return Err(MimeError::TooLarge("decoded attachment"));
        }
    }
    Ok(out)
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn decode_charset(bytes: &[u8], charset: &str) -> String {
    match charset {
        "iso-8859-1" | "latin1" | "latin-1" => bytes.iter().map(|&b| b as char).collect(),
        "windows-1252" | "cp1252" => bytes
            .iter()
            .map(|&b| match b {
                0x80 => '\u{20ac}',
                0x82 => '\u{201a}',
                0x83 => '\u{0192}',
                0x84 => '\u{201e}',
                0x85 => '\u{2026}',
                0x86 => '\u{2020}',
                0x87 => '\u{2021}',
                0x88 => '\u{02c6}',
                0x89 => '\u{2030}',
                0x8a => '\u{0160}',
                0x8b => '\u{2039}',
                0x8c => '\u{0152}',
                0x8e => '\u{017d}',
                0x91 => '\u{2018}',
                0x92 => '\u{2019}',
                0x93 => '\u{201c}',
                0x94 => '\u{201d}',
                0x95 => '\u{2022}',
                0x96 => '\u{2013}',
                0x97 => '\u{2014}',
                0x98 => '\u{02dc}',
                0x99 => '\u{2122}',
                0x9a => '\u{0161}',
                0x9b => '\u{203a}',
                0x9c => '\u{0153}',
                0x9e => '\u{017e}',
                0x9f => '\u{0178}',
                other => other as char,
            })
            .collect(),
        _ => String::from_utf8_lossy(bytes).into_owned(),
    }
}

fn sanitize_filename(raw: Option<&str>, index: usize, kind: &str, subtype: &str) -> String {
    let raw = raw.unwrap_or_default().trim();
    let base = raw.rsplit(['/', '\\']).next().unwrap_or_default();
    let mut name: String = base
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            {
                '_'
            } else {
                ch
            }
        })
        .collect();
    name = name.trim().trim_matches('.').to_owned();
    if name.is_empty() {
        let extension = if kind == "application" && subtype == "octet-stream" {
            "bin".to_owned()
        } else {
            subtype
                .chars()
                .filter(|ch| ch.is_ascii_alphanumeric())
                .take(8)
                .collect()
        };
        let extension = if extension.is_empty() {
            "bin".to_owned()
        } else {
            extension
        };
        name = format!("attachment-{index}.{extension}");
    }
    name.truncate(120);
    name
}

pub(crate) fn sanitize_html(input: &str) -> String {
    let mut without_blocks = String::with_capacity(input.len());
    let mut rest = input;
    loop {
        let lower = rest.to_ascii_lowercase();
        let Some(start) = ["<script", "<style", "<!--"]
            .into_iter()
            .filter_map(|marker| lower.find(marker))
            .min()
        else {
            without_blocks.push_str(rest);
            break;
        };
        without_blocks.push_str(&rest[..start]);
        let lower_tail = &lower[start..];
        let end = if lower_tail.starts_with("<!--") {
            lower_tail.find("-->").map(|pos| pos.saturating_add(3))
        } else if lower_tail.starts_with("<script") {
            lower_tail
                .find("</script>")
                .map(|pos| pos.saturating_add("</script>".len()))
        } else {
            lower_tail
                .find("</style>")
                .map(|pos| pos.saturating_add("</style>".len()))
        };
        let Some(end) = end else { break };
        rest = &rest[start.saturating_add(end)..];
    }
    let mut out = String::with_capacity(without_blocks.len());
    let mut in_tag = false;
    let mut tag = String::new();
    for ch in without_blocks.chars() {
        if in_tag {
            if ch == '>' {
                in_tag = false;
                let name = tag
                    .trim_start_matches('/')
                    .split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                if matches!(
                    name.as_str(),
                    "br" | "p"
                        | "div"
                        | "li"
                        | "tr"
                        | "h1"
                        | "h2"
                        | "h3"
                        | "h4"
                        | "h5"
                        | "h6"
                        | "blockquote"
                        | "pre"
                ) {
                    out.push('\n');
                }
                tag.clear();
            } else if matches!(tag.len(), 0..256) {
                tag.push(ch);
            }
            continue;
        }
        if ch == '<' {
            in_tag = true;
            tag.clear();
            continue;
        }
        out.push(ch);
    }
    let decoded = decode_entities(&out);
    let mut cleaned = String::with_capacity(decoded.len());
    let mut newline_run = 0usize;
    let mut pending_space = false;
    for ch in decoded.chars() {
        match ch {
            '\r' => {}
            '\n' => {
                pending_space = false;
                newline_run += 1;
                if newline_run <= 2 {
                    cleaned.push('\n');
                }
            }
            ' ' | '\t' | '\u{00a0}' => {
                pending_space = true;
            }
            _ => {
                if pending_space && !cleaned.ends_with('\n') && !cleaned.is_empty() {
                    cleaned.push(' ');
                }
                pending_space = false;
                newline_run = 0;
                cleaned.push(ch);
            }
        }
    }
    cleaned.trim().to_owned()
}

fn decode_entities(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find('&') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        let Some(end) = rest.find(';').filter(|end| *end <= 12) else {
            out.push('&');
            rest = &rest[1..];
            continue;
        };
        let entity = &rest[1..end];
        let replacement = match entity.to_ascii_lowercase().as_str() {
            "amp" => Some('&'),
            "lt" => Some('<'),
            "gt" => Some('>'),
            "quot" => Some('"'),
            "apos" | "#39" => Some('\''),
            "nbsp" => Some(' '),
            _ => entity
                .strip_prefix('#')
                .and_then(|code| {
                    if let Some(hex) = code.strip_prefix('x').or_else(|| code.strip_prefix('X')) {
                        u32::from_str_radix(hex, 16).ok()
                    } else {
                        code.parse::<u32>().ok()
                    }
                })
                .and_then(char::from_u32),
        };
        if let Some(ch) = replacement {
            out.push(ch);
            rest = &rest[end + 1..];
        } else {
            out.push('&');
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

#[derive(Clone)]
pub(crate) struct ReplyMeta {
    pub from: String,
    pub display_name: Option<String>,
    pub to: String,
    pub subject: String,
    pub message_id: String,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    pub date_unix: i64,
}

pub(crate) struct OutgoingAttachment {
    pub name: String,
    pub content_type: String,
    pub bytes: Vec<u8>,
}

pub(crate) fn reply_subject(original: &str) -> String {
    let cleaned: String = original
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let trimmed = cleaned.trim();
    let base = if trimmed.is_empty() {
        "Mercury message".to_owned()
    } else if trimmed
        .get(..3)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("re:"))
    {
        trimmed.to_owned()
    } else {
        format!("Re: {trimmed}")
    };
    truncate_chars(&base, 200)
}

fn truncate_chars(value: &str, limit: usize) -> String {
    if value.chars().count() <= limit {
        return value.to_owned();
    }
    let mut out: String = value.chars().take(limit.saturating_sub(1)).collect();
    out.push('…');
    out
}

pub(crate) fn encode_header_text(value: &str, limit: usize) -> Result<String, MimeError> {
    if value.chars().any(|ch| ch.is_control() && ch != '\t') {
        return Err(MimeError::Malformed("header control character"));
    }
    let value = truncate_chars(value, limit);
    if value
        .bytes()
        .all(|b| (0x20..=0x7e).contains(&b) || b == b'\t')
    {
        return Ok(value);
    }
    let mut encoded = Vec::new();
    let mut chunk = String::new();
    for ch in value.chars() {
        if chunk.len() + ch.len_utf8() > 45 {
            encoded.push(format!(
                "=?UTF-8?B?{}?=",
                base64::engine::general_purpose::STANDARD.encode(chunk.as_bytes())
            ));
            chunk.clear();
        }
        chunk.push(ch);
    }
    if !chunk.is_empty() {
        encoded.push(format!(
            "=?UTF-8?B?{}?=",
            base64::engine::general_purpose::STANDARD.encode(chunk.as_bytes())
        ));
    }
    Ok(encoded.join("\r\n "))
}

fn fold(value: &str, limit: usize) -> String {
    let mut out = String::with_capacity(value.len());
    let mut line = 0usize;
    for (index, word) in value.split(' ').enumerate() {
        let extra = if index == 0 { 0 } else { 1 };
        if index > 0 && line + extra + word.len() > limit {
            out.push_str("\r\n ");
            out.push_str(word);
            line = 1 + word.len();
        } else {
            if index > 0 {
                out.push(' ');
                line += 1;
            }
            out.push_str(word);
            line += word.len();
        }
    }
    out
}

fn format_address(display_name: Option<&str>, address: &str) -> Result<String, MimeError> {
    let Some(name) = display_name.map(str::trim).filter(|name| !name.is_empty()) else {
        return Ok(format!("<{address}>"));
    };
    if name.chars().any(|ch| ch.is_control()) {
        return Err(MimeError::Malformed("invalid display name"));
    }
    if name.bytes().all(|b| {
        (0x20..=0x7e).contains(&b) && !matches!(b, b'"' | b'\\' | b'<' | b'>' | b',' | b';' | b':')
    }) {
        Ok(format!("{name} <{address}>"))
    } else if name.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
        let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
        Ok(format!("\"{escaped}\" <{address}>"))
    } else {
        let encoded = encode_header_text(name, 120)?;
        Ok(format!("{encoded} <{address}>"))
    }
}

fn wrap_base64(bytes: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
    let mut out = String::with_capacity(encoded.len() + encoded.len() / 76 * 2);
    for chunk in encoded.as_bytes().chunks(76) {
        out.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        out.push_str("\r\n");
    }
    out
}

fn infer_content_type(name: &str) -> &'static str {
    let lower = name.to_ascii_lowercase();
    match lower.rsplit('.').next().unwrap_or_default() {
        "txt" => "text/plain; charset=utf-8",
        "csv" => "text/csv; charset=utf-8",
        "json" => "application/json",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "html" | "htm" => "text/html; charset=utf-8",
        _ => "application/octet-stream",
    }
}

pub(crate) fn build_reply(
    meta: &ReplyMeta,
    text: &str,
    attachments: &[OutgoingAttachment],
) -> Result<Vec<u8>, MimeError> {
    let from = normalize_address(&meta.from).ok_or(MimeError::Malformed("invalid from address"))?;
    let to = normalize_address(&meta.to).ok_or(MimeError::Malformed("invalid to address"))?;
    if meta.message_id.is_empty()
        || meta.message_id.len() > 512
        || meta
            .message_id
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || matches!(ch, '<' | '>'))
    {
        return Err(MimeError::Malformed("invalid message id"));
    }
    if text.len() > MAX_REPLY_TEXT {
        return Err(MimeError::TooLarge("reply text"));
    }
    if attachments.len() > MAX_ATTACHMENTS {
        return Err(MimeError::TooLarge("attachments"));
    }
    let date = chrono::DateTime::from_timestamp(meta.date_unix, 0)
        .ok_or(MimeError::Malformed("invalid date"))?
        .format("%a, %d %b %Y %H:%M:%S +0000")
        .to_string();
    let mut headers = String::new();
    headers.push_str(&format!(
        "From: {}\r\n",
        format_address(meta.display_name.as_deref(), &from)?
    ));
    headers.push_str(&format!("To: <{to}>\r\n"));
    headers.push_str(&format!(
        "Subject: {}\r\n",
        fold(&encode_header_text(&meta.subject, 200)?, 70)
    ));
    headers.push_str(&format!("Date: {date}\r\n"));
    let domain = from
        .split_once('@')
        .map(|(_, domain)| domain)
        .unwrap_or("mercury.local");
    if meta.message_id.contains('@') {
        headers.push_str(&format!("Message-ID: <{}>\r\n", meta.message_id));
    } else {
        headers.push_str(&format!("Message-ID: <{}@{}>\r\n", meta.message_id, domain));
    }
    if let Some(in_reply_to) = &meta.in_reply_to {
        if in_reply_to
            .chars()
            .any(|ch| ch.is_control() || ch.is_whitespace() || matches!(ch, '<' | '>'))
        {
            return Err(MimeError::Malformed("invalid in-reply-to"));
        }
        headers.push_str(&format!("In-Reply-To: <{in_reply_to}>\r\n"));
    }
    let references: Vec<String> = meta
        .references
        .iter()
        .filter(|id| {
            !id.is_empty()
                && !id
                    .chars()
                    .any(|ch| ch.is_control() || ch.is_whitespace() || matches!(ch, '<' | '>'))
        })
        .take(24)
        .map(|id| format!("<{id}>"))
        .collect();
    if !references.is_empty() {
        headers.push_str(&format!(
            "References: {}\r\n",
            fold(&references.join(" "), 70)
        ));
    }
    headers.push_str("MIME-Version: 1.0\r\n");
    let mut bytes = headers.into_bytes();
    if attachments.is_empty() {
        bytes.extend_from_slice(b"Content-Type: text/plain; charset=utf-8\r\n");
        bytes.extend_from_slice(b"Content-Transfer-Encoding: base64\r\n\r\n");
        bytes.extend_from_slice(wrap_base64(text.as_bytes()).as_bytes());
        return Ok(bytes);
    }
    let boundary = format!(
        "=_mercury_{}",
        &sha256_hex(&[meta.message_id.as_bytes()])[..16]
    );
    bytes.extend_from_slice(
        format!("Content-Type: multipart/mixed; boundary=\"{boundary}\"\r\n\r\n").as_bytes(),
    );
    bytes.extend_from_slice(format!("--{boundary}\r\n").as_bytes());
    bytes.extend_from_slice(b"Content-Type: text/plain; charset=utf-8\r\n");
    bytes.extend_from_slice(b"Content-Transfer-Encoding: base64\r\n\r\n");
    bytes.extend_from_slice(wrap_base64(text.as_bytes()).as_bytes());
    for attachment in attachments {
        let name = sanitize_filename(Some(&attachment.name), 1, "application", "octet-stream");
        let content_type = if attachment.content_type.is_empty() {
            infer_content_type(&name).to_owned()
        } else {
            attachment.content_type.clone()
        };
        if content_type.chars().any(|ch| ch.is_control()) {
            return Err(MimeError::Malformed("invalid attachment content type"));
        }
        bytes.extend_from_slice(format!("\r\n--{boundary}\r\n").as_bytes());
        bytes.extend_from_slice(
            format!("Content-Type: {content_type}; name=\"{name}\"\r\n").as_bytes(),
        );
        bytes.extend_from_slice(
            format!("Content-Disposition: attachment; filename=\"{name}\"\r\n").as_bytes(),
        );
        bytes.extend_from_slice(b"Content-Transfer-Encoding: base64\r\n\r\n");
        bytes.extend_from_slice(wrap_base64(&attachment.bytes).as_bytes());
    }
    bytes.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    Ok(bytes)
}

pub(crate) fn parse_outgoing_attachment(name: &str, bytes: Vec<u8>) -> OutgoingAttachment {
    let name = sanitize_filename(Some(name), 1, "application", "octet-stream");
    let content_type = infer_content_type(&name).to_owned();
    OutgoingAttachment {
        name,
        content_type,
        bytes,
    }
}

#[cfg(test)]
mod tests;
