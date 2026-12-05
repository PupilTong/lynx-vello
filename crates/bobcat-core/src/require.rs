//! A realm's `require`: the two host members Node's algorithm is written
//! over, and the request `lynx.requireModuleAsync` makes ahead of the second.
//!
//! The algorithm itself is [`crate::esm::REQUIRE_MODULE_SPECIFIER`], a source
//! module like every other built-in; what is here is what it cannot do in
//! JavaScript. A `require` resolves through the normalizer an `import`
//! resolves through, so both name the same module by the same URL. A loaded
//! source never becomes a JavaScript value: it is handed back compiled, and
//! the compile names the response URL.
//!
//! URLs are resolved against the view's base URL before they are requested,
//! so a rooted or relative section URL a realm builds reaches the fetcher
//! absolute. A `lynx:` URL is never requested, so a `require` of one, or of
//! a module that imports one, works only once an `import` has loaded it into
//! the realm.
//!
//! A requested source is not a value either: the future lends it to
//! `loadModuleSync` for its delivery alone, so a load of the URL it was
//! requested by asks the host for nothing and waits for nothing.
//!
//! An ES module is linked inline: each `import` in it parks its own job
//! while the importing module is being compiled. Each load has returned
//! before the compile that starts the next, so the waits are one after
//! another, and a job of this thread sees one long wait. The wait is
//! `adoptStyleSheet`'s: it parks the job this `require` runs in, every task
//! of this engine thread goes on running, and no other job runs, so no
//! promise job of this realm's and no entry of a sibling realm's interleaves
//! with the load. The wait also ends on the requesting realm's end signal.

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
