//! iced rich text has no text operation. Share only the spans actually rendered, never the source
//! Markdown, hidden reasoning or link destinations. The original widget still handles links.
use iced::{
    Element, Event, Length, Rectangle, Renderer, Size, Theme, Vector,
    advanced::{
        Clipboard, Layout, Shell, Widget, layout, mouse, overlay, renderer,
        widget::{Operation, Tree, tree},
    },
};

pub(crate) struct Reply {
    key: u64,
    next: std::cell::Cell<usize>,
}

impl Reply {
    pub(crate) fn new(chat: Option<&str>, turn: usize, entry: usize) -> Self {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        (chat, turn, entry).hash(&mut hasher);
        Self {
            key: hasher.finish(),
            next: std::cell::Cell::new(0),
        }
    }

    pub(crate) fn caption<'a, M: 'a>(
        &self,
        content: Element<'a, M>,
        kind: Option<&'static str>,
        text: impl FnOnce() -> String,
    ) -> Element<'a, M> {
        if !super::native::reading() {
            return content;
        }
        let id = kind.map(iced::advanced::widget::Id::new);
        let value = text();
        let block = self.next.get();
        self.next.set(block + 1);
        let key = super::surface::Block(self.key, block);
        Element::new(Annotated(content, move |op: &mut dyn Operation, bounds| {
            let mut identity = key;
            op.custom(None, bounds, &mut identity);
            op.text(id.as_ref(), bounds, &value);
        }))
    }
}

// Capture the current fields before visiting the inputs. No draft is copied
// into a delayed query or during a normal draw, focus change or scroll.
pub(crate) fn fields<'a, M: 'a>(
    content: Element<'a, M>,
    values: impl Fn() -> (f32, super::Fields) + 'a,
) -> Element<'a, M> {
    use super::surface::Capture;
    Element::new(Annotated(content, move |op: &mut dyn Operation, bounds| {
        if !super::native::reading() {
            return;
        }
        let mut request = Capture::Ask;
        op.custom(None, bounds, &mut request);
        if matches!(request, Capture::Requested) {
            let (scale, fields) = values();
            op.custom(None, bounds, &mut Capture::Ready(scale, fields));
        }
    }))
}

// Share the widget's tree and draw directly into its existing layer. A stack
// adds a clip layer per paragraph, invalidating the software renderer's
// damage tracking as replies grow. Only operation traversal needs metadata.
struct Annotated<'a, M, F>(Element<'a, M>, F);

impl<M, F: Fn(&mut dyn Operation, Rectangle)> Widget<M, Theme, Renderer> for Annotated<'_, M, F> {
    fn tag(&self) -> tree::Tag {
        self.0.as_widget().tag()
    }

    fn state(&self) -> tree::State {
        self.0.as_widget().state()
    }

    fn children(&self) -> Vec<Tree> {
        self.0.as_widget().children()
    }

    fn diff(&self, tree: &mut Tree) {
        self.0.as_widget().diff(tree);
    }

    fn size(&self) -> Size<Length> {
        self.0.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.0.as_widget().size_hint()
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.0.as_widget_mut().layout(tree, renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &Renderer,
        op: &mut dyn Operation,
    ) {
        (self.1)(op, layout.bounds());
        self.0.as_widget_mut().operate(tree, layout, renderer, op);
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
        self.0
            .as_widget()
            .draw(tree, renderer, theme, style, layout, cursor, viewport);
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, M>,
        viewport: &Rectangle,
    ) {
        self.0.as_widget_mut().update(
            tree, event, layout, cursor, renderer, clipboard, shell, viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &Renderer,
    ) -> mouse::Interaction {
        self.0
            .as_widget()
            .mouse_interaction(tree, layout, cursor, viewport, renderer)
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<overlay::Element<'a, M, Theme, Renderer>> {
        self.0
            .as_widget_mut()
            .overlay(tree, layout, renderer, viewport, translation)
    }
}

#[cfg(test)]
#[test]
fn annotations_preserve_paint_pointer_clicks_and_tooltips() {
    use iced::advanced::renderer::Headless;
    use iced::widget::{button, text, tooltip};
    use iced_runtime::{
        UserInterface,
        user_interface::{Cache, State},
    };
    let render = |annotated: bool, hover: bool| {
        let mut renderer = iced::futures::executor::block_on(Renderer::new(
            crate::appearance::UI_FONT,
            16.into(),
            Some("tiny-skia"),
        ))
        .unwrap();
        let inner: Element<'_, ()> = tooltip(
            button(text("Open")).on_press(()),
            text("Destination"),
            tooltip::Position::Right,
        )
        .into();
        let mut content = if annotated {
            Element::new(Annotated(inner, |_: &mut dyn Operation, _: Rectangle| {}))
        } else {
            inner
        };
        let viewport = Rectangle::with_size(Size::new(300., 90.));
        let cursor = if hover {
            mouse::Cursor::Available(iced::Point::new(10., 12.))
        } else {
            mouse::Cursor::Unavailable
        };
        // A screenshot can precede iced's overlay pass. Check that the hovered
        // widget actually offers a tooltip before exercising the normal UI.
        let mut tree = Tree::new(&content);
        let widget = content.as_widget_mut();
        let node = widget.layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, viewport.size()),
        );
        let layout = Layout::new(&node);
        widget.update(
            &mut tree,
            &Event::Mouse(mouse::Event::CursorMoved {
                position: iced::Point::new(10., 12.),
            }),
            layout,
            cursor,
            &renderer,
            &mut iced_core::clipboard::Null,
            &mut Shell::new(&mut Vec::new()),
            &viewport,
        );
        assert_eq!(
            widget
                .overlay(&mut tree, layout, &renderer, &viewport, Vector::ZERO)
                .is_some(),
            hover
        );

        let mut ui = UserInterface::build(content, viewport.size(), Cache::new(), &mut renderer);
        let mut messages = Vec::new();
        let events = [
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)),
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)),
        ];
        let (state, _) = ui.update(
            &events,
            cursor,
            &mut renderer,
            &mut iced_core::clipboard::Null,
            &mut messages,
        );
        if hover {
            assert_eq!(messages, [()]);
            assert!(matches!(
                state,
                State::Updated {
                    mouse_interaction: mouse::Interaction::Pointer,
                    ..
                }
            ));
        }
        ui.draw(
            &mut renderer,
            &Theme::Dark,
            &renderer::Style::default(),
            cursor,
        );
        renderer.screenshot(Size::new(300, 90), 1., iced::Color::BLACK)
    };
    for hover in [false, true] {
        assert!(render(true, hover) == render(false, hover));
    }
}

#[cfg(test)]
#[test]
fn each_caption_in_a_reply_has_its_own_stable_position() {
    crate::interaction_tests::isolated_ui_test(|| {
        super::native::simulate_reader();
        let reply = Reply::new(Some("chat"), 1, 2);
        for index in 0..3 {
            let _: Element<'_, ()> =
                reply.caption(iced::widget::Space::new().into(), None, String::new);
            assert_eq!(reply.next.get(), index + 1);
        }
    });
}
