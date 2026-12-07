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
//! it released. Non-blocking `writing`/`deleting` sets and entry generation
//! counters reconcile overlapping calls on the same key while operations on
//! distinct keys proceed in parallel.

use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use http::HeaderMap;
use rustc_hash::{FxHashMap, FxHashSet};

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
}

#[derive(Default)]
struct Index {
    slots: FxHashMap<String, Slot>,
    used: u64,
    next_generation: u64,
    writing: FxHashSet<String>,
    deleting: FxHashSet<String>,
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

    fn reserve_write(&mut self, key: &str) -> bool {
        if self.writing.contains(key) || self.deleting.contains(key) {
            return false;
        }
        self.writing.insert(key.to_owned());
        true
    }

    fn still_current(&self, key: &str, generation: u64) -> bool {
        !self.writing.contains(key)
            && self
                .slots
                .get(key)
                .is_some_and(|slot| slot.generation == generation)
    }

    fn read_failed(&mut self, key: &str, generation: u64) -> bool {
        if self.writing.contains(key) || self.deleting.contains(key) {
            return false;
        }
        let current = self
            .slots
            .get(key)
            .is_some_and(|slot| slot.generation == generation);
        if !current {
            return false;
        }
        if let Some(slot) = self.slots.remove(key) {
            self.used -= slot.entry.meta.len;
        }
        self.deleting.insert(key.to_owned());
        true
    }

    fn touch_failed(&mut self, key: &str, generation: u64, now: SystemTime, previous: SystemTime) {
        if let Some(slot) = self.slots.get_mut(key)
            && slot.generation == generation
            && slot.persisted == now
        {
            slot.persisted = previous;
        }
    }

    fn plan_trim(&mut self, budget: u64) -> Vec<String> {
        let mut victims = Vec::new();
        while self.used > budget {
            let Some(victim) = self
                .slots
                .values()
                .filter(|slot| !self.writing.contains(&slot.entry.meta.key))
                .min_by_key(|slot| slot.entry.meta.last_used)
                .map(|slot| slot.entry.meta.key.clone())
            else {
                break;
            };
            if let Some(slot) = self.slots.remove(&victim) {
                self.used -= slot.entry.meta.len;
                self.deleting.insert(victim.clone());
                victims.push(victim);
            }
        }
        victims
    }

    fn plan_clear(&mut self) -> Vec<String> {
        let slots = std::mem::take(&mut self.slots);
        self.used = 0;
        let mut doomed = Vec::with_capacity(slots.len());
        for (key, _) in slots {
            if !self.writing.contains(&key) {
                self.deleting.insert(key.clone());
                doomed.push(key);
            }
        }
        doomed
    }
}

fn lock(index: &Mutex<Index>) -> MutexGuard<'_, Index> {
    index.lock().unwrap_or_else(PoisonError::into_inner)
}

struct InFlight<'a> {
    index: &'a Mutex<Index>,
    key: String,
    delete: bool,
    settled: bool,
}

impl<'a> InFlight<'a> {
    fn put(index: &'a Mutex<Index>, key: String) -> Self {
        Self {
            index,
            key,
            delete: false,
            settled: false,
        }
    }

    fn delete(index: &'a Mutex<Index>, key: String) -> Self {
        Self {
            index,
            key,
            delete: true,
            settled: false,
        }
    }

    fn finish_put(
        mut self,
        meta: Meta,
        media_type: Option<String>,
        response: StoredResponse,
        now: SystemTime,
        budget: u64,
    ) -> bool {
        self.settled = true;
        let mut index = lock(self.index);
        index.writing.remove(&self.key);
        let generation = index.next_generation();
        let len = meta.len;
        let slot = Slot {
            entry: Entry {
                meta,
                media_type,
                response,
            },
            persisted: now,
            generation,
        };
        if let Some(previous) = index.slots.insert(self.key.clone(), slot) {
            index.used -= previous.entry.meta.len;
        }
        index.used += len;
        index.used > budget
    }

    fn finish_refresh(
        mut self,
        meta: Meta,
        response: StoredResponse,
        generation: u64,
        persisted: Option<SystemTime>,
    ) -> Result<Entry, Option<Self>> {
        self.settled = true;
        let mut index = lock(self.index);
        index.writing.remove(&self.key);
        if !index.still_current(&self.key, generation) {
            if index.deleting.contains(&self.key) {
                return Err(None);
            }
            index.deleting.insert(self.key.clone());
            return Err(Some(Self::delete(
                self.index,
                std::mem::take(&mut self.key),
            )));
        }
        let next_generation = index.next_generation();
        let slot = index
            .slots
            .get_mut(&self.key)
            .expect("still_current verified slot");
        slot.entry.meta = meta;
        slot.entry.response = response;
        slot.generation = next_generation;
        if let Some(persisted) = persisted {
            slot.persisted = persisted;
        }
        Ok(slot.entry.clone())
    }

    fn upgrade_to_delete(mut self, generation: u64) -> Option<Self> {
        self.settled = true;
        let mut index = lock(self.index);
        index.writing.remove(&self.key);
        let matches = index
            .slots
            .get(&self.key)
            .is_some_and(|slot| slot.generation == generation);
        if !matches || index.deleting.contains(&self.key) {
            return None;
        }
        if let Some(slot) = index.slots.remove(&self.key) {
            index.used -= slot.entry.meta.len;
        }
        index.deleting.insert(self.key.clone());
        Some(Self::delete(self.index, std::mem::take(&mut self.key)))
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let mut index = lock(self.index);
        if self.delete {
            index.deleting.remove(&self.key);
        } else {
            index.writing.remove(&self.key);
        }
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
        let (entry, generation, touch_prev) = {
            let mut index = self.index();
            let stored = index.slots.get(key).map(|slot| &slot.entry.response);
            match plan(policy, stored, now) {
                Plan::UseStored => {
                    let slot = index.slots.get_mut(key).expect("UseStored implies a slot");
                    slot.entry.meta.last_used = now;
                    let touch_prev = if touch_due(slot.persisted, now) {
                        Some(std::mem::replace(&mut slot.persisted, now))
                    } else {
                        None
                    };
                    (slot.entry.clone(), slot.generation, touch_prev)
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

        let Some(bytes) = self.read_body(key, entry.meta.len, &entry.meta.record, read) else {
            if self.index().read_failed(key, generation) {
                self.delete_reserved(key);
            }
            return Self::lookup_without_entry(policy, now);
        };

        if !self.index().still_current(key, generation) {
            return Self::lookup_without_entry(policy, now);
        }

        if let Some(previous) = touch_prev
            && self.store.touch(key, now).is_err()
        {
            self.index().touch_failed(key, generation, now, previous);
        }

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
        if !self.index().reserve_write(key) {
            return false;
        }
        let in_flight = InFlight::put(&self.index, key.to_owned());
        let meta = Meta {
            key: key.to_owned(),
            len,
            last_used: now,
            record: stored.to_record(media_type),
        };
        if self.store.put(&meta, &response.body).is_err() {
            return false;
        }
        let needs_trim = in_flight.finish_put(
            meta,
            media_type.map(str::to_owned),
            stored,
            now,
            self.budget,
        );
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
        let (in_flight, meta, old_record, response, persisted, generation) = {
            let mut index = self.index();
            if index.writing.contains(key) || index.deleting.contains(key) {
                return None;
            }
            let slot = index.slots.get(key)?;
            let response = slot.entry.response.refreshed_by(not_modified, now);
            let mut meta = slot.entry.meta.clone();
            let old_record = meta.record.clone();
            meta.record = response.to_record(slot.entry.media_type.as_deref());
            meta.last_used = now;
            let persisted = slot.persisted;
            let generation = slot.generation;
            index.writing.insert(key.to_owned());
            let in_flight = InFlight::put(&self.index, key.to_owned());
            (in_flight, meta, old_record, response, persisted, generation)
        };

        let put_ok = self.store.put_meta(&meta).is_ok();
        let expected_record = if put_ok { &meta.record } else { &old_record };
        let Some(bytes) = self.read_body(key, meta.len, expected_record, read) else {
            if let Some(_delete_guard) = in_flight.upgrade_to_delete(generation) {
                let _ = self.store.delete(key);
            }
            return None;
        };
        let should_touch = !put_ok
            && touch_due(persisted, now)
            && self
                .index()
                .slots
                .get(key)
                .is_some_and(|slot| slot.generation == generation);
        let touched = should_touch && self.store.touch(key, now).is_ok();
        let persisted = (put_ok || touched).then_some(now);
        match in_flight.finish_refresh(meta, response, generation, persisted) {
            Ok(entry) => Some((entry, bytes)),
            Err(delete_guard) => {
                if let Some(_delete_guard) = delete_guard {
                    let _ = self.store.delete(key);
                }
                None
            }
        }
    }

    #[must_use]
    pub fn map_body(&self, key: &str) -> Option<Bytes> {
        let (len, expected_record, generation) = {
            let index = self.index();
            let slot = index.slots.get(key)?;
            (
                slot.entry.meta.len,
                slot.entry.meta.record.clone(),
                slot.generation,
            )
        };
        let bytes = self.store.map_body(key)?;
        if self.verified_mapping(key, len, &expected_record, &bytes)
            && self.index().still_current(key, generation)
        {
            Some(bytes)
        } else {
            if self.index().read_failed(key, generation) {
                self.delete_reserved(key);
            }
            None
        }
    }

    pub fn remove(&self, key: &str) {
        let delete = {
            let mut index = self.index();
            if let Some(slot) = index.slots.remove(key) {
                index.used -= slot.entry.meta.len;
            }
            if index.writing.contains(key) || index.deleting.contains(key) {
                false
            } else {
                index.deleting.insert(key.to_owned());
                true
            }
        };
        if delete {
            self.delete_reserved(key);
        }
    }

    pub fn clear(&self) {
        let doomed = self.index().plan_clear();
        for key in doomed {
            self.delete_reserved(&key);
        }
    }

    fn delete_reserved(&self, key: &str) {
        let _guard = InFlight::delete(&self.index, key.to_owned());
        let _ = self.store.delete(key);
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

    fn read_body(
        &self,
        key: &str,
        len: u64,
        expected_record: &serde_json::Value,
        read: Read,
    ) -> Option<Bytes> {
        if read == Read::Mapped
            && let Some(bytes) = self.store.map_body(key)
        {
            return self
                .verified_mapping(key, len, expected_record, &bytes)
                .then_some(bytes);
        }
        match self.store.get(key) {
            Ok(Some((meta, bytes)))
                if meta.key == key
                    && meta.len == len
                    && meta.record == *expected_record
                    && bytes.len() as u64 == len =>
            {
                Some(bytes)
            }
            _ => None,
        }
    }

    fn verified_mapping(
        &self,
        key: &str,
        len: u64,
        expected_record: &serde_json::Value,
        bytes: &Bytes,
    ) -> bool {
        bytes.len() as u64 == len
            && matches!(
                self.store.get_meta(key),
                Ok(Some(meta))
                    if meta.key == key
                        && meta.len == len
                        && meta.record == *expected_record
            )
    }

    fn trim(&self) {
        let victims = self.index().plan_trim(self.budget);
        for victim in victims {
            self.delete_reserved(&victim);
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
    fn concurrent_store_on_writing_key_returns_false_without_blocking() {
        use crate::test_store::{BlockingStore, Op};

        let store = BlockingStore::default();
        let cache = ByteCache::open(store.clone(), 1024);
        let put_gate = store.gate(Op::Put, "k1");

        std::thread::scope(|scope| {
            let writer = scope.spawn(|| cache.store("k1", None, &response(FRESH, b"v1"), at(0)));
            put_gate.wait_entered();

            assert!(!cache.store("k1", None, &response(FRESH, b"v222"), at(1)));

            put_gate.release();
            assert!(writer.join().unwrap());
        });

        assert_eq!(cache.len(), 1);
        assert_eq!(cache.used_bytes(), 2);
        assert_eq!(
            &hit(cache.lookup("k1", CachePolicy::Default, at(2), Read::Owned)).1[..],
            b"v1"
        );
        assert!(cache.store("k1", None, &response(FRESH, b"v222"), at(3)));
        assert_eq!(cache.used_bytes(), 4);
    }

    #[test]
    fn failed_lookup_does_not_evict_a_newer_generation() {
        use crate::test_store::{BlockingStore, Op};

        let store = BlockingStore::default();
        let cache = ByteCache::open(store.clone(), 1024);
        assert!(cache.store("k1", None, &response(FRESH, b"aaaa"), at(0)));
        store.inner.delete("k1").unwrap();

        let get_gate = store.gate_after(Op::Get, "k1");
        std::thread::scope(|scope| {
            let reader =
                scope.spawn(|| cache.lookup("k1", CachePolicy::Default, at(1), Read::Owned));
            get_gate.wait_entered();

            cache.clear();
            assert!(cache.store("k1", None, &response(FRESH, b"bbbb"), at(2)));

            get_gate.release();
            assert!(is_plain_fetch(&reader.join().unwrap()));
        });

        assert_eq!(cache.len(), 1);
        assert_eq!(cache.used_bytes(), 4);
        assert!(store.inner.holds("k1"));
        assert_eq!(
            &hit(cache.lookup("k1", CachePolicy::Default, at(3), Read::Owned)).1[..],
            b"bbbb"
        );
    }

    #[test]
    fn clear_finishes_in_one_bounded_pass_with_concurrent_store() {
        use crate::test_store::{BlockingStore, Op};

        let store = BlockingStore::default();
        let cache = ByteCache::open(store.clone(), 1024);
        assert!(cache.store("k1", None, &response(FRESH, b"one"), at(0)));
        assert!(cache.store("k2", None, &response(FRESH, b"two"), at(0)));

        let put_gate = store.gate(Op::Put, "k3");
        std::thread::scope(|scope| {
            let writer = scope.spawn(|| cache.store("k3", None, &response(FRESH, b"three"), at(1)));
            put_gate.wait_entered();

            cache.clear();
            assert!(!store.inner.holds("k1"));
            assert!(!store.inner.holds("k2"));

            put_gate.release();
            assert!(writer.join().unwrap());
        });

        assert_eq!(cache.len(), 1);
        assert_eq!(cache.used_bytes(), 5);
        assert!(store.inner.holds("k3"));
    }

    #[test]
    fn failed_lookup_and_trim_races_preserve_used_bytes() {
        use crate::test_store::{BlockingStore, Op};

        let store = BlockingStore::default();
        let cache = ByteCache::open(store.clone(), 8);
        assert!(cache.store("k1", None, &response(FRESH, b"aaaa"), at(1)));
        store.inner.delete("k1").unwrap();
        let gate = store.gate_after(Op::Get, "k1");
        std::thread::scope(|scope| {
            let reader =
                scope.spawn(|| cache.lookup("k1", CachePolicy::Default, at(2), Read::Owned));
            gate.wait_entered();
            cache.remove("k1");
            gate.release();
            assert!(is_plain_fetch(&reader.join().unwrap()));
        });
        assert!(cache.is_empty());
        assert_eq!(cache.used_bytes(), 0);

        assert!(cache.store("k1", None, &response(FRESH, b"aaaa"), at(1)));
        assert!(cache.store("k2", None, &response(FRESH, b"bbbb"), at(2)));
        let trim_gate = store.gate_after(Op::Get, "k1");
        std::thread::scope(|scope| {
            let reader =
                scope.spawn(|| hit(cache.lookup("k1", CachePolicy::Default, at(3), Read::Owned)));
            trim_gate.wait_entered();
            assert!(cache.store("k3", None, &response(FRESH, b"cccc"), at(4)));
            trim_gate.release();
            assert_eq!(&reader.join().unwrap().1[..], b"aaaa");
        });
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.used_bytes(), 8);
        assert_eq!(store.inner.entries().len(), 2);
    }

    #[test]
    fn same_length_concurrent_overwrite_does_not_pair_stale_entry_with_new_body() {
        use crate::test_store::{BlockingStore, Op};

        let store = BlockingStore::default();
        let cache = ByteCache::open(store.clone(), 1024);
        assert!(cache.store(
            "k1",
            None,
            &response(
                &[("cache-control", "max-age=100"), ("etag", "\"v1\"")],
                b"aaaa"
            ),
            at(0),
        ));

        let get_gate = store.gate(Op::Get, "k1");
        std::thread::scope(|scope| {
            let reader =
                scope.spawn(|| cache.lookup("k1", CachePolicy::Default, at(1), Read::Owned));
            get_gate.wait_entered();

            assert!(cache.store(
                "k1",
                None,
                &response(
                    &[("cache-control", "max-age=100"), ("etag", "\"v2\"")],
                    b"bbbb"
                ),
                at(2),
            ));

            get_gate.release();
            assert!(is_plain_fetch(&reader.join().unwrap()));
        });

        let (entry_b, bytes_b) = hit(cache.lookup("k1", CachePolicy::Default, at(3), Read::Owned));
        assert_eq!(entry_b.response.headers.get("etag").unwrap(), "\"v2\"");
        assert_eq!(&bytes_b[..], b"bbbb");

        let get_after_gate = store.gate_after(Op::Get, "k1");
        std::thread::scope(|scope| {
            let reader =
                scope.spawn(|| cache.lookup("k1", CachePolicy::Default, at(4), Read::Owned));
            get_after_gate.wait_entered();

            assert!(cache.store(
                "k1",
                None,
                &response(
                    &[("cache-control", "max-age=100"), ("etag", "\"v3\"")],
                    b"cccc"
                ),
                at(5),
            ));

            get_after_gate.release();
            assert!(is_plain_fetch(&reader.join().unwrap()));
        });

        let (entry_c, bytes_c) = hit(cache.lookup("k1", CachePolicy::Default, at(6), Read::Owned));
        assert_eq!(entry_c.response.headers.get("etag").unwrap(), "\"v3\"");
        assert_eq!(&bytes_c[..], b"cccc");
    }

    #[test]
    fn refreshed_raced_by_remove_or_clear_returns_none_and_cleans_store() {
        use crate::test_store::{BlockingStore, Op};

        let store = BlockingStore::default();
        let cache = ByteCache::open(store.clone(), 1024);
        assert!(cache.store(
            "k1",
            None,
            &response(
                &[("cache-control", "max-age=10"), ("etag", "\"v1\"")],
                b"aaaa"
            ),
            at(0),
        ));

        let get_gate = store.gate(Op::Get, "k1");
        std::thread::scope(|scope| {
            let refresher = scope.spawn(|| {
                cache.refreshed(
                    "k1",
                    &headers(&[("cache-control", "max-age=600")]),
                    at(20),
                    Read::Owned,
                )
            });
            get_gate.wait_entered();
            cache.remove("k1");
            get_gate.release();
            assert!(refresher.join().unwrap().is_none());
        });
        assert!(cache.is_empty());
        assert_eq!(cache.used_bytes(), 0);
        assert!(!store.inner.holds("k1"));

        assert!(cache.store(
            "k1",
            None,
            &response(
                &[("cache-control", "max-age=10"), ("etag", "\"v1\"")],
                b"aaaa"
            ),
            at(30),
        ));
        let clear_gate = store.gate(Op::Get, "k1");
        std::thread::scope(|scope| {
            let refresher = scope.spawn(|| {
                cache.refreshed(
                    "k1",
                    &headers(&[("cache-control", "max-age=600")]),
                    at(50),
                    Read::Owned,
                )
            });
            clear_gate.wait_entered();
            cache.clear();
            clear_gate.release();
            assert!(refresher.join().unwrap().is_none());
        });
        assert!(cache.is_empty());
        assert_eq!(cache.used_bytes(), 0);
        assert!(!store.inner.holds("k1"));
    }
}
