use super::{Action, PAGE_SIZE, PATH_INPUT, Panel};
use crate::{
    appearance::text,
    i18n::tr,
    imports::{Message, muted, semibold},
};
use iced::{
    Element, Length,
    widget::{Column, button, column, container, row, scrollable, text_input},
};
use mercury_library::{Disposition, PreviewItem, ProfileImportReport, ProfileReview};

impl Panel {
    pub(in crate::imports) fn view(&self, blocker: Option<&'static str>) -> Element<'_, Message> {
        let idle = !self.busy();
        let active = idle && blocker.is_none();
        let mut content = column![
            row![
                text(tr("Bring a whole profile")).size(16).font(semibold()).width(Length::Fill),
                button(tr("Back to history only")).on_press_maybe(idle.then_some(Message::Clear))
            ].spacing(10),
            text(tr("Review before copying. Skills need approval, routines stay paused and accounts stay inactive.")).size(13),
            crate::wayland::ime_input(text_input("/path/to/profile", &self.source)
                .id(PATH_INPUT).padding(9).size(13)
                .on_input_maybe(idle.then_some(|path| Message::Profile(Action::Source(path))))
                .on_submit_maybe(active.then_some(Message::Profile(Action::Review)))),
            row![
                button(tr("Choose profile…")).on_press_maybe(active.then_some(Message::Profile(Action::Choose(None)))),
                button(tr("Review profile")).on_press_maybe((active && !self.source.trim().is_empty()).then_some(Message::Profile(Action::Review))),
            ].spacing(8),
        ].spacing(12);
        for (old, new) in &self.choices {
            content = content.push(
                row![
                    text(format!("{} → {}", old.display(), new.display()))
                        .size(13)
                        .width(Length::Fill),
                    button(tr("Remove mapping")).on_press_maybe(
                        active.then(|| Message::Profile(Action::Remove(old.clone())))
                    )
                ]
                .spacing(8),
            );
        }
        if let Some(status) = self.working.or(blocker) {
            content = content.push(text(status).size(13).style(muted));
        }
        if let Some(error) = &self.error {
            content = content.push(text(error).size(13));
        }
        if self.retry {
            content = content.push(text(tr("Some items may already be copied. Fix the problem, then review the same profile and resume. Existing chats are reused.")).size(13));
        }
        if let Some(review) = &self.review {
            content = content.push(
                text(format!(
                    "{} → {}",
                    review.source().display(),
                    review.destination().display()
                ))
                .size(13),
            );
            if let Some(report) = &self.report {
                content = content.push(self.summary(report, active));
            } else {
                content = content.push(self.plan(review, active));
            }
        } else if !self.choices.is_empty() && idle {
            content =
                content.push(text(tr("Review the updated mappings before importing.")).size(13));
        }
        let mut page = column![scrollable(content).height(Length::Fill)].spacing(12);
        if self.review.is_some() && self.report.is_none() {
            let label = if self.retry {
                tr("Resume reviewed import")
            } else {
                tr("Import reviewed profile")
            };
            page = page.push(
                row![
                    button(label).on_press_maybe(active.then_some(Message::Profile(Action::Apply))),
                    button(tr("Cancel")).on_press_maybe(idle.then_some(Message::Clear)),
                ]
                .spacing(8),
            );
        }
        container(page)
            .padding([12, 24])
            .width(Length::Fill)
            .height(Length::Fill)
            .into()
    }

    fn plan<'a>(&'a self, review: &'a ProfileReview, active: bool) -> Column<'a, Message> {
        let preview = review.preview();
        let mut rows = column![
            text(crate::tr_format!(
                "{} to copy · {} to convert · {} skipped · {} sign-ins",
                "复制 {} 项 · 转换 {} 项 · 跳过 {} 项 · {} 项登录",
                "複製 {} 項 · 轉換 {} 項 · 略過 {} 項 · {} 項登入",
                preview.count(Disposition::Preserve),
                preview.count(Disposition::Transform),
                preview.count(Disposition::Skip),
                preview.count(Disposition::SignIn)
            ))
            .size(13)
            .font(semibold())
        ]
        .spacing(12);
        for item in preview
            .items
            .iter()
            .skip(self.page * PAGE_SIZE)
            .take(PAGE_SIZE)
        {
            rows = rows.push(detail(item));
            for path in &item.folders {
                rows = rows.push(text(path.display().to_string()).size(12));
            }
            if let Some(old) = &item.workspace {
                let path = review.replacements().get(old).unwrap_or(old);
                rows = rows.push(text(path.display().to_string()).size(12));
                if review.missing().contains(old) {
                    rows = rows.push(button(tr("Choose a replacement workspace")).on_press_maybe(
                        active.then(|| Message::Profile(Action::Choose(Some(old.clone())))),
                    ));
                }
            }
        }
        rows.push(self.navigation(preview.items.len()))
    }

    fn summary<'a>(&'a self, report: &'a ProfileImportReport, active: bool) -> Column<'a, Message> {
        let mut rows = column![
            text(tr("Profile import complete")).size(15).font(semibold()),
            text(crate::tr_format!(
                "{} projects · {} chats · {} files · {} skill reviews · {} paused routines · {} pending",
                "{} 个项目 · {} 个对话 · {} 个文件 · {} 项技能审核 · {} 个已暂停的例程 · {} 项待处理",
                "{} 個專案 · {} 個對話 · {} 個檔案 · {} 項技能審核 · {} 個已暫停的例程 · {} 項待處理",
                report.projects.len(), report.conversations.len(), report.copied.len(),
                report.reviews.len(), report.routines.len(), report.pending.len()
            )).size(13),
        ].spacing(10);
        let total = report.pending.len()
            + report.reviews.len()
            + report.routines.len()
            + report.conversations.len();
        let details = report
            .pending
            .iter()
            .map(detail)
            .chain(
                report
                    .reviews
                    .iter()
                    .map(|(item, review)| detail(item).push(text(&review.id).size(12))),
            )
            .chain(
                report
                    .routines
                    .iter()
                    .map(|(item, id)| detail(item).push(text(id).size(12))),
            )
            .chain(
                report
                    .conversations
                    .iter()
                    .enumerate()
                    .map(|(index, chat)| {
                        let mut row = column![text(&chat.session.title).size(13)].spacing(4);
                        for warning in &chat.warnings {
                            row = row.push(text(warning).size(12).style(muted));
                        }
                        row.push(button(tr("Open imported chat")).on_press_maybe(
                            active.then_some(Message::Profile(Action::Open(index))),
                        ))
                    }),
            );
        for item in details.skip(self.page * PAGE_SIZE).take(PAGE_SIZE) {
            rows = rows.push(item);
        }
        rows.push(self.navigation(total))
    }

    fn navigation(&self, count: usize) -> Element<'_, Message> {
        let pages = count.div_ceil(PAGE_SIZE).max(1);
        if pages == 1 {
            return column![].into();
        }
        row![
            button(tr("Previous")).on_press_maybe(
                (self.page > 0).then(|| Message::Profile(Action::Page(self.page - 1)))
            ),
            text(format!("{} / {pages}", self.page + 1)).size(12),
            button(tr("Next")).on_press_maybe(
                (self.page + 1 < pages).then(|| Message::Profile(Action::Page(self.page + 1)))
            ),
        ]
        .spacing(8)
        .into()
    }
}

fn detail(item: &PreviewItem) -> Column<'_, Message> {
    let label = match item.disposition {
        Disposition::Preserve => tr("Copy"),
        Disposition::Transform => tr("Convert"),
        Disposition::Skip => tr("Skip"),
        Disposition::SignIn => tr("Sign in"),
    };
    let mut row = column![
        text(format!("{label} · {}", item.label))
            .size(13)
            .font(semibold()),
        text(&item.reason).size(12).style(muted)
    ]
    .spacing(4);
    if let Some(destination) = &item.destination {
        row = row.push(text(destination).size(12));
    }
    row
}
