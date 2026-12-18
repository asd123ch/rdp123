use super::{AppDelegate, Connection};
use objc2::{rc::Retained, runtime::ProtocolObject, sel, MainThreadOnly};
use objc2_app_kit::{NSMenu, NSMenuItem, NSSearchField, NSView};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{ns_string, NSCopying, NSString};

const SEARCH_THRESHOLD: usize = 10;
const PAGE: usize = 20;

struct Entry {
    original: Retained<NSMenuItem>,
    label: String,
    text: String,
}

pub(super) struct MenuSearch {
    first: isize,
    browse: Vec<Retained<NSMenuItem>>,
    entries: Vec<Entry>,
}

fn searchable(enabled: bool, count: usize) -> bool {
    enabled && count > SEARCH_THRESHOLD
}

fn matches_query(text: &str, query: &str) -> bool {
    query.split_whitespace().all(|word| text.contains(word))
}

impl MenuSearch {
    pub(super) fn prepare(
        menu: &NSMenu,
        first: isize,
        profiles: &[Connection],
        enabled: bool,
        delegate: &AppDelegate,
    ) -> Option<Self> {
        let mut entries = Vec::new();
        index_menu(menu, first, profiles, "", enabled, &mut entries);
        if !searchable(enabled, entries.len()) {
            return None;
        }

        let mtm = menu.mtm();
        let header = NSView::initWithFrame(
            NSView::alloc(mtm),
            CGRect::new(CGPoint::ZERO, CGSize::new(272., 36.)),
        );
        let search = NSSearchField::initWithFrame(
            NSSearchField::alloc(mtm),
            CGRect::new(CGPoint::new(10., 5.), CGSize::new(252., 26.)),
        );
        search.setPlaceholderString(Some(ns_string!("Search connections")));
        // Search actions can be deferred until menu tracking ends.
        unsafe { search.setDelegate(Some(ProtocolObject::from_ref(delegate))) };
        header.addSubview(&search);
        let item = NSMenuItem::new(mtm);
        item.setView(Some(&header));
        let browse = menu.itemArray().iter().skip(first as usize).collect();
        menu.insertItem_atIndex(&item, 0);
        Some(Self {
            first: first + 1,
            browse,
            entries,
        })
    }

    pub(super) fn filter(&self, menu: &NSMenu, query: &str) {
        // Keep the field and the actions below the first separator in place.
        while self.first < menu.numberOfItems()
            && menu
                .itemAtIndex(self.first)
                .is_some_and(|i| !i.isSeparatorItem())
        {
            menu.removeItemAtIndex(self.first);
        }
        let query = query.trim().to_lowercase();
        if query.is_empty() {
            for (offset, item) in self.browse.iter().enumerate() {
                menu.insertItem_atIndex(item, self.first + offset as isize);
            }
            return;
        }
        let mut results = Vec::new();
        for entry in self
            .entries
            .iter()
            .filter(|e| matches_query(&e.text, &query))
        {
            // Copy the action, enabled state, checkmark and original account-specific tag.
            let item = entry.original.copy();
            item.setTitle(&NSString::from_str(&entry.label));
            results.push(item);
        }
        if results.is_empty() {
            let empty = NSMenuItem::new(menu.mtm());
            empty.setTitle(ns_string!("No matching connections"));
            empty.setEnabled(false);
            results.push(empty);
        }
        insert_paged(menu, self.first, &results);
    }
}

// Index the actual hierarchy before adding artificial page labels.
fn index_menu(
    menu: &NSMenu,
    first: isize,
    profiles: &[Connection],
    path: &str,
    enabled: bool,
    entries: &mut Vec<Entry>,
) {
    let items: Vec<_> = menu.itemArray().iter().skip(first as usize).collect();
    for item in &items {
        if let Some(child) = item.submenu() {
            let title = item.title().to_string();
            let path = if path.is_empty() {
                title
            } else {
                format!("{path} / {title}")
            };
            index_menu(&child, 0, profiles, &path, enabled, entries);
        } else if enabled {
            let host = match item.action() {
                Some(a) if a == sel!(openConnection:) => {
                    let Some(profile) = profiles.get(item.tag() as usize) else {
                        continue;
                    };
                    profile.host.as_str()
                }
                Some(a) if a == sel!(workspaceAction:) && item.tag() >= 0 => "",
                _ => continue,
            };
            let title = item.title().to_string();
            let text = format!("{title} {path} {host}").to_lowercase();
            let label = if path.is_empty() {
                title
            } else {
                format!(
                    "{title}   ·   {}",
                    path.strip_prefix("Azure Virtual Desktop / ")
                        .unwrap_or(path)
                )
            };
            entries.push(Entry {
                original: item.clone(),
                text,
                label,
            });
        }
    }
    if items.len() > PAGE {
        for _ in &items {
            menu.removeItemAtIndex(first);
        }
        insert_paged(menu, first, &items);
    }
}

fn insert_paged(menu: &NSMenu, first: isize, items: &[Retained<NSMenuItem>]) {
    for (offset, item) in items.iter().take(PAGE).enumerate() {
        menu.insertItem_atIndex(item, first + offset as isize);
    }
    if items.len() <= PAGE {
        return;
    }
    let mtm = menu.mtm();
    let submenu = |name: &str| {
        let item = NSMenuItem::new(mtm);
        let sub = NSMenu::new(mtm);
        sub.setAutoenablesItems(false);
        item.setTitle(&NSString::from_str(name));
        item.setSubmenu(Some(&sub));
        (item, sub)
    };
    let rest = &items[PAGE..];
    let (more, pages) = submenu(&format!("More ({})", rest.len()));
    menu.insertItem_atIndex(&more, first + PAGE as isize);
    for (i, page) in rest.chunks(PAGE).enumerate() {
        let destination = if rest.len() <= PAGE {
            pages.clone()
        } else {
            let start = (i + 1) * PAGE;
            let (item, sub) = submenu(&format!("{}–{}", start + 1, start + page.len()));
            pages.addItem(&item);
            sub
        };
        for item in page {
            destination.addItem(item);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn search_threshold_and_global_override() {
        assert!(!searchable(true, 10));
        assert!(searchable(true, 11));
        assert!(!searchable(false, 227));
    }

    #[test]
    fn search_across_nested_accounts_and_hosts() {
        assert!(matches_query(
            "web (ssh) servers node.example",
            "servers node"
        ));
        assert!(matches_query("büro client.example", "büro"));
        assert!(matches_query(
            "pc azure virtual desktop / work / sales",
            "sales pc work"
        ));
        assert!(!matches_query(
            "pc azure virtual desktop / home / sales",
            "sales pc work"
        ));
    }
}
