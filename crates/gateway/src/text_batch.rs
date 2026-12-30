//! Batch adjacent streamed text before one delta per chunk reaches a peer lane.
//!
//! A provider that answers with a whole reply as immediate chunks produces one
//! event per chunk; the per-session lane keeps 256 frames, so a burst overflows
//! it and turns a healthy socket into a replay gap plus a recovery snapshot.
//! Text chunks that are already queued behind the first one belong to the same
//! assistant segment, so they are published as one delta instead. The first
//! chunk is never held back waiting for a batch, and a non-text event ends the
//! batch, so ordering through tools, approvals and completion is unchanged.

use std::collections::VecDeque;

/// Upper bound for one merged delta. A larger burst is split into more frames,
/// so no single frame carries an unbounded reply.
pub(super) const MAX_TEXT_BATCH_BYTES: usize = 4 * 1024;

/// An event whose text chunk can join a batch. The engine event type implements
/// it at the call site, so this queue stays generic and names no event type.
pub(super) trait TextChunk {
    fn text(&mut self) -> Option<&mut String>;
}

/// The engine's event receiver, delivering one text delta per queued batch.
pub(super) struct EventQueue<T> {
    source: async_channel::Receiver<T>,
    deferred: VecDeque<T>,
    /// Set while the last published event was text, so the next text joins it.
    in_text_run: bool,
}

impl<T: TextChunk> EventQueue<T> {
    pub(super) fn new(source: async_channel::Receiver<T>) -> Self {
        Self {
            source,
            deferred: VecDeque::new(),
            in_text_run: false,
        }
    }

    /// Reject new sends, as a cancelled turn's children may still forward
    /// events until the final drain.
    pub(super) fn close(&self) {
        self.source.close();
    }

    /// The next event, with adjacent text that is already queued merged into
    /// one delta.
    pub(super) async fn recv(&mut self) -> Result<T, async_channel::RecvError> {
        let first = match self.deferred.pop_front() {
            Some(event) => event,
            None => self.source.recv().await?,
        };
        Ok(self.batch(first))
    }

    /// The same batching for the drain that follows a finished turn.
    pub(super) fn try_recv(&mut self) -> Option<T> {
        let first = match self.deferred.pop_front() {
            Some(event) => event,
            None => self.source.try_recv().ok()?,
        };
        Some(self.batch(first))
    }

    /// Merge text chunks queued behind `event`. The chunk that opens a text
    /// run is published alone, so a client sees the first words without
    /// waiting for what follows. An event that ends a batch stays aside, so
    /// the next call returns it in order.
    fn batch(&mut self, mut event: T) -> T {
        let Some(text) = event.text() else {
            self.in_text_run = false;
            return event;
        };
        if !self.in_text_run {
            self.in_text_run = true;
            return event;
        }
        while let Ok(mut next) = self.source.try_recv() {
            match next.text() {
                Some(more) if text.len() + more.len() <= MAX_TEXT_BATCH_BYTES => {
                    text.push_str(more)
                }
                _ => {
                    self.deferred.push_back(next);
                    self.in_text_run = false;
                    break;
                }
            }
        }
        event
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug)]
    enum TestEvent {
        Text(String),
        Warning(String),
    }

    impl TextChunk for TestEvent {
        fn text(&mut self) -> Option<&mut String> {
            match self {
                TestEvent::Text(text) => Some(text),
                _ => None,
            }
        }
    }

    fn text(value: &str) -> TestEvent {
        TestEvent::Text(value.to_owned())
    }

    fn queued(events: Vec<TestEvent>) -> (async_channel::Sender<TestEvent>, EventQueue<TestEvent>) {
        let (sender, receiver) = async_channel::unbounded();
        for event in events {
            sender.try_send(event).unwrap();
        }
        (sender, EventQueue::new(receiver))
    }

    /// The queue holds `events` and accepts nothing more, so a read past the
    /// last one answers `Closed` instead of waiting for a future chunk.
    fn drained(events: Vec<TestEvent>) -> EventQueue<TestEvent> {
        let (sender, queue) = queued(events);
        queue.close();
        drop(sender);
        queue
    }

    fn of_len(bytes: usize, fill: &str) -> String {
        fill.repeat(bytes)
    }

    fn batch_text(event: TestEvent) -> String {
        match event {
            TestEvent::Text(text) => text,
            other => panic!("expected a text event, got {other:?}"),
        }
    }

    fn next_text(queue: &mut EventQueue<TestEvent>) -> String {
        batch_text(queue.try_recv().expect("queued text"))
    }

    #[test]
    fn a_non_text_event_is_returned_unchanged() {
        let mut queue = drained(vec![TestEvent::Warning("heads up".into())]);
        assert!(matches!(queue.try_recv(), Some(TestEvent::Warning(message)) if message == "heads up"));
        assert!(queue.try_recv().is_none());
    }

    #[tokio::test]
    async fn the_chunk_that_opens_a_text_run_is_its_own_delta() {
        let mut queue = drained(vec![text("one "), text("two "), text("three")]);
        assert_eq!(batch_text(queue.recv().await.unwrap()), "one ");
        assert_eq!(batch_text(queue.recv().await.unwrap()), "two three");
        assert!(queue.recv().await.is_err());
    }

    #[tokio::test]
    async fn a_non_text_event_ends_the_batch_and_keeps_its_place() {
        let mut queue = drained(vec![text("answer"), TestEvent::Warning("note".into()), text("tail")]);
        assert_eq!(batch_text(queue.recv().await.unwrap()), "answer");
        assert!(matches!(queue.recv().await.unwrap(), TestEvent::Warning(message) if message == "note"));
        assert_eq!(batch_text(queue.recv().await.unwrap()), "tail");
        assert!(queue.recv().await.is_err());
    }

    #[test]
    fn a_text_run_after_a_non_text_event_starts_over() {
        let mut queue = drained(vec![
            text("one "),
            TestEvent::Warning("note".into()),
            text("two "),
            text("three"),
        ]);
        assert_eq!(next_text(&mut queue), "one ");
        assert!(matches!(queue.try_recv(), Some(TestEvent::Warning(_))));
        assert_eq!(next_text(&mut queue), "two ");
        assert_eq!(next_text(&mut queue), "three");
        assert!(queue.try_recv().is_none());
    }

    #[test]
    fn an_exact_bound_batch_is_merged_but_one_more_byte_is_not() {
        let head = of_len(MAX_TEXT_BATCH_BYTES - 1, "x");
        let mut queue = drained(vec![text("seed"), text(&head), text("y"), text("z")]);
        assert_eq!(next_text(&mut queue), "seed");
        assert_eq!(next_text(&mut queue).len(), MAX_TEXT_BATCH_BYTES);
        assert_eq!(next_text(&mut queue), "z");

        let head = of_len(MAX_TEXT_BATCH_BYTES, "x");
        let mut queue = drained(vec![text("seed"), text(&head), text("y"), text("z")]);
        assert_eq!(next_text(&mut queue), "seed");
        assert_eq!(next_text(&mut queue), head, "one byte over the bound splits");
        assert_eq!(next_text(&mut queue), "y");
        assert_eq!(next_text(&mut queue), "z");
    }

    #[tokio::test]
    async fn a_chunk_that_would_exceed_the_bound_starts_the_next_delta() {
        // Both halves are below the bound, only their sum exceeds it.
        let mut queue = drained(vec![
            text("seed"),
            text(&of_len(3000, "a")),
            text(&of_len(2000, "b")),
            text("tail"),
        ]);
        assert_eq!(batch_text(queue.recv().await.unwrap()), "seed");
        assert_eq!(batch_text(queue.recv().await.unwrap()).len(), 3000);
        assert_eq!(batch_text(queue.recv().await.unwrap()).len(), 2000, "the deferred chunk opens the next delta");
        assert_eq!(batch_text(queue.recv().await.unwrap()), "tail");
    }

    #[tokio::test]
    async fn a_drain_returns_a_deferred_event_before_later_queued_text() {
        let mut queue = drained(vec![
            text("seed"),
            text(&of_len(3000, "a")),
            text(&of_len(2000, "b")),
            text("tail"),
        ]);
        assert_eq!(next_text(&mut queue), "seed");
        assert_eq!(next_text(&mut queue).len(), 3000);
        assert_eq!(next_text(&mut queue).len(), 2000);
        assert_eq!(next_text(&mut queue), "tail");
        assert!(queue.try_recv().is_none());
    }

    #[tokio::test]
    async fn a_closed_queue_refuses_new_text_and_drains_what_was_queued() {
        let (sender, mut queue) = queued(vec![text("before close")]);
        queue.close();
        assert!(sender.try_send(text("after close")).is_err());
        assert_eq!(batch_text(queue.recv().await.unwrap()), "before close");
        assert!(queue.recv().await.is_err());
    }

    #[tokio::test]
    async fn a_single_text_event_still_costs_one_delta() {
        let mut queue = drained(vec![text("solo")]);
        assert_eq!(batch_text(queue.recv().await.unwrap()), "solo");
        assert!(queue.recv().await.is_err());
    }
}
