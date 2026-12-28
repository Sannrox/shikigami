use std::ffi::OsString;
use std::fs::{File, TryLockError};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use uuid::Uuid;

use super::{
    HealthStatus, QueueInUse, QueueJob, QueueLayout, QueueResult, ServeError, ServeRuntimeOptions,
};
use crate::harness::Harness;
use crate::run::{RunRequest, RunResult, RunTermination};

/// Private deep module for the filesystem queue lifecycle.
///
/// The serve host and control adapter use this interface instead of learning
/// atomic admission, claim naming, retry, archival, and observation invariants.
///
/// Every clone shares the queue's exclusive lock, so the queue has one owner
/// for as long as any task can still touch it.
#[derive(Clone)]
pub(super) struct FilesystemQueue {
    layout: QueueLayout,
    _lock: Arc<QueueLock>,
    cache: Arc<Mutex<QueueCache>>,
}

#[derive(Default)]
struct QueueCache {
    inbox_mtime: Option<SystemTime>,
    inbox_idle: bool,
    last_health: Option<String>,
    #[cfg(test)]
    inbox_file_reads: u64,
    #[cfg(test)]
    health_writes: u64,
}

impl QueueCache {
    fn invalidate_inbox(&mut self) {
        self.inbox_idle = false;
        self.inbox_mtime = None;
        self.last_health = None;
    }
}

#[derive(Clone, Copy)]
struct QueueCounts {
    inbox_entries: usize,
    inbox_json: usize,
    processing_json: usize,
}

pub(super) struct ClaimedJob {
    pub path: PathBuf,
    pub job: Result<QueueJob, serde_json::Error>,
}

/// A job a previous process claimed and did not settle.
struct Orphan {
    path: PathBuf,
    /// The parsed job, or why it cannot run again.
    job: Result<QueueJob, String>,
}

pub(super) enum Admission {
    Accepted(QueueJob),
    MissingTask,
    Full,
}

impl FilesystemQueue {
    /// Create the directories and become the queue's only owner, or fail with
    /// [`QueueInUse`] while another owner lives.
    pub(super) fn open(layout: &QueueLayout) -> Result<Self, ServeError> {
        layout.ensure()?;
        Ok(Self {
            layout: layout.clone(),
            _lock: Arc::new(QueueLock::acquire(&layout.root)?),
            cache: Arc::new(Mutex::new(QueueCache::default())),
        })
    }

    pub(super) fn admit(
        &self,
        mut job: QueueJob,
        capacity: usize,
    ) -> Result<Admission, ServeError> {
        let _admission = self
            .layout
            .admission_lock
            .lock()
            .map_err(|_| ServeError::Message("queue admission lock poisoned".into()))?;
        if job.task.trim().is_empty() {
            return Ok(Admission::MissingTask);
        }
        if self.depth_unlocked()? >= capacity.max(1) {
            return Ok(Admission::Full);
        }
        if job.job_id.is_none() {
            job.job_id = Some(Uuid::new_v4().to_string());
        }
        let path = self.layout.inbox.join(inbox_filename(job.priority));
        let mut cache = self.cache()?;
        write_atomic(&path, &serde_json::to_vec_pretty(&job)?)?;
        cache.invalidate_inbox();
        Ok(Admission::Accepted(job))
    }

    /// Settle every job a previous process claimed and did not finish: file it
    /// with its recorded result, queue it again, or archive it to `failed/`
    /// with a reason.
    ///
    /// Call before this process claims anything: it holds the queue's lock, so
    /// until then every file in `processing/` is an orphan. Each job moves by
    /// one rename, so a crash partway leaves the rest for the next start.
    pub(super) fn recover(&self, retry_limit: u32) -> Result<(), ServeError> {
        for orphan in self.orphans()? {
            self.recover_orphan(orphan, retry_limit)?;
        }
        Ok(())
    }

    fn orphans(&self) -> Result<Vec<Orphan>, ServeError> {
        let mut orphans: Vec<_> = json_files(&self.layout.processing)?
            .into_iter()
            .map(|path| Orphan {
                job: read_job(&path),
                path,
            })
            .collect();
        if orphans.is_empty() {
            return Ok(orphans);
        }
        // Releases up to 3.0.0 queued a retry before removing the claimed
        // file, so a crash in between left both.
        let known: Vec<QueueJob> = json_files(&self.layout.inbox)?
            .iter()
            .filter_map(|path| read_job(path).ok())
            .chain(orphans.iter().filter_map(|orphan| orphan.job.clone().ok()))
            .collect();
        // Settle a superseded claim before the retry that identifies it.
        orphans.sort_by_key(|orphan| orphan.job.as_ref().map_or(0, |job| job.attempt));
        for orphan in &mut orphans {
            if let Ok(job) = &orphan.job
                && job.job_id.is_some()
                && known.contains(&next_attempt(job))
            {
                orphan.job = Err(format!(
                    "attempt {} was already queued again when the daemon stopped",
                    job.attempt
                ));
            }
        }
        Ok(orphans)
    }

    fn recover_orphan(&self, orphan: Orphan, retry_limit: u32) -> Result<(), ServeError> {
        let Orphan { path, job } = orphan;
        if let Some(directory) = self.recorded_outcome(&path)? {
            self.archive(&path, directory)?;
            return Ok(());
        }
        let reason = match job {
            Err(reason) => reason,
            Ok(job) if job.logical_operation_id.is_some() => format!(
                "the daemon stopped during attempt {}; not retried because the job sets \
                 logical_operation_id and may already have been applied",
                job.attempt
            ),
            Ok(job) if job.attempt >= retry_limit => format!(
                "the daemon stopped during attempt {}; retry limit {retry_limit} reached",
                job.attempt
            ),
            Ok(job) => return self.requeue(&path, &job),
        };
        self.fail(&path, &reason)
    }

    /// Directory holding the result recorded for this claim, if its run ended
    /// but the crash came before the job file was archived.
    fn recorded_outcome(&self, job_path: &Path) -> Result<Option<&Path>, ServeError> {
        let stem = original_job_stem(job_path);
        for directory in [&self.layout.done, &self.layout.failed] {
            for path in json_files(directory)? {
                let is_candidate = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(&stem) && name.ends_with(".result.json"));
                if is_candidate
                    && let Ok(raw) = std::fs::read(&path)
                    && let Ok(result) = serde_json::from_slice::<QueueResult>(&raw)
                    && Path::new(&result.job_path).file_name() == job_path.file_name()
                {
                    return Ok(Some(directory));
                }
            }
        }
        Ok(None)
    }

    /// Return a claimed job to the inbox as its next attempt. The attempt is
    /// counted in place first, so the job is one file at every step.
    fn requeue(&self, job_path: &Path, job: &QueueJob) -> Result<(), ServeError> {
        let _admission = self
            .layout
            .admission_lock
            .lock()
            .map_err(|_| ServeError::Message("queue admission lock poisoned".into()))?;
        let mut cache = self.cache()?;
        write_atomic(job_path, &serde_json::to_vec_pretty(&next_attempt(job))?)?;
        std::fs::rename(
            job_path,
            self.layout.inbox.join(inbox_filename(job.priority)),
        )?;
        cache.invalidate_inbox();
        Ok(())
    }

    /// Archive a claimed job to `failed/`. The reason is written first, so an
    /// archived job always has one.
    fn fail(&self, job_path: &Path, reason: &str) -> Result<(), ServeError> {
        let _archive = self
            .layout
            .admission_lock
            .lock()
            .map_err(|_| ServeError::Message("queue archive lock poisoned".into()))?;
        let destination =
            archive_destination(job_path, &self.layout.failed, &Uuid::new_v4().to_string());
        std::fs::write(destination.with_extension("error.txt"), reason)?;
        std::fs::rename(job_path, destination)?;
        Ok(())
    }

    /// Record the result of a claimed job, then archive the job beside it.
    fn finish(
        &self,
        job_path: &Path,
        result: &QueueResult,
        destination_dir: &Path,
    ) -> Result<(), ServeError> {
        let _archive = self
            .layout
            .admission_lock
            .lock()
            .map_err(|_| ServeError::Message("queue archive lock poisoned".into()))?;
        let suffix = Uuid::new_v4().to_string();
        record_result(job_path, result, destination_dir, &suffix)?;
        archive_unlocked(job_path, destination_dir, &suffix)
    }

    pub(super) fn claim_next(&self) -> Result<Option<ClaimedJob>, ServeError> {
        if self.inbox_is_idle()? {
            return Ok(None);
        }
        let mut prioritized = Vec::new();
        for entry in std::fs::read_dir(&self.layout.inbox)? {
            let Ok(entry) = entry else {
                continue;
            };
            if entry
                .path()
                .extension()
                .and_then(|extension| extension.to_str())
                != Some("json")
            {
                continue;
            }
            let name = entry.file_name();
            let priority = priority_from_inbox_name(&name);
            prioritized.push((priority, name, entry.path()));
        }
        prioritized.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let Some((_, _, source)) = prioritized.into_iter().next() else {
            self.mark_inbox_idle()?;
            return Ok(None);
        };
        let original_name = source
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("job.json");
        let destination = self.layout.processing.join(format!(
            "{original_name}.processing-{}.json",
            Uuid::new_v4()
        ));
        {
            let mut cache = self.cache()?;
            std::fs::rename(&source, &destination)?;
            cache.invalidate_inbox();
        }
        let raw = std::fs::read(&destination)?;
        self.record_inbox_read();
        Ok(Some(ClaimedJob {
            path: destination,
            job: serde_json::from_slice(&raw),
        }))
    }

    pub(super) async fn run_claimed(
        &self,
        harness: &Harness,
        claimed: ClaimedJob,
        retry_limit: u32,
    ) -> Result<Option<RunResult>, ServeError> {
        let job_path = claimed.path;
        let job = match claimed.job {
            Ok(job) => job,
            Err(source) => {
                self.fail(&job_path, &source.to_string())?;
                return Err(ServeError::Job {
                    path: job_path,
                    source,
                });
            }
        };

        let mut request = RunRequest::new(job.task.clone());
        request.keep_workspace = job.keep_workspace;
        request.logical_operation_id = job.logical_operation_id.clone();
        request.timeout = job.timeout_secs.map(Duration::from_secs);
        request.trace_context = job.trace_context.clone();

        let result = match harness.run(request).await {
            Ok(result) => result,
            Err(error) => {
                if job.attempt < retry_limit {
                    self.requeue(&job_path, &job)?;
                    return Ok(None);
                }
                self.fail(&job_path, &error.to_string())?;
                return Err(error.into());
            }
        };

        let queue_result = QueueResult {
            job_path: job_path.display().to_string(),
            job_id: job.job_id.clone(),
            attempt: job.attempt,
            run_id: result.run_id.clone(),
            success: result.success,
            termination: result.termination.as_str().into(),
            summary: result.summary.clone(),
            turns: result.turns,
            artifact_dir: result
                .artifact_dir
                .as_ref()
                .map(|path| path.display().to_string()),
        };
        let destination_dir = if result.success && result.termination != RunTermination::Parked {
            &self.layout.done
        } else {
            &self.layout.failed
        };
        self.finish(&job_path, &queue_result, destination_dir)?;
        Ok(Some(result))
    }

    pub(super) fn write_health(
        &self,
        running: &AtomicBool,
        running_jobs: usize,
        last_run_id: Option<String>,
        runtime: &ServeRuntimeOptions,
    ) -> Result<(), ServeError> {
        let counts = self.queue_counts()?;
        let status = HealthStatus {
            ok: true,
            product: crate::PRODUCT.into(),
            version: crate::VERSION.into(),
            queue_inbox: counts.inbox_entries,
            running: running.load(Ordering::SeqCst),
            last_run_id,
            running_jobs,
            queue_capacity: runtime.queue_capacity,
            queue_over_capacity: counts.inbox_json + counts.processing_json
                > runtime.queue_capacity,
        };
        let serialized = serde_json::to_string(&status)?;
        {
            let mut cache = self.cache()?;
            if cache.last_health.as_deref() == Some(serialized.as_str()) {
                return Ok(());
            }
            cache.last_health = Some(serialized.clone());
            #[cfg(test)]
            {
                cache.health_writes += 1;
            }
        }
        std::fs::write(&self.layout.health, serialized)?;
        Ok(())
    }

    pub(super) fn health(&self) -> Vec<u8> {
        std::fs::read(&self.layout.health).unwrap_or_else(|_| {
            serde_json::json!({
                "ok": true,
                "product": crate::PRODUCT
            })
            .to_string()
            .into_bytes()
        })
    }

    #[cfg(test)]
    pub(super) fn depth(&self) -> Result<usize, ServeError> {
        self.depth_unlocked()
    }

    fn depth_unlocked(&self) -> Result<usize, ServeError> {
        let counts = self.queue_counts()?;
        Ok(counts.inbox_json + counts.processing_json)
    }

    fn queue_counts(&self) -> Result<QueueCounts, ServeError> {
        let (inbox_entries, inbox_json) = count_inbox(&self.layout.inbox)?;
        Ok(QueueCounts {
            inbox_entries,
            inbox_json,
            processing_json: count_json(&self.layout.processing)?,
        })
    }

    fn inbox_is_idle(&self) -> Result<bool, ServeError> {
        let mtime = dir_mtime(&self.layout.inbox);
        let cache = self.cache()?;
        Ok(cache.inbox_idle && cache.inbox_mtime == mtime && mtime.is_some())
    }

    fn mark_inbox_idle(&self) -> Result<(), ServeError> {
        let mtime = dir_mtime(&self.layout.inbox);
        let mut cache = self.cache()?;
        cache.inbox_idle = true;
        cache.inbox_mtime = mtime;
        Ok(())
    }

    /// Take this before moving a job: a poisoned cache then refuses the move
    /// instead of failing after it.
    fn cache(&self) -> Result<MutexGuard<'_, QueueCache>, ServeError> {
        self.cache
            .lock()
            .map_err(|_| ServeError::Message("queue cache lock poisoned".into()))
    }

    fn record_inbox_read(&self) {
        #[cfg(test)]
        {
            self.cache
                .lock()
                .expect("queue cache lock")
                .inbox_file_reads += 1;
        }
    }

    #[cfg(test)]
    fn inbox_file_reads(&self) -> u64 {
        self.cache
            .lock()
            .expect("queue cache lock")
            .inbox_file_reads
    }

    #[cfg(test)]
    fn health_writes(&self) -> u64 {
        self.cache.lock().expect("queue cache lock").health_writes
    }

    fn archive(&self, job_path: &Path, destination_dir: &Path) -> Result<(), ServeError> {
        let _archive = self
            .layout
            .admission_lock
            .lock()
            .map_err(|_| ServeError::Message("queue archive lock poisoned".into()))?;
        archive_unlocked(job_path, destination_dir, &Uuid::new_v4().to_string())
    }
}

/// The exclusive lock on `queue/serve.lock`. The kernel drops it when the
/// process dies. The file is close-on-exec, so programs a job starts do not
/// keep it. Its content and existence mean nothing; never delete it.
struct QueueLock(File);

impl QueueLock {
    fn acquire(root: &Path) -> Result<Self, ServeError> {
        let unavailable = |error: std::io::Error| {
            let message = format!("cannot lock queue {}: {error}", root.display());
            ServeError::Io(std::io::Error::new(error.kind(), message))
        };
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(root.join("serve.lock"))
            .map_err(unavailable)?;
        match file.try_lock() {
            Ok(()) => Ok(Self(file)),
            Err(TryLockError::WouldBlock) => Err(ServeError::Io(std::io::Error::new(
                std::io::ErrorKind::ResourceBusy,
                QueueInUse {
                    directory: root.to_path_buf(),
                },
            ))),
            Err(TryLockError::Error(error)) => Err(unavailable(error)),
        }
    }
}

impl Drop for QueueLock {
    /// Closing is not enough while the process lives: a child another thread
    /// has forked but not yet exec'd still shares the open file.
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

fn original_job_stem(job_path: &Path) -> String {
    Path::new(&original_job_filename(job_path))
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("job")
        .to_string()
}

fn original_job_filename(job_path: &Path) -> String {
    let name = job_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("job.json");
    name.rsplit_once(".processing-")
        .map(|(original, _)| original)
        .unwrap_or(name)
        .to_string()
}

fn archive_unlocked(
    job_path: &Path,
    destination_dir: &Path,
    suffix: &str,
) -> Result<(), ServeError> {
    std::fs::rename(
        job_path,
        archive_destination(job_path, destination_dir, suffix),
    )?;
    Ok(())
}

fn archive_destination(job_path: &Path, destination_dir: &Path, suffix: &str) -> PathBuf {
    let preferred = destination_dir.join(original_job_filename(job_path));
    if preferred.exists() {
        destination_dir.join(format!("{}-{suffix}.json", original_job_stem(job_path)))
    } else {
        preferred
    }
}

fn record_result(
    job_path: &Path,
    result: &QueueResult,
    destination_dir: &Path,
    suffix: &str,
) -> Result<(), ServeError> {
    let stem = original_job_stem(job_path);
    let preferred = destination_dir.join(format!("{stem}.result.json"));
    let path = if preferred.exists() {
        destination_dir.join(format!("{stem}-{suffix}.result.json"))
    } else {
        preferred
    };
    write_atomic(&path, serde_json::to_string_pretty(result)?.as_bytes())
}

fn next_attempt(job: &QueueJob) -> QueueJob {
    QueueJob {
        attempt: job.attempt.saturating_add(1),
        ..job.clone()
    }
}

fn read_job(path: &Path) -> Result<QueueJob, String> {
    let raw = std::fs::read(path).map_err(|error| error.to_string())?;
    serde_json::from_slice(&raw).map_err(|error| error.to_string())
}

/// Replace `path` in one step, synced first so a crash or power loss leaves
/// the old or the new content, never a torn file.
fn write_atomic(path: &Path, contents: &[u8]) -> Result<(), ServeError> {
    let mut temp = path.as_os_str().to_owned();
    temp.push(".tmp");
    let mut file = File::create(&temp)?;
    file.write_all(contents)?;
    file.sync_all()?;
    std::fs::rename(temp, path)?;
    Ok(())
}

fn json_files(directory: &Path) -> Result<Vec<PathBuf>, ServeError> {
    let mut paths = Vec::new();
    for entry in std::fs::read_dir(directory)? {
        let path = entry?.path();
        if path.extension().and_then(|extension| extension.to_str()) == Some("json") {
            paths.push(path);
        }
    }
    Ok(paths)
}

fn count_json(path: &Path) -> Result<usize, ServeError> {
    Ok(count_inbox(path)?.1)
}

fn count_inbox(path: &Path) -> Result<(usize, usize), ServeError> {
    let mut entries = 0usize;
    let mut json = 0usize;
    for entry in std::fs::read_dir(path)? {
        let Ok(entry) = entry else {
            continue;
        };
        entries += 1;
        if entry.path().extension().and_then(|ext| ext.to_str()) == Some("json") {
            json += 1;
        }
    }
    Ok((entries, json))
}

fn dir_mtime(path: &Path) -> Option<SystemTime> {
    std::fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
}

fn inbox_priority_key(priority: i32) -> u32 {
    i32::MAX.abs_diff(priority)
}

fn inbox_filename(priority: i32) -> String {
    format!(
        "p{:010}-{}.json",
        inbox_priority_key(priority),
        Uuid::new_v4()
    )
}

fn priority_from_inbox_name(name: &OsString) -> i32 {
    let Some(name) = name.to_str() else {
        return 0;
    };
    let Some(rest) = name.strip_prefix('p') else {
        return 0;
    };
    let Some((key, _)) = rest.split_once('-') else {
        return 0;
    };
    if key.len() != 10 {
        return 0;
    }
    let Ok(key) = key.parse::<u32>() else {
        return 0;
    };
    (i64::from(i32::MAX) - i64::from(key)) as i32
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;
    use tempfile::tempdir;

    use super::*;

    fn job(task: &str, priority: i32) -> QueueJob {
        QueueJob {
            job_id: None,
            task: task.into(),
            priority,
            attempt: 0,
            keep_workspace: false,
            logical_operation_id: None,
            timeout_secs: None,
            trace_context: None,
        }
    }

    #[test]
    fn admission_is_bounded_and_claims_highest_priority() {
        let directory = tempdir().unwrap();
        let layout = QueueLayout::under_state(directory.path());
        let queue = FilesystemQueue::open(&layout).unwrap();

        assert!(matches!(
            queue.admit(job("low", 1), 2).unwrap(),
            Admission::Accepted(_)
        ));
        assert!(matches!(
            queue.admit(job("high", 9), 2).unwrap(),
            Admission::Accepted(_)
        ));
        assert!(matches!(
            queue.admit(job("full", 10), 2).unwrap(),
            Admission::Full
        ));

        let claimed = queue.claim_next().unwrap().unwrap();
        assert_eq!(queue.inbox_file_reads(), 1);
        let claimed_job = claimed.job.expect("winner parses once");
        assert_eq!(claimed_job.task, "high");
        assert_eq!(queue.depth().unwrap(), 2);
    }

    #[test]
    fn claim_next_uses_filename_priority_without_parsing_every_file() {
        let directory = tempdir().unwrap();
        let layout = QueueLayout::under_state(directory.path());
        let queue = FilesystemQueue::open(&layout).unwrap();

        let sneaky = job("sneaky-high-json", 99);
        std::fs::write(
            layout.inbox.join("zzz-sneaky.json"),
            serde_json::to_vec_pretty(&sneaky).unwrap(),
        )
        .unwrap();
        assert!(matches!(
            queue.admit(job("filename-high", 9), 8).unwrap(),
            Admission::Accepted(_)
        ));
        assert!(matches!(
            queue.admit(job("filename-low", 1), 8).unwrap(),
            Admission::Accepted(_)
        ));

        let claimed = queue.claim_next().unwrap().unwrap();
        assert_eq!(queue.inbox_file_reads(), 1);
        assert_eq!(claimed.job.unwrap().task, "filename-high");
        assert!(queue.claim_next().unwrap().is_some());
        assert_eq!(queue.inbox_file_reads(), 2);
    }

    #[test]
    fn poisoned_cache_refuses_jobs_without_moving_them() {
        let directory = tempdir().unwrap();
        let layout = QueueLayout::under_state(directory.path());
        let queue = FilesystemQueue::open(&layout).unwrap();
        queue.admit(job("queued", 0), 8).unwrap();
        let poisoner = queue.clone();
        std::thread::spawn(move || {
            let _cache = poisoner.cache.lock().unwrap();
            panic!("poison the queue cache");
        })
        .join()
        .unwrap_err();

        assert!(queue.admit(job("late", 0), 8).is_err());
        assert!(queue.claim_next().is_err());
        assert_eq!(json_files(&layout.inbox).unwrap().len(), 1);
        assert!(json_files(&layout.processing).unwrap().is_empty());
    }

    #[test]
    fn write_health_skips_unchanged_compact_snapshot() {
        let directory = tempdir().unwrap();
        let layout = QueueLayout::under_state(directory.path());
        let queue = FilesystemQueue::open(&layout).unwrap();
        let running = AtomicBool::new(true);
        let runtime = ServeRuntimeOptions::default();

        queue.write_health(&running, 0, None, &runtime).unwrap();
        queue.write_health(&running, 0, None, &runtime).unwrap();
        assert_eq!(queue.health_writes(), 1);
        let raw = std::fs::read_to_string(&layout.health).unwrap();
        assert!(
            !raw.contains('\n'),
            "health snapshot should be compact JSON"
        );

        queue.write_health(&running, 1, None, &runtime).unwrap();
        assert_eq!(queue.health_writes(), 2);
    }

    #[test]
    fn inbox_filename_priority_round_trips() {
        for priority in [i32::MIN, -3, 0, 1, 9, i32::MAX] {
            let name = OsString::from(inbox_filename(priority));
            assert_eq!(priority_from_inbox_name(&name), priority);
        }
        assert_eq!(priority_from_inbox_name(&OsString::from("001.json")), 0);
    }

    #[test]
    fn admission_rejects_blank_tasks_without_consuming_capacity() {
        let directory = tempdir().unwrap();
        let layout = QueueLayout::under_state(directory.path());
        let queue = FilesystemQueue::open(&layout).unwrap();

        assert!(matches!(
            queue.admit(job("  ", 0), 1).unwrap(),
            Admission::MissingTask
        ));
        assert_eq!(queue.depth().unwrap(), 0);
    }

    const CAPACITY: usize = 3;
    const RETRY_LIMIT: u32 = 1;

    /// What the dead process was doing with its first live claim.
    #[derive(Clone, Copy, Debug)]
    enum CrashPoint {
        Running,
        ResultRecorded,
        AttemptCounted,
        ReasonWritten,
    }

    #[derive(Clone, Debug)]
    enum Step {
        Admit { operation: bool },
        Claim,
        Succeed,
        Error,
        // `recovered` orphans are settled by a restart that crashes too.
        Crash { at: CrashPoint, recovered: usize },
    }

    fn steps() -> impl Strategy<Value = Vec<Step>> {
        let crash_point = prop_oneof![
            Just(CrashPoint::Running),
            Just(CrashPoint::ResultRecorded),
            Just(CrashPoint::AttemptCounted),
            Just(CrashPoint::ReasonWritten),
        ];
        proptest::collection::vec(
            prop_oneof![
                3 => any::<bool>().prop_map(|operation| Step::Admit { operation }),
                3 => Just(Step::Claim),
                1 => Just(Step::Succeed),
                1 => Just(Step::Error),
                2 => (crash_point, 0..3usize)
                    .prop_map(|(at, recovered)| Step::Crash { at, recovered }),
            ],
            1..32,
        )
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Place {
        Inbox,
        Processing,
        Done,
        Failed,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct Expected {
        place: Place,
        attempt: u32,
        operation: bool,
    }

    impl Expected {
        fn after_crash(&mut self) {
            if self.operation || self.attempt >= RETRY_LIMIT {
                self.place = Place::Failed;
            } else {
                self.place = Place::Inbox;
                self.attempt += 1;
            }
        }
    }

    /// Every job file on disk by id. Fails when one job is in two places.
    fn on_disk(layout: &QueueLayout) -> BTreeMap<String, Expected> {
        let mut found = BTreeMap::new();
        for (directory, place) in [
            (&layout.inbox, Place::Inbox),
            (&layout.processing, Place::Processing),
            (&layout.done, Place::Done),
            (&layout.failed, Place::Failed),
        ] {
            for path in json_files(directory).unwrap() {
                if path.to_str().unwrap().ends_with(".result.json") {
                    continue;
                }
                if place == Place::Failed {
                    assert!(path.with_extension("error.txt").is_file(), "no reason");
                }
                let job = read_job(&path).unwrap();
                let entry = Expected {
                    place,
                    attempt: job.attempt,
                    operation: job.logical_operation_id.is_some(),
                };
                assert_eq!(found.insert(job.job_id.unwrap(), entry), None, "duplicate");
            }
        }
        found
    }

    fn success(claim: &ClaimedJob) -> QueueResult {
        let job = claim.job.as_ref().unwrap();
        QueueResult {
            job_path: claim.path.display().to_string(),
            job_id: job.job_id.clone(),
            attempt: job.attempt,
            run_id: "run".into(),
            success: true,
            termination: "completed".into(),
            summary: String::new(),
            turns: 1,
            artifact_dir: None,
        }
    }

    fn check_lifecycle(steps: Vec<Step>) {
        let directory = tempdir().unwrap();
        let layout = QueueLayout::under_state(directory.path());
        let mut queue = FilesystemQueue::open(&layout).unwrap();
        let mut live: Vec<ClaimedJob> = Vec::new();
        let mut expected: BTreeMap<String, Expected> = BTreeMap::new();
        let id = |claim: &ClaimedJob| claim.job.as_ref().unwrap().job_id.clone().unwrap();

        for step in steps {
            match step {
                Step::Admit { operation } => {
                    let open = expected
                        .values()
                        .filter(|job| matches!(job.place, Place::Inbox | Place::Processing))
                        .count();
                    let mut request = job("task", 0);
                    request.logical_operation_id = operation.then(|| "operation".into());
                    match queue.admit(request, CAPACITY).unwrap() {
                        Admission::Accepted(job) => {
                            assert!(open < CAPACITY);
                            let place = Place::Inbox;
                            let entry = Expected {
                                place,
                                attempt: 0,
                                operation,
                            };
                            expected.insert(job.job_id.unwrap(), entry);
                        }
                        Admission::Full => assert_eq!(open, CAPACITY),
                        Admission::MissingTask => unreachable!(),
                    }
                }
                Step::Claim => {
                    if let Some(claim) = queue.claim_next().unwrap() {
                        expected.get_mut(&id(&claim)).unwrap().place = Place::Processing;
                        live.push(claim);
                    }
                }
                Step::Succeed => {
                    if let Some(claim) = live.pop() {
                        queue
                            .finish(&claim.path, &success(&claim), &layout.done)
                            .unwrap();
                        expected.get_mut(&id(&claim)).unwrap().place = Place::Done;
                    }
                }
                Step::Error => {
                    if let Some(claim) = live.pop() {
                        let job = claim.job.as_ref().unwrap();
                        let entry = expected.get_mut(&id(&claim)).unwrap();
                        if job.attempt < RETRY_LIMIT {
                            queue.requeue(&claim.path, job).unwrap();
                            entry.place = Place::Inbox;
                            entry.attempt += 1;
                        } else {
                            queue.fail(&claim.path, "error").unwrap();
                            entry.place = Place::Failed;
                        }
                    }
                }
                Step::Crash { at, recovered } => {
                    for (index, claim) in live.drain(..).enumerate() {
                        let entry = expected.get_mut(&id(&claim)).unwrap();
                        let at = if index == 0 { at } else { CrashPoint::Running };
                        match at {
                            CrashPoint::Running => {}
                            CrashPoint::ResultRecorded => {
                                record_result(&claim.path, &success(&claim), &layout.done, "x")
                                    .unwrap();
                                entry.place = Place::Done;
                                continue;
                            }
                            CrashPoint::AttemptCounted => {
                                let retry = next_attempt(claim.job.as_ref().unwrap());
                                write_atomic(&claim.path, &serde_json::to_vec(&retry).unwrap())
                                    .unwrap();
                                entry.attempt += 1;
                            }
                            CrashPoint::ReasonWritten => {
                                let archived =
                                    archive_destination(&claim.path, &layout.failed, "x");
                                std::fs::write(archived.with_extension("error.txt"), "cut")
                                    .unwrap();
                            }
                        }
                        entry.after_crash();
                    }
                    drop(queue);
                    queue = FilesystemQueue::open(&layout).unwrap();
                    for orphan in queue.orphans().unwrap().into_iter().take(recovered) {
                        queue.recover_orphan(orphan, RETRY_LIMIT).unwrap();
                    }
                    drop(queue);
                    queue = FilesystemQueue::open(&layout).unwrap();
                    queue.recover(RETRY_LIMIT).unwrap();
                }
            }
            assert_eq!(on_disk(&layout), expected);
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(64))]

        /// Each admitted job is one file in one state, a claim exists only
        /// while its process lives, capacity counts the open jobs, and a job
        /// with a logical operation never runs again after a crash.
        #[test]
        fn every_job_survives_any_sequence_of_crashes_in_one_state(steps in steps()) {
            check_lifecycle(steps);
        }
    }

    /// Release 3.0.0 wrote the retry to the inbox before it removed the claim.
    #[test]
    fn recovery_does_not_queue_a_job_whose_retry_is_already_queued() {
        let directory = tempdir().unwrap();
        let layout = QueueLayout::under_state(directory.path());
        let queue = FilesystemQueue::open(&layout).unwrap();
        queue.admit(job("task", 0), 1).unwrap();
        let claim = queue.claim_next().unwrap().unwrap();
        let retry = next_attempt(&claim.job.unwrap());
        std::fs::write(
            layout.inbox.join(inbox_filename(0)),
            serde_json::to_vec_pretty(&retry).unwrap(),
        )
        .unwrap();

        queue.recover(5).unwrap();

        assert_eq!(queue.depth().unwrap(), 1);
        assert_eq!(queue.claim_next().unwrap().unwrap().job.unwrap(), retry);
        assert_eq!(json_files(&layout.failed).unwrap().len(), 1);
    }

    #[test]
    fn a_second_owner_gets_a_typed_error_naming_the_queue() {
        let directory = tempdir().unwrap();
        let layout = QueueLayout::under_state(directory.path());
        let _owner = FilesystemQueue::open(&layout).unwrap();

        let Err(ServeError::Io(error)) = FilesystemQueue::open(&layout) else {
            panic!("a second owner must be refused");
        };
        assert_eq!(error.kind(), std::io::ErrorKind::ResourceBusy);
        let in_use = error.get_ref().unwrap().downcast_ref::<QueueInUse>();
        assert_eq!(in_use.unwrap().directory, layout.root);
    }
}
