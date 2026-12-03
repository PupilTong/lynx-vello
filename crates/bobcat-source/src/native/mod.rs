//! Native-to-web conversion for Lynx **source-based external bundles**.
//!
//! Lynx native cards and production external bundles may contain `QuickJS`
//! bytecode. The web `SDRA WROF` format, however, requires JavaScript source.
//! Conversion is therefore deliberately limited to flexible native external
//! bundles whose custom sections still contain source text. Any executable root Lepus,
//! Lepus-chunk, `JS_BYTECODE`, or `JsBytecode` custom section returns
//! [`ConvertError::CodeCacheBundle`] before an output bundle is produced.
//!
//! A container a script decoder is given (`crate::BundleDecoder`) reads such
//! sections through `decode_container` instead, which hands each payload, as
//! the container stores it, to that decoder. This conversion and [`decode`]
//! keep refusing them: the web format needs source.
//!
//! # Example
//!
//! ```no_run
//! let native = std::fs::read("library.lynx.bundle").unwrap();
//! let web = bobcat_source::native::convert(&native).unwrap();
//! std::fs::write("library.web.bundle", web).unwrap();
//! ```

pub(crate) mod decode;
mod encode;
mod error;
mod reader;
pub(crate) mod style;
mod tokenize;

pub use error::ConvertError;

pub fn convert(native_bundle: &[u8]) -> Result<Vec<u8>, ConvertError> {
    let native = decode(native_bundle)?;
    encode::encode(native)
}

pub fn decode(bytes: &[u8]) -> Result<crate::web::WebTemplate, ConvertError> {
    decode::decode(bytes)
}

pub(crate) fn decode_container(
    bytes: &[u8],
) -> Result<(crate::web::WebTemplate, Vec<decode::EncodedSection<'_>>), ConvertError> {
    decode::decode_container(bytes)
}
