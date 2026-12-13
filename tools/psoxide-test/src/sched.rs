//! The budget: run jobs on at most `width` threads, in the order given (callers sort longest
//! first), and return the results in that same order.

use std::os::fd::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

/// Run `work` on every job, at most `width` at once. Results come back in job order.
pub fn run_all<J: Sync, R: Send>(
    jobs: &[J],
    width: usize,
    work: impl Fn(&J) -> R + Sync,
) -> Vec<R> {
    run_until(jobs, width, work, |_| false)
        .into_iter()
        .map(|r| r.expect("every job ran"))
        .collect()
}

/// [`run_all`] that starts no further job once a finished one's result meets `stop`: the jobs
/// already running finish, a job never started is `None`. Results come back in job order.
pub fn run_until<J: Sync, R: Send>(
    jobs: &[J],
    width: usize,
    work: impl Fn(&J) -> R + Sync,
    stop: impl Fn(&R) -> bool + Sync,
) -> Vec<Option<R>> {
    let next = Mutex::new(0usize);
    let stopped = AtomicBool::new(false);
    let results: Mutex<Vec<Option<R>>> = Mutex::new((0..jobs.len()).map(|_| None).collect());
    std::thread::scope(|scope| {
        for _ in 0..width.max(1).min(jobs.len().max(1)) {
            scope.spawn(|| loop {
                let index = {
                    let mut n = next.lock().expect("job counter lock");
                    if stopped.load(Ordering::SeqCst) {
                        break;
                    }
                    let i = *n;
                    *n += 1;
                    i
                };
                let Some(job) = jobs.get(index) else { break };
                let result = work(job);
                // Judged under the counter lock that every claim takes, so no job is claimed
                // between a result meeting `stop` and the flag being set.
                {
                    let _claim = next.lock().expect("job counter lock");
                    if stop(&result) {
                        stopped.store(true, Ordering::SeqCst);
                    }
                }
                results.lock().expect("results lock")[index] = Some(result);
            });
        }
    });
    results.into_inner().expect("results lock")
}

/// Take all requested slots together. Dropping the returned files releases them.
/// Contention can clear, but a bad path or a broken lock should fail immediately.
pub fn acquire(
    dir: &Path,
    kind: &str,
    count: usize,
    n: usize,
    timeout: std::time::Duration,
) -> Result<Vec<std::fs::File>, String> {
    let count = count.max(1);
    let n = n.clamp(1, count);
    std::fs::create_dir_all(dir)
        .map_err(|e| format!("create slot directory {}: {e}", dir.display()))?;
    let start = std::time::Instant::now();
    loop {
        let mut held = Vec::new();
        for i in 0..count {
            let path = dir.join(format!("{kind}-{i}.lock"));
            let file = std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .write(true)
                .open(&path)
                .map_err(|e| format!("open slot {}: {e}", path.display()))?;
            // SAFETY: the descriptor stays open until the owning file is dropped.
            if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0 {
                held.push(file);
                if held.len() == n {
                    return Ok(held);
                }
            } else {
                let e = std::io::Error::last_os_error();
                if !matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::Interrupted
                ) {
                    return Err(format!("lock slot {}: {e}", path.display()));
                }
            }
        }
        drop(held);
        let remaining = timeout.saturating_sub(start.elapsed());
        if remaining.is_zero() {
            return Err(format!("timed out waiting {timeout:?} for {n} {kind} slot(s) in {} (budget.queue_timeout_s)",dir.display()));
        }
        std::thread::sleep(remaining.min(std::time::Duration::from_millis(250)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn results_keep_job_order_and_width_is_respected() {
        let running = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let jobs: Vec<u64> = (0..12).collect();
        let out = run_all(&jobs, 3, |j| {
            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(5 * (12 - j)));
            running.fetch_sub(1, Ordering::SeqCst);
            j * 2
        });
        assert_eq!(out, (0..12).map(|j| j * 2).collect::<Vec<_>>());
        assert!(peak.load(Ordering::SeqCst) <= 3);
    }

    #[test]
    fn no_job_starts_after_one_meets_stop_and_the_running_ones_finish() {
        let jobs: Vec<u64> = (0..12).collect();
        // Job 2 is the first to stop the run; jobs 0 and 1 are still running then, and finish.
        // They wait on the barrier until job 2's result is being judged, which happens under the
        // claim lock, so their threads can claim nothing before the stop flag is set.
        let gate = std::sync::Barrier::new(3);
        let out = run_until(
            &jobs,
            3,
            |j| {
                if *j < 2 {
                    gate.wait();
                }
                *j
            },
            |r| {
                if *r == 2 {
                    gate.wait();
                }
                *r == 2
            },
        );
        assert_eq!(out[..3], [Some(0), Some(1), Some(2)]);
        assert!(out[3..].iter().all(Option::is_none), "{out:?}");
        let all = run_until(&jobs, 3, |j| *j, |_| false);
        assert!(all.iter().all(Option::is_some));
    }

    #[test]
    fn machine_slots_bound_work_across_threads() {
        let dir = tempfile::tempdir().unwrap();
        let running = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let jobs: Vec<u32> = (0..6).collect();
        run_all(&jobs, 6, |_| {
            let _slots =
                acquire(dir.path(), "emu", 2, 1, std::time::Duration::from_secs(5)).unwrap();
            let now = running.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(30));
            running.fetch_sub(1, Ordering::SeqCst);
        });
        assert!(peak.load(Ordering::SeqCst) <= 2);
    }

    #[test]
    fn queue_reports_contention_releases_partial_sets_and_rejects_bad_paths() {
        let dir = tempfile::tempdir().unwrap();
        let take = |n| acquire(dir.path(), "emu", 2, n, std::time::Duration::ZERO);
        let held = take(1).unwrap();
        assert!(take(2).unwrap_err().contains("timed out"));
        assert_eq!(take(1).unwrap().len(), 1);
        drop(held);
        assert_eq!(take(2).unwrap().len(), 2);
        let file = dir.path().join("emu-0.lock");
        assert!(acquire(&file, "emu", 1, 1, std::time::Duration::ZERO)
            .unwrap_err()
            .contains("directory"));
    }

    #[test]
    fn several_slots_are_taken_all_or_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let in_use = AtomicUsize::new(0);
        let peak = AtomicUsize::new(0);
        let jobs: Vec<u32> = (0..4).collect();
        run_all(&jobs, 4, |_| {
            let _slots =
                acquire(dir.path(), "emu", 3, 2, std::time::Duration::from_secs(5)).unwrap();
            let now = in_use.fetch_add(2, Ordering::SeqCst) + 2;
            peak.fetch_max(now, Ordering::SeqCst);
            std::thread::sleep(std::time::Duration::from_millis(30));
            in_use.fetch_sub(2, Ordering::SeqCst);
        });
        assert!(
            peak.load(Ordering::SeqCst) <= 3,
            "never more than 3 slots in use"
        );
    }
}
