//! Persist display data only. A previous process's commands, environment,
//! install scopes and retry actions must never enter the new task queue.
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};

use super::*;
use crate::settings::atomic_write;

pub(super) const KEEP_FINISHED: usize = 12;
const TASK_BYTES: usize = 192 * 1024;
const FILE_BYTES: u64 = 16 * 1024 * 1024; // Includes worst-case JSON escaping.

#[derive(Serialize, Deserialize)]
struct Record {
    title: String,
    submitted_at: SystemTime,
    elapsed: Option<Duration>,
    status: TaskStatus,
    omitted: usize,
    lines: Vec<String>,
}

fn for_disk(line: &str) -> String {
    // Command output already passes through command.rs proxy redaction.
    // Omit whole lines containing common credentials in third-party output.
    let lower = line.to_ascii_lowercase();
    let private = [
        "authorization:", "bearer ", "--password ", "--token ", "--api-key ",
        "secret_access_key", "cookie:", "ghp_", "github_pat_", "glpat-", "密码：",
    ].iter().any(|&key| lower.contains(key)) || lower.match_indices(['=', ':']).any(|(i, _)| {
        let key = lower[..i].trim_end_matches([' ', '\t', '"', '\'']);
        ["password", "passwd", "token", "api_key", "api-key", "apikey", "secret", "密码"]
            .iter().any(|&suffix| key.ends_with(suffix))
    }) || line.split_whitespace().any(|word| {
        if word.starts_with("npm_") && word.len() >= 32 {
            return true;
        }
        word.split_once("://").is_some_and(|(_, tail)| {
            tail.split(['/', '?', '#']).next().is_some_and(|host| host.contains('@'))
        })
    });
    if private { "[包含敏感信息的行已隐藏]".into() } else { line.to_owned() }
}

impl Record {
    fn capture(task: &OutputTask) -> Self {
        let mut remaining = TASK_BYTES;
        let mut lines = Vec::new();
        for line in task.lines.iter().rev() {
            let line = for_disk(line);
            let Some(left) = remaining.checked_sub(line.len() + 1) else { break };
            remaining = left;
            lines.push(line);
        }
        lines.reverse();
        Self {
            title: for_disk(&task.title).chars().take(512).collect(),
            submitted_at: task.submitted_at,
            elapsed: task.elapsed(),
            status: task.status,
            omitted: task.omitted_lines.saturating_add(task.lines.len() - lines.len()),
            lines,
        }
    }

    fn restore(self, id: u64) -> OutputTask {
        let mut task = OutputTask {
            id,
            title: self.title,
            submitted_at: self.submitted_at,
            status: if self.status.active() { TaskStatus::Unconfirmed } else { self.status },
            elapsed: self.elapsed,
            started: None,
            lines: Arc::default(),
            omitted_lines: self.omitted,
            action: None,
            scope: None,
            refresh: None,
            unread_failure: None,
            terminal_install: None,
            command_line_tools_required: false,
        };
        for line in self.lines {
            task.append(&line);
        }
        task
    }
}

fn read(path: &Path) -> Option<VecDeque<OutputTask>> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > FILE_BYTES {
        return None;
    }
    let records: Vec<Record> = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    if records.len() > KEEP_FINISHED || records.iter().any(|record| {
        record.lines.len() > OutputTask::MAX_LINES || record.omitted > usize::MAX - OutputTask::MAX_LINES
            || record.title.len() > 2048
    }) {
        return None;
    }
    Some(records.into_iter().enumerate().map(|(i, r)| r.restore(i as u64 + 1)).collect())
}

#[derive(Clone)]
pub(super) struct Recorder {
    wake: mpsc::SyncSender<()>,
    dirty: Arc<AtomicBool>,
    file: Arc<Mutex<PathBuf>>,
}

impl Recorder {
    pub(super) fn changed(&self) {
        self.dirty.store(true, Ordering::Release);
        let _ = self.wake.try_send(());
    }

    pub(super) fn flush(&self, state: &Mutex<Snapshot>) {
        // Serialize the exit flush with the background writer. Never perform
        // redaction or filesystem operations while holding the UI state lock.
        let path = self.file.lock().unwrap();
        if !self.dirty.swap(false, Ordering::AcqRel) {
            return;
        }
        let tasks: Vec<_> = state.lock().unwrap().output_tasks.iter()
            .rev().take(KEEP_FINISHED).cloned().collect();
        let records: Vec<_> = tasks.iter().rev().map(Record::capture).collect();
        if let Err(error) = write(&path, &records) {
            self.dirty.store(true, Ordering::Release);
            eprintln!("无法保存最近日志：{error:#}");
            let mut state = state.lock().unwrap();
            state.error.get_or_insert_with(|| "最近日志保存失败，请检查目录权限和磁盘空间。".into());
            state.generation += 1;
        }
    }
}

fn write(path: &Path, records: &[Record]) -> Result<()> {
    fs::create_dir_all(path.parent().context("无效的日志目录")?)?;
    atomic_write(path, &serde_json::to_vec(records)?)
}

pub(super) fn start(state: &Arc<Mutex<Snapshot>>, path: PathBuf) {
    let tasks = read(&path).unwrap_or_default();
    let (wake, receiver) = mpsc::sync_channel(1);
    let recorder = Recorder {
        wake,
        dirty: Arc::default(),
        file: Arc::new(Mutex::new(path)),
    };
    {
        let mut snapshot = state.lock().unwrap();
        snapshot.generation = tasks.len() as u64;
        snapshot.output_tasks = tasks;
        snapshot.history = Some(recorder);
    }
    let weak = Arc::downgrade(state);
    std::thread::spawn(move || {
        while receiver.recv().is_ok() {
            std::thread::sleep(Duration::from_millis(500));
            let _ = receiver.try_recv();
            let Some(state) = weak.upgrade() else { break };
            let writer = state.lock().unwrap().history.clone();
            if let Some(writer) = writer {
                writer.flush(&state);
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn task(id: u64, status: TaskStatus) -> OutputTask {
        let mut task = OutputTask::new(id, format!("安装 {id}"), Action::Install("never-run".into()),
            Some(InstallScope::Brew), status);
        task.append("正常输出");
        task
    }

    #[test]
    fn restores_read_only_tasks_without_replaying_an_install() -> Result<()> {
        let root = tempfile::tempdir()?;
        let file = root.path().join("recent-logs.json");
        let mut failed = task(1, TaskStatus::Failed);
        failed.append("download https://user:secret@example.org/pkg");
        failed.append("NPM_TOKEN = private-value");
        failed.append("Authorization: Bearer abc");
        failed.append("安装失败");
        write(&file, &[
            Record::capture(&failed),
            Record::capture(&task(2, TaskStatus::Running)),
            Record::capture(&task(3, TaskStatus::Queued)),
        ])?;
        let body = fs::read_to_string(&file)?;
        for secret in ["never-run", "secret", "private-value", "Bearer abc"] {
            assert!(!body.contains(secret));
        }
        assert_eq!(fs::metadata(&file)?.permissions().mode() & 0o777, 0o600);
        let restored = read(&file).unwrap();
        assert!(restored[0].status == TaskStatus::Failed);
        assert_eq!(restored[0].submitted_at, failed.submitted_at);
        assert_eq!(&**restored[0].lines.back().unwrap(), "安装失败");
        assert!(restored.iter().all(|task| task.archived() && task.unread_failure.is_none()
            && task.scope.is_none() && !task.status.active()));
        assert!(restored.iter().skip(1).all(|task| task.status == TaskStatus::Unconfirmed));
        fs::write(&file, "{")?;
        assert!(read(&file).is_none());
        Ok(())
    }

    #[test]
    fn exit_flush_keeps_recent_tasks_and_clear_preserves_running_tasks() -> Result<()> {
        let root = tempfile::tempdir()?;
        let file = root.path().join("recent-logs.json");
        let state = Arc::new(Mutex::new(Snapshot::default()));
        start(&state, file.clone());
        let (sender, _receiver) = mpsc::channel();
        let controller = Controller { state, sender };
        {
            let mut state = controller.state.lock().unwrap();
            state.output_tasks.extend((1..14).map(|id| task(id, TaskStatus::Finished)));
            state.output_tasks.push_back(task(14, TaskStatus::Running));
            state.record_output();
        }
        controller.flush_history();
        let restored = read(&file).unwrap();
        assert_eq!(restored.len(), KEEP_FINISHED);
        assert_eq!(restored[0].title, "安装 3");
        controller.clear_finished_logs(&(1..=14).collect::<Vec<_>>());
        controller.flush_history();
        assert_eq!(read(&file).unwrap().len(), 1);
        assert!(controller.snapshot().output_tasks[0].status == TaskStatus::Running);
        Ok(())
    }

    #[test]
    fn history_keeps_the_tail_and_reports_additional_truncation() {
        let mut task = task(1, TaskStatus::Finished);
        for _ in 0..50 {
            task.append(&"a".repeat(8192));
        }
        task.append("last line");
        let record = Record::capture(&task);
        assert!(record.omitted > 0);
        assert_eq!(record.omitted + record.lines.len(), task.lines.len());
        assert_eq!(record.lines.last().unwrap(), "last line");
    }
}
