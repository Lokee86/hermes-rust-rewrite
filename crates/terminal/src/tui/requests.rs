use super::editor::{Editor, clean};
use crate::bridge::{PendingRequest, RequestKind, Response};

#[derive(Default)]
pub(super) struct Requests {
    pub items: Vec<PendingRequest>,
    pub open: bool,
    pub index: usize,
    pub approve: bool,
    pub scroll: usize,
    pub answer: Editor,
    pub waiting: bool,
    pub error: Option<String>,
}

impl Requests {
    pub fn current(&self) -> Option<&PendingRequest> {
        self.items.get(self.index)
    }

    pub fn update(&mut self, mut items: Vec<PendingRequest>) {
        let current = self
            .current()
            .map(|request| (request.id.clone(), request.generation));
        let fresh = items.iter().position(|request| {
            !self
                .items
                .iter()
                .any(|old| old.id == request.id && old.generation == request.generation)
        });
        for request in &mut items {
            request.title = clean(&request.title);
            request.details = clean(&request.details);
        }
        self.items = items;
        self.waiting = false;
        if let Some(index) = fresh {
            self.index = index;
            self.open = true;
            self.reset();
        } else if let Some(index) = self
            .items
            .iter()
            .position(|request| Some((request.id.clone(), request.generation)) == current)
        {
            self.index = index;
        } else {
            self.index = 0;
            self.open = self.open && !self.items.is_empty();
            self.reset();
        }
    }

    pub fn reset(&mut self) {
        self.approve = false;
        self.scroll = 0;
        self.answer.clear();
        self.waiting = false;
        self.error = None;
    }

    pub fn next(&mut self) {
        if self.items.len() > 1 {
            self.index = (self.index + 1) % self.items.len();
            self.reset();
        }
    }

    pub fn response(&self) -> Option<Response> {
        if self.waiting {
            return None;
        }
        match &self.current()?.kind {
            RequestKind::Approval {
                allow_once,
                allow_deny,
            } => match (self.approve, *allow_once, *allow_deny) {
                (true, true, _) => Some(Response::ApproveOnce),
                (false, _, true) => Some(Response::Deny),
                _ => None,
            },
            RequestKind::Clarification if !self.answer.text.trim().is_empty() => {
                Some(Response::Answer(self.answer.text.trim().to_owned()))
            }
            _ => None,
        }
    }
}
