use super::{AppDelegate, Connection};
use objc2::{define_class, msg_send, rc::Retained, runtime::ProtocolObject, sel, MainThreadOnly};
use objc2_app_kit::{
    NSAutoresizingMaskOptions as Resize, NSButton, NSColor, NSControlStateValueOn,
    NSEventModifierFlags, NSFont, NSImageView, NSLineBreakMode, NSMenu, NSMenuItem, NSSearchField,
    NSTextField, NSView,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_foundation::{ns_string, NSCopying, NSString};
use std::time::{Duration, SystemTime};

const SEARCH_THRESHOLD: usize = 10;
const PAGE: usize = 20;
const SEARCH_LIFETIME: Duration = Duration::from_secs(15 * 60);

define_class!(
    #[unsafe(super(NSSearchField))]
    #[thread_kind = MainThreadOnly]
    #[name = "RDP123MenuSearchField"]
    struct MenuSearchField;

    impl MenuSearchField {
        #[unsafe(method(viewDidMoveToWindow))]
        fn did_move(&self) {
            unsafe { let _: () = msg_send![super(self), viewDidMoveToWindow]; }
            if let Some(window) = self.window() {
                window.makeFirstResponder(Some(self));
            }
        }
    }
);

struct Entry {
    original: Retained<NSMenuItem>,
    label: String,
    text: String,
}

pub(super) struct MenuSearch {
    field: Retained<MenuSearchField>,
    first: isize,
    browse: Vec<Retained<NSMenuItem>>,
    entries: Vec<Entry>,
    matches: Vec<usize>,
    selected: Option<usize>,
    last_used: SystemTime,
}

fn fresh(last_used: SystemTime, now: SystemTime) -> bool {
    now.duration_since(last_used)
        .is_ok_and(|elapsed| elapsed < SEARCH_LIFETIME)
}

fn searchable(enabled: bool, count: usize) -> bool {
    enabled && count > SEARCH_THRESHOLD
}

fn matches_query(text: &str, query: &str) -> bool {
    let multiple = query.split_whitespace().nth(1).is_some();
    query.split_whitespace().all(|word| {
        if multiple && word.chars().count() == 1 {
            text.split(|ch: char| !ch.is_alphanumeric())
                .any(|part| part == word)
        } else {
            text.contains(word)
        }
    })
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
        let frame = CGRect::new(CGPoint::new(10., 5.), CGSize::new(252., 26.));
        let search: Retained<MenuSearchField> =
            unsafe { msg_send![MenuSearchField::alloc(mtm), initWithFrame: frame] };
        search.setPlaceholderString(Some(ns_string!("Search connections")));
        // Search actions can be deferred until menu tracking ends.
        unsafe { search.setDelegate(Some(ProtocolObject::from_ref(delegate))) };
        header.addSubview(&search);
        let item = NSMenuItem::new(mtm);
        item.setView(Some(&header));
        let browse = menu.itemArray().iter().skip(first as usize).collect();
        menu.insertItem_atIndex(&item, 0);
        Some(Self {
            field: search,
            first: first + 1,
            browse,
            entries,
            matches: Vec::new(),
            selected: None,
            last_used: SystemTime::now(),
        })
    }

    pub(super) fn is_editing(&self) -> bool {
        use objc2_app_kit::{NSTextInputClient, NSTextView};
        !self.field.stringValue().to_string().trim().is_empty()
            && self
                .field
                .currentEditor()
                .and_then(|editor| editor.downcast::<NSTextView>().ok())
                .is_some_and(|editor| !editor.hasMarkedText())
    }

    pub(super) fn closed(&mut self) {
        self.last_used = SystemTime::now();
    }

    pub(super) fn restore(&mut self, menu: &NSMenu, previous: &Self) {
        if !fresh(previous.last_used, self.last_used) {
            return;
        }
        let query = previous.field.stringValue();
        if !query.is_empty() {
            self.field.setStringValue(&query);
            self.filter(menu, &query.to_string());
        }
    }

    pub(super) fn return_target(&self, menu: &NSMenu) -> Option<isize> {
        let index = self.first + (self.selected? % PAGE) as isize;
        menu.itemAtIndex(index)?.isEnabled().then_some(index)
    }

    pub(super) fn clear(&mut self, menu: &NSMenu) -> bool {
        if self.field.stringValue().is_empty() {
            return false;
        }
        self.field.setStringValue(ns_string!(""));
        self.filter(menu, "");
        true
    }

    pub(super) fn move_selection(&mut self, menu: &NSMenu, down: bool) -> bool {
        let Some(current) = self.selected else {
            return false;
        };
        let enabled = |&index: &usize| self.entries[self.matches[index]].original.isEnabled();
        let next = if down {
            (current + 1..self.matches.len()).find(enabled)
        } else {
            (0..current).rev().find(enabled)
        };
        if let Some(next) = next {
            self.selected = Some(next);
            // Clear any native mouse highlight when the keyboard takes over.
            let hovered = menu
                .highlightedItem()
                .is_some_and(|item| menu.indexOfItem(&item) >= self.first);
            if next / PAGE != current / PAGE || hovered {
                self.render(menu);
            } else {
                if let Some(old) = menu.itemAtIndex(self.first + (current % PAGE) as isize) {
                    old.setView(None);
                    old.setKeyEquivalent(ns_string!(""));
                }
                self.highlight(menu);
            }
        }
        true
    }

    fn highlight(&self, menu: &NSMenu) {
        let Some(item) = self
            .return_target(menu)
            .and_then(|index| menu.itemAtIndex(index))
        else {
            return;
        };
        // A separate view leaves the native title intact when the selection moves.
        let mtm = menu.mtm();
        let title = NSTextField::labelWithString(&item.title(), mtm);
        title.setFont(Some(&NSFont::menuFontOfSize(0.)));
        title.setLineBreakMode(NSLineBreakMode::ByTruncatingTail);
        let width = (title.fittingSize().width.ceil() + 56.).clamp(272., 600.);
        let frame = |x, y, w, h| CGRect::new(CGPoint::new(x, y), CGSize::new(w, h));
        let row = NSView::initWithFrame(NSView::alloc(mtm), frame(0., 0., width, 24.));
        row.setAutoresizingMask(Resize::ViewWidthSizable);
        let tint = NSView::initWithFrame(NSView::alloc(mtm), frame(5., 1., width - 10., 22.));
        tint.setAutoresizingMask(Resize::ViewWidthSizable);
        tint.setWantsLayer(true);
        if let Some(layer) = tint.layer() {
            let accent = NSColor::controlAccentColor().colorWithAlphaComponent(0.22);
            layer.setBackgroundColor(Some(&accent.CGColor()));
            layer.setCornerRadius(5.);
        }
        row.addSubview(&tint);

        if item.state() == NSControlStateValueOn {
            if let Some(dot) = item.onStateImage() {
                let image = NSImageView::imageViewWithImage(&dot, mtm);
                image.setFrame(frame(7., 7., 10., 10.));
                row.addSubview(&image);
            }
        }
        title.setFrame(frame(20., 3., width - 54., 18.));
        title.setAutoresizingMask(Resize::ViewWidthSizable);
        row.addSubview(&title);
        let enter = NSTextField::labelWithString(ns_string!("↩"), mtm);
        enter.setTextColor(Some(&NSColor::secondaryLabelColor()));
        enter.setFrame(frame(width - 30., 3., 20., 18.));
        enter.setAutoresizingMask(Resize::ViewMinXMargin);
        row.addSubview(&enter);

        // Custom menu views handle their own clicks. Use the same action as Return.
        let button = unsafe {
            NSButton::buttonWithTitle_target_action(
                &item.title(),
                self.field.delegate().as_deref().map(AsRef::as_ref),
                Some(sel!(openSearchResult:)),
                mtm,
            )
        };
        button.setTransparent(true);
        button.setFrame(row.bounds());
        button.setAutoresizingMask(Resize::ViewWidthSizable);
        row.addSubview(&button);
        item.setView(Some(&row));
        item.setKeyEquivalent(ns_string!("\r"));
        item.setKeyEquivalentModifierMask(NSEventModifierFlags::empty());
    }

    pub(super) fn filter(&mut self, menu: &NSMenu, query: &str) {
        let query = query.trim().to_lowercase();
        self.matches.clear();
        if !query.is_empty() {
            self.matches.extend(
                self.entries
                    .iter()
                    .enumerate()
                    .filter(|(_, entry)| matches_query(&entry.text, &query))
                    .map(|(index, _)| index),
            );
        }
        self.selected = self
            .matches
            .iter()
            .position(|&i| self.entries[i].original.isEnabled());
        if query.is_empty() {
            self.remove_results(menu);
            for (offset, item) in self.browse.iter().enumerate() {
                menu.insertItem_atIndex(item, self.first + offset as isize);
            }
        } else {
            self.render(menu);
        }
    }

    fn remove_results(&self, menu: &NSMenu) {
        // Keep the field and the actions below the first separator in place.
        while self.first < menu.numberOfItems()
            && menu
                .itemAtIndex(self.first)
                .is_some_and(|i| !i.isSeparatorItem())
        {
            menu.removeItemAtIndex(self.first);
        }
    }

    fn render(&self, menu: &NSMenu) {
        self.remove_results(menu);
        let mut results = Vec::with_capacity(self.matches.len());
        for &i in &self.matches {
            let entry = &self.entries[i];
            // Preserve the action, enabled state, session dot and account-specific tag.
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
        insert_paged(
            menu,
            self.first,
            &results,
            self.selected.unwrap_or(0) / PAGE,
        );
        self.highlight(menu);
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
        insert_paged(menu, first, &items, 0);
    }
}

fn insert_paged(menu: &NSMenu, first: isize, items: &[Retained<NSMenuItem>], active_page: usize) {
    let visible = &items[active_page * PAGE..];
    let shown = visible.len().min(PAGE);
    for (offset, item) in visible.iter().take(shown).enumerate() {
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
    let (more, pages) = submenu(&format!("More ({})", items.len() - shown));
    menu.insertItem_atIndex(&more, first + shown as isize);
    for (i, page) in items.chunks(PAGE).enumerate() {
        if i == active_page {
            continue;
        }
        let destination = if items.len() <= 2 * PAGE {
            pages.clone()
        } else {
            let start = i * PAGE;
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
    fn filter_expires_after_fifteen_minutes_without_menu_use() {
        let closed = SystemTime::UNIX_EPOCH + Duration::from_secs(3600);
        assert!(fresh(closed, closed + Duration::from_secs(899)));
        assert!(!fresh(closed, closed + Duration::from_secs(900)));
        assert!(!fresh(closed, closed + Duration::from_secs(86400)));
        assert!(!fresh(closed, closed - Duration::from_secs(1)));
    }

    #[test]
    fn search_threshold_and_global_override() {
        assert!(!searchable(true, 10));
        assert!(searchable(true, 11));
        assert!(!searchable(false, 227));
    }

    #[test]
    fn search_across_nested_accounts_and_hosts() {
        assert!(matches_query("kunde a · web test beta 9", "kunde a"));
        assert!(!matches_query("kunde b · web test beta 9", "kunde a"));
        assert!(matches_query("kunde b · web test beta 9", "a"));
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
