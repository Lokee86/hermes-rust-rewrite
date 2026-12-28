use super::completion::{Completion, PromptHistory};
use super::display::Display;
use super::editor::{Editor, clean};
use super::requests::Requests;
use crate::bridge::Event;

pub(super) struct Message {
    pub user: bool,
    pub text: String,
    pub failed: bool,
    pub created: u64,
    pub notice: bool,
}

pub(super) struct App {
    pub sections: crate::banner::Sections,
    pub intro: crate::banner::Info,
    pub display: Display,
    pub profile: String,
    pub session: Option<String>,
    pub messages: Vec<Message>,
    pub editor: Editor,
    pub completion: Completion,
    pub prompt_history: PromptHistory,
    pub requests: Requests,
    pub busy: bool,
    pub connected: bool,
    pub status: String,
    pub help: bool,
    pub help_scroll: usize,
    pub update: bool,
    pub tick: usize,
    pub scroll: usize,
    pub max_scroll: usize,
    pub viewport_height: usize,
    pub follow: bool,
    pub command_output: Option<usize>,
    response: Option<usize>,
}

impl App {
    pub fn new(profile: &str, session: Option<&str>) -> Self {
        Self {
            sections: Default::default(),
            intro: Default::default(),
            display: Display::default(),
            profile: clean(profile),
            session: session.map(clean),
            messages: Vec::new(),
            editor: Editor::default(),
            completion: Completion::default(),
            prompt_history: PromptHistory::default(),
            requests: Requests::default(),
            busy: false,
            connected: true,
            status: "Connecting…".into(),
            help: false,
            help_scroll: 0,
            update: false,
            tick: 0,
            scroll: 0,
            max_scroll: 0,
            viewport_height: 1,
            follow: true,
            command_output: None,
            response: None,
        }
    }

    pub fn begin(&mut self, text: String) {
        self.prompt_history.record(&text);
        self.messages.push(Message {
            user: true,
            text,
            failed: false,
            created: now_secs(),
            notice: false,
        });
        self.messages.push(Message {
            user: false,
            text: String::new(),
            failed: false,
            created: now_secs(),
            notice: false,
        });
        self.response = Some(self.messages.len() - 1);
        self.command_output = self.messages[self.messages.len() - 2]
            .text
            .starts_with('/')
            .then_some(self.messages.len() - 1);
        self.busy = true;
        self.status = "Thinking…".into();
        self.follow = true;
    }

    pub fn receive(&mut self, event: Event) {
        match event {
            Event::Intro(info) => self.intro = info,
            Event::Reset => {
                self.new_chat();
                self.prompt_history = PromptHistory::default();
                self.busy = false;
            }
            Event::Commands(commands) => self.completion.update(commands),
            Event::Session(session) => self.session = Some(clean(&session)),
            Event::Delta(text) => self.delta(&text),
            Event::Busy(busy) => {
                self.busy = busy;
                if !busy {
                    self.close_segment();
                }
            }
            Event::Requests(requests) => self.requests.update(requests),
            Event::Done => {
                self.busy = false;
                self.close_segment();
                self.status = "Ready".into();
            }
            Event::Error(error) => self.error(&error),
            Event::Draft(text) => self.editor.insert(&clean(&text)),
            Event::Notice(text) => self.notice(clean(&text)),
            Event::Status(status) => self.tool_status(&status),
            Event::History { user, text } => self.history(user, &text),
        }
    }

    fn history(&mut self, user: bool, text: &str) {
        if user {
            self.prompt_history.record(text);
            self.close_segment();
        }
        self.messages.push(Message {
            user,
            text: clean(text),
            failed: false,
            created: 0,
            notice: false,
        });
    }

    fn close_segment(&mut self) {
        if let Some(index) = self.response.take()
            && index + 1 == self.messages.len()
            && self.messages[index].text.is_empty()
        {
            self.messages.pop();
        }
    }

    fn delta(&mut self, text: &str) {
        let index = *self.response.get_or_insert_with(|| {
            self.messages.push(Message {
                user: false,
                text: String::new(),
                failed: false,
                created: now_secs(),
                notice: false,
            });
            self.messages.len() - 1
        });
        self.messages[index].text.push_str(&clean(text));
        self.busy = true;
        self.status = "Responding…".into();
    }

    fn error(&mut self, text: &str) {
        if self.requests.waiting {
            self.requests.waiting = false;
            self.requests.error = Some(clean(text));
        }
        self.busy = false;
        self.close_segment();
        self.status = "Request failed · you can try again".into();
        self.messages.push(Message {
            user: false,
            text: clean(text),
            failed: true,
            created: now_secs(),
            notice: false,
        });
    }

    pub fn disconnect(&mut self) {
        self.requests.waiting = false;
        self.requests.open = false;
        self.close_segment();
        if self.connected && !self.messages.last().is_some_and(|message| message.failed) {
            self.messages.push(Message {
                user: false,
                text: "The gateway connection closed. Check that your Mercury gateway is running, then restart mercury-cli. Your conversation remains visible here. Press Ctrl+Q to exit.".into(),
                failed: true,
                created: now_secs(),
                notice: false,
            });
        }
        self.connected = false;
        self.busy = false;
        self.status = "Disconnected · Ctrl+Q to exit".into();
    }

    pub fn new_chat(&mut self) {
        self.command_output = None;
        self.requests = Requests::default();
        self.messages.clear();
        self.session = None;
        self.response = None;
        self.scroll = 0;
        self.max_scroll = 0;
        self.follow = true;
        self.status = "New conversation".into();
    }

    pub fn scroll_up(&mut self, amount: usize) {
        self.follow = self.max_scroll == 0;
        self.scroll = self.scroll.saturating_sub(amount);
    }

    pub fn scroll_down(&mut self, amount: usize) {
        self.scroll = self.scroll.saturating_add(amount).min(self.max_scroll);
        self.follow = self.scroll == self.max_scroll;
    }
}

pub(super) fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}
impl App {
    fn tool_status(&mut self, status: &str) {
        let status = clean(status);
        if status.starts_with("Running ") {
            if self.display.verbose != "off" {
                self.notice(format!("[tool] {status}"));
            } else {
                return;
            }
        }
        self.status = status;
    }
}
