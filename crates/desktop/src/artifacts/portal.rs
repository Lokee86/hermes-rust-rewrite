//! The redesign's Library for the portal shell (app/library/, Figma 1163:17584): the page panel
//! with the kinds and their counts, the stage with the current kind (All's strips, the image grid,
//! the file and link tables, the pager), an image's preview on the stage and its full-window view.
//! It reads the same index as the classic route (model.rs). Showing the page decodes the image
//! files on screen for their thumbnails; nothing is fetched from the network, so a web image shows
//! as unavailable and a link is named from its address (upstream asks the page for its title).
use crate::i18n::tr;
use super::{Artifact, Artifacts, Effect, FILE_PAGE_SIZE, Filter, IMAGE_PAGE_SIZE, IMAGE_PREVIEW_BYTES, Kind, Message as Outer, model, pagination_items, semibold, short};
use crate::portal_shell::{caption, mono, page_header, roles};
use crate::ui::icon;
use base64::Engine;
use chrono::{DateTime, Local, TimeZone};
use iced::{
    Alignment, Border, Color, ContentFit, Element, Fill, FillPortion, Length, Padding, Task, keyboard,
    widget::{Space, button, column, container, image, responsive, row, scrollable, stack, text, text_input, tooltip},
};
use regex::Regex;
use std::{
    collections::HashMap,
    io::Cursor,
    path::{Path, PathBuf},
    sync::LazyLock,
};

/// All's strips: one row of images, a short table (1163:17585).
const ALL_IMAGES: usize = 4;
const ALL_ROWS: usize = 6;
/// Neighbours either side of the open image in the filmstrip.
const FILMSTRIP_REACH: usize = 5;
const ZOOM_STEPS: [f32; 6] = [0.5, 0.75, 1.0, 1.5, 2.0, 3.0];
/// The card grid's minimum column (10.5rem) and gap (1rem).
const CARD_MIN: f32 = 168.0;
const GAP: f32 = 16.0;
const THUMB_EDGE: u32 = 384;
const SEARCH_ID: &str = "library-search";

#[derive(Clone)]
pub(crate) struct Picture {
    handle: image::Handle,
    width: u32,
    height: u32,
}

#[derive(Clone)]
pub(crate) enum Msg {
    Tab(Filter),
    Search(String),
    FocusSearch,
    Page(usize),
    View(String),
    Back,
    Show(usize),
    Zoom(i8),
    Fit,
    Enlarge,
    CloseLightbox,
    Thumb(u64, String, Result<Picture, String>),
    Full(u64, String, Result<Picture, String>),
    Download(String),
    Saved(Result<Option<PathBuf>, String>),
    OpenItem(String),
    OpenChat(String),
    Copy(String),
}

enum Load {
    Pending(u64),
    Ready(Picture),
    Missing,
}

/// The page's own state: each kind keeps its search and page, as upstream's per-tab records do.
#[derive(Default)]
pub(super) struct State {
    queries: [String; 4],
    pages: [usize; 4],
    preview: Option<String>,
    lightbox: bool,
    zoom: Option<f32>,
    decode_generation: u64,
    full_generation: u64,
    thumbs: HashMap<String, Load>,
    full: Option<(String, Option<Result<Picture, String>>)>,
    pub(super) checked: Option<DateTime<Local>>,
    pub(super) failed: bool,
}

impl State {
    pub(super) fn reload(&mut self, kind: super::RefreshKind, updated: &std::collections::HashSet<String>) {
        if kind == super::RefreshKind::Explicit {
            self.thumbs.clear();
            self.full = None;
            return;
        }
        // Retry only images referenced by the finished turn. Leave an open picture in place.
        for id in updated {
            self.thumbs.remove(id);
        }
        if let Some((id, None | Some(Err(_)))) = &self.full && updated.contains(id) {
            self.full = None;
        }
    }
    fn thumbnail(&mut self, generation: u64, id: String, result: Result<Picture, String>) {
        if matches!(self.thumbs.get(&id), Some(Load::Pending(g)) if *g == generation) {
            self.thumbs.insert(id, result.map_or(Load::Missing, Load::Ready));
        }
    }

    fn full_image(&mut self, generation: u64, id: String, result: Result<Picture, String>) {
        if generation == self.full_generation && let Some((current, pending)) = &mut self.full && *current == id {
            *pending = Some(result);
        }
    }

    fn close(&mut self) {
        self.full = None;
        self.preview = None;
        self.lightbox = false;
        self.zoom = None;
    }
}

fn slot(filter: Filter) -> usize { Filter::ALL.iter().position(|kind| *kind == filter).unwrap_or(0) }

fn glyph(filter: Filter) -> &'static str {
    match filter { Filter::All => "dashboard", Filter::Images => "file-media", Filter::Files => "file", Filter::Links => "link" }
}

fn search_label(filter: Filter) -> &'static str {
    match filter { Filter::All => tr("Search library"), Filter::Images => tr("Search images"), Filter::Files => tr("Search files"), Filter::Links => tr("Search links") }
}

fn noun(filter: Filter) -> &'static str {
    match filter { Filter::All => tr("items"), Filter::Images => tr("images"), Filter::Files => tr("files"), Filter::Links => tr("links") }
}

fn items(a: &Artifacts) -> &[Artifact] { a.index.as_ref().map(|index| index.artifacts.as_slice()).unwrap_or_default() }

/// The current kind's matches under its search, split into images and table rows.
fn lists(a: &Artifacts) -> (Vec<&Artifact>, Vec<&Artifact>) {
    let query = &a.portal.queries[slot(a.filter)];
    items(a).iter().filter(|item| item.matches(a.filter, query)).partition(|item| item.kind == Kind::Image)
}

fn count(a: &Artifacts, filter: Filter) -> usize { items(a).iter().filter(|item| filter.accepts(item.kind)).count() }

fn loading(a: &Artifacts) -> bool { items(a).is_empty() && (a.index.is_none() || a.refreshing) && !a.portal.failed }

fn page_size(filter: Filter) -> usize { if filter == Filter::Images { IMAGE_PAGE_SIZE } else { FILE_PAGE_SIZE } }

/// The kind's page, kept inside the pages its list now has.
fn page(a: &Artifacts, total: usize) -> usize {
    a.portal.pages[slot(a.filter)].max(1).min(total.div_ceil(page_size(a.filter)).max(1))
}

fn preview_index(a: &Artifacts, images: &[&Artifact]) -> Option<usize> {
    let id = a.portal.preview.as_ref()?;
    images.iter().position(|item| &item.id == id)
}

/// "// 12 items · Updated 2:24 PM" under the panel title.
pub(super) fn summary(a: &Artifacts) -> String {
    let total = items(a).len();
    let mut line = format!("{total} {}", if total == 1 { tr("item") } else { tr("items") });
    if let Some(time) = a.portal.checked { line.push_str(&crate::tr_format!(" · Updated {}", " · 更新于 {}", " · 更新於 {}", time.format(tr("%-I:%M %p")))); }
    line
}

pub(super) fn update(a: &mut Artifacts, message: Msg) -> (Task<Outer>, Option<Effect>) {
    let at = slot(a.filter);
    match message {
        Msg::Tab(filter) => {
            a.portal.close();
            a.filter = filter;
        }
        Msg::Search(query) => {
            a.portal.queries[at] = query;
            a.portal.pages[at] = 1;
        }
        // The search lives in the stage header, so a preview gives the stage back first.
        Msg::FocusSearch => {
            a.portal.close();
            return (iced::widget::operation::focus(SEARCH_ID), None);
        }
        Msg::Page(page) => a.portal.pages[at] = page.max(1),
        Msg::View(id) => {
            a.portal.close();
            a.portal.preview = Some(id);
        }
        Msg::Back => a.portal.close(),
        Msg::Show(index) => {
            let next = lists(a).0.get(index).map(|item| item.id.clone());
            if let Some(id) = next {
                a.portal.preview = Some(id);
                a.portal.zoom = None;
            }
        }
        Msg::Zoom(direction) => {
            let current = a.portal.zoom.unwrap_or(1.0);
            let next = if direction > 0 { ZOOM_STEPS.iter().find(|step| **step > current) } else { ZOOM_STEPS.iter().rev().find(|step| **step < current) };
            a.portal.zoom = Some(next.copied().unwrap_or(current));
        }
        Msg::Fit => a.portal.zoom = None,
        Msg::Enlarge => a.portal.lightbox = a.portal.preview.is_some(),
        Msg::CloseLightbox => a.portal.lightbox = false,
        Msg::Thumb(generation, id, result) => a.portal.thumbnail(generation, id, result),
        Msg::Full(generation, id, result) => a.portal.full_image(generation, id, result),
        Msg::Download(id) => {
            let Some(item) = a.artifact(&id).cloned() else { return (Task::none(), None) };
            let save = async move { tokio::task::spawn_blocking(move || save_with(&item, crate::picker::save)).await.map_err(|error| error.to_string()).and_then(|result| result) };
            return (Task::perform(save, |result| Outer::Portal(Msg::Saved(result))), None);
        }
        Msg::Saved(Ok(Some(path))) => return (Task::none(), Some(Effect::Notice(crate::tr_format!("Saved to {}", "已保存至 {}", "已儲存至 {}", path.display()), false))),
        Msg::Saved(Ok(None)) => {}
        Msg::Saved(Err(error)) => return (Task::none(), Some(Effect::Notice(crate::tr_format!("Download failed: {error}", "下载失败：{error}", "下載失敗：{error}"), true))),
        Msg::OpenItem(id) => {
            let Some(item) = a.artifact(&id) else { return (Task::none(), None) };
            let effect = if item.kind == Kind::Link {
                match url::Url::parse(&item.value) {
                    Ok(url) if matches!(url.scheme(), "http" | "https") => Effect::OpenLink(url.to_string()),
                    _ => Effect::Notice(tr("Open failed: invalid web address.").into(), true),
                }
            } else {
                match model::readable_path(item) {
                    Ok(path) => Effect::OpenFile(path),
                    Err(error) => Effect::Notice(crate::tr_format!("Open failed: {error}", "无法打开：{error}", "無法開啟：{error}"), true),
                }
            };
            return (Task::none(), Some(effect));
        }
        Msg::OpenChat(id) => {
            let Some(session) = a.artifact(&id).map(|item| item.session_id.clone()) else { return (Task::none(), None) };
            a.portal.close();
            return (Task::none(), Some(Effect::OpenSession(session)));
        }
        Msg::Copy(id) => {
            if let Some(item) = a.artifact(&id) { return (Task::none(), Some(Effect::Copy(item.value.clone()))); }
        }
    }
    (Task::none(), None)
}

/// After every change: close a preview whose image left the list (a refresh dropped its chat), and
/// decode the pictures now on screen that are not decoded yet.
pub(super) fn sync(a: &mut Artifacts) -> Task<Outer> {
    let (thumbs, full) = due(a);
    let generation = a.portal.decode_generation;
    let mut tasks: Vec<_> = thumbs.into_iter().map(|item| decode_task(generation, item, Some(THUMB_EDGE), Msg::Thumb)).collect();
    tasks.extend(full.map(|item| decode_task(generation, item, None, Msg::Full)));
    Task::batch(tasks)
}

/// The pictures on screen not yet asked for, now marked as pending: thumbnails, and the open image.
fn due(a: &mut Artifacts) -> (Vec<Artifact>, Option<Artifact>) {
    let (images, _) = lists(a);
    let open = preview_index(a, &images);
    let shown: Vec<Artifact> = match open {
        Some(index) => images[index.saturating_sub(FILMSTRIP_REACH)..(index + FILMSTRIP_REACH + 1).min(images.len())].iter().map(|item| (*item).clone()).collect(),
        None if a.filter == Filter::All => images.iter().take(ALL_IMAGES).map(|item| (*item).clone()).collect(),
        None if a.filter == Filter::Images => {
            let page = page(a, images.len());
            images.iter().skip((page - 1) * IMAGE_PAGE_SIZE).take(IMAGE_PAGE_SIZE).map(|item| (*item).clone()).collect()
        }
        None => vec![],
    };
    let full = open.map(|index| images[index].clone());
    if open.is_none() && a.portal.preview.is_some() { a.portal.close(); }
    let thumbs: Vec<Artifact> = shown.into_iter().filter(|item| !a.portal.thumbs.contains_key(&item.id)).collect();
    // A path can be rewritten while an earlier decode of the same ID is in flight.
    a.portal.decode_generation = a.portal.decode_generation.wrapping_add(1);
    for item in &thumbs { a.portal.thumbs.insert(item.id.clone(), Load::Pending(a.portal.decode_generation)); }
    let full = full.filter(|item| a.portal.full.as_ref().is_none_or(|(id, _)| *id != item.id));
    if let Some(item) = &full {
        a.portal.full_generation = a.portal.decode_generation;
        a.portal.full = Some((item.id.clone(), None));
    }
    (thumbs, full)
}

/// Decode what is on screen now, for tests and the screenshot harness (which run no tasks).
#[cfg(test)]
pub(super) fn settle(a: &mut Artifacts) {
    let _ = due(a);
    // Everything pending, including what an update already handed to a task that will not run here.
    let thumbs: Vec<_> = items(a).iter().filter_map(|item| {
        let Load::Pending(generation) = a.portal.thumbs.get(&item.id)? else { return None };
        Some((*generation, item.clone()))
    }).collect();
    for (generation, item) in thumbs { let _ = update(a, Msg::Thumb(generation, item.id.clone(), decode(&item, Some(THUMB_EDGE)))); }
    let full = match &a.portal.full { Some((id, None)) => a.artifact(id).cloned(), _ => None };
    if let Some(item) = full { let _ = update(a, Msg::Full(a.portal.full_generation, item.id.clone(), decode(&item, None))); }
}

fn decode_task(generation: u64, item: Artifact, edge: Option<u32>, done: fn(u64, String, Result<Picture, String>) -> Msg) -> Task<Outer> {
    let id = item.id.clone();
    Task::perform(
        async move { tokio::task::spawn_blocking(move || decode(&item, edge)).await.map_err(|error| error.to_string()).and_then(|result| result) },
        move |result| Outer::Portal(done(generation, id.clone(), result)),
    )
}

/// Escape steps back (the full-window view, then the preview); the arrows walk the images.
pub(super) fn key(a: &Artifacts, event: &keyboard::Event) -> Option<Outer> {
    let keyboard::Event::KeyPressed { key: keyboard::Key::Named(named), .. } = event else { return None };
    let images = lists(a).0;
    let index = preview_index(a, &images)?;
    let message = match named {
        keyboard::key::Named::Escape if a.portal.lightbox => Msg::CloseLightbox,
        keyboard::key::Named::Escape => Msg::Back,
        keyboard::key::Named::ArrowLeft if index > 0 => Msg::Show(index - 1),
        keyboard::key::Named::ArrowRight if index + 1 < images.len() => Msg::Show(index + 1),
        _ => return None,
    };
    Some(Outer::Portal(message))
}

// ── Pictures and files ──

fn image_bytes(item: &Artifact) -> Result<Vec<u8>, String> {
    const LIMIT: &str = "Image exceeds the 16 MiB preview limit";
    if let Some(inline) = item.value.strip_prefix("data:image/") {
        let (header, payload) = inline.split_once(',').ok_or(tr("Invalid image data"))?;
        if !header.ends_with(";base64") { return Err(tr("Unsupported inline image encoding").into()); }
        if payload.len() as u64 > IMAGE_PREVIEW_BYTES * 4 / 3 + 4 { return Err(tr(LIMIT).into()); }
        return base64::engine::general_purpose::STANDARD.decode(payload).map_err(|_| tr("Invalid image data").into());
    }
    let path = model::readable_path(item)?;
    let metadata = std::fs::metadata(&path).map_err(|error| error.to_string())?;
    if !metadata.is_file() { return Err(tr("Only regular files can be previewed").into()); }
    if metadata.len() > IMAGE_PREVIEW_BYTES { return Err(tr(LIMIT).into()); }
    std::fs::read(path).map_err(|error| error.to_string())
}

/// Decode an image under the preview's limits; `edge` shrinks it to a thumbnail.
fn decode(item: &Artifact, edge: Option<u32>) -> Result<Picture, String> {
    let bytes = image_bytes(item)?;
    let mut reader = ::image::ImageReader::new(Cursor::new(&bytes)).with_guessed_format().map_err(|error| error.to_string())?;
    let mut limits = ::image::Limits::default();
    limits.max_image_width = Some(8192);
    limits.max_image_height = Some(8192);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let mut picture = reader.decode().map_err(|error| error.to_string())?;
    if let Some(edge) = edge && (picture.width() > edge || picture.height() > edge) { picture = picture.thumbnail(edge, edge); }
    let rgba = picture.to_rgba8();
    let (width, height) = rgba.dimensions();
    Ok(Picture { handle: image::Handle::from_rgba(width, height, rgba.into_raw()), width, height })
}

/// Save the item's real bytes where `choose` (the save dialog) puts them (upstream's Download).
fn save_with(
    item: &Artifact,
    choose: impl FnOnce(&str, &str) -> Result<Option<PathBuf>, String>,
) -> Result<Option<PathBuf>, String> {
    let source = (!item.value.starts_with("data:"))
        .then(|| model::readable_path(item))
        .transpose()?;
    let name = match &source {
        Some(path) => path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| item.label.clone()),
        None => format!("image.{}", type_tag(item)),
    };
    let Some(destination) = choose(tr("Download"), &name)? else {
        return Ok(None);
    };
    match source {
        Some(path) => copy_local_download(&path, &destination),
        None => std::fs::write(&destination, image_bytes(item)?),
    }
    .map_err(|error| error.to_string())?;
    Ok(Some(destination))
}

fn copy_local_download(source: &Path, destination: &Path) -> std::io::Result<()> {
    if !source.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            tr("Only regular files can be downloaded"),
        ));
    }
    match same_file::is_same_file(source, destination) {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let staged = stage_download(destination)?;
    // Finish the copy before replacing a distinct destination, so a failed
    // read or write leaves its existing contents intact.
    std::fs::copy(source, staged.path())?;
    staged.persist(destination).map_err(|error| error.error)?;
    Ok(())
}

// Stage on the destination filesystem so publishing the finished copy is an atomic rename.
fn stage_download(destination: &Path) -> std::io::Result<tempfile::NamedTempFile> {
    tempfile::NamedTempFile::new_in(staging_dir(destination))
}

/// The folder a download is staged in: the destination's own folder, or the working directory
/// for a bare relative filename (whose parent is empty).
fn staging_dir(destination: &Path) -> &Path {
    destination.parent().filter(|parent| !parent.as_os_str().is_empty()).unwrap_or(Path::new("."))
}

// ── Labels (library-collections.tsx, lib/external-link.tsx) ──

/// The short type tag a row wears (LINK, MD, PNG): the extension, else the kind.
/// A path's or address's extension. The last segment is taken first: a Windows path such as
/// `\\?\C:\trip\itinerary.md` holds a `?` that is not a query.
pub(super) fn extension(value: &str) -> Option<&str> {
    let last = value.rsplit(['/', '\\']).next().unwrap_or(value);
    let name = last.split(['?', '#']).next().unwrap_or_default();
    name.rsplit_once('.').map(|(_, ext)| ext).filter(|ext| (1..=5).contains(&ext.len()) && ext.chars().all(|c| c.is_ascii_alphanumeric()))
}

// File extensions also feed download names. Translate only generic type badges.
fn type_badge(item: &Artifact) -> String {
    match type_tag(item).as_str() {
        "link" => tr("LINK").into(),
        "file" => tr("FILE").into(),
        "image" => tr("IMAGE").into(),
        ext => ext.to_uppercase(),
    }
}

pub(super) fn type_tag(item: &Artifact) -> String {
    if item.kind == Kind::Link { return "link".into(); }
    if let Some(inline) = item.value.strip_prefix("data:image/") {
        let kind = inline.split([';', ',']).next().unwrap_or_default();
        return if kind.is_empty() { "image".into() } else { kind.into() };
    }
    if let Some(ext) = extension(&item.value) { return ext.into(); }
    match item.kind { Kind::Image => "image", Kind::File => "file", Kind::Link => "link" }.into()
}

/// "example.com/guides/setup": the host without www and the path without its trailing slash.
pub(super) fn host_path_label(value: &str) -> String {
    let Ok(url) = url::Url::parse(value) else { return value.into() };
    let host = url.host_str().unwrap_or_default();
    let host = host.strip_prefix("www.").unwrap_or(host);
    let path = if url.path() == "/" { "" } else { url.path().trim_end_matches('/') };
    format!("{host}{path}")
}

fn percent_decode(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        if bytes[at] == b'%' {
            let hex = segment.get(at + 1..at + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            at += 3;
        } else {
            out.push(bytes[at]);
            at += 1;
        }
    }
    String::from_utf8(out).ok()
}

fn clean_slug(segment: &str) -> String {
    static RULES: LazyLock<[(Regex, &str); 5]> = LazyLock::new(|| [
        (Regex::new(r"(?i)\.a\d+\..*$").unwrap(), ""),
        (Regex::new(r"(?i)\.(?:html?|php|aspx?)$").unwrap(), ""),
        (Regex::new(r"(?i)(?:[-_.](?:[a-z]{1,3}\d{2,}|i\d{2,}))+$").unwrap(), ""),
        (Regex::new(r"[_-]+").unwrap(), " "),
        (Regex::new(r"\s+").unwrap(), " "),
    ]);
    let Some(mut slug) = percent_decode(segment) else { return String::new() };
    for (rule, with) in RULES.iter() { slug = rule.replace_all(&slug, *with).into_owned(); }
    slug.trim().to_owned()
}

/// A link's name from its address: the last readable path segment, title-cased unless it reads as
/// an identifier (a tag, a file name), else the host and path.
pub(super) fn slug_title(value: &str) -> String {
    static ID_ONLY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)^(?:[a-z]{1,3}\d+|\d+)$").unwrap());
    let Ok(url) = url::Url::parse(value) else { return host_path_label(value) };
    for segment in url.path().split('/').filter(|segment| !segment.is_empty()).rev() {
        let cleaned = clean_slug(segment);
        if !cleaned.chars().any(|c| c.is_ascii_alphabetic()) { continue; }
        if ID_ONLY.is_match(&cleaned.split_whitespace().collect::<String>()) { continue; }
        let identifier = cleaned.chars().any(|c| c.is_ascii_digit() || c.is_ascii_uppercase()) || cleaned.contains('.');
        let label = if identifier && !cleaned.contains(' ') {
            cleaned
        } else {
            let mut word = false;
            cleaned.chars().map(|c| {
                let up = if !word && c.is_ascii_lowercase() { c.to_ascii_uppercase() } else { c };
                word = c.is_ascii_alphanumeric() || c == '_';
                up
            }).collect()
        };
        if label.chars().count() >= 4 { return label; }
    }
    host_path_label(value)
}

/// A path on one line (PathText): the home folder as `~`, the middle elided past `limit` characters.
fn path_label(value: &str, limit: usize) -> String {
    let home = std::env::var("HOME").ok().filter(|home| !home.is_empty() && value.starts_with(home.as_str()));
    let value = home.map_or_else(|| value.to_owned(), |home| format!("~{}", &value[home.len()..]));
    let chars: Vec<char> = value.chars().collect();
    if chars.len() <= limit { return value; }
    let head = limit / 3;
    let tail = limit - head - 1;
    format!("{}…{}", chars[..head].iter().collect::<String>(), chars[chars.len() - tail..].iter().collect::<String>())
}

fn local_time(timestamp: f64) -> Option<DateTime<Local>> { Local.timestamp_millis_opt(timestamp as i64).single() }
/// "Mar 4, 2:24 PM" (fmtDayTime).
fn day_time(timestamp: f64) -> String { local_time(timestamp).map(|at| at.format(tr("%b %-d, %-I:%M %p")).to_string()).unwrap_or_default() }
/// "Mar 4, 2026, 2:24 PM" (fmtDateTime).
fn date_time(timestamp: f64) -> String { local_time(timestamp).map(|at| at.format(tr("%b %-d, %Y, %-I:%M %p")).to_string()).unwrap_or_default() }

// ── Controls ──

fn secondary(dark: bool) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |_, status| button::Style {
        background: Some(roles::ink(dark, if matches!(status, button::Status::Hovered | button::Status::Pressed) { 0.11 } else { 0.06 }).into()),
        text_color: roles::ink(dark, if status == button::Status::Disabled { 0.3 } else { 0.9 }),
        border: Border { radius: 3.0.into(), ..Default::default() },
        ..Default::default()
    }
}

fn ghost(dark: bool) -> impl Fn(&iced::Theme, button::Status) -> button::Style {
    move |_, status| button::Style {
        background: matches!(status, button::Status::Hovered | button::Status::Pressed).then(|| roles::ink(dark, 0.07).into()),
        text_color: roles::ink(dark, if status == button::Status::Disabled { 0.3 } else { 0.8 }),
        border: Border { radius: 3.0.into(), ..Default::default() },
        ..Default::default()
    }
}

fn primary(_: &iced::Theme, status: button::Status) -> button::Style {
    let brand = crate::shell_art::accent().fill();
    button::Style {
        background: Some(if matches!(status, button::Status::Hovered | button::Status::Pressed) { crate::appearance::srgb_mix(brand, Color::WHITE, 0.12) } else { brand }.into()),
        text_color: Color::WHITE,
        border: Border { radius: 3.0.into(), ..Default::default() },
        ..Default::default()
    }
}

fn bare(_: &iced::Theme, _: button::Status) -> button::Style { button::Style::default() }

/// A square icon button with its label as a tooltip; `None` draws it disabled.
fn icon_button<'a>(glyph: &'static str, label: &'static str, message: Option<Msg>, dark: bool, size: f32) -> Element<'a, Outer> {
    let face = button(container(icon(glyph, 14, roles::ink(dark, if message.is_some() { 0.8 } else { 0.3 }))).center_x(size).center_y(size))
        .width(size).height(size).padding(0).on_press_maybe(message.map(Outer::Portal)).style(secondary(dark));
    tooltip(face, text(label).size(11), tooltip::Position::Bottom).into()
}

fn bar(width: impl Into<Length>, height: f32, dark: bool) -> Element<'static, Outer> {
    container(Space::new().width(width).height(height)).style(move |_| crate::ui::panel(roles::ink(dark, 0.07), 3.0, None)).into()
}

fn hairline<'a>(dark: bool) -> Element<'a, Outer> {
    container(Space::new().height(1)).width(Fill).style(move |_| crate::ui::panel(roles::ink(dark, 0.08), 0.0, None)).into()
}

// ── The page panel ──

/// The panel's rows: each kind with its glyph and count (PageSidebarRow).
pub(super) fn panel(a: &Artifacts, dark: bool) -> Element<'_, Outer> {
    let loading = loading(a);
    let mut list = column![].spacing(2);
    for filter in Filter::ALL {
        let current = filter == a.filter;
        let ink = roles::ink(dark, if current { 1.0 } else { 0.78 });
        let count = if loading { String::new() } else { count(a, filter).to_string() };
        let line = row![
            icon(glyph(filter), 15, roles::ink(dark, if current { 0.9 } else { 0.55 })),
            text(filter.label()).size(14).font(if current { crate::ui::medium() } else { crate::appearance::font() }).color(ink).width(Fill),
            text(count).size(11).font(mono()).color(roles::ink(dark, 0.45)),
        ].spacing(10).align_y(Alignment::Center);
        // The label row centred in the 40px row (a bare row would sit at the button's top).
        list = list.push(button(container(line).center_y(Fill)).height(40).padding([0, 10]).width(Fill).on_press(Outer::Portal(Msg::Tab(filter)))
            .style(move |_, status| button::Style {
                background: (current || matches!(status, button::Status::Hovered)).then(|| roles::ink(dark, if current { 0.06 } else { 0.03 }).into()),
                text_color: ink, border: Border { radius: 3.0.into(), ..Default::default() }, ..Default::default()
            }));
    }
    list.into()
}

/// The search control at the end of the panel's title row.
pub(super) fn panel_search<'a>(dark: bool) -> Element<'a, Outer> { icon_button("search", tr("Search library"), Some(Msg::FocusSearch), dark, 28.0) }

// ── The stage ──

pub(super) fn stage(a: &Artifacts, dark: bool) -> Element<'_, Outer> {
    responsive(move |size| {
        let (images, rows) = lists(a);
        if let Some(index) = preview_index(a, &images) { return preview(a, dark, &images, index, size.width); }
        let at = slot(a.filter);
        let field = text_input(search_label(a.filter), &a.portal.queries[at]).id(SEARCH_ID)
            .on_input(|query| Outer::Portal(Msg::Search(query))).size(13).padding([7, 0])
            .style(move |theme, status| {
                let mut style = text_input::default(theme, status);
                style.background = Color::TRANSPARENT.into();
                style.border = Border::default();
                style.value = roles::ink(dark, 0.95);
                style.placeholder = roles::ink(dark, 0.45);
                style
            });
        let search = container(row![icon("search", 13, roles::ink(dark, 0.5)), field].spacing(8).align_y(Alignment::Center))
            .padding([0, 10]).width(260)
            .style(move |_| crate::ui::panel(roles::ink(dark, 0.04), 3.0, Some(roles::ink(dark, 0.1))));
        let refresh = tooltip(
            button(container(icon(if a.refreshing { "loading" } else { "refresh" }, 14, roles::ink(dark, 0.8))).center_x(32).center_y(32))
                .width(32).height(32).padding(0).on_press_maybe((!a.refreshing).then_some(Outer::Refresh)).style(secondary(dark)),
            text(if a.refreshing { tr("Refreshing") } else { tr("Refresh") }).size(11), tooltip::Position::Bottom);
        let actions = row![search, refresh].spacing(8).align_y(Alignment::Center);
        let header = page_header(a.filter.label(), None, Some(actions.into()), dark);
        column![header, scrollable(state(a, dark, &images, &rows, size.width)).height(Fill)].height(Fill).into()
    })
    .into()
}

/// What the stage shows under its header: the error (over whatever was found before), the first
/// load's skeleton, an empty or no-match state, or the items.
fn state<'a>(a: &'a Artifacts, dark: bool, images: &[&'a Artifact], rows: &[&'a Artifact], width: f32) -> Element<'a, Outer> {
    let mut page = column![].spacing(32).padding(Padding { bottom: 24.0, ..Padding::ZERO });
    if a.portal.failed {
        page = page.push(empty(tr("The library could not load"), tr("Your chats could not be checked. What was found before is still here.").into(), Some((tr("Try again"), Outer::Refresh)), dark));
    }
    if loading(a) { return page.push(skeleton(width, dark)).into(); }
    if !images.is_empty() || !rows.is_empty() { return page.push(body(a, dark, images, rows, width)).into(); }
    if !a.portal.failed {
        let query = a.portal.queries[slot(a.filter)].trim();
        page = page.push(if query.is_empty() {
            empty(tr("Nothing here yet"), tr("Images, files and links from your recent chats show up here.").into(), None, dark)
        } else {
            empty(tr("No matches"), crate::tr_format!("Nothing here matches “{query}”.", "没有与“{query}”匹配的内容。", "沒有與「{query}」匹配的內容。"), None, dark)
        });
    }
    page.into()
}

fn empty<'a>(title: &'a str, description: String, action: Option<(&'a str, Outer)>, dark: bool) -> Element<'a, Outer> {
    let mut state = column![
        text(title).size(15).font(semibold()).color(roles::ink(dark, 0.95)),
        text(description).size(13).color(roles::ink(dark, 0.55)),
    ].spacing(6).align_x(Alignment::Center);
    if let Some((label, message)) = action {
        state = state.push(Space::new().height(8)).push(button(text(label).size(13)).padding([6, 12]).on_press(message).style(secondary(dark)));
    }
    container(state).center_x(Fill).padding([48, 24]).into()
}

fn columns(width: f32) -> usize { ((width + GAP) / (CARD_MIN + GAP)).floor().max(1.0) as usize }

fn skeleton<'a>(width: f32, dark: bool) -> Element<'a, Outer> {
    let mut cards = row![].spacing(GAP);
    for _ in 0..ALL_IMAGES.min(columns(width)) {
        cards = cards.push(column![bar(Fill, 120.0, dark), bar(Length::Fixed(110.0), 10.0, dark), bar(Length::Fixed(80.0), 8.0, dark)].spacing(8).width(Fill));
    }
    let mut table = column![].spacing(18);
    for _ in 0..ALL_ROWS {
        table = table.push(row![bar(FillPortion(1), 10.0, dark), Space::new().width(FillPortion(1)), bar(Length::Fixed(96.0), 10.0, dark)]);
    }
    column![cards, table_card(table.into(), dark)].spacing(32).into()
}

/// All's strips, or the current kind's pager and its grid or table.
fn body<'a>(a: &'a Artifacts, dark: bool, images: &[&'a Artifact], rows: &[&'a Artifact], width: f32) -> Element<'a, Outer> {
    if a.filter == Filter::All {
        let mut strips = column![].spacing(32);
        if !images.is_empty() {
            strips = strips.push(column![section_head(Filter::Images, images.len(), dark), grid(a, &images[..images.len().min(ALL_IMAGES)], width, dark)].spacing(12));
        }
        for kind in [Filter::Files, Filter::Links] {
            let kept: Vec<_> = rows.iter().copied().filter(|item| kind.accepts(item.kind)).collect();
            if !kept.is_empty() {
                strips = strips.push(column![section_head(kind, kept.len(), dark), table(&kept[..kept.len().min(ALL_ROWS)], kind, dark)].spacing(12));
            }
        }
        return strips.into();
    }
    let list = if a.filter == Filter::Images { images } else { rows };
    let size = page_size(a.filter);
    let page = page(a, list.len());
    let shown = &list[((page - 1) * size).min(list.len())..(page * size).min(list.len())];
    let content = if a.filter == Filter::Images { grid(a, shown, width, dark) } else { table(shown, a.filter, dark) };
    column![pager(a.filter, page, size, list.len(), dark), content].spacing(12).into()
}

fn section_head<'a>(kind: Filter, count: usize, dark: bool) -> Element<'a, Outer> {
    let view_all = button(row![text(tr("View all")).size(12), icon("chevron-right", 11, roles::ink(dark, 0.7))].spacing(4).align_y(Alignment::Center))
        .padding([4, 10]).on_press(Outer::Portal(Msg::Tab(kind))).style(secondary(dark));
    row![
        row![text(kind.label()).size(14).font(semibold()).color(roles::ink(dark, 1.0)), text(count.to_string()).size(11).font(mono()).color(roles::ink(dark, 0.45))].spacing(8).align_y(Alignment::Center).width(Fill),
        view_all,
    ].align_y(Alignment::Center).into()
}

/// An image as a cover-cropped thumbnail; one that cannot be shown says so in place.
fn thumb<'a>(a: &Artifacts, item: &Artifact, width: impl Into<Length>, height: f32, dark: bool) -> Element<'a, Outer> {
    let width = width.into();
    let picture: Element<'a, Outer> = match a.portal.thumbs.get(&item.id) {
        Some(Load::Ready(picture)) => image(picture.handle.clone()).width(width).height(height).content_fit(ContentFit::Cover).border_radius(8.0).into(),
        Some(Load::Missing) => container(icon("file-media", 18, roles::ink(dark, 0.35))).center_x(width).center_y(height).into(),
        _ => Space::new().width(width).height(height).into(),
    };
    container(picture).width(width).height(height).style(move |_| crate::ui::panel(roles::ink(dark, 0.05), 8.0, None)).into()
}

/// 1163:18113: the thumbnail, the file name, then "chat · date".
fn card<'a>(a: &'a Artifacts, item: &'a Artifact, dark: bool) -> Element<'a, Outer> {
    let meta = column![
        text(short(&item.label, 34)).size(13).color(roles::ink(dark, 0.95)),
        text(format!("{} · {}", short(&item.session_title, 24), day_time(item.timestamp))).size(12).color(roles::ink(dark, 0.5)),
    ].spacing(2);
    button(column![thumb(a, item, Fill, 120.0, dark), meta].spacing(8)).width(Fill).padding(0)
        .on_press(Outer::Portal(Msg::View(item.id.clone()))).style(bare).into()
}

fn grid<'a>(a: &'a Artifacts, items: &[&'a Artifact], width: f32, dark: bool) -> Element<'a, Outer> {
    let columns = columns(width);
    let mut grid = column![].spacing(GAP);
    for chunk in items.chunks(columns) {
        let mut line = row![].spacing(GAP);
        for &item in chunk { line = line.push(card(a, item, dark)); }
        for _ in chunk.len()..columns { line = line.push(Space::new().width(Fill)); }
        grid = grid.push(line);
    }
    grid.into()
}

fn table_card<'a>(content: Element<'a, Outer>, dark: bool) -> Element<'a, Outer> {
    container(content).width(Fill).padding([14, 20])
        .style(move |_| crate::ui::panel(roles::ink(dark, 0.02), 12.0, Some(roles::ink(dark, 0.08)))).into()
}

/// 1163:18155: type tag, name, location (path or URL), then the chat and its date. The name opens
/// the item; the chat cell opens its chat.
fn table<'a>(items: &[&'a Artifact], filter: Filter, dark: bool) -> Element<'a, Outer> {
    let th = |label: &str| text(caption(label)).size(10).font(mono()).color(roles::ink(dark, 0.45));
    let location = match filter { Filter::Files => tr("Path"), Filter::Links => "URL", _ => tr("Location") };
    let mut rows = column![row![
        Space::new().width(56),
        container(th(tr("Name"))).width(FillPortion(30)),
        container(th(location)).width(FillPortion(38)),
        container(th(tr("Chat"))).width(FillPortion(32)),
    ].spacing(8).padding([8, 6])];
    for item in items {
        let link = item.kind == Kind::Link;
        let tag = container(text(type_badge(item)).size(9).font(mono()).color(roles::ink(dark, 0.7))).padding([2, 6])
            .style(move |_| crate::ui::panel(roles::ink(dark, 0.07), 3.0, None));
        let name = if link { slug_title(&item.value) } else { item.label.clone() };
        let place = if link { host_path_label(&item.value) } else { path_label(&item.value, 28) };
        let open = button(text(short(&name, 44)).size(13).color(roles::ink(dark, 0.95))).padding(0).style(bare)
            .on_press(Outer::Portal(Msg::OpenItem(item.id.clone())));
        let chat = button(column![
            text(short(&item.session_title, 30)).size(13).color(roles::ink(dark, 0.85)),
            text(day_time(item.timestamp)).size(11).color(roles::ink(dark, 0.45)),
        ].spacing(1)).padding(0).style(bare).on_press(Outer::Portal(Msg::OpenChat(item.id.clone())));
        rows = rows.push(hairline(dark)).push(row![
            container(tag).width(56),
            container(open).width(FillPortion(30)),
            container(text(place).size(12).font(mono()).color(roles::ink(dark, 0.55)).wrapping(text::Wrapping::None)).width(FillPortion(38)).clip(true),
            container(chat).width(FillPortion(32)),
        ].spacing(8).padding([8, 6]).align_y(Alignment::Center));
    }
    table_card(rows.into(), dark)
}

/// "1–24 of 161 images ‹ 1 2 3 … 7 ›" (1163:18242).
fn pager<'a>(filter: Filter, page: usize, size: usize, total: usize, dark: bool) -> Element<'a, Outer> {
    let pages = total.div_ceil(size).max(1);
    let start = if total == 0 { 0 } else { (page - 1) * size + 1 };
    let range = crate::tr_format!("{start}–{} of {total} {}", "第 {start}–{} 项，共 {total} {}", "第 {start}–{} 項，共 {total} {}", (page * size).min(total), noun(filter));
    let mut line = row![Space::new().width(Fill), container(text(range).size(11).font(mono()).color(roles::ink(dark, 0.45))).padding(Padding { right: 12.0, ..Padding::ZERO })]
        .spacing(4).align_y(Alignment::Center);
    if pages > 1 {
        let step = |glyph: &'static str, target: Option<usize>| -> Element<'a, Outer> {
            button(container(icon(glyph, 11, roles::ink(dark, 0.75))).center_x(24).center_y(24)).padding(0)
                .on_press_maybe(target.map(|page| Outer::Portal(Msg::Page(page)))).style(ghost(dark)).into()
        };
        line = line.push(step("chevron-left", (page > 1).then(|| page - 1)));
        for entry in pagination_items(page, pages) {
            line = line.push(match entry {
                None => Element::from(text("…").size(11).font(mono()).color(roles::ink(dark, 0.45))),
                Some(number) => {
                    let current = number == page;
                    button(container(text(number.to_string()).size(11).font(mono())).center_x(Length::Shrink).center_y(24).padding([0, 7]))
                        .padding(0).on_press(Outer::Portal(Msg::Page(number)))
                        .style(move |theme, status| { let mut style = ghost(dark)(theme, status); if current { style.background = Some(roles::ink(dark, 0.08).into()); style.text_color = roles::ink(dark, 1.0); } style })
                        .into()
                }
            });
        }
        line = line.push(step("chevron-right", (page < pages).then(|| page + 1)));
    }
    line.into()
}

// ── The image on the stage and over the window ──

/// The open image at its fit or zoom; a click enlarges it to the full-window view.
fn picture<'a>(a: &Artifacts, item: &Artifact, zoom: Option<f32>, width: f32, dark: bool, enlarge: bool) -> Element<'a, Outer> {
    let missing = || -> Element<'a, Outer> { container(text(tr("Image unavailable")).size(13).color(roles::ink(dark, 0.5))).center_x(Fill).center_y(Fill).into() };
    let Some((id, Some(result))) = &a.portal.full else { return Space::new().width(Fill).height(Fill).into() };
    if *id != item.id { return Space::new().width(Fill).height(Fill).into(); }
    let Ok(picture) = result else { return missing() };
    // The button takes the stage's whole area; left to shrink, it would give a filling image none.
    let open = |content: Element<'a, Outer>, size: Length| -> Element<'a, Outer> {
        let face = button(content).width(size).height(size).padding(0).style(bare);
        if enlarge { face.on_press(Outer::Portal(Msg::Enlarge)).into() } else { face.into() }
    };
    match zoom {
        None => open(image(picture.handle.clone()).width(Fill).height(Fill).content_fit(ContentFit::ScaleDown).into(), Fill),
        Some(zoom) => {
            let shown = (width * zoom).max(1.0);
            let height = picture.height as f32 * shown / picture.width.max(1) as f32;
            let both = scrollable::Direction::Both { vertical: scrollable::Scrollbar::default(), horizontal: scrollable::Scrollbar::default() };
            scrollable(open(image(picture.handle.clone()).width(shown).height(height).into(), Length::Shrink)).direction(both).width(Fill).height(Fill).into()
        }
    }
}

/// 1170:8636 "Image preview": the image on the stage with zoom, its chat / created / path, the
/// actions, and a filmstrip of its neighbours.
fn preview<'a>(a: &'a Artifacts, dark: bool, images: &[&'a Artifact], index: usize, width: f32) -> Element<'a, Outer> {
    let item = images[index];
    let back = button(row![icon("chevron-left", 11, roles::ink(dark, 0.8)), text(a.filter.label()).size(12)].spacing(4).align_y(Alignment::Center))
        .padding([5, 10]).on_press(Outer::Portal(Msg::Back)).style(secondary(dark));
    let head = row![
        back,
        column![
            text(short(&item.label, 60)).size(15).font(semibold()).color(roles::ink(dark, 1.0)),
            text(crate::tr_format!("{} of {}", "{} / {}", "{} / {}", index + 1, images.len())).size(11).font(mono()).color(roles::ink(dark, 0.45)),
        ].spacing(2).width(Fill),
        icon_button("chevron-left", tr("Previous image"), (index > 0).then(|| Msg::Show(index - 1)), dark, 32.0),
        icon_button("chevron-right", tr("Next image"), (index + 1 < images.len()).then(|| Msg::Show(index + 1)), dark, 32.0),
    ].spacing(16).align_y(Alignment::Center);
    let zoom_label = a.portal.zoom.map_or_else(|| tr("Fit").to_owned(), |zoom| format!("{}%", (zoom * 100.0).round()));
    let zoom = container(row![
        button(container(icon("zoom-out", 13, roles::ink(dark, 0.8))).center_x(26).center_y(26)).padding(0).on_press(Outer::Portal(Msg::Zoom(-1))).style(ghost(dark)),
        button(text(zoom_label).size(11).font(mono())).padding([5, 8]).on_press(Outer::Portal(Msg::Fit)).style(ghost(dark)),
        button(container(icon("zoom-in", 13, roles::ink(dark, 0.8))).center_x(26).center_y(26)).padding(0).on_press(Outer::Portal(Msg::Zoom(1))).style(ghost(dark)),
    ].spacing(2).align_y(Alignment::Center)).padding(3)
        .style(move |_| crate::ui::panel(roles::stage(dark), 8.0, Some(roles::ink(dark, 0.1))));
    let stage = container(stack![
        picture(a, item, a.portal.zoom, width - 24.0, dark, true),
        container(zoom).width(Fill).height(Fill).align_right(Fill).align_bottom(Fill),
    ]).width(Fill).height(416).padding(12)
        .style(move |_| crate::ui::panel(roles::ink(dark, 0.03), 12.0, Some(roles::ink(dark, 0.06))));
    let meta = |label: &str, value: String| column![
        text(caption(label)).size(10).font(mono()).color(roles::ink(dark, 0.45)),
        text(value).size(13).color(roles::ink(dark, 0.9)).wrapping(text::Wrapping::None),
    ].spacing(3);
    let path = if item.value.starts_with("data:") { type_tag(item) } else { path_label(&item.value, 40) };
    let details = row![
        meta(tr("Chat"), short(&item.session_title, 32)),
        meta(tr("Created"), date_time(item.timestamp)),
        container(meta(tr("Path"), path)).width(Fill),
    ].spacing(28).width(Fill);
    let actions = row![
        icon_button("copy", tr("Copy path"), Some(Msg::Copy(item.id.clone())), dark, 32.0),
        icon_button("desktop-download", tr("Download"), Some(Msg::Download(item.id.clone())), dark, 32.0),
        button(text(tr("Open chat")).size(13)).padding([7, 14]).on_press(Outer::Portal(Msg::OpenChat(item.id.clone()))).style(primary),
    ].spacing(6).align_y(Alignment::Center);
    let first = index.saturating_sub(FILMSTRIP_REACH);
    let mut strip = row![].spacing(8);
    for (offset, entry) in images[first..(index + FILMSTRIP_REACH + 1).min(images.len())].iter().enumerate() {
        let current = first + offset == index;
        let brand = crate::shell_art::accent().fill();
        strip = strip.push(button(thumb(a, entry, 56, 56.0, dark)).padding(2).on_press(Outer::Portal(Msg::Show(first + offset)))
            .style(move |_, _| button::Style { border: Border { color: if current { brand } else { Color::TRANSPARENT }, width: 2.0, radius: 10.0.into() }, ..Default::default() }));
    }
    scrollable(column![head, stage, row![details, actions].spacing(16).align_y(Alignment::Center), strip].spacing(16)
        .padding(Padding { top: 18.0, bottom: 24.0, ..Padding::ZERO })).height(Fill).into()
}

/// 1192:8764 "Image open": the image over the whole window with its name and source, Open chat,
/// Download, previous / next and "1 of 161".
pub(super) fn lightbox(a: &Artifacts) -> Option<Element<'_, Outer>> {
    if !a.portal.lightbox { return None; }
    let images = lists(a).0;
    let index = preview_index(a, &images)?;
    let item = images[index];
    let dark = true;
    let source = crate::tr_format!("{} · From “{}” · {}", "{} · 来自“{}” · {}", "{} · 來自「{}」 · {}", type_badge(item), short(&item.session_title, 40), day_time(item.timestamp));
    let head = row![
        column![text(short(&item.label, 60)).size(15).font(semibold()).color(roles::ink(dark, 1.0)), text(source).size(12).color(roles::ink(dark, 0.6))].spacing(2).width(Fill),
        button(row![icon("comment", 13, Color::WHITE), text(tr("Open chat")).size(12)].spacing(6).align_y(Alignment::Center)).padding([6, 12])
            .on_press(Outer::Portal(Msg::OpenChat(item.id.clone()))).style(primary),
        button(row![icon("desktop-download", 13, roles::ink(dark, 0.85)), text(tr("Download")).size(12)].spacing(6).align_y(Alignment::Center)).padding([6, 12])
            .on_press(Outer::Portal(Msg::Download(item.id.clone()))).style(secondary(dark)),
        icon_button("close", tr("Close"), Some(Msg::CloseLightbox), dark, 30.0),
    ].spacing(8).align_y(Alignment::Center);
    let body = row![
        icon_button("chevron-left", tr("Previous image"), (index > 0).then(|| Msg::Show(index - 1)), dark, 36.0),
        container(picture(a, item, None, 0.0, dark, false)).width(Fill).height(Fill),
        icon_button("chevron-right", tr("Next image"), (index + 1 < images.len()).then(|| Msg::Show(index + 1)), dark, 36.0),
    ].spacing(16).align_y(Alignment::Center).height(Fill);
    let foot = container(text(crate::tr_format!("{} of {}", "{} / {}", "{} / {}", index + 1, images.len())).size(11).font(mono()).color(roles::ink(dark, 0.6))).center_x(Fill);
    Some(container(column![head, body, foot].spacing(16)).padding(24).width(Fill).height(Fill)
        .style(|_| container::Style { background: Some(Color { a: 0.985, ..Color::from_rgb8(6, 6, 18) }.into()), ..Default::default() }).into())
}

#[cfg(test)]
mod tests;
