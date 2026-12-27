//! AT-SPI exposes input text through TextRun children. Preserve the plain value for
//! other clients. Only the three known, unmasked editors supply a value here.
use accesskit::{Node, NodeId, Role};
use unicode_segmentation::UnicodeSegmentation;

fn character_lengths(line: &str) -> Vec<u8> {
    let mut lengths = Vec::new();
    for cluster in line.graphemes(true) {
        if let Ok(len) = u8::try_from(cluster.len()) {
            lengths.push(len);
        } else {
            // A pathological combining sequence cannot fit in AccessKit's byte.
            // Preserve UTF-8 scalar boundaries for those clusters.
            lengths.extend(cluster.chars().map(|c| c.len_utf8() as u8));
        }
    }
    lengths
}

pub(super) fn append(field: NodeId, value: &str, nodes: &mut Vec<(NodeId, Node)>) -> Vec<NodeId> {
    // Field IDs are small constants. Hashed labels use the top bit.
    let mut ids = Vec::new();
    let trailing = (value.is_empty() || value.ends_with('\n')).then_some("");
    for line in value.split_inclusive('\n').chain(trailing) {
        let lengths = character_lengths(line);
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

    #[test]
    fn empty_multilingual_and_wrapped_lines_round_trip_through_the_reader() {
        let long = format!("{} word\r\n中文 e\u{301} 👨‍👧‍👦\n", "樂".repeat(255));
        let combining = format!("a{} end", "\u{301}".repeat(180));
        for value in ["", "\n", "語言\nsecond line", &long, &combining] {
            let id = NodeId(2);
            let mut node = Node::new(Role::MultilineTextInput);
            node.set_value(value);
            let mut runs = Vec::new();
            node.set_children(append(id, value, &mut runs));
            if value == long {
                assert_eq!(runs[0].1.next_on_line(), Some(runs[1].0));
                assert_eq!(runs[1].1.previous_on_line(), Some(runs[0].0));
                assert_eq!(runs[1].1.word_starts(), &[1]);
                assert_eq!(runs[1].1.character_lengths().last(), Some(&2));
                assert_eq!(runs[2].1.character_lengths(), &[3, 3, 1, 3, 1, 18, 1]);
                assert!(runs[3].1.character_lengths().is_empty());
            }
            let mut nodes = vec![(id, node)];
            nodes.extend(runs);
            let reader = Tree::new(
                TreeUpdate {
                    nodes,
                    tree: Some(TreeInfo::new(id)),
                    tree_id: TreeId::ROOT,
                    focus: id,
                },
                true,
            );
            let field = reader.state().focus().unwrap();
            assert!(field.supports_text_ranges());
            assert_eq!(field.document_range().text(), value);
        }
    }
}
