//! Which rows one page of a stored transcript holds, and the backward cursor stock clients
//! follow to the page before it.
//!
//! The stock gateway answers a `latest` read with `has_more` and `next_cursor`, and the client sends
//! the cursor back as `before_cursor` to fetch the rows older than the page it already holds.
//! A cursor identifies the oldest returned row by position and a fingerprint of its ID and
//! content. Appends keep that row stable. Replacing it, switching profiles or views, or
//! opening a branch invalidates the cursor.
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::ops::Range;

use super::{
    Authority, Entry, History, Receipt, message_count, transcript_turn_id, turn_transcript,
};

/// The rows a read asked for: `include_compacted` picks the display view.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum View {
    Active,
    Display,
}

impl View {
    pub(crate) fn from_include_compacted(include_compacted: bool) -> Self {
        if include_compacted {
            Self::Display
        } else {
            Self::Active
        }
    }
}

/// Display names repeat across installations, and a restored copy can carry
/// the same chat and row IDs. Use the library's canonical home and its identity
/// (when named), without embedding a local path in the client-visible cursor.
pub(crate) fn profile_key(library: &mercury_library::Library) -> String {
    let mut key = blake3::Hasher::new_derive_key("Mercury transcript cursor profile");
    key.update(library.root().as_os_str().as_encoded_bytes());
    key.update(&[0]);
    key.update(library.identity().unwrap_or_default().as_bytes());
    format!("home:{}", key.finalize().to_hex())
}

/// The transcript a cursor belongs to.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Scope<'a> {
    pub profile: &'a str,
    pub session: &'a str,
    pub view: View,
}

/// The read a client asked for.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Request<'a> {
    pub latest: bool,
    pub limit: usize,
    pub offset: usize,
    pub before_cursor: Option<&'a str>,
}

/// The rows `start..end` of the transcript, whether older (`latest`) or newer rows remain, and
/// the cursor for the page before this one.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Window {
    pub start: usize,
    pub end: usize,
    pub has_more: bool,
    pub next_cursor: Option<String>,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
struct Cursor {
    v: u8,
    profile: String,
    session: String,
    view: View,
    row: u64,
    message: String,
}

impl Cursor {
    fn at(scope: Scope<'_>, message: &Value) -> Option<Self> {
        // Imported turns have positional IDs that survive a rewrite. Bind the
        // cursor to the payload, excluding mutable turn status and compaction.
        let payload = [
            "message_id",
            "role",
            "content",
            "attachments",
            "tool_calls",
            "tool_call_id",
            "name",
        ]
        .map(|key| &message[key]);
        let fingerprint =
            blake3::hash(&serde_json::to_vec(&payload).expect("a transcript row serializes"));
        Some(Self {
            v: 1,
            profile: scope.profile.to_owned(),
            session: scope.session.to_owned(),
            view: scope.view,
            row: message["row_id"].as_u64()?,
            message: fingerprint.to_hex().to_string(),
        })
    }

    fn encode(&self) -> String {
        URL_SAFE_NO_PAD.encode(serde_json::to_vec(self).expect("a cursor serializes"))
    }

    fn decode(text: &str) -> Option<Self> {
        serde_json::from_slice(&URL_SAFE_NO_PAD.decode(text).ok()?).ok()
    }
}

/// The last receipt for a turn wins, including after a retry.
pub(super) fn receipts_for(
    authority: Option<&Authority>,
    turns: Range<usize>,
) -> HashMap<usize, &Receipt> {
    authority
        .into_iter()
        .flat_map(|a| a.receipts.iter())
        .filter_map(|r| r.turn_index.filter(|n| turns.contains(n)).map(|n| (n, r)))
        .collect()
}

/// The prompt occupies ordinal zero. Both the transcript and its counters use
/// the original message time, then the admission time, then the restored time.
pub(super) fn entries<'a>(
    turn: &'a mercury_engine::Turn,
    receipt: Option<&'a Receipt>,
    restored_at: Option<i64>,
    ordinals: Range<usize>,
) -> impl Iterator<Item = (usize, Option<&'a Entry>, Option<f64>)> + 'a {
    let sent = receipt
        .map(|r| r.admitted_ns)
        .filter(|ns| *ns > 0)
        .or(restored_at);
    ordinals.map(move |ordinal| {
        let entry = ordinal.checked_sub(1).map(|index| &turn.entries[index]);
        let timestamp = turn
            .message_times
            .get(ordinal)
            .copied()
            .flatten()
            .filter(|ns| *ns > 0)
            .or(sent)
            .map(|ns| {
                let seconds = ns / 1_000_000_000;
                let nanos = ns % 1_000_000_000;
                seconds as f64 + nanos as f64 / 1_000_000_000.0
            });
        (ordinal, entry, timestamp)
    })
}

/// Project a zero-based range without cloning prompts or tool results outside the page.
/// A partial turn keeps its original row IDs, message ordinals and timestamps.
pub(super) fn project(
    sid: &str,
    history: &History,
    authority: Option<&Authority>,
    rows: Range<usize>,
) -> Vec<Value> {
    if rows.is_empty() {
        return Vec::new();
    }
    let mut offset = 0;
    let mut first = 0usize;
    for turn in &history.turns {
        let end = offset + 1 + turn.entries.len();
        if end > rows.start {
            break;
        }
        offset = end;
        first += 1;
    }
    // Each turn contributes at least one row. Bound the receipt index by the page size.
    let turns = first..first.saturating_add(rows.len()).min(history.turns.len());
    let mut messages = Vec::with_capacity(rows.len());
    let receipts = receipts_for(authority, turns.clone());
    let gaps = authority
        .map(Authority::transcript_gaps)
        .unwrap_or_default();
    let mut retired: usize = gaps.range(..first).map(|(_, count)| count).sum();
    for turn_index in turns {
        retired += gaps.get(&turn_index).copied().unwrap_or_default();
        let receipt = receipts.get(&turn_index).copied();
        let turn_id = transcript_turn_id(sid, turn_index, receipt);
        let restored_at =
            authority.and_then(|authority| authority.restored_times.get(&turn_index).copied());
        let skip = rows.start.saturating_sub(offset);
        // Skipping a mapped iterator still constructs its skipped JSON rows.
        // Select ordinals before looking up timestamps or projecting values.
        let count = 1 + history.turns[turn_index].entries.len();
        let ordinals = skip..(rows.end - offset).min(count);
        messages.extend(turn_transcript(
            history,
            turn_index,
            &turn_id,
            receipt,
            restored_at,
            offset + retired,
            ordinals,
        ));
        offset += count;
        if offset >= rows.end {
            break;
        }
    }
    messages
}

/// Compaction always hides a prefix of complete turns. Count that prefix without
/// projecting it, so the remaining rows retain their absolute one-based IDs.
pub(crate) fn read(
    history: &History,
    authority: Option<&Authority>,
    scope: Scope<'_>,
    request: Request<'_>,
) -> Result<(Window, Vec<Value>), &'static str> {
    let visible = hidden(history, scope.view)..message_count(history);
    select(
        visible,
        scope,
        request,
        |row| position(history, authority, row),
        |range| project(scope.session, history, authority, range),
    )
}

/// Native latest pages run newest first. Consume decimal cursors issued by older gateways
/// once, then return an anchor for the next read. Oldest pages retain their offset contract.
pub(super) fn stored(
    history: &History,
    authority: &Authority,
    scope: Scope<'_>,
    latest: bool,
    limit: usize,
    cursor: Option<&str>,
) -> Result<(Vec<Value>, Option<String>), &'static str> {
    let (offset, before_cursor) = match cursor {
        None => (0, None),
        Some(text) => match text.parse::<usize>() {
            Ok(offset) if offset <= message_count(history) => (offset, None),
            Err(_) if latest => (0, Some(text)),
            _ => return Err("cursor was not issued by this read"),
        },
    };
    let request = Request { latest, limit, offset, before_cursor };
    let (window, mut rows) = read(history, Some(authority), scope, request)
        .map_err(|_| "cursor was not issued by this read")?;
    let next = if latest {
        rows.reverse();
        window.next_cursor
    } else {
        window.has_more.then(|| window.end.to_string())
    };
    Ok((rows, next))
}

pub(super) fn hidden(history: &History, view: View) -> usize {
    match (view, history.active_summary()) {
        (View::Active, Some(summary)) => history.turns[..summary.through]
            .iter()
            .map(|turn| 1 + turn.entries.len())
            .sum(),
        _ => 0,
    }
}

// A rewind retires a range of IDs at a turn boundary. Only surviving
// rows consume space in the page, including for a cursor before a gap.
fn position(history: &History, authority: Option<&Authority>, row: u64) -> Option<usize> {
    let mut index = usize::try_from(row).ok()?.checked_sub(1)?;
    let mut offset = 0;
    let mut first = 0;
    if let Some(authority) = authority {
        for (turn, retired) in authority.transcript_gaps() {
            let boundary = turn.min(history.turns.len());
            offset += history.turns[first..boundary]
                .iter()
                .map(|t| 1 + t.entries.len())
                .sum::<usize>();
            if index < offset {
                break;
            }
            index = index.checked_sub(retired)?;
            if index < offset {
                return None;
            }
            first = boundary;
        }
    }
    Some(index)
}

pub(super) fn single(
    history: &History,
    authority: Option<&Authority>,
    scope: Scope<'_>,
    row: u64,
) -> Option<Value> {
    let index = position(history, authority, row)?;
    if !(hidden(history, scope.view)..message_count(history)).contains(&index) {
        return None;
    }
    project(scope.session, history, authority, index..index + 1).pop()
}

const STALE: &str = "before_cursor no longer matches this transcript";

/// Window positions are relative to the chosen view. Projection uses absolute
/// positions, including at most one extra row to verify the incoming cursor.
fn select(
    visible: Range<usize>,
    scope: Scope<'_>,
    request: Request<'_>,
    position: impl FnOnce(u64) -> Option<usize>,
    project: impl FnOnce(Range<usize>) -> Vec<Value>,
) -> Result<(Window, Vec<Value>), &'static str> {
    let len = visible.len();
    let (start, end, anchor) = match request.before_cursor {
        Some(text) => {
            if !request.latest {
                return Err("before_cursor pages backward and needs order=latest");
            }
            if request.offset > 0 {
                return Err("before_cursor is incompatible with offset");
            }
            let cursor = decode_anchor(scope, text)?;
            let index = position(cursor.row)
                .filter(|index| visible.contains(index))
                .ok_or(STALE)?;
            let end = index - visible.start;
            (end.saturating_sub(request.limit), end, Some(cursor))
        }
        None if request.latest => {
            let end = len.saturating_sub(request.offset);
            (end.saturating_sub(request.limit), end, None)
        }
        None => {
            let start = request.offset.min(len);
            (start, start.saturating_add(request.limit).min(len), None)
        }
    };
    let until = visible.start + end + usize::from(anchor.is_some());
    let mut messages = project(visible.start + start..until);
    if let Some(cursor) = anchor
        && Cursor::at(scope, &messages.pop().ok_or(STALE)?) != Some(cursor)
    {
        return Err(STALE);
    }
    let has_more = if request.latest { start > 0 } else { end < len };
    let next_cursor = (request.latest && has_more && start < end)
        .then(|| Cursor::at(scope, &messages[0]))
        .flatten()
        .map(|cursor| cursor.encode());
    let window = Window {
        start,
        end,
        has_more,
        next_cursor,
    };
    Ok((window, messages))
}

fn decode_anchor(scope: Scope<'_>, text: &str) -> Result<Cursor, &'static str> {
    let cursor = Cursor::decode(text).filter(|cursor| cursor.v == 1);
    let Some(cursor) = cursor else {
        return Err("before_cursor is not a transcript cursor");
    };
    if cursor.profile != scope.profile || cursor.session != scope.session {
        return Err("before_cursor belongs to a different chat");
    }
    if cursor.view != scope.view {
        return Err("before_cursor was made for a different transcript view");
    }
    Ok(cursor)
}

#[cfg(test)]
std::thread_local! {
    pub(super) static PROJECTED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
mod tests;
