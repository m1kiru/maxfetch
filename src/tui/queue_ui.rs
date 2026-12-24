use super::*;
use crate::queue::Schedule;

impl App {
    pub(super) fn queue_key(&mut self, key: char) {
        let op = match (key, self.downloads_selected.map(|row| row as u64)) {
            #[cfg(target_os = "linux")]
            ('B', _) => Operation::Background(std::time::Instant::now()),
            ('P', _) => Operation::ToggleAll,
            ('p', Some(row)) => Operation::Toggle(row),
            ('x', Some(row)) => Operation::Cancel(row),
            ('!', Some(row)) => Operation::Promote(row),
            ('r', Some(row)) => Operation::Retry(row),
            _ => return,
        };
        self.pending.push(Action::Manage(op));
    }

    /// Every configured slot is held by a running transfer.
    fn busy_slots(&self) -> bool {
        let busy = self
            .download_rows
            .iter()
            .filter(|r| !r.done && (r.transfer_at.is_some() || r.stage == Stage::Running))
            .count();
        busy >= self.config.download.max_concurrency.max(1)
    }

    pub(super) fn active_download(&self) -> Option<JobId> {
        self.download_rows
            .iter()
            .find(|r| !r.done && r.stage != Stage::Paused && !self.queue_paused)
            .map(|r| r.job)
    }

    pub(super) fn select_duplicate(&mut self, group: &ReleaseGroup) -> bool {
        let release = &group.primary;
        if release.source_item_id.is_empty() && release.isrc.as_deref().is_none_or(str::is_empty) {
            return false;
        }
        let Some(existing) = self.download_rows.iter().find(|r| {
            !r.done
                && r.primary == *release
                && r.policy == self.config.download.quality_policy
                && r.library == self.config.library.path
        }) else {
            return false;
        };
        self.downloads_selected = Some(existing.index);
        self.downloads_scroll.offset = existing.index;
        self.log_line("загрузка", "трек уже в очереди");
        true
    }

    pub(super) fn queue_status(&mut self, job: JobId, row: u64, stage: Stage, schedule: Schedule) {
        // Asked before the row borrows `download_rows` mutably below.
        let busy = self.busy_slots();
        let Some(entry) = self
            .download_rows
            .iter_mut()
            .find(|r| r.row == row && r.job == job)
        else {
            return;
        };
        if stage != Stage::Waiting {
            self.deferred.remove(&row);
            self.prompts.retain(|prompt| prompt.row != row);
        }
        entry.stage = stage;
        entry.transfer_at = None;
        entry.schedule = schedule;
        entry.done = matches!(stage, Stage::Failed | Stage::Cancelled | Stage::Declined);
        let item = &mut self.downloads[entry.index];
        if stage == Stage::Failed {
            return;
        }
        item.speed = None;
        item.transferred = 0;
        item.total = None;
        let (state, reason) = match stage {
            Stage::Pending if self.queue_paused => ("общая пауза", None),
            Stage::Pending if schedule.retry_at > 0 => ("повтор", Some("временная ошибка сети")),
            Stage::Pending if busy => ("ждёт слота", None),
            Stage::Pending => ("ожидание", None),
            Stage::Running => ("подбор", None),
            Stage::Waiting => ("ждёт подтверждения", Some("Enter: разрешить lossy?")),
            Stage::Paused => ("пауза", Some("p: продолжить загрузку")),
            Stage::Cancelled => (CANCELLED, None),
            Stage::Declined => ("пропущено", Some("отказ от lossy")),
            Stage::Failed => unreachable!(),
        };
        item.state = state.into();
        item.detail = reason.map(str::to_string);
        if entry.done {
            self.note = format!("{}: {state}", item.title);
        }
        self.refresh_activity();
    }
}
