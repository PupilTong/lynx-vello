//! One Lynx container, as resources: what every `.web.bundle` and every
//! `.lynx.bundle` becomes — a page's own, a `<frame>`'s, or one
//! `lynx.fetchBundle` fetched.
//!
//! There is **one registration path** for a container, whoever asked for it.
//! [`ContainerSources`] decodes the bytes once and names every body and every
//! stylesheet the container carries by one URL rule, derived from the
//! container's own URL `U`; [`PageSource`](crate::PageSource) registers a
//! page's container through it, and [`BundleInstaller`] — the
//! [`ContainerInstaller`] the reference fetcher offers every fetch's bytes
//! to — registers a fetched one through it. Nothing is evaluated here; a
//! realm loads a body afterwards, synchronously, through the same loader a
//! `require` uses, by the URL it builds for it.
//!
//! # The URL rule
//!
//! Every URL hangs **under** `U`'s path `P` (one trailing `/` of it dropped),
//! with `U`'s `?#` suffix `S` kept after it. A name is encoded the way
//! `form_urlencoded` encodes it, a space as `%20`, after one leading `/` is
//! stripped. Both realms write exactly these strings, over
//! `packages/bobcat-element/src/section-url.ts`:
//!
//! | What | URL | Registered as |
//! |---|---|---|
//! | the Lepus `root` (or the native entry named explicitly, aliased) | `P/root.js S` | [`mts_entry_source`] |
//! | a Lepus chunk or string custom section named `main-thread` / `*__main-thread` | `P/<name>.js S` | [`MTS_CHUNK_PREAMBLE`], `export default `, the body |
//! | the same named `*__main-thread`, in a `.web.bundle` | `P/<name>.js S` | [`MTS_CHUNK_PREAMBLE`] around a `CommonJS` body, in the shape [`bts_module_source`] gives one |
//! | any other Lepus chunk | `P/<name>.js S` | verbatim |
//! | any other string custom section | `P/<name>.js S` | a `.json` name verbatim, else [`bts_module_source`] |
//! | a manifest path `p` | `P/<p> S`, no `.js` appended, a `?`/`#` inside `p` escaped | the same choice by name |
//! | in a `.web.bundle` with no entry, a manifest path `/<n>` that is a bare name, again | `P/<n>.js S` | the same choice by name |
//! | a `.web.bundle`'s module bytecode entry `p` (label 8, read only through [`BytecodeBundles`]) | `P/<p> S`, as a manifest path | its [`ModuleBytecode`]; a `root.js` entry is the entry, an `app-service.js` one is required by the BTS boot |
//! | a named stylesheet `k` | `P/custom_section/<k>.css S` | a [`PreparsedStyleSheet`] |
//! | the container's own non-empty `StyleInfo` | `P/style-info.css S` | a lowered [`PreparsedStyleSheet`] |
//! | the BTS boot script (every container with an entry) | `U` with its fragment replaced by `#background-thread` | `background_boot_source` |
//!
//! Who asks for each: a page's boot imports `root.js`; MTS's
//! `__LoadLepusChunk` a Lepus chunk and its `lynx.loadScript` (a lazy
//! container's prepare) a `main-thread` section; BTS's
//! `lynx.loadScript(key, {bundleName})` a custom section, and its
//! `lynx.requireModule` and `nativeApp.loadScript` a manifest path;
//! `__LoadStyleSheet` a named stylesheet. A page's view lists its
//! `style-info.css` as its author sheet; a fetched container's is registered,
//! adopted by a `<frame src>` boot into the frame's shadow root, and never
//! asked for by a lazy component (native applies a lazy bundle's CSS only
//! through `__LoadStyleSheet('CSS')`, `docs/tracking/deviations.md`).
//!
//! A `.lynx.bundle`'s decoder maps each custom source section `n` to both
//! `custom_sections[n]` and `manifest["/n"]`, so its body lands at both
//! `P/n.js` and `P/n` — two URLs, and so two module evaluations if a card
//! asks for it by both.
//!
//! A `.web.bundle` assembled from custom sections — a lazy bundle compiled on
//! the `lynx.fetchBundle` path — has no custom section left: the web encoder
//! moves each one that is neither CSS nor bytecode into the manifest as
//! `/<n>` (`WebEncodePlugin.routeSections` in
//! `@lynx-js/template-webpack-plugin`), and the background thread still asks
//! for it by name. Such a container has no entry, and each of its manifest
//! paths that is a bare name — one segment, no extension, as a section's name
//! is — lands at `P/n.js` too, the same two URLs.
//!
//! # Collisions
//!
//! Two names that reach one URL with one text are one registration. Two that
//! reach it with different texts, a module bytecode entry and a text, or a
//! stylesheet URL some script also reaches, are
//! [`SourceError::ConflictingSection`]: no half of a container is registered. A container URL that cannot be a base has no path to hang
//! anything under, and is [`SourceError::OpaqueContainerUrl`].
//!
//! The URLs are equal only while the two bases are: the container URL is
//! resolved by the fetcher against its own base, a section load by the engine
//! against the view's
//! [`ViewSources::base_url`](bobcat_core::ViewSources::base_url), so an
//! embedder gives its fetcher the view's base — the CLI, the server and the
//! browser name a page's input URL as both.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;

use bobcat_core::{MTS_CHUNK_PREAMBLE, ModuleBytecode, PageConfig, PreparsedStyleSheet};
use bytes::Bytes;
use url::Url;
use vant::registry::{ContainerInstaller, Register, RegisterError};

use crate::page::{
    BundleTarget, DeferredPage, PageSource, SourceError, background_boot_source,
    bounded_diagnostic, bts_module_source, commonjs_module_source, diagnostic_url,
    looks_like_lynx_xml, looks_like_native_bundle, looks_like_web_bundle, mts_entry_source,
};
use crate::web::style_info::{self, AlignedSection};
use crate::web::{DecodeError, ModuleSections, Sections};
use crate::{ZipSource, ZipSourceError};

pub(crate) type Registrar = vant::registry::Registrar<PreparsedStyleSheet, ModuleBytecode>;

pub(crate) const ROOT: &str = "root";
const MAIN_THREAD_SECTION: &str = "main-thread";
const MAIN_THREAD_SUFFIX: &str = "__main-thread";
const SCRIPT_MEDIA_TYPE: &str = "text/javascript; charset=utf-8";
const APP_SERVICE: &str = "/app-service.js";

#[derive(Clone, Debug, PartialEq)]
pub struct ContainerSources {
    url: Url,
    target: BundleTarget,
    scripts: Vec<(Url, Arc<str>)>,
    module_bytecode: Vec<(Url, ModuleBytecode)>,
    style_sheets: Vec<(Url, Arc<PreparsedStyleSheet>)>,
    style_info: Option<(Url, Arc<PreparsedStyleSheet>)>,
    entry: Option<Url>,
    background_entry: Option<Url>,
    config: PageConfig,
}

impl ContainerSources {
    pub fn from_bytes(url: &Url, bytes: &[u8]) -> Result<Self, SourceError> {
        Self::decode(url, bytes, ModuleSections::Refuse)
    }

    pub(crate) fn decode(
        url: &Url,
        bytes: &[u8],
        modules: ModuleSections,
    ) -> Result<Self, SourceError> {
        if looks_like_lynx_xml(bytes) {
            return Err(SourceError::NotAContainer(diagnostic_url(url)));
        }
        if looks_like_native_bundle(bytes) {
            return Self::from_native(url, bytes, None);
        }
        Self::from_web_bundle(url, bytes, modules)
    }

    pub fn from_native_bundle(url: &Url, bytes: &[u8], entry: &str) -> Result<Self, SourceError> {
        Self::from_native(url, bytes, Some(entry))
    }

    fn from_native(url: &Url, bytes: &[u8], entry: Option<&str>) -> Result<Self, SourceError> {
        let native = crate::native::decode_container(bytes).map_err(|source| {
            SourceError::DecodeNativeBundle {
                input: diagnostic_url(url),
                source,
            }
        })?;
        let parts = Parts {
            lepus_code: borrowed(&native.lepus_code),
            manifest: borrowed(&native.manifest),
            custom_sections: native.custom_sections.as_ref(),
            config: native.config,
            style_info: native.style_info,
            style_sheets: native.style_sheets,
            module_bytecode: Vec::new(),
        };
        Self::from_parts(url, parts, BundleTarget::Lynx, entry)
    }

    fn from_web_bundle(
        url: &Url,
        bytes: &[u8],
        modules: ModuleSections,
    ) -> Result<Self, SourceError> {
        let error = |source| SourceError::DecodeWebBundle {
            input: diagnostic_url(url),
            source,
        };
        let sections = Sections::<PageConfig>::decode(bytes, modules).map_err(error)?;
        let module_bytecode = match modules {
            ModuleSections::Refuse => Vec::new(),
            ModuleSections::Accept(_) => sections
                .module_bytecode
                .iter()
                .map(|(&path, &framed)| {
                    #[expect(unsafe_code, reason = "module bytecode a BytecodeBundles vouches for")]
                    // SAFETY: this arm runs only under `ModuleSections::Accept`, which holds a
                    // `BytecodeBundles`; the caller of `BytecodeBundles::new` vouched that
                    // every module in every bundle given to it meets `from_framed`'s contract.
                    let module = unsafe { ModuleBytecode::from_framed(framed) };
                    module.map(|module| (path, module)).map_err(|reason| {
                        error(DecodeError::InvalidSection {
                            section: "ModuleBytecode",
                            reason: bounded_diagnostic(format!("entry `{path}`: {reason}")),
                        })
                    })
                })
                .collect::<Result<_, _>>()?,
        };
        let style_info = sections
            .style_info
            .map(|bytes| AlignedSection::new(bytes).map_err(DecodeError::StyleInfo))
            .transpose()
            .map_err(error)?;
        let style_info = style_info
            .as_ref()
            .map(style_info::check_style_info)
            .transpose()
            .map_err(error)?;
        let named = sections
            .custom_sections_style_info
            .map(|bytes| AlignedSection::new(bytes).map_err(DecodeError::CustomSectionsStyleInfo))
            .transpose()
            .map_err(error)?;
        let named = named
            .as_ref()
            .map(style_info::check_style_info_map)
            .transpose()
            .map_err(error)?;
        let parts = Parts {
            config: sections.page_config(),
            style_info: style_info.map(crate::lower_style::to_preparsed_style_sheet),
            style_sheets: crate::custom_style::named_style_sheets(
                sections.custom_sections.as_ref(),
                named
                    .into_iter()
                    .flat_map(|map| map.name_to_style_info.iter())
                    .map(|(name, style_info)| (name.as_str(), style_info)),
            ),
            lepus_code: sections.lepus_code,
            manifest: sections.manifest,
            custom_sections: sections.custom_sections.as_ref(),
            module_bytecode,
        };
        Self::from_parts(url, parts, BundleTarget::Web, None)
    }

    #[cfg(test)]
    pub(crate) fn from_template(
        url: &Url,
        template: &crate::web::WebTemplate,
        target: BundleTarget,
        entry: Option<&str>,
    ) -> Result<Self, SourceError> {
        let parts = Parts {
            lepus_code: borrowed(&template.lepus_code),
            manifest: borrowed(&template.manifest),
            custom_sections: template.custom_sections.as_ref(),
            config: PageConfig {
                default_display_linear: template.config_flag("defaultDisplayLinear"),
                default_overflow_visible: template.config_flag("defaultOverflowVisible"),
                enable_css_selector: template.config_flag("enableCSSSelector"),
                enable_js_data_processor: template.config_flag("enableJSDataProcessor"),
                enable_css_inheritance: template.config_flag("enableCSSInheritance"),
            },
            style_info: template
                .style_info
                .as_ref()
                .map(crate::lower_style::to_preparsed_style_sheet),
            style_sheets: crate::custom_style::named_style_sheets(
                template.custom_sections.as_ref(),
                template
                    .custom_sections_style_info
                    .iter()
                    .map(|(name, style_info)| (name.as_str(), style_info)),
            ),
            module_bytecode: Vec::new(),
        };
        Self::from_parts(url, parts, target, entry)
    }

    fn from_parts(
        url: &Url,
        parts: Parts<'_>,
        target: BundleTarget,
        entry: Option<&str>,
    ) -> Result<Self, SourceError> {
        if url.cannot_be_a_base() {
            return Err(SourceError::OpaqueContainerUrl(diagnostic_url(url)));
        }
        let modules: Vec<(Url, ModuleBytecode)> = parts
            .module_bytecode
            .into_iter()
            .map(|(path, module)| (bundle_path_url(url, path), module))
            .collect();
        let has_module = |at: &Url| modules.iter().any(|(module_url, _)| module_url == at);
        let entry_name = match entry {
            Some(name) if parts.lepus_code.contains_key(name) => Some(name),
            Some(name) => {
                return Err(SourceError::MissingNativeEntry {
                    input: diagnostic_url(url),
                    entry: bounded_diagnostic(name.to_owned()),
                });
            }
            None => (parts.lepus_code.contains_key(ROOT)
                || has_module(&named_chunk_url(url, ROOT)))
            .then_some(ROOT),
        };

        let mut scripts = Scripts::new(url);
        for (name, body) in &parts.lepus_code {
            scripts.insert(named_chunk_url(url, name), lepus_source(target, name, body))?;
        }
        if let Some(name) = entry_name.filter(|name| *name != ROOT) {
            scripts.insert(
                named_chunk_url(url, ROOT),
                mts_entry_source(parts.lepus_code[name]),
            )?;
        }
        if let Some(serde_json::Value::Object(sections)) = parts.custom_sections {
            for (name, section) in sections {
                if let Some(content) = section.get("content").and_then(serde_json::Value::as_str) {
                    scripts.insert(
                        named_chunk_url(url, name),
                        body_source(target, name, content),
                    )?;
                }
            }
        }
        let alias_bare_manifest = target == BundleTarget::Web && entry_name.is_none();
        for (path, body) in &parts.manifest {
            let text =
                scripts.insert(bundle_path_url(url, path), body_source(target, path, body))?;
            if alias_bare_manifest {
                let name = bare(path);
                if !name.is_empty() && !name.contains(['/', '.']) {
                    scripts.insert_text(named_chunk_url(url, name), text)?;
                }
            }
        }
        let entry = entry_name.map(|_| named_chunk_url(url, ROOT));
        for (module_url, module) in &modules {
            scripts.insert_module(module_url.clone(), module.clone())?;
        }
        let background_entry = if entry.is_some() {
            let boot = background_boot_url(url);
            scripts.insert(
                boot.clone(),
                background_boot_source(
                    url,
                    parts.manifest.contains_key(APP_SERVICE)
                        || has_module(&bundle_path_url(url, APP_SERVICE)),
                ),
            )?;
            Some(boot)
        } else {
            None
        };
        let (scripts, module_bytecode) = scripts.finish();

        let style_sheets: Vec<(Url, Arc<PreparsedStyleSheet>)> = parts
            .style_sheets
            .into_iter()
            .map(|(key, sheet)| (named_style_url(url, &key), sheet))
            .collect();
        let style_info = parts
            .style_info
            .filter(|sheet| !sheet.is_empty())
            .map(|sheet| (bundle_style_url(url), Arc::new(sheet)));
        let sources = Self {
            url: url.clone(),
            target,
            scripts,
            module_bytecode,
            style_sheets,
            style_info,
            entry,
            background_entry,
            config: parts.config,
        };
        for (sheet_url, _) in sources.style_sheets.iter().chain(&sources.style_info) {
            if sources.reaches_script(sheet_url) {
                return Err(conflict(url, sheet_url));
            }
        }
        Ok(sources)
    }

    pub(crate) fn reaches_script(&self, at: &Url) -> bool {
        self.scripts
            .binary_search_by(|(script_url, _)| script_url.cmp(at))
            .is_ok()
            || self
                .module_bytecode
                .binary_search_by(|(module_url, _)| module_url.cmp(at))
                .is_ok()
    }

    #[must_use]
    pub const fn url(&self) -> &Url {
        &self.url
    }

    #[must_use]
    pub const fn target(&self) -> BundleTarget {
        self.target
    }

    #[must_use]
    pub const fn entry(&self) -> Option<&Url> {
        self.entry.as_ref()
    }

    #[must_use]
    pub const fn background_entry(&self) -> Option<&Url> {
        self.background_entry.as_ref()
    }

    #[must_use]
    pub fn style_info(&self) -> Option<&Url> {
        self.style_info.as_ref().map(|(url, _)| url)
    }

    #[must_use]
    pub const fn config(&self) -> PageConfig {
        self.config
    }

    #[must_use]
    pub fn scripts(&self) -> &[(Url, Arc<str>)] {
        &self.scripts
    }

    #[must_use]
    pub fn style_sheets(&self) -> &[(Url, Arc<PreparsedStyleSheet>)] {
        &self.style_sheets
    }

    pub fn register_with(&self, resources: &impl Register<PreparsedStyleSheet, ModuleBytecode>) {
        self.register(resources)
            .expect("a container's registration URLs are derived from a parsed URL");
    }

    pub fn register_through(&self, registrar: &Registrar) -> Result<(), RegisterError> {
        self.register(registrar)
    }

    fn register(
        &self,
        sink: &impl Register<PreparsedStyleSheet, ModuleBytecode>,
    ) -> Result<(), RegisterError> {
        for registration in self.registrations() {
            match registration {
                Registration::Script(url, source) => {
                    sink.register(url.as_str(), script_bytes(source), Some(SCRIPT_MEDIA_TYPE))?;
                }
                Registration::ModuleBytecode(url, module) => {
                    sink.register_module_bytecode(url.as_str(), module.clone())?;
                }
                Registration::StyleSheet(url, sheet) => {
                    sink.register_style_sheet(url.as_str(), Arc::clone(sheet))?;
                }
            }
        }
        Ok(())
    }

    fn registrations(&self) -> impl Iterator<Item = Registration<'_>> {
        self.scripts
            .iter()
            .map(|(url, source)| Registration::Script(url, source))
            .chain(
                self.module_bytecode
                    .iter()
                    .map(|(url, module)| Registration::ModuleBytecode(url, module)),
            )
            .chain(
                self.style_sheets
                    .iter()
                    .chain(&self.style_info)
                    .map(|(url, sheet)| Registration::StyleSheet(url, sheet)),
            )
    }
}

enum Registration<'a> {
    Script(&'a Url, &'a Arc<str>),
    ModuleBytecode(&'a Url, &'a ModuleBytecode),
    StyleSheet(&'a Url, &'a Arc<PreparsedStyleSheet>),
}

fn borrowed(map: &BTreeMap<String, String>) -> BTreeMap<&str, &str> {
    map.iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect()
}

struct Parts<'t> {
    lepus_code: BTreeMap<&'t str, &'t str>,
    manifest: BTreeMap<&'t str, &'t str>,
    custom_sections: Option<&'t serde_json::Value>,
    config: PageConfig,
    style_info: Option<PreparsedStyleSheet>,
    style_sheets: BTreeMap<String, Arc<PreparsedStyleSheet>>,
    module_bytecode: Vec<(&'t str, ModuleBytecode)>,
}

fn script_bytes(source: &Arc<str>) -> Bytes {
    struct Text(Arc<str>);
    impl AsRef<[u8]> for Text {
        fn as_ref(&self) -> &[u8] {
            self.0.as_bytes()
        }
    }
    Bytes::from_owner(Text(Arc::clone(source)))
}

#[derive(Clone, PartialEq)]
enum Body {
    Text(Arc<str>),
    ModuleBytecode(ModuleBytecode),
}

type Bodies = (Vec<(Url, Arc<str>)>, Vec<(Url, ModuleBytecode)>);

struct Scripts<'a> {
    container: &'a Url,
    entries: BTreeMap<Url, Body>,
    interned: HashSet<Arc<str>>,
}

impl<'a> Scripts<'a> {
    fn new(container: &'a Url) -> Self {
        Self {
            container,
            entries: BTreeMap::new(),
            interned: HashSet::new(),
        }
    }

    fn insert<'s>(
        &mut self,
        url: Url,
        source: impl Into<Cow<'s, str>>,
    ) -> Result<Arc<str>, SourceError> {
        let source = source.into();
        match self.entries.get(&url) {
            Some(Body::Text(existing)) if **existing == *source => Ok(Arc::clone(existing)),
            Some(_) => Err(conflict(self.container, &url)),
            None => {
                let text = if let Some(existing) = self.interned.get(source.as_ref()) {
                    Arc::clone(existing)
                } else {
                    let text: Arc<str> = Arc::from(source);
                    self.interned.insert(Arc::clone(&text));
                    text
                };
                self.entries.insert(url, Body::Text(Arc::clone(&text)));
                Ok(text)
            }
        }
    }

    fn insert_text(&mut self, url: Url, text: Arc<str>) -> Result<(), SourceError> {
        match self.entries.get(&url) {
            Some(Body::Text(existing)) if **existing == *text => Ok(()),
            Some(_) => Err(conflict(self.container, &url)),
            None => {
                self.entries.insert(url, Body::Text(text));
                Ok(())
            }
        }
    }

    fn insert_module(&mut self, url: Url, module: ModuleBytecode) -> Result<(), SourceError> {
        match self.entries.get(&url) {
            Some(Body::ModuleBytecode(existing)) if *existing == module => Ok(()),
            Some(_) => Err(conflict(self.container, &url)),
            None => {
                self.entries.insert(url, Body::ModuleBytecode(module));
                Ok(())
            }
        }
    }

    fn finish(self) -> Bodies {
        let mut texts = Vec::new();
        let mut modules = Vec::new();
        for (url, body) in self.entries {
            match body {
                Body::Text(text) => texts.push((url, text)),
                Body::ModuleBytecode(module) => modules.push((url, module)),
            }
        }
        (texts, modules)
    }
}

fn conflict(container: &Url, url: &Url) -> SourceError {
    SourceError::ConflictingSection {
        input: diagnostic_url(container),
        url: diagnostic_url(url),
    }
}

fn bare(name: &str) -> &str {
    name.strip_prefix('/').unwrap_or(name)
}

fn is_main_thread(name: &str) -> bool {
    name == MAIN_THREAD_SECTION || name.ends_with(MAIN_THREAD_SUFFIX)
}

fn lepus_source<'b>(target: BundleTarget, name: &str, body: &'b str) -> Cow<'b, str> {
    let name = bare(name);
    if name == ROOT {
        Cow::Owned(mts_entry_source(body))
    } else if is_main_thread(name) {
        Cow::Owned(main_thread_section_source(target, name, body))
    } else {
        Cow::Borrowed(body)
    }
}

fn body_source<'b>(target: BundleTarget, name: &str, body: &'b str) -> Cow<'b, str> {
    let name = bare(name);
    if is_main_thread(name) {
        Cow::Owned(main_thread_section_source(target, name, body))
    } else if json_path(name) {
        Cow::Borrowed(body)
    } else {
        Cow::Owned(bts_module_source(target, body))
    }
}

fn main_thread_section_source(target: BundleTarget, name: &str, body: &str) -> String {
    if target == BundleTarget::Web && name.ends_with(MAIN_THREAD_SUFFIX) {
        commonjs_module_source(MTS_CHUNK_PREAMBLE, body)
    } else {
        main_thread_source(body)
    }
}

fn main_thread_source(body: &str) -> String {
    const EXPORT: &str = "export default ";
    let mut source = String::with_capacity(MTS_CHUNK_PREAMBLE.len() + EXPORT.len() + body.len());
    source.push_str(MTS_CHUNK_PREAMBLE);
    source.push_str(EXPORT);
    source.push_str(body);
    source
}

#[expect(
    clippy::case_sensitive_file_extension_comparisons,
    reason = "a URL path is case-sensitive, as is Node's own extension match"
)]
fn json_path(name: &str) -> bool {
    name.ends_with(".json")
}

fn under(container: &Url, tail: &str) -> Url {
    let mut url = container.clone();
    let path = container.path();
    url.set_path(&format!(
        "{}/{tail}",
        path.strip_suffix('/').unwrap_or(path)
    ));
    url
}

fn encoded(name: &str) -> String {
    url::form_urlencoded::byte_serialize(name.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

pub(crate) fn named_chunk_url(container: &Url, name: &str) -> Url {
    under(container, &format!("{}.js", encoded(bare(name))))
}

#[must_use]
pub fn bundle_path_url(container: &Url, path: &str) -> Url {
    under(container, bare(path))
}

fn named_style_url(container: &Url, key: &str) -> Url {
    under(container, &format!("custom_section/{}.css", encoded(key)))
}

pub(crate) fn bundle_style_url(container: &Url) -> Url {
    under(container, "style-info.css")
}

pub(crate) fn background_boot_url(container: &Url) -> Url {
    let mut url = container.clone();
    url.set_fragment(Some("background-thread"));
    url
}

#[derive(Clone, Copy, Debug, Default)]
pub struct BundleInstaller;

impl ContainerInstaller<PreparsedStyleSheet, ModuleBytecode> for BundleInstaller {
    fn install(&self, url: &Url, bytes: &[u8], registrar: &Registrar) -> Result<bool, String> {
        install(url, bytes, registrar, ModuleSections::Refuse)
    }
}

fn install(
    url: &Url,
    bytes: &[u8],
    registrar: &Registrar,
    modules: ModuleSections,
) -> Result<bool, String> {
    if !looks_like_native_bundle(bytes) && !looks_like_web_bundle(bytes) {
        return Ok(false);
    }
    ContainerSources::decode(url, bytes, modules)
        .map_err(|error| error.to_string())?
        .register_through(registrar)
        .map_err(|error| error.to_string())?;
    Ok(true)
}

#[derive(Clone, Copy, Debug)]
pub struct BytecodeBundles(());

impl BytecodeBundles {
    /// # Safety
    ///
    /// Every `.web.bundle` given to this value, as a page or as a fetched
    /// container through its `ContainerInstaller` implementation, either has
    /// no module bytecode section (label 8) or has in that section only
    /// modules for which the contract of `ModuleBytecode::from_framed` holds:
    /// each payload is one module of this engine build's bytecode format that
    /// the interpreter can read and run without a memory error. Bytes fetched
    /// from a source the caller does not control do not meet this unless the
    /// caller checked them.
    #[expect(unsafe_code, reason = "the constructor is the embedder's guarantee")]
    #[must_use]
    pub const unsafe fn new() -> Self {
        Self(())
    }

    const fn modules(self) -> ModuleSections {
        ModuleSections::Accept(self)
    }

    pub fn container_from_bytes(
        &self,
        url: &Url,
        bytes: &[u8],
    ) -> Result<ContainerSources, SourceError> {
        ContainerSources::decode(url, bytes, self.modules())
    }

    pub fn page_from_bytes(&self, input: &Url, bytes: &[u8]) -> Result<PageSource, SourceError> {
        PageSource::decode(input, bytes, self.modules())
    }

    pub fn defer(&self, input: &Url, bytes: impl Into<Bytes>) -> Result<DeferredPage, SourceError> {
        PageSource::defer_decoding(input, bytes.into(), self.modules())
    }

    pub fn archive_page(
        &self,
        archive: &ZipSource,
        entry: &Url,
    ) -> Result<PageSource, ZipSourceError> {
        archive.page_decoding(entry, self.modules())
    }
}

impl ContainerInstaller<PreparsedStyleSheet, ModuleBytecode> for BytecodeBundles {
    fn install(&self, url: &Url, bytes: &[u8], registrar: &Registrar) -> Result<bool, String> {
        install(url, bytes, registrar, self.modules())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BUNDLE: &str = "https://cdn.test/app/card.web.bundle";

    fn url(text: &str) -> Url {
        Url::parse(text).expect("a URL")
    }

    fn template(
        lepus: &[(&str, &str)],
        manifest: &[(&str, &str)],
        sections: serde_json::Value,
    ) -> crate::web::WebTemplate {
        crate::web::WebTemplate {
            lepus_code: lepus
                .iter()
                .map(|(name, body)| ((*name).to_owned(), (*body).to_owned()))
                .collect(),
            manifest: manifest
                .iter()
                .map(|(path, body)| ((*path).to_owned(), (*body).to_owned()))
                .collect(),
            custom_sections: Some(sections),
            ..crate::web::WebTemplate::default()
        }
    }

    fn script_urls(sources: &ContainerSources) -> Vec<&str> {
        sources
            .scripts()
            .iter()
            .map(|(url, _)| url.as_str())
            .collect()
    }

    fn script<'a>(sources: &'a ContainerSources, at: &str) -> &'a str {
        sources
            .scripts()
            .iter()
            .find(|(url, _)| url.as_str() == at)
            .map_or_else(
                || panic!("no script at {at}: {:?}", script_urls(sources)),
                |(_, source)| source.as_ref(),
            )
    }

    #[test]
    fn the_container_url_rule_is_the_realms_own() {
        let bundle = url(BUNDLE);
        let at = |suffix: &str| format!("{BUNDLE}{suffix}");
        let with = |suffix: &str| url(&at(suffix));
        assert_eq!(
            named_chunk_url(&bundle, "background").as_str(),
            at("/background.js")
        );
        assert_eq!(
            named_chunk_url(&bundle, "/background").as_str(),
            at("/background.js")
        );
        assert_eq!(
            named_chunk_url(&bundle, "A &/中").as_str(),
            at("/A%20%26%2F%E4%B8%AD.js")
        );
        assert_eq!(
            named_chunk_url(&bundle, "it's (x)!~*").as_str(),
            at("/it%27s%20%28x%29%21%7E*.js")
        );
        assert_eq!(
            named_chunk_url(&with("?v=1#f"), "main-thread").as_str(),
            at("/main-thread.js?v=1#f")
        );
        assert_eq!(named_chunk_url(&with("/"), "root").as_str(), at("/root.js"));

        assert_eq!(
            bundle_path_url(&bundle, "/app-service.js").as_str(),
            at("/app-service.js")
        );
        assert_eq!(
            bundle_path_url(&bundle, "app-service.js").as_str(),
            at("/app-service.js")
        );
        assert_eq!(
            bundle_path_url(&bundle, "/data.json").as_str(),
            at("/data.json")
        );
        assert_eq!(
            bundle_path_url(&bundle, "/chunk.js").as_str(),
            at("/chunk.js")
        );
        assert_eq!(
            bundle_path_url(&with("?rev=1#f"), "/a/b/c.js").as_str(),
            at("/a/b/c.js?rev=1#f")
        );
        assert_eq!(bundle_path_url(&with("/"), "/x.js").as_str(), at("/x.js"));
        assert_eq!(
            bundle_path_url(&bundle, "//x.js").as_str(),
            at("//x.js"),
            "one leading `/` only"
        );
        assert_eq!(
            bundle_path_url(&with("?rev=1"), "/q?x#y.js").as_str(),
            at("/q%3Fx%23y.js?rev=1"),
            "a `?` or `#` inside the path stays in the path"
        );

        assert_eq!(
            named_style_url(&bundle, "CSS").as_str(),
            at("/custom_section/CSS.css")
        );
        assert_eq!(
            named_style_url(&with("/#entry"), "A &/中").as_str(),
            at("/custom_section/A%20%26%2F%E4%B8%AD.css#entry")
        );

        assert_eq!(bundle_style_url(&bundle).as_str(), at("/style-info.css"));
        assert_eq!(
            bundle_style_url(&with("?rev=1")).as_str(),
            at("/style-info.css?rev=1")
        );
        assert_eq!(
            bundle_style_url(&with("/#f")).as_str(),
            at("/style-info.css#f")
        );

        assert_eq!(
            background_boot_url(&with("?rev=1#f")).as_str(),
            at("?rev=1#background-thread")
        );
        assert_eq!(
            background_boot_url(&with("?rev=1")).as_str(),
            at("?rev=1#background-thread")
        );
        assert_eq!(
            background_boot_url(&with("#a#b")).as_str(),
            at("#background-thread")
        );
        assert_eq!(
            background_boot_url(&with("/")).as_str(),
            at("/#background-thread")
        );
    }

    #[test]
    fn a_root_is_the_entry_module_and_names_the_boot() {
        let sources = ContainerSources::from_template(
            &url(BUNDLE),
            &template(
                &[("root", "renderPage();"), ("chunk", "globalThis.ran = 1;")],
                &[("/app-service.js", "module.exports = {};")],
                serde_json::json!({}),
            ),
            BundleTarget::Web,
            None,
        )
        .expect("a page container");

        assert_eq!(
            sources.entry().map(Url::as_str),
            Some(format!("{BUNDLE}/root.js").as_str())
        );
        let root = script(&sources, &format!("{BUNDLE}/root.js"));
        assert_eq!(root, mts_entry_source("renderPage();"));
        assert!(!root.contains("export default"));
        assert_eq!(
            script(&sources, &format!("{BUNDLE}/chunk.js")),
            "globalThis.ran = 1;",
            "a named chunk is verbatim"
        );
        assert_eq!(
            sources.background_entry().map(Url::as_str),
            Some(format!("{BUNDLE}#background-thread").as_str())
        );
        assert_eq!(
            script(&sources, &format!("{BUNDLE}#background-thread")),
            background_boot_source(&url(BUNDLE), true)
        );
    }

    #[test]
    fn a_web_container_without_root_answers_its_routed_sections_by_name() {
        let sources = ContainerSources::from_template(
            &url(BUNDLE),
            &template(
                &[("main-thread", "(function (e) {})")],
                &[("/background", "(function(){})()")],
                serde_json::json!({}),
            ),
            BundleTarget::Web,
            None,
        )
        .expect("a lazy web container");
        assert_eq!(
            script_urls(&sources),
            [
                format!("{BUNDLE}/background"),
                format!("{BUNDLE}/background.js"),
                format!("{BUNDLE}/main-thread.js"),
            ]
        );
        assert_eq!(
            script(&sources, &format!("{BUNDLE}/background.js")),
            script(&sources, &format!("{BUNDLE}/background")),
            "one body, the same module text at both URLs"
        );
    }

    #[test]
    fn dual_registered_section_aliases_share_the_same_arc_and_registered_bytes() {
        fn script_arc<'a>(sources: &'a ContainerSources, at: &str) -> &'a Arc<str> {
            sources
                .scripts()
                .iter()
                .find(|(url, _)| url.as_str() == at)
                .map_or_else(
                    || panic!("no script at {at}: {:?}", script_urls(sources)),
                    |(_, source)| source,
                )
        }

        let lazy_web = ContainerSources::from_template(
            &url(BUNDLE),
            &template(
                &[("main-thread", "(function (e) {})")],
                &[("/background", "(function(){})()")],
                serde_json::json!({}),
            ),
            BundleTarget::Web,
            None,
        )
        .expect("a lazy web container");
        let native_like = ContainerSources::from_template(
            &url(BUNDLE),
            &template(
                &[],
                &[("/background", "(function(){})()")],
                serde_json::json!({
                    "background": {"content": "(function(){})()"},
                }),
            ),
            BundleTarget::Lynx,
            None,
        )
        .expect("a native container with custom section and manifest alias");

        for sources in [lazy_web, native_like] {
            let plain_url = format!("{BUNDLE}/background");
            let js_url = format!("{BUNDLE}/background.js");
            let plain_arc = script_arc(&sources, &plain_url);
            let js_arc = script_arc(&sources, &js_url);
            assert!(
                Arc::ptr_eq(plain_arc, js_arc),
                "dual-registered section URLs must share one Arc<str> backing allocation"
            );

            let registry = Arc::new(vant::registry::Registry::<
                PreparsedStyleSheet,
                ModuleBytecode,
            >::default());
            let registrar = Registrar::new(Arc::clone(&registry));
            sources.register_with(&registrar);
            let registered_bytes = |at: &str| match registry.get(&url(at)) {
                Some(vant::registry::Registered::Bytes { bytes, .. }) => bytes,
                other => panic!("expected registered bytes at {at}, got {other:?}"),
            };
            assert_eq!(
                registered_bytes(&plain_url).as_ptr(),
                registered_bytes(&js_url).as_ptr(),
                "registered Bytes must share the underlying Arc<str> buffer"
            );
        }
    }

    #[test]
    fn a_web_page_answers_its_manifest_paths_only_as_paths() {
        let sources = ContainerSources::from_template(
            &url(BUNDLE),
            &template(
                &[("root", "(function (e) {})")],
                &[("/app-service.js", "(function(){})()")],
                serde_json::json!({}),
            ),
            BundleTarget::Web,
            None,
        )
        .expect("a web page");
        assert!(
            !script_urls(&sources).contains(&format!("{BUNDLE}/app-service.js.js").as_str()),
            "{:?}",
            script_urls(&sources)
        );
    }

    #[test]
    fn a_container_without_root_has_no_entry() {
        let sources = ContainerSources::from_template(
            &url(BUNDLE),
            &template(
                &[("lib__main-thread", "(function (e) {})")],
                &[("/background", "(function(){})()")],
                serde_json::json!({}),
            ),
            BundleTarget::Lynx,
            None,
        )
        .expect("a lazy container");
        assert!(sources.entry().is_none());
        assert!(sources.background_entry().is_none());
        assert_eq!(
            script_urls(&sources),
            [
                format!("{BUNDLE}/background"),
                format!("{BUNDLE}/lib__main-thread.js")
            ]
        );
    }

    #[test]
    fn an_explicit_native_entry_is_aliased_to_root() {
        let sources = ContainerSources::from_template(
            &url(BUNDLE),
            &template(
                &[("card__main-thread", "boot();")],
                &[],
                serde_json::json!({}),
            ),
            BundleTarget::Lynx,
            Some("card__main-thread"),
        )
        .expect("a native page");
        assert_eq!(
            sources.entry().map(Url::as_str),
            Some(format!("{BUNDLE}/root.js").as_str())
        );
        assert_eq!(
            script(&sources, &format!("{BUNDLE}/root.js")),
            mts_entry_source("boot();")
        );
        assert_eq!(
            script(&sources, &format!("{BUNDLE}/card__main-thread.js")),
            main_thread_source("boot();")
        );
        assert_eq!(
            sources.background_entry().map(Url::as_str),
            Some(format!("{BUNDLE}#background-thread").as_str())
        );
        assert_eq!(
            script(&sources, &format!("{BUNDLE}#background-thread")),
            background_boot_source(&url(BUNDLE), false)
        );

        let missing = ContainerSources::from_template(
            &url(BUNDLE),
            &template(&[], &[], serde_json::json!({})),
            BundleTarget::Lynx,
            Some("card__main-thread"),
        )
        .expect_err("no such entry");
        assert!(matches!(missing, SourceError::MissingNativeEntry { .. }));
    }

    #[test]
    fn a_manifest_path_is_the_path_it_is() {
        let sources = ContainerSources::from_template(
            &url(&format!("{BUNDLE}?rev=1")),
            &template(
                &[],
                &[
                    ("/background", "(function(){})()"),
                    ("/app-service.js", "(function(){})()"),
                    ("/nested/data.json", r#"{"a":1}"#),
                ],
                serde_json::json!({
                    "background": {"content": "(function(){})()"},
                    "binary": {"content": [1, 2, 3]},
                }),
            ),
            BundleTarget::Lynx,
            None,
        )
        .expect("a container");
        assert_eq!(
            script_urls(&sources),
            [
                format!("{BUNDLE}/app-service.js?rev=1"),
                format!("{BUNDLE}/background.js?rev=1"),
                format!("{BUNDLE}/background?rev=1"),
                format!("{BUNDLE}/nested/data.json?rev=1"),
            ],
            "a section whose content is not a string carries no body to register"
        );
        assert_eq!(
            script(&sources, &format!("{BUNDLE}/nested/data.json?rev=1")),
            r#"{"a":1}"#,
            "a `.json` body is the JSON it is"
        );
        assert_eq!(
            script(&sources, &format!("{BUNDLE}/background?rev=1")),
            bts_module_source(BundleTarget::Lynx, "(function(){})()")
        );
    }

    #[test]
    fn a_main_thread_body_is_the_mts_preamble_and_a_default_export() {
        let source = body_source(BundleTarget::Lynx, "/main-thread", "(function (e) {})");
        assert!(source.starts_with(MTS_CHUNK_PREAMBLE));
        assert!(source.ends_with("export default (function (e) {})"));
        assert_eq!(
            source.lines().count(),
            1,
            "a body starts on the line it started on in the container"
        );
        assert_eq!(
            body_source(BundleTarget::Lynx, "child__main-thread", "1"),
            body_source(BundleTarget::Lynx, "main-thread", "1"),
            "the suffix a native container sorts a main-thread source by names the same shape"
        );
        for name in ["child__main-thread", "/child__main-thread", "main-thread"] {
            assert_eq!(
                lepus_source(BundleTarget::Lynx, name, "1"),
                main_thread_source("1"),
                "{name}"
            );
        }
        for name in ["main-thread", "/main-thread"] {
            for source in [
                lepus_source(BundleTarget::Web, name, "(function (e) {})"),
                body_source(BundleTarget::Web, name, "(function (e) {})"),
            ] {
                assert_eq!(source, main_thread_source("(function (e) {})"), "{name}");
            }
        }
    }

    #[test]
    fn a_web_main_thread_suffix_is_the_mts_preamble_around_a_commonjs_body() {
        let body = "\"use strict\";first();\nmodule.exports = second;";
        let expected = format!(
            "{MTS_CHUNK_PREAMBLE}const module = {{exports: {{}}}}; \
             const exports = module.exports;{body}\nexport default module.exports;"
        );
        for name in [
            "child__main-thread",
            "/child__main-thread",
            "__main-thread",
            "/__main-thread",
        ] {
            assert_eq!(lepus_source(BundleTarget::Web, name, body), expected);
            assert_eq!(
                body_source(BundleTarget::Web, name, body),
                expected,
                "a Lepus chunk and a custom section of one main-thread name are one shape"
            );
        }
        let lines: Vec<&str> = expected.lines().collect();
        assert!(lines[0].ends_with("\"use strict\";first();"));
        assert_eq!(
            lines[1..],
            ["module.exports = second;", "export default module.exports;"],
            "every line of the body keeps its number"
        );
    }

    #[test]
    fn one_web_main_thread_name_is_one_shape_wherever_its_container_files_it() {
        let name = "lib__main-thread";
        let body = "module.exports = 1;";
        let sources = ContainerSources::from_template(
            &url(BUNDLE),
            &template(
                &[(name, body)],
                &[(&format!("/{name}"), body)],
                serde_json::json!({name: {"content": body}}),
            ),
            BundleTarget::Web,
            None,
        )
        .expect("one name with one body is one registration");
        assert_eq!(
            script_urls(&sources),
            [format!("{BUNDLE}/{name}"), format!("{BUNDLE}/{name}.js"),]
        );
        for (at, source) in sources.scripts() {
            assert_eq!(
                source.as_ref(),
                commonjs_module_source(MTS_CHUNK_PREAMBLE, body),
                "{at}"
            );
        }
    }

    #[test]
    fn a_background_body_is_the_bts_module_its_container_calls_for() {
        assert_eq!(
            body_source(BundleTarget::Lynx, "background", "(function(){})()"),
            bts_module_source(BundleTarget::Lynx, "(function(){})()")
        );
        let web = body_source(BundleTarget::Web, "background", "module.exports = 1;");
        assert!(
            web.contains("const module = {exports: {}}"),
            "a web-target body gets the CommonJS adapter"
        );
    }

    #[test]
    fn a_json_body_is_registered_verbatim() {
        for target in [BundleTarget::Web, BundleTarget::Lynx] {
            assert_eq!(
                body_source(target, "/data.json", r#"{"a":1}"#),
                r#"{"a":1}"#
            );
            assert_eq!(body_source(target, "data.json", r#"{"a":1}"#), r#"{"a":1}"#);
        }
    }

    #[test]
    fn two_texts_at_one_url_conflict() {
        let same = ContainerSources::from_template(
            &url(BUNDLE),
            &template(
                &[],
                &[("/answer.js", "module.exports = 42")],
                serde_json::json!({"answer": {"content": "module.exports = 42"}}),
            ),
            BundleTarget::Web,
            None,
        )
        .expect("one text at one URL is one registration");
        assert_eq!(script_urls(&same), [format!("{BUNDLE}/answer.js")]);

        let different = ContainerSources::from_template(
            &url("https://user:secret@cdn.test/app/card.web.bundle?token=1"),
            &template(
                &[],
                &[("/answer.js", "module.exports = 41")],
                serde_json::json!({"answer": {"content": "module.exports = 42"}}),
            ),
            BundleTarget::Web,
            None,
        )
        .expect_err("two texts at one URL");
        assert!(
            matches!(&different, SourceError::ConflictingSection { input, url }
                if input == BUNDLE && *url == format!("{BUNDLE}/answer.js")),
            "{different:?}"
        );
        assert!(!different.to_string().contains("secret"));

        let sheet = ContainerSources::from_template(
            &url(BUNDLE),
            &template(
                &[],
                &[("/custom_section/CSS.css", "module.exports = 1")],
                serde_json::json!({"CSS": {"encoding": "CSS", "content": {"ruleList": [
                    {"type": "StyleRule", "selectorText": {"value": ".a"}, "style": []}
                ]}}}),
            ),
            BundleTarget::Web,
            None,
        )
        .expect_err("a stylesheet URL a script also reaches");
        assert!(
            matches!(&sheet, SourceError::ConflictingSection { url, .. }
                if *url == format!("{BUNDLE}/custom_section/CSS.css")),
            "{sheet:?}"
        );
    }

    #[test]
    fn an_opaque_container_url_is_refused() {
        let error = ContainerSources::from_template(
            &url("data:application/octet-stream,secret"),
            &template(&[("root", "")], &[], serde_json::json!({})),
            BundleTarget::Web,
            None,
        )
        .expect_err("an opaque URL");
        assert!(
            matches!(&error, SourceError::OpaqueContainerUrl(input) if input == "data:[redacted]"),
            "{error:?}"
        );
    }

    #[test]
    fn lynx_xml_is_not_a_container() {
        let error = ContainerSources::from_bytes(&url("app:///page.xml"), b"<view></view>")
            .expect_err("XML is refused");
        assert!(matches!(error, SourceError::NotAContainer(_)));
    }

    #[test]
    fn only_a_container_magic_is_installed() {
        assert!(looks_like_web_bundle(b"SDRAWROF\0\0\0\0"));
        assert!(!looks_like_web_bundle(b"SDRA"));
        assert!(!looks_like_web_bundle(b"<view></view>"));
        for bytes in [
            b"\x89PNG\r\n\x1a\n".as_slice(),
            b"export default 1;\n".as_slice(),
            b"<view></view>".as_slice(),
        ] {
            assert!(!looks_like_web_bundle(bytes) && !looks_like_native_bundle(bytes));
        }
    }

    fn decoded(url: &Url, bytes: &[u8]) -> Result<ContainerSources, String> {
        let template = crate::web::decode(bytes).map_err(|source| {
            SourceError::DecodeWebBundle {
                input: diagnostic_url(url),
                source,
            }
            .to_string()
        })?;
        ContainerSources::from_template(url, &template, BundleTarget::Web, None)
            .map_err(|error| error.to_string())
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn a_web_bundle_read_in_place_registers_what_its_decode_registers() {
        let bundles = crate::compiled_web_bundles();
        assert!(
            bundles.len() > 300,
            "run `pnpm --filter reactlynx-test-fixtures build` and `pnpm --filter web-core-e2e-fixtures build` first"
        );
        let container = url(BUNDLE);
        for (path, bytes) in &bundles {
            let read = ContainerSources::from_bytes(&container, bytes).map_err(|e| e.to_string());
            assert_eq!(read, decoded(&container, bytes), "{path}");
        }
    }

    #[test]
    #[cfg(not(target_arch = "wasm32"))]
    fn a_damaged_web_bundle_fails_as_its_decode_fails() {
        fn unaddressed(
            result: Result<ContainerSources, String>,
        ) -> Result<ContainerSources, String> {
            result.map_err(|message| {
                let mut words: Vec<&str> = message.split(' ').collect();
                for word in &mut words {
                    if word.starts_with("0x") {
                        *word = "0x…";
                    }
                }
                words.join(" ")
            })
        }
        let container = url(BUNDLE);
        for name in ["basic-class-selector", "css-custom-sections"] {
            let bytes = crate::fixtures::fixture(name).page;
            let step = (bytes.len() / 2000).max(1);
            for at in (0..bytes.len()).step_by(step) {
                let truncated = &bytes[..at];
                let read =
                    ContainerSources::from_bytes(&container, truncated).map_err(|e| e.to_string());
                assert_eq!(
                    unaddressed(read),
                    unaddressed(decoded(&container, truncated)),
                    "{name} cut at {at}"
                );
                let mut flipped = bytes.to_vec();
                flipped[at] ^= 0xA5;
                let read =
                    ContainerSources::from_bytes(&container, &flipped).map_err(|e| e.to_string());
                assert_eq!(
                    unaddressed(read),
                    unaddressed(decoded(&container, &flipped)),
                    "{name} flipped at {at}"
                );
            }
        }
    }
}
