//! Pet gallery (agent/pet, app/pet-generate): adopt pets from the public
//! petdex gallery (https://petdex.dev/api/manifest, read-only, no account).
//! A pet is a `pet.json` plus a sprite sheet of 192×208 cells — the 9-row Codex
//! atlas or the older 8-row one — stored at `<library>/pets/<slug>/`. The
//! active pet animates in the desktop-pet window by agent state.
use crate::i18n::tr;
use super::{Mercury, Message, ui};
use crate::appearance::text;
use iced::{Alignment, Color, Element, Fill, Task, widget::{Space, button, column, container, image, row, scrollable, text_input}};
use std::path::{Path, PathBuf};

const MANIFEST: &str = "https://petdex.dev/api/manifest";
const FRAME_W: u32 = 192;
const FRAME_H: u32 = 208;
const FRAMES: u32 = 6;
const CODEX_ROWS: [&str; 9] = ["idle", "running-right", "running-left", "waving", "jumping", "failed", "waiting", "running", "review"];
const LEGACY_ROWS: [&str; 8] = ["idle", "wave", "run", "failed", "review", "jump", "extra1", "extra2"];

#[derive(Debug, Clone)]
pub(super) struct Entry { pub slug: String, pub display_name: String, pub kind: String, pub submitted_by: String, pub spritesheet_url: String, pub pet_json_url: String }

/// The manifest's pets, skipping any entry without a slug or sprite sheet (fields may be null).
fn entries(doc: &serde_json::Value) -> Vec<Entry> {
    let s = |v: &serde_json::Value, k: &str| v[k].as_str().unwrap_or_default().to_owned();
    doc["pets"].as_array().into_iter().flatten().filter_map(|v| {
        let e = Entry { slug: s(v, "slug"), display_name: s(v, "displayName"), kind: s(v, "kind"), submitted_by: s(v, "submittedBy"), spritesheet_url: s(v, "spritesheetUrl"), pet_json_url: s(v, "petJsonUrl") };
        (safe(&e.slug) && !e.spritesheet_url.is_empty()).then(|| Entry { display_name: if e.display_name.is_empty() { e.slug.clone() } else { e.display_name.clone() }, ..e })
    }).collect()
}

#[derive(Debug, Clone)]
pub(super) enum Action {
    Open, Loaded(Result<Vec<Entry>, String>), Search(String), Adopt(String), Adopted(String, Result<(), String>), Use(Option<String>), Remove(String),
    // AI generation (agent/pet/generate): describe → 4 drafts → pick → hatch.
    GenConcept(String), GenStyle(String), GenName(String), GenDraft, Drafted(u64, Result<Vec<Vec<u8>>, String>), GenPick(usize), Hatch, HatchProgress(u64, usize, usize), Hatched(u64, Result<String, String>), GenReset,
}

#[derive(Default)]
pub(super) struct State {
    manifest: Vec<Entry>, loading: bool, search: String, busy: Option<String>, error: Option<String>, notice: Option<String>,
    installed: Vec<String>, thumbs: std::collections::BTreeMap<String, (image::Handle, String)>,
    /// The active pet's decoded sheet: (slug, rgba, row names).
    sheet: Option<(String, ::image::RgbaImage, Vec<&'static str>)>,
    generated: bool,
    frames: std::collections::BTreeMap<&'static str, Vec<image::Handle>>,
    hatchery: Gen,
}
#[derive(Default)]
struct Gen { concept: String, style: String, name: String, drafts: Vec<(Vec<u8>, image::Handle)>, pick: Option<usize>, busy: Option<String>, run: u64 }

fn slugify(name: &str) -> String {
    let base: String = name.to_lowercase().chars().map(|c| if c.is_ascii_alphanumeric() { c } else { '-' }).collect();
    let base = base.split('-').filter(|s| !s.is_empty()).collect::<Vec<_>>().join("-");
    let base: String = base.chars().take(40).collect();
    format!("{}-{:06x}", if base.is_empty() { "pet" } else { &base }, chrono::Utc::now().timestamp_subsec_micros() & 0xffffff)
}

fn dir(root: &Path) -> PathBuf { root.join("pets") }
fn safe(slug: &str) -> bool { !slug.is_empty() && slug.len() <= 120 && slug.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') }
fn active(root: &Path) -> Option<String> { std::fs::read_to_string(dir(root).join("active")).ok().map(|s| s.trim().to_owned()).filter(|s| safe(s)) }
fn sheet_path(root: &Path, slug: &str) -> Option<PathBuf> {
    ["sprite.webp", "spritesheet.webp", "sprite.png", "spritesheet.png"].iter().map(|n| dir(root).join(slug).join(n)).find(|p| p.is_file())
}
fn installed(root: &Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(dir(root)).map(|d| d.flatten().filter(|e| e.path().is_dir()).filter_map(|e| e.file_name().into_string().ok()).filter(|n| safe(n) && sheet_path(root, n).is_some()).collect()).unwrap_or_default();
    out.sort(); out
}
// The on-disk slug is ASCII-only. Generated pets with Chinese names all get a
// pet-* slug, so use their display name on the card, never as a path.
fn pet_name(root: &Path, slug: &str) -> String {
    use std::io::Read;
    let path = dir(root).join(slug).join("pet.json");
    if path.symlink_metadata().is_ok_and(|m| m.is_file() && m.len() <= 256 * 1024)
        && let Ok(file) = std::fs::File::open(path)
        && let Ok(meta) = serde_json::from_reader::<_, serde_json::Value>(file.take(256 * 1024))
        && let Some(name) = meta["displayName"].as_str().map(str::trim)
        && !name.is_empty() && !name.contains(char::is_control)
    {
        return ui::short(name, 16);
    }
    slug.split('-').next().unwrap_or(slug).to_owned()
}
fn decode(path: &Path) -> Option<(::image::RgbaImage, Vec<&'static str>)> {
    let img = ::image::open(path).ok()?.to_rgba8();
    let rows = img.height() / FRAME_H;
    (img.width() >= FRAME_W && rows >= 1).then(|| (img, if rows as usize >= CODEX_ROWS.len() { CODEX_ROWS.to_vec() } else { LEGACY_ROWS.to_vec() }))
}
fn crop(sheet: &::image::RgbaImage, row: u32, col: u32, scale: f32) -> image::Handle {
    let cell = ::image::imageops::crop_imm(sheet, col * FRAME_W, row * FRAME_H, FRAME_W, FRAME_H).to_image();
    let (w, h) = (((FRAME_W as f32) * scale) as u32, ((FRAME_H as f32) * scale) as u32);
    let small = ::image::imageops::resize(&cell, w, h, ::image::imageops::FilterType::Triangle);
    image::Handle::from_rgba(w, h, small.into_raw())
}

fn populated_columns(sheet: &::image::RgbaImage, row: u32, cols: u32) -> u32 {
    (0..cols).rev().find(|&col| {
        (0..FRAME_H).any(|y| (0..FRAME_W).any(|x| sheet.get_pixel(col * FRAME_W + x, row * FRAME_H + y)[3] != 0))
    }).map_or(0, |col| col + 1)
}

impl State {
    /// Load the active pet (call when the library opens or the choice changes).
    pub fn load_active(&mut self, root: &Path) {
        self.installed = installed(root);
        self.frames.clear();
        self.sheet = active(root).and_then(|slug| { let (img, rows) = decode(&sheet_path(root, &slug)?)?; Some((slug, img, rows)) });
        self.generated = self.sheet.as_ref().and_then(|(slug, _, _)| std::fs::read(dir(root).join(slug).join("pet.json")).ok())
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .is_some_and(|meta| meta["generated"].as_bool() == Some(true));
    }
    pub fn has_pet(&self) -> bool { self.sheet.is_some() }
    /// Frames already prepared for `state` (the pet window's tick prepares them).
    pub fn cached(&self, state: &str) -> &[image::Handle] { self.frames.get(state).map(Vec::as_slice).unwrap_or(&[]) }
    /// Frames for a Mercury pet state (idle, wave, run, failed, review, jump, waiting), cached.
    pub fn frames_for(&mut self, state: &'static str) -> &[image::Handle] {
        let Some((_, sheet, rows)) = &self.sheet else { return &[] };
        if !self.frames.contains_key(state) {
            let aliases: &[&str] = match state { "wave" => &["waving", "wave"], "jump" => &["jumping", "jump"], "run" => &["running", "run"],
                "failed" => &["failed"], "review" => &["review"], "waiting" => &["waiting"], _ => &["idle"] };
            let mut row = (aliases.iter().find_map(|a| rows.iter().position(|r| r == a)).unwrap_or(0) as u32).min(sheet.height() / FRAME_H - 1);
            let limit = |row: u32| if rows.len() == mercury_engine::petgen::ROWS.len() { mercury_engine::petgen::ROWS[row as usize].2 } else { FRAMES };
            let mut cols = (sheet.width() / FRAME_W).min(limit(row));
            if self.generated {
                // The generator can retain fewer poses, or omit an optional row.
                // Only its own padding is inferred; imported blank frames stay in the loop.
                cols = populated_columns(sheet, row, cols);
                if cols == 0 && row != 0 { row = 0; cols = populated_columns(sheet, row, (sheet.width() / FRAME_W).min(limit(row))); }
            }
            let frames = (0..cols).map(|c| crop(sheet, row, c, 0.5)).collect();
            self.frames.insert(state, frames);
        }
        self.frames.get(state).map(Vec::as_slice).unwrap_or(&[])
    }
}

async fn download(url: &str, max: usize) -> Result<Vec<u8>, String> {
    let parsed = reqwest::Url::parse(url).map_err(|_| tr("bad URL").to_owned())?;
    if parsed.scheme() != "https" { return Err(tr("pets download over HTTPS only").into()); }
    let mut response = reqwest::get(parsed).await.map_err(|e| e.to_string())?.error_for_status().map_err(|e| e.to_string())?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|e| e.to_string())? { bytes.extend_from_slice(&chunk); if bytes.len() > max { return Err(tr("download too large").into()); } }
    Ok(bytes)
}

pub(super) fn update(app: &mut Mercury, action: Action) -> Task<Message> {
    let Some(root) = app.library.as_ref().map(|l| l.root().to_owned()) else { return Task::none() };
    let state = &mut app.pets;
    match action {
        Action::Open => {
            state.installed = installed(&root);
            for slug in state.installed.clone() {
                if !state.thumbs.contains_key(&slug) && let Some((img, _)) = sheet_path(&root, &slug).and_then(|p| decode(&p)) { let name = pet_name(&root, &slug); state.thumbs.insert(slug, (crop(&img, 0, 0, 0.4), name)); }
            }
            if state.manifest.is_empty() && !state.loading {
                state.loading = true; state.error = None;
                return Task::perform(async {
                    let bytes = download(MANIFEST, 20 * 1024 * 1024).await?;
                    let doc: serde_json::Value = serde_json::from_slice(&bytes).map_err(|e| e.to_string())?;
                    Ok(entries(&doc))
                }, |r| Message::Pet(Action::Loaded(r)));
            }
        }
        Action::Loaded(result) => { state.loading = false; match result { Ok(list) => state.manifest = list, Err(e) => state.error = Some(crate::tr_format!("Could not load the pet gallery: {e}", "无法加载宠物图库：{e}", "無法載入寵物圖庫：{e}")) } }
        Action::Search(v) => state.search = v,
        Action::Adopt(slug) => {
            let Some(entry) = state.manifest.iter().find(|e| e.slug == slug).cloned() else { return Task::none() };
            if !safe(&slug) { state.error = Some(tr("That pet has an invalid name").into()); return Task::none(); }
            state.busy = Some(slug.clone()); state.error = None;
            let target = dir(&root).join(&slug);
            return Task::perform(async move {
                let sheet = download(&entry.spritesheet_url, 40 * 1024 * 1024).await?;
                let ext = if entry.spritesheet_url.ends_with(".png") { "png" } else { "webp" };
                let decoded = ::image::load_from_memory(&sheet).map_err(|_| tr("The sprite sheet could not be read").to_owned())?;
                if decoded.width() < FRAME_W || decoded.height() < FRAME_H { return Err(tr("The sprite sheet is too small").into()); }
                std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
                std::fs::write(target.join(format!("sprite.{ext}")), &sheet).map_err(|e| e.to_string())?;
                if !entry.pet_json_url.is_empty() && let Ok(meta) = download(&entry.pet_json_url, 256 * 1024).await { let _ = std::fs::write(target.join("pet.json"), meta); }
                Ok(())
            }, move |r| Message::Pet(Action::Adopted(slug.clone(), r)));
        }
        Action::Adopted(slug, result) => {
            state.busy = None;
            match result { Ok(()) => { state.notice = Some(tr("Adopted. It's now your desktop pet.").into()); return update(app, Action::Use(Some(slug))); } Err(e) => state.error = Some(e) }
        }
        Action::Use(slug) => {
            let _ = std::fs::create_dir_all(dir(&root));
            let _ = match &slug { Some(s) if safe(s) => std::fs::write(dir(&root).join("active"), s), _ => std::fs::remove_file(dir(&root).join("active")) };
            state.load_active(&root);
            let gallery = update(app, Action::Open);
            if app.overlays.pet.is_none() {
                return Task::batch([gallery, app.update(Message::Overlay(super::overlays::Action::TogglePet))]);
            }
            return gallery;
        }
        Action::GenConcept(v) => state.hatchery.concept = v,
        Action::GenStyle(v) => state.hatchery.style = v,
        Action::GenName(v) => state.hatchery.name = v.chars().take(40).collect(),
        Action::GenReset => { state.hatchery = Gen { style: state.hatchery.style.clone(), ..Gen::default() }; }
        Action::GenDraft if state.hatchery.busy.is_some() => return Task::none(),
        Action::GenDraft => {
            if state.hatchery.concept.trim().is_empty() { state.error = Some(tr("Describe your pet first.").into()); return Task::none(); }
            state.hatchery.run += 1; state.hatchery.busy = Some(tr("Drawing four looks… (about a minute)").into()); state.hatchery.drafts.clear(); state.hatchery.pick = None; state.error = None; state.notice = None;
            let (run, concept, style) = (state.hatchery.run, state.hatchery.concept.clone(), if state.hatchery.style.is_empty() { "auto".to_owned() } else { state.hatchery.style.clone() });
            return Task::perform(async move {
                let config = mercury_engine::petgen::portal_config().await.map_err(|_| tr("Sign in to Nous Portal (Settings › Accounts) to generate pets.").to_owned())?;
                mercury_engine::petgen::drafts(&config, mercury_engine::petgen::DEFAULT_MODEL, &concept, &style, 4).await.map_err(|e| format!("{e:#}"))
            }, move |r| Message::Pet(Action::Drafted(run, r)));
        }
        Action::Drafted(run, result) if run == state.hatchery.run => {
            state.hatchery.busy = None;
            match result {
                Ok(pngs) => {
                    state.hatchery.drafts = pngs.into_iter().filter_map(|png| { let img = ::image::load_from_memory(&png).ok()?.to_rgba8(); let (w, h) = img.dimensions(); Some((png, image::Handle::from_rgba(w, h, img.into_raw()))) }).collect();
                    state.hatchery.pick = (!state.hatchery.drafts.is_empty()).then_some(0);
                    if state.hatchery.name.is_empty() { state.hatchery.name = state.hatchery.concept.split_whitespace().rev().find(|w| w.len() > 2).unwrap_or(tr("Pet")).chars().take(20).collect(); }
                }
                Err(e) => state.error = Some(e),
            }
        }
        Action::GenPick(i) => state.hatchery.pick = Some(i),
        Action::Hatch => {
            let Some(base) = state.hatchery.pick.and_then(|i| state.hatchery.drafts.get(i)).map(|d| d.0.clone()) else { return Task::none() };
            state.hatchery.run += 1; state.hatchery.busy = Some(tr("Hatching… drawing the animations (a few minutes)").into()); state.error = None;
            let (run, concept, style) = (state.hatchery.run, state.hatchery.concept.clone(), if state.hatchery.style.is_empty() { "auto".to_owned() } else { state.hatchery.style.clone() });
            let display = if state.hatchery.name.trim().is_empty() { tr("Pet").to_owned() } else { state.hatchery.name.trim().to_owned() };
            let slug = slugify(&display);
            let target = dir(&root).join(&slug);
            return Task::run(iced::stream::channel(32, move |mut out: iced::futures::channel::mpsc::Sender<Message>| async move {
                use iced::futures::SinkExt;
                let (tx, rx) = async_channel::unbounded::<(usize, usize)>();
                let mut forward = out.clone();
                let relay = tokio::spawn(async move { while let Ok((d, t)) = rx.recv().await { let _ = forward.send(Message::Pet(Action::HatchProgress(run, d, t))).await; } });
                let result = async {
                    let config = mercury_engine::petgen::portal_config().await.map_err(|_| tr("Sign in to Nous Portal (Settings › Accounts) to generate pets.").to_owned())?;
                    let sheet = mercury_engine::petgen::hatch(&config, mercury_engine::petgen::DEFAULT_MODEL, &base, &concept, &style, move |d, t| { let _ = tx.try_send((d, t)); }).await.map_err(|e| format!("{e:#}"))?;
                    std::fs::create_dir_all(&target).map_err(|e| e.to_string())?;
                    sheet.save(target.join("sprite.png")).map_err(|e| e.to_string())?;
                    let meta = serde_json::json!({"id": slug, "displayName": display, "description": concept, "spritesheetPath": "sprite.png", "generated": true});
                    std::fs::write(target.join("pet.json"), serde_json::to_vec_pretty(&meta).unwrap_or_default()).map_err(|e| e.to_string())?;
                    Ok(slug.clone())
                }.await;
                relay.abort();
                let _ = out.send(Message::Pet(Action::Hatched(run, result))).await;
            }), |m| m);
        }
        Action::HatchProgress(run, d, t) if run == state.hatchery.run => state.hatchery.busy = Some(crate::tr_format!("Hatching… animation {d} of {t}", "正在孵化…正在绘制第 {d} 个动画，共 {t} 个", "正在孵化…正在繪製第 {d} 個動畫，共 {t} 個")),
        Action::Hatched(run, result) if run == state.hatchery.run => {
            state.hatchery.busy = None;
            match result {
                Ok(slug) => { state.hatchery = Gen { style: state.hatchery.style.clone(), ..Gen::default() }; state.notice = Some(tr("Your pet hatched! It's now your desktop pet.").into()); return update(app, Action::Use(Some(slug))); }
                Err(e) => state.error = Some(e),
            }
        }
        Action::Drafted(..) | Action::HatchProgress(..) | Action::Hatched(..) => {}
        Action::Remove(slug) => if safe(&slug) {
            let _ = std::fs::remove_dir_all(dir(&root).join(&slug));
            if active(&root).as_deref() == Some(slug.as_str()) { let _ = std::fs::remove_file(dir(&root).join("active")); }
            state.thumbs.remove(&slug);
            state.load_active(&root);
        },
    }
    Task::none()
}

pub(super) fn view(app: &Mercury) -> Element<'_, Message> {
    let state = &app.pets; let p = ui::palette(app.dark);
    let current = state.sheet.as_ref().map(|s| s.0.clone());
    let mut col = column![
        row![text(tr("Adopt a pet from petdex — it lives on your desktop and reacts while Mercury works.")).size(12).color(p.muted).width(Fill),
            button(text(if current.is_some() { tr("Use the egg") } else { tr("Using the egg") }).size(11)).style(ui::quiet_button).on_press_maybe(current.is_some().then(|| Message::Pet(Action::Use(None))))].align_y(Alignment::Center),
    ].spacing(12);
    if let Some(e) = &state.error { col = col.push(text(e.clone()).size(12).color(Color::from_rgb8(0xd1, 0x43, 0x43))); }
    else if let Some(n) = &state.notice { col = col.push(text(n.clone()).size(12).color(p.muted)); }
    if !state.installed.is_empty() {
        col = col.push(text(tr("YOUR PETS")).size(10).font(ui::medium()).color(p.muted));
        let mut line = row![].spacing(10);
        for slug in &state.installed {
            let chosen = current.as_deref() == Some(slug.as_str());
            let mut card = column![].spacing(4).align_x(Alignment::Center).width(110);
            let label = if let Some((thumb, name)) = state.thumbs.get(slug) {
                card = card.push(image(thumb.clone()).width(76).height(83));
                name
            } else { slug };
            card = card.push(text(label).size(11));
            card = card.push(row![button(text(if chosen { tr("In use") } else { tr("Use") }).size(10)).padding([2, 6]).on_press_maybe((!chosen).then(|| Message::Pet(Action::Use(Some(slug.clone()))))),
                button(text(tr("Remove")).size(10)).padding([2, 6]).style(ui::quiet_button).on_press(Message::Pet(Action::Remove(slug.clone())))].spacing(4));
            line = line.push(container(card).padding(8).style(move |_| ui::panel(p.card, 8.0, Some(if chosen { p.accent } else { p.border }))));
        }
        col = col.push(scrollable(line).direction(iced::widget::scrollable::Direction::Horizontal(Default::default())));
    }
    // Generate
    let hatch = &state.hatchery;
    let busy = hatch.busy.is_some();
    let mut make = column![text(tr("GENERATE A PET")).size(10).font(ui::medium()).color(p.muted),
        row![crate::wayland::ime_input(text_input(tr("Describe your pet — e.g. a sleepy fox astronaut with a red scarf"), &hatch.concept).on_input(|v| Message::Pet(Action::GenConcept(v))).on_submit_maybe((!busy).then_some(Message::Pet(Action::GenDraft))).size(13).padding([7, 10]).width(Fill)),
            iced::widget::pick_list(mercury_engine::petgen::STYLES.map(str::to_owned).to_vec(), Some(if hatch.style.is_empty() { "auto".to_owned() } else { hatch.style.clone() }), |v| Message::Pet(Action::GenStyle(v))).text_size(12).padding([6, 8]),
            button(text(tr("Draw looks")).size(12)).padding([7, 12]).on_press_maybe((!busy).then_some(Message::Pet(Action::GenDraft)))].spacing(8).align_y(Alignment::Center),
    ].spacing(8);
    if let Some(b) = &hatch.busy { make = make.push(text(b.clone()).size(12).color(p.accent)); }
    if !hatch.drafts.is_empty() {
        let mut looks = row![].spacing(10);
        for (i, (_, handle)) in hatch.drafts.iter().enumerate() {
            let chosen = hatch.pick == Some(i);
            looks = looks.push(button(image(handle.clone()).width(110).height(110)).padding(6).on_press_maybe((!busy).then_some(Message::Pet(Action::GenPick(i))))
                .style(move |_, _| button::Style { background: Some(p.card.into()), border: iced::Border { radius: 8.0.into(), width: if chosen { 2.0 } else { 1.0 }, color: if chosen { p.accent } else { p.border } }, ..Default::default() }));
        }
        make = make.push(looks).push(row![text(tr("Name")).size(12), text_input(tr("Name"), &hatch.name).on_input(|v| Message::Pet(Action::GenName(v))).size(12).padding([5, 8]).width(200), Space::new().width(Fill),
            button(text(tr("Start over")).size(11)).style(ui::quiet_button).on_press_maybe((!busy).then_some(Message::Pet(Action::GenReset))),
            button(text(tr("Hatch this one")).size(12)).padding([6, 12]).on_press_maybe((!busy && hatch.pick.is_some()).then_some(Message::Pet(Action::Hatch)))].spacing(8).align_y(Alignment::Center))
            .push(text(tr("Hatching draws nine animations with your Nous Portal account; it takes a few minutes.")).size(11).color(p.muted));
    }
    col = col.push(container(make).padding(14).width(Fill).style(move |_| ui::panel(p.card, 10.0, Some(p.border))));
    col = col.push(row![text(tr("GALLERY")).size(10).font(ui::medium()).color(p.muted), Space::new().width(Fill),
        text_input(tr("Search pets…"), &state.search).on_input(|v| Message::Pet(Action::Search(v))).size(12).padding([5, 8]).width(240)].align_y(Alignment::Center));
    if state.loading { col = col.push(text(tr("Loading the gallery…")).size(12).color(p.muted)); }
    let q = state.search.to_lowercase();
    let matches: Vec<&Entry> = state.manifest.iter().filter(|e| q.is_empty() || e.display_name.to_lowercase().contains(&q) || e.kind.to_lowercase().contains(&q)).take(60).collect();
    if !state.manifest.is_empty() { col = col.push(text(crate::tr_format!("{} pets · showing {}", "共 {} 只宠物 · 显示 {} 只", "共 {} 隻寵物 · 顯示 {} 隻", state.manifest.len(), matches.len())).size(11).color(p.muted)); }
    for chunk in matches.chunks(3) {
        let mut line = row![].spacing(10);
        for e in chunk {
            let have = state.installed.contains(&e.slug);
            let busy = state.busy.as_deref() == Some(e.slug.as_str());
            line = line.push(container(row![column![text(e.display_name.clone()).size(13), text(format!("{}{}", e.kind, if e.submitted_by.is_empty() { String::new() } else { crate::tr_format!(" · by {}", " · 作者：{}", " · 作者：{}", e.submitted_by) })).size(10).color(p.muted)].spacing(2).width(Fill),
                button(text(if have { tr("Adopted") } else if busy { tr("Adopting…") } else { tr("Adopt") }).size(11)).padding([4, 10]).on_press_maybe((!have && state.busy.is_none()).then(|| Message::Pet(Action::Adopt(e.slug.clone()))))].align_y(Alignment::Center))
                .padding(10).width(Fill).style(move |_| ui::panel(p.card, 8.0, Some(p.border))));
        }
        for _ in chunk.len()..3 { line = line.push(Space::new().width(Fill)); }
        col = col.push(line);
    }
    scrollable(container(col).padding([8, 32]).max_width(980).center_x(Fill)).height(Fill).into()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chinese_pet_names_are_kept_separate_from_ascii_directory_ids() {
        let root = tempfile::tempdir().unwrap();
        let slug = slugify("小狐狸");
        assert!(safe(&slug));
        let folder = dir(root.path()).join(&slug);
        std::fs::create_dir_all(&folder).unwrap();
        assert_eq!(pet_name(root.path(), &slug), "pet");
        for (name, expected) in [
            ("小狐狸", "小狐狸"), (" 小龍 ", "小龍"), ("  ", "pet"), ("小\n龍", "pet"),
            ("一二三四五六七八九", "一二三四五六七…"),
        ] {
            let data = serde_json::json!({"displayName": name});
            std::fs::write(folder.join("pet.json"), data.to_string()).unwrap();
            assert_eq!(pet_name(root.path(), &slug), expected);
        }
        let path = folder.join("pet.json");
        let json = r#"{"displayName":"小龍"}"#;
        let mut data = " ".repeat(256 * 1024 - json.len()) + json;
        std::fs::write(&path, &data).unwrap();
        assert_eq!(pet_name(root.path(), &slug), "小龍");
        data.push(' ');
        std::fs::write(&path, &data).unwrap();
        assert_eq!(pet_name(root.path(), &slug), "pet");
    }

    fn rgba(handle: &image::Handle) -> &[u8] {
        match handle {
            image::Handle::Rgba { pixels, .. } => pixels.as_ref(),
            _ => panic!("expected decoded animation pixels"),
        }
    }

    fn visible(handle: &image::Handle) -> bool {
        let (pixels, _) = rgba(handle).as_chunks::<4>();
        pixels.iter().any(|pixel| pixel[3] != 0)
    }

    fn row_names() -> Vec<&'static str> {
        mercury_engine::petgen::ROWS.iter().map(|&(name, _, _)| name).collect()
    }

    #[test]
    fn generated_atlas_plays_valid_frames_without_transparent_padding() {
        let pose = ::image::RgbaImage::from_pixel(80, 100, ::image::Rgba([20, 40, 200, 255]));
        let rows = mercury_engine::petgen::ROWS.iter().map(|&(_, row, count)| (row, vec![pose.clone(); count as usize])).collect::<Vec<_>>();
        let sheet = mercury_engine::petgen::compose(&rows);
        assert_eq!(sheet.dimensions(), (FRAME_W * 8, FRAME_H * 9));
        assert_eq!(sheet.get_pixel(FRAME_W * 4 + 96, FRAME_H * 3 + 100)[3], 0, "the waving row has padding after four poses");
        let mut state = State { sheet: Some(("fixture".into(), sheet, row_names())), ..Default::default() };
        for (mood, expected) in [("idle", 6), ("wave", 4), ("jump", 5), ("failed", 8), ("waiting", 6), ("run", 6), ("review", 6)] {
            let frames = state.frames_for(mood);
            assert_eq!(frames.len(), expected, "{mood}");
            assert!(frames.iter().all(visible), "{mood} must not play unused transparent cells");
        }
        assert_eq!(state.cached("wave").len(), 4);
    }

    #[test]
    fn standard_imports_preserve_blank_frames_inside_the_animation() {
        let pose = ::image::RgbaImage::from_pixel(80, 100, ::image::Rgba([20, 40, 200, 255]));
        let blank = ::image::RgbaImage::new(80, 100);
        let sheet = mercury_engine::petgen::compose(&[(3, vec![pose.clone(), blank.clone(), pose, blank])]);
        let mut state = State { sheet: Some(("import".into(), sheet, row_names())), ..Default::default() };
        assert_eq!(state.frames_for("wave").iter().map(visible).collect::<Vec<_>>(), [true, false, true, false]);
    }

    #[test]
    fn legacy_imports_keep_six_frames_and_their_original_rows() {
        let mut sheet = ::image::RgbaImage::new(FRAME_W * 9, FRAME_H * 8);
        let pose = ::image::RgbaImage::from_pixel(80, 100, ::image::Rgba([20, 40, 200, 255]));
        for col in [0, 1, 2, 3, 5] {
            ::image::imageops::overlay(&mut sheet, &pose, (col * FRAME_W) as i64, FRAME_H as i64);
        }
        let mut state = State { sheet: Some(("legacy".into(), sheet, LEGACY_ROWS.to_vec())), ..Default::default() };
        assert_eq!(state.frames_for("wave").iter().map(visible).collect::<Vec<_>>(), [true, true, true, true, false, true]);
        assert_eq!(state.frames_for("failed").len(), 6);
    }

    #[test]
    fn review_and_waiting_play_their_own_rows() {
        let pose = |shade| ::image::RgbaImage::from_pixel(80, 100, ::image::Rgba([shade, 40, 200, 255]));
        let sheet = mercury_engine::petgen::compose(&[(0, vec![pose(10)]), (6, vec![pose(120)]), (8, vec![pose(240)])]);
        let mut state = State { sheet: Some(("rows".into(), sheet, row_names())), ..Default::default() };
        let idle = rgba(&state.frames_for("idle")[0]).to_vec();
        let waiting = rgba(&state.frames_for("waiting")[0]).to_vec();
        let review = rgba(&state.frames_for("review")[0]).to_vec();
        assert_ne!(waiting, idle);
        assert_ne!(review, idle);
        assert_ne!(review, waiting);
    }

    #[test]
    fn a_short_legacy_sheet_plays_its_last_row_for_missing_moods() {
        let mut sheet = ::image::RgbaImage::new(FRAME_W, FRAME_H * 2);
        let pose = ::image::RgbaImage::from_pixel(80, 100, ::image::Rgba([20, 40, 200, 255]));
        ::image::imageops::overlay(&mut sheet, &pose, 0, FRAME_H as i64);
        let mut state = State { sheet: Some(("short".into(), sheet, LEGACY_ROWS.to_vec())), ..Default::default() };
        let review = state.frames_for("review");
        assert_eq!(review.len(), 1);
        assert!(visible(&review[0]), "review clamps to the sheet's last row");
    }

    #[test]
    fn a_narrow_generated_sheet_reads_only_the_columns_it_has() {
        let mut sheet = ::image::RgbaImage::new(FRAME_W * 2, FRAME_H * 9);
        let pose = ::image::RgbaImage::from_pixel(80, 100, ::image::Rgba([20, 40, 200, 255]));
        for (col, row) in [(0, 0), (1, 0), (0, 3), (1, 3)] {
            ::image::imageops::overlay(&mut sheet, &pose, (col * FRAME_W) as i64, (row * FRAME_H) as i64);
        }
        let mut state = State { sheet: Some(("narrow".into(), sheet, row_names())), generated: true, ..Default::default() };
        assert_eq!(state.frames_for("wave").len(), 2);
        assert_eq!(state.frames_for("review").len(), 2, "an empty row falls back to the two idle poses");
    }

    #[test]
    fn generated_padding_and_missing_rows_recover_after_loading() {
        let root = tempfile::tempdir().unwrap();
        let target = dir(root.path()).join("fixture");
        std::fs::create_dir_all(&target).unwrap();
        let pose = ::image::RgbaImage::from_pixel(80, 100, ::image::Rgba([20, 40, 200, 255]));
        let sheet = mercury_engine::petgen::compose(&[(0, vec![pose.clone()]), (3, vec![pose; 3])]);
        sheet.save(target.join("sprite.png")).unwrap();
        std::fs::write(target.join("pet.json"), r#"{"generated":true}"#).unwrap();
        std::fs::write(dir(root.path()).join("active"), "fixture").unwrap();
        let mut state = State::default();
        state.load_active(root.path());
        assert_eq!(state.frames_for("wave").len(), 3, "a retained three-pose row must not gain an empty fourth pose");
        let idle = state.frames_for("idle").to_vec();
        assert_eq!(idle.len(), 1, "the generator's single-pose idle fallback stays visible");
        let waiting = state.frames_for("waiting");
        assert_eq!(waiting.len(), 1, "an omitted optional row falls back to idle");
        assert_eq!(rgba(&waiting[0]), rgba(&idle[0]));

        std::fs::write(target.join("pet.json"), r#"{"displayName":"Imported"}"#).unwrap();
        state.load_active(root.path());
        assert_eq!(state.frames_for("wave").iter().map(visible).collect::<Vec<_>>(), [true, true, true, false]);
        assert_eq!(state.frames_for("idle").len(), 6, "imported animation lengths are not inferred from pixels");
    }

    /// Network: fetch the gallery, adopt one pet's sheet, cut its frames.
    #[tokio::test] #[ignore = "downloads the live pet gallery"]
    async fn live_adopt_a_petdex_pet() {
        let bytes = download(MANIFEST, 20 * 1024 * 1024).await.unwrap();
        let doc: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let list = entries(&doc);
        assert!(list.len() > 100);
        let entry = &list[0];
        let sheet = download(&entry.spritesheet_url, 40 * 1024 * 1024).await.unwrap();
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir(root.path()).join(&entry.slug)).unwrap();
        std::fs::write(dir(root.path()).join(&entry.slug).join("sprite.webp"), &sheet).unwrap();
        std::fs::write(dir(root.path()).join("active"), &entry.slug).unwrap();
        let mut state = State::default();
        state.load_active(root.path());
        assert!(state.has_pet(), "the sheet decodes");
        let (_, img, rows) = state.sheet.as_ref().unwrap();
        eprintln!("{}: {}x{} rows={}", entry.slug, img.width(), img.height(), rows.len());
        for mood in ["idle", "run", "waiting", "failed", "wave"] { assert!(!state.frames_for(mood).is_empty(), "{mood}"); }
    }
}

#[cfg(test)]
mod gallery_tests {
    use super::*;
    #[test]
    fn opening_the_gallery_schedules_its_load_and_enter_keeps_the_current_generation() {
        crate::interaction_tests::isolated_ui_test(|| {
            let (mut app, _boot) = Mercury::new();
            let folder = dir(app.library.as_ref().unwrap().root()).join("pet-123456");
            std::fs::create_dir_all(&folder).unwrap();
            ::image::RgbaImage::new(FRAME_W, FRAME_H).save(folder.join("sprite.png")).unwrap();
            std::fs::write(folder.join("pet.json"), r#"{"displayName":"小龍"}"#).unwrap();
            let fetch = app.update(Message::Navigate(crate::Screen::Pets));
            assert!(app.pets.loading && fetch.units() > 0);
            assert_eq!(app.pets.thumbs["pet-123456"].1, "小龍");
            app.pets.hatchery.concept = "a fox".into();
            app.pets.hatchery.busy = Some("Hatching".into());
            let run = app.pets.hatchery.run;
            let duplicate = update(&mut app, Action::GenDraft);
            assert_eq!(duplicate.units(), 0);
            assert_eq!(app.pets.hatchery.run, run);
            assert_eq!(app.pets.hatchery.busy.as_deref(), Some("Hatching"));
        });
    }
}
