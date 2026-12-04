//! Module bytecode an embedder vouches for: framed bytes of this engine
//! build's format that a realm reads wherever it reads module text.

use std::fmt;
use std::sync::Arc;

use super::{BYTECODE_FRAME_HEADER, Context, Error, ErrorKind, ErrorPhase, check_frame};

#[derive(Clone, PartialEq, Eq, Hash)]
pub struct ModuleBytecode(Arc<[u8]>);

impl fmt::Debug for ModuleBytecode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ModuleBytecode")
            .field("length", &self.0.len())
            .finish()
    }
}

impl ModuleBytecode {
    /// # Safety
    ///
    /// The payload inside the frame must be one module in this build's
    /// bytecode format, as `JS_WriteObject` with `JS_WRITE_OBJ_BYTECODE`
    /// writes it, structurally valid in every respect `JS_ReadObject`
    /// trusts, and its functions must be ones the interpreter can run
    /// without a memory error. The stack size each function records is
    /// excepted: the read computes it from the instructions. Bytes this
    /// build's compiler wrote, framed by [`frame_bytecode`](super::frame_bytecode)
    /// or by [`Context::compile_module_framed`], satisfy this. The frame is
    /// checked: bytes of another engine build or of the wrong length are an
    /// error, not a breach of this contract.
    pub unsafe fn from_framed(framed: impl Into<Arc<[u8]>>) -> Result<Self, Error> {
        let framed = framed.into();
        check_frame(&framed).map_err(|reason| {
            Error::bridge(ErrorKind::InvalidInput, ErrorPhase::RegisterModule, reason)
        })?;
        Ok(Self(framed))
    }

    pub fn compile(context: &Context, name: &str, source: &str) -> Result<Self, Error> {
        context
            .compile_module_framed(name, source)
            .map(|framed| Self(framed.into()))
    }

    #[must_use]
    pub fn framed(&self) -> &[u8] {
        &self.0
    }

    pub(super) fn payload(&self) -> &[u8] {
        &self.0[BYTECODE_FRAME_HEADER..]
    }
}
