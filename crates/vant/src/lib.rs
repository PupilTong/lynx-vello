//! `vant` — the resource policy every Bobcat embedder shares: cache tiers,
//! RFC 9111 freshness, MIME sniffing and preprocessing, image sizing, the
//! registry of contents the embedder already holds, and the resource error
//! vocabulary.
//!
//! It sits below `terminus` and names no DOM, style, runtime or platform
//! type. What it asks of the embedder is a set of capabilities bundled as
//! one [`Platform`]; their implementations live with the embedder
//! (`docs/resource-cache-design.md`).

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
