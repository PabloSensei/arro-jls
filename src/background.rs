//! Low-priority background diagnostics for closed workspace files.
//!
//! A single worker thread parses one closed file at a time and sends the
//! diagnostics of that file back to the main loop. The queue is bounded and
//! coalesces repeated requests for the same file; results carry a generation so
//! that answers computed for an older workspace state are dropped.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

use serde_json::Value;

use crate::server::Event;

const MAX_QUEUE: usize = 8000;
/// The worker analyses files with full type inference. The type arena and the
/// class caches are thread-local, so the worker can drop its whole analysis
/// state periodically without affecting open documents on the main thread.
const STORE_RESET_FILES: usize = 16;

fn reset_worker_state() {
    crate::typeenv::clear_workspace_classes();
    crate::types::reset_store();
}

struct Job {
    generation: u64,
    files: Vec<(String, PathBuf, u64)>,
    unresolved: bool,
    inspections: HashMap<String, String>,
    replace: bool,
}

pub(crate) struct Result {
    pub generation: u64,
    pub revision: u64,
    pub uri: String,
    pub diagnostics: Vec<Value>,
    pub open: bool,
    pub version: Option<i64>,
}

pub(crate) struct OpenJob {
    pub uri: String,
    pub document: Arc<crate::server::Document>,
    pub workspace_known: bool,
    pub unresolved: bool,
    pub inspections: HashMap<String, String>,
    pub generation: u64,
    pub version: Option<i64>,
}

pub(crate) struct VerifyJob {
    pub uri: String,
    pub document: Arc<crate::server::Document>,
    pub workspace_known: bool,
    pub unresolved: bool,
    pub inspections: HashMap<String, String>,
    pub token: u64,
    pub version: Option<i64>,
}

pub(crate) struct VerifyResult {
    pub uri: String,
    pub token: u64,
    pub version: Option<i64>,
    pub diagnostics: Vec<Value>,
}

pub(crate) struct Background {
    tx: Sender<Job>,
    open_tx: Sender<OpenJob>,
    verify_tx: Sender<VerifyJob>,
}

impl Background {
    pub(crate) fn new(events: Sender<Event>) -> Self {
        let (tx, jobs) = mpsc::channel::<Job>();
        let (open_tx, open_jobs) = mpsc::channel::<OpenJob>();
        let open_events = events.clone();
        let (verify_tx, verify_jobs) = mpsc::channel::<VerifyJob>();
        let verify_events = events.clone();
        let _ = std::thread::Builder::new()
            .name("arro-diagnostics".to_owned())
            .stack_size(32 * 1024 * 1024)
            .spawn(move || worker(jobs, events));
        let _ = std::thread::Builder::new()
            .name("arro-open-diagnostics".to_owned())
            .stack_size(32 * 1024 * 1024)
            .spawn(move || open_worker(open_jobs, open_events));
        let _ = std::thread::Builder::new()
            .name("arro-verify-diagnostics".to_owned())
            .stack_size(32 * 1024 * 1024)
            .spawn(move || verify_worker(verify_jobs, verify_events));
        Self {
            tx,
            open_tx,
            verify_tx,
        }
    }

    pub(crate) fn submit_open(&self, job: OpenJob) {
        let _ = self.open_tx.send(job);
    }

    pub(crate) fn submit_verify(&self, job: VerifyJob) {
        let _ = self.verify_tx.send(job);
    }

    pub(crate) fn submit_full(
        &self,
        generation: u64,
        files: Vec<(String, PathBuf, u64)>,
        unresolved: bool,
        inspections: HashMap<String, String>,
    ) {
        let _ = self.tx.send(Job {
            generation,
            files,
            unresolved,
            inspections,
            replace: true,
        });
    }

    pub(crate) fn submit_files(
        &self,
        generation: u64,
        files: Vec<(String, PathBuf, u64)>,
        unresolved: bool,
        inspections: HashMap<String, String>,
    ) {
        if files.is_empty() {
            return;
        }
        let _ = self.tx.send(Job {
            generation,
            files,
            unresolved,
            inspections,
            replace: false,
        });
    }
}

fn apply_job(
    job: Job,
    generation: &mut u64,
    unresolved: &mut bool,
    inspections: &mut HashMap<String, String>,
    queue: &mut VecDeque<(String, PathBuf, u64)>,
    pending: &mut HashSet<String>,
) {
    if job.generation < *generation {
        return;
    }
    if job.generation > *generation || job.replace {
        *generation = job.generation.max(*generation);
        *unresolved = job.unresolved;
        *inspections = job.inspections.clone();
        if job.replace {
            queue.clear();
            pending.clear();
        }
    } else {
        *unresolved = job.unresolved;
        *inspections = job.inspections.clone();
    }
    for (uri, path, revision) in job.files {
        if queue.len() >= MAX_QUEUE && !pending.contains(&uri) {
            break;
        }
        if pending.insert(uri.clone()) {
            queue.push_back((uri, path, revision));
        } else if let Some(entry) = queue.iter_mut().find(|entry| entry.0 == uri) {
            // A newer request for the same file supersedes the queued one.
            entry.1 = path;
            entry.2 = revision;
        }
    }
}

fn worker(jobs: Receiver<Job>, events: Sender<Event>) {
    let mut queue: VecDeque<(String, PathBuf, u64)> = VecDeque::new();
    let mut pending: HashSet<String> = HashSet::new();
    let mut generation = 0u64;
    let mut unresolved = true;
    let mut inspections: HashMap<String, String> = HashMap::new();
    let mut analyzed_since_reset = 0usize;
    loop {
        loop {
            match jobs.try_recv() {
                Ok(job) => apply_job(
                    job,
                    &mut generation,
                    &mut unresolved,
                    &mut inspections,
                    &mut queue,
                    &mut pending,
                ),
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    if queue.is_empty() {
                        return;
                    }
                    break;
                }
            }
        }
        if let Some((uri, path, revision)) = queue.pop_front() {
            pending.remove(&uri);
            let computed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if crate::panic_guard::test_marker(&uri) {
                    panic!("test background panic");
                }
                crate::server::background_diagnostics(&uri, &path, unresolved, &inspections)
            }));
            let diagnostics = match computed {
                Ok(diagnostics) => diagnostics,
                Err(_) => {
                    reset_worker_state();
                    analyzed_since_reset = 0;
                    std::thread::yield_now();
                    continue;
                }
            };
            if let Some(diagnostics) = diagnostics
                && events
                    .send(Event::Background(Result {
                        generation,
                        revision,
                        uri,
                        diagnostics,
                        open: false,
                        version: None,
                    }))
                    .is_err()
            {
                return;
            }
            analyzed_since_reset += 1;
            if analyzed_since_reset >= STORE_RESET_FILES {
                reset_worker_state();
                analyzed_since_reset = 0;
            }
            // Give the main loop priority between files.
            std::thread::yield_now();
            continue;
        }
        reset_worker_state();
        analyzed_since_reset = 0;
        // The queue is empty: wait for new work without a timer.
        match jobs.recv() {
            Ok(job) => apply_job(
                job,
                &mut generation,
                &mut unresolved,
                &mut inspections,
                &mut queue,
                &mut pending,
            ),
            Err(_) => return,
        }
    }
}

fn open_worker(jobs: Receiver<OpenJob>, events: Sender<Event>) {
    for job in jobs {
        let computed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if crate::panic_guard::test_marker(&job.uri) {
                panic!("test open diagnostics panic");
            }
            crate::server::open_document_diagnostics(
                &job.uri,
                &job.document,
                job.workspace_known,
                job.unresolved,
                &job.inspections,
            )
        }));
        let diagnostics = match computed {
            Ok(diagnostics) => diagnostics,
            Err(_) => {
                reset_worker_state();
                Vec::new()
            }
        };
        if events
            .send(Event::Background(Result {
                generation: job.generation,
                revision: 0,
                uri: job.uri,
                diagnostics,
                open: true,
                version: job.version,
            }))
            .is_err()
        {
            return;
        }
    }
}

fn verify_worker(jobs: Receiver<VerifyJob>, events: Sender<Event>) {
    for job in jobs {
        let computed = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            if crate::panic_guard::test_marker(&job.uri) {
                panic!("test verify panic");
            }
            crate::server::verified_open_diagnostics(
                &job.uri,
                &job.document,
                job.workspace_known,
                job.unresolved,
                &job.inspections,
            )
        }));
        reset_worker_state();
        let Ok(diagnostics) = computed else {
            continue;
        };
        if events
            .send(Event::Verified(VerifyResult {
                uri: job.uri,
                token: job.token,
                version: job.version,
                diagnostics,
            }))
            .is_err()
        {
            return;
        }
    }
}
