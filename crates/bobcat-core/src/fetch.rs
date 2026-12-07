//! A realm's `fetchResource`: one URL fetched for its outcome, as
//! [`crate::future`]'s first producer; `lynx.fetchBundle` is written over it
//! in `bundle-fetch.ts`.
//!
//! Everything about the bytes is the fetcher's own business, and nothing
//! about it comes back: the member answers the id of the [`FutureTable`]
//! entry the fetch's outcome settles, and the wait and the settle are
//! [`crate::future`]'s, so nothing here parks, spawns or delivers.
//!
//! A URL this view's fetcher has already fetched answers `true` in the same
//! call, and no request is made. A Promise resolved in a later job is not
//! what a repeat fetch is to a card: native and web-core both answer one in
//! the same task, and `ReactLynx`'s `rLynxPrepareLazyBundleMTS` is written to
//! that, since its `loadScript('main-thread')` has to have run before the
//! `callLepusMethod` reply reaches the background thread. Core still keeps
//! no cache: what has been fetched is the fetcher's knowledge, asked for
//! through a probe the view handed over, and a host that gave none never
//! answers `true`.
//!
//! A realm that builds other URLs out of the one it fetched, such as a
//! `<frame>`'s card, resolves it once with `resolveUrl`, so what it fetches
//! and what it builds name one absolute URL.
//!
//! A lazy bundle fetch is timed as a `resource.lazyBundle` entry only while
//! someone observes `resource`. A `<frame>`'s fetch of its card reports
//! none, since native's frame load reports none, and a URL already fetched
//! is native's cached load, which reports nothing.

use std::rc::Rc;
use std::sync::Arc;

use quickjs_rust_bridge::{HostArgument, HostValue};

use crate::clock::ClockInstant;
use crate::esm::HOST_MODULE_SPECIFIER;
use crate::future::{FutureTable, Settled};
use crate::link::HostOutbox;
use crate::main::quickjs::ScriptEngine;
use crate::performance::{LazyBundleEntry, Opener};
use crate::resource::{LoadedSource, SourceRequest, unanswered_source};
use crate::script::ScriptError;

const FETCH_EXPORT: &str = "fetchResource";

const RESOLVE_EXPORT: &str = "resolveUrl";

pub(crate) fn install(
    engine: &mut ScriptEngine,
    sources: &HostOutbox,
    futures: &Rc<FutureTable>,
    opener: Opener,
) -> Result<(), ScriptError> {
    let resolving = sources.clone();
    install_member(engine, RESOLVE_EXPORT, 1, move |arguments| {
        const NAME: &str = "bobcat-internal:host.resolveUrl";
        resolving
            .resolve(string_argument(NAME, arguments, 0)?)
            .map(HostValue::String)
    })?;
    let requests = sources.clone();
    let futures = Rc::clone(futures);
    install_member(engine, FETCH_EXPORT, 2, move |arguments| {
        const NAME: &str = "bobcat-internal:host.fetchResource";
        let url = string_argument(NAME, arguments, 0)?.to_owned();
        let lazy_bundle = matches!(arguments.get(1), Some(HostArgument::Boolean(true)));
        if requests.fetch_probe().is_some_and(|probe| probe(&url)) {
            return Ok(HostValue::Boolean(true));
        }
        let registry = requests.registry();
        let timing = (lazy_bundle && registry.times_resources())
            .then(|| (ClockInstant::now(), Arc::<str>::from(url.as_str())));
        let answer = requests.request(SourceRequest::Fetch {
            url,
            timed: timing.is_some(),
        });
        let timed = timing.map(|timing| (timing, Arc::clone(registry), requests.clone()));
        let id = futures.register(async move {
            let answer = answer.await;
            if let Some(((started, url), registry, host)) = timed {
                let outcome = match &answer {
                    Ok(Ok(LoadedSource::Fetched(outcome))) => Some(outcome),
                    _ => None,
                };
                let entry = LazyBundleEntry::from_fetch(url, started, ClockInstant::now(), outcome);
                if registry.note_lazy_bundle(opener, entry) {
                    host.wake();
                }
            }
            match answer {
                Ok(Ok(LoadedSource::Fetched(_))) => Ok(Settled::Value(HostValue::Undefined)),
                Ok(Ok(LoadedSource::Module { .. } | LoadedSource::ModuleBytecode { .. })) => {
                    Err("the fetcher returned a script".to_owned())
                }
                Ok(Ok(LoadedSource::StyleSheet(_))) => {
                    Err("the fetcher returned a stylesheet".to_owned())
                }
                Ok(Ok(LoadedSource::Font(_))) => Err("the fetcher returned a font".to_owned()),
                Ok(Err(error)) => Err(error.to_string()),
                Err(_) => Err(unanswered_source().to_string()),
            }
        });
        Ok(HostValue::Number(f64::from(id)))
    })
}

fn install_member(
    engine: &mut ScriptEngine,
    name: &str,
    arity: u8,
    callback: impl FnMut(&[HostArgument<'_>]) -> Result<HostValue, String> + 'static,
) -> Result<(), ScriptError> {
    engine.register_host_module_function(HOST_MODULE_SPECIFIER, name, arity, callback)
}

fn string_argument<'a>(
    function: &str,
    arguments: &[HostArgument<'a>],
    index: usize,
) -> Result<&'a str, String> {
    match arguments.get(index) {
        Some(&HostArgument::String(value)) => Ok(value),
        _ => Err(format!("{function} expects a string for argument {index}")),
    }
}
