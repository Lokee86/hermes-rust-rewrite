//! Mouse selection for a single rendered transcript block. Keep the existing text widgets
//! in charge of drawing, link clicks and accessibility operations.
use iced::{
    Color, Element, Event, Font, Length, Pixels, Point, Rectangle, Renderer, Size, Theme,
    advanced::{
        Clipboard, Layout, Renderer as _, Shell, Widget,
        graphics::text::{Paragraph, cosmic_text::Cursor},
        layout, renderer, text,
        text::{Paragraph as _, Renderer as _},
        widget::{Operation, Tree, tree},
    },
    keyboard, mouse,
    widget::{self, markdown},
};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub(super) enum Action {
    Copy(String),
    Link(markdown::Uri),
}

type Span = text::Span<'static, markdown::Uri>;

pub(super) fn plain<'a>(content: widget::Text<'a>) -> Element<'a, Action> {
    Element::new(Selectable {
        child: content.into(),
        rich: None,
    })
}

pub(super) fn rich<'a>(
    spans: Arc<[Span]>,
    size: Pixels,
    font: Option<Font>,
) -> Element<'a, Action> {
    let mut child = widget::rich_text(spans.clone())
        .size(size)
        .on_link_click(Action::Link);
    if let Some(face) = font {
        child = child.font(face);
    }
    Element::new(Selectable {
        child: child.into(),
        rich: Some((spans, size, font)),
    })
}

pub(super) fn heading<'a>(
    settings: markdown::Settings,
    level: &markdown::HeadingLevel,
    content: &markdown::Text,
    index: usize,
) -> Element<'a, Action> {
    use markdown::HeadingLevel::*;
    let size = match level {
        H1 => settings.h1_size,
        H2 => settings.h2_size,
        H3 => settings.h3_size,
        H4 => settings.h4_size,
        H5 => settings.h5_size,
        H6 => settings.h6_size,
    };
    let top = if index > 0 {
        settings.text_size.0 / 2.0
    } else {
        0.0
    };
    widget::container(rich(content.spans(settings.style), size, None))
        .padding(iced::Padding {
            top,
            ..Default::default()
        })
        .into()
}

pub(super) fn code<'a>(
    settings: markdown::Settings,
    lines: &[markdown::Text],
) -> Element<'a, Action> {
    use widget::scrollable::{Direction, Scrollbar};
    let mut spans = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        if i > 0 {
            spans.push(Span::new("\n"));
        }
        spans.extend(line.spans(settings.style).iter().cloned());
    }
    let size = settings.code_size;
    let source = rich(spans.into(), size, Some(settings.style.code_block_font));
    let body = widget::scrollable(widget::container(source).padding(size)).direction(
        Direction::Horizontal(
            Scrollbar::default()
                .width(size / 2)
                .scroller_width(size / 2),
        ),
    );
    widget::container(body)
        .width(Length::Fill)
        .padding(size / 4)
        .class(<Theme as markdown::Catalog>::code_block())
        .into()
}

struct Selectable<'a> {
    child: Element<'a, Action>,
    rich: Option<(Arc<[Span]>, Pixels, Option<Font>)>,
}

#[derive(Default)]
struct State {
    bounds: Size,
    selection: Option<Selection>,
}

struct Selection {
    paragraph: Paragraph,
    start: Cursor,
    end: Cursor,
    held: bool,
}

impl Selection {
    fn begin(paragraph: Paragraph, point: Point) -> Option<Self> {
        let start = paragraph.buffer().hit(point.x, point.y)?;
        Some(Self {
            paragraph,
            start,
            end: start,
            held: true,
        })
    }

    fn range(&self) -> Option<(Cursor, Cursor)> {
        let (a, b) = (self.start.min(self.end), self.start.max(self.end));
        ((a.line, a.index) != (b.line, b.index)).then_some((a, b))
    }

    fn selected(&self) -> Option<String> {
        let (a, b) = self.range()?;
        let lines = &self.paragraph.buffer().lines;
        let mut result = String::new();
        for index in a.line..=b.line {
            let text = lines.get(index)?.text();
            let start = if index == a.line { a.index } else { 0 };
            let end = if index == b.line { b.index } else { text.len() };
            if index != a.line {
                result.push('\n');
            }
            result.push_str(text.get(start..end)?);
        }
        Some(result)
    }

    fn highlights(
        &self,
        origin: Point,
        clip: Rectangle,
    ) -> impl Iterator<Item = renderer::Quad> + '_ {
        self.range().into_iter().flat_map(move |(start, end)| {
            self.paragraph
                .buffer()
                .layout_runs()
                .filter_map(move |run| {
                    let (x, width) = run.highlight(start, end)?;
                    let bounds = Rectangle {
                        x: origin.x + x,
                        y: origin.y + run.line_top,
                        width,
                        height: run.line_height,
                    }
                    .intersection(&clip)?;
                    Some(renderer::Quad {
                        bounds,
                        ..Default::default()
                    })
                })
        })
    }
}

impl Selectable<'_> {
    fn paragraph(&self, child: &Tree, renderer: &Renderer, bounds: Size) -> Paragraph {
        let Some((spans, size, font)) = &self.rich else {
            return child
                .state
                .downcast_ref::<text::paragraph::Plain<Paragraph>>()
                .raw()
                .clone();
        };
        // Rich text keeps its paragraph private. Shape the same spans at the original
        // constraints only for the active block, never for every row on the screen.
        Paragraph::with_spans(text::Text {
            content: spans.as_ref(),
            bounds,
            size: *size,
            font: font.unwrap_or_else(|| renderer.default_font()),
            line_height: Default::default(),
            align_x: text::Alignment::Default,
            align_y: iced::alignment::Vertical::Top,
            shaping: text::Shaping::Advanced,
            wrapping: Default::default(),
        })
    }

    fn pointer(
        &self,
        state: &mut State,
        child: &Tree,
        event: mouse::Event,
        bounds: Rectangle,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        shell: &mut Shell<'_, Action>,
    ) -> mouse::Cursor {
        match event {
            mouse::Event::ButtonPressed(mouse::Button::Left) => {
                let old = state.selection.take();
                state.selection = cursor.position_in(bounds).and_then(|point| {
                    Selection::begin(self.paragraph(child, renderer, state.bounds), point)
                });
                if old.is_some() {
                    shell.request_redraw();
                }
            }
            mouse::Event::CursorMoved { .. }
            | mouse::Event::ButtonReleased(mouse::Button::Left) => {
                if let Some(active) = state.selection.as_mut().filter(|active| active.held) {
                    if let Some(point) = cursor.position_from(bounds.position())
                        && let Some(end) = active.paragraph.buffer().hit(point.x, point.y)
                    {
                        active.end = end;
                    }
                    shell.request_redraw();
                    if matches!(event, mouse::Event::ButtonReleased(_)) {
                        active.held = false;
                        if active.range().is_none() {
                            state.selection = None;
                        } else {
                            // Let the link widget release its press without activating a dragged link.
                            shell.capture_event();
                            return mouse::Cursor::Unavailable;
                        }
                    }
                }
            }
            _ => {}
        }
        cursor
    }
}

impl Widget<Action, Theme, Renderer> for Selectable<'_> {
    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }
    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }
    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.child)]
    }
    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.child));
    }
    fn size(&self) -> Size<Length> {
        self.child.as_widget().size()
    }
    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let node = self
            .child
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        let state = tree.state.downcast_mut::<State>();
        state.bounds = limits.max();
        if let Some(active) = &mut state.selection {
            let next = self.paragraph(&tree.children[0], renderer, state.bounds);
            // A virtualized row may now belong to a different message.
            if next.buffer().lines.iter().map(|l| l.text()).eq(active
                .paragraph
                .buffer()
                .lines
                .iter()
                .map(|l| l.text()))
            {
                active.paragraph = next;
            } else {
                state.selection = None;
            }
        }
        node
    }
    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        operation: &mut dyn Operation,
    ) {
        self.child
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
    }
    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Action>,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<State>();
        let mut pass = cursor;
        match event {
            Event::Mouse(mouse) => {
                pass = self.pointer(
                    state,
                    &tree.children[0],
                    *mouse,
                    layout.bounds(),
                    cursor,
                    renderer,
                    shell,
                )
            }
            Event::Keyboard(keyboard::Event::KeyPressed { key, modifiers, .. })
                if modifiers.command()
                    && !modifiers.alt()
                    && !modifiers.shift()
                    && matches!(key.as_ref(), keyboard::Key::Character("c"))
                    && !shell.is_event_captured() =>
            {
                if let Some(value) = state.selection.as_ref().and_then(Selection::selected) {
                    shell.publish(Action::Copy(value));
                    shell.capture_event();
                }
            }
            Event::Window(iced::window::Event::Unfocused)
            | Event::Touch(iced::touch::Event::FingerPressed { .. }) => {
                if state.selection.take().is_some() {
                    shell.request_redraw();
                }
            }
            _ => {}
        }
        self.child.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            pass,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }
    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        theme: &Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.child.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
        if let Some(active) = &tree.state.downcast_ref::<State>().selection
            && let Some(clip) = layout.bounds().intersection(viewport)
        {
            let color = Color {
                a: 0.32,
                ..theme.palette().primary
            };
            for quad in active.highlights(layout.position(), clip) {
                renderer.fill_quad(quad, color);
            }
        }
    }
    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        let child = self.child.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        );
        if child == mouse::Interaction::None && cursor.is_over(layout.bounds()) {
            mouse::Interaction::Text
        } else {
            child
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::{
        advanced::{clipboard, renderer::Headless},
        keyboard::{
            Key, Location, Modifiers,
            key::{Code, Physical},
        },
    };

    fn test_renderer() -> Renderer {
        iced::futures::executor::block_on(Renderer::new(
            crate::appearance::UI_FONT,
            14.into(),
            Some("tiny-skia"),
        ))
        .unwrap()
    }

    fn key_event(key: &str, modifiers: Modifiers) -> Event {
        Event::Keyboard(keyboard::Event::KeyPressed {
            key: Key::Character(key.into()),
            modified_key: Key::Character(key.into()),
            physical_key: Physical::Code(Code::KeyC),
            location: Location::Standard,
            modifiers,
            text: None,
            repeat: false,
        })
    }

    fn exercise(content: Element<'static, Action>, reverse: bool) -> Vec<Action> {
        let mut renderer = test_renderer();
        let mut ui = iced_runtime::UserInterface::build(
            content,
            Size::new(640.0, 220.0),
            Default::default(),
            &mut renderer,
        );
        let mut messages = Vec::new();
        let left = Point::new(1.0, 6.0);
        let right = Point::new(43.0, 6.0);
        let (a, b) = if reverse {
            (right, left)
        } else {
            (left, right)
        };
        let mut send = |event: Event, point: Point| {
            let before = messages.len();
            let _ = ui.update(
                &[event],
                mouse::Cursor::Available(point),
                &mut renderer,
                &mut clipboard::Null,
                &mut messages,
            );
            messages.len() - before
        };
        send(
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            a,
        );
        send(Event::Mouse(mouse::Event::CursorMoved { position: b }), b);
        send(
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            b,
        );
        assert_eq!(send(key_event("x", Modifiers::COMMAND), b), 0);
        for modifiers in [
            Modifiers::empty(),
            Modifiers::COMMAND | Modifiers::SHIFT,
            Modifiers::COMMAND | Modifiers::ALT,
        ] {
            assert_eq!(send(key_event("c", modifiers), b), 0, "{modifiers:?}");
        }
        assert_eq!(send(key_event("c", Modifiers::COMMAND), b), 1);
        send(
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Point::new(550.0, 90.0),
        );
        assert_eq!(send(key_event("c", Modifiers::COMMAND), b), 0);
        messages
    }

    #[test]
    fn dragging_text_in_either_direction_copies_only_the_visible_substring() {
        let value = "select part of this message";
        for reverse in [true, false] {
            let user = plain(widget::text(value).font(Font::MONOSPACE).size(16));
            let link = Span::new(value).link("https://example.org");
            let reply = rich(vec![link].into(), 16.into(), Some(Font::MONOSPACE));
            for element in [user, reply] {
                let messages = exercise(element, reverse);
                let [Action::Copy(part)] = messages.as_slice() else {
                    panic!("expected one copy, no link activation and no stale selection");
                };
                assert!(!part.is_empty() && part.len() < value.len() && value.starts_with(part));
            }
        }
    }

    #[test]
    fn backwards_multiline_selection_uses_utf8_byte_boundaries() {
        let paragraph = Paragraph::with_text(text::Text {
            content: "xαβ\n🙂y",
            bounds: Size::new(320.0, 150.0),
            size: 16.into(),
            line_height: Default::default(),
            font: Font::MONOSPACE,
            align_x: text::Alignment::Default,
            align_y: iced::alignment::Vertical::Top,
            shaping: text::Shaping::Advanced,
            wrapping: Default::default(),
        });
        let mut selection = Selection {
            paragraph,
            start: Cursor::new(1, 4),
            end: Cursor::new(0, 1),
            held: false,
        };
        assert_eq!(selection.selected().as_deref(), Some("αβ\n🙂"));
        let clip = Rectangle::with_size(Size::new(480.0, 250.0));
        let origin = Point::new(30.0, 20.0);
        let local: Vec<_> = selection
            .highlights(Point::ORIGIN, clip)
            .map(|quad| quad.bounds)
            .collect();
        let shifted: Vec<_> = selection
            .highlights(origin, clip)
            .map(|quad| quad.bounds)
            .collect();
        assert_eq!(local.len(), 2);
        assert!(local[0].x > 0.0 && local[1].y > 0.0);
        assert_eq!(shifted.len(), 2);
        for (rect, moved) in local.iter().zip(&shifted) {
            assert_eq!(moved.x, rect.x + origin.x);
            assert_eq!(moved.y, rect.y + origin.y);
        }
        let sliver = Rectangle {
            width: 1.0,
            height: 1.0,
            ..shifted[0]
        };
        assert_eq!(
            selection
                .highlights(origin, sliver)
                .map(|quad| quad.bounds)
                .collect::<Vec<_>>(),
            [sliver]
        );
        selection.end = selection.start;
        assert!(selection.selected().is_none());
        assert!(selection.highlights(origin, clip).next().is_none());
    }

    #[test]
    fn text_cursor_only_over_plain_text_and_links_keep_their_pointer() {
        use iced_runtime::user_interface::State::Updated;
        let mut renderer = test_renderer();
        let link = Span::new("click").link("https://example.org");
        for (element, expected) in [
            (plain(widget::text("click")), mouse::Interaction::Text),
            (
                rich(vec![link].into(), 16.into(), None),
                mouse::Interaction::Pointer,
            ),
        ] {
            let mut ui = iced_runtime::UserInterface::build(
                element,
                Size::new(640.0, 220.0),
                Default::default(),
                &mut renderer,
            );
            for (position, want) in [
                (Point::new(5.0, 6.0), expected),
                (Point::new(550.0, 90.0), mouse::Interaction::None),
            ] {
                let (state, _) = ui.update(
                    &[Event::Mouse(mouse::Event::CursorMoved { position })],
                    mouse::Cursor::Available(position),
                    &mut renderer,
                    &mut clipboard::Null,
                    &mut Vec::new(),
                );
                let Updated {
                    mouse_interaction, ..
                } = state
                else {
                    panic!("unexpected rebuild")
                };
                assert_eq!(mouse_interaction, want);
            }
        }
    }

    #[test]
    fn markdown_keeps_heading_offsets_and_code_line_breaks() {
        let renderer = test_renderer();
        let mut settings = markdown::Settings::with_text_size(16, Theme::Light);
        settings.code_size = 16.into();
        let mut blocks = markdown::parse("# Title\n\n~~~\none\ntwo\n~~~\n");
        let Some(markdown::Item::Heading(level, title)) = blocks.next() else {
            panic!("heading")
        };
        let Some(markdown::Item::CodeBlock { lines, .. }) = blocks.next() else {
            panic!("code")
        };
        let layout = |mut element: Element<'_, Action>| {
            let mut tree = Tree::new(&element);
            element.as_widget_mut().layout(
                &mut tree,
                &renderer,
                &layout::Limits::new(Size::ZERO, Size::new(640.0, 220.0)),
            )
        };
        for (index, offset) in [(0, 0.0), (1, 8.0)] {
            let node = layout(heading(settings, &level, &title, index));
            assert_eq!(node.children()[0].bounds().y, offset);
        }
        assert_eq!(lines.len(), 2);
        let both = layout(code(settings, &lines));
        let one = layout(code(settings, &lines[..1]));
        assert_eq!(both.children()[0].bounds().x, 4.0);
        assert_eq!(both.children()[0].bounds().y, 4.0);
        let height = layout(rich(
            vec![Span::new("one")].into(),
            settings.code_size,
            Some(settings.style.code_block_font),
        ))
        .bounds()
        .height;
        assert!((one.bounds().height - 40.0 - height).abs() < 0.01);
        assert!((both.bounds().height - one.bounds().height - height).abs() < 0.01);
    }

    #[test]
    fn drawing_a_selection_changes_only_the_dragged_region_and_blur_clears_it() {
        let mut renderer = test_renderer();
        let mut ui = iced_runtime::UserInterface::build(
            plain(
                widget::text("copy only the first part")
                    .font(Font::MONOSPACE)
                    .size(16),
            ),
            Size::new(320.0, 48.0),
            Default::default(),
            &mut renderer,
        );
        let mut frame = |events: &[Event], point| {
            let _ = ui.update(
                events,
                mouse::Cursor::Available(point),
                &mut renderer,
                &mut clipboard::Null,
                &mut Vec::new(),
            );
            ui.draw(
                &mut renderer,
                &Theme::Light,
                &renderer::Style::default(),
                mouse::Cursor::Unavailable,
            );
            renderer.screenshot(Size::new(320, 48), 1.0, Color::WHITE)
        };
        let left = Point::new(1.0, 6.0);
        let right = Point::new(43.0, 6.0);
        let before = frame(&[], left);
        assert!(before.chunks_exact(4).any(|pixel| pixel != [255; 4]));
        frame(
            &[Event::Mouse(mouse::Event::ButtonPressed(
                mouse::Button::Left,
            ))],
            left,
        );
        let after = frame(
            &[
                Event::Mouse(mouse::Event::CursorMoved { position: right }),
                Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
            ],
            right,
        );
        assert!(before != after);
        // The translucent selection must leave the glyphs readable.
        let selected = after
            .chunks_exact(320 * 4)
            .take(18)
            .flat_map(|row| row[..25 * 4].chunks_exact(4));
        assert!(selected.clone().any(|pixel| pixel[0] < 160));
        assert!(
            selected
                .clone()
                .any(|pixel| pixel[0] > 160 && pixel[0] < 255)
        );
        for (a, b) in before
            .chunks_exact(320 * 4)
            .zip(after.chunks_exact(320 * 4))
        {
            assert!(a[64 * 4..] == b[64 * 4..]);
        }
        assert!(frame(&[Event::Window(iced::window::Event::Unfocused)], right) == before);
    }

    #[test]
    fn reusing_a_row_replaces_plain_text_state_with_link_state() {
        let plain = plain(widget::text("before"));
        let rich = rich(
            vec![Span::new("after").link("https://example.org")].into(),
            16.into(),
            None,
        );
        let mut tree = Tree::new(&plain);
        let old = tree.children[0].tag;
        tree.diff(&rich);
        assert!(tree.children[0].tag != old);
        assert!(tree.children[0].tag == Tree::new(&rich).children[0].tag);
    }
}
