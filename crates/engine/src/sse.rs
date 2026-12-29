//! The provider and MCP clients consume only the type and data of each server-sent event.
use anyhow::{Result, anyhow};
use futures_util::{Stream, StreamExt};

pub(crate) struct Event {
    pub event: String,
    pub data: String,
}

pub(crate) struct Events<S> {
    chunks: S,
    pending: std::vec::IntoIter<u8>,
    first_line: bool,
    after_cr: bool,
}

impl<S> Events<S> {
    pub fn new(chunks: S) -> Self {
        Self {
            chunks,
            pending: Vec::new().into_iter(),
            first_line: true,
            after_cr: false,
        }
    }

    pub async fn next<B: AsRef<[u8]>>(&mut self) -> Result<Option<Event>>
    where
        S: Stream<Item = Result<B>> + Unpin,
    {
        let mut name = String::new();
        let mut data = String::new();
        let mut line = Vec::new();
        loop {
            for byte in self.pending.by_ref() {
                if std::mem::take(&mut self.after_cr) && byte == b'\n' {
                    continue;
                }
                if !matches!(byte, b'\r' | b'\n') {
                    line.push(byte);
                    continue;
                }
                self.after_cr = byte == b'\r';
                let text = decode(&line)?;
                let text = if std::mem::take(&mut self.first_line) {
                    text.strip_prefix('\u{feff}').unwrap_or(text)
                } else {
                    text
                };
                if text.is_empty() {
                    if data.pop().is_some() {
                        return Ok(Some(Event { event: name, data }));
                    }
                    name.clear();
                } else {
                    let (field, value) = text.split_once(':').unwrap_or((text, ""));
                    let value = value.strip_prefix(' ').unwrap_or(value);
                    match field {
                        "event" => name = value.to_owned(),
                        "data" => {
                            data.push_str(value);
                            data.push('\n');
                        }
                        _ => {}
                    }
                }
                line.clear();
            }
            let Some(chunk) = self.chunks.next().await else {
                // Never dispatch a partial event when the connection closes.
                decode(&line)?;
                return Ok(None);
            };
            self.pending = chunk?.as_ref().to_vec().into_iter();
        }
    }
}

fn decode(line: &[u8]) -> Result<&str> {
    std::str::from_utf8(line)
        .map_err(|_| anyhow!("Stream interrupted or contained invalid event framing"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::stream;

    #[tokio::test]
    async fn framing_is_independent_of_byte_boundaries() {
        let input = "\u{feff}event: error\r\ndata:  one:two\r\ndata: 中文\r\n\r\n: comment\revent: ignore\r\rdata\n\ndata: \u{feff}end\n\n";
        for size in 1..=input.len() {
            let mut events = Events::new(stream::iter(input.as_bytes().chunks(size).map(Ok)));
            let first = events.next().await.unwrap().unwrap();
            assert_eq!(first.event, "error");
            assert_eq!(first.data, " one:two\n中文");
            let empty = events.next().await.unwrap().unwrap();
            assert!(empty.event.is_empty() && empty.data.is_empty());
            assert_eq!(events.next().await.unwrap().unwrap().data, "\u{feff}end");
            assert!(events.next().await.unwrap().is_none());
        }
    }

    #[tokio::test]
    async fn each_empty_event_consumes_a_frame_before_the_next_reply() {
        let chunks = ["event: error\ndata:\r\n\r", "\ndata\n\ndata: reply\n\n"];
        let mut events = Events::new(stream::iter(chunks.map(Ok)));
        for (kind, data) in [("error", ""), ("", ""), ("", "reply")] {
            let event = events.next().await.unwrap().unwrap();
            assert_eq!((event.event.as_str(), event.data.as_str()), (kind, data));
        }
        assert!(events.next().await.unwrap().is_none());
    }

    #[tokio::test]
    async fn incomplete_events_are_not_committed_and_errors_survive() {
        for input in [
            "data: partial",
            "data: partial\n",
            "event: error\n\n",
            "\u{feff}",
        ] {
            let mut events = Events::new(stream::iter([Ok(input.as_bytes())]));
            assert!(events.next().await.unwrap().is_none());
        }
        for data in [&b"data: private\xff\n\n"[..], &b"private\xfe"[..]] {
            let mut events = Events::new(stream::iter([Ok(data)]));
            let error = events.next().await.err().unwrap().to_string();
            assert!(error.contains("invalid event framing"));
            assert!(!error.contains("private"));
        }
        let mut events = Events::new(stream::iter([
            Ok("data: ok\n\n"),
            Err(anyhow!("test transport")),
        ]));
        assert_eq!(events.next().await.unwrap().unwrap().data, "ok");
        assert_eq!(
            events.next().await.err().unwrap().to_string(),
            "test transport"
        );
    }
}
