//! The browser's [`Platform`]: what `bobcat-resources` is built over in the
//! Render Worker.
//!
//! The Render Worker's own `fetch` HTTP cache is the only byte tier. The code
//! cache's store is a [`CacheStore`] over the web Cache API, so compiled
//! scripts outlive the page and are shared by every tab of the origin.
//!
//! Building the platform never fails: a store that cannot be opened, or a
//! decoder that cannot be reached, is left out and described in the notes
//! [`BrowserPlatform::new`] returns, which the resource system reports
//! through `Resources::take_notes`.

mod cache;
mod decode;
mod fetch;
mod frame;
mod media;
mod socket;

pub use cache::CacheStore;
pub use decode::BrowserDecoder;
pub use fetch::{BrowserFetch, BrowserStream};
pub use frame::BrowserFrame;
pub use media::{BrowserMedia, BrowserPlayer, deliver_media_event, deliver_media_frame};
pub use socket::{BrowserSocket, BrowserSockets};
use vant::{ArtifactStore, NoStore, Parts, Platform, Tier};

#[derive(Clone, Debug)]
pub struct CodeCacheConfig {
    pub cache_name: String,
    pub budget_bytes: u64,
}

impl Default for CodeCacheConfig {
    fn default() -> Self {
        Self {
            cache_name: "bobcat-code-cache".to_owned(),
            budget_bytes: 32 << 20,
        }
    }
}

#[derive(Debug)]
pub struct BrowserPlatform {
    fetch: BrowserFetch,
    decoder: BrowserDecoder,
    media: BrowserMedia,
    artifacts: Option<Tier<CacheStore>>,
}

impl BrowserPlatform {
    pub async fn new(
        code_cache: Option<CodeCacheConfig>,
        media: BrowserMedia,
    ) -> (Self, Vec<String>) {
        let mut notes = Vec::new();
        let decoder = BrowserDecoder::new();
        if let Err(error) = vant::ImageDecoder::available(&decoder) {
            notes.push(format!("images will not decode: {error}"));
        }
        let artifacts = match code_cache {
            Some(config) => match CacheStore::open(&config.cache_name).await {
                Ok(store) => Some(Tier {
                    store,
                    budget: config.budget_bytes,
                }),
                Err(error) => {
                    notes.push(format!("the code cache will not persist: {error}"));
                    None
                }
            },
            None => None,
        };
        let platform = Self {
            fetch: BrowserFetch,
            decoder,
            media,
            artifacts,
        };
        (platform, notes)
    }
}

impl Platform for BrowserPlatform {
    type Fetch = BrowserFetch;
    type Store = NoStore;
    type AsyncStore = CacheStore;
    type Decoder = BrowserDecoder;
    type Media = BrowserMedia;
    type Sockets = BrowserSockets;

    fn into_parts(
        self,
    ) -> Parts<BrowserFetch, NoStore, CacheStore, BrowserDecoder, BrowserMedia, BrowserSockets>
    {
        Parts {
            fetch: self.fetch,
            decoder: self.decoder,
            media: self.media,
            sockets: BrowserSockets,
            bytes: None,
            artifacts: self.artifacts.map(|tier| Tier {
                store: ArtifactStore::Async(tier.store),
                budget: tier.budget,
            }),
        }
    }
}
