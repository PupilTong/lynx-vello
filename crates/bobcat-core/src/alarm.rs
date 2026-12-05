//! Wasm's substitute for a time driver: an alarm queue driven on the embedder's
//! JS event loop via `setTimeout` / `clearTimeout`, with zero dedicated Worker.
//!
//! tokio's timer reads `std::time::Instant`, which panics on
//! wasm32-unknown-unknown, so no engine thread there can enable one. Neither
//! `bobcat-main` nor `bobcat-workers` returns to its own JS event loop while
//! parked inside `tokio::runtime::Runtime::block_on`, so scheduling `setTimeout`
//! on those Workers would never fire. Instead, the embedder's thread (the
//! Render Worker in `bobcat-wasm`, which runs `LynxGroup::new` /
//! `LynxGroup::with_style_pool` on an active JS event loop and already shares
//! the reference `ClockInstant` timeline) drives the single shared
//! `AlarmQueue` via `wasm_bindgen_futures::spawn_local`, waking engine-thread
//! `Waker`s cross-thread when deadlines come due.
//!
//! # Why a slot rather than a bare waker
//!
//! A registration outlives the poll that made it, so the two facts a driver
//! owes have to be readable from both ends of it. The state flag is what the
//! woken task reads instead of the clock — the engine thread's clock is aligned
//! to its starter's to within half a round trip ([`crate::clock`]), not
//! exactly, so a wake can land while the task's own reading of the time is
//! still behind the deadline, and a future that trusted the clock there would
//! return `Pending` without re-registering and never be woken again. The
//! cancellation the flag also carries is what keeps the heap bounded: a
//! `Sleep` that is dropped un-fired — which is every re-armed wait in the
//! engine — takes its entry out of the next sweep rather than leaving it to
//! fire into nothing.

use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, AtomicUsize, Ordering as Atomic};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use crate::clock::ClockInstant;

const ARMED: u8 = 0;
const FIRED: u8 = 1;
const CANCELLED: u8 = 2;

struct AlarmSlot {
    state: AtomicU8,
    waker: Mutex<Option<Waker>>,
}

impl AlarmSlot {
    fn state(&self) -> u8 {
        self.state.load(Atomic::Acquire)
    }

    fn fire(&self) -> Option<Waker> {
        self.state
            .compare_exchange(ARMED, FIRED, Atomic::AcqRel, Atomic::Relaxed)
            .ok()
            .and_then(|_| lock(&self.waker).take())
    }
}

struct Alarm {
    deadline: ClockInstant,
    slot: Arc<AlarmSlot>,
}

impl PartialEq for Alarm {
    fn eq(&self, other: &Self) -> bool {
        self.deadline == other.deadline
    }
}

impl Eq for Alarm {}

impl PartialOrd for Alarm {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Alarm {
    fn cmp(&self, other: &Self) -> Ordering {
        other.deadline.cmp(&self.deadline)
    }
}

#[derive(Default)]
struct Registry {
    arrivals: Mutex<Arrivals>,
    cancelled: AtomicUsize,
}

#[derive(Default)]
struct Arrivals {
    alarms: Vec<Alarm>,
    host_waker: Option<Waker>,
}

static ALARMS: OnceLock<Registry> = OnceLock::new();

#[cfg(target_arch = "wasm32")]
pub(crate) fn start() {
    wasm_driver::start();
}

fn registrations() -> &'static Registry {
    ALARMS.get_or_init(Registry::default)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|error| panic!("the alarm registry is poisoned: {error}"))
}

fn register(deadline: ClockInstant, waker: Waker) -> Arc<AlarmSlot> {
    let slot = Arc::new(AlarmSlot {
        state: AtomicU8::new(ARMED),
        waker: Mutex::new(Some(waker)),
    });
    let registry = registrations();
    let host_waker = {
        let mut arrivals = lock(&registry.arrivals);
        arrivals.alarms.push(Alarm {
            deadline,
            slot: Arc::clone(&slot),
        });
        arrivals.host_waker.take()
    };
    if let Some(waker) = host_waker {
        waker.wake();
    }
    slot
}

#[derive(Default)]
struct AlarmQueue {
    pending: BinaryHeap<Alarm>,
}

impl AlarmQueue {
    fn ingest(&mut self, incoming: Vec<Alarm>) {
        self.pending.extend(incoming);
    }

    fn fire_due(&mut self, registry: &Registry, now: ClockInstant) -> Option<ClockInstant> {
        while self
            .pending
            .peek()
            .is_some_and(|alarm| alarm.deadline <= now)
        {
            if let Some(waker) = self
                .pending
                .pop()
                .expect("the heap was just peeked at")
                .slot
                .fire()
            {
                waker.wake();
            }
        }
        sweep_cancelled(registry, &mut self.pending);
        while let Some(next) = self.pending.peek() {
            if next.slot.state() == ARMED {
                return Some(next.deadline);
            }
            self.pending.pop();
        }
        None
    }
}

fn sweep_cancelled(registry: &Registry, pending: &mut BinaryHeap<Alarm>) {
    let cancelled = registry.cancelled.load(Atomic::Relaxed);
    if cancelled <= pending.len() / 2 {
        return;
    }
    pending.retain(|alarm| alarm.slot.state() == ARMED);
    registry.cancelled.fetch_sub(cancelled, Atomic::Relaxed);
}

#[cfg(any(target_arch = "wasm32", test))]
fn delay_millis(remaining: Duration) -> i32 {
    if remaining.is_zero() {
        return 0;
    }
    let whole = remaining.as_millis();
    let whole_u64 = u64::try_from(whole).unwrap_or(u64::MAX);
    let rounded = if Duration::from_millis(whole_u64) < remaining {
        whole.saturating_add(1)
    } else {
        whole
    };
    i32::try_from(rounded).unwrap_or(i32::MAX).max(1)
}

#[cfg(any(target_arch = "wasm32", test))]
pub(crate) fn sleep_until(deadline: ClockInstant) -> Sleep {
    Sleep {
        deadline,
        slot: None,
    }
}

pub(crate) struct Sleep {
    deadline: ClockInstant,
    slot: Option<Arc<AlarmSlot>>,
}

impl Sleep {
    fn elapsed(&self) -> bool {
        ClockInstant::now() >= self.deadline
            || self.slot.as_ref().is_some_and(|slot| slot.state() == FIRED)
    }
}

impl Future for Sleep {
    type Output = ();

    fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        if this.elapsed() {
            return Poll::Ready(());
        }
        match &this.slot {
            Some(slot) if slot.state() == ARMED => {
                let mut held = lock(&slot.waker);
                if held
                    .as_ref()
                    .is_none_or(|waker| !waker.will_wake(context.waker()))
                {
                    *held = Some(context.waker().clone());
                }
            }
            _ => this.slot = Some(register(this.deadline, context.waker().clone())),
        }
        if this.elapsed() {
            return Poll::Ready(());
        }
        Poll::Pending
    }
}

impl Drop for Sleep {
    fn drop(&mut self) {
        let Some(slot) = self.slot.take() else {
            return;
        };
        if slot
            .state
            .compare_exchange(ARMED, CANCELLED, Atomic::AcqRel, Atomic::Relaxed)
            .is_err()
        {
            return;
        }
        *lock(&slot.waker) = None;
        if let Some(registry) = ALARMS.get() {
            registry.cancelled.fetch_add(1, Atomic::Relaxed);
        }
    }
}

#[cfg(target_arch = "wasm32")]
mod wasm_driver {
    use std::cell::{Cell, RefCell};
    use std::future::poll_fn;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicBool, Ordering as Atomic};
    use std::task::{Poll, Waker};

    use wasm_bindgen::JsCast;
    use wasm_bindgen::prelude::*;

    use super::{AlarmQueue, ClockInstant, Registry, delay_millis, lock, registrations};

    #[wasm_bindgen]
    extern "C" {
        #[wasm_bindgen(js_name = setTimeout, catch)]
        fn set_timeout(handler: &js_sys::Function, timeout_ms: i32) -> Result<JsValue, JsValue>;

        #[wasm_bindgen(js_name = clearTimeout, catch)]
        fn clear_timeout(handle: &JsValue) -> Result<(), JsValue>;
    }

    static STARTED: AtomicBool = AtomicBool::new(false);

    struct ArmedTimer {
        deadline: ClockInstant,
        handle: JsValue,
    }

    pub(super) fn start() {
        if !STARTED.swap(true, Atomic::AcqRel) {
            wasm_bindgen_futures::spawn_local(run(registrations()));
        }
    }

    async fn run(registry: &'static Registry) {
        let fired = Rc::new(Cell::new(false));
        let timeout_waker: Rc<RefCell<Option<Waker>>> = Rc::new(RefCell::new(None));
        let callback = Closure::<dyn Fn()>::new({
            let fired = Rc::clone(&fired);
            let timeout_waker = Rc::clone(&timeout_waker);
            move || {
                fired.set(true);
                if let Some(waker) = timeout_waker.borrow_mut().take() {
                    waker.wake();
                }
            }
        });
        let callback_fn: &js_sys::Function = callback.as_ref().unchecked_ref();
        let mut queue = AlarmQueue::default();
        let mut armed: Option<ArmedTimer> = None;

        loop {
            if fired.replace(false) {
                armed = None;
            }
            let incoming = {
                let mut arrivals = lock(&registry.arrivals);
                std::mem::take(&mut arrivals.alarms)
            };
            queue.ingest(incoming);

            let now = ClockInstant::now();
            let next_deadline = queue.fire_due(registry, now);

            armed = match (armed.take(), next_deadline) {
                (Some(current), Some(next)) if current.deadline == next => Some(current),
                (previous, Some(next)) => {
                    if let Some(previous) = previous {
                        let _ = clear_timeout(&previous.handle);
                    }
                    let delay = delay_millis(next.saturating_duration_since(now));
                    set_timeout(callback_fn, delay)
                        .ok()
                        .map(|handle| ArmedTimer {
                            deadline: next,
                            handle,
                        })
                }
                (Some(previous), None) => {
                    let _ = clear_timeout(&previous.handle);
                    None
                }
                (None, None) => None,
            };

            poll_fn(|cx| {
                if fired.get() {
                    return Poll::Ready(());
                }
                let mut arrivals = lock(&registry.arrivals);
                if !arrivals.alarms.is_empty() {
                    return Poll::Ready(());
                }
                if arrivals
                    .host_waker
                    .as_ref()
                    .is_none_or(|waker| !waker.will_wake(cx.waker()))
                {
                    arrivals.host_waker = Some(cx.waker().clone());
                }
                let mut held = timeout_waker.borrow_mut();
                if held
                    .as_ref()
                    .is_none_or(|waker| !waker.will_wake(cx.waker()))
                {
                    *held = Some(cx.waker().clone());
                }
                Poll::Pending
            })
            .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::task::{Context, Wake, Waker};

    use super::*;

    struct CountWake(AtomicUsize);

    impl Wake for CountWake {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::AcqRel);
        }
    }

    fn test_waker() -> (Arc<CountWake>, Waker) {
        let counter = Arc::new(CountWake(AtomicUsize::new(0)));
        let waker = Waker::from(Arc::clone(&counter));
        (counter, waker)
    }

    #[test]
    fn delay_millis_rounds_submillisecond_up_and_clamps() {
        assert_eq!(delay_millis(Duration::ZERO), 0);
        assert_eq!(delay_millis(Duration::from_nanos(1)), 1);
        assert_eq!(delay_millis(Duration::from_micros(999)), 1);
        assert_eq!(delay_millis(Duration::from_millis(1)), 1);
        assert_eq!(delay_millis(Duration::from_micros(1_001)), 2);
        assert_eq!(delay_millis(Duration::from_secs(u64::MAX)), i32::MAX);
    }

    #[test]
    fn due_alarms_fire_and_wake_while_future_ones_remain_armed() {
        let registry = Registry::default();
        let mut queue = AlarmQueue::default();
        let base = ClockInstant::now();
        let due_deadline = base + Duration::from_millis(10);
        let later_deadline = base + Duration::from_millis(50);

        let (due_count, due_waker) = test_waker();
        let (later_count, later_waker) = test_waker();
        let due_slot = Arc::new(AlarmSlot {
            state: AtomicU8::new(ARMED),
            waker: Mutex::new(Some(due_waker)),
        });
        let later_slot = Arc::new(AlarmSlot {
            state: AtomicU8::new(ARMED),
            waker: Mutex::new(Some(later_waker)),
        });

        queue.ingest(vec![
            Alarm {
                deadline: later_deadline,
                slot: Arc::clone(&later_slot),
            },
            Alarm {
                deadline: due_deadline,
                slot: Arc::clone(&due_slot),
            },
        ]);

        assert_eq!(queue.fire_due(&registry, base), Some(due_deadline));
        assert_eq!(due_count.0.load(Ordering::Acquire), 0);
        assert_eq!(later_count.0.load(Ordering::Acquire), 0);

        assert_eq!(
            queue.fire_due(&registry, due_deadline),
            Some(later_deadline)
        );
        assert_eq!(due_slot.state(), FIRED);
        assert_eq!(due_count.0.load(Ordering::Acquire), 1);
        assert_eq!(later_slot.state(), ARMED);
        assert_eq!(later_count.0.load(Ordering::Acquire), 0);

        assert_eq!(queue.fire_due(&registry, later_deadline), None);
        assert_eq!(later_slot.state(), FIRED);
        assert_eq!(later_count.0.load(Ordering::Acquire), 1);
    }

    #[test]
    fn cancelled_sleep_is_skipped_and_swept_from_the_heap() {
        let registry = Registry::default();
        let mut queue = AlarmQueue::default();
        let base = ClockInstant::now();

        let (live_count, live_waker) = test_waker();
        let cancelled_slot = Arc::new(AlarmSlot {
            state: AtomicU8::new(CANCELLED),
            waker: Mutex::new(None),
        });
        registry.cancelled.fetch_add(1, Atomic::Relaxed);
        let live_slot = Arc::new(AlarmSlot {
            state: AtomicU8::new(ARMED),
            waker: Mutex::new(Some(live_waker)),
        });
        let live_deadline = base + Duration::from_millis(40);
        queue.ingest(vec![
            Alarm {
                deadline: base + Duration::from_millis(10),
                slot: cancelled_slot,
            },
            Alarm {
                deadline: live_deadline,
                slot: Arc::clone(&live_slot),
            },
        ]);

        assert_eq!(queue.fire_due(&registry, base), Some(live_deadline));
        assert_eq!(queue.pending.len(), 1);
        assert_eq!(live_count.0.load(Ordering::Acquire), 0);
        assert_eq!(queue.fire_due(&registry, live_deadline), None);
        assert_eq!(live_count.0.load(Ordering::Acquire), 1);
    }

    #[test]
    fn sleep_future_registers_host_waker_and_becomes_ready_when_slot_fires() {
        let (host_count, host_waker) = test_waker();
        {
            let mut arrivals = lock(&registrations().arrivals);
            arrivals.host_waker = Some(host_waker);
        }

        let future_deadline = ClockInstant::now() + Duration::from_secs(60);
        let mut sleep = std::pin::pin!(sleep_until(future_deadline));
        let (task_count, task_waker) = test_waker();
        let mut cx = Context::from_waker(&task_waker);

        assert!(sleep.as_mut().poll(&mut cx).is_pending());
        assert_eq!(host_count.0.load(Ordering::Acquire), 1);

        let alarms = {
            let mut arrivals = lock(&registrations().arrivals);
            std::mem::take(&mut arrivals.alarms)
        };
        let mut queue = AlarmQueue::default();
        queue.ingest(alarms);
        assert_eq!(queue.fire_due(registrations(), future_deadline), None);
        assert_eq!(task_count.0.load(Ordering::Acquire), 1);

        // Even though wall clock has not reached `future_deadline`, FIRED state makes Sleep ready.
        assert!(sleep.as_mut().poll(&mut cx).is_ready());
    }
}
