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

pub(crate) struct Read {
    window: window::Id,
    scale: f32,
    origin: Point,
    fields: std::sync::Arc<Fields>,
    root: Option<Rectangle>,
    view: View,
    next: Option<View>,
    announce: Option<&'static str>,
    next_live: Option<&'static str>,
    dialog: bool,
    anonymous: usize,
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
        fields: std::sync::Arc<Fields>,
    ) -> Self {
        Self {
            window,
            scale,
            origin,
            fields,
            root: None,
            view: View::default(),
            next: None,
            announce: None,
            next_live: None,
            dialog: false,
            anonymous: 0,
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
        // Discard the entire delayed pass. The change has already queued a new one.
        if self.fields.revision != revision() {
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
                output.set_children(super::text::append(*id, value, &mut nodes));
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
    fn push(&mut self, mut node: Node, bounds: Rectangle, key: impl std::hash::Hash) -> NodeId {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hasher = DefaultHasher::new();
        (self.dialog, node.role() as u8, key).hash(&mut hasher);
        let mut id = NodeId(hasher.finish() | (1 << 63));
        while !self.used.insert(id) {
            id.0 = id.0.wrapping_add(1) | (1 << 63);
        }
        node.set_bounds(self.rect(bounds));
        self.nodes.push((id, node));
        id
    }
}

impl Operation for Read {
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
            clip: self.view.visible(bounds),
            // Iced passes the original child layout to operate(), unlike draw().
            scroll: self.view.scroll + offset,
        });
    }

    fn text(&mut self, id: Option<&Id>, bounds: Rectangle, text: &str) {
        let label = text.trim();
        if label.is_empty()
            || label
                .chars()
                .all(|c| ('\u{e000}'..='\u{f8ff}').contains(&c))
        {
            return;
        }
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
        if node.role() == Role::Label && id.is_some() {
            self.push(node, bounds, ("widget", id));
        } else {
            // Heading and image IDs are shared role markers.
            self.push(node, bounds, ("text", live, id, text));
        }
    }

    fn focusable(&mut self, id: Option<&Id>, bounds: Rectangle, state: &mut dyn Focusable) {
        // Count even the clipped and unfocused neighbours. Adjacent anonymous
        // controls can share a label, but Tab must still change their identity.
        if id.is_none() {
            self.anonymous += 1;
        }
        let Some(bounds) = self.view.visible(bounds) else {
            return;
        };
        let focused = state.is_focused();
        if let Some(index) = self.fields.entries.iter().position(|f| Some(&f.id) == id) {
            // Known inputs keep the same IDs when banners appear or fields scroll out of view.
            let field_id = NodeId(2 + 2 * index as u64);
            if self.nodes.iter().any(|(key, _)| *key == field_id) {
                return;
            }
            let field = &self.fields.entries[index];
            let mut node = Node::new(field.role);
            // AT-SPI must refuse SetTextContents. Keyboard edits still go through iced.
            node.set_read_only();
            node.set_label(field.label);
            if let Some(value) = &field.value {
                node.set_value(value.as_str());
            }
            node.set_bounds(self.rect(bounds));
            if focused {
                self.focus = field_id;
            }
            if let Some(text) = &field.description {
                let detail = NodeId(field_id.0 + 1);
                let mut status = Node::new(Role::Label);
                status.set_value(text.as_str());
                status.set_live(Live::Polite);
                node.push_described_by(detail);
                self.nodes.push((detail, status));
            }
            self.nodes.push((field_id, node));
        } else if focused {
            // Unknown inputs never expose their value. Keep focus identity separate from labels.
            let mut node = Node::new(Role::TextInput);
            node.set_read_only();
            let label = self
                .nodes
                .last()
                .filter(|(_, n)| n.role() == Role::Label)
                .map(|(k, _)| *k);
            if let Some(key) = label {
                node.push_labelled_by(key);
            }
            let ordinal = id.is_none().then_some(self.anonymous);
            self.focus = self.push(node, bounds, (id, ordinal));
        }
    }

    fn finish(&self) -> Outcome<()> {
        if let Some(tree) = self.tree() {
            present(self.window, tree, self.origin);
        }
        Outcome::None
    }
}
