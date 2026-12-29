//! Star map (app/starmap): a top-down map of what Mercury has learned for this
//! profile — skills as stars clustered by category around the core, linked by
//! their related skills, with freeform memories listed beside it. Hover to
//! read a star, click to inspect it; share codes export or load a map.
use crate::i18n::tr;
use super::{Mercury, Message, ui};
use crate::appearance::text;
use mercury_engine::starmap::{Graph, Node};
use iced::{Alignment, Color, Element, Fill, Point, Rectangle, Renderer, Task, Theme, Vector, mouse,
    widget::{Space, button, canvas, column, container, row, scrollable, text_input}};

#[derive(Debug, Clone)]
pub(super) enum Action { Refresh, Select(Option<String>), CopyShare, ShareInput(String), LoadShare, Mine, OpenCapabilities }

#[derive(Default)]
pub(super) struct State { graph: Graph, revision: u64, imported: bool, selected: Option<String>, share: String, error: Option<String> }

impl State {
    fn replace_graph(&mut self, graph: Graph) {
        self.graph = graph;
        self.revision = self.revision.wrapping_add(1);
    }

    fn load_share(&mut self) {
        use base64::Engine;
        let share = self.share.trim();
        let code = share.strip_prefix("mercury-starmap:").or_else(|| share.strip_prefix("hermes-starmap:")).unwrap_or(share);
        match base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(code).ok().and_then(|b| serde_json::from_slice::<Graph>(&b).ok()) {
            Some(graph) if graph.nodes.len() <= 20_000 => { self.replace_graph(graph); self.imported = true; self.selected = None; self.share.clear(); self.error = None; }
            _ => self.error = Some(tr("That is not a star map share code.").into()),
        }
    }

    fn map(&self, dark: bool) -> Map<'_> {
        Map { graph: &self.graph, revision: self.revision, selected: self.selected.as_deref(), dark }
    }
}

#[cfg(test)]
impl Mercury { pub(super) fn starmap_first(&self) -> Option<String> { self.starmap.graph.nodes.first().map(|n| n.id.clone()) } }

pub(super) fn update(app: &mut Mercury, action: Action) -> Task<Message> {
    use base64::Engine;
    let root = app.library.as_ref().map(|l| l.root().to_owned());
    let state = &mut app.starmap;
    match action {
        Action::Refresh | Action::Mine => { if let Some(root) = &root { state.replace_graph(mercury_engine::starmap::graph(root)); } state.imported = false; state.error = None; }
        Action::Select(id) => state.selected = id,
        Action::CopyShare => { let code = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(&state.graph).unwrap_or_default()); return iced::clipboard::write(format!("mercury-starmap:{code}")); }
        Action::ShareInput(v) => state.share = v,
        Action::LoadShare => state.load_share(),
        Action::OpenCapabilities => return app.update(Message::Navigate(super::Screen::Tools)),
    }
    Task::none()
}

fn hue(name: &str) -> Color {
    let h = name.bytes().fold(2166136261u32, |a, b| (a ^ b as u32).wrapping_mul(16777619)) % 360;
    let (h, s, l) = (h as f32 / 60.0, 0.62, 0.62);
    let c = (1.0 - (2.0 * l - 1.0f32).abs()) * s; let x = c * (1.0 - (h % 2.0 - 1.0).abs()); let m = l - c / 2.0;
    let (r, g, b) = match h as u32 { 0 => (c, x, 0.0), 1 => (x, c, 0.0), 2 => (0.0, c, x), 3 => (0.0, x, c), 4 => (x, 0.0, c), _ => (c, 0.0, x) };
    Color::from_rgb(r + m, g + m, b + m)
}

/// Star positions inside `bounds`: clusters on a ring, stars on a golden-angle spiral per cluster.
fn layout(graph: &Graph, bounds: Rectangle) -> Vec<(Point, usize)> {
    let center = Point::new(bounds.width / 2.0, bounds.height / 2.0);
    let ring = bounds.width.min(bounds.height) * 0.33;
    let clusters: Vec<&str> = graph.clusters.iter().map(|c| c.0.as_str()).collect();
    let mut counts = vec![0usize; clusters.len()];
    graph.nodes.iter().map(|node| {
        let ci = clusters.iter().position(|c| *c == node.category).unwrap_or(0);
        let angle = ci as f32 / clusters.len().max(1) as f32 * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
        let size = graph.clusters.get(ci).map_or(1, |c| c.1) as f32;
        let k = counts[ci] as f32; counts[ci] += 1;
        let spread = (ring * 0.32).min(14.0 + size.sqrt() * 9.0);
        let r = spread * (k / size.max(1.0)).sqrt();
        let a = k * 2.399_963;
        (Point::new(center.x + ring * angle.cos() + r * a.cos(), center.y + ring * angle.sin() + r * a.sin()), ci)
    }).collect()
}

struct Map<'a> { graph: &'a Graph, revision: u64, selected: Option<&'a str>, dark: bool }
#[derive(Default)]
struct Hover { revision: u64, index: Option<usize> }

impl Map<'_> {
    fn edge_indices(&self, a: &str, b: &str) -> Option<(usize, usize)> {
        let index = |id: &str| self.graph.nodes.iter().position(|node| node.id == id);
        Some((index(a)?, index(b)?))
    }

    fn hovered(&self, state: &Hover) -> Option<usize> {
        // Canvas retains its state when a shared map replaces the one being drawn.
        // An index from that map must not select a node in its replacement.
        (state.revision == self.revision).then_some(state.index).flatten()
    }
}

/// An edge is highlighted when the hovered or selected node is one of its ends.
/// The core's name, centred under it.
fn core_label(center: Point, color: Color) -> canvas::Text {
    canvas::Text { content: "Mercury".into(), position: center + Vector::new(0.0, 12.0), color, size: 11.0.into(),
        align_x: iced::advanced::text::Alignment::Center, ..Default::default() }
}

/// Centered 10px labels need about 7px per display column and a 6px gutter.
fn cluster_label_x(label: &str, x: f32, width: f32) -> f32 {
    let half = unicode_width::UnicodeWidthStr::width(label) as f32 * 3.5 + 6.0;
    let margin = half.min(width / 2.0);
    x.clamp(margin, width - margin)
}

fn edge_lit(focus: Option<&str>, a: &str, b: &str) -> bool {
    focus.is_some_and(|f| f == a || f == b)
}

impl canvas::Program<Message> for Map<'_> {
    type State = Hover;
    fn update(&self, state: &mut Hover, event: &canvas::Event, bounds: Rectangle, cursor: mouse::Cursor) -> Option<canvas::Action<Message>> {
        let positions = layout(self.graph, bounds);
        let nearest = cursor.position_in(bounds).and_then(|p| positions.iter().enumerate()
            .map(|(i, (q, _))| (i, (q.x - p.x).hypot(q.y - p.y))).filter(|(_, d)| *d < 9.0).min_by(|a, b| a.1.total_cmp(&b.1)).map(|(i, _)| i));
        match event {
            canvas::Event::Mouse(mouse::Event::CursorMoved { .. }) if nearest != state.index || state.revision != self.revision => { state.index = nearest; state.revision = self.revision; Some(canvas::Action::request_redraw()) }
            canvas::Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) if cursor.is_over(bounds) =>
                Some(canvas::Action::publish(Message::Starmap(Action::Select(nearest.map(|i| self.graph.nodes[i].id.clone())))).and_capture()),
            _ => None,
        }
    }
    fn draw(&self, state: &Hover, renderer: &Renderer, _theme: &Theme, bounds: Rectangle, _cursor: mouse::Cursor) -> Vec<canvas::Geometry> {
        let p = ui::palette(self.dark);
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        let positions = layout(self.graph, bounds);
        let center = Point::new(bounds.width / 2.0, bounds.height / 2.0);
        let ring = bounds.width.min(bounds.height) * 0.33;
        // Time-axis rings and the core.
        for f in [0.5f32, 1.0, 1.5] {
            frame.stroke(&canvas::Path::circle(center, ring * f), canvas::Stroke::default().with_color(p.ink(0.07)).with_width(1.0));
        }
        frame.fill(&canvas::Path::circle(center, 7.0), p.accent);
        frame.fill_text(core_label(center, p.muted));
        let hovered = self.hovered(state);
        let focus = hovered.map(|i| self.graph.nodes[i].id.as_str()).or(self.selected);
        for (a, b) in &self.graph.edges {
            let Some((i, j)) = self.edge_indices(a, b) else { continue };
            let lit = edge_lit(focus, a, b);
            frame.stroke(&canvas::Path::line(positions[i].0, positions[j].0), canvas::Stroke::default().with_width(if lit { 1.4 } else { 0.8 })
                .with_color(Color { a: if lit { 0.7 } else { 0.16 }, ..p.accent }));
        }
        for (ci, (name, count)) in self.graph.clusters.iter().enumerate() {
            let angle = ci as f32 / self.graph.clusters.len().max(1) as f32 * std::f32::consts::TAU - std::f32::consts::FRAC_PI_2;
            let mut at = center + Vector::new((ring * 1.38) * angle.cos(), (ring * 1.38) * angle.sin());
            let label = format!("{} · {count}", name.to_uppercase());
            at.x = cluster_label_x(&label, at.x, frame.width());
            frame.fill_text(canvas::Text { content: label, position: at, color: hue(name), size: 10.0.into(),
                align_x: iced::advanced::text::Alignment::Center, align_y: iced::alignment::Vertical::Center, ..Default::default() });
        }
        for (i, (point, ci)) in positions.iter().enumerate() {
            let node = &self.graph.nodes[i];
            let color = hue(&self.graph.clusters.get(*ci).map_or(String::new(), |c| c.0.clone()));
            let active = focus == Some(node.id.as_str());
            if active { frame.fill(&canvas::Path::circle(*point, 8.0), Color { a: 0.25, ..color }); }
            frame.fill(&canvas::Path::circle(*point, if active { 4.5 } else { 3.0 }), color);
        }
        if let Some(i) = hovered {
            let (point, _) = positions[i];
            frame.fill_text(canvas::Text { content: self.graph.nodes[i].label.clone(), position: point + Vector::new(9.0, -6.0), color: p.foreground, size: 12.0.into(), ..Default::default() });
        }
        vec![frame.into_geometry()]
    }
    fn mouse_interaction(&self, state: &Hover, _bounds: Rectangle, _cursor: mouse::Cursor) -> mouse::Interaction {
        if self.hovered(state).is_some() { mouse::Interaction::Pointer } else { mouse::Interaction::default() }
    }
}

pub(super) fn view(app: &Mercury) -> Element<'_, Message> {
    let state = &app.starmap; let p = ui::palette(app.dark);
    let act = Message::Starmap;
    let g = &state.graph;
    let mut header = row![text(crate::tr_format!("{} skills · {} categories · {} related links · {} memories", "{} 项技能 · {} 个类别 · {} 条关联 · {} 条记忆", "{} 項技能 · {} 個類別 · {} 個關聯 · {} 筆記憶", g.nodes.len(), g.clusters.len(), g.edges.len(), g.memory.len())).size(12).color(p.muted).width(Fill)].spacing(8).align_y(Alignment::Center);
    if state.imported { header = header.push(button(text(tr("Back to my map")).size(11)).style(ui::quiet_button).on_press(act(Action::Mine))); }
    header = header.push(button(text(tr("Copy share code")).size(11)).style(ui::quiet_button).on_press(act(Action::CopyShare)))
        .push(crate::wayland::ime_input(text_input(tr("Paste a share code…"), &state.share).on_input(move |v| act(Action::ShareInput(v))).on_submit(act(Action::LoadShare)).size(12).padding([4, 8]).width(200)));
    let map: Element<'_, Message> = if g.nodes.is_empty() {
        container(column![ui::icon("sparkle", 22, p.muted), text(tr("Nothing learned yet")).size(14), text(tr("Enable or install skills to fill in your map.")).size(12).color(p.muted)].spacing(6).align_x(Alignment::Center)).center(Fill).into()
    } else { canvas(state.map(app.dark)).width(Fill).height(Fill).into() };
    let mut side = column![].spacing(10).width(300);
    if let Some(node) = state.selected.as_ref().and_then(|id| g.nodes.iter().find(|n| &n.id == id)) {
        side = side.push(detail(node, g, app.dark));
    }
    side = side.push(text(tr("MEMORY")).size(11).font(ui::medium()).color(p.muted));
    if g.memory.is_empty() { side = side.push(text(tr("No saved memories yet.")).size(12).color(p.muted)); }
    for card in &g.memory {
        side = side.push(container(column![text(if card.source == "profile" { tr("About you") } else { tr("Memory") }).size(10).color(p.muted), text(card.text.clone()).size(12)].spacing(3))
            .padding(10).width(Fill).style(move |_| ui::panel(p.card, 6.0, Some(p.border))));
    }
    let mut body = column![header].spacing(10).padding([8, 24]);
    if let Some(e) = &state.error { body = body.push(text(e.clone()).size(12).color(Color::from_rgb8(0xd1, 0x43, 0x43))); }
    body.push(row![container(map).width(Fill).height(Fill).style(move |_| ui::panel(p.ink(0.02), 8.0, Some(p.border))), scrollable(side).height(Fill)].spacing(16).height(Fill)).height(Fill).into()
}

fn detail<'a>(node: &'a Node, graph: &'a Graph, dark: bool) -> Element<'a, Message> {
    let p = ui::palette(dark);
    let links: Vec<&str> = graph.edges.iter().filter_map(|(a, b)| if a == &node.id { Some(b) } else if b == &node.id { Some(a) } else { None })
        .filter_map(|id| graph.nodes.iter().find(|n| &n.id == id).map(|n| n.label.as_str())).collect();
    let mut col = column![
        row![container(Space::new().width(8).height(8)).style(move |_| ui::panel(hue(&node.category), 4.0, None)), text(node.label.clone()).size(15).font(ui::medium())].spacing(8).align_y(Alignment::Center),
        text(crate::tr_format!("Skill · {}", "技能 · {}", "技能 · {}", node.category)).size(11).color(p.muted),
    ].spacing(6);
    if !node.description.is_empty() { col = col.push(text(node.description.clone()).size(12)); }
    if !links.is_empty() { col = col.push(text(crate::tr_format!("Related: {}", "关联：{}", "關聯：{}", links.join(", "))).size(11).color(p.muted)); }
    col = col.push(row![button(text(tr("Open in Capabilities")).size(11)).style(ui::quiet_button).on_press(Message::Starmap(Action::OpenCapabilities)), Space::new().width(Fill),
        button(text(tr("Close")).size(11)).style(ui::quiet_button).on_press(Message::Starmap(Action::Select(None)))]);
    container(col).padding(12).width(Fill).style(move |_| ui::panel(p.card, 8.0, Some(Color { a: 0.4, ..p.accent }))).into()
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_core_label_is_centred_under_the_core() {
        let label = super::core_label(super::Point::new(100.0, 50.0), super::Color::WHITE);
        assert!(matches!(label.align_x, iced::advanced::text::Alignment::Center));
        assert_eq!((label.position.x, label.position.y), (100.0, 62.0));
        assert_eq!(label.content, "Mercury");
        assert_eq!(label.color, super::Color::WHITE, "the label takes the colour it is given");
        assert_eq!(label.size, iced::Pixels(11.0));
    }

    use super::*;
    use base64::Engine;
    use canvas::Program;
    use iced_core::renderer::Headless;
    use iced_core::widget::Tree;

    #[test]
    fn cluster_labels_reserve_both_columns_of_each_chinese_character() {
        assert_eq!(cluster_label_x("AB · 3", 0., 200.), 27.);
        for label in ["设置 · 3", "設定 · 3"] {
            // Eight columns take 56px. Each edge needs half that plus the gutter.
            assert_eq!(cluster_label_x(label, 0., 200.), 34.);
            assert_eq!(cluster_label_x(label, 200., 200.), 166.);
            assert_eq!(cluster_label_x(label, 80., 200.), 80.);
            assert_eq!(cluster_label_x(label, 0., 50.), 25.);
            assert_eq!(cluster_label_x(label, 50., 50.), 25.);
        }
    }

    fn graph(prefix: &str, count: usize) -> Graph {
        Graph {
            nodes: (0..count)
                .map(|i| Node {
                    id: format!("{prefix}-{i}"),
                    label: format!("{prefix} skill {i}"),
                    category: "testing".into(),
                    description: String::new(),
                })
                .collect(),
            clusters: vec![("testing".into(), count)],
            ..Default::default()
        }
    }

    #[test]
    fn an_edge_is_drawn_between_its_own_two_nodes() {
        let mut map = graph("edge", 4);
        map.edges = vec![("edge-3".into(), "edge-1".into()), ("edge-0".into(), "missing".into())];
        let view = Map { graph: &map, revision: 0, selected: None, dark: false };
        assert_eq!(view.edge_indices("edge-3", "edge-1"), Some((3, 1)), "each end is its own node, not the unrelated ones");
        assert_eq!(view.edge_indices("edge-1", "edge-3"), Some((1, 3)));
        assert_eq!(view.edge_indices("edge-0", "missing"), None, "an edge to a node not in the map is not drawn");
    }

    fn load_share(state: &mut State, graph: &Graph) {
        let code = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(graph).unwrap());
        state.share = format!("mercury-starmap:{code}");
        state.load_share();
        assert!(state.imported);
        assert!(state.error.is_none());
        assert_eq!(&state.graph, graph);
    }

    fn hover(state: &State, tree: &mut Tree, index: usize, bounds: Rectangle) {
        let local = layout(&state.graph, bounds)[index].0;
        let position = local + Vector::new(bounds.x, bounds.y);
        let cursor = mouse::Cursor::Available(position);
        let map = state.map(false);
        assert!(
            map.update(
                tree.state.downcast_mut::<Hover>(),
                &canvas::Event::Mouse(mouse::Event::CursorMoved { position }),
                bounds,
                cursor,
            )
            .is_some()
        );
        assert_eq!(map.hovered(tree.state.downcast_ref()), Some(index));
        assert_eq!(
            map.mouse_interaction(tree.state.downcast_ref(), bounds, cursor),
            mouse::Interaction::Pointer
        );
    }

    async fn replace_hovered_share(count: usize) {
        let bounds = Rectangle::new(Point::new(24.0, 48.0), iced::Size::new(800.0, 600.0));
        let mut state = State::default();
        load_share(&mut state, &graph("old", 3));
        let mut tree = {
            let element: Element<'_, Message> = canvas(state.map(false)).into();
            Tree::new(element.as_widget())
        };
        hover(&state, &mut tree, 2, bounds);

        load_share(&mut state, &graph("new", count));
        let element: Element<'_, Message> = canvas(state.map(false)).into();
        tree.diff(element.as_widget());
        let retained = tree.state.downcast_ref::<Hover>();
        assert_eq!(
            retained.index,
            Some(2),
            "the canvas tree keeps the previous hover state"
        );
        let map = state.map(false);
        let renderer =
            <Renderer as Headless>::new(iced::Font::DEFAULT, 16.into(), Some("tiny-skia"))
                .await
                .expect("software renderer");
        assert!(
            !map.draw(
                retained,
                &renderer,
                &Theme::Light,
                bounds,
                mouse::Cursor::Unavailable
            )
            .is_empty()
        );
        assert_eq!(
            map.hovered(retained),
            None,
            "the replacement must not reuse the old node index"
        );
        assert_eq!(
            map.mouse_interaction(retained, bounds, mouse::Cursor::Unavailable),
            mouse::Interaction::default()
        );
        hover(&state, &mut tree, 0, bounds);
    }

    #[test]
    fn edges_join_the_named_nodes_and_skip_missing_endpoints() {
        let mut state = State::default();
        state.replace_graph(graph("skill", 3));
        let map = state.map(false);
        assert_eq!(map.edge_indices("skill-2", "skill-0"), Some((2, 0)));
        assert_eq!(map.edge_indices("missing", "skill-1"), None);
        assert_eq!(map.edge_indices("skill-1", "missing"), None);
    }

    #[test]
    fn edges_light_up_only_around_the_focused_node() {
        assert!(edge_lit(Some("a"), "a", "b"));
        assert!(edge_lit(Some("b"), "a", "b"));
        assert!(!edge_lit(Some("c"), "a", "b"));
        assert!(!edge_lit(None, "a", "b"));
    }

    #[test]
    fn legacy_shares_still_open() {
        let expected = graph("legacy", 2);
        let code = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(serde_json::to_vec(&expected).unwrap());
        let mut state = State { share: format!("hermes-starmap:{code}"), ..Default::default() };
        state.load_share();
        assert_eq!(state.graph, expected);
    }

    #[test]
    fn oversized_shares_are_refused_and_keep_the_current_map() {
        let mut state = State::default();
        load_share(&mut state, &graph("kept", 2));
        let code = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&graph("huge", 20_001)).unwrap());
        state.share = format!("mercury-starmap:{code}");
        state.load_share();
        assert!(state.error.is_some());
        assert_eq!(state.graph, graph("kept", 2));
    }

    #[test]
    fn the_map_redraws_only_when_the_hovered_node_or_map_changes() {
        let bounds = Rectangle::new(Point::ORIGIN, iced::Size::new(800.0, 600.0));
        let mut state = State::default();
        load_share(&mut state, &graph("first", 3));
        let position = layout(&state.graph, bounds)[1].0;
        let event = canvas::Event::Mouse(mouse::Event::CursorMoved { position });
        let cursor = mouse::Cursor::Available(position);
        let mut hover = Hover::default();
        assert!(state.map(false).update(&mut hover, &event, bounds, cursor).is_some());
        assert!(state.map(false).update(&mut hover, &event, bounds, cursor).is_none(), "the same node needs no redraw");
        state.replace_graph(graph("first", 3));
        assert!(state.map(false).update(&mut hover, &event, bounds, cursor).is_some(), "a new map redraws its hover");
    }

    #[tokio::test]
    async fn loading_a_smaller_share_ignores_the_previous_high_hover_index() {
        replace_hovered_share(1).await;
    }

    #[tokio::test]
    async fn loading_an_equal_sized_share_does_not_hover_an_unrelated_node() {
        replace_hovered_share(3).await;
    }
}
