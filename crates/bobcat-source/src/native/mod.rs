//! Native-to-web conversion for Lynx **source-based external bundles**.
//!
//! Lynx native cards and production external bundles may contain `QuickJS`
//! bytecode. The web `SDRA WROF` format, however, requires JavaScript source.
//! Conversion is therefore deliberately limited to native external bundles
//! whose custom sections still contain source text; a bundle with executable
//! bytecode is refused before an output bundle is produced.

mod decode;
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
