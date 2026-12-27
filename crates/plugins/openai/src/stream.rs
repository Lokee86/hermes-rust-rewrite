//! The owner keeps executing if a client drops the response. Reconnecting
//! with the same idempotency key starts a fresh observer of the same ticket.
use super::{Protocol, Reply, Ticket, wire, with_session};
use axum::http::HeaderValue;
use axum::response::{
    IntoResponse, Sse,
    sse::{Event, KeepAlive},
};
use serde_json::{Value, json};
use std::{collections::VecDeque, convert::Infallible};

pub(super) async fn serve(protocol: Protocol, mut ticket: Ticket, usage: bool) -> Reply {
    let first = ticket.next_snapshot().await?;
    let mut stream = Observer::new(protocol, ticket.id());
    stream.usage = usage;
    stream.update(wire::metadata(&ticket), first);
    let session = ticket.session_id().to_owned();
    let admission = HeaderValue::from_str(ticket.admission_id())
        .map_err(|_| super::ApiError::invalid("Invalid admission ID", None))?;
    let events =
        futures_util::stream::unfold((ticket, stream), |(mut ticket, mut stream)| async move {
            let event = stream.next(&mut ticket).await?;
            Some((Ok::<_, Infallible>(event), (ticket, stream)))
        });
    let mut response = Sse::new(events)
        .keep_alive(KeepAlive::default())
        .into_response();
    response
        .headers_mut()
        .insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
        .headers_mut()
        .insert("x-mercury-admission-id", admission);
    with_session(&session, response)
}

struct Observer {
    run: String,
    protocol: Protocol,
    usage: bool,
    queue: VecDeque<Event>,
    sequence: u64,
    sent: String,
    chat_narrations: usize,
    completed: Vec<Value>,
    started: bool,
    done: bool,
    gap: bool,
}

impl Observer {
    fn new(protocol: Protocol, run: String) -> Self {
        Self {
            run,
            protocol,
            usage: false,
            queue: VecDeque::new(),
            sequence: 0,
            sent: String::new(),
            chat_narrations: 0,
            completed: Vec::new(),
            started: false,
            done: false,
            gap: false,
        }
    }

    async fn next(&mut self, ticket: &mut Ticket) -> Option<Event> {
        loop {
            if let Some(event) = self.queue.pop_front() {
                return Some(event);
            }
            if self.done {
                return None;
            }
            match ticket.next_snapshot().await {
                Ok(snapshot) => self.update(wire::metadata(ticket), snapshot),
                Err(_) => {
                    self.done = true;
                    self.error("Run access ended");
                }
            }
        }
    }

    fn data(&mut self, mut value: Value) {
        if self.usage && value["object"] == "chat.completion.chunk" && value.get("usage").is_none() {
            value["usage"] = Value::Null;
        }
        self.queue
            .push_back(Event::default().data(value.to_string()));
    }

    fn event(&mut self, kind: &str, mut value: Value) {
        value["type"] = json!(kind);
        value["sequence_number"] = json!(self.sequence);
        self.sequence += 1;
        self.queue
            .push_back(Event::default().event(kind).data(value.to_string()));
    }

    fn error(&mut self, message: &str) {
        match self.protocol {
            Protocol::Chat => self.data(
                json!({"error":{"message":message,"type":"server_error","code":"server_error"}}),
            ),
            Protocol::Responses => self.event(
                "error",
                json!({"code":"server_error","param":null,"message":message}),
            ),
        }
    }

    fn open(&mut self, receipt: &Value, state: &Value) {
        match self.protocol {
            Protocol::Chat => self.data(wire::chat(
                receipt,
                state,
                json!({"role":"assistant","content":""}),
                true,
                false,
            )),
            Protocol::Responses => {
                let response = wire::response(receipt, state, true);
                self.event("response.created", json!({"response":response}));
                self.event("response.in_progress", json!({"response":response}));
            }
        }
        self.started = true;
    }

    fn begin_message(&mut self) {
        let index = self.completed.len();
        self.event(
            "response.output_item.added",
            json!({"output_index":index,"item":wire::message(&self.run,index,None)}),
        );
        self.event(
            "response.content_part.added",
            json!({"output_index":index,"content_index":0,
            "item_id":wire::message_id(&self.run,index),"part":wire::part("")}),
        );
    }

    fn text(&mut self, receipt: &Value, state: &Value, delta: &str) {
        if delta.is_empty() {
            return;
        }
        match self.protocol {
            Protocol::Chat => self.data(wire::chat(
                receipt,
                state,
                json!({"content":delta}),
                true,
                false,
            )),
            Protocol::Responses => {
                if self.sent.is_empty() {
                    self.begin_message();
                }
                let index = self.completed.len();
                self.event(
                    "response.output_text.delta",
                    json!({"output_index":index,
                    "content_index":0,"item_id":wire::message_id(&self.run,index),
                    "delta":delta,"logprobs":[]}),
                );
            }
        }
        self.sent.push_str(delta);
    }

    fn close_message(&mut self, message: &Value) {
        let index = self.completed.len();
        let part = &message["content"][0];
        self.event(
            "response.output_text.done",
            json!({"output_index":index,"content_index":0,
            "item_id":message["id"],"text":part["text"],"logprobs":[]}),
        );
        self.event(
            "response.content_part.done",
            json!({"output_index":index,"content_index":0,
            "item_id":message["id"],"part":part}),
        );
        self.event(
            "response.output_item.done",
            json!({"output_index":index,"item":message}),
        );
    }

    fn close_narration(&mut self) {
        if !self.sent.is_empty() {
            let item = wire::message(&self.run, self.completed.len(), Some(&self.sent));
            self.close_message(&item);
            self.completed.push(item);
            self.sent.clear();
        }
    }

    fn batch(&mut self, receipt: &Value, state: &Value, delta: &str, ends: &[usize]) {
        if self.protocol == Protocol::Chat {
            let previous = self.sent.len();
            self.text(receipt, state, delta);
            // The receipt omits empty narration, including adjacent boundaries.
            let mut start = 0;
            for &end in ends {
                let boundary = previous + end;
                if boundary > start {
                    self.chat_narrations += 1;
                }
                start = boundary;
            }
            self.sent.drain(..start);
            return;
        }
        let mut start = 0;
        for &end in ends {
            self.text(receipt, state, &delta[start..end]);
            self.close_narration();
            start = end;
        }
        self.text(receipt, state, &delta[start..]);
    }

    // Both a fresh replay and a live observer finish from the exact same
    // ordered output as GET. A late observer may have missed whole messages.
    fn finish_items(&mut self, receipt: &Value, state: &Value, response: &Value) -> bool {
        let items = response["output"]
            .as_array()
            .expect("Responses output array");
        if !items.starts_with(&self.completed) {
            return false;
        }
        for (index, item) in items.iter().enumerate().skip(self.completed.len()) {
            if item["type"] == "message" {
                let text = item["content"][0]["text"].as_str().unwrap_or_default();
                let Some(suffix) = text.strip_prefix(&self.sent) else {
                    return false;
                };
                self.text(receipt, state, suffix);
                if self.sent.is_empty() {
                    self.begin_message();
                }
                self.close_message(item);
                self.completed.push(item.clone());
                self.sent.clear();
            } else {
                let payload = json!({"output_index":index,"item":item});
                self.event("response.output_item.added", payload.clone());
                self.event("response.output_item.done", payload);
            }
        }
        true
    }

    fn finish_response(&mut self, receipt: &Value, state: &Value) {
        let response = wire::response(receipt, state, false);
        if response["status"] == "completed" {
            if !self.finish_items(receipt, state, &response) {
                self.error(
                    "The final reply changed during streaming. Retrieve the native run receipt",
                );
                return;
            }
            self.event("response.completed", json!({"response":response}));
        } else if response["status"] == "cancelled" {
            self.event("response.incomplete", json!({"response":response}));
        } else {
            self.event("response.failed", json!({"response":response}));
        }
    }

    fn finish(&mut self, receipt: &Value, state: &Value) {
        self.done = true;
        if self.protocol == Protocol::Chat && state["status"] == "completed" {
            let text = state["text"].as_str().unwrap_or_default();
            // A replay gap or a final poll can hide the tail of a tool update.
            // Finish an open update before sending the answer in full.
            let boundary = state["segment_ends"].as_array().is_some_and(|ends| !ends.is_empty());
            let interrupted = state["narration"][self.chat_narrations]
                .as_str()
                .filter(|_| !self.sent.is_empty() && (self.gap || boundary));
            // SSE is append-only. If the owner rewrote this segment, replaying
            // the whole answer would silently corrupt the client's transcript.
            let Some(delta) = interrupted.unwrap_or(text).strip_prefix(&self.sent) else {
                self.error(
                    "The final reply changed during streaming. Retrieve the native run receipt",
                );
                return;
            };
            self.text(receipt, state, delta);
            if interrupted.is_some() {
                self.text(receipt, state, text);
            }
        }
        match self.protocol {
            Protocol::Responses => self.finish_response(receipt, state),
            Protocol::Chat if state["status"] == "completed" => {
                self.data(wire::chat(receipt, state, json!({}), true, true));
                if self.usage {
                    let mut usage = wire::chat(receipt, state, json!({}), true, true);
                    usage["choices"] = json!([]);
                    usage["usage"] = state["usage"].clone();
                    self.data(usage);
                }
                self.queue.push_back(Event::default().data("[DONE]"));
            }
            Protocol::Chat => self.error("The run did not complete. Check the native receipt"),
        }
    }

    fn update(&mut self, receipt: Value, state: Value) {
        if !self.started {
            self.open(&receipt, &state);
        }
        self.gap |= state["gap"] == true;
        let terminal = state["settled"] == true;
        if !self.gap && (!terminal || self.protocol == Protocol::Chat) {
            // The final poll omits live text. Keep the prefix for its saved
            // update, or honor the boundary normally if there is no such item.
            let delta = if terminal {
                ""
            } else {
                state["delta"].as_str().unwrap_or_default()
            };
            let Some(ends) = boundaries(&state, delta) else {
                self.done = true;
                self.error("Invalid assistant segment boundary");
                return;
            };
            if !terminal || !state["narration"][self.chat_narrations].is_string() {
                self.batch(&receipt, &state, delta, &ends);
            }
        }
        if terminal {
            self.finish(&receipt, &state);
        }
    }
}

// Validate byte offsets before emitting any text, including UTF-8.
fn boundaries(state: &Value, delta: &str) -> Option<Vec<usize>> {
    let offsets = state["segment_ends"].as_array()?;
    let mut result = Vec::with_capacity(offsets.len());
    let mut last = 0;
    for offset in offsets {
        let end = usize::try_from(offset.as_u64()?).ok()?;
        if end < last || !delta.is_char_boundary(end) {
            return None;
        }
        result.push(end);
        last = end;
    }
    Some(result)
}

#[cfg(test)]
mod tests;
