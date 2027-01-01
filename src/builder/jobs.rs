use std::{
    fs::{self, File}, future::poll_fn, io::Write, path::{Path, PathBuf}, pin::Pin, process::Command, task::Poll, thread
};

use anyhow::Context;
use tokio::sync::{Semaphore, SemaphorePermit};

/// The work of one step in `run_steps`.
pub type StepFuture<'a, T> = Pin<Box<dyn Future<Output = anyhow::Result<T>> + 'a>>;

/// Most threads that a job server manages, more would not fit into its pipe.
const MAX_THREADS: usize = 1000;

/// Limits how many compilers and build scripts run at the same time.
///
/// Never wait for a `FileLock` with a slot.  Another build could have the lock and wait for one of its own
/// slots, which in turn waits for a lock of this build.
///
/// Fields:
/// * slots: One for each program that can run.
/// * count: How many slots there are.
#[derive(Debug)]
pub struct Jobs {
    slots: Semaphore,
    count: usize
}

/// Lets every rustc of a build share a number of extra threads, in the way cargo and make do.
///
/// Fields:
/// * path: Named pipe that has a byte for every thread that can be started.
/// * _pipe: Keeps the pipe open, otherwise the bytes would be lost.
#[derive(Debug)]
pub struct JobServer {
    path: PathBuf,
    _pipe: File
}

impl Jobs {
    /// Creates the slots of a build.
    ///
    /// # Parameters
    /// * count: How many programs can run at the same time.
    pub fn new(count: usize) -> Self { Self { slots: Semaphore::new(count), count } }

    /// Gets how many programs can run at the same time.
    pub fn count(&self) -> usize { self.count }

    /// Waits for a free slot, which is used until the result is dropped.
    ///
    /// # Errors
    /// * The build stops, because another part of it failed.
    pub async fn start(&self) -> anyhow::Result<SemaphorePermit<'_>> {
        self.slots.acquire().await.context("The build was stopped")
    }

    /// Keeps anything else from starting.
    fn stop(&self) { self.slots.close(); }

    /// Checks if a slot is in use.
    fn is_running(&self) -> bool { self.slots.available_permits() < self.count }
}

impl JobServer {
    /// Creates the pipe for a number of threads.  Returns `None` if the system has no named pipes, then every
    /// rustc decides on its own.
    ///
    /// # Parameters
    /// * folder: Folder for the pipe.
    /// * threads: How many threads all compilers can start, in addition to the first one of each.
    pub fn create(folder: &Path, threads: usize) -> Option<Self> {
        if !cfg!(unix) { return None }
        let path = folder.join("jobserver");
        let status = Command::new("mkfifo").arg(&path).status().ok()?;
        if !status.success() { return None }

        // opening only one end would wait for the other one
        let mut pipe = File::options()
            .read(true)
            .write(true)
            .open(&path)
            .ok()?;
        pipe.write_all(&vec![b'+'; threads.min(MAX_THREADS)]).ok()?;
        Some(Self { path, _pipe: pipe })
    }

    /// Gets the variable that tells rustc about the pipe.
    pub fn variable(&self) -> (&'static str, String) {
        ("CARGO_MAKEFLAGS", format!("-j --jobserver-auth=fifo:{}", self.path.display()))
    }
}

impl Drop for JobServer {
    /// Deletes the pipe with its folder.
    fn drop(&mut self) {
        if let Some(folder) = self.path.parent() { let _ = fs::remove_dir_all(folder); }
    }
}

/// Reads a number of jobs like cargo does.
///
/// # Parameters
/// * value: A number, `default` for one job per core, or a negative number for that many less.
///
/// # Errors
/// * The value is 0 or not a number.
pub fn parse_jobs(value: &str) -> anyhow::Result<usize> {
    let cores = thread::available_parallelism().map_or(1, usize::from);
    if value == "default" { return Ok(cores) }
    let number: i32 = value
        .parse()
        .with_context(|| format!("The number of jobs cannot be {value:?}, use a number or \"default\""))?;
    anyhow::ensure!(number != 0, "The number of jobs cannot be 0");
    let count = number.unsigned_abs() as usize;
    Ok(if number > 0 { count } else { cores.saturating_sub(count).max(1) })
}

/// Runs steps at the same time, each one after the steps it needs.  Returns the result of every step.
///
/// After the first error nothing new starts.  What already runs can finish, so its result is not lost.
///
/// # Parameters
/// * needs: For every step, the steps that have to be done before it.
/// * jobs: Slots that the steps use.
/// * run: Creates the work of a step.
///
/// # Errors
/// * The first error of a step.
/// * Some steps wait for each other.
pub async fn run_steps<'a, T>(
    needs: &[&[usize]],
    jobs: &Jobs,
    run: impl Fn(usize) -> StepFuture<'a, T>
) -> anyhow::Result<Vec<T>> {
    // find out which steps can start
    let mut missing = needs.iter().map(|needs| needs.len()).collect::<Vec<_>>();
    let mut dependents = vec![Vec::new(); needs.len()];
    for (index, needs) in needs.iter().enumerate() {
        for need in *needs { dependents[*need].push(index); }
    }
    let mut active = (0..needs.len())
        .filter(|index| missing[*index] == 0)
        .map(|index| (index, run(index)))
        .collect::<Vec<_>>();

    // the steps borrow the builder, so they all have to be part of this task
    let mut results = needs.iter().map(|_| None).collect::<Vec<_>>();
    let mut error = None;
    poll_fn(|context| {
        let mut position = 0;
        while position < active.len() {
            let Poll::Ready(result) = active[position].1.as_mut().poll(context) else { position += 1; continue };
            let (index, _) = active.remove(position);
            match result {
                Ok(result) => results[index] = Some(result),
                Err(first) if error.is_none() => {
                    error = Some(first);
                    jobs.stop();
                },
                Err(_) => {}
            }
            if error.is_some() { continue }

            // new steps are at the end, so this pass starts them too
            for dependent in &dependents[index] {
                missing[*dependent] -= 1;
                if missing[*dependent] == 0 { active.push((*dependent, run(*dependent))); }
            }
        }

        // the others only wait for a slot or for another build
        let is_stopped = error.is_some() && !jobs.is_running();
        if active.is_empty() || is_stopped { Poll::Ready(()) } else { Poll::Pending }
    }).await;

    if let Some(error) = error { return Err(error) }
    results
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .context("Some packages depend on each other")
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, time::Duration};

    use super::*;
    use crate::resolver::test_packages::message;

    /// Runs steps that take a moment, returns when each one started and ended.  The step `failing` fails.
    async fn run(needs: &[&[usize]], count: usize, failing: Option<usize>) -> (anyhow::Result<Vec<usize>>, Vec<String>) {
        let events = RefCell::new(Vec::new());
        let jobs = Jobs::new(count);
        let result = run_steps(needs, &jobs, |index| {
            let (events, jobs) = (&events, &jobs);
            Box::pin(async move {
                let _job = jobs.start().await?;
                events.borrow_mut().push(format!("+{index}"));
                tokio::time::sleep(Duration::from_millis(20 * (index as u64 + 1))).await;
                events.borrow_mut().push(format!("-{index}"));
                anyhow::ensure!(failing != Some(index), "step {index} failed");
                Ok(index)
            })
        }).await;
        (result, events.into_inner())
    }

    #[tokio::test]
    async fn steps_run_together_but_after_what_they_need() -> anyhow::Result<()> {
        let needs: [&[usize]; 4] = [&[], &[], &[0], &[1, 2]];
        let (results, events) = run(&needs, 4, None).await;
        assert_eq!(results?, [0, 1, 2, 3]);
        assert_eq!(events, ["+0", "+1", "-0", "+2", "-1", "-2", "+3", "-3"]);

        // a single job never overlaps
        let (_, events) = run(&needs, 1, None).await;
        assert!(events.chunks(2).all(|pair| pair[0][1..] == pair[1][1..]), "{events:?}");
        assert!(message(run(&[&[1], &[0]], 1, None).await.0).contains("depend on each other"));
        Ok(())
    }

    #[tokio::test]
    async fn nothing_starts_after_an_error() {
        let needs: [&[usize]; 5] = [&[], &[], &[], &[], &[1]];
        let (result, events) = run(&needs, 2, Some(0)).await;
        assert!(message(result).contains("step 0 failed"));

        // the second step already runs, so it can finish
        assert_eq!(events, ["+0", "+1", "-0", "-1"]);
    }

    #[test]
    fn numbers_of_jobs_are_read_like_in_cargo() -> anyhow::Result<()> {
        let cores = parse_jobs("default")?;
        assert_eq!((parse_jobs("3")?, parse_jobs("-10000")?), (3, 1));
        assert_eq!(parse_jobs("-1")?, (cores - 1).max(1));
        for value in ["0", "many", "", "99999999999999999999"] { assert!(parse_jobs(value).is_err(), "{value}"); }
        Ok(())
    }

    #[test]
    #[cfg(unix)]
    fn a_job_server_has_a_byte_for_every_thread() -> anyhow::Result<()> {
        use std::io::Read;
        use crate::resolver::test_packages::test_folder;

        let folder = test_folder("jobserver")?;
        let server = JobServer::create(&folder, 3).context("Failed to create the pipe")?;
        let mut content = [0; 3];
        File::options().read(true).write(true).open(folder.join("jobserver"))?.read_exact(&mut content)?;
        assert_eq!(&content, b"+++");
        drop(server);
        assert!(!folder.exists());
        Ok(())
    }
}
