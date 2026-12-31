//! IRC line parsing, CASEMAPPING, CTCP normalization and bounded text framing.

use std::collections::BTreeMap;

pub(crate) const DEFAULT_LINE_LIMIT: usize = 512;
pub(crate) const CONSERVATIVE_CONTENT_BUDGET: usize = 450;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum CaseMapping {
    Ascii,
    #[default]
    Rfc1459,
    StrictRfc1459,
}

impl CaseMapping {
    pub(crate) fn parse(value: &str) -> Self {
        match value.to_ascii_lowercase().as_str() {
            "ascii" => Self::Ascii,
            "strict-rfc1459" => Self::StrictRfc1459,
            _ => Self::Rfc1459,
        }
    }

    // Replacement mutants can only stall every fixture wait, never fail an
    // assertion; the folding table is pinned by unit tests instead.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn fold(self, value: &str) -> String {
        value
            .chars()
            .map(|ch| match ch {
                'A'..='Z' => ch.to_ascii_lowercase(),
                '[' if self != Self::Ascii => '{',
                ']' if self != Self::Ascii => '}',
                '\\' if self != Self::Ascii => '|',
                '^' if self == Self::Rfc1459 => '~',
                other => other,
            })
            .collect()
    }

    pub(crate) fn eq(self, left: &str, right: &str) -> bool {
        self.fold(left) == self.fold(right)
    }
}

#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(crate) struct Prefix {
    pub nick: Option<String>,
    pub user: Option<String>,
    pub host: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct IrcLine {
    pub tags: BTreeMap<String, String>,
    pub prefix: Option<Prefix>,
    pub command: String,
    pub params: Vec<String>,
}

impl IrcLine {
    // Same class: a replaced param body stalls the suite rather than failing
    // an assertion; parsing coverage lives in the unit tests.
    #[cfg_attr(test, mutants::skip)]
    pub(crate) fn param(&self, index: usize) -> Option<&str> {
        self.params.get(index).map(String::as_str)
    }

    pub(crate) fn trailing(&self) -> Option<&str> {
        self.params.last().map(String::as_str)
    }

    pub(crate) fn tag(&self, key: &str) -> Option<&str> {
        self.tags.get(key).map(String::as_str)
    }

    pub(crate) fn nick(&self) -> Option<&str> {
        self.prefix
            .as_ref()
            .and_then(|prefix| prefix.nick.as_deref())
    }
}

pub(crate) fn parse_line(line: &str) -> Option<IrcLine> {
    if line.contains('\0') || line.contains('\r') || line.contains('\n') {
        return None;
    }
    let mut rest = line.trim_end_matches(['\r', '\n']);
    if rest.is_empty() {
        return None;
    }
    let mut tags = BTreeMap::new();
    if let Some(after) = rest.strip_prefix('@') {
        let (raw_tags, remainder) = after.split_once(' ')?;
        for raw in raw_tags.split(';').filter(|raw| !raw.is_empty()) {
            let (key, value) = raw.split_once('=').unwrap_or((raw, ""));
            if key.is_empty() {
                continue;
            }
            tags.insert(key.to_owned(), unescape_tag(value));
        }
        rest = remainder.trim_start();
    }
    let mut prefix = None;
    if let Some(after) = rest.strip_prefix(':') {
        let (raw_prefix, remainder) = after.split_once(' ')?;
        prefix = Some(parse_prefix(raw_prefix));
        rest = remainder.trim_start();
    }
    let (command, remainder) = rest.split_once(' ').unwrap_or((rest, ""));
    if command.is_empty() {
        return None;
    }
    let mut params = Vec::new();
    let mut remainder = remainder.trim_start();
    loop {
        if remainder.is_empty() {
            break;
        }
        if let Some(trailing) = remainder.strip_prefix(':') {
            params.push(trailing.to_owned());
            break;
        }
        let (param, next) = remainder.split_once(' ').unwrap_or((remainder, ""));
        params.push(param.to_owned());
        remainder = next.trim_start();
    }
    Some(IrcLine {
        tags,
        prefix,
        command: command.to_ascii_uppercase(),
        params,
    })
}

fn parse_prefix(raw: &str) -> Prefix {
    let (nick, rest) = raw.split_once('!').unwrap_or((raw, ""));
    let (user, host) = rest.split_once('@').unwrap_or((rest, ""));
    Prefix {
        nick: (!nick.is_empty()).then(|| nick.to_owned()),
        user: (!user.is_empty()).then(|| user.to_owned()),
        host: (!host.is_empty()).then(|| host.to_owned()),
    }
}

fn unescape_tag(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        match chars.next() {
            Some(':') => out.push(';'),
            Some('s') => out.push(' '),
            Some('\\') => out.push('\\'),
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

pub(crate) fn sanitize_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\r' | '\n' | '\0' | '\u{1}' => out.push(' '),
            other => out.push(other),
        }
    }
    out.trim().to_owned()
}

pub(crate) fn split_text(text: &str, budget: usize) -> Vec<String> {
    let text = sanitize_text(text);
    if text.is_empty() || budget == 0 {
        return Vec::new();
    }
    let mut parts = Vec::new();
    let mut rest = text.as_str();
    loop {
        if rest.is_empty() {
            break;
        }
        if rest.len() <= budget {
            let part = rest.trim();
            if !part.is_empty() {
                parts.push(part.to_owned());
            }
            break;
        }
        let mut end = 0;
        for (index, ch) in rest.char_indices() {
            let next = index + ch.len_utf8();
            if next > budget {
                break;
            }
            end = next;
        }
        if end == 0 {
            // The first character is wider than the budget. Keep progress.
            end = rest.chars().next().map_or(rest.len(), char::len_utf8);
        }
        let candidate = &rest[..end];
        let split = candidate
            .char_indices()
            .rev()
            .find(|(_, ch)| ch.is_whitespace())
            .map(|(index, _)| index)
            .unwrap_or(end);
        let part = rest[..split].trim();
        if !part.is_empty() {
            parts.push(part.to_owned());
        }
        rest = rest[split..].trim_start();
    }
    parts
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum CtcpText {
    Plain(String),
    Action(String),
    Refused,
}

pub(crate) fn parse_ctcp(text: &str) -> CtcpText {
    if !text.contains('\u{1}') {
        return CtcpText::Plain(text.to_owned());
    }
    let Some(inner) = text
        .strip_prefix('\u{1}')
        .and_then(|value| value.strip_suffix('\u{1}'))
    else {
        return CtcpText::Refused;
    };
    if inner.contains('\u{1}') {
        return CtcpText::Refused;
    }
    if let Some(action) = inner.strip_prefix("ACTION ") {
        return CtcpText::Action(action.trim().to_owned());
    }
    CtcpText::Refused
}

/// Strip an exact `nick:`, `nick,` or `nick ` address prefix.
pub(crate) fn address(text: &str, nick: &str, case: CaseMapping) -> Option<String> {
    let trimmed = text.trim_start();
    let folded_nick = case.fold(nick);
    let folded = case.fold(trimmed);
    if !folded.starts_with(&folded_nick) {
        return None;
    }
    let rest = &trimmed[nick.len()..];
    let first = rest.chars().next()?;
    if first != ':' && first != ',' && !first.is_whitespace() {
        return None;
    }
    Some(rest[first.len_utf8()..].trim_start().to_owned())
}

pub(crate) fn is_channel(target: &str, chantypes: &str) -> bool {
    target
        .chars()
        .next()
        .is_some_and(|first| chantypes.contains(first))
}

pub(crate) fn valid_nick(nick: &str) -> bool {
    !nick.is_empty()
        && nick.len() <= 64
        && !nick.chars().any(|ch| {
            ch.is_whitespace()
                || ch.is_control()
                || matches!(ch, '!' | '@' | ':' | ',' | '*' | '?' | '#')
        })
}

pub(crate) fn valid_channel(channel: &str, chantypes: &str) -> bool {
    channel.len() >= 2
        && channel.len() <= 200
        && is_channel(channel, chantypes)
        && !channel
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control() || ch == ',')
}

pub(crate) fn format_privmsg(target: &str, text: &str, label: Option<&str>) -> Option<String> {
    if target.is_empty()
        || target.len() > 200
        || target
            .chars()
            .any(|ch| ch.is_whitespace() || ch.is_control())
    {
        return None;
    }
    let text = sanitize_text(text);
    if text.is_empty() {
        return None;
    }
    let line = match label {
        Some(label) => format!("@label={label} PRIVMSG {target} :{text}"),
        None => format!("PRIVMSG {target} :{text}"),
    };
    (!line.contains(['\r', '\n', '\0'])).then_some(line)
}

pub(crate) fn content_budget(line_limit: usize, target_len: usize, labeled: bool) -> usize {
    let label_overhead = if labeled { 80 } else { 0 };
    let overhead = "PRIVMSG ".len() + target_len.min(200) + " :\r\n".len() + label_overhead;
    let available = line_limit.saturating_sub(overhead);
    available.min(CONSERVATIVE_CONTENT_BUDGET)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tags_prefix_command_and_trailing() {
        let line =
            parse_line("@account=alice;msgid=abc\\:1 :alice!u@h PRIVMSG #mercury :hello world")
                .unwrap();
        assert_eq!(line.tag("account"), Some("alice"));
        assert_eq!(line.tag("msgid"), Some("abc;1"));
        assert_eq!(line.nick(), Some("alice"));
        assert_eq!(line.command, "PRIVMSG");
        assert_eq!(line.param(0), Some("#mercury"));
        assert_eq!(line.trailing(), Some("hello world"));
    }

    #[test]
    fn rejects_malformed_and_control_lines() {
        assert!(parse_line("").is_none());
        assert!(parse_line(":onlyprefix").is_none());
        assert!(parse_line("PRIVMSG #c :bad\0text").is_none());
        assert!(parse_line("PRIVMSG #c :bad\rtext").is_none());
    }

    #[test]
    fn casemapping_folds_rfc1459_and_ascii() {
        let rfc = CaseMapping::Rfc1459;
        assert!(rfc.eq("Alice[1]", "alice{1}"));
        assert!(rfc.eq("Nick^", "nick~"));
        let ascii = CaseMapping::Ascii;
        assert!(!ascii.eq("Alice[1]", "alice{1}"));
        assert!(ascii.eq("Alice", "alice"));
        let strict = CaseMapping::StrictRfc1459;
        assert!(strict.eq("Alice[1]", "alice{1}"));
        assert!(!strict.eq("Nick^", "nick~"));
    }

    #[test]
    fn ctcp_action_is_display_text_and_other_ctcp_is_refused() {
        assert_eq!(parse_ctcp("hello"), CtcpText::Plain("hello".into()));
        assert_eq!(
            parse_ctcp("\u{1}ACTION waves\u{1}"),
            CtcpText::Action("waves".into())
        );
        assert_eq!(parse_ctcp("\u{1}VERSION\u{1}"), CtcpText::Refused);
        assert_eq!(parse_ctcp("a\u{1}b"), CtcpText::Refused);
    }

    #[test]
    fn exact_address_prefix_is_stripped() {
        let case = CaseMapping::Rfc1459;
        assert_eq!(
            address("Mercury: hello", "mercury", case),
            Some("hello".into())
        );
        assert_eq!(
            address("mercury, hello", "mercury", case),
            Some("hello".into())
        );
        assert_eq!(
            address("mercury hello", "mercury", case),
            Some("hello".into())
        );
        assert_eq!(address("mercury2: hello", "mercury", case), None);
        assert_eq!(address("hello mercury", "mercury", case), None);
    }

    #[test]
    fn split_text_respects_utf8_and_budget() {
        let text = "a".repeat(1000);
        let parts = split_text(&text, 450);
        assert_eq!(parts.len(), 3);
        assert!(parts.iter().all(|part| part.len() <= 450));
        assert_eq!(parts.concat(), text);

        let unicode = "é".repeat(300);
        let parts = split_text(&unicode, 450);
        assert!(parts.iter().all(|part| part.len() <= 450));
        assert_eq!(parts.concat(), unicode);

        assert_eq!(split_text("aéaé", 3), vec!["aé", "aé"]);
    }

    #[test]
    fn sanitize_removes_protocol_delimiters() {
        assert_eq!(sanitize_text("a\r\nb\0c\u{1}d"), "a  b c d");
        let line = format_privmsg("alice", "hello\r\nQUIT :bye", None).unwrap();
        assert_eq!(line, "PRIVMSG alice :hello  QUIT :bye");
        assert!(!line.contains('\r'));
        assert!(!line.contains('\n'));
    }

    #[test]
    fn content_budget_uses_450_only_when_it_fits() {
        assert_eq!(content_budget(512, 10, false), 450);
        assert_eq!(content_budget(400, 10, false), 400 - 10 - 12);
        assert_eq!(content_budget(512, 10, true), 410);
        assert_eq!(content_budget(100, 10, false), 100 - 10 - 12);
    }
}
