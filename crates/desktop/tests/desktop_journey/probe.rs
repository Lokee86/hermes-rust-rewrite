//! Mark milestones only in the ui-test executable started by desktop_journey.
use super::{Entry, Mercury, Message, Task, text_editor};
use std::{
    env,
    fs::File,
    io::Write,
    path::PathBuf,
    time::{Duration, Instant},
};

enum Stage {
    Starting,
    Settling(Instant),
    Streaming(Instant),
    Stopping { first: Duration, stop: Instant },
    Finished,
}

pub(super) struct Probe {
    root: PathBuf,
    endpoint: String,
    stage: Stage,
}

impl Probe {
    pub(super) fn from_env() -> Option<Self> {
        let port = env::var("MERCURY_TEST_JOURNEY_PORT")
            .ok()?
            .parse::<u16>()
            .ok()?;
        let root = PathBuf::from(env::var_os("MERCURY_DATA_DIR")?)
            .canonicalize()
            .ok()?;
        Some(Self {
            root,
            endpoint: format!("http://127.0.0.1:{port}/v1"),
            stage: Stage::Starting,
        })
    }

    fn owns_chat(&self, app: &Mercury) -> bool {
        app.config.base_url == self.endpoint
            && app.config.model == "journey-fixture"
            && !app.chat.is_remote()
            && app
                .library
                .as_ref()
                .is_some_and(|library| library.root() == self.root)
    }

    fn advance(&mut self, app: &mut Mercury) -> Task<Message> {
        match self.stage {
            Stage::Starting if app.main_window_ready && app.chat.ready && app.current.is_some() => {
                assert!(
                    self.owns_chat(app),
                    "Expected the isolated journey provider"
                );
                app.onboarding.open = false;
                File::create_new(self.root.join("journey.ready")).unwrap();
                let idle = Duration::from_secs(4);
                self.stage = Stage::Settling(Instant::now() + idle);
                return Task::perform(async move { tokio::time::sleep(idle).await }, |_| {
                    Message::SyncTick
                });
            }
            Stage::Settling(deadline) if Instant::now() >= deadline => {
                assert!(self.owns_chat(app) && app.chat.ready && !app.running);
                assert!(app.history.turns.is_empty() && app.composer.text().is_empty());
                app.composer = text_editor::Content::with_text("Measure one streaming reply");
                self.stage = Stage::Streaming(Instant::now());
                return app.update(Message::Send);
            }
            Stage::Streaming(sent) if streaming_marker(app) => {
                self.stage = Stage::Stopping {
                    first: sent.elapsed(),
                    stop: Instant::now(),
                };
                return app.update(Message::Stop);
            }
            Stage::Stopping { first, stop } if !app.running => {
                let elapsed = stop.elapsed();
                let turn = app.history.turns.last().expect("missing interrupted turn");
                assert_eq!(turn.status, mercury_engine::Status::Interrupted);
                self.stage = Stage::Finished;
                let mut file = File::create_new(self.root.join("journey.json")).unwrap();
                writeln!(
                    file,
                    "{}",
                    serde_json::json!({
                        "first_delta_us": first.as_micros(),
                        "stop_us": elapsed.as_micros(),
                        "source_revision": crate::statusbar::source_revision(),
                        "os": std::env::consts::OS,
                        "arch": std::env::consts::ARCH,
                        "debug_assertions": cfg!(debug_assertions),
                    })
                )
                .unwrap();
                return Task::done(Message::Close);
            }
            _ => {}
        }
        Task::none()
    }
}

fn streaming_marker(app: &Mercury) -> bool {
    app.running && app.history.turns.last().is_some_and(|turn| {
        matches!(turn.entries.last(), Some(Entry::Assistant { text, .. }) if text.contains("journey-stream-marker"))
    })
}

pub(super) fn observe(app: &mut Mercury, task: Task<Message>) -> Task<Message> {
    let Some(mut probe) = app.journey.take() else {
        return task;
    };
    let next = probe.advance(app);
    app.journey = Some(probe);
    Task::batch([task, next])
}
