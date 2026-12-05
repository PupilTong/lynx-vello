//! `vant` — the resource policy every Bobcat embedder shares: the cache
//! policy vocabulary, the in-memory bitmap tier, RFC 9111 freshness, MIME
//! sniffing and preprocessing, image header probing, `data:` URLs, image
//! sizing decisions, the HTTP byte tier ([`ByteCache`](byte_cache::ByteCache))
//! over a [`Store`], the derived-artifact tier ([`artifact`]: what an engine
//! derives from a source text, such as a compiled script, shared in-process
//! and persisted over a [`Store`] or an [`AsyncStore`]), the registry of
//! contents the embedder already holds and the vocabulary registrations are
//! written through ([`registry`]), and the resource error vocabulary. It
//! sits below `terminus` and names no DOM, style, runtime or platform type.
//! What it asks of the embedder is five capabilities — a transport
//! ([`Fetch`], with an optional streaming GET), persistent bytes ([`Store`],
//! and for the artifact tier optionally [`AsyncStore`]), platform pixels
//! ([`ImageDecoder`]), a video player ([`media::Media`]) and WebSocket
//! connections ([`Sockets`]) — bundled as one [`Platform`]; their
//! implementations live with the embedder (`docs/resource-cache-design.md`).
//! It also holds the IO-free `EventSource` processing model
//! ([`event_stream`]).

#![warn(clippy::undocumented_unsafe_blocks)]

pub mod artifact;
pub mod byte_cache;
pub mod data_url;
pub mod error;
pub mod event_stream;
pub mod http;
pub mod image;
pub mod image_header;
pub mod media;
pub mod memory;
pub mod mime;
pub mod platform;
pub mod preprocess;
pub mod registry;
pub mod socket;
#[cfg(test)]
pub(crate) mod test_store;

pub use platform::{
    ArtifactStore, AsyncStore, ByteStream, Estimate, Fetch, ImageDecoder, MaybeSend, Meta, NoStore,
    NoStream, Parts, PartsOf, Platform, Request, Response, ResponseHead, Store, StoreError,
    Threaded, Tier, Volatility,
};
pub use socket::{
    CloseError, NoSockets, Socket, SocketClose, SocketMessage, SocketRequest, SocketRequestError,
    SocketSink, Sockets, validate_close,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CachePolicy {
    #[default]
    Default,
    NoStore,
    Reload,
    NoCache,
    ForceCache,
    OnlyIfCached,
}
