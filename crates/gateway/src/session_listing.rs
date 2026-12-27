//! Page a stored chat list in library order. The caller projects only rows
//! visible to the current peer. A cursor never grants access to a row.
use anyhow::Result;
use mercury_library::SessionSummary;
use serde_json::Value;

pub(super) struct StoredPage {
    view: blake3::Hasher,
    after: Option<blake3::Hash>,
}

impl StoredPage {
    pub(super) fn new(
        scope: impl serde::Serialize,
        cursor: Option<&str>,
    ) -> Result<Self, &'static str> {
        let after = cursor
            .map(|text| blake3::Hash::from_hex(text).map_err(|_| "Invalid session list cursor"))
            .transpose()?;
        let mut view = blake3::Hasher::new_derive_key("Mercury stored session list v1");
        serde_json::to_writer(&mut view, &scope).map_err(|_| "Invalid session list parameters")?;
        Ok(Self { view, after })
    }

    fn anchor(&self, position: usize, chat: &SessionSummary) -> blake3::Hash {
        let mut key = self.view.clone();
        // Pins follow the explicit pin order. Newer chats can shift the
        // absolute position of an ordinary row without changing its identity.
        let pin = chat.pinned.then_some(position);
        serde_json::to_writer(&mut key, &(&chat.id, pin, chat.recency(), &chat.created_at))
            .expect("session listing fields serialize");
        key.finalize()
    }
}

pub(super) struct Page {
    pub rows: Vec<Value>,
    pub next_cursor: Option<String>,
}

/// None means the anchor is no longer in this view. Read at most one
/// additional visible row to distinguish a full last page from a continuation.
pub(super) fn select(
    chats: Vec<SessionSummary>,
    limit: usize,
    page: Option<StoredPage>,
    mut project: impl FnMut(&SessionSummary) -> Result<Option<Value>>,
) -> Result<Option<Page>> {
    let mut rows = Vec::new();
    let mut next_cursor = None;
    let mut after = page.as_ref().and_then(|page| page.after);
    if limit == 0 {
        return Ok(after.is_none().then_some(Page { rows, next_cursor }));
    }
    let mut visible_pins = 0;
    for summary in chats {
        let position = visible_pins;
        let matches = match (&page, after) {
            (Some(page), Some(cursor)) => page.anchor(position, &summary) == cursor,
            _ => true,
        };
        // Only visible pins contribute to the pin order. Ordinary rows
        // before the anchor can be skipped without reading transcripts.
        if !matches && !summary.pinned {
            continue;
        }
        let Some(row) = project(&summary)? else {
            continue;
        };
        visible_pins += usize::from(summary.pinned);
        if !matches || after.take().is_some() {
            continue;
        }
        if rows.len() == limit {
            return Ok(Some(Page { rows, next_cursor }));
        }
        rows.push(row);
        if rows.len() == limit {
            let Some(page) = &page else { break };
            next_cursor = Some(page.anchor(position, &summary).to_hex().to_string());
        }
    }
    Ok(after.is_none().then_some(Page {
        rows,
        next_cursor: None,
    }))
}
