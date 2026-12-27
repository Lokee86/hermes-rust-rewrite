//! iced rich text has no text operation. Share only the spans actually rendered, never the source
//! Markdown, hidden reasoning or link destinations. The original widget still handles links.
use iced::{
    Element, Fill, Length, Rectangle, Renderer, Size, Theme,
    advanced::{
        Layout, Widget, layout, mouse, renderer,
        widget::{Operation, Tree},
    },
};

pub(crate) fn caption<'a, M: 'a>(
    content: Element<'a, M>,
    kind: Option<&'static str>,
    text: impl FnOnce() -> String,
) -> Element<'a, M> {
    if !super::native::reading() {
        return content;
    }
    iced::widget::stack![
        content,
        Element::new(Caption(kind.map(iced::advanced::widget::Id::new), text()))
    ]
    .into()
}

struct Caption(Option<iced::advanced::widget::Id>, String);

impl<M> Widget<M, Theme, Renderer> for Caption {
    fn size(&self) -> Size<Length> {
        Size::new(Fill, Fill)
    }

    fn layout(&mut self, _: &mut Tree, _: &Renderer, limits: &layout::Limits) -> layout::Node {
        layout::atomic(limits, Fill, Fill)
    }

    fn draw(
        &self,
        _: &Tree,
        _: &mut Renderer,
        _: &Theme,
        _: &renderer::Style,
        _: Layout<'_>,
        _: mouse::Cursor,
        _: &Rectangle,
    ) {
    }

    fn operate(&mut self, _: &mut Tree, layout: Layout<'_>, _: &Renderer, op: &mut dyn Operation) {
        op.text(self.0.as_ref(), layout.bounds(), &self.1);
    }
}
