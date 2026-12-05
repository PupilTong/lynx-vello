//! Registered contents: resources the embedder already holds, served under
//! a URL of its choosing ahead of every other transport.
//!
//! This is what lets one fetcher replace the in-memory ones the embedders
//! carried: a CLI registers the scripts and stylesheet it decoded out of a
//! bundle under `bobcat-memory://` URLs, a browser host registers the bytes
//! its own `fetch` produced under their response URLs, and a test registers
//! a PNG. A registered URL resolves and fetches like any other, with any
//! scheme at all and bypasses the transport cache. A decoded stylesheet response
//! may be cached by the source loader; registration changes invalidate it.
//!
//! `S` throughout is the host's parsed-stylesheet type: this crate names no
//! style type, so a registered stylesheet is whatever the host parsed. `M`
//! is the host's module bytecode type: this crate names no script engine
//! either, never reads a registered module, and hands it back as the host
//! registered it. A module answers only a module source request.
//! [`Register`] is what a registration is written through, and
//! [`RegisterInBackground`] a host that can also run one off the calling
//! thread; a source parser writes through these and names no fetcher.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use bytes::Bytes;
use rustc_hash::FxHashMap;
use url::Url;

use crate::mime::MediaType;

#[derive(Debug)]
pub enum Registered<S, M> {
    Bytes {
        bytes: Bytes,
        media_type: Option<MediaType>,
    },
    Text {
        text: Arc<str>,
        media_type: Option<MediaType>,
    },
    StyleSheet(Arc<S>),
    ModuleBytecode(M),
}

impl<S, M> Registered<S, M> {
    /// Returns the raw payload bytes and media type when this entry holds raw
    /// bytes or UTF-8 text (zero-copy over the underlying `Arc<str>`).
    #[must_use]
    pub fn as_bytes(&self) -> Option<(Bytes, Option<MediaType>)> {
        match self {
            Self::Bytes { bytes, media_type } => Some((bytes.clone(), media_type.clone())),
            Self::Text { text, media_type } => {
                Some((text_bytes(Arc::clone(text)), media_type.clone()))
            }
            Self::StyleSheet(_) | Self::ModuleBytecode(_) => None,
        }
    }
}

/// Borrows an `Arc<str>`'s UTF-8 bytes as a zero-copy [`Bytes`].
#[must_use]
pub fn text_bytes(text: Arc<str>) -> Bytes {
    struct TextOwner(Arc<str>);
    impl AsRef<[u8]> for TextOwner {
        fn as_ref(&self) -> &[u8] {
            self.0.as_bytes()
        }
    }
    Bytes::from_owner(TextOwner(text))
}

impl<S, M: Clone> Clone for Registered<S, M> {
    fn clone(&self) -> Self {
        match self {
            Self::Bytes { bytes, media_type } => Self::Bytes {
                bytes: bytes.clone(),
                media_type: media_type.clone(),
            },
            Self::Text { text, media_type } => Self::Text {
                text: Arc::clone(text),
                media_type: media_type.clone(),
            },
            Self::StyleSheet(sheet) => Self::StyleSheet(Arc::clone(sheet)),
            Self::ModuleBytecode(module) => Self::ModuleBytecode(module.clone()),
        }
    }
}

#[derive(Debug)]
pub struct Registry<S, M> {
    entries: Mutex<FxHashMap<String, Registered<S, M>>>,
}

impl<S, M> Default for Registry<S, M> {
    fn default() -> Self {
        Self {
            entries: Mutex::default(),
        }
    }
}

impl<S, M> Registry<S, M> {
    pub fn insert(&self, url: &Url, registered: Registered<S, M>) {
        self.lock().insert(url.to_string(), registered);
    }

    #[must_use]
    pub fn get(&self, url: &Url) -> Option<Registered<S, M>>
    where
        M: Clone,
    {
        self.lock().get(url.as_str()).cloned()
    }

    #[must_use]
    pub fn contains(&self, url: &Url) -> bool {
        self.lock().contains_key(url.as_str())
    }

    pub fn remove(&self, url: &Url) -> Option<Registered<S, M>> {
        self.lock().remove(url.as_str())
    }

    pub fn clear(&self) {
        self.lock().clear();
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.lock().len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    fn lock(&self) -> MutexGuard<'_, FxHashMap<String, Registered<S, M>>> {
        self.entries.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RegisterError {
    #[error("`{url}` is not a valid URL: {message}")]
    InvalidUrl { url: String, message: String },
}

pub fn parse_registration_url(url: &str) -> Result<Url, RegisterError> {
    Url::parse(url).map_err(|error| RegisterError::InvalidUrl {
        url: url.to_owned(),
        message: error.to_string(),
    })
}

pub trait Register<S, M> {
    fn register(
        &self,
        url: &str,
        bytes: Bytes,
        media_type: Option<&str>,
    ) -> Result<Url, RegisterError>;

    fn register_text(
        &self,
        url: &str,
        text: impl Into<Arc<str>>,
        media_type: Option<&str>,
    ) -> Result<Url, RegisterError> {
        self.register(url, text_bytes(text.into()), media_type)
    }

    fn register_style_sheet(&self, url: &str, sheet: Arc<S>) -> Result<Url, RegisterError>;

    fn register_module_bytecode(&self, url: &str, module: M) -> Result<Url, RegisterError>;
}

pub struct Registrar<S, M> {
    registry: Arc<Registry<S, M>>,
}

impl<S, M> fmt::Debug for Registrar<S, M> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("Registrar").finish_non_exhaustive()
    }
}

impl<S, M> Registrar<S, M> {
    #[must_use]
    pub fn new(registry: Arc<Registry<S, M>>) -> Self {
        Self { registry }
    }

    pub fn register(
        &self,
        url: &str,
        bytes: impl Into<Bytes>,
        media_type: Option<&str>,
    ) -> Result<Url, RegisterError> {
        let url = parse_registration_url(url)?;
        self.registry.insert(
            &url,
            Registered::Bytes {
                bytes: bytes.into(),
                media_type: media_type.and_then(MediaType::parse),
            },
        );
        Ok(url)
    }

    pub fn register_text(
        &self,
        url: &str,
        text: impl Into<Arc<str>>,
        media_type: Option<&str>,
    ) -> Result<Url, RegisterError> {
        let url = parse_registration_url(url)?;
        self.registry.insert(
            &url,
            Registered::Text {
                text: text.into(),
                media_type: media_type.and_then(MediaType::parse),
            },
        );
        Ok(url)
    }

    pub fn register_style_sheet(&self, url: &str, sheet: Arc<S>) -> Result<Url, RegisterError> {
        let url = parse_registration_url(url)?;
        self.registry.insert(&url, Registered::StyleSheet(sheet));
        Ok(url)
    }

    pub fn register_module_bytecode(&self, url: &str, module: M) -> Result<Url, RegisterError> {
        let url = parse_registration_url(url)?;
        self.registry
            .insert(&url, Registered::ModuleBytecode(module));
        Ok(url)
    }
}

impl<S, M> Register<S, M> for Registrar<S, M> {
    fn register(
        &self,
        url: &str,
        bytes: Bytes,
        media_type: Option<&str>,
    ) -> Result<Url, RegisterError> {
        Self::register(self, url, bytes, media_type)
    }

    fn register_text(
        &self,
        url: &str,
        text: impl Into<Arc<str>>,
        media_type: Option<&str>,
    ) -> Result<Url, RegisterError> {
        Self::register_text(self, url, text, media_type)
    }

    fn register_style_sheet(&self, url: &str, sheet: Arc<S>) -> Result<Url, RegisterError> {
        Self::register_style_sheet(self, url, sheet)
    }

    fn register_module_bytecode(&self, url: &str, module: M) -> Result<Url, RegisterError> {
        Self::register_module_bytecode(self, url, module)
    }
}

pub trait ContainerInstaller<S, M>: fmt::Debug + Send + Sync + 'static {
    fn install(&self, url: &Url, bytes: &[u8], registrar: &Registrar<S, M>)
    -> Result<bool, String>;
}

pub trait RegisterInBackground<S, M>: Register<S, M> {
    fn register_in_background(
        &self,
        container: &Url,
        install: impl FnOnce(&Registrar<S, M>) -> Result<(), String> + Send + 'static,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq)]
    struct Sheet;

    #[derive(Clone, Debug, PartialEq)]
    struct Module(&'static str);

    fn url(text: &str) -> Url {
        Url::parse(text).expect("a URL")
    }

    #[test]
    fn a_registration_is_found_under_its_normalized_url_and_replaced_by_a_later_one() {
        let registrar = Registrar::new(Arc::new(Registry::<Sheet, Module>::default()));
        let registered = registrar
            .register("APP://host/a.js", b"1".as_slice(), Some("text/javascript"))
            .expect("a valid URL");
        assert_eq!(registered.as_str(), "app://host/a.js");
        registrar
            .register("app://host/a.js", b"2".as_slice(), None)
            .expect("a valid URL");

        let Some(Registered::Bytes { bytes, media_type }) =
            registrar.registry.get(&url("app://host/a.js"))
        else {
            panic!("the bytes are registered");
        };
        assert_eq!(&bytes[..], b"2");
        assert!(media_type.is_none(), "the later registration replaced it");
        assert_eq!(registrar.registry.len(), 1);
    }

    #[test]
    fn a_style_sheet_is_registered_as_the_host_parsed_it() {
        let registry = Arc::new(Registry::<Sheet, Module>::default());
        let sheet = Arc::new(Sheet);
        Register::register_style_sheet(
            &Registrar::new(Arc::clone(&registry)),
            "app://host/a.css",
            Arc::clone(&sheet),
        )
        .expect("a valid URL");
        let Some(Registered::StyleSheet(found)) = registry.get(&url("app://host/a.css")) else {
            panic!("the sheet is registered");
        };
        assert!(Arc::ptr_eq(&found, &sheet));
    }

    #[test]
    fn module_bytecode_is_registered_as_the_host_handed_it_over() {
        let registry = Arc::new(Registry::<Sheet, Module>::default());
        let registered = Register::register_module_bytecode(
            &Registrar::new(Arc::clone(&registry)),
            "APP://host/a.js",
            Module("compiled"),
        )
        .expect("a valid URL");
        assert_eq!(registered.as_str(), "app://host/a.js");
        let Some(Registered::ModuleBytecode(found)) = registry.get(&url("app://host/a.js")) else {
            panic!("the module bytecode is registered");
        };
        assert_eq!(found, Module("compiled"));
    }

    #[test]
    fn module_bytecode_replaces_and_is_replaced_by_other_registrations() {
        let registrar = Registrar::new(Arc::new(Registry::<Sheet, Module>::default()));
        registrar
            .register("app://host/a.js", b"text".as_slice(), None)
            .expect("a valid URL");
        registrar
            .register_module_bytecode("app://host/a.js", Module("compiled"))
            .expect("a valid URL");
        assert!(matches!(
            registrar.registry.get(&url("app://host/a.js")),
            Some(Registered::ModuleBytecode(_))
        ));
        registrar
            .register_style_sheet("app://host/a.js", Arc::new(Sheet))
            .expect("a valid URL");
        assert!(matches!(
            registrar.registry.get(&url("app://host/a.js")),
            Some(Registered::StyleSheet(_))
        ));
        assert_eq!(registrar.registry.len(), 1);
        assert!(matches!(
            registrar.register_module_bytecode("not a url", Module("compiled")),
            Err(RegisterError::InvalidUrl { .. })
        ));
    }

    #[test]
    fn removing_and_clearing_forget_registrations() {
        let registry = Registry::<Sheet, Module>::default();
        for name in ["a", "b"] {
            registry.insert(
                &url(&format!("app://host/{name}")),
                Registered::Bytes {
                    bytes: Bytes::new(),
                    media_type: None,
                },
            );
        }
        assert!(registry.remove(&url("app://host/a")).is_some());
        assert!(!registry.contains(&url("app://host/a")));
        assert!(registry.contains(&url("app://host/b")));
        registry.clear();
        assert!(registry.is_empty());
    }

    #[test]
    fn a_url_that_does_not_parse_is_not_registered() {
        let registrar = Registrar::new(Arc::new(Registry::<Sheet, Module>::default()));
        assert!(matches!(
            registrar.register("not a url", Bytes::new(), None),
            Err(RegisterError::InvalidUrl { .. })
        ));
        assert!(registrar.registry.is_empty());
    }

    #[test]
    fn text_registrations_share_arc_str_and_borrow_bytes_without_copying() {
        let registry = Arc::new(Registry::<Sheet, Module>::default());
        let registrar = Registrar::new(Arc::clone(&registry));
        let source: Arc<str> = Arc::from("export default 42;");
        let registered = registrar
            .register_text(
                "APP://host/entry.js",
                Arc::clone(&source),
                Some("text/javascript; charset=utf-8"),
            )
            .expect("a valid URL");
        assert_eq!(registered.as_str(), "app://host/entry.js");

        let found = registry
            .get(&url("app://host/entry.js"))
            .expect("text is registered");
        let Registered::Text {
            ref text,
            ref media_type,
        } = found
        else {
            panic!("expected Registered::Text");
        };
        assert!(Arc::ptr_eq(text, &source));
        assert_eq!(
            media_type.as_ref().map(MediaType::essence),
            Some("text/javascript")
        );

        let (bytes, borrowed_media) = found.as_bytes().expect("text has raw UTF-8 bytes");
        assert_eq!(bytes.as_ptr(), source.as_ptr());
        assert_eq!(&bytes[..], source.as_bytes());
        assert_eq!(
            borrowed_media.as_ref().map(MediaType::essence),
            Some("text/javascript")
        );

        // Replacing with bytes and back works cleanly.
        registrar
            .register("app://host/entry.js", b"1".as_slice(), None)
            .expect("a valid URL");
        assert!(matches!(
            registry.get(&url("app://host/entry.js")),
            Some(Registered::Bytes { .. })
        ));
    }

    #[test]
    fn default_register_text_delegates_to_register_bytes() {
        struct BytesOnly(Registrar<Sheet, Module>);

        impl Register<Sheet, Module> for BytesOnly {
            fn register(
                &self,
                url: &str,
                bytes: Bytes,
                media_type: Option<&str>,
            ) -> Result<Url, RegisterError> {
                self.0.register(url, bytes, media_type)
            }

            fn register_style_sheet(
                &self,
                url: &str,
                sheet: Arc<Sheet>,
            ) -> Result<Url, RegisterError> {
                self.0.register_style_sheet(url, sheet)
            }

            fn register_module_bytecode(
                &self,
                url: &str,
                module: Module,
            ) -> Result<Url, RegisterError> {
                self.0.register_module_bytecode(url, module)
            }
        }

        let registry = Arc::new(Registry::<Sheet, Module>::default());
        let sink = BytesOnly(Registrar::new(Arc::clone(&registry)));
        let source: Arc<str> = Arc::from("console.log('ok');");
        sink.register_text(
            "app://host/fallback.js",
            Arc::clone(&source),
            Some("text/javascript"),
        )
        .expect("a valid URL");
        let Some(Registered::Bytes { bytes, media_type }) =
            registry.get(&url("app://host/fallback.js"))
        else {
            panic!("default register_text delegates to register");
        };
        assert_eq!(bytes.as_ptr(), source.as_ptr());
        assert_eq!(
            media_type.as_ref().map(MediaType::essence),
            Some("text/javascript")
        );
    }
}
