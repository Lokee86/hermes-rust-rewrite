//! AT-SPI exposes input text through TextRun children. Preserve the plain value for
//! other clients. Only the three known, unmasked editors supply a value here.
use accesskit::{Node, NodeId, Role};
use unicode_segmentation::UnicodeSegmentation;

pub(super) fn append(field: NodeId, value: &str, nodes: &mut Vec<(NodeId, Node)>) -> Vec<NodeId> {
    // Field IDs are small constants. Hashed labels use the top bit.
    let keep = nodes.len();
    let mut ids = Vec::new();
    let trailing = (value.is_empty() || value.ends_with('\n')).then_some("");
    for line in value.split_inclusive('\n').chain(trailing) {
        let Ok(lengths) = line
            .graphemes(true)
            .map(|cluster| u8::try_from(cluster.len()))
            .collect::<Result<Vec<_>, _>>()
        else {
            // Never invent positions inside a grapheme. Keep the editor's
            // plain value, but expose no ranges until all clusters fit.
            nodes.truncate(keep);
            return Vec::new();
        };
        let mut words = line
            .split_word_bound_indices()
            .filter(|(_, word)| !word.trim_start().is_empty())
            .map(|(byte, _)| byte)
            .peekable();
        let mut byte = 0;
        // Word offsets are u8 character indices. Split long lines, retaining
        // the bidirectional links that distinguish these runs from hard breaks.
        for start in (0..lengths.len().max(1)).step_by(255) {
            let id = NodeId((field.0 << 32) + ids.len() as u64);
            let end = (start + 255).min(lengths.len());
            let part = &lengths[start..end];
            let from = byte;
            let mut starts = Vec::new();
            for (index, len) in part.iter().enumerate() {
                while words.next_if(|position| *position < byte).is_some() {}
                if words.next_if_eq(&byte).is_some() {
                    starts.push(index as u8);
                }
                byte += usize::from(*len);
            }
            let mut node = Node::new(Role::TextRun);
            node.set_value(&line[from..byte]);
            node.set_character_lengths(part);
            node.set_word_starts(starts);
            if start != 0 {
                node.set_previous_on_line(NodeId(id.0 - 1));
            }
            if end < lengths.len() {
                node.set_next_on_line(NodeId(id.0 + 1));
            }
            ids.push(id);
            nodes.push((id, node));
        }
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;
    use accesskit::{TreeId, TreeInfo, TreeUpdate};
    use accesskit_consumer::Tree;

    fn update(value: &str) -> TreeUpdate {
        let id = NodeId(2);
        let mut nodes = Vec::new();
        let mut editor = Node::new(Role::MultilineTextInput);
        editor.set_value(value);
        editor.set_read_only();
        editor.set_children(append(id, value, &mut nodes));
        nodes.push((id, editor));
        TreeUpdate {
            nodes,
            tree: Some(TreeInfo::new(id)),
            tree_id: TreeId::ROOT,
            focus: id,
        }
    }

    #[test]
    fn empty_multilingual_and_wrapped_lines_round_trip_through_the_reader() {
        let long = format!("{} word\r\n中文 e\u{301} 👨‍👧‍👦\n", "樂".repeat(255));
        for value in ["", "\n", "語言\nsecond line", &long] {
            let change = update(value);
            let runs = &change.nodes;
            if value == long {
                assert_eq!(runs[0].1.next_on_line(), Some(runs[1].0));
                assert_eq!(runs[1].1.previous_on_line(), Some(runs[0].0));
                assert_eq!(runs[0].1.previous_on_line(), None);
                for (_, run) in &runs[1..4] {
                    assert_eq!(run.next_on_line(), None, "a hard break ends the line");
                }
                assert_eq!(runs[2].1.previous_on_line(), None);
                assert_eq!(runs[1].1.word_starts(), &[1]);
                assert_eq!(runs[1].1.character_lengths().last(), Some(&2));
                assert_eq!(runs[2].1.character_lengths(), &[3, 3, 1, 3, 1, 18, 1]);
                assert!(runs[3].1.character_lengths().is_empty());
            }
            let reader = Tree::new(change, true);
            let field = reader.state().focus().unwrap();
            assert!(field.supports_text_ranges());
            assert_eq!(field.document_range().text(), value);
        }
    }

    #[test]
    fn oversized_graphemes_keep_the_plain_value_and_ranges_recover_on_edit() {
        use accesskit_consumer::{NodeRef, TreeChangeHandler};

        struct Changes;
        impl TreeChangeHandler for Changes {
            fn node_added(&mut self, _: &NodeRef) {}
            fn node_updated(&mut self, _: &NodeRef, _: &NodeRef) {}
            fn focus_moved(&mut self, _: Option<&NodeRef>, _: Option<&NodeRef>) {}
            fn node_removed(&mut self, _: &NodeRef) {}
        }

        let limit = format!("a{}", "\u{301}".repeat(127));
        let initial = update(&limit);
        assert_eq!(initial.nodes[0].1.character_lengths(), &[u8::MAX]);
        let mut reader = Tree::new(initial, true);
        assert_eq!(
            reader.state().focus().unwrap().document_range().text(),
            limit
        );
        let oversized = format!("first line\n{limit}\u{301} end");
        let mut preceding = vec![(NodeId(1), Node::new(Role::Window))];
        assert!(append(NodeId(2), &oversized, &mut preceding).is_empty());
        assert_eq!(preceding.len(), 1);
        assert_eq!(preceding[0].0, NodeId(1));
        let change = update(&oversized);
        assert_eq!(change.nodes.len(), 1, "no partial runs or orphaned lines");
        reader.update_and_process_changes(change, &mut Changes);
        let field = reader.state().focus().unwrap();
        assert_eq!(field.raw_value(), Some(oversized.as_str()));
        assert!(!field.supports_text_ranges());
        for value in ["first line\n🧑‍💻", "字", ""] {
            reader.update_and_process_changes(update(value), &mut Changes);
            let field = reader.state().focus().unwrap();
            assert!(field.supports_text_ranges());
            assert_eq!(field.document_range().text(), value);
        }
    }
}
