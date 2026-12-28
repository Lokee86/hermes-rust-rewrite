//! One read-only pass over the same widgets, clipping and focus state that iced displays.
use super::native::{present, revision};
use accesskit::{Live, Node, NodeId, Rect, Role, TreeId, TreeInfo, TreeUpdate};
use iced::{
    Point, Rectangle, Vector,
    advanced::widget::{
        Id, Operation,
        operation::{Focusable, Outcome, Scrollable},
    },
    window,
};

pub(crate) const MAIN: &str = "mercury-reader-main";
pub(crate) const FRONT: &str = "mercury-reader-dialog";
pub(crate) const STATUS: &str = "mercury-reader-status";
pub(crate) const OPENING: &str = "mercury-reader-opening";
pub(crate) const RECOVERY: &str = "mercury-reader-recovery";
pub(crate) const APPROVAL: &str = "mercury-reader-approval";
pub(crate) const ATTACHMENT: &str = "mercury-reader-attachment";
pub(crate) const ADDING: &str = "mercury-reader-adding";

const ROOT: NodeId = NodeId(1);
pub(crate) const HEADING: &str = "mercury-reader-heading";
pub(crate) const IMAGE: &str = "mercury-reader-image";

// A growing reply must update its existing node. Changing its identity
// on every token invalidates readers midway through a text query.
#[derive(Clone, Copy, Hash)]
pub(super) struct Block(pub u64, pub usize);

pub(super) enum Capture {
    Ask,
    Requested,
    Ready(f32, Fields),
}

pub(crate) struct Fields {
    pub revision: u64,
    pub entries: Vec<Field>,
}

pub(crate) struct Field {
    id: Id,
    label: &'static str,
    pub role: Role,
    pub value: Option<String>,
    pub description: Option<String>,
}

impl Field {
    pub fn named(id: &'static str, label: &'static str) -> Self {
        Self {
            id: Id::new(id),
            label,
            role: Role::TextInput,
            value: None,
            description: None,
        }
    }
}

#[derive(Clone, Copy, Default)]
struct View {
    main: bool,
    clip: Option<Rectangle>,
    scroll: Vector,
}

impl View {
    fn visible(self, mut bounds: Rectangle) -> Option<Rectangle> {
        bounds.x -= self.scroll.x;
        bounds.y -= self.scroll.y;
        self.clip?.intersection(&bounds)
    }
}

enum InputLabel {
    Text(usize),
    Shared(NodeId),
}

pub(crate) struct Read {
    window: window::Id,
    scale: f32,
    origin: Point,
    connection: u64,
    fields: Option<Fields>,
    root: Option<Rectangle>,
    view: View,
    next: Option<View>,
    announce: Option<&'static str>,
    next_live: Option<&'static str>,
    block: Option<Block>,
    dialog: bool,
    anonymous: usize,
    preceding_label: Option<InputLabel>,
    used: std::collections::HashSet<NodeId>,
    nodes: Vec<(NodeId, Node)>,
    focus: NodeId,
}

fn marker(id: Option<&Id>, name: &'static str) -> bool {
    id == Some(&Id::new(name))
}

impl Read {
    pub(crate) fn new(
        window: window::Id,
        scale: f32,
        origin: Point,
        fields: Option<Fields>,
    ) -> Self {
        Self {
            window,
            scale,
            origin,
            connection: super::native::connection(),
            fields,
            root: None,
            view: View::default(),
            next: None,
            announce: None,
            next_live: None,
            block: None,
            dialog: false,
            anonymous: 0,
            preceding_label: None,
            used: Default::default(),
            nodes: Vec::new(),
            focus: ROOT,
        }
    }

    fn rect(&self, bounds: Rectangle) -> Rect {
        let px = |v| f64::from(v * self.scale);
        Rect::new(
            px(bounds.x),
            px(bounds.y),
            px(bounds.x + bounds.width),
            px(bounds.y + bounds.height),
        )
    }

    pub(crate) fn tree(&self) -> Option<TreeUpdate> {
        if self.fields.as_ref()?.revision != revision() {
            return None;
        }
        let mut root = Node::new(Role::Window);
        root.set_label("Mercury");
        root.set_bounds(self.rect(self.root?));
        root.set_children(self.nodes.iter().map(|(id, _)| *id).collect::<Vec<_>>());
        let mut nodes = vec![(ROOT, root)];
        for (id, node) in &self.nodes {
            let mut output = node.clone();
            if matches!(node.role(), Role::TextInput | Role::MultilineTextInput)
                && let Some(value) = node.value()
            {
                let runs = super::text::append(*id, value, &mut nodes);
                // AT-SPI has no text interface without runs. In that case only,
                // give it the same visible, unmasked value as a non-live description.
                #[cfg(target_os = "linux")]
                if runs.is_empty() {
                    output.set_description(value);
                }
                output.set_children(runs);
            }
            nodes.push((*id, output));
        }
        Some(TreeUpdate {
            nodes,
            tree: Some(TreeInfo::new(ROOT)),
            tree_id: TreeId::ROOT,
            focus: self.focus,
        })
    }

    // Preserve unchanged labels when a banner is inserted. Separate modal layers,
    // disambiguate identical siblings, and reserve low IDs for known inputs.
    fn unique_id(&mut self, role: Role, key: impl std::hash::Hash) -> NodeId {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        (self.dialog, role as u8, key).hash(&mut hasher);
        const LABEL_BIT: u64 = 1 << 63;
        let mut id = NodeId(hasher.finish() | LABEL_BIT);
        loop {
            if self.used.insert(id) {
                return id;
            }
            // The only successor outside the label range is zero after u64::MAX.
            id.0 = id.0.wrapping_add(1).max(LABEL_BIT);
        }
    }

    fn push(&mut self, mut node: Node, bounds: Rectangle, key: impl std::hash::Hash) {
        let id = self.unique_id(node.role(), key);
        node.set_bounds(self.rect(bounds));
        self.nodes.push((id, node));
    }

    // Key an input's label by the field, even when another label has the
    // same text. Changing or removing the neighbour must not break the link.
    fn input_label(
        &mut self,
        source: InputLabel,
        key: (Option<&Id>, Option<usize>),
    ) -> Option<NodeId> {
        let label = match source {
            InputLabel::Text(index) => {
                self.used.remove(&self.nodes[index].0);
                let label = self.unique_id(Role::Label, ("field-label", key));
                self.nodes[index].0 = label;
                label
            }
            InputLabel::Shared(label) if key.0.is_none() => label,
            InputLabel::Shared(_) => return None,
        };
        if key.0.is_none() {
            // One label can introduce a group of anonymous ID boxes.
            self.preceding_label = Some(InputLabel::Shared(label));
        }
        Some(label)
    }
}

impl Operation for Read {
    fn custom(&mut self, _: Option<&Id>, _: Rectangle, state: &mut dyn std::any::Any) {
        if let Some(block) = state.downcast_ref::<Block>() {
            self.block = Some(*block);
            return;
        }
        if !self.view.main || self.fields.is_some() || !super::native::connected(self.connection) {
            return;
        }
        if let Some(request) = state.downcast_mut::<Capture>()
            && let Capture::Ready(scale, fields) = std::mem::replace(request, Capture::Requested)
        {
            self.scale *= scale;
            self.fields = Some(fields);
        }
    }

    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation)) {
        let previous = self.view;
        let previous_live = self.announce;
        let live = self.next_live.take();
        if live.is_some() {
            self.announce = live;
        }
        if let Some(next) = self.next.take() {
            self.view = next;
        }
        operate(self);
        self.view = previous;
        if live.is_some() && self.announce.is_some() {
            // Only an empty region can leave the parent's announcement pending.
            self.announce = previous_live;
        }
    }

    fn container(&mut self, id: Option<&Id>, bounds: Rectangle) {
        if marker(id, MAIN) {
            self.root = Some(bounds);
            self.next = Some(View {
                main: true,
                clip: Some(bounds),
                ..Default::default()
            });
        } else if self.view.clip.is_some() && marker(id, FRONT) {
            self.nodes.clear();
            self.focus = ROOT;
            // A covered layer must not change the identity of the top dialog.
            self.dialog = true;
            self.used.clear();
            self.anonymous = 0;
            self.preceding_label = None;
            self.next_live = Some(FRONT);
        } else if self.view.clip.is_some() && id.is_some() {
            self.next_live = [STATUS, RECOVERY, OPENING, APPROVAL, ATTACHMENT, ADDING]
                .into_iter()
                .find(|name| marker(id, name));
        }
    }

    fn scrollable(
        &mut self,
        _: Option<&Id>,
        bounds: Rectangle,
        _: Rectangle,
        offset: Vector,
        _: &mut dyn Scrollable,
    ) {
        self.next = Some(View {
            main: self.view.main,
            clip: self.view.visible(bounds),
            // Iced passes the original child layout to operate(), unlike draw().
            scroll: self.view.scroll + offset,
        });
    }

    fn text(&mut self, id: Option<&Id>, bounds: Rectangle, text: &str) {
        let block = self.block.take();
        let label = text.trim();
        if label.is_empty()
            || label
                .chars()
                .all(|c| ('\u{e000}'..='\u{f8ff}').contains(&c))
        {
            return;
        }
        self.preceding_label = None;
        // A clipped headline consumes the live flag too. Never promote the next
        // text (e.g. command arguments) to a live announcement.
        let live = self.announce.take();
        let Some(bounds) = self.view.visible(bounds) else {
            return;
        };
        let mut node = if marker(id, HEADING) {
            Node::new(Role::Heading)
        } else if marker(id, IMAGE) {
            Node::new(Role::Image)
        } else {
            Node::new(Role::Label)
        };
        if node.role() == Role::Label {
            node.set_value(text);
        } else {
            node.set_label(label);
        }
        if let Some(region) = live {
            node.set_live(Live::Polite);
            // A banner changes its message in place. Attachments are independent
            // items, keyed by their displayed name even when a neighbour moves.
            if region != ATTACHMENT {
                self.push(node, bounds, ("live", region, id));
                return;
            }
        }
        if node.role() == Role::Label && live.is_none() {
            self.preceding_label = Some(InputLabel::Text(self.nodes.len()));
        }
        if let Some(key) = block {
            self.push(node, bounds, ("reply", key));
        } else if node.role() == Role::Label && id.is_some() {
            self.push(node, bounds, ("widget", id));
        } else {
            // Anonymous labels follow their visible text when neighbouring controls move.
            self.push(node, bounds, ("text", live, id, text));
        }
    }

    fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
        if !self.view.main {
            return;
        }
        let preceding = self.preceding_label.take();
        // Count even the clipped and unfocused neighbours. Adjacent anonymous
        // controls can share a label, but Tab must still change their identity.
        if id.is_none() {
            self.anonymous += 1;
        }
        let focused = state.is_focused();
        let bounds = self.view.visible(bounds);
        let Some(fields) = &self.fields else { return };
        if let Some(index) = fields.entries.iter().position(|f| Some(&f.id) == id) {
            if bounds.is_none() && !focused {
                return;
            }
            // Known inputs keep the same IDs when banners appear or fields scroll out of view.
            let field_id = NodeId(2 + 2 * index as u64);
            if self.nodes.iter().any(|(key, _)| *key == field_id) {
                return;
            }
            let field = &fields.entries[index];
            let mut node = Node::new(field.role);
            // AT-SPI must refuse SetTextContents. Keyboard edits still go through iced.
            node.set_read_only();
            node.set_label(field.label);
            if focused {
                self.focus = field_id;
            }
            // Scrolling a focused field away does not move keyboard focus.
            // Keep its identity, never its offscreen contents or announcements.
            let Some(bounds) = bounds else {
                node.set_hidden();
                self.nodes.push((field_id, node));
                return;
            };
            if let Some(value) = &field.value {
                node.set_value(value.as_str());
            }
            node.set_bounds(self.rect(bounds));
            if let Some(text) = &field.description {
                let detail = NodeId(field_id.0 + 1);
                let mut status = Node::new(Role::Label);
                status.set_value(text.as_str());
                status.set_live(Live::Polite);
                node.push_described_by(detail);
                self.nodes.push((detail, status));
            }
            self.nodes.push((field_id, node));
        } else {
            let key = (id, id.is_none().then_some(self.anonymous));
            // A visible label keeps its identity when only the input is clipped.
            // Clipped text never becomes a candidate in text().
            let label = preceding.and_then(|source| self.input_label(source, key));
            if focused {
                // Unknown inputs never expose their value.
                let mut node = Node::new(Role::TextInput);
                node.set_read_only();
                if let Some(label) = label {
                    node.push_labelled_by(label);
                }
                if let Some(bounds) = bounds {
                    node.set_bounds(self.rect(bounds));
                } else {
                    node.set_hidden();
                }
                self.focus = self.unique_id(node.role(), key);
                self.nodes.push((self.focus, node));
            }
        }
    }

    fn finish(&self) -> Outcome<()> {
        if let Some(fields) = &self.fields
            && let Some(tree) = self.tree()
            && super::native::current(fields.revision)
        {
            present(self.window, tree, self.origin, fields.revision);
        }
        Outcome::None
    }
}

#[cfg(test)]
#[test]
fn scrolling_clips_both_axes_before_converting_to_physical_pixels() {
    let mut read = Read::new(window::Id::unique(), 1.5, Point::ORIGIN, None);
    read.view.scroll = Vector::new(7.0, 11.0);
    read.view.clip = Some(Rectangle::new(
        Point::new(4.0, 5.0),
        iced::Size::new(20.0, 10.0),
    ));
    let bounds = Rectangle::new(Point::new(9.0, 17.0), iced::Size::new(14.0, 18.0));
    read.text(None, bounds, "scroll");
    assert_eq!(
        read.nodes[0].1.bounds(),
        Some(Rect::new(6.0, 9.0, 24.0, 22.5))
    );
    read.text(
        None,
        Rectangle::new(Point::ORIGIN, iced::Size::new(3.0, 2.0)),
        "outside",
    );
    assert_eq!(read.nodes.len(), 1);
}

#[cfg(test)]
#[test]
fn widget_labels_keep_their_identity_and_collisions_stay_in_the_label_range() {
    let bounds = Rectangle::with_size(iced::Size::new(100.0, 40.0));
    let render = |label: &str| {
        let mut read = Read::new(window::Id::unique(), 1.0, Point::ORIGIN, None);
        read.view.clip = Some(bounds);
        let id = Id::new("named-label");
        read.text(Some(&id), bounds, label);
        read.text(Some(&id), bounds, label);
        read.text(None, bounds, label);
        read.nodes.iter().map(|(id, _)| id.0).collect::<Vec<_>>()
    };
    let first = render("first");
    let second = render("second");
    assert_eq!(first[..2], second[..2]);
    assert_ne!(first[2], second[2]);
    assert_eq!(first[1], first[0] + 1);
    assert!(first.iter().all(|id| id.leading_ones() > 0));
    let mut read = Read::new(window::Id::unique(), 1.0, Point::ORIGIN, None);
    for key in 0..64 {
        assert_ne!(read.unique_id(Role::Heading, key).0 >> 63, 0);
    }
}

#[cfg(test)]
#[test]
fn announcements_and_shared_labels_stop_at_their_own_fields() {
    let mut read = Read::new(window::Id::unique(), 1.0, Point::ORIGIN, None);
    let bounds = Rectangle::new(Point::ORIGIN, iced::Size::new(100.0, 40.0));
    read.container(Some(&Id::new(STATUS)), bounds);
    assert_eq!(read.next_live, None);
    read.view.clip = Some(bounds);
    read.announce = Some(ATTACHMENT);
    read.text(None, bounds, "report.txt");
    assert!(read.preceding_label.is_none());
    read.text(Some(&Id::new(HEADING)), bounds, "Settings");
    assert!(read.preceding_label.is_none());
    let shared = InputLabel::Shared(NodeId(42));
    assert_eq!(
        read.input_label(shared, (Some(&Id::new("name")), None)),
        None
    );
    assert_eq!(
        read.input_label(InputLabel::Shared(NodeId(42)), (None, Some(1))),
        Some(NodeId(42))
    );
}
