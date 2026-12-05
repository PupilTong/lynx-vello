//! An in-memory [`Store`] for the tiers' tests, with knobs for the failures
//! a real one has, and an [`AsyncStore`] over it whose calls a test can hold
//! pending.

use std::collections::{HashMap, HashSet};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Barrier, Condvar, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};
use std::time::SystemTime;

use bytes::Bytes;

use crate::platform::{AsyncStore, Estimate, Meta, Store, StoreError, Volatility};

#[derive(Clone, Default)]
pub(crate) struct MemStore {
    pub(crate) entries: Arc<Mutex<HashMap<String, (Meta, Bytes)>>>,
    pub(crate) quota: Option<u64>,
    pub(crate) maps: bool,
    pub(crate) fail_put: Arc<AtomicBool>,
    pub(crate) touches: Arc<AtomicUsize>,
}

impl MemStore {
    pub(crate) fn entries(&self) -> MutexGuard<'_, HashMap<String, (Meta, Bytes)>> {
        self.entries.lock().unwrap()
    }

    pub(crate) fn forge(&self, slot: &str, meta: Meta, body: &[u8]) {
        self.entries()
            .insert(slot.to_owned(), (meta, Bytes::copy_from_slice(body)));
    }

    pub(crate) fn holds(&self, key: &str) -> bool {
        self.entries().contains_key(key)
    }

    pub(crate) fn persisted_last_used(&self, key: &str) -> SystemTime {
        self.entries()[key].0.last_used
    }
}

impl Store for MemStore {
    fn scan(&self) -> Result<Vec<Meta>, StoreError> {
        Ok(self
            .entries()
            .values()
            .map(|(meta, _)| meta.clone())
            .collect())
    }

    fn get(&self, key: &str) -> Result<Option<(Meta, Bytes)>, StoreError> {
        Ok(self.entries().get(key).cloned())
    }

    fn get_meta(&self, key: &str) -> Result<Option<Meta>, StoreError> {
        Ok(self.entries().get(key).map(|(meta, _)| meta.clone()))
    }

    fn put(&self, meta: &Meta, body: &[u8]) -> Result<(), StoreError> {
        if self.fail_put.load(Ordering::Relaxed) {
            return Err(StoreError::Other("the disk is full".to_owned()));
        }
        self.forge(&meta.key, meta.clone(), body);
        Ok(())
    }

    fn put_meta(&self, meta: &Meta) -> Result<(), StoreError> {
        match self.entries().get_mut(&meta.key) {
            Some(entry) => {
                entry.0 = meta.clone();
                Ok(())
            }
            None => Err(StoreError::Corrupt("no body".to_owned())),
        }
    }

    fn delete(&self, key: &str) -> Result<(), StoreError> {
        self.entries().remove(key);
        Ok(())
    }

    fn touch(&self, key: &str, now: SystemTime) -> Result<(), StoreError> {
        self.touches.fetch_add(1, Ordering::Relaxed);
        if let Some(entry) = self.entries().get_mut(key) {
            entry.0.last_used = now;
        }
        Ok(())
    }

    fn map_body(&self, key: &str) -> Option<Bytes> {
        if self.maps {
            self.entries().get(key).map(|(_, body)| body.clone())
        } else {
            None
        }
    }

    fn estimate(&self) -> Estimate {
        Estimate {
            used: self
                .entries()
                .values()
                .map(|(_, body)| body.len() as u64)
                .sum(),
            quota: self.quota,
        }
    }

    fn volatility(&self) -> Volatility {
        Volatility::Durable
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum Op {
    Get,
    Put,
    Delete,
    Touch,
}

#[derive(Clone, Default)]
pub(crate) struct AsyncMemStore {
    pub(crate) inner: MemStore,
    pub(crate) held: Arc<Mutex<HashSet<Op>>>,
    pub(crate) gets: Arc<AtomicUsize>,
}

impl AsyncMemStore {
    pub(crate) fn hold(&self, op: Op) {
        self.held.lock().unwrap().insert(op);
    }

    pub(crate) fn release(&self, op: Op) {
        self.held.lock().unwrap().remove(&op);
    }

    fn gated<T>(&self, op: Op, run: impl FnOnce() -> T + Send) -> impl Future<Output = T> + Send {
        let held = Arc::clone(&self.held);
        let mut run = Some(run);
        std::future::poll_fn(move |_| {
            if held.lock().unwrap().contains(&op) {
                return Poll::Pending;
            }
            Poll::Ready(run.take().expect("polled after it answered")())
        })
    }
}

impl AsyncStore for AsyncMemStore {
    fn scan(&self) -> impl Future<Output = Result<Vec<Meta>, StoreError>> + Send {
        std::future::ready(Store::scan(&self.inner))
    }

    fn get(
        &self,
        key: &str,
    ) -> impl Future<Output = Result<Option<(Meta, Bytes)>, StoreError>> + Send {
        self.gets.fetch_add(1, Ordering::Relaxed);
        let answer = Store::get(&self.inner, key);
        self.gated(Op::Get, move || answer)
    }

    fn put(&self, meta: &Meta, body: Bytes) -> impl Future<Output = Result<(), StoreError>> + Send {
        let (inner, meta) = (self.inner.clone(), meta.clone());
        self.gated(Op::Put, move || Store::put(&inner, &meta, &body))
    }

    fn delete(&self, key: &str) -> impl Future<Output = Result<(), StoreError>> + Send {
        let (inner, key) = (self.inner.clone(), key.to_owned());
        self.gated(Op::Delete, move || Store::delete(&inner, &key))
    }

    fn touch(
        &self,
        key: &str,
        now: SystemTime,
    ) -> impl Future<Output = Result<(), StoreError>> + Send {
        let (inner, key) = (self.inner.clone(), key.to_owned());
        self.gated(Op::Touch, move || Store::touch(&inner, &key, now))
    }

    fn estimate(&self) -> impl Future<Output = Estimate> + Send {
        std::future::ready(Store::estimate(&self.inner))
    }

    fn volatility(&self) -> Volatility {
        Volatility::EvictableAnytime
    }
}

pub(crate) fn poll_once<F: Future + ?Sized>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

pub(crate) fn block_on<F: Future>(future: F) -> F::Output {
    let mut future = std::pin::pin!(future);
    for _ in 0..64 {
        if let Poll::Ready(output) = poll_once(future.as_mut()) {
            return output;
        }
    }
    panic!("the future waits on a held store call")
}

pub(crate) struct Gate {
    state: Mutex<(bool, bool)>,
    condvar: Condvar,
}

impl Gate {
    pub(crate) fn new() -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new((false, false)),
            condvar: Condvar::new(),
        })
    }

    pub(crate) fn enter_and_wait(&self) {
        let mut state = self.state.lock().unwrap();
        state.0 = true;
        self.condvar.notify_all();
        while !state.1 {
            state = self.condvar.wait(state).unwrap();
        }
    }

    pub(crate) fn wait_entered(&self) {
        let mut state = self.state.lock().unwrap();
        while !state.0 {
            state = self.condvar.wait(state).unwrap();
        }
    }

    pub(crate) fn release(&self) {
        let mut state = self.state.lock().unwrap();
        state.1 = true;
        self.condvar.notify_all();
    }
}

#[derive(Clone)]
pub(crate) enum BlockHook {
    Gate(Arc<Gate>),
    Barrier {
        barrier: Arc<Barrier>,
        remaining: usize,
    },
}

#[derive(Clone, Default)]
pub(crate) struct BlockingStore {
    pub(crate) inner: MemStore,
    hooks: Arc<Mutex<HashMap<(Op, String), BlockHook>>>,
    after_hooks: Arc<Mutex<HashMap<(Op, String), BlockHook>>>,
}

impl BlockingStore {
    pub(crate) fn gate(&self, op: Op, key: impl Into<String>) -> Arc<Gate> {
        let gate = Gate::new();
        self.hooks
            .lock()
            .unwrap()
            .insert((op, key.into()), BlockHook::Gate(Arc::clone(&gate)));
        gate
    }

    pub(crate) fn gate_after(&self, op: Op, key: impl Into<String>) -> Arc<Gate> {
        let gate = Gate::new();
        self.after_hooks
            .lock()
            .unwrap()
            .insert((op, key.into()), BlockHook::Gate(Arc::clone(&gate)));
        gate
    }

    pub(crate) fn barrier(
        &self,
        op: Op,
        key: impl Into<String>,
        barrier: Arc<Barrier>,
        parties: usize,
    ) {
        self.hooks.lock().unwrap().insert(
            (op, key.into()),
            BlockHook::Barrier {
                barrier,
                remaining: parties,
            },
        );
    }

    fn run_hook(hooks: &Mutex<HashMap<(Op, String), BlockHook>>, op: Op, key: &str) {
        let map_key = (op, key.to_owned());
        let mut hooks = hooks.lock().unwrap();
        match hooks.get_mut(&map_key) {
            Some(BlockHook::Gate(_)) => {
                let Some(BlockHook::Gate(gate)) = hooks.remove(&map_key) else {
                    unreachable!();
                };
                drop(hooks);
                gate.enter_and_wait();
            }
            Some(BlockHook::Barrier { barrier, remaining }) => {
                let barrier = Arc::clone(barrier);
                *remaining -= 1;
                if *remaining == 0 {
                    hooks.remove(&map_key);
                }
                drop(hooks);
                barrier.wait();
            }
            None => {}
        }
    }

    fn pause_if_hooked(&self, op: Op, key: &str) {
        Self::run_hook(&self.hooks, op, key);
    }

    fn pause_after_if_hooked(&self, op: Op, key: &str) {
        Self::run_hook(&self.after_hooks, op, key);
    }
}

impl Store for BlockingStore {
    fn scan(&self) -> Result<Vec<Meta>, StoreError> {
        self.inner.scan()
    }

    fn get(&self, key: &str) -> Result<Option<(Meta, Bytes)>, StoreError> {
        self.pause_if_hooked(Op::Get, key);
        let result = self.inner.get(key);
        self.pause_after_if_hooked(Op::Get, key);
        result
    }

    fn get_meta(&self, key: &str) -> Result<Option<Meta>, StoreError> {
        self.inner.get_meta(key)
    }

    fn put(&self, meta: &Meta, body: &[u8]) -> Result<(), StoreError> {
        self.pause_if_hooked(Op::Put, &meta.key);
        self.inner.put(meta, body)
    }

    fn put_meta(&self, meta: &Meta) -> Result<(), StoreError> {
        self.inner.put_meta(meta)
    }

    fn delete(&self, key: &str) -> Result<(), StoreError> {
        self.pause_if_hooked(Op::Delete, key);
        self.inner.delete(key)
    }

    fn touch(&self, key: &str, now: SystemTime) -> Result<(), StoreError> {
        self.pause_if_hooked(Op::Touch, key);
        self.inner.touch(key, now)
    }

    fn map_body(&self, key: &str) -> Option<Bytes> {
        self.inner.map_body(key)
    }

    fn estimate(&self) -> Estimate {
        self.inner.estimate()
    }

    fn quota(&self) -> Option<u64> {
        self.inner.quota()
    }

    fn volatility(&self) -> Volatility {
        self.inner.volatility()
    }
}
