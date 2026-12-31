//! Token counts and nothing else, so inference and the per-conversation ledger can share them
//! without depending on each other.
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Tokens in one request. `input` counts only the prompt tokens read at full price.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

fn count(value: &Value, pointer: &str) -> Option<u64> {
    value.pointer(pointer).and_then(Value::as_u64)
}

impl Usage {
    /// Every prompt token: uncached, read from the cache, and written to it.
    pub fn prompt(&self) -> u64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    /// The share of the prompt read from the cache. None when nothing was read, as the stock client omits
    /// the figure rather than showing an alarming 0%.
    pub fn cache_hit_percent(&self) -> Option<u64> {
        (self.cache_read > 0).then(|| {
            let read = u128::from(self.cache_read);
            let prompt = u128::from(self.input) + read + u128::from(self.cache_write);
            (read * 100 / prompt) as u64
        })
    }

    pub fn add(&mut self, other: &Usage) {
        self.input = self.input.saturating_add(other.input);
        self.output = self.output.saturating_add(other.output);
        self.cache_read = self.cache_read.saturating_add(other.cache_read);
        self.cache_write = self.cache_write.saturating_add(other.cache_write);
    }

    /// Chat Completions: `prompt_tokens` includes the cached tokens.
    pub(crate) fn chat(usage: &Value) -> Option<Self> {
        let prompt = count(usage, "/prompt_tokens")?;
        let cache_read = count(usage, "/prompt_tokens_details/cached_tokens").unwrap_or(0);
        let cache_write = count(usage, "/prompt_tokens_details/cache_write_tokens").unwrap_or(0);
        Some(Self {
            input: prompt
                .saturating_sub(cache_read)
                .saturating_sub(cache_write),
            output: count(usage, "/completion_tokens").unwrap_or(0),
            cache_read,
            cache_write,
        })
    }

    /// Responses: `input_tokens` includes the cached tokens.
    pub(crate) fn responses(usage: &Value) -> Option<Self> {
        let input = count(usage, "/input_tokens")?;
        let cache_read = count(usage, "/input_tokens_details/cached_tokens").unwrap_or(0);
        Some(Self {
            input: input.saturating_sub(cache_read),
            output: count(usage, "/output_tokens").unwrap_or(0),
            cache_read,
            cache_write: 0,
        })
    }

    /// A complete Anthropic message carries its totals once.
    pub(crate) fn anthropic(usage: &Value) -> Option<Self> {
        count(usage, "/input_tokens")?;
        let mut total = Self::default();
        total.update_anthropic(usage);
        Some(total)
    }

    /// Anthropic reports uncached, cache-read and cache-write tokens apart. A later event's
    /// counts are running totals, so each one present replaces the earlier figure.
    pub(crate) fn update_anthropic(&mut self, usage: &Value) {
        let fields: [(&str, &mut u64); 4] = [
            ("/input_tokens", &mut self.input),
            ("/output_tokens", &mut self.output),
            ("/cache_read_input_tokens", &mut self.cache_read),
            ("/cache_creation_input_tokens", &mut self.cache_write),
        ];
        for (pointer, field) in fields {
            if let Some(value) = count(usage, pointer) {
                *field = value;
            }
        }
    }
}

/// Tokens the provider reported for one-shot requests, kept even when the caller rejects the
/// answer or drops the request. `None` means no reply carried usage, which is not a zero bill.
#[derive(Debug, Default)]
pub struct Meter(std::sync::Mutex<Option<Usage>>);

impl Meter {
    pub fn total(&self) -> Option<Usage> {
        *self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn add(&self, usage: Option<Usage>) {
        if let Some(usage) = usage {
            self.0
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get_or_insert_default()
                .add(&usage);
        }
    }
}

#[test]
fn anthropic_missing_usage_does_not_create_a_reported_zero() {
    use serde_json::json;
    assert_eq!(Usage::anthropic(&Value::Null), None);
    assert_eq!(Usage::anthropic(&json!({})), None);
    assert_eq!(Usage::anthropic(&json!({"input_tokens":0, "output_tokens":0})), Some(Usage::default()));
}
