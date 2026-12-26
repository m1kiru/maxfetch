use super::{App, KeyCode, LOG_LIMIT, LogEntry, Screen};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Category {
    #[default]
    All,
    Errors,
    Downloads,
    Search,
}

impl Category {
    fn next(self) -> Self {
        match self {
            Self::All => Self::Errors,
            Self::Errors => Self::Downloads,
            Self::Downloads => Self::Search,
            Self::Search => Self::All,
        }
    }

    fn accepts(self, level: &str) -> bool {
        match self {
            Self::All => true,
            Self::Errors => matches!(level, "ошибка" | "источник" | "сбой загрузки"),
            Self::Downloads => matches!(level, "загрузка" | "очередь" | "сбой загрузки"),
            Self::Search => matches!(level, "поиск" | "источник" | "кандидаты" | "треки"),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub(super) struct JournalFilter {
    category: Category,
    text: String,
    draft: String,
}

impl JournalFilter {
    pub(super) fn label(&self) -> &'static str {
        match self.category {
            Category::All => "Все",
            Category::Errors => "Ошибки",
            Category::Downloads => "Загрузки",
            Category::Search => "Поиск",
        }
    }

    fn matches(&self, entry: &LogEntry, needle: &str) -> bool {
        self.category.accepts(&entry.level)
            && (needle.is_empty()
                || entry.level.to_lowercase().contains(needle)
                || entry.message.to_lowercase().contains(needle))
    }
}

impl App {
    fn journal_text(&self) -> &str {
        if self.screen == Screen::Log && self.editing {
            &self.journal.draft
        } else {
            &self.journal.text
        }
    }

    pub(super) fn journal_entries(&self) -> impl Iterator<Item = &LogEntry> {
        let needle = self.journal_text().trim().to_lowercase();
        self.log
            .iter()
            .filter(move |entry| self.journal.matches(entry, &needle))
    }

    pub(super) fn journal_status(&self) -> String {
        let text = self.journal_text();
        if self.editing {
            return format!("Фильтр: {text}▏");
        }
        if text.is_empty() {
            "Home к новым · End к старым".into()
        } else {
            format!("Фильтр: {text}")
        }
    }

    pub(crate) fn log_line(&mut self, level: &str, message: impl Into<String>) {
        let entry = LogEntry {
            level: level.into(),
            message: message.into(),
        };
        let selected = *self.cursor(Screen::Log);
        self.log.insert(0, entry);
        self.log.truncate(LOG_LIMIT);
        if selected > 0 {
            let needle = self.journal_text().trim().to_lowercase();
            let shift = usize::from(self.journal.matches(&self.log[0], &needle));
            let last = self.journal_entries().count().saturating_sub(1);
            *self.cursor(Screen::Log) = (selected + shift).min(last);
        }
    }

    pub(super) fn edit_journal(&mut self, code: KeyCode) {
        match code {
            KeyCode::Char(c) => self.journal.draft.push(c),
            KeyCode::Backspace => {
                self.journal.draft.pop();
            }
            KeyCode::Enter => {
                self.journal.text = self.journal.draft.trim().to_owned();
                self.editing = false;
            }
            KeyCode::Esc => self.editing = false,
            _ => return,
        }
        self.selected = 0;
    }

    pub(super) fn journal_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Char('/') => {
                self.journal.draft.clone_from(&self.journal.text);
                self.editing = true;
            }
            KeyCode::Char('f') => {
                self.journal.category = self.journal.category.next();
                self.selected = 0;
            }
            KeyCode::Esc => {
                self.journal = JournalFilter::default();
                self.selected = 0;
            }
            _ => {
                let delta = match code {
                    KeyCode::Up => -1,
                    KeyCode::Down => 1,
                    KeyCode::PageUp => -self.page_step(),
                    KeyCode::PageDown => self.page_step(),
                    KeyCode::Home => isize::MIN,
                    KeyCode::End => isize::MAX,
                    _ => return,
                };
                let count = self.journal_entries().count();
                self.move_selection(count, delta);
            }
        }
    }
}
