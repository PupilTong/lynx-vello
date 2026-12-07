//! The worker threads one thread's style traversals run on.
//!
//! A pool belongs to exactly one thread, and that is the whole point of it.
//! Stylo's bloom filter and style-sharing cache borrow a leaked per-OS-thread
//! `AtomicRefCell`, and a traversal keeps every worker's borrows until it
//! returns. A rayon worker waiting on its own scope runs any job it finds, so
//! on a shared pool a chunk of a second traversal can build a second context
//! on a thread already holding the borrows, and panic.
//!
//! Disjoint thread sets make that unrepresentable rather than guarded. A pool
//! never leaves the thread that built it, so the documents sharing a pool are
//! exactly those flushing on one thread, which cannot drive two traversals at
//! once. No two threads share a worker, which is what lets two views restyle
//! at the same time.
//!
//! The flushing thread is index zero of its own pool, taken over in place by
//! rayon's `use_current_thread`, so Stylo runs the root inline and spills to
//! workers only when a level is wide. That is what Stylo's own global pool
//! did, and what Gecko relies on, so a lone document restyles with the same
//! parallelism as before pools became per-thread.
//!
//! It is not free. Rayon leaks the takeover's `WorkerThread` and `Registry`
//! (about 25 KB for a six-thread pool, once per pool), and a thread that has
//! taken over one pool can never take over another. Both are affordable only
//! because a pool is built once on a `bobcat-main` that is created fresh and
//! dies with its views. Rayon refuses a second pool on one thread, which is
//! why the pool is the thread's rather than any one document's.
//!
//! A host whose `bobcat-main` thread is replaced across navigations (such as
//! `bobcat-wasm`) builds a detached pool instead, without
//! `use_current_thread`, so no calling thread is permanently bound and the
//! pool can serve successive `bobcat-main` threads. Because an old group's
//! asynchronous teardown can overlap a new group's first traversal, each pool
//! carries a traversal lock so two traversals never run on its workers at
//! once.

use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::{fmt, io};

use stylo::parallel::STYLE_THREAD_STACK_SIZE_KB;
use stylo::thread_state;

pub const MAX_STYLE_THREADS: usize = 6;

static NEXT_STYLE_POOL: AtomicU64 = AtomicU64::new(0);

#[derive(Debug)]
pub enum StylePoolError {
    TooManyThreads(usize),
    Spawn(String),
    ThreadAlreadyPooled,
}

impl fmt::Display for StylePoolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooManyThreads(threads) => write!(
                formatter,
                "a style pool holds at most {MAX_STYLE_THREADS} threads, not {threads}"
            ),
            Self::Spawn(message) => write!(formatter, "a style worker failed to start: {message}"),
            Self::ThreadAlreadyPooled => formatter.write_str(
                "this thread is already part of a style pool, and rayon's takeover is permanent",
            ),
        }
    }
}

impl std::error::Error for StylePoolError {}

pub struct StyleWorker(rayon::ThreadBuilder);

impl fmt::Debug for StyleWorker {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("StyleWorker")
            .field("name", &self.name())
            .field("stack_size", &self.stack_size())
            .finish()
    }
}

impl StyleWorker {
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        self.0.name()
    }

    #[must_use]
    pub fn stack_size(&self) -> Option<usize> {
        self.0.stack_size()
    }

    pub fn run(self) {
        self.0.run();
    }
}

#[derive(Debug)]
pub struct StylePool {
    pool: rayon::ThreadPool,
    traversal_lock: Mutex<()>,
}

impl StylePool {
    #[must_use]
    pub fn thread_count_for(available: usize) -> Option<NonZeroUsize> {
        NonZeroUsize::new((available * 3 / 4).min(MAX_STYLE_THREADS))
            .filter(|count| count.get() > 1)
    }

    #[must_use]
    pub fn default_thread_count() -> Option<NonZeroUsize> {
        Self::thread_count_for(std::thread::available_parallelism().ok()?.get())
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn with_threads(threads: NonZeroUsize) -> Result<Self, StylePoolError> {
        Self::with_spawn_handler(threads, spawn_os_thread)
    }

    #[cfg(not(target_arch = "wasm32"))]
    pub fn worker_pool(threads: NonZeroUsize) -> Result<Self, StylePoolError> {
        Self::worker_pool_with_spawn_handler(threads, spawn_os_thread)
    }

    pub fn with_spawn_handler<S>(threads: NonZeroUsize, spawn: S) -> Result<Self, StylePoolError>
    where
        S: FnMut(StyleWorker) -> io::Result<()>,
    {
        Self::build_pool(threads, true, spawn)
    }

    pub fn worker_pool_with_spawn_handler<S>(
        threads: NonZeroUsize,
        spawn: S,
    ) -> Result<Self, StylePoolError>
    where
        S: FnMut(StyleWorker) -> io::Result<()>,
    {
        Self::build_pool(threads, false, spawn)
    }

    fn build_pool<S>(
        threads: NonZeroUsize,
        use_current_thread: bool,
        mut spawn: S,
    ) -> Result<Self, StylePoolError>
    where
        S: FnMut(StyleWorker) -> io::Result<()>,
    {
        let threads = threads.get();
        if threads > MAX_STYLE_THREADS {
            return Err(StylePoolError::TooManyThreads(threads));
        }
        let id = NEXT_STYLE_POOL.fetch_add(1, Ordering::Relaxed);
        let mut builder = rayon::ThreadPoolBuilder::new()
            .num_threads(threads)
            .thread_name(move |index| format!("StyleThread#{id}.{index}"))
            .start_handler(|_| thread_state::initialize_layout_worker_thread())
            .stack_size(STYLE_THREAD_STACK_SIZE_KB * 1024)
            .spawn_handler(move |thread| spawn(StyleWorker(thread)));
        if use_current_thread {
            builder = builder.use_current_thread();
        }
        let pool = builder.build().map_err(|error| {
            if error
                .to_string()
                .contains("already part of another thread pool")
            {
                StylePoolError::ThreadAlreadyPooled
            } else {
                StylePoolError::Spawn(error.to_string())
            }
        })?;
        Ok(Self {
            pool,
            traversal_lock: Mutex::new(()),
        })
    }

    #[must_use]
    pub fn thread_count(&self) -> usize {
        self.pool.current_num_threads()
    }

    pub(crate) fn lock_traversal(&self) -> MutexGuard<'_, ()> {
        self.traversal_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) const fn rayon(&self) -> &rayon::ThreadPool {
        &self.pool
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn spawn_os_thread(worker: StyleWorker) -> io::Result<()> {
    let mut builder = std::thread::Builder::new();
    if let Some(name) = worker.name() {
        builder = builder.name(name.to_owned());
    }
    if let Some(stack_size) = worker.stack_size() {
        builder = builder.stack_size(stack_size);
    }
    builder.spawn(move || worker.run()).map(|_| ())
}
