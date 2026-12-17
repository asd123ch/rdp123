use std::collections::{BTreeMap, HashSet};

use rdp123_core::{Connection, Document};

// Keep the original document indices for menu actions and settings edits.
pub fn sections<'a>(
    connections: &'a [Connection],
    empty: impl IntoIterator<Item = &'a str>,
) -> Vec<(&'a str, Vec<usize>)> {
    let mut groups = BTreeMap::<&str, Vec<usize>>::new();
    for name in empty {
        groups.entry(name).or_default();
    }
    for (index, c) in connections.iter().enumerate() {
        groups.entry(&c.group).or_default().push(index);
    }
    let ungrouped = groups.remove("").unwrap_or_default();
    let mut sections: Vec<_> = groups.into_iter().collect();
    sections.push(("", ungrouped));
    sections
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Row {
    Header(String),
    Profile(usize),
}

impl Row {
    pub fn index(&self) -> Option<usize> {
        match self {
            Self::Profile(i) => Some(*i),
            Self::Header(_) => None,
        }
    }
}

pub fn context_ids(doc: &Document, selected: &[usize], clicked: Option<&Row>) -> Vec<String> {
    let Some(Row::Profile(index)) = clicked else {
        return Vec::new();
    };
    let Some(profile) = doc.connections.get(*index) else {
        return Vec::new();
    };
    if !selected.contains(index) {
        return vec![profile.id.clone()];
    }
    selected
        .iter()
        .filter_map(|&i| doc.connections.get(i).map(|c| c.id.clone()))
        .collect()
}

pub fn rows(doc: &Document, query: &str, collapsed: &HashSet<String>) -> Vec<Row> {
    let q = query.trim().to_lowercase();
    let sections = sections(&doc.connections, doc.groups.iter().map(String::as_str));
    let grouped = sections.len() > 1;
    let mut result = Vec::new();
    for (group, mut indices) in sections {
        if !q.is_empty() && !group.to_lowercase().contains(&q) {
            indices.retain(|&i| {
                let c = &doc.connections[i];
                c.name.to_lowercase().contains(&q) || c.host.to_lowercase().contains(&q)
            });
            if indices.is_empty() {
                continue;
            }
        }
        if grouped {
            // Keep an empty Ungrouped header as a drop target.
            result.push(Row::Header(group.into()));
            if q.is_empty() && collapsed.contains(group) {
                continue;
            }
        }
        result.extend(indices.into_iter().map(Row::Profile));
    }
    result
}

pub fn move_profile(
    connections: &mut Vec<Connection>,
    id: &str,
    rows: &[Row],
    pos: usize,
    on: bool,
) -> Option<usize> {
    let from = connections.iter().position(|c| c.id == id)?;
    let (group, before) = match (rows.get(pos), on) {
        (Some(Row::Header(group)), true) => (group.clone(), connections.len()),
        (Some(Row::Profile(i)), false) => (connections.get(*i)?.group.clone(), *i),
        (Some(Row::Header(_)), false) if pos > 0 => {
            let group = match &rows[pos - 1] {
                Row::Header(name) => name.clone(),
                Row::Profile(i) => connections.get(*i)?.group.clone(),
            };
            (group, connections.len())
        }
        (None, false) if pos == rows.len() => (String::new(), connections.len()),
        _ => return None,
    };
    let to = before - usize::from(from < before);
    let mut c = connections.remove(from);
    c.group = group;
    connections.insert(to, c);
    Some(to)
}

#[cfg(test)]
mod tests {
    use super::{Row::*, *};
    use rdp123_core::ConnectionKind;

    fn profiles() -> Document {
        let connections = [
            ("Lab", "Web"),
            ("", "Local"),
            ("Admin", "Bastion"),
            ("Lab", "Database"),
        ]
        .into_iter()
        .map(|(group, name)| {
            let mut c = Connection::new(
                name,
                if name == "Bastion" {
                    ConnectionKind::Ssh
                } else {
                    ConnectionKind::Rdp
                },
            );
            c.group = group.into();
            c.host = format!("{name}.example");
            c
        })
        .collect();
        Document {
            connections,
            ..Document::default()
        }
    }

    #[test]
    fn context_actions_only_target_visible_saved_profiles() {
        let doc = profiles();
        let rows = rows(&doc, "lab", &HashSet::new());
        let selected: Vec<_> = rows.iter().filter_map(Row::index).collect();
        assert_eq!(selected, [0, 3]);
        let id = |i: usize| doc.connections[i].id.clone();
        assert_eq!(context_ids(&doc, &selected, rows.last()), [id(0), id(3)]);
        assert_eq!(context_ids(&doc, &[0], rows.last()), [id(3)]);
        assert_eq!(context_ids(&doc, &[], rows.last()), [id(3)]);
        assert!(context_ids(&doc, &selected, rows.first()).is_empty());
        assert!(context_ids(&doc, &selected, None).is_empty());
        let draft = Profile(doc.connections.len());
        assert!(context_ids(&doc, &selected, Some(&draft)).is_empty());
    }

    #[test]
    fn empty_group_survives_search_and_drag_in_both_directions() {
        let mut doc = Document::default();
        doc.add_group("Lab").unwrap();
        let open = HashSet::new();
        assert_eq!(rows(&doc, "lab", &open), [Header("Lab".into())]);
        assert!(rows(&doc, "missing", &open).is_empty());
        doc.connections = profiles()
            .connections
            .into_iter()
            .filter(|c| c.group.is_empty())
            .collect();
        let id = doc.connections[0].id.clone();
        let visible = rows(&doc, "", &open);
        assert_eq!(
            visible,
            [Header("Lab".into()), Header("".into()), Profile(0)]
        );
        move_profile(&mut doc.connections, &id, &visible, 0, true).unwrap();
        assert_eq!(doc.connections[0].group, "Lab");
        let grouped = rows(&doc, "", &open);
        assert_eq!(
            grouped,
            [Header("Lab".into()), Profile(0), Header("".into())]
        );
        move_profile(&mut doc.connections, &id, &grouped, 2, true).unwrap();
        assert_eq!(rows(&doc, "", &open), visible);
        assert_eq!(doc.connections[0].id, id);
    }

    #[test]
    fn search_includes_collapsed_groups_without_changing_menu_targets() {
        let c = profiles();
        let folded = HashSet::from(["Lab".to_owned()]);
        assert_eq!(
            sections(&c.connections, []),
            [("Admin", vec![2]), ("Lab", vec![0, 3]), ("", vec![1])]
        );
        assert_eq!(
            rows(&c, "", &folded),
            [
                Header("Admin".into()),
                Profile(2),
                Header("Lab".into()),
                Header("".into()),
                Profile(1)
            ]
        );
        assert_eq!(
            rows(&c, "LAB", &folded),
            [Header("Lab".into()), Profile(0), Profile(3)]
        );
        assert_eq!(
            rows(&c, "database.ex", &folded),
            [Header("Lab".into()), Profile(3)]
        );
    }

    #[test]
    fn drop_on_collapsed_header_then_reorder_and_ungroup() {
        let mut c = profiles();
        let id = c.connections[2].id.clone();
        let folded = HashSet::from(["Lab".into()]);
        let visible = rows(&c, "", &folded);
        let i = move_profile(&mut c.connections, &id, &visible, 2, true).unwrap();
        assert_eq!(c.connections[i].group, "Lab");
        let visible = rows(&c, "", &HashSet::new());
        let i = move_profile(&mut c.connections, &id, &visible, 1, false).unwrap();
        assert_eq!(i, 0);
        assert_eq!(c.connections[i].id, id);
        assert_eq!(c.connections[i].kind, ConnectionKind::Ssh);
        let visible = rows(&c, "", &folded);
        let i = move_profile(&mut c.connections, &id, &visible, 1, true).unwrap();
        assert!(c.connections[i].group.is_empty());
        assert_eq!(c.connections[i].id, id);
    }
}
