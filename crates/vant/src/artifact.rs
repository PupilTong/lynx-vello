//! The derived-artifact tier: what an engine derives from a source text —
//! compiled bytecode, in practice — kept so the next load of the same text
//! reads it back instead of deriving it again.
//!
//! Deriving is the expensive half. Reading a derived artifact back costs a
//! fraction of compiling the text it came from, so a script that ran once,
//! in this process or an earlier one, should not be compiled again. The
//! artifact is opaque here: this module names no engine and never looks
//! inside one.
//!
//! The engine looks an artifact up in the process-wide memory tier
//! synchronously, at the moment it would derive one; the resource system,
//! which owns the embedder's Store, preloads stored artifacts before it
//! delivers a script's text and flushes new ones later. A host with no Store
//! skips that role: the memory tier alone then serves, with the same keys,
//! so artifacts are still shared by every engine instance in the process,
//! and adding a Store later changes no caller.
//!
//! An artifact a compile inserted stays in memory until the budget trims
//! it. One admitted from the store stays for the loads that planned to read
//! it, since the engine copies what it reads and the store keeps it: each
//! load whose preload found it, in the store or resident, counts one read,
//! and the last `get` of those takes it out. Finding it resident and
//! counting the read are one step under the memory tier's lock, so a second
//! view that loads the same text before the first view's realm reads it
//! still finds it. A load that never makes the read it planned, a view ended
//! before its script ran, leaves the artifact until the budget trims it, as
//! every resident artifact was before admitted ones left on a read.
//!
//! Both key hashes use fixed keys, since they name content across processes
//! and runs. An engine typically reads its artifacts with a reader that
//! trusts its input, so [`decode`] verifies every field and the checksum
//! before it hands the payload over, and an entry that fails is deleted.
//! Entries another engine build wrote are deleted at open: a new build
//! wipes the namespace.
//!
//! The tier's decisions are IO-free steps on one index type, so that two
//! drivers can run them: [`ArtifactCache`] over a synchronous [`Store`], and
//! [`AsyncArtifactCache`] over an [`AsyncStore`] (a browser's Cache API).
//! Both release the index lock across every Store IO call and across
//! encoding, and reconcile overlapping operations with per-key in-flight
//! guards and entry generation counters.
//!
//! Entries are content-addressed: two processes that write one key write
//! identical bytes, so a flush needs no lock across processes and there is
//! no shared index file. Each process rebuilds its index from a scan of the
//! store and treats it as a hint, since the store may lose entries at any
//! time ([`Volatility::EvictableAnytime`](crate::Volatility)).

use std::collections::VecDeque;
use std::hash::Hasher;
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use rustc_hash::{FxHashMap, FxHashSet};

use crate::byte_cache::touch_due;
use crate::platform::{AsyncStore, Meta, Store};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct SourceDigest(pub u128);

impl SourceDigest {
    #[must_use]
    pub fn of(text: &[u8]) -> Self {
        Self(siphasher::sip128::SipHasher13::new().hash(text).as_u128())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct EngineId(pub u64);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Variant(pub u64);

impl Variant {
    #[must_use]
    pub fn of(parts: &[&[u8]]) -> Self {
        let mut hasher = siphasher::sip::SipHasher13::new();
        for part in parts {
            hasher.write(&(part.len() as u64).to_le_bytes());
            hasher.write(part);
        }
        Self(hasher.finish())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ArtifactKey {
    pub source: SourceDigest,
    pub variant: Variant,
}

type Name = (EngineId, ArtifactKey);

const PENDING_LIMIT: usize = 256;

pub struct Artifacts {
    state: Mutex<State>,
    has_pending: AtomicBool,
}

struct State {
    entries: FxHashMap<Name, Resident>,
    pending: VecDeque<Name>,
    budget: usize,
    used: usize,
    clock: u64,
}

struct Resident {
    artifact: Bytes,
    last_used: u64,
    planned_reads: Option<NonZeroUsize>,
}

impl State {
    fn tick(&mut self) -> u64 {
        self.clock += 1;
        self.clock
    }

    fn keep(&mut self, name: Name, artifact: Bytes, planned_reads: Option<NonZeroUsize>) -> bool {
        if let Some(previous) = self.entries.remove(&name) {
            self.used -= previous.artifact.len();
        }
        if self.budget == 0 || artifact.len() > self.budget {
            self.pending.retain(|pending| *pending != name);
            return false;
        }
        let last_used = self.tick();
        self.used += artifact.len();
        self.entries.insert(
            name,
            Resident {
                artifact,
                last_used,
                planned_reads,
            },
        );
        self.trim(Some(name));
        true
    }

    fn remove(&mut self, name: Name) {
        if let Some(resident) = self.entries.remove(&name) {
            self.used -= resident.artifact.len();
            self.pending.retain(|pending| *pending != name);
        }
    }

    fn trim(&mut self, spared: Option<Name>) {
        while self.used > self.budget {
            let victim = self
                .entries
                .iter()
                .filter(|(name, _)| spared != Some(**name))
                .min_by_key(|(_, resident)| resident.last_used)
                .map(|(name, _)| *name);
            let Some(victim) = victim else {
                break;
            };
            self.remove(victim);
        }
    }
}

impl std::fmt::Debug for Artifacts {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let state = self.state();
        formatter
            .debug_struct("Artifacts")
            .field("len", &state.entries.len())
            .field("budget", &state.budget)
            .field("used", &state.used)
            .field("pending", &state.pending.len())
            .finish_non_exhaustive()
    }
}

impl Artifacts {
    pub const DEFAULT_BUDGET_BYTES: usize = 32 * 1024 * 1024;

    #[must_use]
    pub fn new(budget_bytes: usize) -> Self {
        Self {
            state: Mutex::new(State {
                entries: FxHashMap::default(),
                pending: VecDeque::new(),
                budget: budget_bytes,
                used: 0,
                clock: 0,
            }),
            has_pending: AtomicBool::new(false),
        }
    }

    pub fn global() -> &'static Arc<Artifacts> {
        static GLOBAL: OnceLock<Arc<Artifacts>> = OnceLock::new();
        GLOBAL.get_or_init(|| Arc::new(Self::new(Self::DEFAULT_BUDGET_BYTES)))
    }

    #[must_use]
    pub fn budget(&self) -> usize {
        self.state().budget
    }

    pub fn set_budget(&self, budget_bytes: usize) {
        let mut state = self.state();
        state.budget = budget_bytes;
        state.trim(None);
        self.sync_pending(&state);
    }

    #[must_use]
    pub fn used_bytes(&self) -> usize {
        self.state().used
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.state().entries.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.state().entries.is_empty()
    }

    #[must_use]
    pub fn get(&self, engine: EngineId, key: ArtifactKey) -> Option<Bytes> {
        let mut state = self.state();
        let stamp = state.tick();
        let resident = state.entries.get_mut(&(engine, key))?;
        let artifact = resident.artifact.clone();
        match resident.planned_reads {
            Some(reads) if reads == NonZeroUsize::MIN => state.remove((engine, key)),
            Some(reads) => {
                resident.planned_reads = NonZeroUsize::new(reads.get() - 1);
                resident.last_used = stamp;
            }
            None => resident.last_used = stamp,
        }
        Some(artifact)
    }

    #[must_use]
    pub fn contains(&self, engine: EngineId, key: ArtifactKey) -> bool {
        self.state().entries.contains_key(&(engine, key))
    }

    fn plan_read(&self, engine: EngineId, key: ArtifactKey) -> bool {
        let mut state = self.state();
        let Some(resident) = state.entries.get_mut(&(engine, key)) else {
            return false;
        };
        resident.planned_reads = resident.planned_reads.map(|reads| reads.saturating_add(1));
        true
    }

    pub fn insert(&self, engine: EngineId, key: ArtifactKey, artifact: Bytes) {
        let name = (engine, key);
        let mut state = self.state();
        if state.keep(name, artifact, None) && !state.pending.contains(&name) {
            if state.pending.len() == PENDING_LIMIT {
                state.pending.pop_front();
            }
            state.pending.push_back(name);
        }
        self.sync_pending(&state);
    }

    pub fn admit(&self, engine: EngineId, key: ArtifactKey, artifact: Bytes) {
        self.admitted(engine, key, artifact);
    }

    fn admitted(&self, engine: EngineId, key: ArtifactKey, artifact: Bytes) -> bool {
        let name = (engine, key);
        let mut state = self.state();
        let planned_reads = match state.entries.get(&name) {
            Some(resident) => resident.planned_reads.map(|reads| reads.saturating_add(1)),
            None => Some(NonZeroUsize::MIN),
        };
        let kept = state.keep(name, artifact, planned_reads);
        state.pending.retain(|pending| *pending != name);
        self.sync_pending(&state);
        kept
    }

    #[must_use]
    pub fn has_pending(&self) -> bool {
        self.has_pending.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn take_pending(&self) -> Vec<(EngineId, ArtifactKey, Bytes)> {
        let mut state = self.state();
        let pending = std::mem::take(&mut state.pending);
        self.sync_pending(&state);
        pending
            .into_iter()
            .filter_map(|name| {
                let resident = state.entries.get(&name)?;
                Some((name.0, name.1, resident.artifact.clone()))
            })
            .collect()
    }

    pub fn remove(&self, engine: EngineId, key: ArtifactKey) {
        let mut state = self.state();
        state.remove((engine, key));
        self.sync_pending(&state);
    }

    pub fn clear(&self) {
        let mut state = self.state();
        state.entries.clear();
        state.pending.clear();
        state.used = 0;
        self.sync_pending(&state);
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn sync_pending(&self, state: &State) {
        self.has_pending
            .store(!state.pending.is_empty(), Ordering::Release);
    }
}

const MAGIC: &[u8; 8] = b"VANTART\0";
const FORMAT: u32 = 1;
const HEADER_LEN: usize = 8 + 4 + 8 + 16 + 8 + 8 + 8;

#[must_use]
pub fn encode(engine: EngineId, key: ArtifactKey, artifact: &[u8]) -> Vec<u8> {
    let mut entry = Vec::with_capacity(HEADER_LEN + artifact.len());
    entry.extend_from_slice(MAGIC);
    entry.extend_from_slice(&FORMAT.to_le_bytes());
    entry.extend_from_slice(&engine.0.to_le_bytes());
    entry.extend_from_slice(&key.source.0.to_le_bytes());
    entry.extend_from_slice(&key.variant.0.to_le_bytes());
    entry.extend_from_slice(&(artifact.len() as u64).to_le_bytes());
    entry.extend_from_slice(&crc64(artifact).to_le_bytes());
    entry.extend_from_slice(artifact);
    entry
}

#[must_use]
pub fn decode(entry: &Bytes, engine: EngineId, key: ArtifactKey) -> Option<Bytes> {
    let header = entry.get(..HEADER_LEN)?;
    let payload = &entry[HEADER_LEN..];
    let valid = header[..8] == MAGIC[..]
        && u32::from_le_bytes(field(header, 8)) == FORMAT
        && u64::from_le_bytes(field(header, 12)) == engine.0
        && u128::from_le_bytes(field(header, 20)) == key.source.0
        && u64::from_le_bytes(field(header, 36)) == key.variant.0
        && u64::from_le_bytes(field(header, 44)) == payload.len() as u64
        && u64::from_le_bytes(field(header, 52)) == crc64(payload);
    valid.then(|| entry.slice(HEADER_LEN..))
}

fn field<const N: usize>(header: &[u8], at: usize) -> [u8; N] {
    header[at..at + N]
        .try_into()
        .expect("the header is HEADER_LEN bytes long")
}

const CRC64_POLY: u64 = 0x42F0_E1EB_A9EA_3693;

const CRC64_TABLE: [u64; 256] = crc64_table();

const fn crc64_table() -> [u64; 256] {
    let mut table = [0; 256];
    let mut byte = 0;
    while byte < 256 {
        let mut crc = (byte as u64) << 56;
        let mut bit = 0;
        while bit < 8 {
            crc = if crc & (1 << 63) == 0 {
                crc << 1
            } else {
                (crc << 1) ^ CRC64_POLY
            };
            bit += 1;
        }
        table[byte] = crc;
        byte += 1;
    }
    table
}

fn crc64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0, |crc, &byte| {
        CRC64_TABLE[usize::from((crc >> 56) as u8 ^ byte)] ^ (crc << 8)
    })
}

#[derive(Clone, Copy, Debug)]
pub struct ArtifactConfig {
    pub budget_bytes: u64,
    pub ttl: Duration,
}

impl ArtifactConfig {
    pub const DEFAULT_BUDGET_BYTES: u64 = 64 * 1024 * 1024;
    pub const DEFAULT_TTL: Duration = Duration::from_hours(15 * 24);

    fn budget(&self, quota: Option<u64>) -> u64 {
        quota.map_or(self.budget_bytes, |quota| self.budget_bytes.min(quota))
    }
}

impl Default for ArtifactConfig {
    fn default() -> Self {
        Self {
            budget_bytes: Self::DEFAULT_BUDGET_BYTES,
            ttl: Self::DEFAULT_TTL,
        }
    }
}

#[derive(Default)]
struct Index {
    sources: FxHashMap<SourceDigest, Vec<Stored>>,
    len: usize,
    used: u64,
    next_generation: u64,
    writing: FxHashSet<ArtifactKey>,
    deleting: FxHashSet<ArtifactKey>,
}

struct Stored {
    variant: Variant,
    meta: Meta,
    persisted: SystemTime,
    generation: u64,
}

#[derive(Debug)]
struct Read {
    key: ArtifactKey,
    name: String,
    len: u64,
    generation: u64,
}

#[derive(Debug)]
struct Touch {
    key: ArtifactKey,
    name: String,
    generation: u64,
    previous: SystemTime,
}

struct Delete {
    key: ArtifactKey,
    name: String,
}

#[derive(Debug)]
pub struct PreloadPlan {
    source: SourceDigest,
    now: SystemTime,
    reads: Vec<Read>,
    touches: Vec<Touch>,
}

impl PreloadPlan {
    #[must_use]
    pub fn source(&self) -> SourceDigest {
        self.source
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.reads.is_empty() && self.touches.is_empty()
    }
}

impl Index {
    fn scanned(
        metas: Vec<Meta>,
        engine: EngineId,
        ttl: Duration,
        now: SystemTime,
    ) -> (Self, Vec<String>) {
        let mut index = Self::default();
        let mut doomed = Vec::new();
        for meta in metas {
            let expired = now
                .duration_since(meta.last_used)
                .is_ok_and(|unused| unused > ttl);
            let kept = parse_record(&meta.record).filter(|(owner, key)| {
                *owner == engine && meta.key == store_key(*owner, *key) && !expired
            });
            match kept {
                Some((_, key)) => {
                    let persisted = meta.last_used;
                    index.insert(key, meta, persisted);
                }
                None => doomed.push(meta.key),
            }
        }
        (index, doomed)
    }

    fn get_mut(&mut self, key: ArtifactKey) -> Option<&mut Stored> {
        self.sources
            .get_mut(&key.source)?
            .iter_mut()
            .find(|stored| stored.variant == key.variant)
    }

    fn contains(&self, key: ArtifactKey) -> bool {
        self.sources
            .get(&key.source)
            .is_some_and(|stored| stored.iter().any(|stored| stored.variant == key.variant))
    }

    fn insert(&mut self, key: ArtifactKey, meta: Meta, persisted: SystemTime) {
        let generation = self.next_generation;
        self.next_generation += 1;
        let stored = Stored {
            variant: key.variant,
            meta,
            persisted,
            generation,
        };
        self.used += stored.meta.len;
        let variants = self.sources.entry(key.source).or_default();
        if let Some(existing) = variants
            .iter_mut()
            .find(|existing| existing.variant == stored.variant)
        {
            self.used -= existing.meta.len;
            *existing = stored;
        } else {
            variants.push(stored);
            self.len += 1;
        }
    }

    fn remove(&mut self, key: ArtifactKey) -> Option<Stored> {
        let variants = self.sources.get_mut(&key.source)?;
        let position = variants
            .iter()
            .position(|stored| stored.variant == key.variant)?;
        let stored = variants.swap_remove(position);
        if variants.is_empty() {
            self.sources.remove(&key.source);
        }
        self.len -= 1;
        self.used -= stored.meta.len;
        Some(stored)
    }

    fn least_recently_used(&self) -> Option<ArtifactKey> {
        self.sources
            .iter()
            .flat_map(|(source, variants)| variants.iter().map(move |stored| (*source, stored)))
            .min_by_key(|(_, stored)| stored.meta.last_used)
            .map(|(source, stored)| ArtifactKey {
                source,
                variant: stored.variant,
            })
    }

    fn plan_preload(
        &mut self,
        memory: &Artifacts,
        engine: EngineId,
        source: SourceDigest,
        now: SystemTime,
    ) -> PreloadPlan {
        let mut plan = PreloadPlan {
            source,
            now,
            reads: Vec::new(),
            touches: Vec::new(),
        };
        let Some(variants) = self.sources.get(&source) else {
            return plan;
        };
        let variants: Vec<(Variant, u64, u64)> = variants
            .iter()
            .map(|stored| (stored.variant, stored.meta.len, stored.generation))
            .collect();
        for (variant, len, generation) in variants {
            let key = ArtifactKey { source, variant };
            if memory.plan_read(engine, key) {
                plan.touches.extend(self.mark_used(key, now));
            } else {
                plan.reads.push(Read {
                    key,
                    name: store_key(engine, key),
                    len,
                    generation,
                });
            }
        }
        plan
    }

    fn mark_used(&mut self, key: ArtifactKey, now: SystemTime) -> Option<Touch> {
        let stored = self.get_mut(key)?;
        stored.meta.last_used = now;
        if !touch_due(stored.persisted, now) {
            return None;
        }
        let previous = std::mem::replace(&mut stored.persisted, now);
        Some(Touch {
            key,
            name: stored.meta.key.clone(),
            generation: stored.generation,
            previous,
        })
    }

    fn touch_failed(&mut self, touch: &Touch, now: SystemTime) {
        if let Some(stored) = self.get_mut(touch.key)
            && stored.generation == touch.generation
            && stored.persisted == now
        {
            stored.persisted = touch.previous;
        }
    }

    fn read_failed(&mut self, read: &Read) -> Option<Delete> {
        let current = self
            .get_mut(read.key)
            .is_some_and(|stored| stored.generation == read.generation);
        if !current {
            return None;
        }
        self.remove(read.key);
        self.deleting.insert(read.key);
        Some(Delete {
            key: read.key,
            name: read.name.clone(),
        })
    }

    fn reserve_write(
        &mut self,
        owner: EngineId,
        engine: EngineId,
        key: ArtifactKey,
        entry_len: u64,
        budget: u64,
    ) -> bool {
        if engine != owner
            || entry_len > budget
            || self.contains(key)
            || self.writing.contains(&key)
            || self.deleting.contains(&key)
        {
            return false;
        }
        self.writing.insert(key);
        true
    }

    fn written(&mut self, key: ArtifactKey, meta: Meta) {
        self.writing.remove(&key);
        let persisted = meta.last_used;
        self.insert(key, meta, persisted);
    }

    fn put_settled(&mut self, key: ArtifactKey) {
        self.writing.remove(&key);
    }

    fn delete_settled(&mut self, key: ArtifactKey) {
        self.deleting.remove(&key);
    }

    fn plan_trim(&mut self, budget: u64) -> Vec<Delete> {
        let mut victims = Vec::new();
        while self.used > budget {
            let Some(key) = self.least_recently_used() else {
                break;
            };
            if let Some(stored) = self.remove(key) {
                self.deleting.insert(key);
                victims.push(Delete {
                    key,
                    name: stored.meta.key,
                });
            }
        }
        victims
    }

    fn plan_clear(&mut self) -> Vec<Delete> {
        let sources = std::mem::take(&mut self.sources);
        self.len = 0;
        self.used = 0;
        let mut doomed = Vec::new();
        for (source, variants) in sources {
            for stored in variants {
                let key = ArtifactKey {
                    source,
                    variant: stored.variant,
                };
                self.deleting.insert(key);
                doomed.push(Delete {
                    key,
                    name: stored.meta.key,
                });
            }
        }
        doomed
    }
}

fn verified(
    engine: EngineId,
    key: ArtifactKey,
    name: &str,
    len: u64,
    answer: Result<Option<(Meta, Bytes)>, crate::platform::StoreError>,
) -> Option<Bytes> {
    match answer {
        Ok(Some((meta, entry)))
            if meta.key == name && meta.len == len && entry.len() as u64 == len =>
        {
            decode(&entry, engine, key)
        }
        _ => None,
    }
}

pub struct ArtifactCache<S: Store> {
    memory: Arc<Artifacts>,
    engine: EngineId,
    store: S,
    budget: u64,
    index: Mutex<Index>,
}

impl<S: Store> std::fmt::Debug for ArtifactCache<S> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ArtifactCache")
            .field("engine", &self.engine)
            .field("budget", &self.budget)
            .field("len", &self.len())
            .field("used", &self.used_bytes())
            .finish_non_exhaustive()
    }
}

fn build_write(
    engine: EngineId,
    key: ArtifactKey,
    artifact: &[u8],
    now: SystemTime,
) -> (Meta, Vec<u8>) {
    let entry = encode(engine, key, artifact);
    debug_assert_eq!(entry.len(), HEADER_LEN + artifact.len());
    let meta = Meta {
        key: store_key(engine, key),
        len: entry.len() as u64,
        last_used: now,
        record: record(engine, key),
    };
    (meta, entry)
}

impl<S: Store> ArtifactCache<S> {
    #[must_use]
    pub fn open(
        memory: Arc<Artifacts>,
        store: S,
        engine: EngineId,
        config: ArtifactConfig,
        now: SystemTime,
    ) -> Self {
        let budget = config.budget(store.quota());
        let (mut index, doomed) =
            Index::scanned(store.scan().unwrap_or_default(), engine, config.ttl, now);
        for name in doomed {
            let _ = store.delete(&name);
        }
        for delete in index.plan_trim(budget) {
            let _ = store.delete(&delete.name);
            index.delete_settled(delete.key);
        }
        Self {
            memory,
            engine,
            store,
            budget,
            index: Mutex::new(index),
        }
    }

    #[must_use]
    pub fn plan_preload(&self, source: SourceDigest, now: SystemTime) -> Option<PreloadPlan> {
        let plan = self
            .index()
            .plan_preload(&self.memory, self.engine, source, now);
        (!plan.is_empty()).then_some(plan)
    }

    pub fn run_preload(&self, plan: PreloadPlan) -> usize {
        if plan.is_empty() {
            return 0;
        }
        let now = plan.now;
        let mut touches = plan.touches;
        let mut admitted = 0;
        for read in plan.reads {
            let answer = self.store.get(&read.name);
            let Some(artifact) = verified(self.engine, read.key, &read.name, read.len, answer)
            else {
                let delete = self.index().read_failed(&read);
                if let Some(delete) = delete {
                    self.delete(&delete);
                }
                continue;
            };
            if self.memory.admitted(self.engine, read.key, artifact) {
                admitted += 1;
            }
            touches.extend(self.index().mark_used(read.key, now));
        }
        for touch in touches {
            if self.store.touch(&touch.name, now).is_err() {
                self.index().touch_failed(&touch, now);
            }
        }
        admitted
    }

    pub fn preload(&self, source: SourceDigest, now: SystemTime) -> usize {
        self.plan_preload(source, now)
            .map_or(0, |plan| self.run_preload(plan))
    }

    pub fn flush(&self, now: SystemTime) -> usize {
        if !self.memory.has_pending() {
            return 0;
        }
        let pending = self.memory.take_pending();
        let mut written = 0;
        for (engine, key, artifact) in pending {
            let entry_len = (HEADER_LEN + artifact.len()) as u64;
            if !self
                .index()
                .reserve_write(self.engine, engine, key, entry_len, self.budget)
            {
                continue;
            }
            let in_flight = InFlight::put(&self.index, key);
            let (meta, entry) = build_write(engine, key, &artifact, now);
            if self.store.put(&meta, &entry).is_ok() {
                in_flight.finish_put(meta);
                written += 1;
            }
        }
        let victims = self.index().plan_trim(self.budget);
        for delete in victims {
            self.delete(&delete);
        }
        written
    }

    #[must_use]
    pub fn memory(&self) -> &Arc<Artifacts> {
        &self.memory
    }

    #[must_use]
    pub fn engine(&self) -> EngineId {
        self.engine
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.index().len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index().len == 0
    }

    #[must_use]
    pub fn used_bytes(&self) -> u64 {
        self.index().used
    }

    #[must_use]
    pub fn budget(&self) -> u64 {
        self.budget
    }

    pub fn clear(&self) {
        let doomed = self.index().plan_clear();
        for delete in doomed {
            self.delete(&delete);
        }
    }

    #[must_use]
    pub fn store_ref(&self) -> &S {
        &self.store
    }

    fn index(&self) -> MutexGuard<'_, Index> {
        lock(&self.index)
    }

    fn delete(&self, delete: &Delete) {
        let in_flight = InFlight::delete(&self.index, delete.key);
        let _ = self.store.delete(&delete.name);
        drop(in_flight);
    }
}

pub struct AsyncArtifactCache<A: AsyncStore> {
    memory: Arc<Artifacts>,
    engine: EngineId,
    store: A,
    budget: u64,
    index: Mutex<Index>,
}

impl<A: AsyncStore> std::fmt::Debug for AsyncArtifactCache<A> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("AsyncArtifactCache")
            .field("engine", &self.engine)
            .field("budget", &self.budget)
            .field("len", &self.len())
            .field("used", &self.used_bytes())
            .finish_non_exhaustive()
    }
}

struct InFlight<'a> {
    index: &'a Mutex<Index>,
    key: ArtifactKey,
    delete: bool,
    settled: bool,
}

impl<'a> InFlight<'a> {
    fn put(index: &'a Mutex<Index>, key: ArtifactKey) -> Self {
        Self {
            index,
            key,
            delete: false,
            settled: false,
        }
    }

    fn delete(index: &'a Mutex<Index>, key: ArtifactKey) -> Self {
        Self {
            index,
            key,
            delete: true,
            settled: false,
        }
    }

    fn finish_put(mut self, meta: Meta) {
        self.settled = true;
        lock(self.index).written(self.key, meta);
    }
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        if self.settled {
            return;
        }
        let mut index = lock(self.index);
        if self.delete {
            index.delete_settled(self.key);
        } else {
            index.put_settled(self.key);
        }
    }
}

fn lock(index: &Mutex<Index>) -> MutexGuard<'_, Index> {
    index.lock().unwrap_or_else(PoisonError::into_inner)
}

impl<A: AsyncStore> AsyncArtifactCache<A> {
    pub async fn open(
        memory: Arc<Artifacts>,
        store: A,
        engine: EngineId,
        config: ArtifactConfig,
        now: SystemTime,
    ) -> Self {
        let budget = config.budget(store.estimate().await.quota);
        let scanned = store.scan().await.unwrap_or_default();
        let (mut index, doomed) = Index::scanned(scanned, engine, config.ttl, now);
        for name in doomed {
            let _ = store.delete(&name).await;
        }
        for delete in index.plan_trim(budget) {
            let _ = store.delete(&delete.name).await;
            index.delete_settled(delete.key);
        }
        Self {
            memory,
            engine,
            store,
            budget,
            index: Mutex::new(index),
        }
    }

    #[must_use]
    pub fn plan_preload(&self, source: SourceDigest, now: SystemTime) -> Option<PreloadPlan> {
        let plan = self
            .index()
            .plan_preload(&self.memory, self.engine, source, now);
        (!plan.is_empty()).then_some(plan)
    }

    pub async fn run_preload(&self, plan: PreloadPlan) -> usize {
        let mut touches = plan.touches;
        let mut admitted = 0;
        for read in plan.reads {
            let answer = self.store.get(&read.name).await;
            let Some(artifact) = verified(self.engine, read.key, &read.name, read.len, answer)
            else {
                let delete = self.index().read_failed(&read);
                if let Some(delete) = delete {
                    self.delete(delete).await;
                }
                continue;
            };
            if self.memory.admitted(self.engine, read.key, artifact) {
                admitted += 1;
            }
            touches.extend(self.index().mark_used(read.key, plan.now));
        }
        for touch in touches {
            if self.store.touch(&touch.name, plan.now).await.is_err() {
                self.index().touch_failed(&touch, plan.now);
            }
        }
        admitted
    }

    pub async fn preload(&self, source: SourceDigest, now: SystemTime) -> usize {
        match self.plan_preload(source, now) {
            Some(plan) => self.run_preload(plan).await,
            None => 0,
        }
    }

    pub async fn flush(&self, now: SystemTime) -> usize {
        if !self.memory.has_pending() {
            return 0;
        }
        let pending = self.memory.take_pending();
        let mut written = 0;
        for (engine, key, artifact) in pending {
            let entry_len = (HEADER_LEN + artifact.len()) as u64;
            if !self
                .index()
                .reserve_write(self.engine, engine, key, entry_len, self.budget)
            {
                continue;
            }
            let in_flight = InFlight::put(&self.index, key);
            let (meta, entry) = build_write(engine, key, &artifact, now);
            let stored = self.store.put(&meta, Bytes::from(entry)).await.is_ok();
            if stored {
                in_flight.finish_put(meta);
                written += 1;
            }
        }
        let victims = self.index().plan_trim(self.budget);
        for delete in victims {
            self.delete(delete).await;
        }
        written
    }

    pub async fn clear(&self) {
        let doomed = self.index().plan_clear();
        for delete in doomed {
            self.delete(delete).await;
        }
    }

    #[must_use]
    pub fn memory(&self) -> &Arc<Artifacts> {
        &self.memory
    }

    #[must_use]
    pub fn engine(&self) -> EngineId {
        self.engine
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.index().len
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index().len == 0
    }

    #[must_use]
    pub fn used_bytes(&self) -> u64 {
        self.index().used
    }

    #[must_use]
    pub fn budget(&self) -> u64 {
        self.budget
    }

    #[must_use]
    pub fn store_ref(&self) -> &A {
        &self.store
    }

    fn index(&self) -> MutexGuard<'_, Index> {
        lock(&self.index)
    }

    async fn delete(&self, delete: Delete) {
        let in_flight = InFlight::delete(&self.index, delete.key);
        let _ = self.store.delete(&delete.name).await;
        drop(in_flight);
    }
}

fn store_key(engine: EngineId, key: ArtifactKey) -> String {
    format!(
        "{:016x}/{:032x}/{:016x}",
        engine.0, key.source.0, key.variant.0
    )
}

fn record(engine: EngineId, key: ArtifactKey) -> serde_json::Value {
    serde_json::json!({
        "engine": format!("{:016x}", engine.0),
        "source": format!("{:032x}", key.source.0),
        "variant": format!("{:016x}", key.variant.0),
    })
}

fn parse_record(record: &serde_json::Value) -> Option<(EngineId, ArtifactKey)> {
    let hex = |name: &str| record.get(name)?.as_str();
    Some((
        EngineId(u64::from_str_radix(hex("engine")?, 16).ok()?),
        ArtifactKey {
            source: SourceDigest(u128::from_str_radix(hex("source")?, 16).ok()?),
            variant: Variant(u64::from_str_radix(hex("variant")?, 16).ok()?),
        },
    ))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::Ordering;
    use std::time::UNIX_EPOCH;

    use super::*;
    use crate::test_store::MemStore;

    const ENGINE: EngineId = EngineId(0x0123_4567_89ab_cdef);
    const OTHER_ENGINE: EngineId = EngineId(7);
    const DAY: u64 = 86_400;

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn key_of(text: &str, variant: &str) -> ArtifactKey {
        ArtifactKey {
            source: SourceDigest::of(text.as_bytes()),
            variant: Variant::of(&[variant.as_bytes()]),
        }
    }

    fn bytes(contents: &[u8]) -> Bytes {
        Bytes::copy_from_slice(contents)
    }

    fn config(budget_bytes: u64) -> ArtifactConfig {
        ArtifactConfig {
            budget_bytes,
            ..ArtifactConfig::default()
        }
    }

    fn open(store: &MemStore, budget_bytes: u64, now: SystemTime) -> ArtifactCache<MemStore> {
        ArtifactCache::open(
            Arc::new(Artifacts::new(1 << 20)),
            store.clone(),
            ENGINE,
            config(budget_bytes),
            now,
        )
    }

    fn entry_len(payload: usize) -> u64 {
        (HEADER_LEN + payload) as u64
    }

    #[test]
    fn digests_are_pinned_and_separate_texts_and_parts() {
        assert_eq!(
            SourceDigest::of(b"export default 1;"),
            SourceDigest(0x67bc_2c81_3bf0_f5b7_7f54_b1b3_1d9c_0041),
            "a seed or algorithm change renames every stored artifact"
        );
        assert_eq!(
            Variant::of(&[b"module", b"a.js"]),
            Variant(0x2c76_b4e7_fc74_dec0)
        );
        assert_ne!(SourceDigest::of(b"a"), SourceDigest::of(b"b"));
        assert_ne!(
            Variant::of(&[b"ab", b"c"]),
            Variant::of(&[b"a", b"bc"]),
            "parts are length-prefixed"
        );
        assert_ne!(Variant::of(&[b"abc"]), Variant::of(&[b"ab", b"c"]));
    }

    #[test]
    fn remove_forgets_one_artifact_and_its_place_in_the_queue() {
        let memory = Artifacts::new(1 << 20);
        let (kept, removed) = (key_of("a", "module"), key_of("b", "module"));
        memory.insert(ENGINE, kept, bytes(b"kept"));
        memory.insert(ENGINE, removed, bytes(b"removed"));
        memory.remove(ENGINE, removed);
        memory.remove(ENGINE, key_of("never", "module"));
        assert!(memory.contains(ENGINE, kept));
        assert!(!memory.contains(ENGINE, removed));
        assert_eq!(memory.used_bytes(), 4);
        let pending = memory.take_pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].1, kept);
        memory.remove(ENGINE, kept);
        assert!(memory.is_empty());
        assert!(!memory.has_pending());
    }

    #[test]
    fn the_checksum_is_crc64_ecma_182() {
        assert_eq!(crc64(b"123456789"), 0x6C40_DF5F_0B49_7347);
        assert_eq!(crc64(b""), 0);
    }

    #[test]
    fn an_entry_round_trips_and_its_payload_is_a_slice_of_it() {
        let key = key_of("text", "module");
        let entry = Bytes::from(encode(ENGINE, key, b"bytecode"));
        assert_eq!(entry.len() as u64, entry_len(8));
        assert_eq!(&entry[..8], b"VANTART\0");
        let payload = decode(&entry, ENGINE, key).expect("a valid entry");
        assert_eq!(&payload[..], b"bytecode");
        assert_eq!(payload.as_ptr(), entry[HEADER_LEN..].as_ptr());
        let empty = Bytes::from(encode(ENGINE, key, b""));
        assert_eq!(decode(&empty, ENGINE, key).as_deref(), Some(&b""[..]));
    }

    #[test]
    fn decode_rejects_every_entry_that_is_not_exactly_the_one_asked_for() {
        let key = key_of("text", "module");
        let valid = encode(ENGINE, key, b"bytecode");
        let rejects = |entry: Vec<u8>| decode(&Bytes::from(entry), ENGINE, key).is_none();

        for cut in 0..valid.len() {
            assert!(rejects(valid[..cut].to_vec()), "truncated to {cut} bytes");
        }
        let mut longer = valid.clone();
        longer.push(0);
        assert!(rejects(longer), "a trailing byte");

        let corrupt = |at: usize| {
            let mut entry = valid.clone();
            entry[at] ^= 1;
            entry
        };
        assert!(rejects(corrupt(0)), "wrong magic");
        assert!(rejects(corrupt(8)), "wrong format");
        assert!(rejects(corrupt(12)), "another engine's field");
        assert!(rejects(corrupt(20)), "another source's field");
        assert!(rejects(corrupt(36)), "another variant's field");
        assert!(rejects(corrupt(44)), "wrong length field");
        assert!(rejects(corrupt(52)), "wrong checksum");
        assert!(rejects(corrupt(valid.len() - 1)), "a flipped payload bit");

        let entry = Bytes::from(valid);
        assert!(
            decode(&entry, OTHER_ENGINE, key).is_none(),
            "another engine"
        );
        let other_source = ArtifactKey {
            source: SourceDigest::of(b"other"),
            ..key
        };
        assert!(decode(&entry, ENGINE, other_source).is_none());
        let other_variant = ArtifactKey {
            variant: Variant::of(&[b"script"]),
            ..key
        };
        assert!(decode(&entry, ENGINE, other_variant).is_none());
    }

    #[test]
    fn an_inserted_artifact_is_resident_and_queued() {
        let artifacts = Artifacts::new(1024);
        let key = key_of("text", "module");
        assert!(artifacts.get(ENGINE, key).is_none());
        assert!(!artifacts.has_pending());
        artifacts.insert(ENGINE, key, bytes(b"code"));
        assert_eq!(artifacts.get(ENGINE, key).as_deref(), Some(&b"code"[..]));
        assert!(artifacts.contains(ENGINE, key));
        assert!(
            !artifacts.contains(OTHER_ENGINE, key),
            "engines are separate"
        );
        assert_eq!((artifacts.len(), artifacts.used_bytes()), (1, 4));
        assert!(artifacts.has_pending());

        artifacts.insert(ENGINE, key, bytes(b"longer"));
        assert_eq!((artifacts.len(), artifacts.used_bytes()), (1, 6));
        let pending = artifacts.take_pending();
        assert_eq!(pending.len(), 1);
        assert_eq!(&pending[0].2[..], b"longer");
        assert!(!artifacts.has_pending());
        assert!(artifacts.take_pending().is_empty(), "drained");
        assert!(artifacts.contains(ENGINE, key), "and still resident");

        artifacts.clear();
        assert!(artifacts.is_empty());
        assert_eq!(artifacts.used_bytes(), 0);
    }

    #[test]
    fn admitted_artifacts_are_resident_but_not_queued() {
        let artifacts = Artifacts::new(1024);
        let (a, b) = (key_of("a", "m"), key_of("b", "m"));
        artifacts.admit(ENGINE, a, bytes(b"aa"));
        assert!(artifacts.contains(ENGINE, a));
        assert!(!artifacts.has_pending());
        artifacts.insert(ENGINE, b, bytes(b"bb"));
        artifacts.admit(ENGINE, b, bytes(b"bb"));
        assert!(!artifacts.has_pending());
        assert_eq!(artifacts.take_pending(), []);
    }

    #[test]
    fn an_admitted_artifact_leaves_on_its_last_planned_read_and_an_inserted_one_stays() {
        let artifacts = Artifacts::new(1024);
        let (admitted, inserted) = (key_of("a", "m"), key_of("b", "m"));
        artifacts.admit(ENGINE, admitted, bytes(b"aa"));
        artifacts.insert(ENGINE, inserted, bytes(b"bbb"));
        assert_eq!(artifacts.get(ENGINE, admitted).as_deref(), Some(&b"aa"[..]));
        assert!(artifacts.get(ENGINE, admitted).is_none());
        assert_eq!((artifacts.len(), artifacts.used_bytes()), (1, 3));
        for _ in 0..2 {
            assert_eq!(
                artifacts.get(ENGINE, inserted).as_deref(),
                Some(&b"bbb"[..])
            );
        }

        artifacts.admit(ENGINE, admitted, bytes(b"aa"));
        artifacts.admit(ENGINE, admitted, bytes(b"aa"));
        assert_eq!(
            (artifacts.len(), artifacts.used_bytes()),
            (2, 5),
            "a second admit counts a read and keeps one copy"
        );
        for _ in 0..2 {
            assert_eq!(artifacts.get(ENGINE, admitted).as_deref(), Some(&b"aa"[..]));
        }
        assert!(!artifacts.contains(ENGINE, admitted));

        artifacts.admit(ENGINE, inserted, bytes(b"bbb"));
        for _ in 0..2 {
            assert!(artifacts.get(ENGINE, inserted).is_some());
        }
        assert!(
            artifacts.contains(ENGINE, inserted),
            "a compile's artifact stays when the store's copy is admitted"
        );

        artifacts.admit(ENGINE, admitted, bytes(b"aa"));
        artifacts.insert(ENGINE, admitted, bytes(b"aa"));
        assert!(artifacts.get(ENGINE, admitted).is_some());
        assert!(
            artifacts.contains(ENGINE, admitted),
            "a compile's artifact replaces the admitted one and stays"
        );
    }

    #[test]
    fn a_planned_read_never_made_leaves_the_artifact_until_the_budget_trims_it() {
        let artifacts = Artifacts::new(4);
        let (planned, other) = (key_of("a", "m"), key_of("b", "m"));
        artifacts.admit(ENGINE, planned, bytes(b"aa"));
        assert!(artifacts.plan_read(ENGINE, planned));
        assert!(!artifacts.plan_read(ENGINE, other), "nothing to plan on");
        assert!(artifacts.get(ENGINE, planned).is_some());
        assert!(
            artifacts.contains(ENGINE, planned),
            "the second load has not read it"
        );
        artifacts.insert(ENGINE, other, bytes(b"bbb"));
        assert!(!artifacts.contains(ENGINE, planned), "trimmed");
        assert_eq!((artifacts.len(), artifacts.used_bytes()), (1, 3));
    }

    #[test]
    fn eviction_takes_the_least_recently_used_and_drops_it_from_the_queue() {
        let artifacts = Artifacts::new(10);
        let (a, b, c) = (key_of("a", "m"), key_of("b", "m"), key_of("c", "m"));
        artifacts.insert(ENGINE, a, bytes(b"aaaa"));
        artifacts.insert(ENGINE, b, bytes(b"bbbb"));
        assert!(artifacts.get(ENGINE, a).is_some());
        artifacts.insert(ENGINE, c, bytes(b"cccc"));
        assert!(
            !artifacts.contains(ENGINE, b),
            "using `a` made `b` the oldest"
        );
        assert!(artifacts.contains(ENGINE, a) && artifacts.contains(ENGINE, c));
        assert_eq!(artifacts.used_bytes(), 8);
        let pending: Vec<ArtifactKey> = artifacts
            .take_pending()
            .into_iter()
            .map(|(_, key, _)| key)
            .collect();
        assert_eq!(pending, [a, c], "an evicted key is not handed out");
    }

    #[test]
    fn an_oversized_artifact_is_not_kept_and_budget_zero_keeps_nothing() {
        let artifacts = Artifacts::new(4);
        let key = key_of("a", "m");
        artifacts.insert(ENGINE, key, bytes(b"abc"));
        artifacts.insert(ENGINE, key, bytes(b"abcde"));
        assert!(
            artifacts.get(ENGINE, key).is_none(),
            "an oversized replacement leaves nothing behind"
        );
        assert_eq!(artifacts.used_bytes(), 0);
        assert!(!artifacts.has_pending());

        artifacts.insert(ENGINE, key, bytes(b"abcd"));
        artifacts.set_budget(0);
        assert!(artifacts.is_empty(), "lowering the budget evicts");
        assert!(!artifacts.has_pending());
        artifacts.insert(ENGINE, key, bytes(b""));
        artifacts.admit(ENGINE, key, bytes(b"a"));
        assert!(artifacts.get(ENGINE, key).is_none());
        assert!(artifacts.is_empty());
        assert_eq!(artifacts.budget(), 0);
    }

    #[test]
    fn the_queue_is_bounded_and_drops_its_oldest() {
        let artifacts = Artifacts::new(1 << 20);
        for index in 0..=PENDING_LIMIT {
            artifacts.insert(ENGINE, key_of(&index.to_string(), "m"), bytes(b"x"));
        }
        let pending = artifacts.take_pending();
        assert_eq!(pending.len(), PENDING_LIMIT);
        assert_eq!(pending[0].1, key_of("1", "m"));
        assert_eq!(artifacts.len(), PENDING_LIMIT + 1, "all stay resident");
    }

    #[test]
    fn the_global_tier_is_one_instance() {
        assert!(Arc::ptr_eq(Artifacts::global(), Artifacts::global()));
    }

    #[test]
    fn a_flushed_artifact_survives_a_reopen_and_is_preloaded() {
        let store = MemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let key = key_of("text", "module");
        cache.memory().insert(ENGINE, key, bytes(b"bytecode"));
        assert_eq!(cache.flush(at(1)), 1);
        assert_eq!(cache.flush(at(1)), 0, "nothing is pending");
        assert_eq!((cache.len(), cache.used_bytes()), (1, entry_len(8)));
        let name = store_key(ENGINE, key);
        assert!(store.holds(&name));
        let meta = store.get_meta(&name).unwrap().unwrap();
        assert_eq!(meta.record["engine"], "0123456789abcdef");
        assert_eq!(meta.len, entry_len(8));
        drop(cache);

        let reopened = open(&store, 1 << 20, at(2));
        assert_eq!(reopened.len(), 1);
        assert!(reopened.memory().is_empty());
        assert_eq!(reopened.preload(key.source, at(3)), 1);
        assert!(!reopened.memory().has_pending(), "preloaded, not queued");
        assert_eq!(reopened.preload(key.source, at(4)), 0, "already resident");
        assert_eq!(
            reopened.memory().get(ENGINE, key).as_deref(),
            Some(&b"bytecode"[..])
        );
        assert!(
            reopened.memory().contains(ENGINE, key),
            "the second load planned a read too"
        );
        assert_eq!(
            reopened.memory().get(ENGINE, key).as_deref(),
            Some(&b"bytecode"[..])
        );
        assert!(
            !reopened.memory().contains(ENGINE, key),
            "a preloaded artifact leaves memory once each planned read is made"
        );
        assert_eq!(
            reopened.preload(key.source, at(5)),
            1,
            "and the store still has it"
        );
    }

    #[test]
    fn two_loads_of_one_text_planned_before_either_read_both_read_the_store_copy() {
        let store = MemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let key = key_of("text", "module");
        cache.memory().insert(ENGINE, key, bytes(b"bytecode"));
        assert_eq!(cache.flush(at(1)), 1);
        drop(cache);

        for second_plans_after_the_first_admits in [true, false] {
            let reopened = open(&store, 1 << 20, at(2));
            let first = reopened.plan_preload(key.source, at(3)).unwrap();
            let second = if second_plans_after_the_first_admits {
                assert_eq!(reopened.run_preload(first), 1);
                assert!(
                    reopened.plan_preload(key.source, at(3)).is_none(),
                    "resident: nothing to read, and the read is counted"
                );
                None
            } else {
                let second = reopened.plan_preload(key.source, at(3)).unwrap();
                assert_eq!(reopened.run_preload(first), 1);
                Some(second)
            };
            if let Some(second) = second {
                assert_eq!(reopened.run_preload(second), 1);
            }
            for _ in 0..2 {
                assert_eq!(
                    reopened.memory().get(ENGINE, key).as_deref(),
                    Some(&b"bytecode"[..]),
                    "neither load compiles"
                );
            }
            assert!(!reopened.memory().has_pending(), "nothing to write back");
            assert!(!reopened.memory().contains(ENGINE, key));
            assert!(reopened.memory().is_empty());
        }
    }

    #[test]
    fn preload_admits_every_variant_of_a_source_and_nothing_of_another() {
        let store = MemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let (module, script, other) = (
            key_of("a", "module"),
            key_of("a", "script"),
            key_of("b", "module"),
        );
        for key in [module, script, other] {
            cache.memory().insert(ENGINE, key, bytes(b"code"));
        }
        assert_eq!(cache.flush(at(0)), 3);

        let reopened = open(&store, 1 << 20, at(1));
        assert_eq!(reopened.preload(module.source, at(1)), 2);
        assert!(reopened.memory().contains(ENGINE, module));
        assert!(reopened.memory().contains(ENGINE, script));
        assert!(!reopened.memory().contains(ENGINE, other));
        assert_eq!(reopened.preload(SourceDigest::of(b"unknown"), at(1)), 0);
    }

    #[test]
    fn plan_preload_reflects_stored_memory_and_touch_state() {
        let store = MemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let key = key_of("a", "module");
        assert!(cache.plan_preload(key.source, at(0)).is_none());

        cache.memory().insert(ENGINE, key, bytes(b"code"));
        assert_eq!(cache.flush(at(0)), 1);
        assert!(
            cache.plan_preload(key.source, at(1)).is_none(),
            "already resident in memory and touch not due"
        );
        assert!(
            cache
                .plan_preload(key.source, at(24 * 3600 + 1))
                .is_some_and(|plan| plan.source() == key.source && !plan.is_empty()),
            "touch is due after 24 hours"
        );

        let reopened = open(&store, 1 << 20, at(1));
        let plan = reopened
            .plan_preload(key.source, at(1))
            .expect("present on disk but absent from fresh memory tier");
        assert_eq!(plan.source(), key.source);
        assert!(
            reopened
                .plan_preload(SourceDigest::of(b"missing"), at(1))
                .is_none()
        );
        assert_eq!(reopened.run_preload(plan), 1);
        assert!(reopened.plan_preload(key.source, at(1)).is_none());
    }

    #[test]
    fn repeated_plan_preload_hits_within_touch_window_refresh_last_used() {
        let store = MemStore::default();
        let budget = 2 * entry_len(4);
        let cache = open(&store, budget, at(0));
        let (hot, cold, newer) = (
            key_of("hot", "m"),
            key_of("cold", "m"),
            key_of("newer", "m"),
        );

        cache.memory().insert(ENGINE, hot, bytes(b"hot!"));
        assert_eq!(cache.flush(at(10)), 1);
        cache.memory().insert(ENGINE, cold, bytes(b"cold"));
        assert_eq!(cache.flush(at(20)), 1);

        assert!(cache.plan_preload(hot.source, at(25)).is_none());
        assert!(cache.plan_preload(hot.source, at(30)).is_none());

        cache.memory().insert(ENGINE, newer, bytes(b"new!"));
        assert_eq!(cache.flush(at(40)), 1);

        assert!(store.holds(&store_key(ENGINE, hot)));
        assert!(store.holds(&store_key(ENGINE, newer)));
        assert!(!store.holds(&store_key(ENGINE, cold)));
    }

    #[test]
    fn another_engines_entries_are_wiped_at_open() {
        let store = MemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        cache
            .memory()
            .insert(ENGINE, key_of("a", "m"), bytes(b"code"));
        assert_eq!(cache.flush(at(0)), 1);

        let rebuilt = ArtifactCache::open(
            Arc::new(Artifacts::new(1024)),
            store.clone(),
            OTHER_ENGINE,
            ArtifactConfig::default(),
            at(1),
        );
        assert!(rebuilt.is_empty());
        assert!(
            store.entries().is_empty(),
            "the old build's namespace is gone"
        );
    }

    #[test]
    fn an_entry_unused_past_the_ttl_is_wiped_at_open() {
        let store = MemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let (old, recent) = (key_of("old", "m"), key_of("recent", "m"));
        cache.memory().insert(ENGINE, old, bytes(b"code"));
        assert_eq!(cache.flush(at(0)), 1);
        cache.memory().insert(ENGINE, recent, bytes(b"code"));
        assert_eq!(cache.flush(at(10)), 1);

        let ttl = ArtifactConfig::DEFAULT_TTL.as_secs();
        assert_eq!(
            open(&store, 1 << 20, at(ttl)).len(),
            2,
            "unused for exactly the TTL"
        );
        let reopened = open(&store, 1 << 20, at(ttl + 1));
        assert_eq!(reopened.len(), 1);
        assert!(!store.holds(&store_key(ENGINE, old)));
        assert!(store.holds(&store_key(ENGINE, recent)));
    }

    #[test]
    fn the_store_is_trimmed_to_the_budget_and_to_the_quota() {
        let store = MemStore::default();
        let budget = 2 * entry_len(4);
        let cache = open(&store, budget, at(0));
        let (a, b, c) = (key_of("a", "m"), key_of("b", "m"), key_of("c", "m"));
        cache.memory().insert(ENGINE, a, bytes(b"aaaa"));
        cache.flush(at(1));
        cache.memory().insert(ENGINE, b, bytes(b"bbbb"));
        cache.flush(at(2));
        cache.memory().clear();
        assert_eq!(cache.preload(a.source, at(3)), 1);
        cache.memory().insert(ENGINE, c, bytes(b"cccc"));
        assert_eq!(cache.flush(at(4)), 1);
        assert_eq!(cache.used_bytes(), budget);
        assert!(!store.holds(&store_key(ENGINE, b)));
        assert!(store.holds(&store_key(ENGINE, a)) && store.holds(&store_key(ENGINE, c)));
        drop(cache);

        let quota = MemStore {
            quota: Some(entry_len(4)),
            ..store
        };
        let cache = open(&quota, 1 << 20, at(5));
        assert_eq!(cache.budget(), entry_len(4));
        assert_eq!(cache.len(), 1);
        assert!(
            quota.holds(&store_key(ENGINE, c)),
            "the most recent is kept"
        );
    }

    #[test]
    fn a_stored_entry_that_does_not_verify_is_a_miss_and_is_deleted() {
        let store = MemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let keys = [
            key_of("flipped", "m"),
            key_of("collided", "m"),
            key_of("truncated", "m"),
            key_of("vanished", "m"),
            key_of("misnamed", "m"),
        ];
        for key in keys {
            cache.memory().insert(ENGINE, key, bytes(b"bytecode"));
        }
        assert_eq!(cache.flush(at(0)), keys.len());
        let [flipped, collided, truncated, vanished, misnamed] =
            keys.map(|key| store_key(ENGINE, key));

        let (meta, entry) = store.get(&flipped).unwrap().unwrap();
        let mut corrupt = entry.to_vec();
        *corrupt.last_mut().unwrap() ^= 1;
        store.forge(&flipped, meta, &corrupt);

        let (mut meta, entry) = store.get(&collided).unwrap().unwrap();
        meta.key = "another/key".to_owned();
        store.forge(&collided, meta, &entry);

        let (meta, entry) = store.get(&truncated).unwrap().unwrap();
        store.forge(&truncated, meta, &entry[..entry.len() - 1]);

        store.delete(&vanished).unwrap();

        cache.memory().clear();
        for key in &keys[..4] {
            assert_eq!(cache.preload(key.source, at(1)), 0);
            assert!(!cache.memory().contains(ENGINE, *key));
        }
        assert_eq!((cache.len(), cache.used_bytes()), (1, entry_len(8)));
        assert!(!store.holds(&flipped) && !store.holds(&collided) && !store.holds(&truncated));

        let (mut meta, entry) = store.get(&misnamed).unwrap().unwrap();
        meta.record = record(ENGINE, key_of("elsewhere", "m"));
        store.forge(&misnamed, meta.clone(), &entry);
        meta.key = "garbage".to_owned();
        meta.record = serde_json::json!({"engine": 1});
        store.forge("garbage", meta, b"");
        let reopened = open(&store, 1 << 20, at(2));
        assert!(reopened.is_empty());
        assert!(store.entries().is_empty());
    }

    #[test]
    fn hits_reach_the_store_as_a_touch_at_most_once_a_day() {
        let store = MemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let key = key_of("a", "m");
        cache.memory().insert(ENGINE, key, bytes(b"code"));
        assert_eq!(cache.flush(at(0)), 1);
        let name = store_key(ENGINE, key);
        for seconds in [1, 60, DAY - 1] {
            cache.preload(key.source, at(seconds));
        }
        assert_eq!(store.touches.load(Ordering::Relaxed), 0);
        cache.preload(key.source, at(DAY));
        assert_eq!(store.touches.load(Ordering::Relaxed), 1);
        assert_eq!(store.persisted_last_used(&name), at(DAY));
        cache.preload(key.source, at(2 * DAY - 1));
        assert_eq!(store.touches.load(Ordering::Relaxed), 1);
        cache.preload(key.source, at(2 * DAY));
        assert_eq!(store.touches.load(Ordering::Relaxed), 2);
    }

    #[test]
    fn flush_skips_stored_keys_oversized_entries_and_other_engines() {
        let store = MemStore::default();
        let cache = open(&store, entry_len(4), at(0));
        let key = key_of("a", "m");
        cache.memory().insert(ENGINE, key, bytes(b"code"));
        assert_eq!(cache.flush(at(0)), 1);
        cache.memory().insert(ENGINE, key, bytes(b"code"));
        assert_eq!(cache.flush(at(1)), 0, "already stored");
        assert_eq!(store.persisted_last_used(&store_key(ENGINE, key)), at(0));

        let big = key_of("big", "m");
        cache.memory().insert(ENGINE, big, bytes(b"codes"));
        cache
            .memory()
            .insert(OTHER_ENGINE, key_of("c", "m"), bytes(b"c"));
        assert_eq!(cache.flush(at(2)), 0);
        assert!(cache.memory().contains(ENGINE, big), "still resident");
        assert!(!cache.memory().has_pending());
        assert_eq!(store.entries().len(), 1);
    }

    #[test]
    fn a_store_that_refuses_a_write_loses_only_that_write() {
        let store = MemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let (a, b) = (key_of("a", "m"), key_of("b", "m"));
        cache.memory().insert(ENGINE, a, bytes(b"code"));
        store.fail_put.store(true, Ordering::Relaxed);
        assert_eq!(cache.flush(at(0)), 0);
        assert!(cache.is_empty());
        assert!(
            cache.memory().contains(ENGINE, a),
            "the artifact still serves"
        );
        store.fail_put.store(false, Ordering::Relaxed);
        cache.memory().insert(ENGINE, b, bytes(b"code"));
        assert_eq!(cache.flush(at(1)), 1);
        assert!(store.holds(&store_key(ENGINE, b)));
    }

    #[test]
    fn two_processes_flushing_one_key_leave_one_valid_entry() {
        let store = MemStore::default();
        let first = open(&store, 1 << 20, at(0));
        let second = open(&store, 1 << 20, at(0));
        let key = key_of("shared", "module");
        first.memory().insert(ENGINE, key, bytes(b"bytecode"));
        second.memory().insert(ENGINE, key, bytes(b"bytecode"));
        assert_eq!(first.flush(at(1)), 1);
        assert_eq!(second.flush(at(2)), 1, "the second index did not know");
        assert_eq!(store.entries().len(), 1);

        let third = open(&store, 1 << 20, at(3));
        assert_eq!(third.preload(key.source, at(3)), 1);
        assert_eq!(
            third.memory().get(ENGINE, key).as_deref(),
            Some(&b"bytecode"[..])
        );
    }

    #[test]
    fn clear_deletes_every_entry_and_leaves_the_memory_tier() {
        let store = MemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let key = key_of("a", "m");
        cache.memory().insert(ENGINE, key, bytes(b"code"));
        assert_eq!(cache.flush(at(0)), 1);
        cache.clear();
        assert!(cache.is_empty());
        assert_eq!(cache.used_bytes(), 0);
        assert!(store.entries().is_empty());
        assert!(cache.memory().contains(ENGINE, key));
    }

    #[test]
    fn the_memory_tier_is_shared_across_threads() {
        fn shared<T: Send + Sync>() {}
        shared::<Artifacts>();
    }

    #[test]
    fn flush_and_preload_on_distinct_keys_run_store_io_concurrently() {
        use std::sync::Barrier;

        use crate::test_store::{BlockingStore, Op};

        let store = BlockingStore::default();
        let cache = ArtifactCache::open(
            Arc::new(Artifacts::new(1 << 20)),
            store.clone(),
            ENGINE,
            config(1 << 20),
            at(0),
        );
        let (k1, k2) = (key_of("one", "module"), key_of("two", "module"));
        cache.memory().insert(ENGINE, k2, bytes(b"code2"));
        assert_eq!(cache.flush(at(0)), 1);
        cache.memory().clear();

        cache.memory().insert(ENGINE, k1, bytes(b"code1"));
        let gate = store.gate(Op::Put, store_key(ENGINE, k1));
        std::thread::scope(|scope| {
            let flusher = scope.spawn(|| cache.flush(at(1)));
            gate.wait_entered();

            assert_eq!(cache.preload(k2.source, at(2)), 1);
            assert_eq!(
                cache.memory().get(ENGINE, k2).as_deref(),
                Some(&b"code2"[..])
            );

            gate.release();
            assert_eq!(flusher.join().unwrap(), 1);
        });
        assert_eq!(cache.len(), 2);
        assert_eq!(cache.used_bytes(), entry_len(5) * 2);

        cache.memory().clear();
        let barrier = Arc::new(Barrier::new(2));
        store.barrier(Op::Get, store_key(ENGINE, k1), Arc::clone(&barrier), 2);
        store.barrier(Op::Get, store_key(ENGINE, k2), barrier, 2);
        std::thread::scope(|scope| {
            let a = scope.spawn(|| cache.preload(k1.source, at(3)));
            let b = scope.spawn(|| cache.preload(k2.source, at(3)));
            assert_eq!(a.join().unwrap(), 1);
            assert_eq!(b.join().unwrap(), 1);
        });
    }

    #[test]
    fn concurrent_preload_clear_and_flush_races_preserve_index_invariants() {
        use crate::test_store::{BlockingStore, Op};

        let store = BlockingStore::default();
        let cache = ArtifactCache::open(
            Arc::new(Artifacts::new(1 << 20)),
            store.clone(),
            ENGINE,
            config(1 << 20),
            at(0),
        );
        let k1 = key_of("reborn", "module");
        cache.memory().insert(ENGINE, k1, bytes(b"code"));
        assert_eq!(cache.flush(at(0)), 1);
        Store::delete(&store.inner, &store_key(ENGINE, k1)).unwrap();
        cache.memory().clear();

        let get_gate = store.gate_after(Op::Get, store_key(ENGINE, k1));
        std::thread::scope(|scope| {
            let preloader = scope.spawn(|| cache.preload(k1.source, at(1)));
            get_gate.wait_entered();

            cache.clear();
            cache.memory().insert(ENGINE, k1, bytes(b"code"));
            assert_eq!(cache.flush(at(2)), 1);

            get_gate.release();
            assert_eq!(preloader.join().unwrap(), 0);
        });
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.used_bytes(), entry_len(4));
        assert!(store.inner.holds(&store_key(ENGINE, k1)));

        let k2 = key_of("fresh", "module");
        cache.memory().insert(ENGINE, k2, bytes(b"fresh"));
        let put_gate = store.gate(Op::Put, store_key(ENGINE, k2));
        std::thread::scope(|scope| {
            let flusher = scope.spawn(|| cache.flush(at(3)));
            put_gate.wait_entered();

            cache.clear();

            put_gate.release();
            assert_eq!(flusher.join().unwrap(), 1);
        });
        assert!(!store.inner.holds(&store_key(ENGINE, k1)));
        assert!(store.inner.holds(&store_key(ENGINE, k2)));
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.used_bytes(), entry_len(5));
    }
}

#[cfg(test)]
mod async_tests {
    use std::pin::pin;
    use std::sync::atomic::Ordering;
    use std::time::UNIX_EPOCH;

    use super::*;
    use crate::test_store::{AsyncMemStore, Op, block_on, poll_once};

    const ENGINE: EngineId = EngineId(0x0123_4567_89ab_cdef);
    const OTHER_ENGINE: EngineId = EngineId(7);
    const DAY: u64 = 86_400;

    fn at(seconds: u64) -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(seconds)
    }

    fn key_of(text: &str, variant: &str) -> ArtifactKey {
        ArtifactKey {
            source: SourceDigest::of(text.as_bytes()),
            variant: Variant::of(&[variant.as_bytes()]),
        }
    }

    fn bytes(contents: &[u8]) -> Bytes {
        Bytes::copy_from_slice(contents)
    }

    fn entry_len(payload: usize) -> u64 {
        (HEADER_LEN + payload) as u64
    }

    fn open_with(
        store: &AsyncMemStore,
        engine: EngineId,
        budget_bytes: u64,
        now: SystemTime,
    ) -> AsyncArtifactCache<AsyncMemStore> {
        block_on(AsyncArtifactCache::open(
            Arc::new(Artifacts::new(1 << 20)),
            store.clone(),
            engine,
            ArtifactConfig {
                budget_bytes,
                ..ArtifactConfig::default()
            },
            now,
        ))
    }

    fn open(
        store: &AsyncMemStore,
        budget_bytes: u64,
        now: SystemTime,
    ) -> AsyncArtifactCache<AsyncMemStore> {
        open_with(store, ENGINE, budget_bytes, now)
    }

    fn stored(cache: &AsyncArtifactCache<AsyncMemStore>, key: ArtifactKey, now: SystemTime) {
        cache.memory().insert(ENGINE, key, bytes(b"code"));
        assert_eq!(block_on(cache.flush(now)), 1);
    }

    fn holds(store: &AsyncMemStore, key: ArtifactKey) -> bool {
        store.inner.holds(&store_key(ENGINE, key))
    }

    #[test]
    fn a_flushed_artifact_survives_a_reopen_and_is_preloaded() {
        let store = AsyncMemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let key = key_of("text", "module");
        cache.memory().insert(ENGINE, key, bytes(b"bytecode"));
        assert_eq!(block_on(cache.flush(at(1))), 1);
        assert_eq!(block_on(cache.flush(at(1))), 0, "nothing is pending");
        assert_eq!((cache.len(), cache.used_bytes()), (1, entry_len(8)));
        drop(cache);

        let reopened = open(&store, 1 << 20, at(2));
        assert_eq!(reopened.len(), 1);
        assert_eq!(block_on(reopened.preload(key.source, at(3))), 1);
        assert!(!reopened.memory().has_pending(), "preloaded, not queued");
        assert_eq!(block_on(reopened.preload(key.source, at(4))), 0);
        assert_eq!(
            store.gets.load(Ordering::Relaxed),
            1,
            "a resident one is not read"
        );
        for _ in 0..2 {
            assert_eq!(
                reopened.memory().get(ENGINE, key).as_deref(),
                Some(&b"bytecode"[..]),
                "one read for each load that planned one"
            );
        }
        assert!(!reopened.memory().contains(ENGINE, key));
        assert_eq!(block_on(reopened.preload(key.source, at(5))), 1);
        assert_eq!(
            store.gets.load(Ordering::Relaxed),
            2,
            "one that was read once is read from the store again"
        );
    }

    #[test]
    fn a_stored_entry_that_does_not_verify_is_a_miss_and_is_deleted() {
        let store = AsyncMemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let (flipped, vanished, kept) = (key_of("a", "m"), key_of("b", "m"), key_of("c", "m"));
        for key in [flipped, vanished, kept] {
            stored(&cache, key, at(0));
        }
        let name = store_key(ENGINE, flipped);
        let (meta, entry) = Store::get(&store.inner, &name).unwrap().unwrap();
        let mut corrupt = entry.to_vec();
        *corrupt.last_mut().unwrap() ^= 1;
        store.inner.forge(&name, meta, &corrupt);
        Store::delete(&store.inner, &store_key(ENGINE, vanished)).unwrap();

        cache.memory().clear();
        for key in [flipped, vanished] {
            assert_eq!(block_on(cache.preload(key.source, at(1))), 0);
            assert!(!cache.memory().contains(ENGINE, key));
        }
        assert_eq!(cache.len(), 1);
        assert!(!holds(&store, flipped));
        assert_eq!(block_on(cache.preload(kept.source, at(1))), 1);
    }

    #[test]
    fn open_wipes_another_engines_entries_and_entries_past_the_ttl() {
        let store = AsyncMemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let (old, recent) = (key_of("old", "m"), key_of("recent", "m"));
        stored(&cache, old, at(0));
        stored(&cache, recent, at(10));
        let ttl = ArtifactConfig::DEFAULT_TTL.as_secs();
        assert_eq!(open(&store, 1 << 20, at(ttl)).len(), 2);
        let reopened = open(&store, 1 << 20, at(ttl + 1));
        assert_eq!(reopened.len(), 1);
        assert!(!holds(&store, old) && holds(&store, recent));

        let rebuilt = open_with(&store, OTHER_ENGINE, 1 << 20, at(ttl + 2));
        assert!(rebuilt.is_empty());
        assert!(
            store.inner.entries().is_empty(),
            "the old build's namespace is gone"
        );
    }

    #[test]
    fn the_store_is_trimmed_to_the_budget_and_to_the_quota() {
        let store = AsyncMemStore::default();
        let budget = 2 * entry_len(4);
        let cache = open(&store, budget, at(0));
        let (a, b, c) = (key_of("a", "m"), key_of("b", "m"), key_of("c", "m"));
        stored(&cache, a, at(1));
        stored(&cache, b, at(2));
        cache.memory().clear();
        assert_eq!(block_on(cache.preload(a.source, at(3))), 1);
        stored(&cache, c, at(4));
        assert_eq!(cache.used_bytes(), budget);
        assert!(!holds(&store, b), "preloading `a` made `b` the oldest");
        assert!(holds(&store, a) && holds(&store, c));
        drop(cache);

        let quota = AsyncMemStore {
            inner: crate::test_store::MemStore {
                quota: Some(entry_len(4)),
                ..store.inner.clone()
            },
            ..store
        };
        let cache = open(&quota, 1 << 20, at(5));
        assert_eq!(cache.budget(), entry_len(4));
        assert_eq!(cache.len(), 1);
        assert!(holds(&quota, c), "the most recent is kept");
    }

    #[test]
    fn hits_reach_the_store_as_a_touch_at_most_once_a_day() {
        let store = AsyncMemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let key = key_of("a", "m");
        stored(&cache, key, at(0));
        let touches = || store.inner.touches.load(Ordering::Relaxed);
        for seconds in [1, 60, DAY - 1] {
            block_on(cache.preload(key.source, at(seconds)));
        }
        assert_eq!(touches(), 0);
        block_on(cache.preload(key.source, at(DAY)));
        assert_eq!(touches(), 1);
        assert_eq!(
            store.inner.persisted_last_used(&store_key(ENGINE, key)),
            at(DAY)
        );
        block_on(cache.preload(key.source, at(2 * DAY - 1)));
        assert_eq!(touches(), 1);
        block_on(cache.preload(key.source, at(2 * DAY)));
        assert_eq!(touches(), 2);
    }

    #[test]
    fn two_overlapping_preloads_of_one_source_both_admit_and_touch_once() {
        let store = AsyncMemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let key = key_of("a", "m");
        stored(&cache, key, at(0));
        cache.memory().clear();

        store.hold(Op::Get);
        let mut first = pin!(cache.preload(key.source, at(DAY)));
        let mut second = pin!(cache.preload(key.source, at(DAY)));
        assert!(poll_once(first.as_mut()).is_pending());
        assert!(poll_once(second.as_mut()).is_pending());
        assert_eq!(
            store.gets.load(Ordering::Relaxed),
            2,
            "each read what was not resident"
        );
        store.release(Op::Get);
        assert_eq!(block_on(first), 1);
        assert_eq!(
            block_on(second),
            1,
            "the second admit counts the second load's read"
        );
        assert_eq!(store.inner.touches.load(Ordering::Relaxed), 1);
        for _ in 0..2 {
            assert!(cache.memory().get(ENGINE, key).is_some());
        }
        assert!(!cache.memory().contains(ENGINE, key));
        assert!(!cache.memory().has_pending());
    }

    #[test]
    fn a_touch_in_flight_is_not_planned_again() {
        let store = AsyncMemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let key = key_of("a", "m");
        stored(&cache, key, at(0));

        store.hold(Op::Touch);
        let mut first = pin!(cache.preload(key.source, at(DAY)));
        assert!(poll_once(first.as_mut()).is_pending());
        assert_eq!(
            block_on(cache.preload(key.source, at(DAY))),
            0,
            "resident, no touch due"
        );
        store.release(Op::Touch);
        assert_eq!(block_on(first), 0);
        assert_eq!(store.inner.touches.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn a_preload_during_a_flush_does_not_read_the_entry_being_written() {
        let store = AsyncMemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let key = key_of("a", "m");
        cache.memory().insert(ENGINE, key, bytes(b"code"));

        store.hold(Op::Put);
        let mut flush = pin!(cache.flush(at(1)));
        assert!(poll_once(flush.as_mut()).is_pending());
        assert_eq!(block_on(cache.preload(key.source, at(1))), 0);
        assert_eq!(
            store.gets.load(Ordering::Relaxed),
            0,
            "not listed while its put is in flight"
        );
        assert!(cache.is_empty());
        store.release(Op::Put);
        assert_eq!(block_on(flush), 1);
        assert_eq!(cache.len(), 1);
        assert!(holds(&store, key));
    }

    #[test]
    fn a_flush_during_a_flush_skips_the_key_whose_put_is_in_flight() {
        let store = AsyncMemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let key = key_of("a", "m");
        cache.memory().insert(ENGINE, key, bytes(b"code"));

        store.hold(Op::Put);
        let mut first = pin!(cache.flush(at(1)));
        assert!(poll_once(first.as_mut()).is_pending());
        cache.memory().remove(ENGINE, key);
        cache.memory().insert(ENGINE, key, bytes(b"code"));
        assert_eq!(block_on(cache.flush(at(2))), 0, "its put is in flight");
        store.release(Op::Put);
        assert_eq!(block_on(first), 1);
        assert_eq!((cache.len(), store.inner.entries().len()), (1, 1));

        cache.memory().insert(ENGINE, key, bytes(b"code"));
        assert_eq!(block_on(cache.flush(at(3))), 0, "already listed");
    }

    #[test]
    fn a_flush_skips_a_key_whose_delete_is_in_flight() {
        let store = AsyncMemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let key = key_of("a", "m");
        stored(&cache, key, at(0));

        store.hold(Op::Delete);
        let mut clear = pin!(cache.clear());
        assert!(poll_once(clear.as_mut()).is_pending());
        assert!(cache.is_empty());
        cache.memory().insert(ENGINE, key, bytes(b"code"));
        assert_eq!(
            block_on(cache.flush(at(1))),
            0,
            "the delete has not answered"
        );
        store.release(Op::Delete);
        block_on(clear);
        assert!(
            !holds(&store, key),
            "the delete did not land after a re-put"
        );
        cache.memory().insert(ENGINE, key, bytes(b"code"));
        assert_eq!(block_on(cache.flush(at(2))), 1);
        assert!(holds(&store, key));
    }

    #[test]
    fn an_entry_trimmed_while_its_read_is_in_flight_is_still_admitted() {
        let store = AsyncMemStore::default();
        let budget = 2 * entry_len(4);
        let cache = open(&store, budget, at(0));
        let (a, b, c) = (key_of("a", "m"), key_of("b", "m"), key_of("c", "m"));
        stored(&cache, a, at(1));
        stored(&cache, b, at(2));
        cache.memory().clear();

        store.hold(Op::Get);
        let mut preload = pin!(cache.preload(a.source, at(3)));
        assert!(poll_once(preload.as_mut()).is_pending());
        stored(&cache, c, at(4));
        assert!(!holds(&store, a), "trimmed");
        store.release(Op::Get);
        assert_eq!(block_on(preload), 1, "the read verified");
        assert!(cache.memory().contains(ENGINE, a));
        assert_eq!(cache.len(), 2, "and the trimmed entry is not listed again");
        assert_eq!(cache.used_bytes(), budget);
    }

    #[test]
    fn a_failed_read_leaves_an_entry_written_again_meanwhile() {
        let store = AsyncMemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let key = key_of("a", "m");
        stored(&cache, key, at(0));
        Store::delete(&store.inner, &store_key(ENGINE, key)).unwrap();
        cache.memory().clear();

        store.hold(Op::Get);
        let mut preload = pin!(cache.preload(key.source, at(1)));
        assert!(poll_once(preload.as_mut()).is_pending());
        block_on(cache.clear());
        cache.memory().insert(ENGINE, key, bytes(b"code"));
        assert_eq!(block_on(cache.flush(at(2))), 1, "written again");
        store.release(Op::Get);
        assert_eq!(block_on(preload), 0, "the read found nothing");
        assert!(holds(&store, key), "the new entry is not deleted");
        assert_eq!(cache.len(), 1);
    }

    #[test]
    fn a_dropped_flush_leaves_nothing_in_flight() {
        let store = AsyncMemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let key = key_of("a", "m");
        cache.memory().insert(ENGINE, key, bytes(b"code"));
        store.hold(Op::Put);
        {
            let mut flush = pin!(cache.flush(at(1)));
            assert!(poll_once(flush.as_mut()).is_pending());
        }
        store.release(Op::Put);
        cache.memory().insert(ENGINE, key, bytes(b"code"));
        assert_eq!(block_on(cache.flush(at(2))), 1);
    }

    #[test]
    fn a_store_that_refuses_a_write_loses_only_that_write() {
        let store = AsyncMemStore::default();
        let cache = open(&store, 1 << 20, at(0));
        let (a, b) = (key_of("a", "m"), key_of("b", "m"));
        cache.memory().insert(ENGINE, a, bytes(b"code"));
        store.inner.fail_put.store(true, Ordering::Relaxed);
        assert_eq!(block_on(cache.flush(at(0))), 0);
        assert!(cache.is_empty());
        assert!(cache.memory().contains(ENGINE, a));
        store.inner.fail_put.store(false, Ordering::Relaxed);
        cache.memory().insert(ENGINE, b, bytes(b"code"));
        assert_eq!(block_on(cache.flush(at(1))), 1);
        assert!(holds(&store, b));
    }

    #[test]
    fn the_drivers_futures_are_send_when_the_stores_are() {
        fn send<T: Send>(_: T) {}
        let store = AsyncMemStore::default();
        send(AsyncArtifactCache::open(
            Arc::new(Artifacts::new(1024)),
            store.clone(),
            ENGINE,
            ArtifactConfig::default(),
            at(0),
        ));
        let cache = open(&store, 1 << 20, at(0));
        send(cache.preload(SourceDigest::of(b"a"), at(0)));
        send(cache.flush(at(0)));
        send(cache.clear());
    }
}
