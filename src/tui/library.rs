use super::{Action, App, JobId, KeyCode, Screen};
use crate::config::{Config, Original};
use crate::db::{Db, TrackRecord};
use crate::upgrade::{self, Item, Offer, Options};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Task {
    List,
    Scan,
    Preview(BTreeMap<i64, Option<Offer>>),
    Apply(BTreeMap<i64, Option<Offer>>, Original),
}

#[derive(Debug)]
pub(super) struct Snapshot {
    rows: Vec<TrackRecord>,
    items: Vec<Item>,
    note: String,
}

impl Task {
    pub(super) fn execute(self, db: &Db, config: &Config) -> Result<Snapshot> {
        let root = &config.library.path;
        let mut items = Vec::new();
        let note = match &self {
            Self::List => String::new(),
            Self::Scan => format!("Добавлено: {}", crate::dedup::scan_library(db, root)?),
            Self::Preview(selection) | Self::Apply(selection, _) => {
                let mut opts = Options::default();
                if let Self::Apply(_, policy) = &self {
                    opts.apply = true;
                    opts.original = Some(*policy);
                    opts.yes = *policy == Original::Delete;
                }
                let report = upgrade::check(db, config, &opts, Some(selection))?;
                let mut note = if opts.apply {
                    format!("Применено: {} из {}", report.applied, selection.len())
                } else {
                    format!(
                        "Проверено: {} · улучшений: {}",
                        report.checked, report.available
                    )
                };
                items = report.items;
                if let Some(error) = items.iter().find_map(|i| i.error.as_ref()) {
                    note = format!("{error} · ошибок: {} · {note}", report.failed);
                }
                note
            }
        };
        Ok(Snapshot {
            rows: upgrade::tracks(db, root)?,
            items,
            note,
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
enum Filter {
    #[default]
    All,
    Lossy,
    Offers,
    Duplicates,
    Errors,
}

#[derive(Clone, Debug, Default)]
pub(super) struct Library {
    pub job: Option<JobId>,
    pub rows: Vec<TrackRecord>,
    pub visible: Vec<usize>,
    pub checked: BTreeMap<i64, Item>,
    pub marks: BTreeSet<i64>,
    pub note: String,
    pub confirm: Option<Task>,
    pub policy: Original,
    pub lossless: usize,
    pub bytes: u64,
    filter: Filter,
}

impl Library {
    pub fn new(policy: Original) -> Self {
        Self {
            policy,
            ..Self::default()
        }
    }

    pub fn label(&self) -> &'static str {
        match self.filter {
            Filter::All => "Все",
            Filter::Lossy => "Lossy",
            Filter::Offers => "Улучшения",
            Filter::Duplicates => "Дубли",
            Filter::Errors => "Ошибки",
        }
    }

    pub fn original(&self) -> &'static str {
        match self.policy {
            Original::Backup => ".backup",
            Original::Keep => "оставить рядом",
            Original::Delete => "удалить оригинал",
        }
    }

    pub fn row(&self, index: usize) -> Option<&TrackRecord> {
        self.visible.get(index).map(|&i| &self.rows[i])
    }

    pub fn offer(&self, id: i64) -> Option<&Offer> {
        let item = self.checked.get(&id)?;
        if item.applied || item.error.is_some() {
            return None;
        }
        item.offer.as_ref()
    }

    fn rebuild(&mut self, previous: Option<i64>) -> usize {
        self.visible.clear();
        let mut cursor = 0;
        for (index, row) in self.rows.iter().enumerate() {
            let include = match self.filter {
                Filter::All => true,
                Filter::Lossy => !row.lossless && row.duplicate_of.is_none(),
                Filter::Offers => self.offer(row.id).is_some(),
                Filter::Duplicates => row.duplicate_of.is_some(),
                Filter::Errors => self.checked.get(&row.id).is_some_and(|i| i.error.is_some()),
            };
            if include {
                if Some(row.id) == previous {
                    cursor = self.visible.len();
                }
                self.visible.push(index);
            }
        }
        cursor
    }

    fn selection(&self, cursor: usize, all: bool, apply: bool) -> BTreeMap<i64, Option<Offer>> {
        let current = self.row(cursor).map(|row| row.id);
        let mut selected = BTreeMap::new();
        for &index in &self.visible {
            let row = &self.rows[index];
            if row.duplicate_of.is_some() || row.lossless {
                continue;
            }
            let wanted = if self.marks.is_empty() {
                Some(row.id) == current
            } else {
                self.marks.contains(&row.id)
            };
            if all || wanted {
                let offer = self.offer(row.id);
                if !apply || offer.is_some() {
                    selected.insert(row.id, offer.cloned());
                }
            }
        }
        selected
    }
}

impl App {
    pub(super) fn library_result(&mut self, snapshot: Snapshot) {
        let cursor = *self.cursor(Screen::Library);
        let lib = &mut self.library;
        let previous = lib.row(cursor).map(|r| r.id);
        let mut checked = BTreeMap::new();
        for old in &lib.rows {
            if let Ok(index) = snapshot.rows.binary_search_by_key(&old.id, |r| r.id)
                && snapshot.rows[index] == *old
                && let Some(item) = lib.checked.remove(&old.id)
            {
                checked.insert(old.id, item);
            }
        }
        lib.rows = snapshot.rows;
        lib.lossless = lib.rows.iter().filter(|r| r.lossless).count();
        lib.bytes = lib.rows.iter().filter_map(|r| r.size_bytes).sum();
        lib.marks.retain(|id| {
            lib.rows
                .binary_search_by_key(id, |r| r.id)
                .is_ok_and(|i| !lib.rows[i].lossless && lib.rows[i].duplicate_of.is_none())
        });
        for item in snapshot.items {
            if item.applied {
                lib.marks.remove(&item.id);
            }
            checked.insert(item.id, item);
        }
        lib.checked = checked;
        lib.note = snapshot.note;
        let position = lib.rebuild(previous);
        *self.cursor(Screen::Library) = position;
    }

    pub(super) fn library_key(&mut self, code: KeyCode) {
        let page = self.page_step();
        let lib = &mut self.library;
        if let Some(task) = lib.confirm.take() {
            let yes = match lib.policy {
                Original::Delete => code == KeyCode::Char('D'),
                _ => matches!(code, KeyCode::Char('y' | 'Y' | 'д' | 'Д')),
            };
            if yes {
                self.pending.push(Action::Library(task));
            } else {
                lib.note = "Замена отменена".into();
            }
            return;
        }
        let len = lib.visible.len();
        match code {
            KeyCode::Up => self.move_selection(len, -1),
            KeyCode::Down => self.move_selection(len, 1),
            KeyCode::PageUp => self.move_selection(len, -page),
            KeyCode::PageDown => self.move_selection(len, page),
            KeyCode::Home => self.selected = 0,
            KeyCode::End => self.selected = len.saturating_sub(1),
            _ if lib.job.is_some() => {}
            KeyCode::Char('s') => self.pending.push(Action::Library(Task::Scan)),
            KeyCode::Char('r') => self.pending.push(Action::Library(Task::List)),
            KeyCode::Char('f') => {
                let previous = lib.row(self.selected).map(|row| row.id);
                lib.filter = match lib.filter {
                    Filter::All => Filter::Lossy,
                    Filter::Lossy => Filter::Offers,
                    Filter::Offers => Filter::Duplicates,
                    Filter::Duplicates => Filter::Errors,
                    Filter::Errors => Filter::All,
                };
                lib.marks.clear();
                self.selected = lib.rebuild(previous);
            }
            KeyCode::Char('o') => {
                lib.policy = match lib.policy {
                    Original::Backup => Original::Keep,
                    Original::Keep => Original::Delete,
                    Original::Delete => Original::Backup,
                };
                lib.note = format!("Оригинал: {}", lib.original());
            }
            KeyCode::Char(' ') => {
                if let Some(row) = lib.row(self.selected)
                    && !row.lossless
                    && row.duplicate_of.is_none()
                {
                    let id = row.id;
                    if !lib.marks.insert(id) {
                        lib.marks.remove(&id);
                    }
                }
            }
            KeyCode::Esc => lib.marks.clear(),
            KeyCode::Char('u' | 'U' | 'a') => {
                let apply = code == KeyCode::Char('a');
                let selected = lib.selection(self.selected, code == KeyCode::Char('U'), apply);
                if selected.is_empty() {
                    lib.note = if apply {
                        "Нет проверенных улучшений · u проверить".into()
                    } else {
                        "Выберите lossy-трек без дубля".into()
                    };
                } else if apply {
                    lib.confirm = Some(Task::Apply(selected, lib.policy));
                } else {
                    self.pending.push(Action::Library(Task::Preview(selected)));
                }
            }
            _ => {}
        }
    }
}
