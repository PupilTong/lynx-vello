//! The HTTP byte tier: fetched bodies kept in a [`Store`] under a byte
//! budget, with the response record that decides whether they are still
//! good.
//!
//! [`ByteCache::lookup`] runs the RFC 9111 plan ([`plan`]) over what is
//! stored and answers with the stored bytes, the request to make, or a
//! refusal; the caller makes the request through its [`Fetch`](crate::Fetch)
//! and hands the answer back with [`ByteCache::store`] or, for a `304`,
//! [`ByteCache::refreshed`].
//!
//! The in-memory index is rebuilt from [`Store::scan`] at open and is a hint
//! afterwards. A read that fails, finds another key's entry (a Store that
//! names entries by a hash may collide), or finds a body of the wrong length
//! is a miss, and the entry is deleted so it cannot mislead a later lookup.
//! Recency lives in the index; the Store hears of it through
//! [`Store::touch`] at most once a day per entry, so a hot entry costs no
//! write per hit.
//!
//! The index is held under one mutex, while every [`Store`] IO call runs with
//! it released. Per-key shared/exclusive activity guards and entry generation
//! counters coordinate concurrent calls on the same key while operations on
//! distinct keys proceed in parallel.

use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use http::HeaderMap;
use rustc_hash::FxHashMap;

use crate::CachePolicy;
use crate::http::{Plan, StoredResponse, plan};
use crate::platform::{Meta, Response, Store};

const TOUCH_INTERVAL: Duration = Duration::from_hours(24);

pub(crate) fn touch_due(persisted: SystemTime, now: SystemTime) -> bool {
    now.duration_since(persisted)
        .is_ok_and(|elapsed| elapsed >= TOUCH_INTERVAL)
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub meta: Meta,
    pub media_type: Option<String>,
    pub response: StoredResponse,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Read {
    #[default]
    Owned,
    Mapped,
}

#[derive(Clone, Debug)]
pub enum Lookup {
    UseStored(Entry, Bytes),
    Fetch {
        conditional: Option<HeaderMap>,
        revalidating: bool,
        store: bool,
    },
    Unavailable,
}

pub struct ByteCache<S: Store> {
    store: S,
    budget: u64,
    index: Mutex<Index>,
    condvar: Condvar,
}

#[derive(Default)]
struct Index {
    slots: FxHashMap<String, Slot>,
    used: u64,
    next_generation: u64,
    in_flight: FxHashMap<String, KeyState>,
}

#[derive(Clone, Copy, Default)]
struct KeyState {
    readers: usize,
    mutating: bool,
}

struct Slot {
    entry: Entry,
    persisted: SystemTime,
    generation: u64,
}

impl Index {
    fn next_generation(&mut self) -> u64 {
        let generation = self.next_generation;
        self.next_generation += 1;
        generation
    }

    fn is_mutating(&self, key: &str) -> bool {
        self.in_flight.get(key).is_some_and(|state| state.mutating)
    }

    fn is_in_flight(&self, key: &str) -> bool {
        self.in_flight
            .get(key)
            .is_some_and(|state| state.mutating || state.readers > 0)
    }

    fn readers(&self, key: &str) -> usize {
        self.in_flight.get(key).map_or(0, |state| state.readers)
    }

    fn start_read(&mut self, key: &str) {
        self.in_flight.entry(key.to_owned()).or_default().readers += 1;
    }

    fn finish_read(&mut self, key: &str) {
        if let Some(state) = self.in_flight.get_mut(key) {
            state.readers -= 1;
            if state.readers == 0 && !state.mutating {
                self.in_flight.remove(key);
            }
        }
    }

    fn start_mutating(&mut self, key: &str) {
        self.in_flight.entry(key.to_owned()).or_default().mutating = true;
    }

    fn finish_mutating(&mut self, key: &str) {
        if let Some(state) = self.in_flight.get_mut(key) {
            state.mutating = false;
            if state.readers == 0 {
                self.in_flight.remove(key);
            }
        }
    }
}

fn lock(index: &Mutex<Index>) -> MutexGuard<'_, Index> {
    index.lock().unwrap_or_else(PoisonError::into_inner)
}

fn wait<'a>(condvar: &Condvar, guard: MutexGuard<'a, Index>) -> MutexGuard<'a, Index> {
    condvar.wait(guard).unwrap_or_else(PoisonError::into_inner)
}

struct ReadGuard<'a> {
    index: &'a Mutex<Index>,
    condvar: &'a Condvar,
    key: String,
    active: bool,
}

impl<'a> ReadGuard<'a> {
    fn acquire(
        index: &'a Mutex<Index>,
        condvar: &'a Condvar,
        locked: &mut Index,
        key: &str,
    ) -> Self {
        locked.start_read(key);
        Self {
            index,
            condvar,
            key: key.to_owned(),
            active: true,
        }
    }

    fn upgrade_to_delete(mut self, generation: u64) -> Option<ExclusiveGuard<'a>> {
        self.active = false;
        let mut index = lock(self.index);
        index.finish_read(&self.key);
        let matches = index
            .slots
            .get(&self.key)
            .is_some_and(|slot| slot.generation == generation);
        if !matches {
            self.condvar.notify_all();
            return None;
        }
        if let Some(slot) = index.slots.remove(&self.key) {
            index.used -= slot.entry.meta.len;
        }
        index.start_mutating(&self.key);
        let exclusive = ExclusiveGuard {
            index: self.index,
            condvar: self.condvar,
            key: std::mem::take(&mut self.key),
            active: true,
        };
        while index.readers(&exclusive.key) > 0 {
            index = wait(self.condvar, index);
        }
        Some(exclusive)
    }
}

impl Drop for ReadGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut index = lock(self.index);
        index.finish_read(&self.key);
        self.condvar.notify_all();
    }
}

struct ExclusiveGuard<'a> {
    index: &'a Mutex<Index>,
    condvar: &'a Condvar,
    key: String,
    active: bool,
}

impl<'a> ExclusiveGuard<'a> {
    fn acquire(
        index: &'a Mutex<Index>,
        condvar: &'a Condvar,
        locked: &mut Index,
        key: &str,
    ) -> Self {
        locked.start_mutating(key);
        Self {
            index,
            condvar,
            key: key.to_owned(),
            active: true,
        }
    }

    fn finish_under_lock(mut self, index: &mut Index) {
        self.active = false;
        index.finish_mutating(&self.key);
        self.condvar.notify_all();
    }
}

impl Drop for ExclusiveGuard<'_> {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        let mut index = lock(self.index);
        index.finish_mutating(&self.key);
        self.condvar.notify_all();
    }
}

struct BatchExclusiveGuard<'a> {
    index: &'a Mutex<Index>,
    condvar: &'a Condvar,
    keys: Vec<String>,
}

impl Drop for BatchExclusiveGuard<'_> {
    fn drop(&mut self) {
        if self.keys.is_empty() {
            return;
        }
        let mut index = lock(self.index);
        for key in &self.keys {
            index.finish_mutating(key);
        }
        self.condvar.notify_all();
    }
}

impl<S: Store> std::fmt::Debug for ByteCache<S> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ByteCache")
            .field("budget", &self.budget)
            .field("len", &self.len())
            .field("used", &self.used_bytes())
            .finish_non_exhaustive()
    }
}

impl<S: Store> ByteCache<S> {
    #[must_use]
    pub fn open(store: S, budget_bytes: u64) -> Self {
        let budget = store
            .quota()
            .map_or(budget_bytes, |quota| budget_bytes.min(quota));
        let mut index = Index::default();
        for meta in store.scan().unwrap_or_default() {
            match StoredResponse::from_record(&meta.record) {
                Some((response, media_type)) => {
                    let generation = index.next_generation();
                    let slot = Slot {
                        persisted: meta.last_used,
                        entry: Entry {
                            meta,
                            media_type,
                            response,
                        },
                        generation,
                    };
                    index.used += slot.entry.meta.len;
                    if let Some(previous) = index.slots.insert(slot.entry.meta.key.clone(), slot) {
                        index.used -= previous.entry.meta.len;
                    }
                }
                None => {
                    let _ = store.delete(&meta.key);
                }
            }
        }
        while index.used > budget {
            let victim = index
                .slots
                .values()
                .min_by_key(|slot| slot.entry.meta.last_used)
                .map(|slot| slot.entry.meta.key.clone());
            let Some(victim) = victim else {
                break;
            };
            if let Some(slot) = index.slots.remove(&victim) {
                index.used -= slot.entry.meta.len;
            }
            let _ = store.delete(&victim);
        }
        Self {
            store,
            budget,
            index: Mutex::new(index),
            condvar: Condvar::new(),
        }
    }

    #[must_use]
    pub fn store_ref(&self) -> &S {
        &self.store
    }

    #[must_use]
    pub fn budget(&self) -> u64 {
        self.budget
    }

    #[must_use]
    pub fn used_bytes(&self) -> u64 {
        self.index().used
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.index().slots.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index().slots.is_empty()
    }

    #[must_use]
    pub fn entry(&self, key: &str) -> Option<Entry> {
        self.index().slots.get(key).map(|slot| slot.entry.clone())
    }

    #[must_use]
    pub fn lookup(&self, key: &str, policy: CachePolicy, now: SystemTime, read: Read) -> Lookup {
        let (len, generation, guard) = {
            let mut index = self.index();
            while index.is_mutating(key) {
                index = wait(&self.condvar, index);
            }
            let stored = index.slots.get(key).map(|slot| &slot.entry.response);
            match plan(policy, stored, now) {
                Plan::UseStored => {
                    let slot = index.slots.get(key).expect("UseStored implies a slot");
                    let len = slot.entry.meta.len;
                    let generation = slot.generation;
                    let guard = ReadGuard::acquire(&self.index, &self.condvar, &mut index, key);
                    (len, generation, guard)
                }
                Plan::Revalidate => {
                    return Lookup::Fetch {
                        conditional: stored.map(StoredResponse::revalidation_headers),
                        revalidating: true,
                        store: true,
                    };
                }
                planned => return Self::from_plan(planned),
            }
        };

        let Some(bytes) = self.read_body(key, len, read) else {
            if let Some(_delete_guard) = guard.upgrade_to_delete(generation) {
                let _ = self.store.delete(key);
            }
            return Self::lookup_without_entry(policy, now);
        };

        let (entry, touch_prev) = {
            let mut index = self.index();
            let Some(slot) = index.slots.get_mut(key) else {
                return Self::lookup_without_entry(policy, now);
            };
            if slot.generation != generation {
                return Self::lookup_without_entry(policy, now);
            }
            slot.entry.meta.last_used = now;
            let touch_prev = if touch_due(slot.persisted, now) {
                Some(std::mem::replace(&mut slot.persisted, now))
            } else {
                None
            };
            (slot.entry.clone(), touch_prev)
        };

        if let Some(previous) = touch_prev
            && self.store.touch(key, now).is_err()
        {
            let mut index = self.index();
            if let Some(slot) = index.slots.get_mut(key)
                && slot.generation == generation
                && slot.persisted == now
            {
                slot.persisted = previous;
            }
        }

        drop(guard);
        Lookup::UseStored(entry, bytes)
    }

    pub fn store(
        &self,
        key: &str,
        media_type: Option<&str>,
        response: &Response,
        now: SystemTime,
    ) -> bool {
        let stored = StoredResponse {
            status: response.status,
            headers: response.headers.clone(),
            stored_at: now,
        };
        let len = response.body.len() as u64;
        if !stored.is_storable() || len > self.budget {
            return false;
        }
        let meta = Meta {
            key: key.to_owned(),
            len,
            last_used: now,
            record: stored.to_record(media_type),
        };
        let guard = {
            let mut index = self.index();
            while index.is_in_flight(key) {
                index = wait(&self.condvar, index);
            }
            ExclusiveGuard::acquire(&self.index, &self.condvar, &mut index, key)
        };
        if self.store.put(&meta, &response.body).is_err() {
            return false;
        }
        let needs_trim = {
            let mut index = self.index();
            let generation = index.next_generation();
            let slot = Slot {
                entry: Entry {
                    meta,
                    media_type: media_type.map(str::to_owned),
                    response: stored,
                },
                persisted: now,
                generation,
            };
            if let Some(previous) = index.slots.insert(key.to_owned(), slot) {
                index.used -= previous.entry.meta.len;
            }
            index.used += len;
            guard.finish_under_lock(&mut index);
            index.used > self.budget
        };
        if needs_trim {
            self.trim();
        }
        true
    }

    #[must_use]
    pub fn refreshed(
        &self,
        key: &str,
        not_modified: &HeaderMap,
        now: SystemTime,
        read: Read,
    ) -> Option<(Entry, Bytes)> {
        let (guard, meta, response, persisted) = {
            let mut index = self.index();
            while index.is_in_flight(key) {
                index = wait(&self.condvar, index);
            }
            let slot = index.slots.get(key)?;
            let response = slot.entry.response.refreshed_by(not_modified, now);
            let mut meta = slot.entry.meta.clone();
            meta.record = response.to_record(slot.entry.media_type.as_deref());
            meta.last_used = now;
            let persisted = slot.persisted;
            let guard = ExclusiveGuard::acquire(&self.index, &self.condvar, &mut index, key);
            (guard, meta, response, persisted)
        };

        let put_ok = self.store.put_meta(&meta).is_ok();
        let Some(bytes) = self.read_body(key, meta.len, read) else {
            let _ = self.store.delete(key);
            let mut index = self.index();
            if let Some(slot) = index.slots.remove(key) {
                index.used -= slot.entry.meta.len;
            }
            guard.finish_under_lock(&mut index);
            return None;
        };
        let touched = !put_ok && touch_due(persisted, now) && self.store.touch(key, now).is_ok();

        let mut index = self.index();
        let entry = {
            let slot = index
                .slots
                .get_mut(key)
                .expect("exclusive guard kept slot present");
            slot.entry.meta = meta;
            slot.entry.response = response;
            if put_ok || touched {
                slot.persisted = now;
            }
            slot.entry.clone()
        };
        guard.finish_under_lock(&mut index);
        Some((entry, bytes))
    }

    #[must_use]
    pub fn map_body(&self, key: &str) -> Option<Bytes> {
        let (len, generation, guard) = {
            let mut index = self.index();
            while index.is_mutating(key) {
                index = wait(&self.condvar, index);
            }
            let slot = index.slots.get(key)?;
            let len = slot.entry.meta.len;
            let generation = slot.generation;
            let guard = ReadGuard::acquire(&self.index, &self.condvar, &mut index, key);
            (len, generation, guard)
        };
        let bytes = self.store.map_body(key)?;
        if self.verified_mapping(key, len, &bytes) {
            Some(bytes)
        } else {
            if let Some(_delete_guard) = guard.upgrade_to_delete(generation) {
                let _ = self.store.delete(key);
            }
            None
        }
    }

    pub fn remove(&self, key: &str) {
        let _guard = {
            let mut index = self.index();
            while index.is_in_flight(key) {
                index = wait(&self.condvar, index);
            }
            if let Some(slot) = index.slots.remove(key) {
                index.used -= slot.entry.meta.len;
            }
            ExclusiveGuard::acquire(&self.index, &self.condvar, &mut index, key)
        };
        let _ = self.store.delete(key);
    }

    pub fn clear(&self) {
        loop {
            let guard = {
                let mut index = self.index();
                if index.slots.is_empty() {
                    break;
                }
                let keys: Vec<String> = index
                    .slots
                    .keys()
                    .filter(|key| !index.is_in_flight(key))
                    .cloned()
                    .collect();
                if keys.is_empty() {
                    drop(wait(&self.condvar, index));
                    continue;
                }
                for key in &keys {
                    if let Some(slot) = index.slots.remove(key) {
                        index.used -= slot.entry.meta.len;
                    }
                    index.start_mutating(key);
                }
                BatchExclusiveGuard {
                    index: &self.index,
                    condvar: &self.condvar,
                    keys,
                }
            };
            for key in &guard.keys {
                let _ = self.store.delete(key);
            }
        }
    }

    fn index(&self) -> MutexGuard<'_, Index> {
        lock(&self.index)
    }

    fn from_plan(planned: Plan) -> Lookup {
        match planned {
            Plan::Unavailable => Lookup::Unavailable,
            Plan::FetchNoStore => Lookup::Fetch {
                conditional: None,
                revalidating: false,
                store: false,
            },
            Plan::UseStored | Plan::Revalidate | Plan::Fetch => Lookup::Fetch {
                conditional: None,
                revalidating: false,
                store: true,
            },
        }
    }

    fn lookup_without_entry(policy: CachePolicy, now: SystemTime) -> Lookup {
        Self::from_plan(plan(policy, None, now))
    }

    fn read_body(&self, key: &str, len: u64, read: Read) -> Option<Bytes> {
        if read == Read::Mapped
            && let Some(bytes) = self.store.map_body(key)
        {
            return self.verified_mapping(key, len, &bytes).then_some(bytes);
        }
        match self.store.get(key) {
            Ok(Some((meta, bytes)))
                if meta.key == key && meta.len == len && bytes.len() as u64 == len =>
            {
                Some(bytes)
            }
            _ => None,
        }
    }

    fn verified_mapping(&self, key: &str, len: u64, bytes: &Bytes) -> bool {
        bytes.len() as u64 == len
            && matches!(
                self.store.get_meta(key),
                Ok(Some(meta)) if meta.key == key && meta.len == len
            )
    }

    fn trim(&self) {
        loop {
            let (victim, _guard) = {
                let mut index = self.index();
                if index.used <= self.budget {
                    return;
                }
                let Some(victim) = index
                    .slots
                    .values()
                    .min_by_key(|slot| slot.entry.meta.last_used)
                    .map(|slot| slot.entry.meta.key.clone())
                else {
                    return;
                };
                if index.is_in_flight(&victim) {
                    drop(wait(&self.condvar, index));
                    continue;
                }
                if let Some(slot) = index.slots.remove(&victim) {
                    index.used -= slot.entry.meta.len;
                }
                let guard =
                    ExclusiveGuard::acquire(&self.index, &self.condvar, &mut index, &victim);
                (victim, guard)
            };
            let _ = self.store.delete(&victim);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::time::UNIX_EPOCH;

    use http::header::{HeaderName, HeaderValue, IF_NONE_MATCH};
    use url::Url;

    use super::*;
    use crate::test_store::MemStore;

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.append(
                HeaderName::from_bytes(name.as_bytes()).expect("a header name"),
                HeaderValue::from_str(value).expect("a header value"),
            );
        }
        headers
    }

    fn response(pairs: &[(&str, &str)], body: &[u8]) -> Response {
        Response {
            url: Url::parse("https://a.test/").expect("a URL"),
            status: 200,
            headers: headers(pairs),
            body: Bytes::copy_from_slice(body),
        }
    }

    const FRESH: &[(&str, &str)] = &[("cache-control", "max-age=100")];

    fn hit(lookup: Lookup) -> (Entry, Bytes) {
        match lookup {
            Lookup::UseStored(entry, bytes) => (entry, bytes),
            other => panic!("expected a hit, got {other:?}"),
        }
    }

    fn is_plain_fetch(lookup: &Lookup) -> bool {
        matches!(
            lookup,
            Lookup::Fetch {
                conditional: None,
                revalidating: false,
                store: true
            }
        )
    }

    #[test]
    fn a_body_and_its_record_round_trip() {
        let store = MemStore::default();
        let cache = ByteCache::open(store.clone(), 1024);
        assert!(cache.store(
            "https://a.test/x.png",
            Some("image/png"),
            &response(
                &[("etag", "\"1\""), ("cache-control", "max-age=5")],
                b"pixels"
            ),
            at(1_000_000),
        ));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.used_bytes(), 6);
        let (entry, bytes) = hit(cache.lookup(
            "https://a.test/x.png",
            CachePolicy::Default,
            at(1_000_001),
            Read::Owned,
        ));
        assert_eq!(&bytes[..], b"pixels");
        assert_eq!(entry.media_type.as_deref(), Some("image/png"));
        assert_eq!(entry.response.headers.get("etag").unwrap(), "\"1\"");
        assert_eq!(entry.response.stored_at, at(1_000_000));
        assert_eq!(entry.meta.last_used, at(1_000_001));
        assert!(is_plain_fetch(&cache.lookup(
            "https://a.test/other",
            CachePolicy::Default,
            at(1_000_001),
            Read::Owned,
        )));

        drop(cache);
        let reopened = ByteCache::open(store, 1024);
        assert_eq!(reopened.len(), 1);
        assert_eq!(reopened.used_bytes(), 6);
        let entry = reopened.entry("https://a.test/x.png").unwrap();
        assert_eq!(entry.meta.len, 6);
        assert_eq!(entry.media_type.as_deref(), Some("image/png"));
    }

    #[test]
    fn a_hash_collision_reads_as_a_miss_and_is_cleaned_up() {
        let store = MemStore::default();
        let cache = ByteCache::open(store.clone(), 1024);
        assert!(cache.store("https://a.test/one", None, &response(FRESH, b"one"), at(0)));
        let mut other = cache.entry("https://a.test/one").unwrap().meta;
        other.key = "https://a.test/two".to_owned();
        store.forge("https://a.test/one", other, b"two");
        assert!(is_plain_fetch(&cache.lookup(
            "https://a.test/one",
            CachePolicy::Default,
            at(1),
            Read::Owned,
        )));
        assert!(cache.is_empty(), "the index forgets the entry");
        assert_eq!(cache.used_bytes(), 0);
        assert!(!store.holds("https://a.test/one"), "and the Store drops it");
    }

    #[test]
    fn corruption_is_recovered_from_on_open_and_on_read() {
        let store = MemStore::default();
        let cache = ByteCache::open(store.clone(), 1024);
        for (key, body) in [("a", &b"aaaa"[..]), ("b", b"bb"), ("c", b"cc")] {
            assert!(cache.store(key, None, &response(FRESH, body), at(0)));
        }
        let mut corrupt = cache.entry("b").unwrap().meta;
        corrupt.record = serde_json::json!("{not a record");
        store.forge("b", corrupt, b"bb");
        drop(cache);

        let reopened = ByteCache::open(store.clone(), 1024);
        assert_eq!(reopened.len(), 2, "the corrupt record's entry is gone");
        assert!(!store.holds("b"));
        assert_eq!(reopened.used_bytes(), 6);

        store.delete("a").unwrap();
        assert!(is_plain_fetch(&reopened.lookup(
            "a",
            CachePolicy::Default,
            at(1),
            Read::Mapped
        )));
        assert!(reopened.entry("a").is_none());

        let meta = reopened.entry("c").unwrap().meta;
        store.forge("c", meta, b"c");
        assert!(matches!(
            reopened.lookup("c", CachePolicy::OnlyIfCached, at(1), Read::Owned),
            Lookup::Unavailable
        ));
        assert!(reopened.is_empty());
        assert_eq!(reopened.used_bytes(), 0);
        assert!(!store.holds("c"));
    }

    #[test]
    fn eviction_takes_the_least_recently_used_and_oversized_entries_are_refused() {
        let cache = ByteCache::open(MemStore::default(), 10);
        assert!(cache.store("a", None, &response(FRESH, b"aaaa"), at(1)));
        assert!(cache.store("b", None, &response(FRESH, b"bbbb"), at(2)));
        hit(cache.lookup("a", CachePolicy::Default, at(3), Read::Owned));
        assert!(cache.store("c", None, &response(FRESH, b"cccc"), at(4)));
        assert!(
            cache.entry("b").is_none(),
            "using `a` made `b` the oldest, so it is evicted"
        );
        assert!(cache.entry("a").is_some());
        assert!(cache.entry("c").is_some());
        assert_eq!(cache.used_bytes(), 8);
        assert!(!cache.store("huge", None, &response(FRESH, &[0; 11]), at(5)));
        assert!(!cache.store_ref().holds("huge"));
        assert_eq!(cache.used_bytes(), 8);
    }

    #[test]
    fn replacement_update_remove_and_clear_keep_the_accounting_straight() {
        let store = MemStore::default();
        let cache = ByteCache::open(store.clone(), 1024);
        assert!(cache.store("k", None, &response(FRESH, b"12345"), at(0)));
        assert!(cache.store("k", Some("text/plain"), &response(FRESH, b"12"), at(1)));
        assert_eq!(cache.used_bytes(), 2);
        assert_eq!(
            &hit(cache.lookup("k", CachePolicy::Default, at(2), Read::Owned)).1[..],
            b"12"
        );
        let (entry, bytes) = cache
            .refreshed(
                "k",
                &headers(&[("etag", "\"new\""), ("cache-control", "max-age=100")]),
                at(3),
                Read::Owned,
            )
            .expect("refreshed");
        assert_eq!(entry.response.headers.get("etag").unwrap(), "\"new\"");
        assert_eq!(
            &bytes[..],
            b"12",
            "the body is untouched by a record update"
        );
        assert_eq!(entry.media_type.as_deref(), Some("text/plain"));
        assert_eq!(cache.used_bytes(), 2);
        assert!(
            cache
                .refreshed("missing", &HeaderMap::new(), at(3), Read::Owned)
                .is_none()
        );
        assert!(cache.store("j", None, &response(FRESH, b"j"), at(4)));
        cache.remove("k");
        assert_eq!(cache.used_bytes(), 1);
        assert!(!store.holds("k"));
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.used_bytes(), 0);
        assert!(store.entries().is_empty());
    }

    #[test]
    fn a_fresh_entry_is_served_and_a_stale_one_is_revalidated_with_its_validators() {
        let cache = ByteCache::open(MemStore::default(), 1024);
        assert!(cache.store(
            "k",
            None,
            &response(
                &[("cache-control", "max-age=10"), ("etag", "\"v1\"")],
                b"body"
            ),
            at(100),
        ));
        hit(cache.lookup("k", CachePolicy::Default, at(109), Read::Owned));
        match cache.lookup("k", CachePolicy::Default, at(110), Read::Owned) {
            Lookup::Fetch {
                conditional: Some(conditional),
                revalidating: true,
                store: true,
            } => assert_eq!(conditional.get(IF_NONE_MATCH).unwrap(), "\"v1\""),
            other => panic!("expected a revalidation, got {other:?}"),
        }
        assert!(matches!(
            cache.lookup("k", CachePolicy::NoStore, at(109), Read::Owned),
            Lookup::Fetch {
                conditional: None,
                revalidating: false,
                store: false
            }
        ));
        assert!(is_plain_fetch(&cache.lookup(
            "k",
            CachePolicy::Reload,
            at(109),
            Read::Owned
        )));
    }

    #[test]
    fn only_if_cached_without_an_entry_is_unavailable() {
        let cache = ByteCache::open(MemStore::default(), 1024);
        assert!(matches!(
            cache.lookup("k", CachePolicy::OnlyIfCached, at(0), Read::Owned),
            Lookup::Unavailable
        ));
        assert!(cache.store(
            "k",
            None,
            &response(&[("cache-control", "max-age=0")], b"old"),
            at(0)
        ));
        assert_eq!(
            &hit(cache.lookup("k", CachePolicy::OnlyIfCached, at(500), Read::Owned)).1[..],
            b"old",
            "however stale"
        );
    }

    #[test]
    fn a_304_refreshes_the_record_in_the_store_and_serves_the_stored_body() {
        let store = MemStore::default();
        let cache = ByteCache::open(store.clone(), 1024);
        assert!(cache.store(
            "k",
            Some("text/css"),
            &response(
                &[("cache-control", "max-age=10"), ("etag", "\"v1\"")],
                b"body"
            ),
            at(0),
        ));
        let (entry, bytes) = cache
            .refreshed(
                "k",
                &headers(&[("cache-control", "max-age=600")]),
                at(50),
                Read::Owned,
            )
            .expect("refreshed");
        assert_eq!(&bytes[..], b"body");
        assert_eq!(entry.response.stored_at, at(50));
        assert_eq!(entry.meta.last_used, at(50));
        hit(cache.lookup("k", CachePolicy::Default, at(600), Read::Owned));

        let reopened = ByteCache::open(store, 1024);
        let entry = reopened.entry("k").unwrap();
        assert_eq!(
            entry.response.headers.get("cache-control").unwrap(),
            "max-age=600"
        );
        assert_eq!(entry.response.headers.get("etag").unwrap(), "\"v1\"");
        assert_eq!(entry.media_type.as_deref(), Some("text/css"));
    }

    #[test]
    fn hits_reach_the_store_as_a_touch_at_most_once_a_day() {
        let store = MemStore::default();
        let cache = ByteCache::open(store.clone(), 1024);
        let forever = [("cache-control", "max-age=10000000")];
        assert!(cache.store("k", None, &response(&forever, b"body"), at(0)));
        let day = 86_400;
        for seconds in [1, 60, day - 1] {
            hit(cache.lookup("k", CachePolicy::Default, at(seconds), Read::Owned));
        }
        assert_eq!(store.touches.load(Ordering::Relaxed), 0);
        assert_eq!(cache.entry("k").unwrap().meta.last_used, at(day - 1));
        hit(cache.lookup("k", CachePolicy::Default, at(day), Read::Owned));
        assert_eq!(store.touches.load(Ordering::Relaxed), 1);
        assert_eq!(store.persisted_last_used("k"), at(day));
        hit(cache.lookup("k", CachePolicy::Default, at(2 * day - 1), Read::Owned));
        assert_eq!(store.touches.load(Ordering::Relaxed), 1);
        hit(cache.lookup("k", CachePolicy::Default, at(2 * day), Read::Owned));
        assert_eq!(store.touches.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn the_budget_is_clamped_to_the_store_quota_and_trimmed_on_open() {
        let unbounded = MemStore::default();
        let cache = ByteCache::open(unbounded.clone(), 100);
        assert_eq!(cache.budget(), 100);
        for (key, seconds) in [("a", 1), ("b", 2), ("c", 3)] {
            assert!(cache.store(key, None, &response(FRESH, b"xxxx"), at(seconds)));
        }
        drop(cache);

        let quota = MemStore {
            quota: Some(8),
            ..unbounded
        };
        let cache = ByteCache::open(quota.clone(), 100);
        assert_eq!(cache.budget(), 8);
        assert_eq!(cache.used_bytes(), 8);
        assert!(cache.entry("a").is_none(), "the oldest is trimmed at open");
        assert!(!quota.holds("a"));
        let generous = MemStore {
            quota: Some(1 << 30),
            ..quota
        };
        assert_eq!(ByteCache::open(generous, 100).budget(), 100);
    }

    #[test]
    fn a_response_that_cannot_be_stored_is_refused() {
        let store = MemStore::default();
        let cache = ByteCache::open(store.clone(), 1024);
        assert!(!cache.store(
            "k",
            None,
            &response(&[("cache-control", "no-store")], b"x"),
            at(0)
        ));
        let mut error = response(FRESH, b"x");
        error.status = 500;
        assert!(!cache.store("k", None, &error, at(0)));
        store.fail_put.store(true, Ordering::Relaxed);
        assert!(!cache.store("k", None, &response(FRESH, b"x"), at(0)));
        assert!(cache.is_empty());
        assert_eq!(cache.used_bytes(), 0);
    }

    #[test]
    fn mapped_reads_use_the_store_mapping_and_verify_it() {
        let store = MemStore {
            maps: true,
            ..MemStore::default()
        };
        let cache = ByteCache::open(store.clone(), 1024);
        assert!(cache.store("k", None, &response(FRESH, b"body"), at(0)));
        assert_eq!(&cache.map_body("k").unwrap()[..], b"body");
        assert_eq!(
            &hit(cache.lookup("k", CachePolicy::Default, at(1), Read::Mapped)).1[..],
            b"body"
        );
        assert!(cache.map_body("missing").is_none());

        let mut other = cache.entry("k").unwrap().meta;
        other.key = "elsewhere".to_owned();
        store.forge("k", other, b"body");
        assert!(cache.map_body("k").is_none());
        assert!(cache.is_empty());

        let plain = ByteCache::open(MemStore::default(), 1024);
        assert!(plain.store("k", None, &response(FRESH, b"body"), at(0)));
        assert!(plain.map_body("k").is_none());
        assert_eq!(
            &hit(plain.lookup("k", CachePolicy::Default, at(1), Read::Mapped)).1[..],
            b"body"
        );
    }

    #[test]
    fn distinct_key_lookup_and_store_do_not_block_each_other() {
        use std::sync::Barrier;

        use crate::test_store::{BlockingStore, Op};

        let store = BlockingStore::default();
        let cache = ByteCache::open(store.clone(), 1024);
        assert!(cache.store("k1", None, &response(FRESH, b"one"), at(0)));
        assert!(cache.store("k2", None, &response(FRESH, b"two"), at(0)));

        let gate = store.gate(Op::Get, "k1");
        let done = std::sync::Arc::new(Barrier::new(2));
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let (_, bytes) = hit(cache.lookup("k1", CachePolicy::Default, at(1), Read::Owned));
                assert_eq!(&bytes[..], b"one");
            });
            gate.wait_entered();

            // While k1's Store::get is blocked, lookup/store/remove on other keys complete
            // immediately.
            let (_, bytes) = hit(cache.lookup("k2", CachePolicy::Default, at(1), Read::Owned));
            assert_eq!(&bytes[..], b"two");
            assert!(cache.store("k3", None, &response(FRESH, b"three"), at(1)));
            cache.remove("k2");
            assert_eq!(cache.len(), 2);

            let put_gate = store.gate(Op::Put, "k4");
            let done_clone = std::sync::Arc::clone(&done);
            let cache_ref = &cache;
            scope.spawn(move || {
                assert!(cache_ref.store("k4", None, &response(FRESH, b"four"), at(1)));
                done_clone.wait();
            });
            put_gate.wait_entered();
            // Even with k1's get AND k4's put both in flight, k3 lookup proceeds immediately.
            let (_, bytes) = hit(cache.lookup("k3", CachePolicy::Default, at(2), Read::Owned));
            assert_eq!(&bytes[..], b"three");

            put_gate.release();
            done.wait();
            gate.release();
        });
        assert_eq!(cache.len(), 3);
        assert_eq!(cache.used_bytes(), 3 + 5 + 4);
    }

    #[test]
    fn concurrent_lookups_on_the_same_key_run_store_get_in_parallel() {
        use std::sync::{Arc, Barrier};

        use crate::test_store::{BlockingStore, Op};

        let store = BlockingStore::default();
        let cache = ByteCache::open(store.clone(), 1024);
        assert!(cache.store("k1", None, &response(FRESH, b"shared"), at(0)));

        let barrier = Arc::new(Barrier::new(2));
        store.barrier(Op::Get, "k1", barrier, 2);

        std::thread::scope(|scope| {
            let a =
                scope.spawn(|| hit(cache.lookup("k1", CachePolicy::Default, at(1), Read::Owned)));
            let b =
                scope.spawn(|| hit(cache.lookup("k1", CachePolicy::Default, at(1), Read::Owned)));
            assert_eq!(&a.join().unwrap().1[..], b"shared");
            assert_eq!(&b.join().unwrap().1[..], b"shared");
        });
    }

    #[test]
    fn same_key_lookup_store_remove_and_clear_preserve_invariants() {
        use crate::test_store::{BlockingStore, Op};

        // 1. Lookup in flight while store replaces the same key.
        let store = BlockingStore::default();
        let cache = ByteCache::open(store.clone(), 1024);
        assert!(cache.store("k1", None, &response(FRESH, b"v1"), at(0)));
        let gate = store.gate(Op::Get, "k1");
        std::thread::scope(|scope| {
            let reader =
                scope.spawn(|| hit(cache.lookup("k1", CachePolicy::Default, at(1), Read::Owned)));
            gate.wait_entered();
            let writer = scope.spawn(|| cache.store("k1", None, &response(FRESH, b"v222"), at(2)));
            gate.release();
            assert_eq!(&reader.join().unwrap().1[..], b"v1");
            assert!(writer.join().unwrap());
        });
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.used_bytes(), 4);
        assert_eq!(
            &hit(cache.lookup("k1", CachePolicy::Default, at(3), Read::Owned)).1[..],
            b"v222"
        );

        // 2. Store in flight while lookup reads the same key -> lookup sees the new value.
        let put_gate = store.gate(Op::Put, "k1");
        std::thread::scope(|scope| {
            let writer =
                scope.spawn(|| cache.store("k1", None, &response(FRESH, b"v33333"), at(4)));
            put_gate.wait_entered();
            let reader =
                scope.spawn(|| hit(cache.lookup("k1", CachePolicy::Default, at(5), Read::Owned)));
            put_gate.release();
            assert!(writer.join().unwrap());
            assert_eq!(&reader.join().unwrap().1[..], b"v33333");
        });
        assert_eq!(cache.used_bytes(), 6);

        // 3. Lookup in flight while clear runs -> everything drains cleanly and accounting is 0.
        assert!(cache.store("k2", None, &response(FRESH, b"two"), at(4)));
        let clear_gate = store.gate(Op::Get, "k1");
        std::thread::scope(|scope| {
            let reader =
                scope.spawn(|| hit(cache.lookup("k1", CachePolicy::Default, at(6), Read::Owned)));
            clear_gate.wait_entered();
            let clearer = scope.spawn(|| cache.clear());
            clear_gate.release();
            assert_eq!(&reader.join().unwrap().1[..], b"v33333");
            clearer.join().unwrap();
        });
        assert!(cache.is_empty());
        assert_eq!(cache.used_bytes(), 0);
        assert!(store.inner.entries().is_empty());
    }

    #[test]
    fn failed_lookup_and_trim_races_preserve_used_bytes() {
        use crate::test_store::{BlockingStore, Op};

        // Failed lookup concurrent with remove.
        let store = BlockingStore::default();
        let cache = ByteCache::open(store.clone(), 8);
        assert!(cache.store("k1", None, &response(FRESH, b"aaaa"), at(1)));
        store.inner.delete("k1").unwrap();
        let gate = store.gate(Op::Get, "k1");
        std::thread::scope(|scope| {
            let reader =
                scope.spawn(|| cache.lookup("k1", CachePolicy::Default, at(2), Read::Owned));
            gate.wait_entered();
            let remover = scope.spawn(|| cache.remove("k1"));
            gate.release();
            assert!(is_plain_fetch(&reader.join().unwrap()));
            remover.join().unwrap();
        });
        assert!(cache.is_empty());
        assert_eq!(cache.used_bytes(), 0);

        // Trim eviction concurrent with lookup on the victim.
        assert!(cache.store("k1", None, &response(FRESH, b"aaaa"), at(1)));
        assert!(cache.store("k2", None, &response(FRESH, b"bbbb"), at(2)));
        let trim_gate = store.gate(Op::Get, "k1");
        std::thread::scope(|scope| {
            let reader =
                scope.spawn(|| hit(cache.lookup("k1", CachePolicy::Default, at(3), Read::Owned)));
            trim_gate.wait_entered();
            let writer = scope.spawn(|| cache.store("k3", None, &response(FRESH, b"cccc"), at(4)));
            trim_gate.release();
            assert_eq!(&reader.join().unwrap().1[..], b"aaaa");
            assert!(writer.join().unwrap());
        });
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.used_bytes(), 8);
        assert_eq!(store.inner.entries().len(), 2);
    }
}
