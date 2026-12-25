use std::collections::HashMap;

use super::{App, GroupKind, ReleaseGroup, Screen, SourceId};

type Key<'a> = (GroupKind, SourceId, &'a str);

fn keys(group: &ReleaseGroup) -> impl Iterator<Item = Key<'_>> {
    let members = match group.kind {
        GroupKind::Release => group.members.as_slice(),
        GroupKind::Album | GroupKind::Playlist => &[],
    };
    std::iter::once(&group.primary)
        .chain(members)
        .filter(|release| !release.source_item_id.trim().is_empty())
        .map(|release| (group.kind, release.source, release.source_item_id.as_str()))
}

// A primary repeated among its own members is one owner, not an ambiguity.
fn owners(groups: &[ReleaseGroup]) -> HashMap<Key<'_>, Option<usize>> {
    let mut index = HashMap::new();
    for (row, group) in groups.iter().enumerate() {
        for key in keys(group) {
            let owner = index.entry(key).or_insert(Some(row));
            if *owner != Some(row) {
                *owner = None;
            }
        }
    }
    index
}

impl App {
    pub(super) fn replace_groups(&mut self, groups: Vec<ReleaseGroup>) {
        let selected = *self.cursor(Screen::Results);
        let before = owners(&self.groups);
        let after = owners(&groups);
        let locate = |row: usize| {
            let mut matches = keys(self.groups.get(row)?)
                .filter(|key| before.get(key) == Some(&Some(row)))
                .filter_map(|key| after.get(&key).copied().flatten());
            let first = matches.next()?;
            matches.all(|next| next == first).then_some(first)
        };
        let nearest = selected.min(groups.len().saturating_sub(1));
        let next_selected = locate(selected).unwrap_or(nearest);
        let mut lost = false;
        self.marked = self
            .marked
            .iter()
            .filter_map(|&row| {
                let next = locate(row);
                lost |= next.is_none();
                next
            })
            .collect();
        if lost {
            let warning = if self.marked.is_empty() {
                "Отметка снята. Выберите трек заново"
            } else {
                "Часть отметок снята. Проверьте выбор"
            };
            self.selection_warning = Some(warning);
            self.log_line("поиск", warning);
        }
        *self.cursor(Screen::Results) = next_selected;
        self.groups = groups;
        self.expanded_container = None;
        self.results_scroll.scroll_by(0, self.groups.len());
    }
}
