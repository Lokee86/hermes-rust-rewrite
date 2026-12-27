//! Skills Mercury proposed for the profile, waiting for the user's review.
//!
//! `/learn` and `skill_manage` stage managed-skill changes in the profile database; none is
//! active until approved. The store settles an exact review revision in one transaction, so a
//! proposal that changed after it was opened is refused rather than approved unseen.
use crate::i18n::tr;
use super::{Action as Capability, Mercury, Message, State as Capabilities, pressed, ui};
use crate::appearance::text;
use mercury_engine::managed_skills::{Review, ReviewChange, ReviewStatus, ReviewSummary, Store};
use iced::{Alignment, Border, Color, Element, Fill, Task, widget::{Space, button, column, container, row, rule}};
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(super) struct State { root: Option<PathBuf>, pending: Vec<ReviewSummary>, open: Option<Review> }

impl State {
    pub(super) fn close(&mut self) { self.open = None; }
}

pub(super) fn local_root(app: &Mercury) -> Option<&Path> {
    if app.connections.config.mode != super::super::connections::Mode::Local || app.chat.is_remote() { return None; }
    app.library.as_ref().map(|library| library.root())
}

fn current(app: &Mercury) -> Option<&State> {
    let root = local_root(app)?;
    let state = &app.capabilities.review;
    (state.root.as_deref() == Some(root)).then_some(state)
}

pub(super) fn is_open(app: &Mercury) -> bool { current(app).is_some_and(|state| state.open.is_some()) }

#[derive(Clone, Debug)]
pub(crate) enum Action { Open(String), Close, Resolve { id: String, revision: String, approve: bool } }

fn review(action: Action) -> Message { pressed(Capability::Review(action)) }

/// Re-read the pending proposals: the agent may have staged one since the page was last open.
pub(super) fn refresh(state: &mut Capabilities, root: Option<&Path>) {
    let Some(root) = root else { state.review = State::default(); return };
    if state.review.root.as_deref() != Some(root) {
        state.review = State { root: Some(root.to_owned()), ..State::default() };
    }
    match Store::new(root).reviews() {
        Ok(pending) => state.review.pending = pending,
        Err(e) => { state.review.pending.clear(); state.error = Some(crate::tr_format!("Could not read skills waiting for review: {e:#}", "无法读取等待审阅的技能。{e:#}", "無法讀取等待審閱的技能。{e:#}")); }
    }
    if let Some(open) = &state.review.open && !state.review.pending.iter().any(|p| (&p.id, &p.revision) == (&open.id, &open.revision)) { state.review.open = None; }
}

pub(super) fn update(state: &mut Capabilities, root: Option<&Path>, action: Action) -> Task<Message> {
    let Some(root) = root.filter(|root| state.review.root.as_deref() == Some(*root)) else { return Task::none() };
    match action {
        Action::Open(id) => {
            state.error = None;
            state.notice = None;
            match Store::new(root).review(&id) {
                Ok(review) if review.status == ReviewStatus::Pending => state.review.open = Some(review),
                Ok(_) => {
                    state.error = Some(tr("This proposal was already settled.").into());
                    refresh(state, Some(root));
                }
                Err(e) => { state.error = Some(crate::tr_format!("Could not open the proposal: {e:#}", "无法打开该提案。{e:#}", "無法開啟該提案。{e:#}")); refresh(state, Some(root)); }
            }
        }
        Action::Close => state.review.close(),
        Action::Resolve { id, revision, approve } => {
            let Some(open) = state.review.open.as_ref().filter(|open| (&open.id, &open.revision) == (&id, &revision)) else { return Task::none() };
            let names = open.skills.join(", ");
            match Store::new(root).resolve(&id, &revision, approve) {
                Ok(_) => {
                    state.error = None;
                    state.notice = Some(if approve { crate::tr_format!("Approved {names}. Mercury can use it from your next message.", "已批准 {names}。Mercury 可从下一条消息开始使用。", "已核准 {names}。Mercury 可從下一則訊息開始使用。") }
                        else { crate::tr_format!("Rejected {names}. Nothing was changed.", "已拒绝 {names}。未进行任何更改。", "已拒絕 {names}。未進行任何更改。") });
                    state.review.open = None;
                }
                Err(e) => state.error = Some(crate::tr_format!("Could not {} {names}: {e:#}", "无法{} {names}。{e:#}", "無法{} {names}。{e:#}", if approve { tr("approve") } else { tr("reject") })),
            }
            refresh(state, Some(root));
        }
    }
    Task::none()
}

fn review_button(accent: Color, status: button::Status) -> button::Style {
    button::Style { background: Some(Color { a: if status == button::Status::Hovered { 0.85 } else { 1.0 }, ..accent }.into()),
        text_color: Color::WHITE, border: Border { radius: 6.0.into(), ..Default::default() }, ..Default::default() }
}

fn shelf_panel(accent: Color) -> container::Style {
    ui::panel(Color { a: 0.06, ..accent }, 10.0, Some(Color { a: 0.3, ..accent }))
}

/// "Waiting for your review": one row per pending proposal, above the catalog.
pub(super) fn shelf(app: &Mercury) -> Option<Element<'_, Message>> {
    let pending = &current(app)?.pending;
    if pending.is_empty() { return None; }
    let p = ui::palette(app.dark);
    let mut list = column![column![text(tr("Waiting for your review")).size(16).font(ui::medium()),
        text(tr("Skills proposed for this local profile. None is active until you approve it.")).size(12).color(p.muted)].spacing(2)].spacing(8);
    for proposal in pending {
        let open = button(text(tr("Review")).size(12)).padding([4, 12]).on_press(review(Action::Open(proposal.id.clone())))
            .style(move |_, status| review_button(p.accent, status));
        list = list.push(container(row![ui::icon("sparkle", 14, p.accent), text(proposal.skills.join(", ")).size(14).font(ui::medium()),
            Space::new().width(Fill), open].spacing(10).align_y(Alignment::Center)).padding([10, 12]).width(Fill)
            .style(move |_| shelf_panel(p.accent)));
    }
    Some(list.into())
}

fn verb(change: &ReviewChange) -> &'static str {
    match (change.base_revision, change.before_archived, change.archived) {
        (None, _, _) => tr("New skill"),
        (_, Some(false), true) => tr("Archive"),
        (_, Some(true), false) => tr("Restore"),
        _ => tr("Update"),
    }
}

fn block<'a>(label: &'a str, body: &'a str, p: ui::Palette) -> Element<'a, Message> {
    column![text(label).size(11).color(p.muted),
        container(text(body).size(12).font(iced::Font::MONOSPACE)).padding(14).width(Fill).style(move |_| ui::panel(p.secondary, 8.0, Some(p.border)))]
        .spacing(4).into()
}

fn proposal_title(open: &Review) -> String {
    use mercury_engine::managed_skills::ProposalOrigin;
    let names = open.skills.join(", ");
    match open.origin {
        Some(ProposalOrigin::AgentAuthored) => crate::tr_format!(
            "Agent proposal · {names}", "智能体提案 · {names}", "代理提案 · {names}"
        ),
        Some(ProposalOrigin::ProfileImport) => crate::tr_format!(
            "Profile import · {names}", "配置导入 · {names}", "設定檔匯入 · {names}"
        ),
        Some(ProposalOrigin::UserTaught) => format!("/learn · {names}"),
        Some(ProposalOrigin::Refined) => format!("/refine · {names}"),
        Some(ProposalOrigin::Consolidation) => crate::tr_format!(
            "Skill consolidation · {names}", "技能合并 · {names}", "技能合併 · {names}"
        ),
        None => names,
    }
}

/// The whole proposal, file by file, with the exact revision the buttons settle.
pub(super) fn detail(app: &Mercury) -> Element<'_, Message> {
    let p = ui::palette(app.dark);
    let Some(open) = current(app).and_then(|state| state.open.as_ref()) else { return Space::new().into() };
    let back = button(row![ui::icon("chevron-left", 12, p.muted), text(tr("Skills")).size(12).color(p.muted)].spacing(4).align_y(Alignment::Center))
        .on_press(review(Action::Close)).style(ui::quiet_button);
    let settle = |approve: bool| Action::Resolve { id: open.id.clone(), revision: open.revision.clone(), approve };
    let actions = row![
        button(text(tr("Approve")).size(12)).padding([5, 14]).on_press(review(settle(true)))
            .style(move |_, status| review_button(p.accent, status)),
        button(text(tr("Reject")).size(12)).padding([5, 14]).on_press(review(settle(false))).style(ui::quiet_button),
    ].spacing(8).align_y(Alignment::Center);
    let title = proposal_title(open);
    let mut col = column![back, text(title).size(24).font(ui::medium()),
        text(tr("Read what Mercury wants to save. Approving makes it available in new messages; rejecting discards it.")).size(13).color(p.muted),
        actions, rule::horizontal(1)].spacing(14);
    for change in &open.changes {
        col = col.push(row![text(verb(change)).size(11).font(ui::medium()).color(p.accent), text(change.name.as_str()).size(15).font(ui::medium())]
            .spacing(8).align_y(Alignment::Center));
        for file in &change.changed_files {
            col = col.push(text(file.path.as_str()).size(12).color(p.muted));
            match (&file.before, &file.after) {
                (None, Some(after)) => col = col.push(block(tr("Added"), after, p)),
                (Some(before), None) => col = col.push(block(tr("Removed"), before, p)),
                (Some(before), Some(after)) => col = col.push(block(tr("Before"), before, p)).push(block(tr("After"), after, p)),
                (None, None) => {}
            }
        }
    }
    col.into()
}

#[cfg(test)]
mod tests;
