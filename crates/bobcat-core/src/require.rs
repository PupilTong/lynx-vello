//! A realm's `require`: the two host members Node's algorithm is written
//! over, and the request `lynx.requireModuleAsync` makes ahead of the second.
//!
//! Not the main thread's and not a worker's — *a realm's*, like
//! [`crate::timers`]. Both kinds get all three members, and both loaders
//! reach the same [`SourceRequest::Module`] the ESM loader does.
//!
//! The algorithm itself — the cache, the `module` object, cycles, eviction,
//! `require.resolve` — is not here. It is
//! [`crate::esm::REQUIRE_MODULE_SPECIFIER`], a source module in
//! `packages/bobcat-element`, like every other built-in.
//! What is here is the three things it cannot do in JavaScript:
//!
//! - `resolveModuleUrl(base, specifier)`, the normalizer an `import` resolves through, so a
//!   `require` and an `import` name the same module by the same URL.
//! - `loadModuleSync(url, parameters)`, which asks the host for that URL and answers with the
//!   source compiled — as the wrapper function of a `CommonJS` file, the parsed value of a JSON
//!   one, or the namespace of an ES module, linked and evaluated. The text never becomes a
//!   JavaScript value, and the compile names the response URL.
//! - `requestModule(url)`, which asks the host for that URL and answers the id of the
//!   [`crate::future`] that settles when the source has arrived. Nothing waits, and a number is all
//!   that crosses.
//!
//! The URL is resolved against the view's
//! [`ViewSources::base_url`](crate::ViewSources::base_url) by URL rules before
//! it is requested, in every realm of the view, so a rooted or relative
//! section URL a realm builds reaches the fetcher absolute. A URL that does
//! not resolve throws as a failed load does. An absolute URL — which is what
//! `require` and every import hand over, already normalized — resolves to
//! itself. A `lynx:` URL, a native module's ES module, is never requested:
//! it throws here, so a `require` of one, or of a module that imports one,
//! works only once an `import` has loaded it into the realm. `requestModule`
//! refuses one every time, and an engine name too, which the realm's own
//! loader refuses before the synchronous load gets here.
//!
//! A requested source is never a value either. It is what the future settles
//! to, and [`crate::future::deliver`] lends it to `loadModuleSync` for the
//! delivery alone: a load of the URL it was requested by takes it, asks the
//! host for nothing and waits for nothing. Every other load asks the host. A
//! request that fails rejects with the text `loadModuleSync` throws for the
//! same failure, `cannot load '<url>': <reason>`.
//!
//! An ES module is linked *inline*: every `import` in it, and in what it
//! imports, reaches this same closure as a [`SourceRequest::Module`] of its
//! own and parks its own job, recursively, while the module that imports it
//! is being compiled. Nothing is nested in the thread's sense — each load has
//! returned before the compile that starts the next one — so the waits are
//! one after another, and what a job of this thread sees is one long one. A
//! requested source is no exception: what it imports, unless the realm has it
//! already, is loaded this way while the delivery's job waits.
//!
//! The wait is `adoptStyleSheet`'s, and so is what it costs: it parks the
//! *job* this `require` runs in. Every task of this engine thread goes on
//! running — the channel reads, the lifecycle signals, the routing that
//! answers this very request — and no other job runs, so no promise job of
//! this realm's and no entry of a sibling realm's interleaves with the load.
//!
//! The wait's other arm is the requesting realm's end signal, which a task
//! is what cancels. For a view's MTS realm that is the embedder's release,
//! written from its own thread; for a Worker it is the in-band `Terminate`
//! the message consumer reads during the wait, which ends the worker and
//! cancels the token its own source requests carry. A requested source is
//! awaited by a task of the realm's owner instead, which ends with the realm.

use std::rc::Rc;

use quickjs_rust_bridge::{HostArgument, HostValue, RequiredBody, RequiredKind, RequiredSource};

use crate::esm::{ENGINE_MODULE_PREFIXES, HOST_MODULE_SPECIFIER, NATIVE_MODULE_ESM_PREFIX};
use crate::future::{FutureTable, ModuleSource, Settled};
use crate::jobs::JsThreadHandle;
use crate::link::{HostOutbox, SourceAnswer};
use crate::main::quickjs::{ScriptEngine, normalize_module_url};
use crate::realm::owner::await_source;
use crate::resource::{LoadedSource, SourceRequest};
use crate::script::ScriptError;

const RESOLVE_EXPORT: &str = "resolveModuleUrl";
const LOAD_EXPORT: &str = "loadModuleSync";
const REQUEST_EXPORT: &str = "requestModule";

pub(crate) fn install(
    engine: &mut ScriptEngine,
    sources: HostOutbox,
    futures: &Rc<FutureTable>,
    thread: JsThreadHandle,
) -> Result<(), ScriptError> {
    engine.register_host_module_function(
        HOST_MODULE_SPECIFIER,
        RESOLVE_EXPORT,
        2,
        |arguments| {
            const NAME: &str = "bobcat-internal:host.resolveModuleUrl";
            let base = string_argument(NAME, arguments, 0)?;
            let specifier = string_argument(NAME, arguments, 1)?;
            normalize_module_url(base, specifier).map(HostValue::String)
        },
    )?;
    install_request(engine, sources.clone(), Rc::clone(futures))?;
    let futures = Rc::clone(futures);
    let token = sources.token().clone();
    engine.register_synchronous_loader(HOST_MODULE_SPECIFIER, LOAD_EXPORT, move |url| {
        let url = request_url(&sources, url)?;
        if let Some(source) = futures.take_delivered(&url) {
            return Ok(source);
        }
        let answer = sources.request(SourceRequest::Module(url));
        thread.wait(async {
            tokio::select! {
                biased;
                () = token.cancelled() => Err("the realm ended".to_owned()),
                source = required_source(answer) => source,
            }
        })
    })
}

fn install_request(
    engine: &mut ScriptEngine,
    sources: HostOutbox,
    futures: Rc<FutureTable>,
) -> Result<(), ScriptError> {
    engine.register_host_module_function(
        HOST_MODULE_SPECIFIER,
        REQUEST_EXPORT,
        1,
        move |arguments| {
            const NAME: &str = "bobcat-internal:host.requestModule";
            let url = string_argument(NAME, arguments, 0)?.to_owned();
            let requested =
                request_url(&sources, &url).map_err(|reason| cannot_load(&url, &reason))?;
            if ENGINE_MODULE_PREFIXES
                .iter()
                .any(|prefix| requested.starts_with(prefix))
            {
                return Err(format!("module '{requested}' is not preloaded"));
            }
            let answer = sources.request(SourceRequest::Module(requested.clone()));
            let id = futures.register(async move {
                required_source(answer)
                    .await
                    .map(|source| Settled::Source(ModuleSource { requested, source }))
                    .map_err(|reason| cannot_load(&url, &reason))
            });
            Ok(HostValue::Number(f64::from(id)))
        },
    )
}

fn request_url(sources: &HostOutbox, url: &str) -> Result<String, String> {
    let url = sources.resolve(url)?;
    if url.starts_with(NATIVE_MODULE_ESM_PREFIX) {
        return Err(format!(
            "'{url}' is a native module's ES module, which loads by `import` and \
             cannot be loaded synchronously before an `import` has loaded it"
        ));
    }
    Ok(url)
}

async fn required_source(answer: SourceAnswer) -> Result<RequiredSource, String> {
    match await_source(answer)
        .await
        .map_err(|error| error.to_string())?
    {
        LoadedSource::Module { source, url } => Ok(RequiredSource {
            kind: kind_of(&url),
            url,
            body: RequiredBody::Text(source.as_ref().to_owned()),
        }),
        LoadedSource::ModuleBytecode { module, url } => Ok(RequiredSource {
            kind: RequiredKind::Module,
            url,
            body: RequiredBody::ModuleBytecode(module),
        }),
        LoadedSource::StyleSheet(_) => Err("the fetcher returned a stylesheet".to_owned()),
        LoadedSource::Font(_) => Err("the fetcher returned a font".to_owned()),
        LoadedSource::Fetched(_) => Err("the fetcher returned a plain fetch".to_owned()),
    }
}

fn cannot_load(url: &str, reason: &str) -> String {
    format!("cannot load '{url}': {reason}")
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

#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "a URL path is case-sensitive, as is Node's own extension match"
)]
fn kind_of(url: &str) -> RequiredKind {
    let Ok(parsed) = url::Url::parse(url) else {
        return RequiredKind::Detect;
    };
    let path = parsed.path();
    if path.ends_with(".json") {
        RequiredKind::Json
    } else if path.ends_with(".mjs") {
        RequiredKind::Module
    } else if path.ends_with(".cjs") {
        RequiredKind::CommonJs
    } else {
        RequiredKind::Detect
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_response_paths_extension_is_what_names_the_shape() {
        assert_eq!(kind_of("app:///config.json"), RequiredKind::Json);
        assert_eq!(kind_of("app:///module.mjs"), RequiredKind::Module);
        assert_eq!(kind_of("app:///script.cjs"), RequiredKind::CommonJs);
        assert_eq!(kind_of("app:///either.js"), RequiredKind::Detect);
        assert_eq!(kind_of("app:///no-extension"), RequiredKind::Detect);
    }

    #[test]
    fn a_query_or_a_fragment_is_no_part_of_the_path() {
        assert_eq!(kind_of("app:///config.json?v=2#top"), RequiredKind::Json);
        assert_eq!(kind_of("app:///module.mjs?v=2"), RequiredKind::Module);
        assert_eq!(
            kind_of("app:///main.cjs?fallback=.json"),
            RequiredKind::CommonJs
        );
        assert_eq!(kind_of("app:///main.js#.mjs"), RequiredKind::Detect);
    }

    #[test]
    fn what_is_not_a_url_has_no_path_to_read() {
        assert_eq!(kind_of("not a url"), RequiredKind::Detect);
    }
}
