//! Two documents, two threads, two pools, one restyle each — at the same
//! time.
//!
//! Style traversals used to be serialized against each other by a
//! process-wide mutex, because they shared Stylo's one global thread pool and
//! a worker waiting on its own scope will run another traversal's chunk on a
//! thread whose bloom filter and style-sharing cache are already borrowed.
//! Per-thread pools make the thread sets disjoint instead, and these tests
//! are the claim that follows from that: concurrent flushes overlap, and
//! neither one's workers ever appear in the other's.

use std::collections::HashSet;
use std::num::NonZeroUsize;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::ThreadId;
use std::time::Duration;

use euclid::{Scale, Size2D};
use stylo::device::servo::FontMetricsProvider;
use stylo::font_metrics::FontMetrics;
use stylo::media_queries::MediaType;
use stylo::properties::ComputedValues;
use stylo::properties::style_structs::Font;
use stylo::queries::values::PrefersColorScheme;
use stylo::servo::media_features::PointerCapabilities;
use stylo::values::computed::font::GenericFontFamily;
use stylo::values::computed::{CSSPixelLength, Length};
use stylo::values::specified::font::QueryFontMetricsFlags;
use stylo_traits::{CSSPixel, DevicePixel};
use terminus::link::{Device, Document, NodeId, StylePool, StylesheetOrigin, standards_device};

const RENDEZVOUS_TIMEOUT: Duration = Duration::from_secs(20);

const WITNESS_BASE_FONT_SIZE_PX: f32 = 20.0;

#[derive(Debug, Default)]
struct Rendezvous {
    arrived: Mutex<usize>,
    released: Condvar,
    timed_out: AtomicBool,
}

impl Rendezvous {
    fn meet(&self) {
        let mut arrived = self.arrived.lock().expect("rendezvous count");
        *arrived += 1;
        if *arrived >= 2 {
            self.released.notify_all();
            return;
        }
        let (_guard, timeout) = self
            .released
            .wait_timeout_while(arrived, RENDEZVOUS_TIMEOUT, |arrived| *arrived < 2)
            .expect("rendezvous count");
        if timeout.timed_out() {
            self.timed_out.store(true, Ordering::Release);
        }
    }

    fn met(&self) -> bool {
        !self.timed_out.load(Ordering::Acquire)
    }
}

#[derive(Debug)]
struct WitnessProvider {
    threads: Arc<Mutex<HashSet<ThreadId>>>,
    rendezvous: Arc<Rendezvous>,
    met: AtomicBool,
}

impl FontMetricsProvider for WitnessProvider {
    fn query_font_metrics(
        &self,
        _vertical: bool,
        _font: &Font,
        base_size: CSSPixelLength,
        _flags: QueryFontMetricsFlags,
    ) -> FontMetrics {
        self.threads
            .lock()
            .expect("witnessed threads")
            .insert(std::thread::current().id());
        if !self.met.swap(true, Ordering::AcqRel) {
            self.rendezvous.meet();
        }
        FontMetrics {
            ascent: Length::new(base_size.px()),
            ..FontMetrics::default()
        }
    }

    fn base_size_for_generic(&self, _generic: GenericFontFamily) -> Length {
        self.threads
            .lock()
            .expect("witnessed threads")
            .insert(std::thread::current().id());
        if !self.met.swap(true, Ordering::AcqRel) {
            self.rendezvous.meet();
        }
        Length::new(WITNESS_BASE_FONT_SIZE_PX)
    }
}

fn witness_device(provider: WitnessProvider) -> Device {
    standards_device(
        MediaType::screen(),
        Size2D::<f32, CSSPixel>::new(800.0, 600.0),
        Size2D::<f32, CSSPixel>::new(800.0, 600.0),
        Scale::<f32, CSSPixel, DevicePixel>::new(1.0),
        Box::new(provider),
        ComputedValues::initial_values_with_font_override(Font::initial_values()),
        PrefersColorScheme::Light,
        PointerCapabilities::empty(),
        PointerCapabilities::empty(),
    )
}

fn pool(threads: usize) -> StylePool {
    StylePool::with_threads(NonZeroUsize::new(threads).expect("a positive worker count"))
        .expect("style workers start")
}

fn wide_page(document: &mut Document<()>, elements: usize) -> Vec<NodeId> {
    document.add_stylesheet("div { font-size: medium; }", StylesheetOrigin::Author);
    let root = document.document_element().id();
    (0..elements)
        .map(|_| {
            let child = document.create_element("div", ());
            document.append_child(root, child);
            child
        })
        .collect()
}

#[test]
fn two_documents_restyle_at_the_same_time() {
    let rendezvous = Arc::new(Rendezvous::default());
    let witnesses: [Arc<Mutex<HashSet<ThreadId>>>; 2] = Default::default();

    let flushers: Vec<_> = witnesses
        .iter()
        .map(|threads| {
            let threads = Arc::clone(threads);
            let rendezvous = Arc::clone(&rendezvous);
            std::thread::spawn(move || {
                let device = witness_device(WitnessProvider {
                    threads,
                    rendezvous,
                    met: AtomicBool::new(false),
                });
                let mut document = Document::new(device, "page", ());
                document.set_style_pool(Rc::new(pool(2)));
                let children = wide_page(&mut document, 64);
                document.layout();
                let sizes: Vec<f32> = children
                    .iter()
                    .map(|id| {
                        document
                            .get(*id)
                            .expect("the child is live")
                            .computed_style()
                            .expect("the child is styled")
                            .slow_clone_font_size()
                            .computed_size()
                            .px()
                    })
                    .collect();
                (sizes, std::thread::current().id())
            })
        })
        .collect();

    let outcomes: Vec<_> = flushers
        .into_iter()
        .map(|flusher| flusher.join().expect("the flushing thread finished"))
        .collect();

    assert!(
        rendezvous.met(),
        "both traversals were inside `traverse_dom` at once"
    );
    for (sizes, _) in &outcomes {
        assert_eq!(sizes.len(), 64);
        assert!(
            sizes
                .iter()
                .all(|size| (size - WITNESS_BASE_FONT_SIZE_PX).abs() < f32::EPSILON),
            "every element restyled: {sizes:?}"
        );
    }

    let [first, second] = witnesses;
    let first = first.lock().expect("witnessed threads").clone();
    let second = second.lock().expect("witnessed threads").clone();
    assert!(!first.is_empty() && !second.is_empty());
    assert!(
        first.is_disjoint(&second),
        "no worker served both documents: {first:?} vs {second:?}"
    );
    let [(_, first_flusher), (_, second_flusher)] = outcomes.as_slice() else {
        unreachable!("two documents were flushed")
    };
    assert!(
        first.contains(first_flusher) && second.contains(second_flusher),
        "each flushing thread is index zero of its own pool, so it does style \
         work itself: {first:?} has {first_flusher:?}, {second:?} has {second_flusher:?}"
    );
    assert!(
        !first.contains(second_flusher) && !second.contains(first_flusher),
        "membership does not cross: neither flusher serves the other's document"
    );
}

#[test]
fn two_documents_on_one_thread_share_one_pool() {
    let (sizes, witnesses, workers, flusher) = std::thread::spawn(|| {
        let shared = Rc::new(pool(2));
        let workers = shared.thread_count();
        let mut sizes = Vec::new();
        let mut witnesses = Vec::new();
        for _ in 0..2 {
            let threads: Arc<Mutex<HashSet<ThreadId>>> = Arc::default();
            let device = witness_device(WitnessProvider {
                threads: Arc::clone(&threads),
                rendezvous: Arc::new(Rendezvous::default()),
                met: AtomicBool::new(true),
            });
            let mut document = Document::new(device, "page", ());
            document.set_style_pool(Rc::clone(&shared));
            let children = wide_page(&mut document, 64);
            document.layout();
            sizes.push(
                children
                    .iter()
                    .map(|id| {
                        document
                            .get(*id)
                            .expect("the child is live")
                            .computed_style()
                            .expect("the child is styled")
                            .slow_clone_font_size()
                            .computed_size()
                            .px()
                    })
                    .collect::<Vec<f32>>(),
            );
            witnesses.push(threads.lock().expect("witnessed threads").clone());
        }
        (sizes, witnesses, workers, std::thread::current().id())
    })
    .join()
    .expect("the flushing thread finished");

    for document in &sizes {
        assert_eq!(document.len(), 64);
        assert!(
            document
                .iter()
                .all(|size| (size - WITNESS_BASE_FONT_SIZE_PX).abs() < f32::EPSILON),
            "every element restyled: {document:?}"
        );
    }
    let [first, second] = witnesses.as_slice() else {
        unreachable!("two documents were flushed")
    };
    assert!(
        first.contains(&flusher) && second.contains(&flusher),
        "one flushing thread is index zero for both: {first:?}, {second:?}"
    );
    assert!(
        first.union(second).count() <= workers,
        "both documents drew from the one {workers}-thread pool: {first:?} and {second:?}"
    );
}

#[test]
fn a_thread_cannot_take_over_a_second_pool() {
    std::thread::spawn(|| {
        let first = pool(2);
        drop(first);
        let error = StylePool::with_threads(NonZeroUsize::new(2).expect("a positive count"))
            .expect_err("the takeover is permanent, so dropping does not release the thread");
        assert!(
            matches!(error, terminus::link::StylePoolError::ThreadAlreadyPooled),
            "the refusal is named rather than reported as a spawn failure: {error}"
        );
    })
    .join()
    .expect("the probing thread finished");
}

#[test]
fn a_document_without_a_pool_traverses_on_the_flushing_thread() {
    let rendezvous = Arc::new(Rendezvous::default());
    let threads: Arc<Mutex<HashSet<ThreadId>>> = Arc::default();
    let device = witness_device(WitnessProvider {
        threads: Arc::clone(&threads),
        rendezvous: Arc::clone(&rendezvous),
        met: AtomicBool::new(true),
    });
    let mut document = Document::new(device, "page", ());
    wide_page(&mut document, 32);
    document.layout();

    let witnessed = threads.lock().expect("witnessed threads").clone();
    assert_eq!(
        witnessed,
        HashSet::from([std::thread::current().id()]),
        "with no pool the traversal never leaves the thread that flushed it"
    );
}

#[test]
fn a_pool_wider_than_stylo_indexes_is_refused() {
    let threads =
        NonZeroUsize::new(terminus::link::MAX_STYLE_THREADS + 1).expect("a positive worker count");
    let error = StylePool::with_threads(threads).expect_err("the ceiling is enforced");
    assert!(
        error
            .to_string()
            .contains(&terminus::link::MAX_STYLE_THREADS.to_string()),
        "the ceiling is named: {error}"
    );
}

#[test]
fn the_pool_size_is_stylos_own_heuristic() {
    let sizes: Vec<_> = [1_usize, 2, 3, 4, 8, 10, 16, 64]
        .into_iter()
        .map(|available| {
            (
                available,
                StylePool::thread_count_for(available).map(NonZeroUsize::get),
            )
        })
        .collect();
    assert_eq!(
        sizes,
        vec![
            (1, None),
            (2, None),
            (3, Some(2)),
            (4, Some(3)),
            (8, Some(6)),
            (10, Some(6)),
            (16, Some(6)),
            (64, Some(6)),
        ],
        "three quarters of the machine, capped at MAX_STYLE_THREADS, nothing below two"
    );
    assert!(
        sizes
            .iter()
            .all(|(_, count)| count.is_none_or(|count| count <= terminus::link::MAX_STYLE_THREADS)),
        "the cap is never exceeded, so ScopedTLS is never indexed past its end"
    );
}

#[test]
fn worker_pool_does_not_bind_callers_and_reuses_workers_across_sequential_threads() {
    let spawner = std::thread::current().id();
    let shared = Arc::new(
        StylePool::worker_pool(NonZeroUsize::new(2).expect("a positive worker count"))
            .expect("worker pool starts"),
    );
    assert_eq!(shared.thread_count(), 2);

    let mut witnesses = Vec::new();
    let mut callers = Vec::new();
    for _ in 0..2 {
        let shared = Arc::clone(&shared);
        let (sizes, seen, caller) = std::thread::spawn(move || {
            let threads: Arc<Mutex<HashSet<ThreadId>>> = Arc::default();
            let device = witness_device(WitnessProvider {
                threads: Arc::clone(&threads),
                rendezvous: Arc::new(Rendezvous::default()),
                met: AtomicBool::new(true),
            });
            let mut document = Document::new(device, "page", ());
            document.set_shared_style_pool(shared);
            let children = wide_page(&mut document, 64);
            document.layout();
            let sizes: Vec<f32> = children
                .iter()
                .map(|id| {
                    document
                        .get(*id)
                        .expect("the child is live")
                        .computed_style()
                        .expect("the child is styled")
                        .slow_clone_font_size()
                        .computed_size()
                        .px()
                })
                .collect();
            (
                sizes,
                threads.lock().expect("witnessed threads").clone(),
                std::thread::current().id(),
            )
        })
        .join()
        .expect("the flushing thread finished");

        assert_eq!(sizes.len(), 64);
        assert!(
            sizes
                .iter()
                .all(|size| (size - WITNESS_BASE_FONT_SIZE_PX).abs() < f32::EPSILON),
            "every element restyled: {sizes:?}"
        );
        witnesses.push(seen);
        callers.push(caller);
    }

    let [first, second] = witnesses.as_slice() else {
        unreachable!("two documents were flushed")
    };
    assert!(!first.is_empty() && !second.is_empty());
    assert!(!first.contains(&spawner) && !second.contains(&spawner));
    for caller in &callers {
        assert!(!first.contains(caller) && !second.contains(caller));
    }
    assert!(
        first.union(second).count() <= 2,
        "both sequential threads reused the same 2-worker pool: {first:?} and {second:?}"
    );
    // Spawner was never bound into rayon, so a detached or attached pool can still be built here.
    let second_detached =
        StylePool::worker_pool(NonZeroUsize::new(2).expect("a positive worker count"))
            .expect("creating a worker pool never binds the calling thread");
    drop(second_detached);
}

#[test]
fn shared_worker_pool_serializes_concurrent_flushes_safely() {
    let shared = Arc::new(
        StylePool::worker_pool(NonZeroUsize::new(2).expect("a positive worker count"))
            .expect("worker pool starts"),
    );

    let flushers: Vec<_> = (0..2)
        .map(|_| {
            let shared = Arc::clone(&shared);
            std::thread::spawn(move || {
                let threads: Arc<Mutex<HashSet<ThreadId>>> = Arc::default();
                let device = witness_device(WitnessProvider {
                    threads: Arc::clone(&threads),
                    rendezvous: Arc::new(Rendezvous::default()),
                    met: AtomicBool::new(true),
                });
                let mut document = Document::new(device, "page", ());
                document.set_shared_style_pool(shared);
                let children = wide_page(&mut document, 64);
                document.layout();
                children
                    .iter()
                    .map(|id| {
                        document
                            .get(*id)
                            .expect("the child is live")
                            .computed_style()
                            .expect("the child is styled")
                            .slow_clone_font_size()
                            .computed_size()
                            .px()
                    })
                    .collect::<Vec<f32>>()
            })
        })
        .collect();

    for flusher in flushers {
        let sizes = flusher
            .join()
            .expect("concurrent flushes on a shared worker pool do not double-borrow TLS");
        assert_eq!(sizes.len(), 64);
        assert!(
            sizes
                .iter()
                .all(|size| (size - WITNESS_BASE_FONT_SIZE_PX).abs() < f32::EPSILON)
        );
    }
}
