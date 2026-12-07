//! The engine's own regular expression compiler, for a writer of bytecode
//! outside the engine (`bytecode-abi` feature): the bytes `JS_CompileRegExp`
//! gives a `RegExp` with that pattern and those flags, from a realm with only
//! the basic objects on a runtime of its own, on the thread that made it.

use std::ptr::NonNull;

use super::{Context, Error, ErrorKind, ErrorPhase, Runtime, capture_exception_with_syntax, ffi};

#[derive(Debug)]
pub struct RegExpCompiler {
    context: Context,
    _runtime: Runtime,
}

impl RegExpCompiler {
    pub fn new() -> Result<Self, Error> {
        let runtime = Runtime::new()?;
        let context = runtime.create_bare_context()?;
        Ok(Self {
            context,
            _runtime: runtime,
        })
    }

    pub fn compile(&self, pattern: &[u16], flags: &str) -> Result<Vec<u8>, Error> {
        self.context.compile_regexp_bytecode(pattern, flags)
    }
}

impl Runtime {
    pub(crate) fn create_bare_context(&self) -> Result<Context, Error> {
        self.inner.reclaim();
        // SAFETY: the runtime is live for the call; the shim answers a new
        // context it owns, or NULL.
        let raw = NonNull::new(unsafe { ffi::qjs_context_new_bare(self.inner.rt().as_ptr()) })
            .ok_or_else(|| {
                Error::bridge(
                    ErrorKind::OutOfMemory,
                    ErrorPhase::CreateContext,
                    "QuickJS could not allocate a context",
                )
            })?;
        Ok(Context::adopt(raw, &self.inner))
    }
}

impl Context {
    pub(crate) fn compile_regexp_bytecode(
        &self,
        pattern: &[u16],
        flags: &str,
    ) -> Result<Vec<u8>, Error> {
        self.reclaim();
        let mut length = 0usize;
        let context = self.ctx();
        // SAFETY: both inputs live through the call, which copies them into
        // engine strings; the bytes come back `js_malloc`'d and are copied
        // out and freed below, in this same call.
        let bytes = unsafe {
            ffi::qjs_context_compile_regexp(
                context.as_ptr(),
                pattern.as_ptr(),
                pattern.len(),
                flags.as_ptr().cast(),
                flags.len(),
                &raw mut length,
            )
        };
        let Some(bytes) = NonNull::new(bytes) else {
            return Err(capture_exception_with_syntax(
                context,
                ErrorPhase::ConstructValue,
                true,
            ));
        };
        // SAFETY: `length` bytes were written at `bytes`, which nothing else
        // holds.
        let compiled = unsafe { std::slice::from_raw_parts(bytes.as_ptr(), length) }.to_vec();
        // SAFETY: the bytes are the ones the compile above returned, freed
        // once.
        unsafe { ffi::qjs_bytecode_free(context.as_ptr(), bytes.as_ptr()) };
        Ok(compiled)
    }
}
