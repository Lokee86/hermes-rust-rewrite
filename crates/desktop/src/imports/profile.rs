//! Local, explicit review of a whole profile. Only Apply can write to the library.
use super::{Library, SessionSummary, expand_path};
use crate::i18n::tr;
use iced::Task;
use mercury_library::{ProfileImportReport, ProfileReview};
use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

mod view;
const PATH_INPUT: &str = "upstream-profile-source";
const PAGE_SIZE: usize = 30;

#[derive(Clone)]
pub(crate) enum Action {
    Source(String),
    Choose(Option<PathBuf>),
    Chosen(Option<PathBuf>, Result<Option<PathBuf>, String>),
    Remove(PathBuf),
    Review,
    Reviewed(Result<Arc<ProfileReview>, String>),
    Apply,
    Applied(Result<Arc<ProfileImportReport>, String>),
    Open(usize),
    Page(usize),
}

impl Action {
    pub(super) fn requires_local(&self) -> bool {
        matches!(
            self,
            Self::Review | Self::Apply | Self::Open(_) | Self::Choose(_) | Self::Remove(_)
        )
    }
}

#[derive(Default)]
pub(super) struct Panel {
    source: String,
    choices: BTreeMap<PathBuf, PathBuf>,
    review: Option<Arc<ProfileReview>>,
    report: Option<Arc<ProfileImportReport>>,
    working: Option<&'static str>,
    error: Option<String>,
    retry: bool,
    page: usize,
}

fn background<T: Send + 'static>(
    job: impl FnOnce() -> Result<T, String> + Send + 'static,
    finish: impl Fn(Result<T, String>) -> Action + Send + 'static,
) -> Task<Action> {
    Task::perform(
        async move {
            tokio::task::spawn_blocking(job)
                .await
                .map_err(|_| tr("The import task stopped. Review the profile again.").to_owned())?
        },
        finish,
    )
}

impl Panel {
    pub(super) fn busy(&self) -> bool {
        self.working.is_some()
    }

    pub(super) fn focus() -> Task<Action> {
        iced::widget::operation::focus(PATH_INPUT)
    }

    pub(super) fn update(
        &mut self,
        action: Action,
        library: Option<Library>,
    ) -> (Task<Action>, Option<SessionSummary>) {
        if self.busy()
            && !matches!(
                action,
                Action::Chosen(..) | Action::Reviewed(_) | Action::Applied(_)
            )
        {
            return (Task::none(), None);
        }
        match action {
            Action::Source(source) => {
                *self = Self {
                    source,
                    ..Self::default()
                }
            }
            Action::Choose(old) => {
                self.working = Some(tr("Choosing a folder…"));
                let prompt = if old.is_some() {
                    tr("Choose a replacement workspace")
                } else {
                    tr("Choose a source profile")
                };
                return (
                    background(
                        move || crate::picker::choose(prompt, true),
                        move |result| Action::Chosen(old.clone(), result),
                    ),
                    None,
                );
            }
            Action::Chosen(old, result) => self.folder_chosen(old, result),
            Action::Remove(old) => {
                self.choices.remove(&old);
                self.review = None;
                self.report = None;
                self.error = None;
            }
            Action::Review => return (self.prepare(library), None),
            Action::Reviewed(result) => {
                self.working = None;
                match result {
                    Ok(review) => self.review = Some(review),
                    Err(error) => self.error = Some(error),
                }
            }
            Action::Apply => return (self.apply(library), None),
            Action::Applied(result) => {
                self.working = None;
                self.page = 0;
                match result {
                    Ok(report) => {
                        self.retry = false;
                        self.report = Some(report);
                    }
                    Err(error) => {
                        self.review = None;
                        self.retry = true;
                        self.error = Some(error);
                    }
                }
            }
            Action::Open(index) => {
                if let (Some(review), Some(library)) = (&self.review, library)
                    && review.belongs_to(&library)
                {
                    let selected = self
                        .report
                        .as_ref()
                        .and_then(|report| report.conversations.get(index));
                    return (Task::none(), selected.map(|chat| chat.session.clone()));
                }
                self.destination_changed();
            }
            Action::Page(page) => self.page = page,
        }
        (Task::none(), None)
    }

    fn folder_chosen(&mut self, old: Option<PathBuf>, result: Result<Option<PathBuf>, String>) {
        self.working = None;
        match result {
            Ok(Some(path)) => {
                if let Some(old) = old {
                    self.choices.insert(old, path);
                    self.review = None;
                    self.report = None;
                    self.error = None;
                } else if let Some(source) = path.to_str() {
                    *self = Self {
                        source: source.into(),
                        ..Self::default()
                    };
                } else {
                    self.error = Some(tr("Choose a folder with a valid text path.").into());
                }
            }
            Ok(None) => {}
            Err(error) => self.error = Some(error),
        }
    }

    fn apply(&mut self, library: Option<Library>) -> Task<Action> {
        if let (Some(review), Some(library)) = (self.review.clone(), library)
            && self.report.is_none()
            && review.belongs_to(&library)
        {
            self.working = Some(tr("Importing the reviewed profile…"));
            self.error = None;
            return background(
                move || {
                    review
                        .apply(&library)
                        .map(Arc::new)
                        .map_err(|e| format!("{e:#}"))
                },
                Action::Applied,
            );
        }
        self.destination_changed();
        Task::none()
    }

    fn destination_changed(&mut self) {
        self.report = None;
        self.review = None;
        self.error = Some(tr("The destination changed. Review the profile again.").into());
    }

    fn prepare(&mut self, library: Option<Library>) -> Task<Action> {
        self.review = None;
        self.report = None;
        self.error = None;
        self.page = 0;
        let Some(library) = library else {
            self.destination_changed();
            return Task::none();
        };
        let source = self.source.trim().to_owned();
        let choices = self.choices.clone();
        self.working = Some(tr("Reviewing the profile…"));
        background(
            move || {
                let root = expand_path(&source, std::env::home_dir)?;
                if !root.is_absolute() {
                    return Err(tr("Choose a profile folder or enter its full path.").to_owned());
                }
                ProfileReview::prepare(&library, &root, &choices)
                    .map(Arc::new)
                    .map_err(|e| format!("{e:#}"))
            },
            Action::Reviewed,
        )
    }
}
