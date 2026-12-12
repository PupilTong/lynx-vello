//! A small, safe Rust boundary around the repository's pinned `QuickJS` source.
//!
//! The two `QuickJS` objects are the two types here: a [`Runtime`] (heap, atom
//! table, job queue, limits) and a [`Context`] (one realm on it). Realms share
//! everything the runtime owns and nothing else: a [`Value`] never crosses
//! between them. URL normalization and IO for module loading remain the
//! caller's policy.
//!
//! Every C heap allocation compiled into this bridge is routed through Rust's
//! global allocator, and both native and Wasm compile against the same narrow
//! standard-library declaration facade; unsupported `FILE` diagnostics are
//! removed instead of becoming a host ABI. A runtime deliberately omits
//! JavaScript shared-memory primitives (`Atomics` and `SharedArrayBuffer`).
//!
//! The `ShadowRealm` callable boundary is entirely in the engine; JavaScript
//! holds a child realm only through a token that a released realm turns into
//! a `TypeError`.
//!
//! The host-function boundary carries primitives plus opaque structured
//! clones: anything else is serialized by `QuickJS` itself into a
//! [`StructuredClone`], which the host can hold, move between threads and hand
//! back, but never look inside. A clone is a copy the realm made, not a handle
//! on anything in it, and a value the serializer refuses throws in the realm at
//! the call rather than reaching the host at all.

#[allow(
    unsafe_code,
    reason = "this private module implements the allocator ABI used by the C translation units"
)]
mod allocator;
#[cfg(feature = "bytecode-abi")]
#[allow(
    unsafe_code,
    reason = "this module reads the engine's bytecode tables through the C ABI"
)]
pub mod bytecode_abi;
mod ffi;
#[allow(
    unsafe_code,
    reason = "this private module exports the Rust standard-library ABI used by the C translation units"
)]
mod platform_stdlib;
#[allow(
    unsafe_code,
    reason = "this private module exports the C ABI used by QuickJS's time hooks"
)]
mod platform_time;

#[allow(
    unsafe_code,
    reason = "this private implementation module contains the audited QuickJS FFI call sites"
)]
mod implementation {
    use std::cell::{Cell, RefCell};
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::marker::PhantomData;
    use std::mem::MaybeUninit;
    use std::num::TryFromIntError;
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::ptr::{self, NonNull};
    use std::rc::Rc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, OnceLock};
    use std::time::Duration;
    #[cfg(not(target_arch = "wasm32"))]
    use std::time::Instant;
    use std::{fmt, mem};

    use smallvec::SmallVec;
    #[cfg(target_arch = "wasm32")]
    use web_time::Instant;

    use super::ffi;

    #[cfg(feature = "devtools")]
    pub(crate) mod devtools;
    mod module_bytecode;
    #[cfg(feature = "bytecode-abi")]
    mod regexp_compiler;

    pub use module_bytecode::ModuleBytecode;
    #[cfg(feature = "bytecode-abi")]
    pub use regexp_compiler::RegExpCompiler;

    const HOST_INLINE_ARGS: usize = 8;

    const CALL_INLINE_ARGS: usize = 32;

    const MAX_TRANSFER_MESSAGE_INDEX: u32 = 253;

    const MAX_RETAINED_RETURN_BYTES: usize = 64 * 1024;

    #[cfg(target_pointer_width = "64")]
    const _: () =
        assert!(mem::size_of::<HostArgument<'static>>() == 24 && mem::size_of::<HostValue>() == 32);

    const JS_ATOM_NULL: u32 = 0;

    const JS_EVAL_TYPE_GLOBAL: i32 = 0;
    const JS_EVAL_TYPE_MODULE: i32 = 1;
    const JS_STRIP_SOURCE: c_int = 1;
    const JS_EVAL_FLAG_STRICT: i32 = 1 << 3;
    const JS_EVAL_FLAG_BACKTRACE_BARRIER: i32 = 1 << 6;
    const JS_EVAL_FLAG_ASYNC: i32 = 1 << 7;
    const QJS_EVAL_FAILURE_COMPILE: i32 = 1;
    const QJS_PROMISE_PENDING: i32 = 0;
    const QJS_PROMISE_FULFILLED: i32 = 1;
    const QJS_PROMISE_REJECTED: i32 = 2;

    static CLASS_IDS: OnceLock<[u32; 3]> = OnceLock::new();

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct RuntimeOptions {
        pub memory_limit: Option<usize>,
        pub max_stack_size: Option<usize>,
        pub execution_timeout: Option<Duration>,
        pub strip_source: bool,
        pub gc_threshold: Option<usize>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct EvalSource<'a> {
        pub text: &'a str,
        pub name: Option<&'a str>,
        pub line_offset: u32,
    }

    impl<'a> EvalSource<'a> {
        #[must_use]
        pub const fn new(text: &'a str) -> Self {
            Self {
                text,
                name: None,
                line_offset: 0,
            }
        }
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    #[allow(
        clippy::struct_excessive_bools,
        reason = "these independent flags map directly to QuickJS evaluation flags"
    )]
    pub struct EvalOptions {
        pub source_type: SourceType,
        pub strict: bool,
        pub backtrace_barrier: bool,
        pub top_level_await: bool,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum SourceType {
        #[default]
        Script,
        Module,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    #[non_exhaustive]
    pub enum ValueKind {
        Undefined,
        Null,
        Boolean,
        Number,
        BigInt,
        String,
        Symbol,
        Function,
        Object,
        Other,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    #[non_exhaustive]
    pub enum ErrorPhase {
        CreateRuntime,
        CreateContext,
        RegisterModule,
        ConstructValue,
        Evaluate,
        Call,
        ConvertValue,
        PendingJob,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    #[non_exhaustive]
    pub enum ErrorKind {
        Syntax,
        Exception,
        OutOfMemory,
        InvalidInput,
        WrongRealm,
        NotCallable,
        TypeMismatch,
        TooManyArguments,
        Interrupted,
        ExecutionTimeout,
        Engine,
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct SourceLocation {
        pub source: Option<String>,
        pub line: Option<u32>,
        pub column: Option<u32>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Error {
        pub kind: ErrorKind,
        pub phase: ErrorPhase,
        pub name: Option<String>,
        pub message: String,
        pub stack: Option<String>,
        pub location: Option<SourceLocation>,
    }

    impl fmt::Display for Error {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            write!(
                formatter,
                "{:?} during {:?}: {}",
                self.kind, self.phase, self.message
            )
        }
    }

    impl std::error::Error for Error {}

    impl Error {
        fn bridge(kind: ErrorKind, phase: ErrorPhase, message: impl Into<String>) -> Self {
            Self {
                kind,
                phase,
                name: None,
                message: message.into(),
                stack: None,
                location: None,
            }
        }
    }

    const INTERRUPT_REQUESTED: u64 = 1;
    const MAX_INTERRUPT_GENERATION: u64 = u64::MAX >> 1;

    #[derive(Debug)]
    struct InterruptShared {
        active: AtomicU64,
    }

    #[derive(Clone, Debug)]
    pub struct InterruptHandle {
        shared: Arc<InterruptShared>,
    }

    impl InterruptHandle {
        #[must_use]
        pub fn request_interrupt_if_running(&self) -> bool {
            let active = self.shared.active.load(Ordering::Acquire);
            if active == 0 {
                return false;
            }
            if active & INTERRUPT_REQUESTED != 0 {
                return true;
            }

            match self.shared.active.compare_exchange(
                active,
                active | INTERRUPT_REQUESTED,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => true,
                Err(observed) => observed == active | INTERRUPT_REQUESTED,
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum InterruptReason {
        HostRequest,
        Deadline,
        HandlerFailure,
    }

    struct InterruptState {
        shared: Arc<InterruptShared>,
        timeout: Option<Duration>,
        next_generation: Cell<u64>,
        active_token: Cell<u64>,
        depth: Cell<u32>,
        deadline: Cell<Option<Instant>>,
        reason: Cell<Option<InterruptReason>>,
    }

    fn deadline_from_timeout(
        timeout: Option<Duration>,
        now: impl FnOnce() -> Instant,
    ) -> Option<Instant> {
        timeout.map(|timeout| {
            let now = now();
            now.checked_add(timeout).unwrap_or(now)
        })
    }

    impl InterruptState {
        fn new(timeout: Option<Duration>) -> Self {
            Self {
                shared: Arc::new(InterruptShared {
                    active: AtomicU64::new(0),
                }),
                timeout,
                next_generation: Cell::new(0),
                active_token: Cell::new(0),
                depth: Cell::new(0),
                deadline: Cell::new(None),
                reason: Cell::new(None),
            }
        }

        fn begin(self: &Rc<Self>) -> ExecutionGuard {
            let depth = self.depth.get();
            self.depth.set(depth + 1);
            if depth > 0 {
                return ExecutionGuard {
                    state: Rc::clone(self),
                    armed: true,
                };
            }
            let mut generation = self.next_generation.get() + 1;
            if generation > MAX_INTERRUPT_GENERATION {
                generation = 1;
            }
            self.next_generation.set(generation);
            let token = generation << 1;
            let deadline = deadline_from_timeout(self.timeout, Instant::now);

            self.reason.set(None);
            self.deadline.set(deadline);
            self.active_token.set(token);
            self.shared.active.store(token, Ordering::Release);
            ExecutionGuard {
                state: Rc::clone(self),
                armed: true,
            }
        }

        fn poll(&self) -> bool {
            let token = self.active_token.get();
            if token == 0 {
                return false;
            }
            if self.reason.get().is_some() {
                return true;
            }
            let active = self.shared.active.load(Ordering::Acquire);
            if active == token | INTERRUPT_REQUESTED {
                self.reason.set(Some(InterruptReason::HostRequest));
                return true;
            }
            if active != token {
                return false;
            }
            if self
                .deadline
                .get()
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                self.reason.set(Some(InterruptReason::Deadline));
                return true;
            }
            false
        }
    }

    struct ExecutionGuard {
        state: Rc<InterruptState>,
        armed: bool,
    }

    impl ExecutionGuard {
        fn finish<T>(mut self, result: Result<T, Error>, phase: ErrorPhase) -> Result<T, Error> {
            let reason = self.state.reason.get();
            self.disarm();
            reason.map_or(result, |reason| Err(interrupt_error(reason, phase)))
        }

        fn disarm(&mut self) {
            if !self.armed {
                return;
            }
            self.armed = false;
            let depth = self.state.depth.get() - 1;
            self.state.depth.set(depth);
            if depth > 0 {
                return;
            }
            let token = self.state.active_token.get();
            let active = self.state.shared.active.swap(0, Ordering::AcqRel);
            debug_assert!(
                active == token || active == token | INTERRUPT_REQUESTED,
                "interrupt generation changed during one synchronous execution"
            );
            self.state.active_token.set(0);
            self.state.deadline.set(None);
            self.state.reason.set(None);
        }
    }

    impl Drop for ExecutionGuard {
        fn drop(&mut self) {
            self.disarm();
        }
    }

    unsafe extern "C" fn interrupt_callback(opaque: *mut c_void) -> i32 {
        let state = unsafe { &*opaque.cast::<InterruptState>() };
        if let Ok(interrupted) = catch_unwind(AssertUnwindSafe(|| state.poll())) {
            i32::from(interrupted)
        } else {
            state.reason.set(Some(InterruptReason::HandlerFailure));
            1
        }
    }

    fn raw_to_utf16(
        context: *mut ffi::QjsContext,
        raw: *mut ffi::QjsValue,
    ) -> Result<Vec<u16>, Error> {
        let mut bytes = ptr::null();
        let mut length = 0usize;
        let status =
            unsafe { ffi::qjs_value_to_cesu8(context, raw, &raw mut bytes, &raw mut length) };
        if status != 0 || bytes.is_null() {
            unsafe { ffi::qjs_discard_exception(context) };
            return Err(Error::bridge(
                ErrorKind::Engine,
                ErrorPhase::ConvertValue,
                "QuickJS could not convert the value to CESU-8",
            ));
        }
        let encoded = unsafe { std::slice::from_raw_parts(bytes, length) };
        let decoded = decode_cesu8(encoded);
        unsafe { ffi::qjs_cesu8_free(context, bytes) };
        decoded
            .map_err(|message| Error::bridge(ErrorKind::Engine, ErrorPhase::ConvertValue, message))
    }

    fn host_module_names(
        module_name: &str,
        export_name: &str,
    ) -> Result<(CString, CString), Error> {
        let named = |name: &str, what: &str| {
            if name.is_empty() {
                return Err(Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::RegisterModule,
                    format!("{what} is empty"),
                ));
            }
            CString::new(name).map_err(|_| {
                Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::RegisterModule,
                    format!("{what} contains a NUL byte"),
                )
            })
        };
        Ok((
            named(module_name, "module name")?,
            named(export_name, "module export name")?,
        ))
    }

    fn host_module_status(status: c_int) -> Result<(), Error> {
        let (kind, message) = match status {
            0 => return Ok(()),
            -1 => (
                ErrorKind::OutOfMemory,
                "QuickJS could not retain the native module export",
            ),
            -2 => (
                ErrorKind::InvalidInput,
                "module name is already registered as a source module",
            ),
            -3 => (
                ErrorKind::InvalidInput,
                "native module export name is already registered",
            ),
            -4 => (ErrorKind::InvalidInput, "native module was already loaded"),
            -6 => (
                ErrorKind::InvalidInput,
                "a synchronous loader is already registered",
            ),
            _ => (
                ErrorKind::Engine,
                "QuickJS returned an unknown native-module registration status",
            ),
        };
        Err(Error::bridge(kind, ErrorPhase::RegisterModule, message))
    }

    fn property_name(name: &str) -> Result<CString, Error> {
        CString::new(name).map_err(|_| {
            Error::bridge(
                ErrorKind::InvalidInput,
                ErrorPhase::ConstructValue,
                "property name contains a NUL byte",
            )
        })
    }

    fn read_host_arguments<'a>(
        count: usize,
        arguments: *const ffi::QjsHostArg,
    ) -> Result<SmallVec<[HostArgument<'a>; HOST_INLINE_ARGS]>, HostFunctionError> {
        if count == 0 || arguments.is_null() {
            return Ok(SmallVec::new());
        }
        let raw: &'a [ffi::QjsHostArg] = unsafe { std::slice::from_raw_parts(arguments, count) };
        raw.iter().map(read_host_argument).collect()
    }

    fn read_host_argument(
        argument: &ffi::QjsHostArg,
    ) -> Result<HostArgument<'_>, HostFunctionError> {
        match argument.kind {
            ffi::HOST_ARG_UNDEFINED => Ok(HostArgument::Undefined),
            ffi::HOST_ARG_NULL => Ok(HostArgument::Null),
            ffi::HOST_ARG_BOOLEAN => Ok(HostArgument::Boolean(argument.number != 0.0)),
            ffi::HOST_ARG_NUMBER => Ok(HostArgument::Number(argument.number)),
            ffi::HOST_ARG_STRING => {
                let bytes = unsafe { std::slice::from_raw_parts(argument.text, argument.text_len) };
                std::str::from_utf8(bytes)
                    .map(HostArgument::String)
                    .map_err(|_| {
                        HostFunctionError::new(
                            "an ill-formed UTF-16 string cannot cross the host-function boundary",
                        )
                    })
            }
            ffi::HOST_ARG_STRUCTURED => {
                let bytes = unsafe { std::slice::from_raw_parts(argument.text, argument.text_len) };
                Ok(HostArgument::Structured(StructuredBytes::from_bytes(bytes)))
            }
            ffi::HOST_ARG_TRANSFERRED => {
                let bytes = unsafe { std::slice::from_raw_parts(argument.text, argument.text_len) };
                #[expect(
                    clippy::cast_possible_truncation,
                    clippy::cast_sign_loss,
                    reason = "the shim writes a nonnegative `int` count"
                )]
                let slots = argument.number as u32;
                TransferredBytes::new(bytes, slots)
                    .map(HostArgument::Transferred)
                    .ok_or_else(|| HostFunctionError::new("a transferred clone is too large"))
            }
            ffi::HOST_ARG_BYTES => Ok(HostArgument::Bytes(if argument.text_len == 0 {
                &[]
            } else {
                // SAFETY: for regular/reentrant/transfer host functions, `text`
                // points into a `js_malloc` copy owned by the C trampoline for
                // the dispatch; for leaf host functions (`HostSlot::Leaf`),
                // `text` borrows QuickJS's `JSArrayBuffer->data` directly,
                // resolved in Pass 2 after all JS-touching argument checks and
                // guarded by `HostTable::in_leaf_host_call` against any
                // re-entry that could detach or reallocate the buffer.
                unsafe { std::slice::from_raw_parts(argument.text, argument.text_len) }
            })),
            _ => Err(HostFunctionError::new(
                "host functions accept undefined, null, Boolean, Number, String, \
                 ArrayBuffer, and structured-cloneable arguments only",
            )),
        }
    }

    unsafe extern "C" fn host_release(opaque: *mut c_void, handler: *mut c_void) {
        // SAFETY: `opaque` is `&*RuntimeInner::hosts`, valid for the runtime's life.
        let table = unsafe { &*opaque.cast::<HostTable>() };
        let _ = catch_unwind(AssertUnwindSafe(|| {
            table.note_released(handler.cast::<HostSlot>());
        }));
    }

    unsafe extern "C" fn host_dispatch(
        opaque: *mut c_void,
        #[cfg_attr(not(feature = "devtools"), expect(unused_variables))]
        context: *mut ffi::QjsContext,
        handler: *mut c_void,
        argument_count: usize,
        arguments: *const ffi::QjsHostArg,
        result: *mut ffi::QjsHostResult,
    ) -> i32 {
        // SAFETY: `opaque` is `&*RuntimeInner::hosts` and `handler` is the live
        // `HostSlot` owned by the JS function's `QjsHostOwner`.
        let table = unsafe { &*opaque.cast::<HostTable>() };
        let slot = unsafe { &*handler.cast::<HostSlot>() };
        table.trim_return_bytes();

        let called = catch_unwind(AssertUnwindSafe(|| match slot {
            HostSlot::Exclusive(handler) => {
                let values = read_host_arguments(argument_count, arguments)?;
                let Ok(mut handler) = handler.try_borrow_mut() else {
                    return Err(HostFunctionError::new(
                        "this host function cannot be called while it is already running",
                    ));
                };
                handler(&values)
            }
            HostSlot::Leaf(handler) => {
                let _leaf_guard = table.enter_leaf();
                let values = read_host_arguments(argument_count, arguments)?;
                let Ok(mut handler) = handler.try_borrow_mut() else {
                    return Err(HostFunctionError::new(
                        "this host function cannot be called while it is already running",
                    ));
                };
                handler(&values)
            }
            HostSlot::Reentrant(handler) => {
                handler(&read_host_arguments(argument_count, arguments)?)
            }
            #[cfg(feature = "devtools")]
            HostSlot::Values(slot) => slot.dispatch(context, argument_count, arguments),
        }));

        match called {
            Ok(Ok(value)) => {
                // SAFETY: `result` is the caller's out-parameter for this call.
                table.write_result(value, unsafe { &mut *result });
                0
            }
            Ok(Err(error)) => {
                // SAFETY: `result` is the caller's out-parameter for this call.
                table.write_failure(&error.message, unsafe { &mut *result });
                1
            }
            Err(_) => {
                // SAFETY: `result` is the caller's out-parameter for this call.
                table.write_failure("the host function panicked", unsafe { &mut *result });
                1
            }
        }
    }

    fn interrupt_error(reason: InterruptReason, phase: ErrorPhase) -> Error {
        match reason {
            InterruptReason::HostRequest => Error::bridge(
                ErrorKind::Interrupted,
                phase,
                "QuickJS execution was interrupted by the host",
            ),
            InterruptReason::Deadline => Error::bridge(
                ErrorKind::ExecutionTimeout,
                phase,
                "QuickJS execution exceeded its configured timeout",
            ),
            InterruptReason::HandlerFailure => {
                Error::bridge(ErrorKind::Engine, phase, "QuickJS interrupt handler failed")
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct StructuredClone {
        bytes: Vec<u8>,
    }

    #[derive(Debug, PartialEq, Eq)]
    #[repr(transparent)]
    pub struct StructuredBytes {
        bytes: [u8],
    }

    impl StructuredBytes {
        fn from_bytes(bytes: &[u8]) -> &Self {
            // SAFETY: `Self` is `repr(transparent)` over `[u8]`, so the two
            // references share one layout and one length.
            unsafe { &*(ptr::from_ref(bytes) as *const Self) }
        }
    }

    impl ToOwned for StructuredBytes {
        type Owned = StructuredClone;

        fn to_owned(&self) -> StructuredClone {
            StructuredClone {
                bytes: self.bytes.to_vec(),
            }
        }
    }

    impl std::borrow::Borrow<StructuredBytes> for StructuredClone {
        fn borrow(&self) -> &StructuredBytes {
            self
        }
    }

    impl std::ops::Deref for StructuredClone {
        type Target = StructuredBytes;

        fn deref(&self) -> &StructuredBytes {
            StructuredBytes::from_bytes(&self.bytes)
        }
    }

    #[derive(Clone, Copy)]
    pub struct TransferredBytes<'a> {
        start: NonNull<u8>,
        length: u32,
        slots: u32,
        borrowed: PhantomData<&'a [u8]>,
    }

    // SAFETY: a `TransferredBytes` is a `&[u8]` and a count, and lends the
    // bytes only as `&[u8]`, which is `Send` and `Sync`.
    unsafe impl Send for TransferredBytes<'_> {}
    // SAFETY: as above.
    unsafe impl Sync for TransferredBytes<'_> {}

    impl<'a> TransferredBytes<'a> {
        fn new(bytes: &'a [u8], slots: u32) -> Option<Self> {
            Some(Self {
                start: NonNull::from(bytes).cast(),
                length: u32::try_from(bytes.len()).ok()?,
                slots,
                borrowed: PhantomData,
            })
        }

        fn bytes(self) -> &'a [u8] {
            // SAFETY: `start` and `length` are the slice `new` was lent for
            // `'a`.
            unsafe { std::slice::from_raw_parts(self.start.as_ptr(), self.length as usize) }
        }

        #[must_use]
        pub const fn slots(&self) -> usize {
            self.slots as usize
        }

        #[must_use]
        pub fn to_owned(self) -> TransferredClone {
            TransferredClone {
                bytes: Box::from(self.bytes()),
                slots: self.slots,
            }
        }
    }

    impl fmt::Debug for TransferredBytes<'_> {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("TransferredBytes")
                .field("length", &self.length)
                .field("slots", &self.slots)
                .finish()
        }
    }

    impl PartialEq for TransferredBytes<'_> {
        fn eq(&self, other: &Self) -> bool {
            self.slots == other.slots && self.bytes() == other.bytes()
        }
    }

    impl Eq for TransferredBytes<'_> {}

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct TransferredClone {
        bytes: Box<[u8]>,
        slots: u32,
    }

    impl TransferredClone {
        #[must_use]
        pub const fn slots(&self) -> usize {
            self.slots as usize
        }

        #[must_use]
        pub fn as_bytes(&self) -> TransferredBytes<'_> {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "copied from a `TransferredBytes`, so at most `u32::MAX` bytes"
            )]
            let length = self.bytes.len() as u32;
            TransferredBytes {
                start: NonNull::from(&*self.bytes).cast(),
                length,
                slots: self.slots,
                borrowed: PhantomData,
            }
        }
    }

    pub struct Revival<'a> {
        raw: ffi::QjsRevival,
        descriptors: Vec<ffi::QjsHostArg>,
        message: TransferredBytes<'a>,
    }

    // SAFETY: the raw pointers in `raw` and `descriptors` name `message`'s
    // bytes, the buffer the `Revival` owns, and what the
    // `HostArgument`s it was made from borrow: all of it `Send` and `Sync`
    // data, which nothing reached through a `Revival` writes.
    unsafe impl Send for Revival<'_> {}
    // SAFETY: as above.
    unsafe impl Sync for Revival<'_> {}

    impl<'a> Revival<'a> {
        pub fn new(
            message: TransferredBytes<'a>,
            descriptors: &[HostArgument<'a>],
        ) -> Result<Self, Error> {
            if descriptors.len() != message.slots() {
                return Err(Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::Call,
                    "a transferred clone needs one descriptor per transfer slot",
                ));
            }
            if descriptors.iter().any(|descriptor| {
                matches!(
                    descriptor,
                    HostArgument::Transferred(_) | HostArgument::Revive(_)
                )
            }) {
                return Err(Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::Call,
                    "a transfer slot descriptor cannot itself be transferred",
                ));
            }
            let descriptors: Vec<ffi::QjsHostArg> = descriptors
                .iter()
                .map(|descriptor| descriptor.descriptor())
                .collect();
            let bytes = message.bytes();
            Ok(Self {
                raw: ffi::QjsRevival {
                    bytes: bytes.as_ptr(),
                    length: bytes.len(),
                    slots: message.slots(),
                    descriptors: descriptors.as_ptr(),
                },
                descriptors,
                message,
            })
        }

        #[must_use]
        pub const fn message(&self) -> TransferredBytes<'a> {
            self.message
        }
    }

    impl fmt::Debug for Revival<'_> {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("Revival")
                .field("slots", &self.descriptors.len())
                .finish_non_exhaustive()
        }
    }

    impl PartialEq for Revival<'_> {
        fn eq(&self, other: &Self) -> bool {
            ptr::eq(self, other)
        }
    }

    #[derive(Clone, Debug, PartialEq)]
    #[non_exhaustive]
    pub enum HostValue {
        Undefined,
        Null,
        Boolean(bool),
        Number(f64),
        String(String),
        Structured(StructuredClone),
        Bytes(Box<[u8]>),
        Transferred(TransferredClone),
    }

    impl HostValue {
        #[must_use]
        pub fn as_argument(&self) -> HostArgument<'_> {
            match self {
                Self::Undefined => HostArgument::Undefined,
                Self::Null => HostArgument::Null,
                Self::Boolean(value) => HostArgument::Boolean(*value),
                Self::Number(value) => HostArgument::Number(*value),
                Self::String(value) => HostArgument::String(value),
                Self::Structured(value) => HostArgument::Structured(value),
                Self::Bytes(value) => HostArgument::Bytes(value),
                Self::Transferred(value) => HostArgument::Transferred(value.as_bytes()),
            }
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq)]
    #[non_exhaustive]
    pub enum HostArgument<'a> {
        Undefined,
        Null,
        Boolean(bool),
        Number(f64),
        String(&'a str),
        Structured(&'a StructuredBytes),
        Bytes(&'a [u8]),
        Transferred(TransferredBytes<'a>),
        Revive(&'a Revival<'a>),
    }

    impl HostArgument<'_> {
        #[must_use]
        pub fn to_value(self) -> HostValue {
            match self {
                Self::Undefined => HostValue::Undefined,
                Self::Null => HostValue::Null,
                Self::Boolean(value) => HostValue::Boolean(value),
                Self::Number(value) => HostValue::Number(value),
                Self::String(value) => HostValue::String(value.to_owned()),
                Self::Structured(value) => HostValue::Structured(value.to_owned()),
                Self::Bytes(value) => HostValue::Bytes(Box::from(value)),
                Self::Transferred(value) => HostValue::Transferred(value.to_owned()),
                Self::Revive(value) => HostValue::Transferred(value.message().to_owned()),
            }
        }

        fn descriptor(self) -> ffi::QjsHostArg {
            let (kind, number, text, text_len) = match self {
                Self::Undefined => (ffi::HOST_ARG_UNDEFINED, 0.0, ptr::null(), 0),
                Self::Null => (ffi::HOST_ARG_NULL, 0.0, ptr::null(), 0),
                Self::Boolean(value) => (
                    ffi::HOST_ARG_BOOLEAN,
                    if value { 1.0 } else { 0.0 },
                    ptr::null(),
                    0,
                ),
                Self::Number(value) => (ffi::HOST_ARG_NUMBER, value, ptr::null(), 0),
                Self::String(value) => (ffi::HOST_ARG_STRING, 0.0, value.as_ptr(), value.len()),
                Self::Structured(value) => (
                    ffi::HOST_ARG_STRUCTURED,
                    0.0,
                    value.bytes.as_ptr(),
                    value.bytes.len(),
                ),
                Self::Bytes(value) => (ffi::HOST_ARG_BYTES, 0.0, value.as_ptr(), value.len()),
                Self::Transferred(value) => {
                    let bytes = value.bytes();
                    (
                        ffi::HOST_ARG_TRANSFERRED,
                        f64::from(value.slots),
                        bytes.as_ptr(),
                        bytes.len(),
                    )
                }
                Self::Revive(value) => (
                    ffi::HOST_ARG_REVIVE,
                    0.0,
                    ptr::from_ref(&value.raw).cast::<u8>(),
                    0,
                ),
            };
            ffi::QjsHostArg {
                kind,
                number,
                text,
                text_len,
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct HostFunctionError {
        pub message: String,
    }

    impl HostFunctionError {
        #[must_use]
        pub fn new(message: impl Into<String>) -> Self {
            Self {
                message: message.into(),
            }
        }
    }

    impl From<&str> for HostFunctionError {
        fn from(message: &str) -> Self {
            Self::new(message)
        }
    }

    impl From<String> for HostFunctionError {
        fn from(message: String) -> Self {
            Self::new(message)
        }
    }

    impl fmt::Display for HostFunctionError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str(&self.message)
        }
    }

    impl std::error::Error for HostFunctionError {}

    type HostHandler = Box<dyn FnMut(&[HostArgument<'_>]) -> Result<HostValue, HostFunctionError>>;

    type ReentrantHostHandler =
        Box<dyn Fn(&[HostArgument<'_>]) -> Result<HostValue, HostFunctionError>>;

    enum HostSlot {
        Exclusive(RefCell<HostHandler>),
        Leaf(RefCell<HostHandler>),
        Reentrant(ReentrantHostHandler),
        #[cfg(feature = "devtools")]
        Values(devtools::ValueSlot),
    }

    struct LeafCallGuard<'a>(&'a Cell<u32>);

    impl Drop for LeafCallGuard<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() - 1);
        }
    }

    struct HostTable {
        pending_release: RefCell<Vec<*mut HostSlot>>,
        return_bytes: RefCell<Vec<u8>>,
        in_leaf_host_call: Cell<u32>,
    }

    impl HostTable {
        fn new() -> Self {
            Self {
                pending_release: RefCell::new(Vec::new()),
                return_bytes: RefCell::new(Vec::new()),
                in_leaf_host_call: Cell::new(0),
            }
        }

        fn enter_leaf(&self) -> LeafCallGuard<'_> {
            let depth = self.in_leaf_host_call.get();
            self.in_leaf_host_call.set(depth + 1);
            LeafCallGuard(&self.in_leaf_host_call)
        }

        fn assert_not_in_leaf_call(&self) {
            assert_eq!(
                self.in_leaf_host_call.get(),
                0,
                "cannot re-enter QuickJS while executing a leaf host function"
            );
        }

        fn write_result(&self, value: HostValue, out: &mut ffi::QjsHostResult) {
            out.number = 0.0;
            out.text = ptr::null();
            out.text_len = 0;
            match value {
                HostValue::Undefined => out.kind = ffi::HOST_ARG_UNDEFINED,
                HostValue::Null => out.kind = ffi::HOST_ARG_NULL,
                HostValue::Boolean(value) => {
                    out.kind = ffi::HOST_ARG_BOOLEAN;
                    out.number = if value { 1.0 } else { 0.0 };
                }
                HostValue::Number(value) => {
                    out.kind = ffi::HOST_ARG_NUMBER;
                    out.number = value;
                }
                HostValue::String(text) => {
                    let mut parked = self.return_bytes.borrow_mut();
                    *parked = text.into_bytes();
                    out.kind = ffi::HOST_ARG_STRING;
                    out.text = parked.as_ptr();
                    out.text_len = parked.len();
                }
                HostValue::Structured(clone) => {
                    let mut parked = self.return_bytes.borrow_mut();
                    *parked = clone.bytes;
                    out.kind = ffi::HOST_ARG_STRUCTURED;
                    out.text = parked.as_ptr();
                    out.text_len = parked.len();
                }
                HostValue::Transferred(clone) => {
                    let mut parked = self.return_bytes.borrow_mut();
                    *parked = clone.bytes.into_vec();
                    out.kind = ffi::HOST_ARG_TRANSFERRED;
                    out.number = f64::from(clone.slots);
                    out.text = parked.as_ptr();
                    out.text_len = parked.len();
                }
                HostValue::Bytes(bytes) => {
                    out.kind = ffi::HOST_ARG_BYTES_OWNED;
                    out.text_len = bytes.len();
                    out.text = Box::into_raw(bytes).cast::<u8>();
                }
            }
        }

        fn write_failure(&self, message: &str, out: &mut ffi::QjsHostResult) {
            let mut parked = self.return_bytes.borrow_mut();
            parked.clear();
            parked.extend(message.bytes().filter(|&byte| byte != 0));
            parked.push(0);
            out.kind = ffi::HOST_ARG_STRING;
            out.number = 0.0;
            out.text = parked.as_ptr();
            out.text_len = parked.len() - 1;
        }

        fn trim_return_bytes(&self) {
            if let Ok(mut parked) = self.return_bytes.try_borrow_mut() {
                if parked.capacity() > MAX_RETAINED_RETURN_BYTES {
                    *parked = Vec::new();
                } else {
                    parked.clear();
                }
            }
        }

        fn note_released(&self, slot: *mut HostSlot) {
            if let Ok(mut pending) = self.pending_release.try_borrow_mut() {
                pending.push(slot);
            }
        }

        fn reclaim(&self) {
            loop {
                let batch = {
                    let Ok(mut pending) = self.pending_release.try_borrow_mut() else {
                        return;
                    };
                    if pending.is_empty() {
                        return;
                    }
                    mem::take(&mut *pending)
                };
                for slot in batch {
                    drop(unsafe { Box::from_raw(slot) });
                }
            }
        }
    }

    mod raw_guard {
        use std::ptr::NonNull;

        use super::{HostTable, ffi};

        pub(super) struct GuardedRuntime {
            raw: NonNull<ffi::QjsRuntime>,
        }

        impl GuardedRuntime {
            pub(super) const fn new(raw: NonNull<ffi::QjsRuntime>) -> Self {
                Self { raw }
            }

            pub(super) fn rt(&self, hosts: &HostTable) -> NonNull<ffi::QjsRuntime> {
                hosts.assert_not_in_leaf_call();
                self.raw
            }

            pub(super) const fn raw_for_drop(&self) -> NonNull<ffi::QjsRuntime> {
                self.raw
            }
        }

        pub(super) struct GuardedContext {
            raw: NonNull<ffi::QjsContext>,
        }

        impl GuardedContext {
            pub(super) const fn new(raw: NonNull<ffi::QjsContext>) -> Self {
                Self { raw }
            }

            pub(super) fn ctx(&self, hosts: &HostTable) -> NonNull<ffi::QjsContext> {
                hosts.assert_not_in_leaf_call();
                self.raw
            }

            pub(super) const fn raw_for_drop(&self) -> NonNull<ffi::QjsContext> {
                self.raw
            }

            #[cfg(feature = "devtools")]
            pub(super) const fn raw_in_host_dispatch(&self) -> NonNull<ffi::QjsContext> {
                self.raw
            }
        }
    }

    struct RuntimeInner {
        raw: raw_guard::GuardedRuntime,
        interrupt: Rc<InterruptState>,
        hosts: Box<HostTable>,
        strip_source: bool,
    }

    impl RuntimeInner {
        fn rt(&self) -> NonNull<ffi::QjsRuntime> {
            self.raw.rt(&self.hosts)
        }

        fn raw_for_drop(&self) -> NonNull<ffi::QjsRuntime> {
            self.raw.raw_for_drop()
        }

        fn reclaim(&self) {
            let _ = self.rt();
            self.hosts.reclaim();
        }
    }

    impl Drop for RuntimeInner {
        fn drop(&mut self) {
            let raw = self.raw_for_drop().as_ptr();
            unsafe {
                ffi::qjs_runtime_set_interrupt_handler(raw, None, ptr::null_mut());
                self.interrupt.shared.active.store(0, Ordering::Release);
                ffi::qjs_runtime_free(raw);
                self.hosts.reclaim();
            }
        }
    }

    pub struct Runtime {
        inner: Rc<RuntimeInner>,
    }

    impl fmt::Debug for Runtime {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("Runtime")
                .field(
                    "live_handles",
                    &Rc::strong_count(&self.inner).saturating_sub(1),
                )
                .finish_non_exhaustive()
        }
    }

    impl Runtime {
        pub fn new() -> Result<Self, Error> {
            Self::with_options(RuntimeOptions::default())
        }

        pub fn with_options(options: RuntimeOptions) -> Result<Self, Error> {
            if options
                .execution_timeout
                .is_some_and(|timeout| Instant::now().checked_add(timeout).is_none())
            {
                return Err(Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::CreateRuntime,
                    "execution timeout exceeds this platform's monotonic-clock range",
                ));
            }

            unsafe {
                let [host_owner, shadow_realm, realm_link] = *CLASS_IDS.get_or_init(|| {
                    [
                        ffi::qjs_host_owner_class_id_new(),
                        ffi::qjs_host_owner_class_id_new(),
                        ffi::qjs_host_owner_class_id_new(),
                    ]
                });
                let raw = NonNull::new(ffi::qjs_runtime_new(host_owner, shadow_realm, realm_link))
                    .ok_or_else(|| {
                        Error::bridge(
                            ErrorKind::OutOfMemory,
                            ErrorPhase::CreateRuntime,
                            "QuickJS could not allocate a runtime",
                        )
                    })?;
                if let Some(limit) = options.memory_limit {
                    ffi::qjs_runtime_set_memory_limit(raw.as_ptr(), limit);
                }
                if let Some(size) = options.max_stack_size {
                    ffi::qjs_runtime_set_max_stack_size(raw.as_ptr(), size);
                }
                if options.strip_source {
                    ffi::qjs_runtime_set_strip_info(raw.as_ptr(), JS_STRIP_SOURCE);
                }
                if let Some(threshold) = options.gc_threshold {
                    ffi::qjs_runtime_set_gc_threshold(raw.as_ptr(), threshold);
                }
                let interrupt = Rc::new(InterruptState::new(options.execution_timeout));
                ffi::qjs_runtime_set_interrupt_handler(
                    raw.as_ptr(),
                    Some(interrupt_callback),
                    Rc::as_ptr(&interrupt).cast_mut().cast(),
                );
                let hosts = Box::new(HostTable::new());
                ffi::qjs_runtime_set_host_dispatch(
                    raw.as_ptr(),
                    Some(host_dispatch),
                    Some(host_release),
                    (&raw const *hosts).cast_mut().cast(),
                );
                Ok(Self {
                    inner: Rc::new(RuntimeInner {
                        raw: raw_guard::GuardedRuntime::new(raw),
                        interrupt,
                        hosts,
                        strip_source: options.strip_source,
                    }),
                })
            }
        }

        pub fn create_context(&self) -> Result<Context, Error> {
            self.inner.reclaim();
            let raw = NonNull::new(unsafe { ffi::qjs_context_new(self.inner.rt().as_ptr()) })
                .ok_or_else(|| {
                    Error::bridge(
                        ErrorKind::OutOfMemory,
                        ErrorPhase::CreateContext,
                        "QuickJS could not allocate a context",
                    )
                })?;
            Ok(Context::adopt(raw, &self.inner))
        }

        #[must_use]
        pub fn interrupt_handle(&self) -> InterruptHandle {
            InterruptHandle {
                shared: Arc::clone(&self.inner.interrupt.shared),
            }
        }

        pub fn register_module_source(&mut self, name: &str, source: &str) -> Result<(), Error> {
            self.inner.reclaim();
            if name.is_empty() {
                return Err(Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::RegisterModule,
                    "module name is empty",
                ));
            }
            let name = CString::new(name).map_err(|_| {
                Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::RegisterModule,
                    "module name contains a NUL byte",
                )
            })?;
            let status = unsafe {
                ffi::qjs_runtime_add_module(
                    self.inner.rt().as_ptr(),
                    name.as_ptr(),
                    source.as_ptr(),
                    source.len(),
                )
            };
            match status {
                0 => Ok(()),
                -1 => Err(Error::bridge(
                    ErrorKind::OutOfMemory,
                    ErrorPhase::RegisterModule,
                    "QuickJS could not retain the module source",
                )),
                -2 => Err(Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::RegisterModule,
                    "module name is already registered",
                )),
                _ => Err(Error::bridge(
                    ErrorKind::Engine,
                    ErrorPhase::RegisterModule,
                    "QuickJS returned an unknown module-registration status",
                )),
            }
        }

        pub fn register_module_bytecode(
            &mut self,
            name: &str,
            bytecode: &'static [u8],
        ) -> Result<(), Error> {
            self.inner.reclaim();
            if name.is_empty() {
                return Err(Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::RegisterModule,
                    "module name is empty",
                ));
            }
            let name = CString::new(name).map_err(|_| {
                Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::RegisterModule,
                    "module name contains a NUL byte",
                )
            })?;
            // SAFETY: the name lives through the call, which copies it; the
            // bytecode is `'static`, and the runtime borrows it for its life.
            let status = unsafe {
                ffi::qjs_runtime_add_module_bytecode(
                    self.inner.rt().as_ptr(),
                    name.as_ptr(),
                    bytecode.as_ptr(),
                    bytecode.len(),
                )
            };
            match status {
                0 => Ok(()),
                -1 => Err(Error::bridge(
                    ErrorKind::OutOfMemory,
                    ErrorPhase::RegisterModule,
                    "QuickJS could not retain the module bytecode",
                )),
                -2 => Err(Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::RegisterModule,
                    "module name is already registered",
                )),
                _ => Err(Error::bridge(
                    ErrorKind::Engine,
                    ErrorPhase::RegisterModule,
                    "QuickJS returned an unknown module-registration status",
                )),
            }
        }

        pub fn reserve_module_prefix(&mut self, prefix: &str) -> Result<(), Error> {
            self.inner.reclaim();
            let prefix = CString::new(prefix).map_err(|_| {
                Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::RegisterModule,
                    "module prefix contains a NUL byte",
                )
            })?;
            let status = unsafe {
                ffi::qjs_runtime_reserve_module_prefix(self.inner.rt().as_ptr(), prefix.as_ptr())
            };
            if status == 0 {
                Ok(())
            } else {
                Err(Error::bridge(
                    ErrorKind::OutOfMemory,
                    ErrorPhase::RegisterModule,
                    "QuickJS could not retain the module prefix",
                ))
            }
        }

        #[must_use]
        pub fn memory_usage(&self) -> ffi::MemoryUsage {
            let mut usage = ffi::MemoryUsage::default();
            unsafe {
                ffi::qjs_runtime_compute_memory_usage(self.inner.rt().as_ptr(), &raw mut usage);
            }
            usage
        }

        pub fn run_gc(&mut self) {
            unsafe { ffi::qjs_runtime_run_gc(self.inner.rt().as_ptr()) };
            self.inner.reclaim();
            self.inner.hosts.trim_return_bytes();
        }

        pub fn set_gc_threshold(&mut self, threshold: usize) {
            unsafe { ffi::qjs_runtime_set_gc_threshold(self.inner.rt().as_ptr(), threshold) };
        }

        #[must_use]
        pub fn has_pending_jobs(&self) -> bool {
            unsafe { ffi::qjs_has_pending_job(self.inner.rt().as_ptr()) != 0 }
        }

        pub fn try_execute_pending_job(&mut self, realm: &Context) -> Result<bool, Error> {
            self.inner.reclaim();
            let guard = self.inner.interrupt.begin();
            let result = (|| {
                let ran = self.try_execute_pending_job_inner()?;
                if !ran && let Some(error) = self.take_unhandled_rejection(realm) {
                    return Err(error);
                }
                Ok(ran)
            })();
            guard.finish(result, ErrorPhase::PendingJob)
        }

        pub fn drain_pending_jobs(&mut self, realm: &Context) -> Result<usize, Error> {
            self.inner.reclaim();
            let guard = self.inner.interrupt.begin();
            let result = (|| {
                let mut executed = 0usize;
                while self.try_execute_pending_job_inner()? {
                    executed = executed.saturating_add(1);
                }
                if let Some(error) = self.take_unhandled_rejection(realm) {
                    return Err(error);
                }
                Ok(executed)
            })();
            guard.finish(result, ErrorPhase::PendingJob)
        }

        pub fn discard_unhandled_rejections(&mut self, realm: &Context) -> usize {
            let mut discarded = 0usize;
            while self.take_unhandled_rejection(realm).is_some() {
                discarded = discarded.saturating_add(1);
            }
            discarded
        }

        fn try_execute_pending_job_inner(&mut self) -> Result<bool, Error> {
            let mut job_context = ptr::null_mut();
            let status = unsafe {
                ffi::qjs_execute_pending_job(self.inner.rt().as_ptr(), &raw mut job_context)
            };
            match status {
                0 => Ok(false),
                value if value > 0 => Ok(true),
                _ => Err(NonNull::new(job_context).map_or_else(
                    || {
                        Error::bridge(
                            ErrorKind::Engine,
                            ErrorPhase::PendingJob,
                            "a promise job failed in a realm the host has already released",
                        )
                    },
                    |context| capture_exception(context, ErrorPhase::PendingJob),
                )),
            }
        }

        fn take_unhandled_rejection(&self, realm: &Context) -> Option<Error> {
            debug_assert!(
                Rc::ptr_eq(&realm.inner.runtime, &self.inner),
                "a realm reports rejections only on the runtime that created it"
            );
            let mut context = ptr::null_mut();
            let mut reason = ptr::null_mut();
            let status = unsafe {
                ffi::qjs_take_unhandled_rejection(
                    self.inner.rt().as_ptr(),
                    realm.ctx().as_ptr(),
                    &raw mut context,
                    &raw mut reason,
                )
            };
            if status == ffi::REJECTION_NONE {
                return None;
            }
            if status != ffi::REJECTION_TAKEN {
                return Some(Error::bridge(
                    ErrorKind::OutOfMemory,
                    ErrorPhase::PendingJob,
                    "QuickJS could not record an unhandled promise rejection",
                ));
            }
            let context = NonNull::new(context)?;
            let Some(reason) = NonNull::new(reason) else {
                return Some(capture_exception(context, ErrorPhase::PendingJob));
            };
            Some(sanitize_exception(
                context,
                &RawValue::new(context, reason),
                ErrorPhase::PendingJob,
                false,
            ))
        }
    }

    pub type ModuleNormalizer = fn(base: &str, specifier: &str) -> Result<String, String>;

    #[must_use]
    pub fn bytecode_engine_id() -> u64 {
        static ID: OnceLock<u64> = OnceLock::new();
        *ID.get_or_init(|| {
            // SAFETY: the scratch runtime is the shim's own, made and freed
            // inside the call.
            let format = unsafe { ffi::qjs_bytecode_format_version() };
            let pointer_width: u8 = if cfg!(target_pointer_width = "64") {
                64
            } else if cfg!(target_pointer_width = "32") {
                32
            } else {
                16
            };
            let endian: u8 = if cfg!(target_endian = "little") {
                b'l'
            } else {
                b'b'
            };
            let mut hash = Fnv1a::new();
            hash.write(env!("QJS_ENGINE_SOURCES_DIGEST").as_bytes());
            hash.write(&[0]);
            hash.write(env!("CARGO_PKG_VERSION").as_bytes());
            hash.write(&[0]);
            hash.write(&format.to_le_bytes());
            hash.write(&[pointer_width, endian]);
            hash.finish().max(1)
        })
    }

    struct Fnv1a(u64);

    impl Fnv1a {
        const fn new() -> Self {
            Self(0xcbf2_9ce4_8422_2325)
        }

        fn write(&mut self, bytes: &[u8]) {
            for &byte in bytes {
                self.0 ^= u64::from(byte);
                self.0 = self.0.wrapping_mul(0x0000_0100_0000_01b3);
            }
        }

        const fn finish(&self) -> u64 {
            self.0
        }
    }

    const BYTECODE_FRAME_HEADER: usize = 16;

    #[must_use]
    pub fn frame_bytecode(payload: &[u8]) -> Vec<u8> {
        let mut framed = Vec::with_capacity(BYTECODE_FRAME_HEADER + payload.len());
        framed.extend_from_slice(&bytecode_engine_id().to_le_bytes());
        framed.extend_from_slice(&(payload.len() as u64).to_le_bytes());
        framed.extend_from_slice(payload);
        framed
    }

    fn check_frame(framed: &[u8]) -> Result<&[u8], &'static str> {
        let Some((id, rest)) = framed.split_first_chunk::<8>() else {
            return Err("the bytecode is shorter than its frame");
        };
        let Some((length, payload)) = rest.split_first_chunk::<8>() else {
            return Err("the bytecode is shorter than its frame");
        };
        if u64::from_le_bytes(*id) != bytecode_engine_id() {
            return Err("the bytecode is framed for another engine build");
        }
        if u64::from_le_bytes(*length) != payload.len() as u64 {
            return Err("the bytecode's length differs from the length its frame records");
        }
        if payload.is_empty() {
            return Err("the bytecode frame is empty");
        }
        Ok(payload)
    }

    fn unframe_bytecode(framed: &[u8]) -> Option<&[u8]> {
        check_frame(framed).ok()
    }

    #[must_use]
    pub fn is_framed_bytecode(framed: &[u8]) -> bool {
        unframe_bytecode(framed).is_some()
    }

    #[derive(Clone, Copy, Debug)]
    pub enum ModuleCode<'a> {
        Compile,
        Capture,
        Cached(&'a [u8]),
        Bytecode(&'a ModuleBytecode),
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct Compiled {
        pub kind: CompiledKind,
        pub name: String,
        pub bytecode: Vec<u8>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum CompiledKind {
        Module,
        CommonJs { parameters: String },
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum RequiredKind {
        CommonJs,
        Json,
        Module,
        Detect,
    }

    impl RequiredKind {
        const fn as_raw(self) -> i32 {
            match self {
                Self::CommonJs => ffi::REQUIRED_COMMONJS,
                Self::Json => ffi::REQUIRED_JSON,
                Self::Module => ffi::REQUIRED_MODULE,
                Self::Detect => ffi::REQUIRED_DETECT,
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct RequiredSource {
        pub url: String,
        pub body: RequiredBody,
        pub kind: RequiredKind,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum RequiredBody {
        Text(Arc<str>),
        ModuleBytecode(ModuleBytecode),
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct RequiredCode {
        pub source: RequiredSource,
        pub cached: Option<(RequiredKind, Vec<u8>)>,
        pub capture: bool,
    }

    impl From<RequiredSource> for RequiredCode {
        fn from(source: RequiredSource) -> Self {
            Self {
                source,
                cached: None,
                capture: false,
            }
        }
    }

    type RequireLoader = dyn FnMut(&str, &str) -> Result<RequiredCode, String>;

    #[derive(Default)]
    struct ParkedRequire {
        url: CString,
        text: Option<Arc<str>>,
        module: Option<ModuleBytecode>,
        cached: Vec<u8>,
        error: CString,
    }

    struct ContextInner {
        raw: raw_guard::GuardedContext,
        runtime: Rc<RuntimeInner>,
        module_normalizer: RefCell<Option<ModuleNormalizer>>,
        normalized_name: RefCell<CString>,
        require_loader: RefCell<Option<Box<RequireLoader>>>,
        required: RefCell<ParkedRequire>,
        shadow_hook: RefCell<Option<Box<ShadowRealmHook>>>,
        shadow_error: RefCell<CString>,
    }

    impl ContextInner {
        fn ctx(&self) -> NonNull<ffi::QjsContext> {
            self.raw.ctx(&self.runtime.hosts)
        }

        fn raw_for_drop(&self) -> NonNull<ffi::QjsContext> {
            self.raw.raw_for_drop()
        }

        #[cfg(feature = "devtools")]
        fn raw_in_host_dispatch(&self) -> NonNull<ffi::QjsContext> {
            self.raw.raw_in_host_dispatch()
        }
    }

    type ShadowRealmHook = dyn FnMut(Context) -> Result<(), String>;

    unsafe extern "C" fn shadow_realm_init(
        opaque: *mut c_void,
        child: *mut ffi::QjsContext,
        message: *mut *const c_char,
    ) -> c_int {
        let parent = opaque.cast::<ContextInner>().cast_const();
        // SAFETY: the opaque is `Rc::as_ptr` of the parent's `ContextInner`,
        // which the shim calls back into only while the parent's C context —
        // and therefore that allocation — is alive. Taking a strong count of
        // our own keeps it alive across the hook, which may drop every handle
        // the host had.
        let parent = unsafe {
            Rc::increment_strong_count(parent);
            Rc::from_raw(parent)
        };
        let refused = NonNull::new(child).map_or_else(
            || Some("QuickJS could not allocate the ShadowRealm's realm".to_owned()),
            |child| {
                let child = Context::adopt(child, &parent.runtime);
                catch_unwind(AssertUnwindSafe(|| {
                    let Ok(mut hook) = parent.shadow_hook.try_borrow_mut() else {
                        return Err(
                            "ShadowRealm initialization is already running in this realm"
                                .to_owned(),
                        );
                    };
                    match hook.as_mut() {
                        Some(hook) => hook(child),
                        None => Err("this realm has no ShadowRealm host hook".to_owned()),
                    }
                }))
                .unwrap_or_else(|_| Err("the ShadowRealm host hook panicked".to_owned()))
                .err()
            },
        );
        let Some(text) = refused else {
            return 0;
        };
        let text: String = text
            .chars()
            .filter(|&character| character != '\0')
            .collect();
        let text = CString::new(text).unwrap_or_default();
        let parked = if Rc::strong_count(&parent) > 1 {
            parent.shadow_error.try_borrow_mut().ok().map(|mut parked| {
                *parked = text;
                parked.as_ptr()
            })
        } else {
            None
        };
        let pointer =
            parked.unwrap_or_else(|| c"the host released this realm during its hook".as_ptr());
        // SAFETY: the out-parameter is the shim's, valid for this call; the
        // buffer it points at is parked on the parent, which outlives this
        // call, until the next construction, and the shim copies it first.
        unsafe { *message = pointer };
        -1
    }

    unsafe extern "C" fn normalize_module(
        opaque: *mut c_void,
        base: *const c_char,
        name: *const c_char,
        error: *mut c_int,
    ) -> *const c_char {
        let context = opaque.cast::<ContextInner>().cast_const();
        // SAFETY: the shim calls on this context's owner thread, with valid
        // C strings, and only while its stable Rc allocation is alive. Taking
        // a strong count of our own keeps it alive across the normalizer,
        // which may drop every handle the host had.
        let (context, base, name) = unsafe {
            Rc::increment_strong_count(context);
            (
                Rc::from_raw(context),
                CStr::from_ptr(base),
                CStr::from_ptr(name),
            )
        };
        let result = catch_unwind(AssertUnwindSafe(|| {
            let normalize = context.module_normalizer.borrow().expect("enabled loader");
            normalize(&base.to_string_lossy(), &name.to_string_lossy())
        }))
        .unwrap_or_else(|_| Err("module normalizer panicked".to_owned()));
        if Rc::strong_count(&context) == 1 {
            // SAFETY: the caller supplied the writable flag.
            unsafe {
                *error = 1;
            }
            return c"the host released this realm during its module normalizer".as_ptr();
        }
        let (failed, message) = match result {
            Ok(name) => (false, name),
            Err(message) => (true, message),
        };
        let (failed, message) = match CString::new(message) {
            Ok(message) => (failed, message),
            Err(_) => (true, c"module name contains a NUL byte".to_owned()),
        };
        *context.normalized_name.borrow_mut() = message;
        // SAFETY: the caller supplied the writable flag; the returned buffer
        // stays alive until the next callback and is copied immediately by C.
        unsafe {
            *error = c_int::from(failed);
        }
        context.normalized_name.borrow().as_ptr()
    }

    unsafe extern "C" fn require_load(
        opaque: *mut c_void,
        url: *const c_char,
        parameters: *const c_char,
        source: *mut ffi::QjsRequiredSource,
    ) -> c_int {
        let context = opaque.cast::<ContextInner>().cast_const();
        // SAFETY: the shim calls on this context's owner thread, with valid
        // C strings (`parameters` possibly null) and out-parameter, and only
        // while its stable Rc allocation is alive. Taking a strong count of
        // our own keeps it alive across the loader, which may drop every
        // handle the host had.
        let (context, url, parameters) = unsafe {
            Rc::increment_strong_count(context);
            (
                Rc::from_raw(context),
                CStr::from_ptr(url).to_string_lossy(),
                if parameters.is_null() {
                    "".into()
                } else {
                    CStr::from_ptr(parameters).to_string_lossy()
                },
            )
        };
        let loaded = catch_unwind(AssertUnwindSafe(|| {
            let Ok(mut loader) = context.require_loader.try_borrow_mut() else {
                return Err("this require loader is already running".to_owned());
            };
            loader.as_mut().expect("registered loader")(&url, &parameters)
        }))
        .unwrap_or_else(|_| Err("the require loader panicked".to_owned()));
        if Rc::strong_count(&context) == 1 {
            // SAFETY: the out-parameter is the shim's, valid for this call.
            unsafe {
                (*source).error =
                    c"the host released this realm during its require loader".as_ptr();
            }
            return -1;
        }
        let loaded = loaded.and_then(|loaded| {
            let RequiredCode {
                source: RequiredSource { url, body, kind },
                cached,
                capture,
            } = loaded;
            let (text, module, kind, cached, capture) = match body {
                RequiredBody::Text(text) => (Some(text), None, kind.as_raw(), cached, capture),
                RequiredBody::ModuleBytecode(module) => (
                    None,
                    Some(module),
                    ffi::REQUIRED_MODULE_BYTECODE,
                    None,
                    false,
                ),
            };
            CString::new(url)
                .map(|url| (url, text, module, kind, cached, capture))
                .map_err(|_| "the response URL contains a NUL byte".to_owned())
        });
        let mut parked = context.required.borrow_mut();
        match loaded {
            Ok((url, text, module, kind, cached, capture)) => {
                parked.url = url;
                parked.text = text;
                parked.module = module;
                let body = match (&parked.module, &parked.text) {
                    (Some(module), _) => module.payload(),
                    (None, Some(text)) => text.as_bytes(),
                    (None, None) => &[],
                };
                let body = (body.as_ptr(), body.len());
                let had_cache = cached.is_some();
                let (cached_kind, bytes) = cached.unwrap_or((RequiredKind::CommonJs, Vec::new()));
                parked.cached = bytes;
                let (cached, capture) = match unframe_bytecode(&parked.cached) {
                    Some(payload) => ((payload.as_ptr(), payload.len()), capture),
                    None => ((ptr::null(), 0), capture || had_cache),
                };
                let cached_kind = cached_kind.as_raw();
                // SAFETY: the out-parameter is the shim's, valid for this
                // call; the buffers it borrows stay parked here at least
                // until the shim's release call (`require_release`), and the
                // shim reads none of them after it.
                unsafe {
                    (*source).url = parked.url.as_ptr();
                    (*source).text = body.0;
                    (*source).text_length = body.1;
                    (*source).kind = kind;
                    (*source).cached = cached.0;
                    (*source).cached_length = cached.1;
                    (*source).cached_kind = cached_kind;
                    (*source).capture = c_int::from(capture);
                }
                0
            }
            Err(message) => {
                parked.error = CString::new(format!("cannot load '{url}': {message}"))
                    .unwrap_or_else(|_| c"the require loader failed".to_owned());
                // SAFETY: the out-parameter is the shim's, valid for this
                // call; the message stays parked here until the next failed
                // load, and the shim copies it before it calls a loader again.
                unsafe {
                    (*source).error = parked.error.as_ptr();
                }
                -1
            }
        }
    }

    unsafe extern "C" fn require_release(opaque: *mut c_void) {
        // SAFETY: the shim calls this on this context's owner thread, once
        // for each successful answer of `require_load` and never after a
        // failed one, whose loader may have dropped the last handle, and
        // before anything of the loaded file runs: no host code has run
        // since that answer, so the allocation `require_load` found alive on
        // its success arm is alive still.
        let context = unsafe { &*opaque.cast::<ContextInner>().cast_const() };
        if let Ok(mut parked) = context.required.try_borrow_mut() {
            parked.text = None;
            parked.module = None;
            parked.cached = Vec::new();
        }
    }

    impl Drop for ContextInner {
        fn drop(&mut self) {
            unsafe { ffi::qjs_context_free(self.raw_for_drop().as_ptr()) };
            self.runtime.hosts.reclaim();
        }
    }

    pub struct Context {
        inner: Rc<ContextInner>,
    }

    impl fmt::Debug for Context {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("Context")
                .field(
                    "live_handles",
                    &Rc::strong_count(&self.inner).saturating_sub(1),
                )
                .finish_non_exhaustive()
        }
    }

    impl Context {
        fn adopt(raw: NonNull<ffi::QjsContext>, runtime: &Rc<RuntimeInner>) -> Self {
            Self {
                inner: Rc::new(ContextInner {
                    raw: raw_guard::GuardedContext::new(raw),
                    runtime: Rc::clone(runtime),
                    module_normalizer: RefCell::new(None),
                    normalized_name: RefCell::new(CString::default()),
                    require_loader: RefCell::new(None),
                    required: RefCell::new(ParkedRequire::default()),
                    shadow_hook: RefCell::new(None),
                    shadow_error: RefCell::new(CString::default()),
                }),
            }
        }

        fn reclaim(&self) {
            self.inner.runtime.reclaim();
        }

        fn ctx(&self) -> NonNull<ffi::QjsContext> {
            self.inner.ctx()
        }

        fn begin(&self) -> ExecutionGuard {
            self.inner.runtime.interrupt.begin()
        }

        pub fn enable_module_loading(&mut self, normalize: ModuleNormalizer) {
            let context = self.ctx();
            *self.inner.module_normalizer.borrow_mut() = Some(normalize);
            // SAFETY: the stable allocation outlives its C context; the shim
            // clears the context opaque before releasing any surviving jobs.
            unsafe {
                ffi::qjs_context_enable_module_loading(
                    context.as_ptr(),
                    normalize_module,
                    Rc::as_ptr(&self.inner).cast_mut().cast(),
                );
            }
        }

        pub fn install_shadow_realm<F>(&mut self, hook: F) -> Result<(), Error>
        where
            F: FnMut(Context) -> Result<(), String> + 'static,
        {
            self.reclaim();
            // SAFETY: the stable allocation outlives its C context, whose
            // opaque the shim clears before releasing it; no JavaScript runs
            // between the install and the hook being stored.
            let status = unsafe {
                ffi::qjs_context_install_shadow_realm(
                    self.ctx().as_ptr(),
                    shadow_realm_init,
                    Rc::as_ptr(&self.inner).cast_mut().cast(),
                )
            };
            match status {
                0 => {
                    *self.inner.shadow_hook.borrow_mut() = Some(Box::new(hook));
                    Ok(())
                }
                -6 => Err(Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::CreateContext,
                    "a ShadowRealm constructor is already installed in this realm",
                )),
                _ => Err(capture_exception(self.ctx(), ErrorPhase::CreateContext)),
            }
        }

        #[must_use]
        pub fn is_referenced_across_realms(&self) -> bool {
            // SAFETY: a read of a count the shim keeps on this live context.
            unsafe { ffi::qjs_context_shadow_holders(self.ctx().as_ptr()) > 0 }
        }

        #[must_use]
        pub fn take_module_request(&self) -> Option<String> {
            // SAFETY: C returns a borrowed, terminated name owned by this
            // context. Copy it before any further operation on the context.
            unsafe {
                let name = ffi::qjs_context_take_module_request(self.ctx().as_ptr());
                (!name.is_null()).then(|| CStr::from_ptr(name).to_string_lossy().into_owned())
            }
        }

        pub fn complete_module(
            &self,
            name: &str,
            result: Result<(&str, &str), &str>,
        ) -> Result<(), Error> {
            let c_string = |text: &str| {
                CString::new(text).map_err(|_| {
                    Error::bridge(
                        ErrorKind::InvalidInput,
                        ErrorPhase::RegisterModule,
                        "module name, URL or error contains a NUL byte",
                    )
                })
            };
            let name = c_string(name)?;
            let (url, text, error) = match result {
                Ok((url, text)) => (c_string(url)?, text, None),
                Err(error) => (CString::default(), "", Some(c_string(error)?)),
            };
            // SAFETY: all buffers live through the call, which copies them.
            let status = unsafe {
                ffi::qjs_context_complete_module(
                    self.ctx().as_ptr(),
                    name.as_ptr(),
                    url.as_ptr(),
                    text.as_ptr(),
                    text.len(),
                    error.as_ref().map_or(ptr::null(), |e| e.as_ptr()),
                )
            };
            self.completion_status(status)
        }

        fn completion_status(&self, status: c_int) -> Result<(), Error> {
            match status {
                0 | -5 => Ok(()),
                -2 => Err(Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::RegisterModule,
                    "module name is already registered",
                )),
                _ => Err(capture_exception(self.ctx(), ErrorPhase::RegisterModule)),
            }
        }

        pub fn complete_module_with(
            &self,
            name: &str,
            url: &str,
            text: &str,
            code: ModuleCode<'_>,
        ) -> Result<(), Error> {
            let c_string = |text: &str| {
                CString::new(text).map_err(|_| {
                    Error::bridge(
                        ErrorKind::InvalidInput,
                        ErrorPhase::RegisterModule,
                        "module name or URL contains a NUL byte",
                    )
                })
            };
            let (bytecode, capture, strict) = match code {
                ModuleCode::Compile => (None, false, false),
                ModuleCode::Capture => (None, true, false),
                ModuleCode::Cached(framed) => match unframe_bytecode(framed) {
                    Some(payload) => (Some(payload), false, false),
                    None => (None, true, false),
                },
                ModuleCode::Bytecode(module) => (Some(module.payload()), false, true),
            };
            let text = if strict { "" } else { text };
            let name = c_string(name)?;
            let url = c_string(url)?;
            // SAFETY: all buffers live through the call, which copies them.
            let status = unsafe {
                ffi::qjs_context_complete_module_code(
                    self.ctx().as_ptr(),
                    name.as_ptr(),
                    url.as_ptr(),
                    text.as_ptr(),
                    text.len(),
                    bytecode.map_or(ptr::null(), <[u8]>::as_ptr),
                    bytecode.map_or(0, <[u8]>::len),
                    c_int::from(capture),
                    c_int::from(strict),
                )
            };
            self.completion_status(status)
        }

        pub fn complete_module_bytecode(
            &self,
            name: &str,
            url: &str,
            module: &ModuleBytecode,
        ) -> Result<(), Error> {
            self.complete_module_with(name, url, "", ModuleCode::Bytecode(module))
        }

        #[must_use]
        pub fn take_compiled(&self) -> Option<Compiled> {
            let context = self.ctx();
            // SAFETY: the shim hands over one entry it no longer links to;
            // it is read here and freed below, in this same call.
            let entry = NonNull::new(unsafe { ffi::qjs_context_take_compiled(context.as_ptr()) })?;
            let compiled = unsafe {
                let entry = entry.as_ref();
                let text =
                    |pointer: *const c_char| CStr::from_ptr(pointer).to_string_lossy().into_owned();
                let kind = if entry.kind == ffi::COMPILED_COMMONJS && !entry.parameters.is_null() {
                    CompiledKind::CommonJs {
                        parameters: text(entry.parameters),
                    }
                } else {
                    debug_assert_eq!(entry.kind, ffi::COMPILED_MODULE);
                    CompiledKind::Module
                };
                Compiled {
                    kind,
                    name: text(entry.name),
                    bytecode: frame_bytecode(std::slice::from_raw_parts(entry.bytes, entry.length)),
                }
            };
            // SAFETY: the entry is the one taken above, freed once.
            unsafe { ffi::qjs_compiled_free(context.as_ptr(), entry.as_ptr()) };
            Some(compiled)
        }

        #[must_use]
        pub fn strips_source(&self) -> bool {
            self.inner.runtime.strip_source
        }

        pub fn compile_module_bytecode(&self, name: &str, source: &str) -> Result<Vec<u8>, Error> {
            self.reclaim();
            let name = CString::new(name).map_err(|_| {
                Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::RegisterModule,
                    "module name contains a NUL byte",
                )
            })?;
            let mut terminated = Vec::with_capacity(source.len() + 1);
            terminated.extend_from_slice(source.as_bytes());
            terminated.push(0);
            let mut length = 0usize;
            let context = self.ctx();
            // SAFETY: the source and the name live through the call, which
            // copies what it keeps; the bytes come back `js_malloc`'d and are
            // copied out and freed below, in this same call.
            let bytes = unsafe {
                ffi::qjs_context_compile_module_bytecode(
                    context.as_ptr(),
                    terminated.as_ptr(),
                    source.len(),
                    name.as_ptr(),
                    &raw mut length,
                )
            };
            let Some(bytes) = NonNull::new(bytes) else {
                return Err(capture_exception_with_syntax(
                    context,
                    ErrorPhase::RegisterModule,
                    true,
                ));
            };
            // SAFETY: `length` bytes were written at `bytes`, which nothing
            // else holds.
            let bytecode = unsafe { std::slice::from_raw_parts(bytes.as_ptr(), length) }.to_vec();
            unsafe { ffi::qjs_bytecode_free(context.as_ptr(), bytes.as_ptr()) };
            Ok(bytecode)
        }

        pub fn compile_module_framed(&self, name: &str, source: &str) -> Result<Vec<u8>, Error> {
            self.compile_module_bytecode(name, source)
                .map(|payload| frame_bytecode(&payload))
        }

        pub fn resume_module_loads(&self) -> Result<(), Error> {
            let guard = self.begin();
            // SAFETY: continuations and their values belong to this context.
            unsafe {
                ffi::qjs_context_resume_module_loads(self.ctx().as_ptr());
            }
            guard.finish(Ok(()), ErrorPhase::Evaluate)
        }

        pub fn load_module(&self, name: &str) -> Result<Value, Error> {
            self.reclaim();
            let name = CString::new(name).map_err(|_| {
                Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::Evaluate,
                    "module name contains a NUL byte",
                )
            })?;
            let guard = self.begin();
            // SAFETY: the name lives through the call, which copies it; a
            // module body the load evaluates runs under the guard.
            let raw = unsafe { ffi::qjs_context_load_module(self.ctx().as_ptr(), name.as_ptr()) };
            let result = self.value_or_exception(raw, ErrorPhase::Evaluate);
            guard.finish(result, ErrorPhase::Evaluate)
        }

        pub fn global_object(&self) -> Result<Value, Error> {
            self.construct(ErrorPhase::ConstructValue, |context| unsafe {
                ffi::qjs_global_object(context)
            })
        }

        pub fn register_host_module_function<F>(
            &self,
            module_name: &str,
            export_name: &str,
            arity: u32,
            handler: F,
        ) -> Result<(), Error>
        where
            F: FnMut(&[HostArgument<'_>]) -> Result<HostValue, HostFunctionError> + 'static,
        {
            self.reclaim();
            let names = host_module_names(module_name, export_name)?;
            let function = self.function(export_name, arity, handler);
            self.add_host_module_function(&names, function)
        }

        pub fn register_host_module_function_reentrant<F>(
            &self,
            module_name: &str,
            export_name: &str,
            arity: u32,
            handler: F,
        ) -> Result<(), Error>
        where
            F: Fn(&[HostArgument<'_>]) -> Result<HostValue, HostFunctionError> + 'static,
        {
            self.reclaim();
            let names = host_module_names(module_name, export_name)?;
            let function = self.function_reentrant(export_name, arity, handler);
            self.add_host_module_function(&names, function)
        }

        pub fn register_host_module_function_leaf<F>(
            &self,
            module_name: &str,
            export_name: &str,
            arity: u32,
            handler: F,
        ) -> Result<(), Error>
        where
            F: FnMut(&[HostArgument<'_>]) -> Result<HostValue, HostFunctionError> + 'static,
        {
            self.reclaim();
            let names = host_module_names(module_name, export_name)?;
            let function = self.function_leaf(export_name, arity, handler);
            self.add_host_module_function(&names, function)
        }

        pub fn register_host_module_function_with_transfer<F>(
            &self,
            module_name: &str,
            export_name: &str,
            arity: u32,
            message_index: u32,
            handler: F,
        ) -> Result<(), Error>
        where
            F: FnMut(&[HostArgument<'_>]) -> Result<HostValue, HostFunctionError> + 'static,
        {
            self.reclaim();
            let names = host_module_names(module_name, export_name)?;
            let function = self.function_with_transfer(export_name, arity, message_index, handler);
            self.add_host_module_function(&names, function)
        }

        pub fn register_host_module_transfer_members(
            &self,
            module_name: &str,
            mark_export: &str,
            reviver_export: &str,
        ) -> Result<(), Error> {
            self.reclaim();
            for (export_name, member) in [(mark_export, 0), (reviver_export, 1)] {
                let (module_name_c, export_name_c) = host_module_names(module_name, export_name)?;
                // SAFETY: both names live through the call, which copies
                // them.
                let status = unsafe {
                    ffi::qjs_context_add_host_module_transfer_member(
                        self.ctx().as_ptr(),
                        module_name_c.as_ptr(),
                        export_name_c.as_ptr(),
                        member,
                    )
                };
                host_module_status(status)?;
            }
            Ok(())
        }

        fn add_host_module_function(
            &self,
            (module_name_c, export_name_c): &(CString, CString),
            function: Result<Value, Error>,
        ) -> Result<(), Error> {
            let function = function.map_err(|mut error| {
                error.phase = ErrorPhase::RegisterModule;
                error
            })?;
            let status = unsafe {
                ffi::qjs_context_add_host_module_export(
                    self.ctx().as_ptr(),
                    module_name_c.as_ptr(),
                    export_name_c.as_ptr(),
                    function.inner.value.raw.as_ptr(),
                )
            };
            host_module_status(status)
        }

        pub fn register_host_module_shared_object(
            &mut self,
            module_name: &str,
            export_name: &str,
        ) -> Result<(), Error> {
            self.reclaim();
            let (module_name_c, export_name_c) = host_module_names(module_name, export_name)?;
            // SAFETY: both names live through the call, which copies them.
            let status = unsafe {
                ffi::qjs_context_add_host_module_shared_object(
                    self.ctx().as_ptr(),
                    module_name_c.as_ptr(),
                    export_name_c.as_ptr(),
                )
            };
            host_module_status(status)
        }

        pub fn register_synchronous_loader<F>(
            &mut self,
            module_name: &str,
            export_name: &str,
            mut load: F,
        ) -> Result<(), Error>
        where
            F: FnMut(&str) -> Result<RequiredSource, String> + 'static,
        {
            self.register_synchronous_loader_with_code(
                module_name,
                export_name,
                move |url, _parameters| load(url).map(RequiredCode::from),
            )
        }

        pub fn register_synchronous_loader_with_code<F>(
            &mut self,
            module_name: &str,
            export_name: &str,
            load: F,
        ) -> Result<(), Error>
        where
            F: FnMut(&str, &str) -> Result<RequiredCode, String> + 'static,
        {
            self.reclaim();
            let (module_name, export_name) = host_module_names(module_name, export_name)?;
            // SAFETY: the stable allocation outlives its C context; the shim
            // clears the context opaque before releasing any surviving jobs.
            let status = unsafe {
                ffi::qjs_context_register_synchronous_loader(
                    self.ctx().as_ptr(),
                    module_name.as_ptr(),
                    export_name.as_ptr(),
                    require_load,
                    require_release,
                    Rc::as_ptr(&self.inner).cast_mut().cast(),
                )
            };
            host_module_status(status)?;
            *self.inner.require_loader.borrow_mut() = Some(Box::new(load));
            Ok(())
        }

        pub fn module_namespace(&self, name: &str) -> Result<Value, Error> {
            self.reclaim();
            if name.is_empty() {
                return Err(Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::ConstructValue,
                    "module name is empty",
                ));
            }
            let name = CString::new(name).map_err(|_| {
                Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::ConstructValue,
                    "module name contains a NUL byte",
                )
            })?;
            let guard = self.begin();
            let raw = unsafe { ffi::qjs_module_namespace(self.ctx().as_ptr(), name.as_ptr()) };
            let result = self.value_or_exception(raw, ErrorPhase::ConstructValue);
            guard.finish(result, ErrorPhase::ConstructValue)
        }

        pub fn set_property(&self, target: &Value, name: &str, value: &Value) -> Result<(), Error> {
            self.reclaim();
            self.ensure_affinity(target, ErrorPhase::ConstructValue)?;
            self.ensure_affinity(value, ErrorPhase::ConstructValue)?;
            let name = property_name(name)?;
            let guard = self.begin();
            let context = self.ctx();
            let status = unsafe {
                ffi::qjs_set_property(
                    context.as_ptr(),
                    target.inner.value.raw.as_ptr(),
                    name.as_ptr(),
                    value.inner.value.raw.as_ptr(),
                )
            };
            let result = if status < 0 {
                Err(capture_exception(context, ErrorPhase::ConstructValue))
            } else {
                Ok(())
            };
            guard.finish(result, ErrorPhase::ConstructValue)
        }

        pub fn property(&self, target: &Value, name: &str) -> Result<Value, Error> {
            self.reclaim();
            self.ensure_affinity(target, ErrorPhase::ConstructValue)?;
            let name = property_name(name)?;
            let guard = self.begin();
            let raw = unsafe {
                ffi::qjs_get_property(
                    self.ctx().as_ptr(),
                    target.inner.value.raw.as_ptr(),
                    name.as_ptr(),
                )
            };
            let result = self.value_or_exception(raw, ErrorPhase::ConstructValue);
            guard.finish(result, ErrorPhase::ConstructValue)
        }

        pub fn function<F>(&self, name: &str, arity: u32, handler: F) -> Result<Value, Error>
        where
            F: FnMut(&[HostArgument<'_>]) -> Result<HostValue, HostFunctionError> + 'static,
        {
            self.host_function(
                name,
                arity,
                None,
                HostSlot::Exclusive(RefCell::new(Box::new(handler))),
            )
        }

        pub fn function_with_transfer<F>(
            &self,
            name: &str,
            arity: u32,
            message_index: u32,
            handler: F,
        ) -> Result<Value, Error>
        where
            F: FnMut(&[HostArgument<'_>]) -> Result<HostValue, HostFunctionError> + 'static,
        {
            if message_index > MAX_TRANSFER_MESSAGE_INDEX {
                return Err(Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::ConstructValue,
                    "a transfer host function's message index is at most 253",
                ));
            }
            self.host_function(
                name,
                arity,
                Some(message_index),
                HostSlot::Exclusive(RefCell::new(Box::new(handler))),
            )
        }

        pub fn function_reentrant<F>(
            &self,
            name: &str,
            arity: u32,
            handler: F,
        ) -> Result<Value, Error>
        where
            F: Fn(&[HostArgument<'_>]) -> Result<HostValue, HostFunctionError> + 'static,
        {
            self.host_function(name, arity, None, HostSlot::Reentrant(Box::new(handler)))
        }

        pub fn function_leaf<F>(&self, name: &str, arity: u32, handler: F) -> Result<Value, Error>
        where
            F: FnMut(&[HostArgument<'_>]) -> Result<HostValue, HostFunctionError> + 'static,
        {
            self.host_function(
                name,
                arity,
                None,
                HostSlot::Leaf(RefCell::new(Box::new(handler))),
            )
        }

        fn host_function(
            &self,
            name: &str,
            arity: u32,
            transfer_at: Option<u32>,
            slot: HostSlot,
        ) -> Result<Value, Error> {
            self.reclaim();
            let name = property_name(name)?;
            let arity = i32::try_from(arity).map_err(int_conversion_error)?;
            let transfer_at = match (&slot, transfer_at) {
                #[cfg(feature = "devtools")]
                (HostSlot::Values(_), _) => ffi::HOST_VALUES,
                (HostSlot::Leaf(_), _) => ffi::HOST_LEAF,
                (_, Some(index)) => i32::try_from(index).map_err(int_conversion_error)?,
                (_, None) => -1,
            };
            let slot = Box::into_raw(Box::new(slot));
            let raw = unsafe {
                ffi::qjs_new_host_function(
                    self.ctx().as_ptr(),
                    name.as_ptr(),
                    arity,
                    slot.cast(),
                    transfer_at,
                )
            };
            match self.value_or_exception(raw, ErrorPhase::ConstructValue) {
                Ok(value) => Ok(value),
                Err(error) => {
                    drop(unsafe { Box::from_raw(slot) });
                    Err(error)
                }
            }
        }

        pub fn define_global_function<F>(
            &mut self,
            name: &str,
            arity: u32,
            handler: F,
        ) -> Result<(), Error>
        where
            F: FnMut(&[HostArgument<'_>]) -> Result<HostValue, HostFunctionError> + 'static,
        {
            let function = self.function(name, arity, handler)?;
            let global = self.global_object()?;
            self.set_property(&global, name, &function)
        }

        pub fn undefined(&self) -> Result<Value, Error> {
            self.construct(ErrorPhase::ConstructValue, |context| unsafe {
                ffi::qjs_new_undefined(context)
            })
        }

        pub fn null(&self) -> Result<Value, Error> {
            self.construct(ErrorPhase::ConstructValue, |context| unsafe {
                ffi::qjs_new_null(context)
            })
        }

        pub fn boolean(&self, value: bool) -> Result<Value, Error> {
            self.construct(ErrorPhase::ConstructValue, |context| unsafe {
                ffi::qjs_new_boolean(context, i32::from(value))
            })
        }

        pub fn number(&self, value: f64) -> Result<Value, Error> {
            self.construct(ErrorPhase::ConstructValue, |context| unsafe {
                ffi::qjs_new_number(context, value)
            })
        }

        pub fn big_int64(&self, value: i64) -> Result<Value, Error> {
            self.construct(ErrorPhase::ConstructValue, |context| unsafe {
                ffi::qjs_new_big_int64(context, value)
            })
        }

        pub fn big_uint64(&self, value: u64) -> Result<Value, Error> {
            self.construct(ErrorPhase::ConstructValue, |context| unsafe {
                ffi::qjs_new_big_uint64(context, value)
            })
        }

        pub fn big_int_decimal(&self, decimal: &str) -> Result<Value, Error> {
            if !is_canonical_big_int(decimal) {
                return Err(Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::ConstructValue,
                    "BigInt text must be canonical signed decimal",
                ));
            }
            let mut source = String::new();
            source
                .try_reserve(decimal.len().saturating_add(1))
                .map_err(|_| {
                    Error::bridge(
                        ErrorKind::OutOfMemory,
                        ErrorPhase::ConstructValue,
                        "could not allocate BigInt source",
                    )
                })?;
            source.push_str(decimal);
            source.push('n');
            self.evaluate(
                EvalSource {
                    text: &source,
                    name: Some("<host bigint>"),
                    line_offset: 0,
                },
                EvalOptions::default(),
            )
            .map_err(|mut error| {
                error.phase = ErrorPhase::ConstructValue;
                error
            })
        }

        pub fn string(&self, value: &str) -> Result<Value, Error> {
            self.construct(ErrorPhase::ConstructValue, |context| unsafe {
                ffi::qjs_new_string_utf8(context, value.as_ptr(), value.len())
            })
        }

        pub fn string_utf16(&self, units: &[u16]) -> Result<Value, Error> {
            match String::from_utf16(units) {
                Ok(text) => self.string(&text),
                Err(_) => self.construct(ErrorPhase::ConstructValue, |context| unsafe {
                    ffi::qjs_new_string_utf16(context, units.as_ptr(), units.len())
                }),
            }
        }

        pub fn evaluate(
            &self,
            source: EvalSource<'_>,
            options: EvalOptions,
        ) -> Result<Value, Error> {
            self.reclaim();
            if options.source_type == SourceType::Module && options.top_level_await {
                return Err(Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::Evaluate,
                    "top_level_await is only a classic-script option",
                ));
            }
            let source_name = CString::new(source.name.unwrap_or("<eval>")).map_err(|_| {
                Error::bridge(
                    ErrorKind::InvalidInput,
                    ErrorPhase::Evaluate,
                    "source name contains a NUL byte",
                )
            })?;
            let prefix = usize::try_from(source.line_offset).map_err(int_conversion_error)?;
            let capacity = prefix
                .checked_add(source.text.len())
                .and_then(|length| length.checked_add(1))
                .ok_or_else(|| {
                    Error::bridge(
                        ErrorKind::OutOfMemory,
                        ErrorPhase::Evaluate,
                        "source plus line offset is too large",
                    )
                })?;
            let mut terminated = Vec::new();
            terminated.try_reserve_exact(capacity).map_err(|_| {
                Error::bridge(
                    ErrorKind::OutOfMemory,
                    ErrorPhase::Evaluate,
                    "could not allocate terminated source text",
                )
            })?;
            if prefix > 0 && source.text.starts_with("#!") {
                let hashbang_length = hashbang_end(source.text);
                terminated.extend_from_slice(&source.text.as_bytes()[..hashbang_length]);
                terminated.resize(terminated.len() + prefix, b'\n');
                terminated.extend_from_slice(&source.text.as_bytes()[hashbang_length..]);
            } else {
                terminated.resize(prefix, b'\n');
                terminated.extend_from_slice(source.text.as_bytes());
            }
            let source_length = terminated.len();
            terminated.push(0);

            let mut flags = if options.source_type == SourceType::Module {
                JS_EVAL_TYPE_MODULE
            } else {
                JS_EVAL_TYPE_GLOBAL
            };
            if options.strict {
                flags |= JS_EVAL_FLAG_STRICT;
            }
            if options.backtrace_barrier {
                flags |= JS_EVAL_FLAG_BACKTRACE_BARRIER;
            }
            if options.top_level_await {
                flags |= JS_EVAL_FLAG_ASYNC;
            }

            let mut failure_stage = 0;
            let guard = self.begin();
            let context = self.ctx();
            let raw = unsafe {
                ffi::qjs_eval(
                    context.as_ptr(),
                    terminated.as_ptr(),
                    source_length,
                    source_name.as_ptr(),
                    flags,
                    &raw mut failure_stage,
                )
            };
            let result = NonNull::new(raw)
                .map(|raw| Value::from_raw(Rc::clone(&self.inner), raw))
                .ok_or_else(|| {
                    capture_exception_with_syntax(
                        context,
                        ErrorPhase::Evaluate,
                        failure_stage == QJS_EVAL_FAILURE_COMPILE,
                    )
                });
            guard.finish(result, ErrorPhase::Evaluate)
        }

        pub fn settled_promise_result(&self, promise: &Value) -> Result<Option<Value>, Error> {
            self.reclaim();
            self.ensure_affinity(promise, ErrorPhase::Evaluate)?;
            let guard = self.begin();
            let context = self.ctx();
            let result = match unsafe {
                ffi::qjs_value_promise_state(context.as_ptr(), promise.inner.value.raw.as_ptr())
            } {
                QJS_PROMISE_PENDING => Ok(None),
                state @ (QJS_PROMISE_FULFILLED | QJS_PROMISE_REJECTED) => {
                    let raw = unsafe {
                        ffi::qjs_value_promise_result(
                            context.as_ptr(),
                            promise.inner.value.raw.as_ptr(),
                        )
                    };
                    let value = self.value_or_exception(raw, ErrorPhase::Evaluate)?;
                    if state == QJS_PROMISE_REJECTED {
                        Err(sanitize_exception(
                            context,
                            &value.inner.value,
                            ErrorPhase::Evaluate,
                            false,
                        ))
                    } else {
                        Ok(Some(value))
                    }
                }
                _ => Err(Error::bridge(
                    ErrorKind::TypeMismatch,
                    ErrorPhase::Evaluate,
                    "module evaluation did not return a Promise",
                )),
            };
            guard.finish(result, ErrorPhase::Evaluate)
        }

        pub fn call(
            &self,
            callable: &Value,
            this_value: Option<&Value>,
            arguments: &[Value],
        ) -> Result<Value, Error> {
            self.reclaim();
            self.ensure_affinity(callable, ErrorPhase::Call)?;
            if callable.kind() != ValueKind::Function {
                return Err(Error::bridge(
                    ErrorKind::NotCallable,
                    ErrorPhase::Call,
                    "value is not callable",
                ));
            }
            if let Some(value) = this_value {
                self.ensure_affinity(value, ErrorPhase::Call)?;
            }
            for argument in arguments {
                self.ensure_affinity(argument, ErrorPhase::Call)?;
            }
            if i32::try_from(arguments.len()).is_err() {
                return Err(Error::bridge(
                    ErrorKind::TooManyArguments,
                    ErrorPhase::Call,
                    "argument count exceeds QuickJS's signed-int ABI",
                ));
            }
            let raw_arguments: Vec<*const ffi::QjsValue> = arguments
                .iter()
                .map(|value| value.inner.value.raw.as_ptr().cast_const())
                .collect();
            let guard = self.begin();
            let raw = unsafe {
                ffi::qjs_call(
                    self.ctx().as_ptr(),
                    callable.inner.value.raw.as_ptr(),
                    this_value.map_or(ptr::null(), |value| value.inner.value.raw.as_ptr()),
                    arguments.len(),
                    raw_arguments.as_ptr(),
                )
            };
            let result = self.value_or_exception(raw, ErrorPhase::Call);
            guard.finish(result, ErrorPhase::Call)
        }

        pub fn member(&self, name: &str) -> Result<Member, Error> {
            self.reclaim();
            let context = self.ctx();
            let atom = unsafe { ffi::qjs_atom_new(context.as_ptr(), name.as_ptr(), name.len()) };
            if atom == JS_ATOM_NULL {
                return Err(capture_exception(context, ErrorPhase::ConstructValue));
            }
            Ok(Member {
                atom,
                owner: Rc::clone(&self.inner.runtime),
            })
        }

        pub fn call_member(
            &self,
            target: &Value,
            member: &Member,
            arguments: &[HostArgument<'_>],
        ) -> Result<CallOutcome, Error> {
            self.reclaim();
            self.ensure_affinity(target, ErrorPhase::Call)?;
            if !Rc::ptr_eq(&self.inner.runtime, &member.owner) {
                return Err(Error::bridge(
                    ErrorKind::WrongRealm,
                    ErrorPhase::Call,
                    "member name belongs to a different QuickJS runtime",
                ));
            }
            let count = arguments.len();
            let mut inline = [const { MaybeUninit::<ffi::QjsHostArg>::uninit() }; CALL_INLINE_ARGS];
            let mut spilled: Vec<ffi::QjsHostArg> = Vec::new();
            let slots = if count <= CALL_INLINE_ARGS {
                &mut inline[..count]
            } else {
                spilled.reserve_exact(count);
                &mut spilled.spare_capacity_mut()[..count]
            };
            for (slot, argument) in slots.iter_mut().zip(arguments) {
                slot.write(argument.descriptor());
            }
            let described = slots.as_ptr().cast::<ffi::QjsHostArg>();

            let guard = self.begin();
            let context = self.ctx();
            let mut raw = ptr::null_mut();
            let status = unsafe {
                ffi::qjs_call_member(
                    context.as_ptr(),
                    target.inner.value.raw.as_ptr(),
                    member.atom,
                    count,
                    described,
                    &raw mut raw,
                )
            };
            drop(spilled);
            let result = match status {
                0 => self
                    .value_or_exception(raw, ErrorPhase::Call)
                    .map(CallOutcome::Called),
                1 => Ok(CallOutcome::MemberAbsent),
                _ => Err(capture_exception(context, ErrorPhase::Call)),
            };
            guard.finish(result, ErrorPhase::Call)
        }

        fn construct(
            &self,
            phase: ErrorPhase,
            constructor: impl FnOnce(*mut ffi::QjsContext) -> *mut ffi::QjsValue,
        ) -> Result<Value, Error> {
            let raw = constructor(self.ctx().as_ptr());
            self.value_or_exception(raw, phase)
        }

        fn value_or_exception(
            &self,
            raw: *mut ffi::QjsValue,
            phase: ErrorPhase,
        ) -> Result<Value, Error> {
            NonNull::new(raw)
                .map(|raw| Value::from_raw(Rc::clone(&self.inner), raw))
                .ok_or_else(|| capture_exception(self.ctx(), phase))
        }

        fn ensure_affinity(&self, value: &Value, phase: ErrorPhase) -> Result<(), Error> {
            if Rc::ptr_eq(&self.inner, &value.inner.owner) {
                Ok(())
            } else {
                Err(Error::bridge(
                    ErrorKind::WrongRealm,
                    phase,
                    "value belongs to a different QuickJS realm",
                ))
            }
        }
    }

    pub struct Member {
        atom: u32,
        owner: Rc<RuntimeInner>,
    }

    impl fmt::Debug for Member {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.debug_struct("Member").finish_non_exhaustive()
        }
    }

    impl Drop for Member {
        fn drop(&mut self) {
            unsafe { ffi::qjs_atom_free(self.owner.raw_for_drop().as_ptr(), self.atom) }
        }
    }

    #[derive(Debug)]
    pub enum CallOutcome {
        Called(Value),
        MemberAbsent,
    }

    struct RawValue {
        context: raw_guard::GuardedContext,
        raw: NonNull<ffi::QjsValue>,
    }

    impl Drop for RawValue {
        fn drop(&mut self) {
            unsafe { ffi::qjs_value_free(self.context.raw_for_drop().as_ptr(), self.raw.as_ptr()) }
        }
    }

    impl RawValue {
        const fn new(context: NonNull<ffi::QjsContext>, raw: NonNull<ffi::QjsValue>) -> Self {
            Self {
                context: raw_guard::GuardedContext::new(context),
                raw,
            }
        }

        fn kind(&self, context: NonNull<ffi::QjsContext>) -> ValueKind {
            match unsafe { ffi::qjs_value_kind(context.as_ptr(), self.raw.as_ptr()) } {
                0 => ValueKind::Undefined,
                1 => ValueKind::Null,
                2 => ValueKind::Boolean,
                3 => ValueKind::Number,
                4 => ValueKind::BigInt,
                5 => ValueKind::String,
                6 => ValueKind::Symbol,
                7 => ValueKind::Function,
                8 => ValueKind::Object,
                _ => ValueKind::Other,
            }
        }

        fn as_boolean(&self, context: NonNull<ffi::QjsContext>) -> Option<bool> {
            if self.kind(context) != ValueKind::Boolean {
                return None;
            }
            let mut result = 0;
            let status = unsafe {
                ffi::qjs_value_get_boolean(context.as_ptr(), self.raw.as_ptr(), &raw mut result)
            };
            (status == 0).then_some(result != 0)
        }

        fn as_number(&self, context: NonNull<ffi::QjsContext>) -> Option<f64> {
            if self.kind(context) != ValueKind::Number {
                return None;
            }
            let mut result = 0.0;
            let status = unsafe {
                ffi::qjs_value_get_number(context.as_ptr(), self.raw.as_ptr(), &raw mut result)
            };
            (status == 0).then_some(result)
        }

        fn to_utf16_coerced(&self, context: NonNull<ffi::QjsContext>) -> Result<Vec<u16>, Error> {
            raw_to_utf16(context.as_ptr(), self.raw.as_ptr())
        }

        fn property(&self, context: NonNull<ffi::QjsContext>, name: &str) -> Option<Self> {
            let name = CString::new(name).ok()?;
            let raw = unsafe {
                ffi::qjs_get_property(context.as_ptr(), self.raw.as_ptr(), name.as_ptr())
            };
            if let Some(raw) = NonNull::new(raw) {
                Some(Self::new(context, raw))
            } else {
                unsafe { ffi::qjs_discard_exception(context.as_ptr()) }
                None
            }
        }

        fn property_string(&self, context: NonNull<ffi::QjsContext>, name: &str) -> Option<String> {
            let property = self.property(context, name)?;
            if property.kind(context) != ValueKind::String {
                return None;
            }
            String::from_utf16(&property.to_utf16_coerced(context).ok()?).ok()
        }

        fn property_u32(&self, context: NonNull<ffi::QjsContext>, name: &str) -> Option<u32> {
            let number = self.property(context, name)?.as_number(context)?;
            if number.is_finite() && number >= 0.0 && number <= f64::from(u32::MAX) {
                #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
                Some(number as u32)
            } else {
                None
            }
        }
    }

    struct ValueInner {
        value: RawValue,
        owner: Rc<ContextInner>,
    }

    #[derive(Clone)]
    pub struct Value {
        inner: Rc<ValueInner>,
    }

    impl fmt::Debug for Value {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter
                .debug_struct("Value")
                .field("kind", &self.kind())
                .finish_non_exhaustive()
        }
    }

    impl Value {
        fn from_raw(owner: Rc<ContextInner>, raw: NonNull<ffi::QjsValue>) -> Self {
            let context = owner.ctx();
            Self {
                inner: Rc::new(ValueInner {
                    value: RawValue::new(context, raw),
                    owner,
                }),
            }
        }

        #[must_use]
        pub fn kind(&self) -> ValueKind {
            self.inner.value.kind(self.inner.owner.ctx())
        }

        #[must_use]
        pub fn as_boolean(&self) -> Option<bool> {
            self.inner.value.as_boolean(self.inner.owner.ctx())
        }

        #[must_use]
        pub fn as_number(&self) -> Option<f64> {
            self.inner.value.as_number(self.inner.owner.ctx())
        }

        pub fn to_utf16(&self) -> Result<Vec<u16>, Error> {
            let context = self.inner.owner.ctx();
            if self.inner.value.kind(context) != ValueKind::String {
                return Err(Error::bridge(
                    ErrorKind::TypeMismatch,
                    ErrorPhase::ConvertValue,
                    "value is not a String",
                ));
            }
            self.inner.value.to_utf16_coerced(context)
        }

        pub fn to_big_int_decimal(&self) -> Result<String, Error> {
            let context = self.inner.owner.ctx();
            if self.inner.value.kind(context) != ValueKind::BigInt {
                return Err(Error::bridge(
                    ErrorKind::TypeMismatch,
                    ErrorPhase::ConvertValue,
                    "value is not a BigInt",
                ));
            }
            let units = self.inner.value.to_utf16_coerced(context)?;
            String::from_utf16(&units).map_err(|_| {
                Error::bridge(
                    ErrorKind::Engine,
                    ErrorPhase::ConvertValue,
                    "QuickJS produced non-Unicode BigInt text",
                )
            })
        }
    }

    fn capture_exception(context: NonNull<ffi::QjsContext>, phase: ErrorPhase) -> Error {
        capture_exception_with_syntax(context, phase, false)
    }

    fn capture_exception_with_syntax(
        context: NonNull<ffi::QjsContext>,
        phase: ErrorPhase,
        syntax_is_parse_error: bool,
    ) -> Error {
        let raw = unsafe { ffi::qjs_take_exception(context.as_ptr()) };
        let Some(raw) = NonNull::new(raw) else {
            return Error::bridge(
                ErrorKind::OutOfMemory,
                phase,
                "could not allocate a box for the QuickJS exception",
            );
        };
        sanitize_exception(
            context,
            &RawValue::new(context, raw),
            phase,
            syntax_is_parse_error,
        )
    }

    fn sanitize_exception(
        context: NonNull<ffi::QjsContext>,
        exception: &RawValue,
        phase: ErrorPhase,
        syntax_is_parse_error: bool,
    ) -> Error {
        let name = exception.property_string(context, "name");
        let property_message = exception.property_string(context, "message");
        let stack = exception.property_string(context, "stack");
        let source = exception.property_string(context, "fileName");
        let line = exception.property_u32(context, "lineNumber");
        let column = exception.property_u32(context, "columnNumber");
        let direct_message = if exception.kind(context) == ValueKind::String {
            exception
                .to_utf16_coerced(context)
                .ok()
                .map(|units| String::from_utf16_lossy(&units))
        } else {
            None
        };
        let message = property_message
            .or(direct_message)
            .unwrap_or_else(|| "JavaScript threw a non-Error value".to_owned());
        let kind = match name.as_deref() {
            Some("SyntaxError") if syntax_is_parse_error => ErrorKind::Syntax,
            Some("InternalError") if message.to_ascii_lowercase().contains("out of memory") => {
                ErrorKind::OutOfMemory
            }
            _ => ErrorKind::Exception,
        };
        let location = if source.is_some() || line.is_some() || column.is_some() {
            Some(SourceLocation {
                source,
                line,
                column,
            })
        } else {
            stack.as_deref().and_then(parse_stack_location)
        };
        Error {
            kind,
            phase,
            name,
            message,
            stack,
            location,
        }
    }

    fn parse_stack_location(stack: &str) -> Option<SourceLocation> {
        stack.lines().find_map(|line| {
            let line = line.trim();
            let candidate = line
                .rfind('(')
                .and_then(|open| line.strip_suffix(')').map(|closed| &closed[open + 1..]))
                .or_else(|| line.strip_prefix("at "))?;
            let (source_and_line, column) = candidate.rsplit_once(':')?;
            let (source, line) = source_and_line.rsplit_once(':')?;
            let line = line.parse().ok()?;
            let column = column.parse().ok()?;
            (!source.is_empty()).then(|| SourceLocation {
                source: Some(source.to_owned()),
                line: Some(line),
                column: Some(column),
            })
        })
    }

    fn hashbang_end(source: &str) -> usize {
        source
            .char_indices()
            .find_map(|(offset, character)| match character {
                '\r' => Some(
                    offset
                        + if source.as_bytes().get(offset + 1) == Some(&b'\n') {
                            2
                        } else {
                            1
                        },
                ),
                '\n' => Some(offset + 1),
                '\u{2028}' | '\u{2029}' => Some(offset + character.len_utf8()),
                _ => None,
            })
            .unwrap_or(source.len())
    }

    fn decode_cesu8(encoded: &[u8]) -> Result<Vec<u16>, &'static str> {
        let mut decoded = Vec::with_capacity(encoded.len());
        let mut offset = 0usize;
        while offset < encoded.len() {
            let first = encoded[offset];
            let (unit, width) = if first < 0x80 {
                (u16::from(first), 1)
            } else if first & 0xe0 == 0xc0 {
                if offset + 1 >= encoded.len() || encoded[offset + 1] & 0xc0 != 0x80 {
                    return Err("QuickJS returned malformed two-byte CESU-8");
                }
                let unit = (u16::from(first & 0x1f) << 6) | u16::from(encoded[offset + 1] & 0x3f);
                if unit < 0x80 {
                    return Err("QuickJS returned overlong CESU-8");
                }
                (unit, 2)
            } else if first & 0xf0 == 0xe0 {
                if offset + 2 >= encoded.len()
                    || encoded[offset + 1] & 0xc0 != 0x80
                    || encoded[offset + 2] & 0xc0 != 0x80
                {
                    return Err("QuickJS returned malformed three-byte CESU-8");
                }
                let unit = (u16::from(first & 0x0f) << 12)
                    | (u16::from(encoded[offset + 1] & 0x3f) << 6)
                    | u16::from(encoded[offset + 2] & 0x3f);
                if unit < 0x800 {
                    return Err("QuickJS returned overlong CESU-8");
                }
                (unit, 3)
            } else {
                return Err("QuickJS returned non-CESU-8 string data");
            };
            decoded.push(unit);
            offset += width;
        }
        Ok(decoded)
    }

    fn is_canonical_big_int(value: &str) -> bool {
        let digits = value.strip_prefix('-').unwrap_or(value);
        !digits.is_empty()
            && digits.bytes().all(|byte| byte.is_ascii_digit())
            && (digits == "0" || !digits.starts_with('0'))
            && value != "-0"
    }

    fn int_conversion_error(_: TryFromIntError) -> Error {
        Error::bridge(
            ErrorKind::InvalidInput,
            ErrorPhase::Evaluate,
            "line offset does not fit this platform",
        )
    }

    #[cfg(test)]
    mod tests {
        use std::collections::HashMap;
        use std::sync::mpsc;
        #[cfg(not(target_arch = "wasm32"))]
        use std::time::Instant;
        use std::{panic, thread};

        #[cfg(target_arch = "wasm32")]
        use web_time::Instant;

        use super::*;

        const TEST_EXECUTION_TIMEOUT: Duration = Duration::from_millis(20);
        const TEST_WATCHDOG_TIMEOUT: Duration = Duration::from_secs(3);

        fn single_realm() -> Context {
            Runtime::new()
                .expect("runtime should initialize")
                .create_context()
                .expect("realm should initialize")
        }

        fn runtime_and_realm() -> (Runtime, Context) {
            let runtime = Runtime::new().expect("runtime should initialize");
            let realm = runtime.create_context().expect("realm should initialize");
            (runtime, realm)
        }

        #[test]
        fn memory_usage_counts_the_heap_and_grows_with_what_a_realm_allocates() {
            let (runtime, realm) = runtime_and_realm();
            let before = runtime.memory_usage();
            assert!(before.malloc_size > 0, "{before:?}");
            assert!(before.malloc_count > 0, "{before:?}");
            assert!(before.obj_count > 0, "{before:?}");
            assert!(before.atom_count > 0, "{before:?}");
            realm
                .evaluate(
                    EvalSource::new(
                        "globalThis.kept = Array.from({ length: 10000 }, (_, i) => ({ i, text: 'x' + i }));",
                    ),
                    EvalOptions::default(),
                )
                .expect("the script allocates");
            let after = runtime.memory_usage();
            assert!(
                after.malloc_size > before.malloc_size,
                "{before:?} {after:?}"
            );
            assert!(
                after.obj_count >= before.obj_count + 10_000,
                "{before:?} {after:?}"
            );
            assert!(after.str_count > before.str_count, "{before:?} {after:?}");
            assert!(
                after.array_count > before.array_count,
                "{before:?} {after:?}"
            );
        }

        #[test]
        fn the_gc_threshold_is_the_heap_size_an_allocation_collects_at() {
            let mut runtime = Runtime::with_options(RuntimeOptions {
                gc_threshold: Some(usize::MAX),
                ..RuntimeOptions::default()
            })
            .expect("runtime should initialize");
            let realm = runtime.create_context().expect("realm should initialize");
            let run = |source: &str| {
                realm
                    .evaluate(EvalSource::new(source), EvalOptions::default())
                    .map(drop)
                    .expect("the script runs");
            };
            run("{ const cycle = {}; cycle.self = cycle; globalThis.ref = new WeakRef(cycle); }");
            run("for (let i = 0; i < 100000; i += 1) ({ i });
                 if (ref.deref() === undefined) throw Error('collected above the threshold');");
            runtime.set_gc_threshold(0);
            run("({}); if (ref.deref() !== undefined) throw Error('not collected');");
        }

        fn timed_realm() -> (Runtime, Context) {
            let runtime = Runtime::with_options(RuntimeOptions {
                execution_timeout: Some(TEST_EXECUTION_TIMEOUT),
                ..RuntimeOptions::default()
            })
            .expect("timed runtime should initialize");
            let realm = runtime.create_context().expect("realm should initialize");
            (runtime, realm)
        }

        fn run_with_watchdog<T: Send + 'static>(
            operation: impl FnOnce() -> T + Send + 'static,
        ) -> T {
            let (sender, receiver) = mpsc::sync_channel(1);
            let worker = thread::spawn(move || {
                let outcome = panic::catch_unwind(panic::AssertUnwindSafe(operation));
                let _ = sender.send(outcome);
            });
            let outcome = receiver
                .recv_timeout(TEST_WATCHDOG_TIMEOUT)
                .unwrap_or_else(|error| panic!("QuickJS interrupt watchdog expired: {error}"));
            worker
                .join()
                .expect("watchdog worker should capture its own panic");
            match outcome {
                Ok(value) => value,
                Err(payload) => panic::resume_unwind(payload),
            }
        }

        fn run_with_external_interrupt(
            operation: impl FnOnce(
                &mut Runtime,
                &mut Context,
                mpsc::SyncSender<InterruptHandle>,
            ) -> Error
            + Send
            + 'static,
        ) -> (ErrorKind, ErrorPhase, Option<f64>) {
            let (handle_sender, handle_receiver) = mpsc::sync_channel(1);
            let (result_sender, result_receiver) = mpsc::sync_channel(1);
            let worker = thread::spawn(move || {
                let (mut runtime, mut realm) = runtime_and_realm();
                let error = operation(&mut runtime, &mut realm, handle_sender);
                let reused = realm
                    .evaluate(EvalSource::new("14 * 3"), EvalOptions::default())
                    .expect("realm should remain reusable")
                    .as_number();
                result_sender
                    .send((error.kind, error.phase, reused))
                    .expect("test should receive worker result");
            });
            let handle = handle_receiver
                .recv_timeout(TEST_WATCHDOG_TIMEOUT)
                .expect("worker should publish interrupt handle");
            let request_deadline = Instant::now() + TEST_WATCHDOG_TIMEOUT;
            while !handle.request_interrupt_if_running() {
                assert!(
                    Instant::now() < request_deadline,
                    "JavaScript operation never became interruptible"
                );
                thread::yield_now();
            }
            let result = result_receiver
                .recv_timeout(TEST_WATCHDOG_TIMEOUT)
                .expect("external interruption watchdog expired");
            worker.join().expect("worker should finish cleanly");
            assert!(!handle.request_interrupt_if_running());
            result
        }

        #[test]
        fn evaluates_and_calls_functions() {
            let realm = single_realm();
            let function = realm
                .evaluate(
                    EvalSource::new("(left, right) => left + right"),
                    EvalOptions::default(),
                )
                .unwrap();
            let left = realm.number(20.0).unwrap();
            let right = realm.number(22.0).unwrap();
            let result = realm.call(&function, None, &[left, right]).unwrap();

            assert_eq!(function.kind(), ValueKind::Function);
            assert_eq!(result.as_number(), Some(42.0));
        }

        #[test]
        fn preloaded_modules_support_dynamic_import_and_top_level_await() {
            let (mut runtime, realm) = runtime_and_realm();
            runtime
                .register_module_source("bobcat:answer", "export const answer = 42;")
                .unwrap();
            runtime
                .register_module_source(
                    "app:///entry.js",
                    "import { answer } from 'bobcat:answer';\n\
                     globalThis.answer = await Promise.resolve(answer);",
                )
                .unwrap();

            let evaluation = realm
                .evaluate(
                    EvalSource {
                        text: "await import('app:///entry.js');",
                        name: Some("bobcat:boot"),
                        line_offset: 0,
                    },
                    EvalOptions {
                        source_type: SourceType::Module,
                        ..EvalOptions::default()
                    },
                )
                .expect("boot module should start");
            runtime
                .drain_pending_jobs(&realm)
                .expect("module jobs should settle");
            assert!(
                realm
                    .settled_promise_result(&evaluation)
                    .expect("module evaluation should fulfill")
                    .is_some()
            );
            let answer = realm
                .evaluate(EvalSource::new("globalThis.answer"), EvalOptions::default())
                .unwrap();
            assert_eq!(answer.as_number(), Some(42.0));
        }

        fn import_test_realm() -> (Runtime, Context) {
            let runtime = Runtime::new().unwrap();
            let mut realm = runtime.create_context().unwrap();
            realm.enable_module_loading(|_, name| Ok(name.to_owned()));
            (runtime, realm)
        }

        fn import_eval(realm: &mut Context, source: &str) -> Value {
            realm
                .evaluate(
                    EvalSource {
                        text: source,
                        name: Some("entry"),
                        line_offset: 0,
                    },
                    EvalOptions::default(),
                )
                .unwrap()
        }

        #[test]
        fn deferred_import_fetches_static_graph_and_cycles_before_evaluating() {
            let (mut runtime, mut realm) = import_test_realm();
            import_eval(
                &mut realm,
                r"
                globalThis.runs = 0;
                globalThis.done = false;
                Promise.all([import('a'), import('a')]).then(([a, again]) => {
                    if (a !== again || a.answer() !== 42 || runs !== 1)
                        throw Error('module identity or cycle');
                    done = true;
                });
            ",
            );
            runtime.drain_pending_jobs(&realm).unwrap();
            assert_eq!(realm.take_module_request().as_deref(), Some("a"));
            assert!(realm.take_module_request().is_none());
            realm
                .complete_module(
                    "a",
                    Ok((
                        "a",
                        r"
                import { value } from 'b'; import 'c';
                runs++; export function answer() { return value; }
            ",
                    )),
                )
                .unwrap();
            realm.resume_module_loads().unwrap();
            let mut frontier = [realm.take_module_request(), realm.take_module_request()];
            frontier.sort();
            assert_eq!(frontier, [Some("b".to_owned()), Some("c".to_owned())]);
            assert!(realm.take_module_request().is_none());
            realm
                .complete_module(
                    "b",
                    Ok(("b", "import { answer } from 'a'; export const value = 42;")),
                )
                .unwrap();
            realm.resume_module_loads().unwrap();
            assert!(realm.take_module_request().is_none());
            import_eval(
                &mut realm,
                "if (runs || done) throw Error('evaluated before graph loaded');",
            );
            realm.complete_module("c", Ok(("c", "export {};"))).unwrap();
            realm.resume_module_loads().unwrap();
            runtime.drain_pending_jobs(&realm).unwrap();
            import_eval(
                &mut realm,
                "if (!done) throw Error('import did not finish');",
            );
        }

        #[test]
        fn a_failed_static_resolution_leaves_no_cycle_member_marked_resolved() {
            let (mut runtime, mut realm) = import_test_realm();
            realm
                .complete_module(
                    "a",
                    Ok((
                        "a",
                        "import 'b'; import { c } from 'c'; export const a = c;",
                    )),
                )
                .unwrap();
            realm
                .complete_module("b", Ok(("b", "import 'a'; export const b = 1;")))
                .unwrap();
            let error = realm
                .evaluate(
                    EvalSource {
                        text: "import 'a';",
                        name: Some("entry"),
                        line_offset: 0,
                    },
                    EvalOptions {
                        source_type: SourceType::Module,
                        ..EvalOptions::default()
                    },
                )
                .expect_err("a static import of a pending source cannot wait");
            assert!(
                error.message.contains("could not load module 'c'"),
                "{}",
                error.message
            );
            assert_eq!(realm.take_module_request().as_deref(), Some("c"));
            assert!(realm.take_module_request().is_none());
            realm
                .complete_module("c", Ok(("c", "export const c = 42;")))
                .unwrap();
            import_eval(
                &mut realm,
                "import('b').then(m => globalThis.answer = m.b);",
            );
            runtime.drain_pending_jobs(&realm).unwrap();
            import_eval(
                &mut realm,
                "if (answer !== 1) throw Error('cycle member was left half resolved');",
            );
        }

        #[test]
        fn deferred_import_failure_is_catchable_and_cached_without_poisoning_the_realm() {
            let (mut runtime, mut realm) = import_test_realm();
            import_eval(
                &mut realm,
                "globalThis.caught = 0; import('missing').catch(() => caught++);",
            );
            runtime.drain_pending_jobs(&realm).unwrap();
            assert_eq!(realm.take_module_request().as_deref(), Some("missing"));
            realm
                .complete_module("missing", Err("network failed"))
                .unwrap();
            realm.resume_module_loads().unwrap();
            runtime.drain_pending_jobs(&realm).unwrap();
            import_eval(&mut realm, "import('missing').catch(() => caught++);");
            runtime.drain_pending_jobs(&realm).unwrap();
            assert!(realm.take_module_request().is_none());
            import_eval(
                &mut realm,
                "if (caught !== 2) throw Error('lost rejection');",
            );
        }

        #[test]
        fn deferred_modules_are_local_to_each_realm_and_can_outlive_a_sibling() {
            let (mut runtime, mut first) = import_test_realm();
            let mut second = runtime.create_context().unwrap();
            second.enable_module_loading(|_, name| Ok(name.to_owned()));
            import_eval(&mut first, "import('module');");
            import_eval(
                &mut second,
                "import('module').then(m => globalThis.answer = m.value);",
            );
            runtime.drain_pending_jobs(&second).unwrap();
            assert_eq!(first.take_module_request().as_deref(), Some("module"));
            assert_eq!(second.take_module_request().as_deref(), Some("module"));
            drop(first);
            runtime.run_gc();
            second
                .complete_module("module", Ok(("module", "export const value = 42;")))
                .unwrap();
            second.resume_module_loads().unwrap();
            runtime.drain_pending_jobs(&second).unwrap();
            import_eval(
                &mut second,
                "if (answer !== 42) throw Error('sibling import lost');",
            );
        }

        #[test]
        fn deferred_import_uses_response_url_as_base_and_rejects_attributes() {
            let (mut runtime, mut realm) = import_test_realm();
            realm.enable_module_loading(|base, name| {
                Ok(if name == "child" {
                    format!("{base}/child")
                } else {
                    name.to_owned()
                })
            });
            import_eval(
                &mut realm,
                "import('alias').then(m => globalThis.answer = m.answer);",
            );
            runtime.drain_pending_jobs(&realm).unwrap();
            assert_eq!(realm.take_module_request().as_deref(), Some("alias"));
            realm
                .complete_module(
                    "alias",
                    Ok(("redirected", "export { answer } from 'child';")),
                )
                .unwrap();
            realm.resume_module_loads().unwrap();
            assert_eq!(
                realm.take_module_request().as_deref(),
                Some("redirected/child")
            );
            realm
                .complete_module(
                    "redirected/child",
                    Ok(("redirected/child", "export const answer = 42;")),
                )
                .unwrap();
            realm.resume_module_loads().unwrap();
            runtime.drain_pending_jobs(&realm).unwrap();
            import_eval(
                &mut realm,
                r"
                if (answer !== 42) throw Error('redirect base lost');
                globalThis.rejected = false;
                import('unknown', { with: { type: 'json' } }).catch(error => {
                    if (!(error instanceof TypeError)) throw error;
                    rejected = true;
                });
            ",
            );
            runtime.drain_pending_jobs(&realm).unwrap();
            assert!(realm.take_module_request().is_none());
            import_eval(
                &mut realm,
                "if (!rejected) throw Error('attributes were ignored');",
            );
        }

        #[test]
        fn a_reserved_name_nothing_answers_fails_without_becoming_a_request() {
            let (mut runtime, mut realm) = import_test_realm();
            runtime.reserve_module_prefix("bobcat:").unwrap();
            runtime
                .register_module_source("bobcat:shared", "export const answer = 40;")
                .unwrap();
            realm
                .register_host_module_function("bobcat:native", "two", 0, |_| {
                    Ok(HostValue::Number(2.0))
                })
                .unwrap();
            import_eval(
                &mut realm,
                r"
                globalThis.outcome = 'pending';
                import('bobcat:missing').then(
                    () => { outcome = 'loaded'; },
                    error => { outcome = `${error.name}: ${error.message}`; },
                );
                globalThis.answer = 0;
                Promise.all([import('bobcat:shared'), import('bobcat:native')])
                    .then(([shared, native]) => { answer = shared.answer + native.two(); });
            ",
            );
            runtime.drain_pending_jobs(&realm).unwrap();
            assert!(realm.take_module_request().is_none());
            import_eval(
                &mut realm,
                r#"
                if (outcome !== "ReferenceError: module 'bobcat:missing' is not preloaded")
                    throw Error(outcome);
                if (answer !== 42) throw Error('answer ' + answer);
            "#,
            );
        }

        #[test]
        fn the_shared_object_is_one_reference_while_a_realm_given_it_lives() {
            fn open(runtime: &Runtime) -> Context {
                let mut realm = runtime.create_context().unwrap();
                realm.enable_module_loading(|_, name| Ok(name.to_owned()));
                realm
                    .register_host_module_shared_object("host", "shared")
                    .unwrap();
                realm
            }
            let mut runtime = Runtime::new().unwrap();
            let mut first = open(&runtime);
            let mut second = open(&runtime);
            import_eval(
                &mut first,
                r"import('host').then(({shared}) => {
                    shared.greet = () => 'from first';
                    shared.object = {n: 1};
                    globalThis.shared = shared;
                });",
            );
            runtime.drain_pending_jobs(&first).unwrap();
            import_eval(
                &mut second,
                r"import('host').then(({shared}) => {
                    globalThis.answer = [
                        Object.getPrototypeOf(shared) === null,
                        shared.greet(),
                        shared.object.n,
                    ].join();
                    shared.object.n = 2;
                });",
            );
            runtime.drain_pending_jobs(&second).unwrap();
            assert_eq!(
                string_of(&import_eval(&mut second, "answer")),
                "true,from first,1"
            );
            assert_eq!(
                string_of(&import_eval(&mut first, "String(shared.object.n)")),
                "2"
            );

            drop(first);
            drop(second);
            let mut third = open(&runtime);
            import_eval(
                &mut third,
                r"import('host').then(({shared}) => {
                    globalThis.answer = String(Object.keys(shared).length);
                });",
            );
            runtime.drain_pending_jobs(&third).unwrap();
            assert_eq!(string_of(&import_eval(&mut third, "answer")), "0");
        }

        fn string_of(value: &Value) -> String {
            String::from_utf16(&value.to_utf16().unwrap()).unwrap()
        }

        #[test]
        fn a_registered_root_evaluates_during_its_load() {
            let (mut runtime, mut realm) = import_test_realm();
            runtime
                .register_module_source(
                    "bobcat:root",
                    "globalThis.ran = true;\nexport const url = import.meta.url;",
                )
                .unwrap();
            let load = realm.load_module("bobcat:root").unwrap();
            import_eval(
                &mut realm,
                "if (globalThis.ran !== true) throw Error('the root did not run');",
            );
            runtime.drain_pending_jobs(&realm).unwrap();
            assert!(realm.take_module_request().is_none());
            let namespace = realm
                .settled_promise_result(&load)
                .unwrap()
                .expect("the load settled with the namespace");
            let url = realm.property(&namespace, "url").unwrap();
            assert_eq!(string_of(&url), "bobcat:root");
        }

        #[test]
        fn a_root_without_a_source_is_requested_and_resumed_by_its_completion() {
            let (mut runtime, realm) = import_test_realm();
            let load = realm.load_module("app:///worker.js").unwrap();
            runtime.drain_pending_jobs(&realm).unwrap();
            assert!(
                realm.settled_promise_result(&load).unwrap().is_none(),
                "the load waits for its source"
            );
            assert_eq!(
                realm.take_module_request().as_deref(),
                Some("app:///worker.js")
            );
            assert!(realm.take_module_request().is_none());
            realm
                .complete_module(
                    "app:///worker.js",
                    Ok((
                        "https://cdn.test/worker.js",
                        "export const url = import.meta.url;",
                    )),
                )
                .unwrap();
            realm.resume_module_loads().unwrap();
            runtime.drain_pending_jobs(&realm).unwrap();
            let namespace = realm
                .settled_promise_result(&load)
                .unwrap()
                .expect("the completed root evaluated");
            let url = realm.property(&namespace, "url").unwrap();
            assert_eq!(string_of(&url), "https://cdn.test/worker.js");
        }

        #[test]
        fn a_root_without_a_source_is_refused_where_module_loading_is_not_enabled() {
            let mut runtime = Runtime::new().unwrap();
            let realm = runtime.create_context().unwrap();
            let load = realm.load_module("app:///worker.js").unwrap();
            let reported = runtime
                .drain_pending_jobs(&realm)
                .expect_err("nothing awaits the load");
            assert_eq!(reported.name.as_deref(), Some("ReferenceError"));
            assert!(
                reported
                    .message
                    .contains("'app:///worker.js' is not preloaded"),
                "{}",
                reported.message
            );
            assert!(realm.take_module_request().is_none());
            assert!(realm.settled_promise_result(&load).is_err());
        }

        #[test]
        fn a_root_that_throws_rejects_its_load_and_the_drain_reports_it() {
            let (mut runtime, realm) = import_test_realm();
            realm
                .complete_module(
                    "app:///throws.js",
                    Ok((
                        "app:///throws.js",
                        "export const before = 1;\nthrow new Error('boom');",
                    )),
                )
                .unwrap();
            let load = realm.load_module("app:///throws.js").unwrap();
            let reported = runtime
                .drain_pending_jobs(&realm)
                .expect_err("nothing awaits the load");
            assert_eq!(reported.message, "boom");
            let location = reported.location.expect("the throw has a location");
            assert_eq!(location.source.as_deref(), Some("app:///throws.js"));
            assert_eq!(location.line, Some(2));
            let rejected = realm
                .settled_promise_result(&load)
                .expect_err("the load rejected");
            assert_eq!(rejected.message, "boom");
        }

        #[test]
        fn a_root_that_requires_itself_while_it_loads_is_refused() {
            let source = "import { loadModuleSync } from 'bobcat:module';\n\
                          loadModuleSync('app:///cycle.mjs', 'unread');";
            let (mut runtime, realm, _host) =
                loader_realm(RequireHost::default().module("app:///cycle.mjs", source));
            realm
                .complete_module("app:///cycle.mjs", Ok(("app:///cycle.mjs", source)))
                .unwrap();
            let load = realm.load_module("app:///cycle.mjs").unwrap();
            let reported = runtime
                .drain_pending_jobs(&realm)
                .expect_err("the refused require rejects the load");
            assert!(
                reported.message.contains("app:///cycle.mjs")
                    && reported.message.contains("still evaluating"),
                "{}",
                reported.message
            );
            assert!(realm.settled_promise_result(&load).is_err());
        }

        const REQUIRE_MODULE: &str = "bobcat:module";

        #[derive(Default)]
        struct RequireHost {
            files: HashMap<String, RequiredSource>,
            loads: Vec<String>,
        }

        impl RequireHost {
            fn commonjs(mut self, url: &str, text: &str) -> Self {
                self.files.insert(
                    url.to_owned(),
                    RequiredSource {
                        url: url.to_owned(),
                        body: RequiredBody::Text(Arc::from(text)),
                        kind: RequiredKind::CommonJs,
                    },
                );
                self
            }

            fn redirected(mut self, url: &str, response: &str, text: &str) -> Self {
                self.files.insert(
                    url.to_owned(),
                    RequiredSource {
                        url: response.to_owned(),
                        body: RequiredBody::Text(Arc::from(text)),
                        kind: RequiredKind::CommonJs,
                    },
                );
                self
            }

            fn json(mut self, url: &str, text: &str) -> Self {
                self.files.insert(
                    url.to_owned(),
                    RequiredSource {
                        url: url.to_owned(),
                        body: RequiredBody::Text(Arc::from(text)),
                        kind: RequiredKind::Json,
                    },
                );
                self
            }

            fn module(mut self, url: &str, text: &str) -> Self {
                self.files.insert(
                    url.to_owned(),
                    RequiredSource {
                        url: url.to_owned(),
                        body: RequiredBody::Text(Arc::from(text)),
                        kind: RequiredKind::Module,
                    },
                );
                self
            }

            fn redirected_module(mut self, url: &str, response: &str, text: &str) -> Self {
                self.files.insert(
                    url.to_owned(),
                    RequiredSource {
                        url: response.to_owned(),
                        body: RequiredBody::Text(Arc::from(text)),
                        kind: RequiredKind::Module,
                    },
                );
                self
            }

            fn detected(mut self, url: &str, text: &str) -> Self {
                self.files.insert(
                    url.to_owned(),
                    RequiredSource {
                        url: url.to_owned(),
                        body: RequiredBody::Text(Arc::from(text)),
                        kind: RequiredKind::Detect,
                    },
                );
                self
            }

            fn load(&mut self, url: &str) -> Result<RequiredSource, String> {
                self.loads.push(url.to_owned());
                self.files
                    .get(url)
                    .cloned()
                    .ok_or_else(|| format!("no such file: {url}"))
            }
        }

        fn install_loader(realm: &mut Context, host: &Rc<RefCell<RequireHost>>) {
            let host = Rc::clone(host);
            realm
                .register_synchronous_loader(REQUIRE_MODULE, "loadModuleSync", move |url| {
                    host.borrow_mut().load(url)
                })
                .expect("the realm takes the loader");
        }

        fn loader_realm(host: RequireHost) -> (Runtime, Context, Rc<RefCell<RequireHost>>) {
            let runtime = Runtime::new().unwrap();
            let mut realm = runtime.create_context().unwrap();
            let host = Rc::new(RefCell::new(host));
            install_loader(&mut realm, &host);
            (runtime, realm, host)
        }

        fn run_module(
            runtime: &mut Runtime,
            realm: &mut Context,
            name: &str,
            source: &str,
        ) -> Result<(), Error> {
            let evaluation = realm.evaluate(
                EvalSource {
                    text: source,
                    name: Some(name),
                    line_offset: 0,
                },
                EvalOptions {
                    source_type: SourceType::Module,
                    ..EvalOptions::default()
                },
            )?;
            let outcome = runtime
                .drain_pending_jobs(realm)
                .and_then(|_| realm.settled_promise_result(&evaluation));
            match outcome {
                Ok(settled) => {
                    assert!(settled.is_some(), "the module never settled");
                    Ok(())
                }
                Err(error) => {
                    runtime.discard_unhandled_rejections(realm);
                    Err(error)
                }
            }
        }

        fn run_loader(
            runtime: &mut Runtime,
            realm: &mut Context,
            name: &str,
            body: &str,
        ) -> Result<(), Error> {
            let source = format!(
                "import {{ loadModuleSync }} from '{REQUIRE_MODULE}';\n\
                 {body}"
            );
            run_module(runtime, realm, name, &source)
        }

        fn run_script(runtime: &mut Runtime, realm: &mut Context, body: &str) -> Result<(), Error> {
            run_module(
                runtime,
                realm,
                "install",
                &format!(
                    "import {{ loadModuleSync }} from '{REQUIRE_MODULE}';\n\
                     globalThis.loadModuleSync = loadModuleSync;"
                ),
            )?;
            realm
                .evaluate(EvalSource::new(body), EvalOptions::default())
                .map(|_| ())
        }

        #[test]
        fn a_commonjs_load_answers_a_function_of_the_parameters_it_was_given() {
            let (mut runtime, mut realm, host) = loader_realm(RequireHost::default().commonjs(
                "app:///a.cjs",
                "return [this.tag, first, second, third].join(':');",
            ));
            run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "const loaded = loadModuleSync('app:///a.cjs', 'first, second, third');\n\
                 if (loaded.kind !== 'commonjs') throw Error('kind ' + loaded.kind);\n\
                 if (loaded.url !== 'app:///a.cjs') throw Error('url ' + loaded.url);\n\
                 if (typeof loaded.value !== 'function') throw Error('not a function');\n\
                 if (loaded.value.length !== 3) throw Error('length ' + loaded.value.length);\n\
                 const answer = loaded.value.call({ tag: 'receiver' }, 1, 2, 3);\n\
                 if (answer !== 'receiver:1:2:3') throw Error('answer ' + answer);",
            )
            .unwrap();
            assert_eq!(host.borrow().loads, ["app:///a.cjs"]);
        }

        #[test]
        fn the_answer_reports_the_url_the_load_came_from() {
            let (mut runtime, mut realm, _host) = loader_realm(RequireHost::default().redirected(
                "app:///alias",
                "https://cdn.test/deep/real.cjs",
                "return value;",
            ));
            run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "const loaded = loadModuleSync('app:///alias', 'value');\n\
                 if (loaded.url !== 'https://cdn.test/deep/real.cjs')\n\
                   throw Error('url ' + loaded.url);\n\
                 if (loaded.value('answer') !== 'answer') throw Error('value');",
            )
            .unwrap();
        }

        #[test]
        fn a_json_load_answers_the_parsed_value() {
            let (mut runtime, mut realm, _host) = loader_realm(
                RequireHost::default()
                    .json("app:///config.json", r#"{"answer": 42, "list": [1, 2]}"#)
                    .json("app:///broken.json", "{"),
            );
            run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "const loaded = loadModuleSync('app:///config.json', 'unread');\n\
                 if (loaded.kind !== 'json') throw Error('kind ' + loaded.kind);\n\
                 if (loaded.url !== 'app:///config.json') throw Error('url ' + loaded.url);\n\
                 if (loaded.value.answer !== 42 || loaded.value.list[1] !== 2)\n\
                   throw Error('parsed');\n\
                 let name;\n\
                 try { loadModuleSync('app:///broken.json', 'unread'); }\n\
                 catch (error) { name = error.name; }\n\
                 if (name !== 'SyntaxError') throw Error('threw ' + name);",
            )
            .unwrap();
        }

        #[test]
        fn a_load_failure_is_an_error_naming_the_url() {
            let (mut runtime, mut realm, _host) = loader_realm(RequireHost::default());
            let error = run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "loadModuleSync('app:///missing.cjs', 'exports');",
            )
            .expect_err("a file the host does not serve");
            assert_eq!(error.name.as_deref(), Some("Error"));
            assert!(
                error.message.contains("app:///missing.cjs")
                    && error.message.contains("no such file"),
                "{}",
                error.message
            );
        }

        #[test]
        fn a_syntax_error_names_the_response_url_and_the_line_in_the_file() {
            let (mut runtime, mut realm, _host) = loader_realm(RequireHost::default().redirected(
                "app:///alias",
                "app:///broken.cjs",
                "const fine = 1;\n\nfunction ( {",
            ));
            let error = run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "loadModuleSync('app:///alias', 'exports');",
            )
            .expect_err("a file that does not parse");
            assert_eq!(error.name.as_deref(), Some("SyntaxError"));
            let location = error.location.expect("a parse failure has a location");
            assert_eq!(location.source.as_deref(), Some("app:///broken.cjs"));
            assert_eq!(location.line, Some(3));
        }

        #[test]
        fn a_throw_reports_the_line_it_is_on_in_the_file() {
            let (mut runtime, mut realm, _host) = loader_realm(
                RequireHost::default().commonjs("app:///throws.cjs", "\n\n\nthrow Error('deep');"),
            );
            let error = run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "loadModuleSync('app:///throws.cjs', 'exports').value();",
            )
            .expect_err("a body that throws");
            assert_eq!(error.message, "deep");
            let location = error.location.expect("a throw has a location");
            assert_eq!(location.source.as_deref(), Some("app:///throws.cjs"));
            assert_eq!(location.line, Some(4));
        }

        #[test]
        fn a_file_that_closes_the_wrapper_early_runs_after_its_load_is_read() {
            let (mut runtime, mut realm, host) = loader_realm(
                RequireHost::default()
                    .redirected(
                        "app:///early.cjs",
                        "https://cdn.test/early.cjs",
                        "}); globalThis.inner = globalThis.nested('app:///other.cjs');\n\
                         (function (a, b) { return a + b;",
                    )
                    .commonjs("app:///other.cjs", "return 'other';")
                    .commonjs("app:///after.cjs", "return 'after';"),
            );
            run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "globalThis.nested = url => loadModuleSync(url, 'exports');\n\
                 const outer = loadModuleSync('app:///early.cjs', 'a, b');\n\
                 if (globalThis.inner === undefined)\n\
                   throw Error('the escaped statement did not run');\n\
                 if (globalThis.inner.url !== 'app:///other.cjs')\n\
                   throw Error('nested url ' + globalThis.inner.url);\n\
                 if (outer.url !== 'https://cdn.test/early.cjs')\n\
                   throw Error('outer url ' + outer.url);\n\
                 if (outer.value(2, 3) !== 5) throw Error('outer value');\n\
                 if (loadModuleSync('app:///after.cjs', 'exports').value() !== 'after')\n\
                   throw Error('the realm is broken');",
            )
            .unwrap();
            assert_eq!(
                host.borrow().loads,
                ["app:///early.cjs", "app:///other.cjs", "app:///after.cjs"],
                "the escaped load is served like any other"
            );
        }

        #[test]
        fn a_realm_releases_its_loader_when_it_is_dropped() {
            let live = Rc::new(());
            let (mut runtime, mut realm, host) =
                loader_realm(RequireHost::default().commonjs("app:///held.cjs", "return 42;"));
            let held = Rc::clone(&live);
            realm
                .register_host_module_function(REQUIRE_MODULE, "held", 0, move |_| {
                    let _ = &held;
                    Ok(HostValue::Undefined)
                })
                .unwrap();
            run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "globalThis.kept = loadModuleSync('app:///held.cjs', 'exports');\n\
                 if (globalThis.kept.value() !== 42) throw Error('value');",
            )
            .unwrap();
            drop(realm);
            runtime.run_gc();
            assert_eq!(Rc::strong_count(&live), 1);
            assert_eq!(Rc::strong_count(&host), 1);
        }

        #[test]
        fn a_realm_takes_one_synchronous_loader() {
            let (mut runtime, mut realm, host) =
                loader_realm(RequireHost::default().commonjs("app:///a.cjs", "return 42;"));
            let refused = realm
                .register_synchronous_loader(REQUIRE_MODULE, "loadAgainSync", |_| {
                    Err("the second host answers nothing".to_owned())
                })
                .expect_err("a realm takes one loader");
            assert_eq!(refused.kind, ErrorKind::InvalidInput);
            run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "if (loadModuleSync('app:///a.cjs', 'exports').value() !== 42)\n\
                   throw Error('the first export lost its host');",
            )
            .unwrap();
            assert_eq!(host.borrow().loads, ["app:///a.cjs"]);
        }

        #[test]
        fn a_module_load_answers_the_namespace_it_evaluated_to() {
            let (mut runtime, mut realm, host) = loader_realm(RequireHost::default().module(
                "app:///a.mjs",
                "export const answer = 42;\nexport default 'default';",
            ));
            run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "const loaded = loadModuleSync('app:///a.mjs', 'unread');\n\
                 if (loaded.kind !== 'module') throw Error('kind ' + loaded.kind);\n\
                 if (loaded.url !== 'app:///a.mjs') throw Error('url ' + loaded.url);\n\
                 if (loaded.value.answer !== 42) throw Error('answer');\n\
                 if (loaded.value.default !== 'default') throw Error('default');",
            )
            .unwrap();
            assert_eq!(host.borrow().loads, ["app:///a.mjs"]);
        }

        #[test]
        fn a_module_load_reads_no_parameter_list() {
            let (mut runtime, mut realm, _host) = loader_realm(
                RequireHost::default().module("app:///a.mjs", "export const answer = 42;"),
            );
            run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "const loaded = loadModuleSync('app:///a.mjs', '!!! not a parameter list');\n\
                 if (loaded.value.answer !== 42) throw Error('answer');",
            )
            .unwrap();
        }

        #[test]
        fn an_import_chain_loads_each_module_once_through_the_loader() {
            let (mut runtime, mut realm, host) = loader_realm(
                RequireHost::default()
                    .module(
                        "app:///a.mjs",
                        "import { b } from './b.mjs';\n\
                         globalThis.order = (globalThis.order ?? '') + 'a';\n\
                         export const a = b + 1;",
                    )
                    .module(
                        "app:///b.mjs",
                        "import { c } from './c.mjs';\n\
                         import { c as again } from './c.mjs';\n\
                         globalThis.order = (globalThis.order ?? '') + 'b';\n\
                         export const b = c + again;",
                    )
                    .module(
                        "app:///c.mjs",
                        "globalThis.order = (globalThis.order ?? '') + 'c';\n\
                         export const c = 20;",
                    ),
            );
            run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "const loaded = loadModuleSync('app:///a.mjs', 'unread');\n\
                 if (loaded.value.a !== 41) throw Error('a ' + loaded.value.a);\n\
                 if (globalThis.order !== 'cba') throw Error('order ' + globalThis.order);",
            )
            .unwrap();
            assert_eq!(
                host.borrow().loads,
                ["app:///a.mjs", "app:///b.mjs", "app:///c.mjs"],
                "each module is asked for once, as its importer is compiled"
            );
        }

        #[test]
        fn a_loader_is_entered_again_while_the_module_it_answered_compiles() {
            let runtime = Runtime::new().unwrap();
            let mut realm = runtime.create_context().unwrap();
            let mut runtime = runtime;
            let mut entered = 0usize;
            realm
                .register_synchronous_loader(REQUIRE_MODULE, "loadModuleSync", move |url| {
                    entered += 1;
                    let text = match url {
                        "app:///a.mjs" => "import './b.mjs';\nexport const a = 1;",
                        "app:///b.mjs" => "export const b = 2;",
                        _ => return Err(format!("no such file: {url}")),
                    };
                    Ok(RequiredSource {
                        url: url.to_owned(),
                        body: RequiredBody::Text(Arc::from(format!(
                            "{text}\nexport const entered = {entered};"
                        ))),
                        kind: RequiredKind::Module,
                    })
                })
                .expect("the realm takes the loader");
            run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "const loaded = loadModuleSync('app:///a.mjs', 'unread');\n\
                 if (loaded.value.entered !== 1) throw Error('outer ' + loaded.value.entered);\n\
                 const inner = loadModuleSync('app:///b.mjs', 'unread');\n\
                 if (inner.value.entered !== 2) throw Error('inner ' + inner.value.entered);",
            )
            .unwrap();
        }

        #[test]
        fn an_inline_import_resolves_through_this_realms_normalizer() {
            let (mut runtime, mut realm, host) = loader_realm(
                RequireHost::default()
                    .module("app:///deep/a.mjs", "export { b } from './b.mjs';")
                    .module("app:///deep/b.mjs", "export const b = 42;"),
            );
            realm.enable_module_loading(|base, name| match name.strip_prefix("./") {
                Some(relative) => match base.rfind('/') {
                    Some(slash) => Ok(format!("{}{relative}", &base[..=slash])),
                    None => Err(format!("cannot resolve '{name}' from '{base}'")),
                },
                None => Ok(name.to_owned()),
            });
            run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "const loaded = loadModuleSync('app:///deep/a.mjs', 'unread');\n\
                 if (loaded.value.b !== 42) throw Error('b ' + loaded.value.b);",
            )
            .unwrap();
            assert_eq!(
                host.borrow().loads,
                ["app:///deep/a.mjs", "app:///deep/b.mjs"]
            );
        }

        #[test]
        fn a_required_module_links_a_native_module_of_this_realm() {
            let (mut runtime, mut realm, host) = loader_realm(RequireHost::default().module(
                "app:///a.mjs",
                "import { answer } from 'bobcat:native';\nexport const a = answer();",
            ));
            realm
                .register_host_module_function("bobcat:native", "answer", 0, |_| {
                    Ok(HostValue::Number(42.0))
                })
                .unwrap();
            run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "const loaded = loadModuleSync('app:///a.mjs', 'unread');\n\
                 if (loaded.value.a !== 42) throw Error('a ' + loaded.value.a);",
            )
            .unwrap();
            assert_eq!(host.borrow().loads, ["app:///a.mjs"]);
        }

        #[test]
        fn an_import_the_host_refuses_fails_the_require_that_linked_it() {
            let (mut runtime, mut realm, _host) = loader_realm(
                RequireHost::default().module("app:///a.mjs", "import './missing.mjs';"),
            );
            let error = run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "loadModuleSync('app:///a.mjs', 'unread');",
            )
            .expect_err("an import of a file the host does not serve");
            assert_eq!(error.name.as_deref(), Some("ReferenceError"));
            assert!(
                error.message.contains("app:///missing.mjs")
                    && error.message.contains("no such file"),
                "{}",
                error.message
            );
        }

        #[test]
        fn a_required_module_that_imports_an_unanswered_reserved_name_fails_locally() {
            let (mut runtime, mut realm, host) = loader_realm(
                RequireHost::default().module("app:///a.mjs", "import 'bobcat:missing';"),
            );
            runtime.reserve_module_prefix("bobcat:").unwrap();
            let error = run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "loadModuleSync('app:///a.mjs', 'unread');",
            )
            .expect_err("an import of a reserved name nothing answers");
            assert_eq!(error.name.as_deref(), Some("ReferenceError"));
            assert!(
                error.message.contains("'bobcat:missing' is not preloaded"),
                "{}",
                error.message
            );
            assert_eq!(host.borrow().loads, ["app:///a.mjs"]);
        }

        #[test]
        fn a_synchronous_load_of_a_reserved_name_never_reaches_the_loader() {
            let (mut runtime, mut realm, host) = loader_realm(
                RequireHost::default().commonjs("bobcat:missing", "exports.answer = 42;"),
            );
            runtime.reserve_module_prefix("bobcat:").unwrap();
            let error = run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "loadModuleSync('bobcat:missing', 'unread');",
            )
            .expect_err("a load of a reserved name nothing answers");
            assert_eq!(error.name.as_deref(), Some("ReferenceError"));
            assert!(
                error.message.contains("'bobcat:missing' is not preloaded"),
                "{}",
                error.message
            );
            assert_eq!(host.borrow().loads, [] as [String; 0]);
        }

        #[test]
        fn a_modules_import_meta_url_is_the_url_it_answered_from() {
            let (mut runtime, mut realm, _host) =
                loader_realm(RequireHost::default().redirected_module(
                    "app:///alias",
                    "https://cdn.test/deep/real.mjs",
                    "export const url = import.meta.url;",
                ));
            run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "const loaded = loadModuleSync('app:///alias', 'unread');\n\
                 if (loaded.url !== 'https://cdn.test/deep/real.mjs')\n\
                   throw Error('url ' + loaded.url);\n\
                 if (loaded.value.url !== 'https://cdn.test/deep/real.mjs')\n\
                   throw Error('import.meta.url ' + loaded.value.url);",
            )
            .unwrap();
        }

        #[test]
        fn detection_reads_the_text_the_host_would_not_name() {
            let (mut runtime, mut realm, _host) = loader_realm(
                RequireHost::default()
                    .detected("app:///module.js", "export const answer = 42;")
                    .detected("app:///imports.js", "import './module.js';\nexport {};")
                    .detected("app:///script.js", "exports.answer = 42;")
                    .detected(
                        "app:///dynamic.js",
                        "exports.later = () => import('./x.js');",
                    ),
            );
            run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "const module = loadModuleSync('app:///module.js', 'exports');\n\
                 if (module.kind !== 'module') throw Error('export ' + module.kind);\n\
                 if (module.value.answer !== 42) throw Error('answer');\n\
                 const imports = loadModuleSync('app:///imports.js', 'exports');\n\
                 if (imports.kind !== 'module') throw Error('import ' + imports.kind);\n\
                 const script = loadModuleSync('app:///script.js', 'exports');\n\
                 if (script.kind !== 'commonjs') throw Error('plain ' + script.kind);\n\
                 if (typeof script.value !== 'function') throw Error('not a wrapper');\n\
                 const dynamic = loadModuleSync('app:///dynamic.js', 'exports');\n\
                 if (dynamic.kind !== 'commonjs') throw Error('dynamic ' + dynamic.kind);",
            )
            .unwrap();
        }

        #[test]
        fn a_module_that_awaits_at_its_top_level_is_refused() {
            let (mut runtime, mut realm, _host) = loader_realm(
                RequireHost::default()
                    .module(
                        "app:///slow.mjs",
                        "await Promise.resolve();\nexport const a = 1;",
                    )
                    .module(
                        "app:///deep.mjs",
                        "await Promise.resolve();\nexport const c = 3;",
                    )
                    .module(
                        "app:///importer.mjs",
                        "import './deep.mjs';\nexport const b = 2;",
                    ),
            );
            let error = run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "loadModuleSync('app:///slow.mjs', 'unread');",
            )
            .expect_err("a module that awaits at its top level");
            assert_eq!(error.name.as_deref(), Some("Error"));
            assert!(
                error.message.contains("app:///slow.mjs")
                    && error.message.contains("top-level await"),
                "{}",
                error.message
            );

            let error = run_loader(
                &mut runtime,
                &mut realm,
                "second",
                "loadModuleSync('app:///importer.mjs', 'unread');",
            )
            .expect_err("a module whose import awaits at its top level");
            assert!(
                error.message.contains("top-level await"),
                "{}",
                error.message
            );
        }

        #[test]
        fn a_caught_module_throw_leaves_no_rejection_behind() {
            for (name, text) in [
                ("app:///plain.mjs", "throw Error('boom');"),
                (
                    "app:///graph.mjs",
                    "import 'app:///inner.mjs';\nthrow Error('outer');",
                ),
                ("app:///deep.mjs", "import 'app:///throws.mjs';"),
            ] {
                let (mut runtime, mut realm, _host) = loader_realm(
                    RequireHost::default()
                        .module(name, text)
                        .module("app:///inner.mjs", "export {};")
                        .module("app:///throws.mjs", "throw Error('deep');"),
                );
                let error = run_loader(
                    &mut runtime,
                    &mut realm,
                    "entry",
                    &format!(
                        "try {{ loadModuleSync('{name}', 'unread'); throw Error('not thrown'); }}\n\
                         catch (error) {{ if (error.message === 'not thrown') throw error; }}\n\
                         Promise.reject(Error('unrelated'));"
                    ),
                )
                .expect_err("the unrelated rejection is left");
                assert_eq!(error.message, "unrelated", "{name}");
            }
        }

        #[test]
        fn a_module_that_throws_rethrows_without_running_again() {
            let (mut runtime, mut realm, host) = loader_realm(RequireHost::default().module(
                "app:///boom.mjs",
                "globalThis.runs = (globalThis.runs ?? 0) + 1;\nthrow Error('boom');",
            ));
            let error = run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "loadModuleSync('app:///boom.mjs', 'unread');",
            )
            .expect_err("a module body that throws");
            assert_eq!(error.message, "boom");
            assert_eq!(
                runtime.take_unhandled_rejection(&realm),
                None,
                "the throw is the report: the evaluation promise is not a second one"
            );
            let error = run_loader(
                &mut runtime,
                &mut realm,
                "again",
                "loadModuleSync('app:///boom.mjs', 'unread');",
            )
            .expect_err("the same failure");
            assert_eq!(error.message, "boom");
            assert_eq!(
                host.borrow().loads,
                ["app:///boom.mjs"],
                "the module this realm has is not loaded again"
            );
            let runs = realm
                .evaluate(EvalSource::new("globalThis.runs"), EvalOptions::default())
                .unwrap();
            assert_eq!(runs.as_number(), Some(1.0));
        }

        #[test]
        fn a_module_an_import_already_loaded_is_answered_from_its_instance() {
            let host = Rc::new(RefCell::new(RequireHost::default()));
            let runtime = Runtime::new().unwrap();
            let mut realm = runtime.create_context().unwrap();
            let mut runtime = runtime;
            realm.enable_module_loading(|_, name| Ok(name.to_owned()));
            install_loader(&mut realm, &host);
            realm
                .complete_module(
                    "app:///shared.mjs",
                    Ok((
                        "app:///shared.mjs",
                        "globalThis.runs = (globalThis.runs ?? 0) + 1;\n\
                         export const answer = 42;",
                    )),
                )
                .unwrap();
            run_module(
                &mut runtime,
                &mut realm,
                "entry",
                "import { answer } from 'app:///shared.mjs';\n\
                 globalThis.imported = answer;",
            )
            .unwrap();
            run_script(
                &mut runtime,
                &mut realm,
                "const loaded = globalThis.loadModuleSync('app:///shared.mjs', 'unread');\n\
                 if (loaded.kind !== 'module') throw Error('kind ' + loaded.kind);\n\
                 if (loaded.url !== 'app:///shared.mjs') throw Error('url ' + loaded.url);\n\
                 if (loaded.value.answer !== 42) throw Error('answer');\n\
                 if (globalThis.imported !== 42) throw Error('imported');\n\
                 if (globalThis.runs !== 1) throw Error('runs ' + globalThis.runs);",
            )
            .unwrap();
            assert!(
                host.borrow().loads.is_empty(),
                "a module this realm has is not asked of the host again"
            );
        }

        #[test]
        fn an_import_still_being_fetched_is_answered_by_the_link_that_needs_it() {
            let host = Rc::new(RefCell::new(
                RequireHost::default()
                    .module("app:///pending.mjs", "export const answer = 42;")
                    .module(
                        "app:///wants.mjs",
                        "export { answer } from './pending.mjs';",
                    ),
            ));
            let runtime = Runtime::new().unwrap();
            let mut realm = runtime.create_context().unwrap();
            let mut runtime = runtime;
            realm.enable_module_loading(|base, name| match name.strip_prefix("./") {
                Some(relative) => match base.rfind('/') {
                    Some(slash) => Ok(format!("{}{relative}", &base[..=slash])),
                    None => Err(format!("cannot resolve '{name}' from '{base}'")),
                },
                None => Ok(name.to_owned()),
            });
            install_loader(&mut realm, &host);
            run_module(
                &mut runtime,
                &mut realm,
                "entry",
                "import('app:///pending.mjs').then((ns) => {\n\
                   globalThis.imported = ns.answer;\n\
                 });",
            )
            .unwrap();
            assert_eq!(
                realm.take_module_request().as_deref(),
                Some("app:///pending.mjs"),
                "the host was asked for it and has not answered yet"
            );

            run_script(
                &mut runtime,
                &mut realm,
                "const loaded = globalThis.loadModuleSync('app:///wants.mjs', 'unread');\n\
                 if (loaded.value.answer !== 42) throw Error('answer');",
            )
            .unwrap();
            assert_eq!(
                host.borrow().loads,
                ["app:///wants.mjs", "app:///pending.mjs"],
                "the link asked the same loader for the import it needed"
            );

            realm
                .complete_module(
                    "app:///pending.mjs",
                    Ok(("app:///pending.mjs", "export const answer = 0;")),
                )
                .expect("the fetch that landed second has nothing left to supply");
            realm.resume_module_loads().unwrap();
            runtime.drain_pending_jobs(&realm).unwrap();
            let imported = realm
                .evaluate(
                    EvalSource::new("globalThis.imported"),
                    EvalOptions::default(),
                )
                .unwrap();
            assert_eq!(
                imported.as_number(),
                Some(42.0),
                "the import resolved to the module the link made"
            );
        }

        #[test]
        fn a_url_recorded_as_a_failed_load_fails_the_require_with_it() {
            let (mut runtime, mut realm, host) = loader_realm(
                RequireHost::default().module("app:///gone.mjs", "export const a = 1;"),
            );
            realm
                .complete_module("app:///gone.mjs", Err("the page has no such file"))
                .unwrap();
            let error = run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "loadModuleSync('app:///gone.mjs', 'unread');",
            )
            .expect_err("a URL this realm has recorded a failure for");
            assert!(
                error.message.contains("the page has no such file"),
                "{}",
                error.message
            );
            assert_eq!(host.borrow().loads, ["app:///gone.mjs"]);
        }

        #[test]
        fn completing_a_name_twice_leaves_the_first_source_standing() {
            let (_runtime, realm, _host) = loader_realm(RequireHost::default());
            realm
                .complete_module("app:///a.mjs", Ok(("app:///a.mjs", "export const a = 1;")))
                .unwrap();
            realm
                .complete_module(
                    "app:///a.mjs",
                    Ok(("app:///other.mjs", "export const a = 2;")),
                )
                .expect("a second answer for one name is not an error");
            let refused = realm.complete_module("app:///a.mjs", Err("too late")).err();
            assert!(refused.is_none(), "a late failure is not one either");
        }

        #[test]
        fn a_module_that_requires_itself_while_it_evaluates_is_refused() {
            let (mut runtime, mut realm, _host) = loader_realm(RequireHost::default().module(
                "app:///cycle.mjs",
                "import { loadModuleSync } from 'bobcat:module';\n\
                 loadModuleSync('app:///cycle.mjs', 'unread');\n\
                 export const a = 1;",
            ));
            let error = run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "loadModuleSync('app:///cycle.mjs', 'unread');",
            )
            .expect_err("a module that requires itself");
            assert!(
                error.message.contains("app:///cycle.mjs")
                    && error.message.contains("still evaluating"),
                "{}",
                error.message
            );
        }

        #[test]
        fn an_import_cycle_inside_one_require_links_as_it_always_does() {
            let (mut runtime, mut realm, host) = loader_realm(
                RequireHost::default()
                    .module(
                        "app:///a.mjs",
                        "import { b } from './b.mjs';\nexport function a() { return 'a' + b(); }",
                    )
                    .module(
                        "app:///b.mjs",
                        "import { a } from './a.mjs';\n\
                         export function b() { return 'b'; }\n\
                         export const sawA = typeof a;",
                    ),
            );
            run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "const loaded = loadModuleSync('app:///a.mjs', 'unread');\n\
                 if (loaded.value.a() !== 'ab') throw Error('a ' + loaded.value.a());",
            )
            .unwrap();
            assert_eq!(host.borrow().loads, ["app:///a.mjs", "app:///b.mjs"]);
        }

        #[test]
        fn a_namespace_carries_an_export_named_module_exports() {
            let (mut runtime, mut realm, _host) = loader_realm(RequireHost::default().module(
                "app:///named.mjs",
                "const value = { answer: 42 };\nexport { value as 'module.exports' };",
            ));
            run_loader(
                &mut runtime,
                &mut realm,
                "entry",
                "const loaded = loadModuleSync('app:///named.mjs', 'unread');\n\
                 if (!Object.hasOwn(loaded.value, 'module.exports'))\n\
                   throw Error('no such export');\n\
                 if (loaded.value['module.exports'].answer !== 42) throw Error('answer');",
            )
            .unwrap();
        }

        #[test]
        fn every_source_module_knows_the_url_it_was_loaded_from() {
            let (mut runtime, mut realm) = import_test_realm();
            runtime
                .register_module_source("bobcat:shared", "export const url = import.meta.url;")
                .unwrap();
            realm
                .complete_module(
                    "app:///requested.js",
                    Ok(("app:///response.js", "export const url = import.meta.url;")),
                )
                .unwrap();
            run_module(
                &mut runtime,
                &mut realm,
                "bobcat:boot",
                "import { url as shared } from 'bobcat:shared';\n\
                 import { url as local } from 'app:///requested.js';\n\
                 if (import.meta.url !== 'bobcat:boot') throw Error('eval ' + import.meta.url);\n\
                 if (shared !== 'bobcat:shared') throw Error('shared ' + shared);\n\
                 if (local !== 'app:///response.js') throw Error('local ' + local);",
            )
            .unwrap();
        }

        #[test]
        fn realm_local_sources_cannot_shadow_shared_or_native_modules() {
            let (mut runtime, realm) = import_test_realm();
            runtime
                .register_module_source("shared", "export {};")
                .unwrap();
            assert!(
                realm
                    .complete_module("shared", Ok(("shared", "export {};")))
                    .is_err()
            );
            realm
                .register_host_module_function("host", "call", 0, |_| Ok(HostValue::Undefined))
                .unwrap();
            assert!(
                realm
                    .complete_module("host", Ok(("host", "export {};")))
                    .is_err()
            );
            realm
                .complete_module("local", Ok(("local", "export {};")))
                .unwrap();
            assert!(
                realm
                    .register_host_module_function("local", "call", 0, |_| Ok(HostValue::Undefined))
                    .is_err()
            );
        }

        #[test]
        fn imported_module_can_await_another_dynamic_import() {
            let (mut runtime, mut realm) = import_test_realm();
            import_eval(
                &mut realm,
                "import('outer').then(m => globalThis.answer = m.value);",
            );
            runtime.drain_pending_jobs(&realm).unwrap();
            assert_eq!(realm.take_module_request().as_deref(), Some("outer"));
            realm
                .complete_module(
                    "outer",
                    Ok((
                        "outer",
                        "export const value = (await import('inner')).value;",
                    )),
                )
                .unwrap();
            realm.resume_module_loads().unwrap();
            runtime.drain_pending_jobs(&realm).unwrap();
            assert_eq!(realm.take_module_request().as_deref(), Some("inner"));
            realm
                .complete_module("inner", Ok(("inner", "export const value = 42;")))
                .unwrap();
            realm.resume_module_loads().unwrap();
            runtime.drain_pending_jobs(&realm).unwrap();
            import_eval(
                &mut realm,
                "if (answer !== 42) throw Error('top-level await lost');",
            );
        }

        fn register_link_cycle(runtime: &mut Runtime, root: &str) {
            for (name, source) in [
                ("test:root", root),
                (
                    "test:peer",
                    "import { root } from 'test:root';\n\
                     import { ns } from 'test:ns';\n\
                     export const peer = 'peer';\n\
                     export function readRoot() { return root + ns.leaf; }",
                ),
                ("test:ns", "export * as ns from 'test:leaf';"),
                ("test:leaf", "export const leaf = '!';"),
            ] {
                runtime.register_module_source(name, source).unwrap();
            }
        }

        #[test]
        fn a_cycle_that_fails_to_link_is_linked_again_and_freed() {
            let (mut runtime, mut realm) = runtime_and_realm();
            register_link_cycle(
                &mut runtime,
                "import { peer, readRoot } from 'test:peer';\n\
                 import { missing } from 'test:leaf';\n\
                 export const root = 'root';",
            );
            run_module(
                &mut runtime,
                &mut realm,
                "entry",
                "for (let attempt = 0; attempt < 2; attempt += 1) {\n\
                   try { await import('test:root'); throw Error('linked'); }\n\
                   catch (error) {\n\
                     if (!(error instanceof SyntaxError) || !error.message.includes(\"'missing'\"))\n\
                       throw error;\n\
                   }\n\
                 }",
            )
            .unwrap();
            drop(realm);
            drop(runtime);
        }

        #[cfg(not(target_arch = "wasm32"))]
        #[inline(never)]
        fn with_stack_used(depth: usize, operation: &mut dyn FnMut()) {
            let frame = std::hint::black_box([0u8; 1024]);
            if depth == 0 {
                operation();
            } else {
                with_stack_used(depth - 1, operation);
            }
            std::hint::black_box(&frame);
        }

        #[cfg(not(target_arch = "wasm32"))]
        #[test]
        fn a_cycle_that_failed_to_link_links_once_the_stack_allows() {
            const CHAIN: usize = 200;
            let mut runtime = Runtime::with_options(RuntimeOptions {
                max_stack_size: Some(256 * 1024),
                ..RuntimeOptions::default()
            })
            .unwrap();
            let realm = runtime.create_context().unwrap();
            register_link_cycle(
                &mut runtime,
                "import { peer, readRoot } from 'test:peer';\n\
                 import 'test:chain0';\n\
                 export function check() { return `${readRoot()},${peer}`; }\n\
                 export const root = 'root';",
            );
            for index in 0..CHAIN {
                let source = if index + 1 == CHAIN {
                    "export {};".to_owned()
                } else {
                    format!("import 'test:chain{}';", index + 1)
                };
                runtime
                    .register_module_source(&format!("test:chain{index}"), &source)
                    .unwrap();
            }
            realm
                .evaluate(
                    EvalSource::new(
                        "globalThis.attempt = () => {\n\
                           globalThis.outcome = 'pending';\n\
                           import('test:root').then(\n\
                             (ns) => { outcome = ns.check(); },\n\
                             (error) => { outcome = `${error.name}: ${error.message}`; });\n\
                         };",
                    ),
                    EvalOptions::default(),
                )
                .unwrap();
            let mut outcomes = Vec::new();
            for depth in (0..=300).rev() {
                realm
                    .evaluate(EvalSource::new("attempt();"), EvalOptions::default())
                    .unwrap();
                with_stack_used(depth, &mut || {
                    let _ = runtime.drain_pending_jobs(&realm);
                });
                let outcome = realm
                    .evaluate(EvalSource::new("outcome"), EvalOptions::default())
                    .unwrap();
                let outcome = String::from_utf16(&outcome.to_utf16().unwrap()).unwrap();
                let linked = outcome == "root!,peer";
                outcomes.push(outcome);
                if linked {
                    break;
                }
            }
            assert_eq!(
                outcomes.last().map(String::as_str),
                Some("root!,peer"),
                "{outcomes:?}"
            );
            assert!(
                outcomes
                    .iter()
                    .any(|outcome| outcome == "InternalError: stack overflow"),
                "{outcomes:?}"
            );
            drop(realm);
            drop(runtime);
        }

        #[test]
        fn preloaded_module_names_are_unique() {
            let mut runtime = Runtime::new().expect("runtime should initialize");
            runtime
                .register_module_source("bobcat:element", "export {};")
                .unwrap();
            let error = runtime
                .register_module_source("bobcat:element", "export {};")
                .expect_err("a module name must not be replaced");

            assert_eq!(error.kind, ErrorKind::InvalidInput);
            assert_eq!(error.phase, ErrorPhase::RegisterModule);
        }

        #[test]
        fn native_host_modules_export_rust_functions_without_globals() {
            let (mut runtime, realm) = runtime_and_realm();
            realm
                .register_host_module_function("bobcat-internal:host", "add", 2, |arguments| {
                    let left = match arguments.first() {
                        Some(HostArgument::Number(value)) => *value,
                        _ => return Err(HostFunctionError::new("left must be a number")),
                    };
                    let right = match arguments.get(1) {
                        Some(HostArgument::Number(value)) => *value,
                        _ => return Err(HostFunctionError::new("right must be a number")),
                    };
                    Ok(HostValue::Number(left + right))
                })
                .unwrap();
            runtime
                .register_module_source(
                    "app:///entry.js",
                    "import { add } from 'bobcat-internal:host';\n\
                     export function increment(value) { return add(value, 1); }",
                )
                .unwrap();

            let evaluation = realm
                .evaluate(
                    EvalSource {
                        text: "await import('app:///entry.js');",
                        name: Some("bobcat:boot"),
                        line_offset: 0,
                    },
                    EvalOptions {
                        source_type: SourceType::Module,
                        ..EvalOptions::default()
                    },
                )
                .expect("boot module should start");
            runtime
                .drain_pending_jobs(&realm)
                .expect("module jobs should settle");
            assert!(
                realm
                    .settled_promise_result(&evaluation)
                    .expect("module evaluation should fulfill")
                    .is_some()
            );

            let namespace = realm
                .module_namespace("app:///entry.js")
                .expect("loaded module namespace");
            let increment = realm.property(&namespace, "increment").unwrap();
            let input = realm.number(41.0).unwrap();
            let result = realm.call(&increment, None, &[input]).unwrap();
            assert_eq!(result.as_number(), Some(42.0));

            let host_namespace = realm
                .module_namespace("bobcat-internal:host")
                .expect("loaded native module namespace");
            let add = realm.property(&host_namespace, "add").unwrap();
            let left = realm.number(20.0).unwrap();
            let right = realm.number(22.0).unwrap();
            assert_eq!(
                realm.call(&add, None, &[left, right]).unwrap().as_number(),
                Some(42.0)
            );

            let late_export = realm
                .register_host_module_function("bobcat-internal:host", "late", 0, |_| {
                    Ok(HostValue::Undefined)
                })
                .expect_err("a loaded native module cannot gain an export");
            assert_eq!(late_export.kind, ErrorKind::InvalidInput);
            assert_eq!(late_export.phase, ErrorPhase::RegisterModule);

            let leaked = realm
                .evaluate(
                    EvalSource::new("typeof globalThis.add"),
                    EvalOptions::default(),
                )
                .unwrap();
            assert_eq!(
                String::from_utf16(&leaked.to_utf16().unwrap()).unwrap(),
                "undefined"
            );
        }

        #[test]
        fn native_module_exports_are_unique_and_cannot_collide_with_source() {
            let (mut runtime, realm) = runtime_and_realm();
            realm
                .register_host_module_function("bobcat-internal:host", "call", 0, |_| {
                    Ok(HostValue::Undefined)
                })
                .unwrap();
            let duplicate = realm
                .register_host_module_function("bobcat-internal:host", "call", 0, |_| {
                    Ok(HostValue::Undefined)
                })
                .expect_err("an export must not be replaced");
            assert_eq!(duplicate.kind, ErrorKind::InvalidInput);
            assert_eq!(duplicate.phase, ErrorPhase::RegisterModule);

            let collision = runtime
                .register_module_source("bobcat-internal:host", "export {};")
                .expect_err("source and native modules share one namespace");
            assert_eq!(collision.kind, ErrorKind::InvalidInput);
            assert_eq!(collision.phase, ErrorPhase::RegisterModule);

            runtime
                .register_module_source("bobcat:source", "export {};")
                .unwrap();
            let reverse_collision = realm
                .register_host_module_function("bobcat:source", "call", 0, |_| {
                    Ok(HostValue::Undefined)
                })
                .expect_err("a native module cannot replace source");
            assert_eq!(reverse_collision.kind, ErrorKind::InvalidInput);
            assert_eq!(reverse_collision.phase, ErrorPhase::RegisterModule);
        }

        #[test]
        fn date_timezone_and_random_intrinsics_are_operational() {
            let realm = single_realm();
            let result = realm
                .evaluate(
                    EvalSource::new(
                        "(() => { \
                         const random = Math.random(); \
                         return Number.isFinite(Date.now()) && \
                           Number.isFinite(new Date(0).getTimezoneOffset()) && \
                           random >= 0 && random < 1; \
                         })()",
                    ),
                    EvalOptions::default(),
                )
                .expect("time and random intrinsics should execute");

            assert_eq!(result.as_boolean(), Some(true));
        }

        #[test]
        fn rust_stdlib_math_hooks_are_operational() {
            let realm = single_realm();
            let atanh = realm
                .evaluate(EvalSource::new("Math.atanh(0.5)"), EvalOptions::default())
                .expect("Math.atanh should execute through its Rust hook")
                .as_number()
                .expect("Math.atanh should return a number");
            let clamped = realm
                .evaluate(
                    EvalSource::new(
                        "(() => { \
                         const values = new Uint8ClampedArray([0.5, 1.5, 2.5, 3.5]); \
                         return values[0] * 1000 + values[1] * 100 + values[2] * 10 + values[3]; \
                         })()",
                    ),
                    EvalOptions::default(),
                )
                .expect("Uint8ClampedArray conversion should execute through its Rust hook");

            assert_eq!(atanh.to_bits(), 0.5_f64.atanh().to_bits());
            assert_eq!(clamped.as_number(), Some(224.0));
        }

        #[test]
        fn times_out_infinite_evaluation_and_reuses_realm() {
            let (kind, phase, reused) = run_with_watchdog(|| {
                let (_runtime, realm) = timed_realm();
                let error = realm
                    .evaluate(EvalSource::new("for (;;) {}"), EvalOptions::default())
                    .expect_err("infinite evaluation must time out");
                let reused = realm
                    .evaluate(EvalSource::new("21 * 2"), EvalOptions::default())
                    .expect("realm should remain reusable")
                    .as_number();
                (error.kind, error.phase, reused)
            });

            assert_eq!(kind, ErrorKind::ExecutionTimeout);
            assert_eq!(phase, ErrorPhase::Evaluate);
            assert_eq!(reused, Some(42.0));
        }

        #[test]
        fn times_out_infinite_call_and_reuses_realm() {
            let (kind, phase, reused) = run_with_watchdog(|| {
                let (_runtime, realm) = timed_realm();
                let callable = realm
                    .evaluate(
                        EvalSource::new("() => { while (true) {} }"),
                        EvalOptions::default(),
                    )
                    .expect("callable should evaluate");
                let error = realm
                    .call(&callable, None, &[])
                    .expect_err("infinite call must time out");
                let reused = realm
                    .evaluate(EvalSource::new("6 * 7"), EvalOptions::default())
                    .expect("realm should remain reusable")
                    .as_number();
                (error.kind, error.phase, reused)
            });

            assert_eq!(kind, ErrorKind::ExecutionTimeout);
            assert_eq!(phase, ErrorPhase::Call);
            assert_eq!(reused, Some(42.0));
        }

        #[test]
        fn timeout_remains_active_while_sanitizing_exceptions() {
            let (kind, phase, reused) = run_with_watchdog(|| {
                let (_runtime, realm) = timed_realm();
                let error = realm
                    .evaluate(
                        EvalSource::new("throw new Proxy({}, { get() { while (true) {} } })"),
                        EvalOptions::default(),
                    )
                    .expect_err("malicious exception accessors must time out");
                let reused = realm
                    .evaluate(EvalSource::new("40 + 2"), EvalOptions::default())
                    .expect("realm should remain reusable")
                    .as_number();
                (error.kind, error.phase, reused)
            });

            assert_eq!(kind, ErrorKind::ExecutionTimeout);
            assert_eq!(phase, ErrorPhase::Evaluate);
            assert_eq!(reused, Some(42.0));
        }

        #[test]
        fn times_out_an_infinite_pending_job() {
            let (kind, phase, reused) = run_with_watchdog(|| {
                let (mut runtime, realm) = timed_realm();
                realm
                    .evaluate(
                        EvalSource::new(
                            "Promise.resolve().then(() => { while (true) {} }); undefined",
                        ),
                        EvalOptions::default(),
                    )
                    .expect("job should be scheduled");
                let error = runtime
                    .try_execute_pending_job(&realm)
                    .expect_err("infinite pending job must time out");
                let reused = realm
                    .evaluate(EvalSource::new("7 * 6"), EvalOptions::default())
                    .expect("realm should remain reusable")
                    .as_number();
                (error.kind, error.phase, reused)
            });

            assert_eq!(kind, ErrorKind::ExecutionTimeout);
            assert_eq!(phase, ErrorPhase::PendingJob);
            assert_eq!(reused, Some(42.0));
        }

        #[test]
        fn one_timeout_covers_an_entire_pending_job_drain() {
            let (kind, phase, reused) = run_with_watchdog(|| {
                let (mut runtime, realm) = timed_realm();
                realm
                    .evaluate(
                        EvalSource::new(
                            "globalThis.reschedule = () => { \
                             Promise.resolve().then(reschedule); \
                             }; reschedule()",
                        ),
                        EvalOptions::default(),
                    )
                    .expect("self-replenishing job chain should start");
                let error = runtime
                    .drain_pending_jobs(&realm)
                    .expect_err("the whole drain must share one deadline");
                let reused = realm
                    .evaluate(EvalSource::new("84 / 2"), EvalOptions::default())
                    .expect("realm should remain reusable")
                    .as_number();
                (error.kind, error.phase, reused)
            });

            assert_eq!(kind, ErrorKind::ExecutionTimeout);
            assert_eq!(phase, ErrorPhase::PendingJob);
            assert_eq!(reused, Some(42.0));
        }

        #[test]
        fn external_interrupt_is_scoped_to_the_active_generation() {
            let (kind, phase, reused) =
                run_with_external_interrupt(|runtime, realm, handle_sender| {
                    handle_sender
                        .send(runtime.interrupt_handle())
                        .expect("test should receive interrupt handle");
                    realm
                        .evaluate(EvalSource::new("for (;;) {}"), EvalOptions::default())
                        .expect_err("host request must interrupt evaluation")
                });

            assert_eq!(kind, ErrorKind::Interrupted);
            assert_eq!(phase, ErrorPhase::Evaluate);
            assert_eq!(reused, Some(42.0));
        }

        #[test]
        fn external_interrupt_covers_calls_and_preserves_realm() {
            let (kind, phase, reused) =
                run_with_external_interrupt(|runtime, realm, handle_sender| {
                    let callable = realm
                        .evaluate(
                            EvalSource::new("() => { while (true) {} }"),
                            EvalOptions::default(),
                        )
                        .expect("callable should evaluate");
                    handle_sender
                        .send(runtime.interrupt_handle())
                        .expect("test should receive interrupt handle");
                    realm
                        .call(&callable, None, &[])
                        .expect_err("host request must interrupt call")
                });

            assert_eq!(kind, ErrorKind::Interrupted);
            assert_eq!(phase, ErrorPhase::Call);
            assert_eq!(reused, Some(42.0));
        }

        #[test]
        fn external_interrupt_covers_pending_jobs_and_preserves_realm() {
            let (kind, phase, reused) =
                run_with_external_interrupt(|runtime, realm, handle_sender| {
                    realm
                        .evaluate(
                            EvalSource::new(
                                "Promise.resolve().then(() => { while (true) {} }); undefined",
                            ),
                            EvalOptions::default(),
                        )
                        .expect("job should be scheduled");
                    handle_sender
                        .send(runtime.interrupt_handle())
                        .expect("test should receive interrupt handle");
                    runtime
                        .try_execute_pending_job(realm)
                        .expect_err("host request must interrupt pending job")
                });

            assert_eq!(kind, ErrorKind::Interrupted);
            assert_eq!(phase, ErrorPhase::PendingJob);
            assert_eq!(reused, Some(42.0));
        }

        #[test]
        fn idle_interrupt_requests_do_not_poison_later_execution() {
            fn assert_send_sync<T: Send + Sync>() {}

            assert_send_sync::<InterruptHandle>();
            let (runtime, realm) = runtime_and_realm();
            let handle = runtime.interrupt_handle();
            assert!(!handle.request_interrupt_if_running());
            let result = realm
                .evaluate(EvalSource::new("20 + 22"), EvalOptions::default())
                .expect("idle request must not affect evaluation");
            assert_eq!(result.as_number(), Some(42.0));
            drop(result);
            drop(realm);
            assert!(!handle.request_interrupt_if_running());
        }

        #[test]
        fn disabled_timeout_does_not_read_the_monotonic_clock() {
            let deadline = deadline_from_timeout(None, || {
                panic!("the clock must remain unused when execution timeout is disabled")
            });

            assert!(deadline.is_none());
        }

        #[test]
        fn rejects_unrepresentable_execution_timeout() {
            let error = Runtime::with_options(RuntimeOptions {
                execution_timeout: Some(Duration::MAX),
                ..RuntimeOptions::default()
            })
            .expect_err("an unrepresentable deadline must fail runtime creation");

            assert_eq!(error.kind, ErrorKind::InvalidInput);
            assert_eq!(error.phase, ErrorPhase::CreateRuntime);
        }

        #[test]
        fn round_trips_exact_utf16() {
            let realm = single_realm();
            let units = [0x0000, 0x0061, 0xd800, 0xdc00, 0xdfff, 0x20ac];
            let value = realm.string_utf16(&units).unwrap();

            assert_eq!(value.kind(), ValueKind::String);
            assert_eq!(value.to_utf16().unwrap(), units);
        }

        #[test]
        fn retains_runtime_after_realm_is_dropped() {
            let value = {
                let realm = single_realm();
                realm.string("still rooted").unwrap()
            };

            assert_eq!(
                value.to_utf16().unwrap(),
                "still rooted".encode_utf16().collect::<Vec<_>>()
            );
        }

        #[test]
        fn rejects_cross_realm_calls() {
            let (runtime, first) = runtime_and_realm();
            let second = runtime.create_context().unwrap();
            let function = first
                .evaluate(EvalSource::new("value => value"), EvalOptions::default())
                .unwrap();
            let sibling = second.number(1.0).unwrap();
            let stranger = single_realm().number(1.0).unwrap();

            assert_eq!(
                first.call(&function, None, &[sibling]).unwrap_err().kind,
                ErrorKind::WrongRealm
            );
            assert_eq!(
                first.call(&function, None, &[stranger]).unwrap_err().kind,
                ErrorKind::WrongRealm
            );
        }

        #[test]
        fn sibling_realms_have_separate_globals() {
            let (runtime, mut first) = runtime_and_realm();
            let mut second = runtime.create_context().unwrap();
            first
                .evaluate(
                    EvalSource::new("globalThis.answer = 42"),
                    EvalOptions::default(),
                )
                .unwrap();
            second
                .define_global_function("onlyHere", 0, |_| Ok(HostValue::Undefined))
                .unwrap();

            assert_eq!(
                text_of(&mut second, "typeof globalThis.answer"),
                "undefined"
            );
            assert_eq!(text_of(&mut first, "typeof onlyHere"), "undefined");
            assert_eq!(number(&mut first, "answer"), Some(42.0));
        }

        #[test]
        fn one_module_source_instantiates_once_per_realm() {
            let (mut runtime, mut first) = runtime_and_realm();
            let mut second = runtime.create_context().unwrap();
            runtime
                .register_module_source(
                    "app:///counter.js",
                    "let count = 0;\n\
                     export function bump() { return ++count; }",
                )
                .unwrap();
            runtime
                .register_module_source(
                    "app:///entry.js",
                    "import { bump } from 'app:///counter.js';\n\
                     export const first = bump();\n\
                     export const second = bump();",
                )
                .unwrap();

            for realm in [&mut first, &mut second] {
                let evaluation = realm
                    .evaluate(
                        EvalSource {
                            text: "await import('app:///entry.js');",
                            name: Some("bobcat:boot"),
                            line_offset: 0,
                        },
                        EvalOptions {
                            source_type: SourceType::Module,
                            ..EvalOptions::default()
                        },
                    )
                    .expect("boot module should start");
                runtime
                    .drain_pending_jobs(realm)
                    .expect("module jobs should settle");
                assert!(
                    realm
                        .settled_promise_result(&evaluation)
                        .expect("module evaluation should fulfill")
                        .is_some()
                );
                let namespace = realm.module_namespace("app:///entry.js").unwrap();
                assert_eq!(
                    realm.property(&namespace, "first").unwrap().as_number(),
                    Some(1.0)
                );
                assert_eq!(
                    realm.property(&namespace, "second").unwrap().as_number(),
                    Some(2.0)
                );
            }
        }

        fn compiled_module(name: &str, source: &str) -> &'static [u8] {
            let compiler = Runtime::with_options(RuntimeOptions {
                strip_source: true,
                ..RuntimeOptions::default()
            })
            .unwrap();
            let scratch = compiler.create_context().unwrap();
            let bytecode = scratch.compile_module_bytecode(name, source).unwrap();
            Box::leak(bytecode.into_boxed_slice())
        }

        #[test]
        fn registered_bytecode_instantiates_once_per_realm_like_source() {
            let counter = compiled_module(
                "app:///counter.js",
                "let count = 0;\n\
                 export function bump() { return ++count; }\n\
                 export const url = import.meta.url;\n\
                 export const text = String(bump);",
            );
            let entry = compiled_module(
                "app:///entry.js",
                "import { bump, url, text } from 'app:///counter.js';\n\
                 export const first = bump();\n\
                 export const second = bump();\n\
                 export { url, text };",
            );
            let (mut runtime, mut first) = runtime_and_realm();
            let mut second = runtime.create_context().unwrap();
            runtime
                .register_module_bytecode("app:///counter.js", counter)
                .unwrap();
            runtime
                .register_module_bytecode("app:///entry.js", entry)
                .unwrap();
            assert_eq!(
                runtime
                    .register_module_source("app:///entry.js", "")
                    .unwrap_err()
                    .kind,
                ErrorKind::InvalidInput,
                "a name registered as bytecode is registered"
            );

            for realm in [&mut first, &mut second] {
                let evaluation = realm
                    .evaluate(
                        EvalSource {
                            text: "await import('app:///entry.js');",
                            name: Some("bobcat:boot"),
                            line_offset: 0,
                        },
                        EvalOptions {
                            source_type: SourceType::Module,
                            ..EvalOptions::default()
                        },
                    )
                    .expect("boot module should start");
                runtime
                    .drain_pending_jobs(realm)
                    .expect("module jobs should settle");
                assert!(
                    realm
                        .settled_promise_result(&evaluation)
                        .expect("module evaluation should fulfill")
                        .is_some()
                );
                let namespace = realm.module_namespace("app:///entry.js").unwrap();
                assert_eq!(
                    realm.property(&namespace, "first").unwrap().as_number(),
                    Some(1.0)
                );
                assert_eq!(
                    realm.property(&namespace, "second").unwrap().as_number(),
                    Some(2.0)
                );
                let text = |name: &str| {
                    let value = realm.property(&namespace, name).unwrap();
                    String::from_utf16(&value.to_utf16().unwrap()).unwrap()
                };
                assert_eq!(text("url"), "app:///counter.js");
                assert!(
                    !text("text").contains("++count"),
                    "the source text is not in the bytecode"
                );
            }
        }

        #[test]
        fn bytecode_keeps_the_line_of_a_throw() {
            let thrower: &'static [u8] = compiled_module(
                "app:///thrower.js",
                "export function boom() {\n\
                   throw new Error('from bytecode');\n\
                 }\n\
                 boom();",
            );
            let (mut runtime, realm) = runtime_and_realm();
            runtime
                .register_module_bytecode("app:///thrower.js", thrower)
                .unwrap();
            let evaluation = realm
                .evaluate(
                    EvalSource {
                        text: "await import('app:///thrower.js');",
                        name: Some("bobcat:boot"),
                        line_offset: 0,
                    },
                    EvalOptions {
                        source_type: SourceType::Module,
                        ..EvalOptions::default()
                    },
                )
                .expect("boot module should start");
            let error = match runtime.drain_pending_jobs(&realm) {
                Err(error) => error,
                Ok(_) => realm
                    .settled_promise_result(&evaluation)
                    .expect_err("the module's throw rejects the import"),
            };
            assert!(error.message.contains("from bytecode"), "{error:?}");
            let location = error.location.expect("the throw has a location");
            assert_eq!(location.source.as_deref(), Some("app:///thrower.js"));
            assert_eq!(location.line, Some(2));
        }

        #[test]
        fn a_compile_to_bytecode_reports_a_syntax_error() {
            let (runtime, realm) = runtime_and_realm();
            let error = realm
                .compile_module_bytecode("app:///broken.js", "export let let = 1;")
                .unwrap_err();
            assert_eq!(error.kind, ErrorKind::Syntax);
            drop(runtime);
        }

        #[test]
        fn bytecode_that_is_not_a_module_fails_the_import_in_the_realm() {
            let (mut runtime, realm) = runtime_and_realm();
            runtime
                .register_module_bytecode("app:///garbage.js", b"not bytecode at all")
                .unwrap();
            let evaluation = realm
                .evaluate(
                    EvalSource {
                        text: "await import('app:///garbage.js');",
                        name: Some("bobcat:boot"),
                        line_offset: 0,
                    },
                    EvalOptions {
                        source_type: SourceType::Module,
                        ..EvalOptions::default()
                    },
                )
                .expect("boot module should start");
            let error = match runtime.drain_pending_jobs(&realm) {
                Err(error) => error,
                Ok(_) => realm
                    .settled_promise_result(&evaluation)
                    .expect_err("unreadable bytecode rejects the import"),
            };
            assert_eq!(error.name.as_deref(), Some("SyntaxError"), "{error:?}");
            let value = realm
                .evaluate(EvalSource::new("1 + 1"), EvalOptions::default())
                .unwrap();
            assert_eq!(value.as_number(), Some(2.0));
        }

        #[test]
        fn the_bytecode_engine_id_is_stable_and_never_zero() {
            let id = bytecode_engine_id();
            assert_ne!(id, 0);
            assert_eq!(bytecode_engine_id(), id);
            assert_eq!(
                thread::spawn(bytecode_engine_id).join().unwrap(),
                id,
                "one build, one id, whichever thread asks"
            );
        }

        #[test]
        fn a_realm_reports_whether_its_runtime_strips_source() {
            let (_runtime, plain) = runtime_and_realm();
            assert!(!plain.strips_source());
            let stripping = Runtime::with_options(RuntimeOptions {
                strip_source: true,
                ..RuntimeOptions::default()
            })
            .unwrap();
            assert!(stripping.create_context().unwrap().strips_source());
        }

        fn settle_load(runtime: &mut Runtime, realm: &Context, name: &str) -> Result<Value, Error> {
            let load = realm.load_module(name)?;
            match runtime.drain_pending_jobs(realm) {
                Err(error) => {
                    runtime.discard_unhandled_rejections(realm);
                    Err(error)
                }
                Ok(_) => realm
                    .settled_promise_result(&load)
                    .map(|namespace| namespace.expect("the load settled")),
            }
        }

        fn take_all_compiled(realm: &Context) -> Vec<Compiled> {
            std::iter::from_fn(|| realm.take_compiled()).collect()
        }

        fn global_text(realm: &Context, expression: &str) -> String {
            string_of(
                &realm
                    .evaluate(EvalSource::new(expression), EvalOptions::default())
                    .unwrap(),
            )
        }

        const CODE_LIB: &str = "import { tick } from 'app:///main.mjs';\n\
             globalThis.libRuns = (globalThis.libRuns ?? 0) + 1;\n\
             export let count = 0;\n\
             export function bump() { count += 1; return tick(); }\n\
             export function fail() {\n\
               throw new Error('from lib');\n\
             }\n";
        const CODE_MAIN: &str = "import { count, bump, fail } from 'app:///lib.mjs';\n\
             globalThis.mainRuns = (globalThis.mainRuns ?? 0) + 1;\n\
             export function tick() { return 'tick'; }\n\
             export const before = count;\n\
             export const ticked = bump();\n\
             export const after = count;\n\
             export const source = String(bump);\n\
             let stack = '';\n\
             try { fail(); } catch (error) { stack = error.stack; }\n\
             export { stack };\n\
             export const url = import.meta.url;\n";

        fn code_main_exports(realm: &mut Context, namespace: &Value) -> Vec<String> {
            let mut exports: Vec<String> = ["before", "ticked", "after", "source", "stack", "url"]
                .into_iter()
                .map(|name| {
                    let value = realm.property(namespace, name).unwrap();
                    match value.as_number() {
                        Some(number) => number.to_string(),
                        None => string_of(&value),
                    }
                })
                .collect();
            exports.push(global_text(
                realm,
                "`${globalThis.libRuns}/${globalThis.mainRuns}`",
            ));
            exports
        }

        fn run_code_modules(
            lib: ModuleCode<'_>,
            main: ModuleCode<'_>,
            main_url: &str,
        ) -> (Runtime, Context, Vec<String>) {
            let (mut runtime, mut realm) = runtime_and_realm();
            realm
                .complete_module_with("app:///lib.mjs", "app:///lib.mjs", CODE_LIB, lib)
                .unwrap();
            realm
                .complete_module_with("app:///main.mjs", main_url, CODE_MAIN, main)
                .unwrap();
            let namespace = settle_load(&mut runtime, &realm, "app:///main.mjs").unwrap();
            let exports = code_main_exports(&mut realm, &namespace);
            let again = settle_load(&mut runtime, &realm, "app:///main.mjs").unwrap();
            assert_eq!(code_main_exports(&mut realm, &again), exports);
            (runtime, realm, exports)
        }

        #[test]
        fn a_captured_module_graph_reads_back_as_the_graph_its_text_compiled_to() {
            let (_runtime, text_realm, from_text) =
                run_code_modules(ModuleCode::Capture, ModuleCode::Capture, "app:///main.mjs");
            assert_eq!(from_text[..3], ["0", "tick", "1"], "{from_text:?}");
            assert!(from_text[3].contains("count += 1"), "{from_text:?}");
            assert!(
                from_text[4].contains("at fail (app:///lib.mjs:6:16)"),
                "{from_text:?}"
            );
            assert_eq!(from_text[5], "app:///main.mjs");
            assert_eq!(from_text[6], "1/1", "each module evaluates once");

            let compiled = take_all_compiled(&text_realm);
            let names: Vec<_> = compiled.iter().map(|c| c.name.as_str()).collect();
            assert_eq!(names, ["app:///main.mjs", "app:///lib.mjs"]);
            assert!(compiled.iter().all(|c| c.kind == CompiledKind::Module));

            let (_runtime, read_realm, from_bytecode) = run_code_modules(
                ModuleCode::Cached(&compiled[1].bytecode),
                ModuleCode::Cached(&compiled[0].bytecode),
                "app:///main.mjs",
            );
            assert_eq!(from_bytecode, from_text, "bytecode is the text's module");
            assert!(
                read_realm.take_compiled().is_none(),
                "a module read from bytecode keeps nothing"
            );
        }

        #[test]
        fn import_meta_url_is_the_response_url_of_each_realm_not_of_the_bytecode() {
            let (_runtime, realm, _) =
                run_code_modules(ModuleCode::Capture, ModuleCode::Capture, "app:///main.mjs");
            let compiled = take_all_compiled(&realm);
            for url in [
                "https://one.example/main.mjs",
                "https://two.example/main.mjs",
            ] {
                let (_runtime, _realm, exports) = run_code_modules(
                    ModuleCode::Cached(&compiled[1].bytecode),
                    ModuleCode::Cached(&compiled[0].bytecode),
                    url,
                );
                assert_eq!(exports[5], url);
            }
        }

        #[test]
        fn compile_keeps_no_bytecode() {
            let (_runtime, realm, _) =
                run_code_modules(ModuleCode::Compile, ModuleCode::Compile, "app:///main.mjs");
            assert!(realm.take_compiled().is_none());
        }

        #[test]
        fn a_syntax_error_under_capture_fails_as_it_does_under_compile_and_keeps_nothing() {
            let mut failures = Vec::new();
            for code in [ModuleCode::Compile, ModuleCode::Capture] {
                let (mut runtime, realm) = runtime_and_realm();
                realm
                    .complete_module_with(
                        "app:///bad.mjs",
                        "app:///bad.mjs",
                        "export const a = 1;\nexport let let = 2;",
                        code,
                    )
                    .unwrap();
                let error = settle_load(&mut runtime, &realm, "app:///bad.mjs").unwrap_err();
                assert_eq!(error.name.as_deref(), Some("SyntaxError"), "{error:?}");
                assert!(realm.take_compiled().is_none());
                failures.push((error.name, error.message, error.location));
            }
            assert_eq!(failures[0], failures[1]);
        }

        #[test]
        fn a_linked_capture_is_the_bytes_of_an_unlinked_one() {
            let dep = "export const answer = 42;";
            let text =
                "import { answer } from 'app:///dep.mjs';\nexport const doubled = answer * 2;";

            let (mut runtime, realm) = runtime_and_realm();
            realm
                .complete_module_with("app:///dep.mjs", "app:///dep.mjs", dep, ModuleCode::Compile)
                .unwrap();
            realm
                .complete_module_with("app:///m.mjs", "app:///m.mjs", text, ModuleCode::Capture)
                .unwrap();
            settle_load(&mut runtime, &realm, "app:///m.mjs").unwrap();
            let unlinked = take_all_compiled(&realm);

            let (mut runtime, mut realm, _host) = code_loader_realm(
                CodeHost::capturing()
                    .module("app:///dep.mjs", dep)
                    .module("app:///m.mjs", text),
            );
            run_code_script(
                &mut runtime,
                &mut realm,
                "if (loadModuleSync('app:///m.mjs', '').value.doubled !== 84) throw Error('doubled');",
            )
            .unwrap();
            let linked = take_all_compiled(&realm);
            let linked_m: Vec<_> = linked.iter().filter(|c| c.name == "app:///m.mjs").collect();
            assert_eq!(linked_m.len(), 1);
            assert_eq!(unlinked.len(), 1);
            assert_eq!(linked_m[0], &unlinked[0]);
        }

        #[test]
        fn unusable_module_bytecode_falls_back_to_the_text_and_captures_it() {
            let (_runtime, realm, _) =
                run_code_modules(ModuleCode::Capture, ModuleCode::Capture, "app:///main.mjs");
            let good = take_all_compiled(&realm).remove(1).bytecode;
            let other_name = {
                let (mut runtime, realm) = runtime_and_realm();
                realm
                    .complete_module_with(
                        "app:///other.mjs",
                        "app:///other.mjs",
                        "export const count = 99;",
                        ModuleCode::Capture,
                    )
                    .unwrap();
                settle_load(&mut runtime, &realm, "app:///other.mjs").unwrap();
                realm.take_compiled().unwrap().bytecode
            };
            let commonjs = capture_commonjs("app:///lib.mjs", "exports", "exports.count = 7;");
            let payload = &good[BYTECODE_FRAME_HEADER..];
            let cut_inside = frame_bytecode(&payload[..payload.len() / 2]);
            let cases: [(&str, Vec<u8>); 7] = [
                ("unframed garbage", b"not bytecode at all".to_vec()),
                ("framed garbage", frame_bytecode(b"definitely not quickjs")),
                ("truncated", good[..good.len() - 7].to_vec()),
                ("cut inside the module", cut_inside),
                ("another build", {
                    let mut foreign = good.clone();
                    foreign[0] ^= 1;
                    foreign
                }),
                ("a CommonJS wrapper", commonjs),
                ("another module's", other_name),
            ];
            for (case, bytes) in cases {
                let (mut runtime, realm) = runtime_and_realm();
                realm
                    .complete_module_with(
                        "app:///lib.mjs",
                        "app:///lib.mjs",
                        "globalThis.libRuns = (globalThis.libRuns ?? 0) + 1;\nexport let count = 3;",
                        ModuleCode::Cached(&bytes),
                    )
                    .unwrap();
                for (name, text) in [
                    (
                        "app:///a.mjs",
                        "export { count as a } from 'app:///lib.mjs';",
                    ),
                    (
                        "app:///b.mjs",
                        "export { count as b } from 'app:///lib.mjs';",
                    ),
                    (
                        "app:///root.mjs",
                        "import { a } from 'app:///a.mjs';\n\
                         import { b } from 'app:///b.mjs';\n\
                         export const sum = a + b;",
                    ),
                ] {
                    realm
                        .complete_module_with(name, name, text, ModuleCode::Compile)
                        .unwrap();
                }
                let realm = realm;
                let namespace = settle_load(&mut runtime, &realm, "app:///root.mjs")
                    .unwrap_or_else(|error| panic!("{case}: {error:?}"));
                assert_eq!(
                    realm.property(&namespace, "sum").unwrap().as_number(),
                    Some(6.0),
                    "{case}"
                );
                assert_eq!(
                    global_text(&realm, "String(globalThis.libRuns)"),
                    "1",
                    "{case}"
                );
                let kept = take_all_compiled(&realm);
                assert_eq!(kept.len(), 1, "{case}: {kept:?}");
                assert_eq!(kept[0].name, "app:///lib.mjs", "{case}");
                assert_eq!(kept[0].kind, CompiledKind::Module, "{case}");
            }
        }

        #[test]
        fn bytecode_alone_is_the_module_it_was_compiled_from() {
            let compiler = Runtime::with_options(RuntimeOptions {
                strip_source: true,
                ..RuntimeOptions::default()
            })
            .unwrap();
            let bytecode = ModuleBytecode::compile(
                &compiler.create_context().unwrap(),
                "lynx:Echo",
                "import { base } from 'app:///base.mjs';\n\
                 export const url = import.meta.url;\n\
                 export const value = base + 1;",
            )
            .unwrap();
            assert!(is_framed_bytecode(bytecode.framed()));
            let (mut runtime, realm) = runtime_and_realm();
            realm
                .complete_module_with(
                    "app:///base.mjs",
                    "app:///base.mjs",
                    "export const base = 41;",
                    ModuleCode::Compile,
                )
                .unwrap();
            realm
                .complete_module_with(
                    "lynx:Echo",
                    "lynx:Echo",
                    "globalThis.textRan = true; export const url = 'text';",
                    ModuleCode::Bytecode(&bytecode),
                )
                .unwrap();
            let namespace = settle_load(&mut runtime, &realm, "lynx:Echo").unwrap();
            assert_eq!(
                string_of(&realm.property(&namespace, "url").unwrap()),
                "lynx:Echo"
            );
            assert_eq!(
                realm.property(&namespace, "value").unwrap().as_number(),
                Some(42.0)
            );
            assert_eq!(
                global_text(&realm, "String(globalThis.textRan)"),
                "undefined"
            );
            assert!(realm.take_compiled().is_none(), "a read keeps nothing");
        }

        #[test]
        fn unreadable_bytecode_alone_fails_every_import_of_its_module() {
            let compile = |name: &str| {
                Runtime::new()
                    .unwrap()
                    .create_context()
                    .unwrap()
                    .compile_module_framed(name, "export const value = 1;")
                    .unwrap()
            };
            let good = compile("lynx:Echo");
            let payload = &good[BYTECODE_FRAME_HEADER..];
            for (case, bytes) in [
                ("unframed garbage", b"not bytecode at all".to_vec()),
                ("truncated", good[..good.len() - 3].to_vec()),
                ("another build", {
                    let mut foreign = good.clone();
                    foreign[0] ^= 1;
                    foreign
                }),
            ] {
                // SAFETY: the frame check refuses these bytes before
                // anything reads the payload.
                let refused = unsafe { ModuleBytecode::from_framed(bytes) }
                    .expect_err(&format!("{case}: the frame is refused"));
                assert_eq!(refused.kind, ErrorKind::InvalidInput, "{case}");
            }
            let cases: [(&str, Vec<u8>); 4] = [
                ("framed garbage", frame_bytecode(b"definitely not quickjs")),
                (
                    "cut inside the module",
                    frame_bytecode(&payload[..payload.len() / 2]),
                ),
                ("another module's", compile("lynx:Other")),
                (
                    "a CommonJS wrapper",
                    capture_commonjs("app:///lib.cjs", "exports", "exports.value = 1;"),
                ),
            ];
            for (case, bytes) in cases {
                // SAFETY: test bytes the fork's reader refuses at a check it
                // makes (a truncated or unknown tag, a module of another
                // name, a value that is not a module) before it would run
                // anything, the refusals this test asserts.
                let module = unsafe { ModuleBytecode::from_framed(bytes) }.unwrap();
                let (mut runtime, realm) = runtime_and_realm();
                realm
                    .complete_module_with(
                        "lynx:Echo",
                        "lynx:Echo",
                        "globalThis.textRan = true; export const value = 2;",
                        ModuleCode::Bytecode(&module),
                    )
                    .unwrap_or_else(|error| panic!("{case}: {error:?}"));
                for attempt in ["first", "second"] {
                    let error = settle_load(&mut runtime, &realm, "lynx:Echo")
                        .expect_err(&format!("{case}: the {attempt} import fails"));
                    assert!(
                        error.message.contains("module 'lynx:Echo' cannot be read"),
                        "{case}, {attempt}: {error:?}"
                    );
                }
                assert_eq!(
                    global_text(&realm, "String(globalThis.textRan)"),
                    "undefined",
                    "{case}"
                );
                assert!(realm.take_compiled().is_none(), "{case}");
            }
        }

        #[test]
        fn an_unloadable_import_fails_the_same_from_bytecode_as_from_text() {
            let text = "import { gone } from 'app:///gone.mjs';\nexport const value = gone;";
            let bytecode = {
                let (_runtime, scratch) = runtime_and_realm();
                frame_bytecode(
                    &scratch
                        .compile_module_bytecode("app:///wants.mjs", text)
                        .unwrap(),
                )
            };

            let mut asynchronous = Vec::new();
            for code in [ModuleCode::Compile, ModuleCode::Cached(&bytecode)] {
                let (mut runtime, realm) = runtime_and_realm();
                realm
                    .complete_module_with("app:///wants.mjs", "app:///wants.mjs", text, code)
                    .unwrap();
                realm
                    .complete_module("app:///gone.mjs", Err("the page has no such file"))
                    .unwrap();
                let error = settle_load(&mut runtime, &realm, "app:///wants.mjs").unwrap_err();
                assert!(realm.take_compiled().is_none());
                assert_eq!(global_text(&realm, "String(1 + 1)"), "2");
                asynchronous.push((error.name, error.message));
            }
            assert_eq!(asynchronous[0], asynchronous[1]);

            let mut synchronous = Vec::new();
            for cached in [None, Some(bytecode.clone())] {
                let mut host = CodeHost::default().module("app:///wants.mjs", text);
                if let Some(bytes) = cached {
                    host.cached
                        .insert("app:///wants.mjs".to_owned(), (RequiredKind::Module, bytes));
                }
                let (mut runtime, mut realm, _host) = code_loader_realm(host);
                let error = run_code_script(
                    &mut runtime,
                    &mut realm,
                    "loadModuleSync('app:///wants.mjs', '');",
                )
                .unwrap_err();
                assert!(realm.take_compiled().is_none());
                synchronous.push((error.name, error.message));
                let again =
                    run_code_script_again(&mut realm, "loadModuleSync('app:///wants.mjs', '');")
                        .unwrap_err();
                assert_eq!(
                    (again.name, again.message),
                    synchronous.last().cloned().unwrap()
                );
            }
            assert_eq!(synchronous[0], synchronous[1]);
            assert!(synchronous[0].1.contains("gone.mjs"), "{synchronous:?}");
        }

        #[test]
        fn a_top_level_await_module_reads_back_and_still_cannot_be_required() {
            let text = "globalThis.awaited = await Promise.resolve(5);\nexport const value = 1;";
            let (mut runtime, realm) = runtime_and_realm();
            realm
                .complete_module_with(
                    "app:///tla.mjs",
                    "app:///tla.mjs",
                    text,
                    ModuleCode::Capture,
                )
                .unwrap();
            settle_load(&mut runtime, &realm, "app:///tla.mjs").unwrap();
            assert_eq!(global_text(&realm, "String(globalThis.awaited)"), "5");
            let bytecode = realm.take_compiled().unwrap().bytecode;

            let (mut runtime, realm) = runtime_and_realm();
            realm
                .complete_module_with(
                    "app:///tla.mjs",
                    "app:///tla.mjs",
                    text,
                    ModuleCode::Cached(&bytecode),
                )
                .unwrap();
            settle_load(&mut runtime, &realm, "app:///tla.mjs").unwrap();
            assert_eq!(global_text(&realm, "String(globalThis.awaited)"), "5");
            assert!(realm.take_compiled().is_none());

            let mut refusals = Vec::new();
            for cached in [None, Some(bytecode)] {
                let mut host = CodeHost::capturing().module("app:///tla.mjs", text);
                let hit = cached.is_some();
                if let Some(bytes) = cached {
                    host.cached
                        .insert("app:///tla.mjs".to_owned(), (RequiredKind::Module, bytes));
                }
                let (mut runtime, mut realm, _host) = code_loader_realm(host);
                let error = run_code_script(
                    &mut runtime,
                    &mut realm,
                    "loadModuleSync('app:///tla.mjs', '');",
                )
                .unwrap_err();
                assert_eq!(realm.take_compiled().is_some(), !hit);
                refusals.push(error.message);
            }
            assert_eq!(refusals[0], refusals[1]);
            assert!(refusals[0].contains("top-level await"), "{refusals:?}");
        }

        #[test]
        fn a_require_after_an_import_answers_from_the_module_read_from_bytecode() {
            let text = "globalThis.runs = (globalThis.runs ?? 0) + 1;\nexport const answer = 42;";
            let bytecode = {
                let (_runtime, scratch) = runtime_and_realm();
                frame_bytecode(
                    &scratch
                        .compile_module_bytecode("app:///shared.mjs", text)
                        .unwrap(),
                )
            };
            let host = CodeHost::capturing().module("app:///shared.mjs", text);
            let (mut runtime, mut realm, host) = code_loader_realm(host);
            realm
                .complete_module_with(
                    "app:///shared.mjs",
                    "app:///shared.mjs",
                    text,
                    ModuleCode::Cached(&bytecode),
                )
                .unwrap();
            settle_load(&mut runtime, &realm, "app:///shared.mjs").unwrap();
            run_code_script(
                &mut runtime,
                &mut realm,
                "const loaded = loadModuleSync('app:///shared.mjs', '');\n\
                 if (loaded.value.answer !== 42 || globalThis.runs !== 1) throw Error('runs');",
            )
            .unwrap();
            assert_eq!(host.borrow().loads, []);
            assert!(realm.take_compiled().is_none());
        }

        #[test]
        fn a_require_of_a_source_completed_with_bytecode_reads_that_bytecode() {
            let text = "globalThis.runs = (globalThis.runs ?? 0) + 1;\n\
                        export const answer = 42;\n\
                        export const hasText = String(() => 'body').includes('body');";
            let bytecode = frame_bytecode(compiled_module("app:///shared.mjs", text));
            let mut reports = Vec::new();
            for code in [ModuleCode::Compile, ModuleCode::Cached(&bytecode)] {
                let host = CodeHost::default().module("app:///shared.mjs", text);
                let (mut runtime, mut realm, host) = code_loader_realm(host);
                realm
                    .complete_module_with("app:///shared.mjs", "app:///shared.mjs", text, code)
                    .unwrap();
                run_code_script(
                    &mut runtime,
                    &mut realm,
                    "const loaded = loadModuleSync('app:///shared.mjs', '');\n\
                     globalThis.report = [loaded.kind, loaded.value.answer, globalThis.runs,\n\
                       loaded.value.hasText].join('|');",
                )
                .unwrap();
                assert_eq!(host.borrow().loads.len(), 1);
                assert!(realm.take_compiled().is_none());
                reports.push(global_text(&realm, "globalThis.report"));
            }
            assert_eq!(reports, ["module|42|1|true", "module|42|1|false"]);
        }

        fn module_bytecode(name: &str, source: &str) -> ModuleBytecode {
            let (_runtime, compiler) = runtime_and_realm();
            ModuleBytecode::compile(&compiler, name, source).unwrap()
        }

        const BYTECODE_LIB: &str = "globalThis.libRuns = (globalThis.libRuns ?? 0) + 1;\n\
             export const answer = 42;\n\
             export const url = import.meta.url;";

        #[test]
        fn module_bytecode_is_the_frame_the_compiler_wrote() {
            let (_runtime, compiler) = runtime_and_realm();
            let module =
                ModuleBytecode::compile(&compiler, "app:///lib.mjs", BYTECODE_LIB).unwrap();
            let framed = compiler
                .compile_module_framed("app:///lib.mjs", BYTECODE_LIB)
                .unwrap();
            assert_eq!(module.framed(), framed.as_slice());
            let payload = compiler
                .compile_module_bytecode("app:///lib.mjs", BYTECODE_LIB)
                .unwrap();
            assert_eq!(frame_bytecode(&payload), framed);
            // SAFETY: the bytes are this build's compiler's, framed by it.
            let again = unsafe { ModuleBytecode::from_framed(framed) }.unwrap();
            assert_eq!(again, module);
            assert_eq!(
                format!("{module:?}"),
                format!("ModuleBytecode {{ length: {} }}", module.framed().len())
            );
            let error = ModuleBytecode::compile(&compiler, "app:///bad.mjs", "export let let = 1;")
                .unwrap_err();
            assert_eq!(error.kind, ErrorKind::Syntax, "{error:?}");
        }

        #[test]
        fn module_bytecode_outside_this_builds_frame_is_refused() {
            let good = module_bytecode("app:///lib.mjs", BYTECODE_LIB)
                .framed()
                .to_vec();
            let mut foreign = good.clone();
            foreign[0] ^= 1;
            let mut longer = good.clone();
            longer.push(0);
            let cases: [(&str, Vec<u8>, &str); 4] = [
                ("another build", foreign, "another engine build"),
                ("truncated", good[..good.len() - 1].to_vec(), "length"),
                ("longer", longer, "length"),
                ("no frame", good[..7].to_vec(), "shorter than its frame"),
            ];
            for (case, bytes, reason) in cases {
                // SAFETY: the payload is this build's compiler's; only the
                // frame around it is wrong, which the constructor checks.
                let error = unsafe { ModuleBytecode::from_framed(bytes) }.expect_err(case);
                assert_eq!(error.kind, ErrorKind::InvalidInput, "{case}: {error:?}");
                assert!(error.message.contains(reason), "{case}: {error:?}");
            }
        }

        #[test]
        fn module_bytecode_answers_a_root_a_static_import_and_a_dynamic_import() {
            let lib = module_bytecode("app:///lib.mjs", BYTECODE_LIB);
            let (mut runtime, realm) = runtime_and_realm();
            realm
                .complete_module_bytecode("app:///lib.mjs", "https://cdn.example/lib.mjs", &lib)
                .unwrap();
            realm
                .complete_module(
                    "app:///main.mjs",
                    Ok((
                        "app:///main.mjs",
                        "import { answer, url } from 'app:///lib.mjs';\n\
                         const dynamic = await import('app:///lib.mjs');\n\
                         export const report = [answer, url, dynamic.answer === answer].join('|');",
                    )),
                )
                .unwrap();
            let namespace = settle_load(&mut runtime, &realm, "app:///main.mjs").unwrap();
            assert_eq!(
                string_of(&realm.property(&namespace, "report").unwrap()),
                "42|https://cdn.example/lib.mjs|true"
            );
            assert_eq!(global_text(&realm, "String(globalThis.libRuns)"), "1");
            assert!(realm.take_compiled().is_none(), "a read keeps nothing");

            let (mut runtime, realm) = runtime_and_realm();
            realm
                .complete_module_bytecode("app:///lib.mjs", "app:///lib.mjs", &lib)
                .unwrap();
            let namespace = settle_load(&mut runtime, &realm, "app:///lib.mjs").unwrap();
            assert_eq!(
                realm.property(&namespace, "answer").unwrap().as_number(),
                Some(42.0)
            );
            assert!(realm.take_compiled().is_none());
        }

        #[test]
        fn module_bytecode_under_another_name_fails_every_import_of_it() {
            let other = module_bytecode("app:///other.mjs", BYTECODE_LIB);
            let (mut runtime, realm) = runtime_and_realm();
            realm
                .complete_module_bytecode("app:///lib.mjs", "app:///lib.mjs", &other)
                .unwrap();
            for attempt in ["first", "second"] {
                let error = settle_load(&mut runtime, &realm, "app:///lib.mjs").expect_err(attempt);
                assert!(
                    error
                        .message
                        .contains("module 'app:///lib.mjs' cannot be read"),
                    "{attempt}: {error:?}"
                );
            }
            assert_eq!(
                global_text(&realm, "String(globalThis.libRuns)"),
                "undefined"
            );
        }

        #[test]
        fn a_synchronous_load_reads_module_bytecode_and_never_caches_it() {
            let lib = module_bytecode("app:///lib.mjs", BYTECODE_LIB);
            let main = module_bytecode(
                "app:///main.mjs",
                "import { answer } from 'app:///lib.mjs';\nexport const doubled = answer * 2;",
            );
            let mut host = CodeHost::capturing();
            for (url, module) in [("app:///lib.mjs", lib), ("app:///main.mjs", main)] {
                host.files.insert(
                    url.to_owned(),
                    RequiredSource {
                        url: url.replace("app:///", "https://cdn.example/"),
                        body: RequiredBody::ModuleBytecode(module),
                        kind: RequiredKind::CommonJs,
                    },
                );
                host.cached
                    .insert(url.to_owned(), (RequiredKind::Module, b"unused".to_vec()));
            }
            let (mut runtime, mut realm, host) = code_loader_realm(host);
            run_code_script(
                &mut runtime,
                &mut realm,
                "const main = loadModuleSync('app:///main.mjs', 'exports, module');\n\
                 const lib = loadModuleSync('app:///lib.mjs', 'exports, module');\n\
                 globalThis.report = [main.kind, main.url, main.value.doubled,\n\
                   lib.value.url, globalThis.libRuns].join('|');",
            )
            .unwrap();
            assert_eq!(
                global_text(&realm, "globalThis.report"),
                "module|https://cdn.example/main.mjs|84|https://cdn.example/lib.mjs|1"
            );
            let loads: Vec<_> = host
                .borrow()
                .loads
                .iter()
                .map(|(url, _)| url.clone())
                .collect();
            assert_eq!(loads, ["app:///main.mjs", "app:///lib.mjs"]);
            assert!(realm.take_compiled().is_none(), "nothing is captured");
        }

        #[test]
        fn a_synchronous_load_of_module_bytecode_under_another_name_throws() {
            let mut host = CodeHost::default();
            host.files.insert(
                "app:///lib.mjs".to_owned(),
                RequiredSource {
                    url: "app:///lib.mjs".to_owned(),
                    body: RequiredBody::ModuleBytecode(module_bytecode(
                        "app:///other.mjs",
                        BYTECODE_LIB,
                    )),
                    kind: RequiredKind::Module,
                },
            );
            let (mut runtime, mut realm, _host) = code_loader_realm(host);
            let error = run_code_script(
                &mut runtime,
                &mut realm,
                "loadModuleSync('app:///lib.mjs', '');",
            )
            .unwrap_err();
            assert!(
                error
                    .message
                    .contains("module 'app:///lib.mjs' cannot be read"),
                "{error:?}"
            );
            let again = run_code_script_again(&mut realm, "loadModuleSync('app:///lib.mjs', '');")
                .unwrap_err();
            assert_eq!(again.message, error.message);
            assert_eq!(
                global_text(&realm, "String(globalThis.libRuns)"),
                "undefined"
            );
        }

        #[derive(Default)]
        struct CodeHost {
            files: HashMap<String, RequiredSource>,
            cached: HashMap<String, (RequiredKind, Vec<u8>)>,
            capture: bool,
            loads: Vec<(String, String)>,
        }

        impl CodeHost {
            fn capturing() -> Self {
                Self {
                    capture: true,
                    ..Self::default()
                }
            }

            fn file(mut self, url: &str, text: &str, kind: RequiredKind) -> Self {
                self.files.insert(
                    url.to_owned(),
                    RequiredSource {
                        url: url.to_owned(),
                        body: RequiredBody::Text(Arc::from(text)),
                        kind,
                    },
                );
                self
            }

            fn module(self, url: &str, text: &str) -> Self {
                self.file(url, text, RequiredKind::Module)
            }

            fn load(&mut self, url: &str, parameters: &str) -> Result<RequiredCode, String> {
                self.loads.push((url.to_owned(), parameters.to_owned()));
                let source = self
                    .files
                    .get(url)
                    .cloned()
                    .ok_or_else(|| format!("no such file: {url}"))?;
                Ok(RequiredCode {
                    source,
                    cached: self.cached.get(url).cloned(),
                    capture: self.capture,
                })
            }
        }

        fn code_loader_realm(host: CodeHost) -> (Runtime, Context, Rc<RefCell<CodeHost>>) {
            let runtime = Runtime::new().unwrap();
            let mut realm = runtime.create_context().unwrap();
            let host = Rc::new(RefCell::new(host));
            let loader = Rc::clone(&host);
            realm
                .register_synchronous_loader_with_code(
                    REQUIRE_MODULE,
                    "loadModuleSync",
                    move |url, parameters| loader.borrow_mut().load(url, parameters),
                )
                .unwrap();
            (runtime, realm, host)
        }

        fn run_code_script(
            runtime: &mut Runtime,
            realm: &mut Context,
            body: &str,
        ) -> Result<(), Error> {
            run_script(runtime, realm, body)
        }

        fn run_code_script_again(realm: &mut Context, body: &str) -> Result<(), Error> {
            realm
                .evaluate(EvalSource::new(body), EvalOptions::default())
                .map(|_| ())
        }

        fn capture_commonjs(url: &str, parameters: &str, text: &str) -> Vec<u8> {
            let (mut runtime, mut realm, _host) =
                code_loader_realm(CodeHost::capturing().file(url, text, RequiredKind::CommonJs));
            run_code_script(
                &mut runtime,
                &mut realm,
                &format!("loadModuleSync('{url}', '{parameters}');"),
            )
            .unwrap();
            let compiled = realm.take_compiled().unwrap();
            assert_eq!(
                compiled.kind,
                CompiledKind::CommonJs {
                    parameters: parameters.to_owned()
                }
            );
            compiled.bytecode
        }

        const CODE_COMMONJS: &str = "const helper = require('helper');\n\
             module.exports.answer = function answer() { return helper * 2; };\n\
             module.exports.fail = function fail() {\n\
               throw new Error('from commonjs');\n\
             };\n\
             globalThis.cjsRuns = (globalThis.cjsRuns ?? 0) + 1;\n";

        const RUN_COMMONJS: &str = "const loaded = loadModuleSync('app:///lib.cjs', 'exports, require, module');\n\
             const module = { exports: {} };\n\
             loaded.value.call(module.exports, module.exports, () => 21, module);\n\
             let stack = '';\n\
             try { module.exports.fail(); } catch (error) { stack = error.stack; }\n\
             globalThis.report = [loaded.kind, loaded.url, module.exports.answer(),\n\
               String(module.exports.answer), stack, globalThis.cjsRuns].join('|');";

        fn run_commonjs(host: CodeHost) -> (String, Vec<Compiled>, Vec<(String, String)>) {
            let (mut runtime, mut realm, host) = code_loader_realm(host);
            run_code_script(&mut runtime, &mut realm, RUN_COMMONJS).unwrap();
            let report = global_text(&realm, "globalThis.report");
            let loads = host.borrow().loads.clone();
            (report, take_all_compiled(&realm), loads)
        }

        #[test]
        fn a_captured_commonjs_wrapper_reads_back_as_the_function_its_text_compiled_to() {
            let (from_text, compiled, loads) = run_commonjs(CodeHost::capturing().file(
                "app:///lib.cjs",
                CODE_COMMONJS,
                RequiredKind::CommonJs,
            ));
            assert_eq!(
                loads,
                [(
                    "app:///lib.cjs".to_owned(),
                    "exports, require, module".to_owned()
                )],
                "the loader is told the parameter list"
            );
            let parts: Vec<_> = from_text.split('|').collect();
            assert_eq!(
                parts[..3],
                ["commonjs", "app:///lib.cjs", "42"],
                "{from_text}"
            );
            assert!(parts[3].contains("helper * 2"), "{from_text}");
            assert!(
                parts[4].contains("at fail (app:///lib.cjs:4:16)"),
                "{from_text}"
            );
            assert_eq!(parts[5], "1");
            assert_eq!(compiled.len(), 1);
            assert_eq!(compiled[0].name, "app:///lib.cjs");
            assert_eq!(
                compiled[0].kind,
                CompiledKind::CommonJs {
                    parameters: "exports, require, module".to_owned()
                }
            );

            for kind in [RequiredKind::CommonJs, RequiredKind::Detect] {
                let mut host = CodeHost::capturing().file("app:///lib.cjs", CODE_COMMONJS, kind);
                host.cached.insert(
                    "app:///lib.cjs".to_owned(),
                    (RequiredKind::CommonJs, compiled[0].bytecode.clone()),
                );
                let (from_bytecode, kept, _) = run_commonjs(host);
                assert_eq!(from_bytecode, from_text, "{kind:?}");
                assert!(kept.is_empty(), "a read wrapper keeps nothing");
            }
        }

        #[test]
        fn unusable_commonjs_bytecode_falls_back_to_the_text_and_captures_it() {
            let module_bytecode = {
                let (_runtime, scratch) = runtime_and_realm();
                frame_bytecode(
                    &scratch
                        .compile_module_bytecode("app:///lib.cjs", "export const a = 1;")
                        .unwrap(),
                )
            };
            let good =
                capture_commonjs("app:///lib.cjs", "exports, require, module", CODE_COMMONJS);
            let (from_text, _, _) = run_commonjs(CodeHost::default().file(
                "app:///lib.cjs",
                CODE_COMMONJS,
                RequiredKind::CommonJs,
            ));
            let cases: [(&str, RequiredKind, Vec<u8>); 5] = [
                (
                    "unframed garbage",
                    RequiredKind::CommonJs,
                    b"garbage".to_vec(),
                ),
                (
                    "framed garbage",
                    RequiredKind::CommonJs,
                    frame_bytecode(b"garbage"),
                ),
                (
                    "truncated",
                    RequiredKind::CommonJs,
                    good[..good.len() - 3].to_vec(),
                ),
                ("a module's", RequiredKind::CommonJs, module_bytecode),
                ("named a module", RequiredKind::Module, good.clone()),
            ];
            for (case, cached_kind, bytes) in cases {
                let mut host = CodeHost::default().file(
                    "app:///lib.cjs",
                    CODE_COMMONJS,
                    RequiredKind::CommonJs,
                );
                host.cached
                    .insert("app:///lib.cjs".to_owned(), (cached_kind, bytes));
                let (report, kept, _) = run_commonjs(host);
                assert_eq!(report, from_text, "{case}");
                assert_eq!(kept.len(), 1, "{case}: {kept:?}");
                assert_eq!(kept[0].name, "app:///lib.cjs", "{case}");
            }
        }

        #[test]
        fn json_is_never_read_from_bytecode_nor_captured() {
            let good = capture_commonjs("app:///data.json", "exports", "exports.a = 1;");
            let mut host = CodeHost::capturing().file(
                "app:///data.json",
                "{\"answer\": 42}",
                RequiredKind::Json,
            );
            host.cached.insert(
                "app:///data.json".to_owned(),
                (RequiredKind::CommonJs, good),
            );
            let (mut runtime, mut realm, _host) = code_loader_realm(host);
            run_code_script(
                &mut runtime,
                &mut realm,
                "const loaded = loadModuleSync('app:///data.json', 'exports');\n\
                 if (loaded.kind !== 'json' || loaded.value.answer !== 42) throw Error('json');",
            )
            .unwrap();
            assert!(realm.take_compiled().is_none());
        }

        #[test]
        fn a_required_module_graph_captures_and_reads_back_through_the_loader() {
            const SCRIPT: &str = "const loaded = loadModuleSync('app:///main.mjs', 'exports');\n\
                 globalThis.report = [loaded.kind, loaded.url, loaded.value.seen,\n\
                   loaded.value.text, globalThis.depRuns].join('|');";
            let dep = "globalThis.depRuns = (globalThis.depRuns ?? 0) + 1;\n\
                       export let n = 1;\nexport function inc() { n += 1; }";
            let main = "import { n, inc } from 'app:///dep.mjs';\n\
                        inc();\nexport const seen = n;\nexport const text = String(inc);";
            let host = || {
                CodeHost::capturing()
                    .module("app:///dep.mjs", dep)
                    .module("app:///main.mjs", main)
            };

            let (mut runtime, mut realm, text_host) = code_loader_realm(host());
            run_code_script(&mut runtime, &mut realm, SCRIPT).unwrap();
            let from_text = global_text(&realm, "globalThis.report");
            assert_eq!(
                from_text,
                "module|app:///main.mjs|2|function inc() { n += 1; }|1"
            );
            assert_eq!(
                text_host.borrow().loads,
                [
                    ("app:///main.mjs".to_owned(), "exports".to_owned()),
                    ("app:///dep.mjs".to_owned(), String::new()),
                ],
                "an inline import is asked with no parameter list"
            );
            let compiled = take_all_compiled(&realm);
            let names: Vec<_> = compiled.iter().map(|c| c.name.as_str()).collect();
            assert_eq!(names, ["app:///dep.mjs", "app:///main.mjs"]);

            let mut cached_host = host();
            for capture in &compiled {
                cached_host.cached.insert(
                    capture.name.clone(),
                    (RequiredKind::Module, capture.bytecode.clone()),
                );
            }
            let (mut runtime, mut realm, _host) = code_loader_realm(cached_host);
            run_code_script(&mut runtime, &mut realm, SCRIPT).unwrap();
            assert_eq!(global_text(&realm, "globalThis.report"), from_text);
            assert!(realm.take_compiled().is_none());
        }

        fn lent_bytes(context: &ContextInner) -> usize {
            let parked = context.required.borrow();
            parked.text.as_ref().map_or(0, |text| text.len())
                + parked
                    .module
                    .as_ref()
                    .map_or(0, |module| module.payload().len())
                + parked.cached.capacity()
        }

        fn lending_realm(host: CodeHost, script: &str) -> (Runtime, Context) {
            let (mut runtime, mut realm, _host) = code_loader_realm(host);
            let inner = Rc::downgrade(&realm.inner);
            realm
                .define_global_function("lent", 0, move |_| {
                    let bytes = inner.upgrade().map_or(0, |inner| lent_bytes(&inner));
                    Ok(HostValue::Number(f64::from(
                        u32::try_from(bytes).unwrap_or(u32::MAX),
                    )))
                })
                .unwrap();
            run_code_script(&mut runtime, &mut realm, script).unwrap();
            (runtime, realm)
        }

        #[test]
        fn a_realm_holds_nothing_a_cached_load_lent_once_the_load_has_read_it() {
            const SCRIPT: &str = "const json = loadModuleSync('app:///data.json', 'exports');\n\
                 const lib = loadModuleSync('app:///lib.cjs', 'exports, module');\n\
                 globalThis.lentAfterWrapper = lent();\n\
                 const module = { exports: {} };\n\
                 lib.value(module.exports, module);\n\
                 const main = loadModuleSync('app:///main.mjs', 'exports');\n\
                 globalThis.report = [json.value.answer, lib.kind, module.exports.answer,\n\
                   main.kind, main.value.seen, lentAfterWrapper, lentInDep, lentInMain].join('|');";
            let host = || {
                CodeHost::capturing()
                    .file("app:///data.json", "{\"answer\": 42}", RequiredKind::Json)
                    .file(
                        "app:///lib.cjs",
                        "module.exports.answer = 42;",
                        RequiredKind::CommonJs,
                    )
                    .module(
                        "app:///dep.mjs",
                        "globalThis.lentInDep = lent();\nexport const dep = 1;",
                    )
                    .module(
                        "app:///main.mjs",
                        "import { dep } from 'app:///dep.mjs';\n\
                         globalThis.lentInMain = lent();\nexport const seen = dep;",
                    )
            };

            let (_runtime, first) = lending_realm(host(), SCRIPT);
            assert_eq!(
                global_text(&first, "globalThis.report"),
                "42|commonjs|42|module|1|0|0|0"
            );
            assert_eq!(lent_bytes(&first.inner), 0);
            let compiled = take_all_compiled(&first);
            assert_eq!(compiled.len(), 3);

            let mut cached_host = host();
            for capture in &compiled {
                let kind = match capture.kind {
                    CompiledKind::Module => RequiredKind::Module,
                    CompiledKind::CommonJs { .. } => RequiredKind::CommonJs,
                };
                cached_host
                    .cached
                    .insert(capture.name.clone(), (kind, capture.bytecode.clone()));
            }
            let (_runtime, second) = lending_realm(cached_host, SCRIPT);
            assert!(
                second.take_compiled().is_none(),
                "every file was read from its bytecode"
            );
            assert_eq!(
                global_text(&second, "globalThis.report"),
                "42|commonjs|42|module|1|0|0|0"
            );
            assert_eq!(lent_bytes(&second.inner), 0);
        }

        #[test]
        fn interned_member_names_serve_every_realm_on_a_runtime() {
            let (runtime, first) = runtime_and_realm();
            let second = runtime.create_context().unwrap();
            let answer = first.member("answer").unwrap();
            let here = first
                .evaluate(
                    EvalSource::new("({ answer: () => 20 })"),
                    EvalOptions::default(),
                )
                .unwrap();
            let there = second
                .evaluate(
                    EvalSource::new("({ answer: () => 22 })"),
                    EvalOptions::default(),
                )
                .unwrap();

            assert_eq!(
                called_number(first.call_member(&here, &answer, &[])),
                Some(20.0)
            );
            assert_eq!(
                called_number(second.call_member(&there, &answer, &[])),
                Some(22.0)
            );

            let stranger = single_realm().member("answer").unwrap();
            assert_eq!(
                first.call_member(&here, &stranger, &[]).unwrap_err().kind,
                ErrorKind::WrongRealm
            );
        }

        #[test]
        fn native_modules_are_per_realm_under_one_specifier_namespace() {
            let (mut runtime, mut first) = runtime_and_realm();
            let mut second = runtime.create_context().unwrap();
            for (realm, answer) in [(&mut first, 20.0), (&mut second, 22.0)] {
                realm
                    .register_host_module_function("bobcat-internal:host", "answer", 0, move |_| {
                        Ok(HostValue::Number(answer))
                    })
                    .unwrap();
            }
            runtime
                .register_module_source(
                    "app:///entry.js",
                    "import { answer } from 'bobcat-internal:host';\n\
                     export const value = answer();",
                )
                .unwrap();

            for (realm, answer) in [(&mut first, 20.0), (&mut second, 22.0)] {
                let evaluation = realm
                    .evaluate(
                        EvalSource {
                            text: "await import('app:///entry.js');",
                            name: Some("bobcat:boot"),
                            line_offset: 0,
                        },
                        EvalOptions {
                            source_type: SourceType::Module,
                            ..EvalOptions::default()
                        },
                    )
                    .expect("boot module should start");
                runtime
                    .drain_pending_jobs(realm)
                    .expect("module jobs should settle");
                assert!(
                    realm
                        .settled_promise_result(&evaluation)
                        .expect("module evaluation should fulfill")
                        .is_some()
                );
                let namespace = realm.module_namespace("app:///entry.js").unwrap();
                assert_eq!(
                    realm.property(&namespace, "value").unwrap().as_number(),
                    Some(answer)
                );
            }

            let collision = runtime
                .register_module_source("bobcat-internal:host", "export {};")
                .expect_err("a native specifier is reserved runtime-wide");
            assert_eq!(collision.kind, ErrorKind::InvalidInput);

            drop(first);
            drop(second);
            runtime
                .register_module_source("bobcat-internal:host", "export {};")
                .expect("the specifier is free once every realm holding it is gone");
        }

        #[test]
        fn pending_jobs_from_every_realm_drain_through_the_runtime() {
            let (mut runtime, mut first) = runtime_and_realm();
            let mut second = runtime.create_context().unwrap();
            for (realm, answer) in [(&mut first, 20), (&mut second, 22)] {
                realm
                    .evaluate(
                        EvalSource::new(&format!(
                            "globalThis.answer = 0; \
                             Promise.resolve().then(() => {{ answer = {answer}; }})"
                        )),
                        EvalOptions::default(),
                    )
                    .unwrap();
            }

            assert_eq!(runtime.drain_pending_jobs(&first).unwrap(), 2);
            assert_eq!(number(&mut first, "answer"), Some(20.0));
            assert_eq!(number(&mut second, "answer"), Some(22.0));
        }

        #[test]
        fn a_host_function_may_call_into_a_sibling_realm() {
            let (runtime, mut first) = runtime_and_realm();
            let second = Rc::new(RefCell::new(runtime.create_context().unwrap()));
            let sibling = Rc::clone(&second);
            first
                .define_global_function("askSibling", 0, move |_| {
                    sibling
                        .borrow_mut()
                        .evaluate(EvalSource::new("21 * 2"), EvalOptions::default())
                        .map_err(|error| HostFunctionError::new(error.message))?
                        .as_number()
                        .map(HostValue::Number)
                        .ok_or_else(|| HostFunctionError::new("the sibling returned no number"))
                })
                .unwrap();

            let result = first
                .evaluate(EvalSource::new("askSibling()"), EvalOptions::default())
                .expect("a host function may reach a sibling realm");

            assert_eq!(result.as_number(), Some(42.0));
        }

        #[test]
        fn execution_limits_cover_realms_created_later() {
            let (kind, phase) = run_with_watchdog(|| {
                let (runtime, _first) = timed_realm();
                let second = runtime.create_context().expect("realm should initialize");
                let error = second
                    .evaluate(EvalSource::new("for (;;) {}"), EvalOptions::default())
                    .expect_err("a later realm shares the runtime's deadline");
                (error.kind, error.phase)
            });

            assert_eq!(kind, ErrorKind::ExecutionTimeout);
            assert_eq!(phase, ErrorPhase::Evaluate);
        }

        fn called_number(outcome: Result<CallOutcome, Error>) -> Option<f64> {
            match outcome.expect("the member should be callable") {
                CallOutcome::Called(value) => value.as_number(),
                CallOutcome::MemberAbsent => None,
            }
        }

        #[test]
        fn drains_pending_jobs() {
            let (mut runtime, realm) = runtime_and_realm();
            realm
                .evaluate(
                    EvalSource::new(
                        "globalThis.answer = 0; Promise.resolve().then(() => answer = 42)",
                    ),
                    EvalOptions::default(),
                )
                .unwrap();

            assert_eq!(runtime.drain_pending_jobs(&realm).unwrap(), 1);
            let result = realm
                .evaluate(EvalSource::new("answer"), EvalOptions::default())
                .unwrap();
            assert_eq!(result.as_number(), Some(42.0));
        }

        #[test]
        fn reports_sanitized_source_location_with_offset() {
            let realm = single_realm();
            let error = realm
                .evaluate(
                    EvalSource {
                        text: "throw new Error('nope')",
                        name: Some("fixture.js"),
                        line_offset: 6,
                    },
                    EvalOptions::default(),
                )
                .unwrap_err();

            assert_eq!(error.kind, ErrorKind::Exception);
            assert_eq!(error.name.as_deref(), Some("Error"));
            assert_eq!(error.message, "nope");
            assert_eq!(
                error
                    .location
                    .as_ref()
                    .and_then(|location| location.source.as_deref()),
                Some("fixture.js")
            );
            assert_eq!(
                error.location.as_ref().and_then(|location| location.line),
                Some(7)
            );
        }

        #[test]
        fn distinguishes_parse_errors_from_thrown_syntax_errors() {
            let realm = single_realm();
            let parse_error = realm
                .evaluate(EvalSource::new("const = 1"), EvalOptions::default())
                .unwrap_err();
            let thrown_error = realm
                .evaluate(
                    EvalSource::new("throw new SyntaxError('runtime')"),
                    EvalOptions::default(),
                )
                .unwrap_err();

            assert_eq!(parse_error.kind, ErrorKind::Syntax);
            assert_eq!(
                thrown_error.kind,
                ErrorKind::Exception,
                "parse={parse_error:?}, thrown={thrown_error:?}"
            );
        }

        #[test]
        fn line_offset_preserves_hashbang_semantics() {
            for terminator in ["\n", "\r", "\r\n", "\u{2028}", "\u{2029}"] {
                let realm = single_realm();
                let text = format!("#!/usr/bin/env qjs{terminator}40 + 2");
                let result = realm
                    .evaluate(
                        EvalSource {
                            text: &text,
                            name: Some("hashbang.js"),
                            line_offset: 6,
                        },
                        EvalOptions::default(),
                    )
                    .unwrap();

                assert_eq!(result.as_number(), Some(42.0));
            }
        }

        #[test]
        fn arbitrary_big_int_is_canonical() {
            let realm = single_realm();
            let decimal = "1234567890123456789012345678901234567890";
            let value = realm.big_int_decimal(decimal).unwrap();

            assert_eq!(value.kind(), ValueKind::BigInt);
            assert_eq!(value.to_big_int_decimal().unwrap(), decimal);
            assert_eq!(
                realm.big_int_decimal("01").unwrap_err().kind,
                ErrorKind::InvalidInput
            );
        }

        #[test]
        fn reports_unhandled_promise_rejections_at_checkpoint() {
            let (mut runtime, realm) = runtime_and_realm();
            realm
                .evaluate(
                    EvalSource::new("void Promise.reject(new Error('unhandled'))"),
                    EvalOptions::default(),
                )
                .unwrap();

            let error = runtime.drain_pending_jobs(&realm).unwrap_err();
            assert_eq!(error.phase, ErrorPhase::PendingJob);
            assert_eq!(error.name.as_deref(), Some("Error"));
            assert_eq!(error.message, "unhandled");
        }

        #[test]
        fn clears_rejections_handled_before_checkpoint_finishes() {
            let (mut runtime, realm) = runtime_and_realm();
            realm
                .evaluate(
                    EvalSource::new(
                        "const rejected = Promise.reject(new Error('handled')); \
                     Promise.resolve().then(() => rejected.catch(() => {}))",
                    ),
                    EvalOptions::default(),
                )
                .unwrap();

            assert!(runtime.drain_pending_jobs(&realm).unwrap() > 0);
        }

        #[test]
        fn a_rejection_is_reported_only_to_the_realm_that_left_it() {
            let (mut runtime, first) = runtime_and_realm();
            let second = runtime.create_context().expect("a second realm");
            first
                .evaluate(
                    EvalSource::new("void Promise.reject(new Error('the first realm'))"),
                    EvalOptions::default(),
                )
                .unwrap();
            second
                .evaluate(
                    EvalSource::new("globalThis.answer = 0"),
                    EvalOptions::default(),
                )
                .unwrap();

            runtime
                .drain_pending_jobs(&second)
                .expect("a sibling's checkpoint does not inherit the failure");
            assert!(!runtime.has_pending_jobs());

            let error = runtime
                .drain_pending_jobs(&first)
                .expect_err("the realm that left it still hears about it");
            assert_eq!(error.message, "the first realm");
            assert!(runtime.drain_pending_jobs(&first).is_ok(), "and only once");
        }

        #[test]
        fn a_realm_reports_its_own_rejection_past_a_siblings() {
            let (mut runtime, first) = runtime_and_realm();
            let second = runtime.create_context().expect("a second realm");
            first
                .evaluate(
                    EvalSource::new("void Promise.reject(new Error('first'))"),
                    EvalOptions::default(),
                )
                .unwrap();
            second
                .evaluate(
                    EvalSource::new("void Promise.reject(new Error('second'))"),
                    EvalOptions::default(),
                )
                .unwrap();

            let error = runtime.drain_pending_jobs(&second).unwrap_err();
            assert_eq!(error.message, "second");
            let error = runtime.drain_pending_jobs(&first).unwrap_err();
            assert_eq!(error.message, "first");
        }

        #[test]
        fn preserves_multiple_unhandled_rejections() {
            let (mut runtime, realm) = runtime_and_realm();
            realm
                .evaluate(
                    EvalSource::new(
                        "void Promise.reject(new Error('first')); \
                     void Promise.reject(new Error('second'))",
                    ),
                    EvalOptions::default(),
                )
                .unwrap();

            let first = runtime.drain_pending_jobs(&realm).unwrap_err();
            let second = runtime.drain_pending_jobs(&realm).unwrap_err();
            assert_eq!(first.message, "first");
            assert_eq!(second.message, "second");
        }

        fn number(realm: &mut Context, source: &str) -> Option<f64> {
            realm
                .evaluate(EvalSource::new(source), EvalOptions::default())
                .expect("evaluation should succeed")
                .as_number()
        }

        #[test]
        fn a_host_function_is_callable_from_javascript() {
            let mut realm = single_realm();
            realm
                .define_global_function("double", 1, |arguments| {
                    let HostArgument::Number(value) = arguments[0] else {
                        return Err(HostFunctionError::new("expected a number"));
                    };
                    Ok(HostValue::Number(value * 2.0))
                })
                .unwrap();
            assert_eq!(number(&mut realm, "double(21)"), Some(42.0));
        }

        #[test]
        fn a_host_function_keeps_state_across_calls() {
            let mut realm = single_realm();
            let mut calls = 0.0;
            realm
                .define_global_function("tick", 0, move |_| {
                    calls += 1.0;
                    Ok(HostValue::Number(calls))
                })
                .unwrap();
            assert_eq!(number(&mut realm, "tick(); tick(); tick()"), Some(3.0));
        }

        #[test]
        fn every_primitive_crosses_the_host_boundary() {
            let mut realm = single_realm();
            realm
                .define_global_function("describe", 1, |arguments| {
                    Ok(HostValue::String(match &arguments[0] {
                        HostArgument::Undefined => "undefined".to_owned(),
                        HostArgument::Null => "null".to_owned(),
                        HostArgument::Boolean(value) => format!("boolean:{value}"),
                        HostArgument::Number(value) => format!("number:{value}"),
                        HostArgument::String(value) => format!("string:{value}"),
                        HostArgument::Structured(_) => "structured".to_owned(),
                        HostArgument::Bytes(value) => format!("bytes:{}", value.len()),
                        HostArgument::Transferred(_) | HostArgument::Revive(_) => {
                            "transferred".to_owned()
                        }
                    }))
                })
                .unwrap();
            for (call, expected) in [
                ("describe(undefined)", "undefined"),
                ("describe(null)", "null"),
                ("describe(true)", "boolean:true"),
                ("describe(1.5)", "number:1.5"),
                ("describe('hi')", "string:hi"),
                ("describe({})", "structured"),
            ] {
                let value = realm
                    .evaluate(EvalSource::new(call), EvalOptions::default())
                    .unwrap();
                let units = value.to_utf16().unwrap();
                assert_eq!(String::from_utf16(&units).unwrap(), expected, "{call}");
            }
        }

        #[test]
        fn a_missing_argument_arrives_as_undefined() {
            let mut realm = single_realm();
            realm
                .define_global_function("arity", 2, |arguments| {
                    #[allow(clippy::cast_precision_loss, reason = "an argument count is tiny")]
                    Ok(HostValue::Number(arguments.len() as f64))
                })
                .unwrap();
            assert_eq!(number(&mut realm, "arity()"), Some(0.0));
            assert_eq!(number(&mut realm, "arity(1, 2, 3)"), Some(3.0));
        }

        #[test]
        fn a_value_the_serializer_refuses_throws_in_the_realm() {
            let mut realm = single_realm();
            realm
                .define_global_function("take", 1, |_| Ok(HostValue::Undefined))
                .unwrap();
            for (call, fragment) in [
                ("take(function f() {})", "unsupported object class"),
                ("take(new Map())", "unsupported object class"),
                ("take(Symbol('s'))", "unsupported tag"),
            ] {
                let error = realm
                    .evaluate(EvalSource::new(call), EvalOptions::default())
                    .expect_err(call);
                assert!(error.message.contains(fragment), "{call}: {error:?}");
            }
            realm
                .evaluate(EvalSource::new("take({ a: 1 })"), EvalOptions::default())
                .unwrap();
        }

        #[test]
        fn a_host_error_becomes_a_catchable_javascript_exception() {
            let mut realm = single_realm();
            realm
                .define_global_function("boom", 0, |_| {
                    Err(HostFunctionError::new("the host said no"))
                })
                .unwrap();
            let value = realm
                .evaluate(
                    EvalSource::new("(() => { try { boom(); return 'unreachable'; } catch (error) { return error.message; } })()"),
                    EvalOptions::default(),
                )
                .unwrap();
            let units = value.to_utf16().unwrap();
            assert_eq!(String::from_utf16(&units).unwrap(), "the host said no");
        }

        #[test]
        fn a_panicking_host_function_becomes_an_exception_not_an_unwind() {
            let mut realm = single_realm();
            realm
                .define_global_function("explode", 0, |_| panic!("host bug"))
                .unwrap();
            let previous = panic::take_hook();
            panic::set_hook(Box::new(|_| {}));
            let error = realm.evaluate(EvalSource::new("explode()"), EvalOptions::default());
            panic::set_hook(previous);
            let error = error.expect_err("the panic should surface as an exception");
            assert!(error.message.contains("panicked"), "{error:?}");
        }

        #[test]
        fn a_panicking_host_function_does_not_poison_its_slot() {
            let mut realm = single_realm();
            let mut calls = 0.0;
            realm
                .define_global_function("flaky", 1, move |arguments| {
                    calls += 1.0;
                    if matches!(arguments[0], HostArgument::Boolean(true)) {
                        panic!("host bug");
                    }
                    Ok(HostValue::Number(calls))
                })
                .unwrap();

            let previous = panic::take_hook();
            panic::set_hook(Box::new(|_| {}));
            let error = realm.evaluate(EvalSource::new("flaky(true)"), EvalOptions::default());
            panic::set_hook(previous);
            assert!(error.is_err());

            assert_eq!(number(&mut realm, "flaky(false)"), Some(2.0));
        }

        #[test]
        fn global_object_and_set_property_round_trip() {
            let mut realm = single_realm();
            let global = realm.global_object().unwrap();
            assert_eq!(global.kind(), ValueKind::Object);
            let value = realm.number(11.0).unwrap();
            realm.set_property(&global, "answer", &value).unwrap();
            assert_eq!(number(&mut realm, "answer"), Some(11.0));
        }

        #[test]
        fn set_property_rejects_a_value_from_another_realm() {
            let realm = single_realm();
            let other = single_realm();
            let global = realm.global_object().unwrap();
            let foreign = other.number(1.0).unwrap();
            let error = realm
                .set_property(&global, "x", &foreign)
                .expect_err("cross-realm value");
            assert_eq!(error.kind, ErrorKind::WrongRealm);
        }

        #[test]
        fn a_host_function_can_be_installed_on_an_ordinary_object() {
            let mut realm = single_realm();
            let namespace = realm
                .evaluate(
                    EvalSource::new("globalThis.lynx = {}; globalThis.lynx"),
                    EvalOptions::default(),
                )
                .unwrap();
            let function = realm
                .function("version", 0, |_| Ok(HostValue::Number(3.2)))
                .unwrap();
            realm
                .set_property(&namespace, "version", &function)
                .unwrap();
            assert_eq!(number(&mut realm, "lynx.version()"), Some(3.2));
        }

        #[test]
        fn a_host_function_reports_its_name_and_arity() {
            let mut realm = single_realm();
            realm
                .define_global_function("named", 2, |_| Ok(HostValue::Undefined))
                .unwrap();
            assert_eq!(number(&mut realm, "named.length"), Some(2.0));
            let value = realm
                .evaluate(EvalSource::new("named.name"), EvalOptions::default())
                .unwrap();
            let units = value.to_utf16().unwrap();
            assert_eq!(String::from_utf16(&units).unwrap(), "named");
        }

        fn text_of(realm: &mut Context, expression: &str) -> String {
            let value = realm
                .evaluate(EvalSource::new(expression), EvalOptions::default())
                .expect("evaluate");
            String::from_utf16(&value.to_utf16().expect("text")).expect("well-formed")
        }

        #[test]
        fn a_member_call_passes_every_primitive_through() {
            let mut realm = single_realm();
            realm
                .evaluate(
                    EvalSource::new(
                        "globalThis.host = { seen: null }; \
                         host.take = function take(...args) { host.seen = args; }; \
                         globalThis.host",
                    ),
                    EvalOptions::default(),
                )
                .unwrap();
            let host = realm
                .evaluate(EvalSource::new("globalThis.host"), EvalOptions::default())
                .unwrap();
            let take = realm.member("take").unwrap();
            let outcome = realm
                .call_member(
                    &host,
                    &take,
                    &[
                        HostArgument::Undefined,
                        HostArgument::Null,
                        HostArgument::Boolean(true),
                        HostArgument::Number(-2.5),
                        HostArgument::String("a\u{1f980}b"),
                    ],
                )
                .unwrap();
            assert!(matches!(outcome, CallOutcome::Called(_)));
            assert_eq!(
                text_of(&mut realm, "host.seen.map(v => typeof v).join(',')"),
                "undefined,object,boolean,number,string"
            );
            assert_eq!(number(&mut realm, "host.seen[3]"), Some(-2.5));
            assert_eq!(text_of(&mut realm, "host.seen[4]"), "a\u{1f980}b");
        }

        #[test]
        fn a_member_call_survives_more_arguments_than_the_inline_capacity() {
            let realm = single_realm();
            let host = realm
                .evaluate(
                    EvalSource::new(
                        "globalThis.host = { sum(...args) { \
                           return args.reduce((a, b) => a + b, 0); } }; globalThis.host",
                    ),
                    EvalOptions::default(),
                )
                .unwrap();
            let sum = realm.member("sum").unwrap();
            let count = u32::try_from(CALL_INLINE_ARGS).unwrap() + 8;
            let arguments: Vec<HostArgument<'_>> = (0..count)
                .map(|i| HostArgument::Number(f64::from(i)))
                .collect();
            let CallOutcome::Called(total) = realm.call_member(&host, &sum, &arguments).unwrap()
            else {
                panic!("the member ran");
            };
            assert_eq!(total.as_number(), Some(f64::from(count * (count - 1) / 2)));
        }

        #[test]
        fn an_unpublished_member_is_absent_rather_than_an_error() {
            let realm = single_realm();
            let host = realm
                .evaluate(
                    EvalSource::new("globalThis.host = { notAFunction: 7 }; globalThis.host"),
                    EvalOptions::default(),
                )
                .unwrap();
            for name in ["missing", "notAFunction"] {
                let member = realm.member(name).unwrap();
                let outcome = realm.call_member(&host, &member, &[]).unwrap();
                assert!(matches!(outcome, CallOutcome::MemberAbsent), "{name}");
            }
        }

        #[test]
        fn a_throwing_member_reports_its_exception() {
            let realm = single_realm();
            let host = realm
                .evaluate(
                    EvalSource::new(
                        "globalThis.host = { boom() { throw new Error('listener'); } }; \
                         globalThis.host",
                    ),
                    EvalOptions::default(),
                )
                .unwrap();
            let boom = realm.member("boom").unwrap();
            let error = realm
                .call_member(&host, &boom, &[])
                .expect_err("the member threw");
            assert_eq!(error.kind, ErrorKind::Exception);
            assert!(error.message.contains("listener"), "{error:?}");
        }

        #[test]
        fn a_member_name_from_another_realm_is_refused() {
            let realm = single_realm();
            let other = single_realm();
            let host = realm.global_object().unwrap();
            let foreign = other.member("anything").unwrap();
            let error = realm
                .call_member(&host, &foreign, &[])
                .expect_err("cross-realm member");
            assert_eq!(error.kind, ErrorKind::WrongRealm);
        }

        #[test]
        fn an_interned_member_outlives_its_realm_handle() {
            let member = {
                let realm = single_realm();
                realm.member("kept").unwrap()
            };
            drop(member);
        }

        #[test]
        fn an_ill_formed_utf16_argument_is_rejected_at_the_boundary() {
            let mut realm = single_realm();
            realm
                .define_global_function("take", 1, |_| Ok(HostValue::Undefined))
                .unwrap();
            let error = realm
                .evaluate(EvalSource::new("take('\\uD800')"), EvalOptions::default())
                .expect_err("a lone surrogate");
            assert!(error.message.contains("ill-formed UTF-16"), "{error:?}");
        }

        #[test]
        fn a_property_name_with_a_nul_byte_is_rejected() {
            let realm = single_realm();
            let error = realm
                .function("bad\0name", 0, |_| Ok(HostValue::Undefined))
                .expect_err("a NUL in the name");
            assert_eq!(error.kind, ErrorKind::InvalidInput);
        }

        type Realms = Rc<RefCell<Vec<Context>>>;

        fn keep_realms(realms: &Realms) -> Box<ShadowRealmHook> {
            let realms = Rc::downgrade(realms);
            Box::new(move |mut child| {
                let realms = realms.upgrade().ok_or("the test let its realms go")?;
                child
                    .install_shadow_realm(keep_realms(&realms))
                    .map_err(|error| error.message)?;
                realms.borrow_mut().push(child);
                Ok(())
            })
        }

        const SHADOW_PRELUDE: &str = "globalThis.thrown = (f) => {
            try { f(); return 'no throw'; } catch (e) {
                const name = e === null || typeof e !== 'object' ? 'primitive'
                    : e.constructor === TypeError ? 'TypeError'
                    : e.constructor === SyntaxError ? 'SyntaxError'
                    : e.constructor === Error ? 'Error'
                    : 'foreign ' + e.name;
                return name + ': ' + (typeof e === 'object' && e !== null ? e.message : String(e));
            }
        };";

        fn shadow_parent_with(options: RuntimeOptions) -> (Runtime, Context, Realms) {
            let runtime = Runtime::with_options(options).expect("runtime should initialize");
            let mut parent = runtime.create_context().expect("realm should initialize");
            let realms = Realms::default();
            parent
                .install_shadow_realm(keep_realms(&realms))
                .expect("ShadowRealm should install");
            run(&mut parent, SHADOW_PRELUDE);
            (runtime, parent, realms)
        }

        fn shadow_parent() -> (Runtime, Context, Realms) {
            shadow_parent_with(RuntimeOptions::default())
        }

        fn run(realm: &mut Context, source: &str) -> Value {
            realm
                .evaluate(EvalSource::new(source), EvalOptions::default())
                .unwrap_or_else(|error| panic!("{source}: {error:?}"))
        }

        fn run_text(realm: &mut Context, source: &str) -> String {
            let value = run(realm, source);
            let units = value
                .to_utf16()
                .unwrap_or_else(|error| panic!("{source}: {error:?}"));
            String::from_utf16(&units).expect("test strings are well-formed")
        }

        fn assert_js(realm: &mut Context, source: &str) {
            assert_eq!(run(realm, source).as_boolean(), Some(true), "{source}");
        }

        #[test]
        fn shadow_realm_primitives_cross_and_globals_stay_apart() {
            let (_runtime, mut parent, realms) = shadow_parent();
            assert_js(
                &mut parent,
                "globalThis.r = new ShadowRealm(); globalThis.marker = 'parent'; true",
            );
            assert_eq!(realms.borrow().len(), 1);
            for check in [
                "r.evaluate('1 + 1') === 2",
                "r.evaluate('\"a\" + \"b\"') === 'ab'",
                "r.evaluate('10n') === 10n",
                "r.evaluate('null') === null",
                "r.evaluate('undefined') === undefined",
                "r.evaluate('Symbol.iterator') === Symbol.iterator",
                "r.evaluate('Symbol.for(\"shared\")') === Symbol.for('shared')",
                "r.evaluate('typeof marker') === 'undefined'",
                "r.evaluate('globalThis.marker = \"child\"') === 'child' && marker === 'parent'",
                "r.evaluate('Object.getPrototypeOf([]) === Array.prototype')",
                "Object.prototype.toString.call(r) === '[object ShadowRealm]'",
                "r.evaluate.length === 1 && r.importValue.length === 2",
                "ShadowRealm.length === 0 && ShadowRealm.name === 'ShadowRealm'",
                "Object.getPrototypeOf(r) === ShadowRealm.prototype",
            ] {
                assert_js(&mut parent, check);
            }
            let marker = run_text(&mut realms.borrow_mut()[0], "marker");
            assert_eq!(marker, "child");
        }

        #[test]
        fn shadow_realm_evaluate_is_an_indirect_eval() {
            let (_runtime, mut parent, _realms) = shadow_parent();
            run(&mut parent, "globalThis.r = new ShadowRealm()");
            for check in [
                "r.evaluate('let a = 1; a') === 1",
                "r.evaluate('typeof a') === 'undefined'",
                "r.evaluate('var b = 2; b') === 2",
                "r.evaluate('b') === 2",
                "r.evaluate('let b = 9; b') === 9 && r.evaluate('b') === 2",
                "r.evaluate('let a = 3; a') === 3",
                "r.evaluate('const c = 4; c') === 4 && r.evaluate('const c = 5; c') === 5",
            ] {
                assert_js(&mut parent, check);
            }
        }

        #[test]
        fn shadow_realm_constructor_and_brand_checks() {
            let (_runtime, mut parent, realms) = shadow_parent();
            run(&mut parent, "globalThis.r = new ShadowRealm()");
            assert_eq!(
                run_text(&mut parent, "thrown(() => ShadowRealm())"),
                "TypeError: must be called with new"
            );
            for source in [
                "thrown(() => r.evaluate(1))",
                "thrown(() => r.evaluate.call({}, '1'))",
                "thrown(() => ShadowRealm.prototype.evaluate('1'))",
                "thrown(() => r.importValue.call(1, 'x', 'y'))",
            ] {
                let thrown = run_text(&mut parent, source);
                assert!(thrown.starts_with("TypeError: "), "{source}: {thrown}");
            }
            assert_js(
                &mut parent,
                "class Sub extends ShadowRealm { three() { return this.evaluate('3'); } }
                 const sub = new Sub();
                 sub.three() === 3 && sub instanceof ShadowRealm
                     && Object.getPrototypeOf(sub) === Sub.prototype",
            );
            assert_js(
                &mut parent,
                "const d = Object.getOwnPropertyDescriptor(ShadowRealm, 'prototype');
                 !d.writable && !d.enumerable && !d.configurable
                     && ShadowRealm.prototype.constructor === ShadowRealm",
            );
            assert_js(
                &mut parent,
                "const g = Object.getOwnPropertyDescriptor(globalThis, 'ShadowRealm');
                 g.writable && !g.enumerable && g.configurable",
            );
            assert_eq!(realms.borrow().len(), 2);
        }

        #[test]
        fn shadow_realm_wraps_functions_both_ways() {
            let (_runtime, mut parent, _realms) = shadow_parent();
            run(&mut parent, "globalThis.r = new ShadowRealm()");
            for check in [
                "r.evaluate('(f, x) => f(f(x))')(x => x * 2, 5) === 20",
                "const g = r.evaluate('(function named(a, b, c) {})');
                 typeof g === 'function' && g.name === 'named' && g.length === 3
                     && Object.getPrototypeOf(g) === Function.prototype",
                "const id = r.evaluate('x => x'); const k = () => 1; const back = id(k);
                 back !== k && back() === 1 && id(id) !== id && typeof id(id) === 'function'",
                "const d = Object.getOwnPropertyDescriptor(r.evaluate('function f() {}; f'), 'name');
                 d.value === 'f' && !d.writable && !d.enumerable && d.configurable",
            ] {
                assert_js(&mut parent, check);
            }
            let thrown = run_text(
                &mut parent,
                "const w = r.evaluate('(function () {})'); thrown(() => new w())",
            );
            assert!(thrown.starts_with("TypeError: "), "{thrown}");
        }

        #[test]
        fn shadow_realm_copies_name_and_length_through_the_boundary() {
            let (_runtime, mut parent, _realms) = shadow_parent();
            run(&mut parent, "globalThis.r = new ShadowRealm()");
            assert_eq!(
                run_text(
                    &mut parent,
                    "thrown(() => r.evaluate('const f = () => 1; \
                     Object.defineProperty(f, \"name\", { get() { throw new Error(\"no name\"); } }); \
                     f'))",
                ),
                "TypeError: no name"
            );
            for (length, expected) in [
                ("Infinity", "Infinity"),
                ("-Infinity", "0"),
                ("-1", "0"),
                ("\"x\"", "0"),
                ("2.7", "2"),
                ("NaN", "0"),
            ] {
                let source = format!(
                    "String(r.evaluate('const f = () => 1; \
                     Object.defineProperty(f, \"length\", {{ value: {length} }}); f').length)"
                );
                assert_eq!(run_text(&mut parent, &source), expected, "{length}");
            }
            assert_js(
                &mut parent,
                "r.evaluate('const f = () => 1; delete f.length; f').length === 0
                     && r.evaluate('const f = () => 1; Object.defineProperty(f, \"name\", { value: 3 }); f').name === ''",
            );
        }

        #[test]
        fn shadow_realm_refuses_objects_that_are_not_callable() {
            let (_runtime, mut parent, _realms) = shadow_parent();
            run(&mut parent, "globalThis.r = new ShadowRealm()");
            for source in [
                "thrown(() => r.evaluate('({})'))",
                "thrown(() => r.evaluate('[]'))",
                "thrown(() => r.evaluate('x => 1')({}))",
                "thrown(() => r.evaluate('async () => 1')())",
            ] {
                let thrown = run_text(&mut parent, source);
                assert!(
                    thrown.starts_with("TypeError: an object that is not callable"),
                    "{source}: {thrown}"
                );
            }
        }

        #[test]
        fn shadow_realm_errors_cross_as_copies() {
            let (_runtime, mut parent, _realms) = shadow_parent();
            run(&mut parent, "globalThis.r = new ShadowRealm()");
            for (source, expected) in [
                (
                    "thrown(() => r.evaluate('throw new RangeError(\"boom\")'))",
                    "TypeError: boom",
                ),
                (
                    "thrown(() => r.evaluate('throw { message: \"secret\" }'))",
                    "TypeError: a value thrown across a ShadowRealm boundary",
                ),
                (
                    "thrown(() => r.evaluate('throw \"text\"'))",
                    "TypeError: a value thrown across a ShadowRealm boundary",
                ),
                (
                    "thrown(() => r.evaluate('const e = new Error(); \
                     Object.defineProperty(e, \"message\", { get() { globalThis.ran = true; return \"x\"; } }); \
                     throw e'))",
                    "TypeError: a value thrown across a ShadowRealm boundary",
                ),
                (
                    "thrown(() => r.evaluate('throw new SyntaxError(\"thrown\")'))",
                    "TypeError: thrown",
                ),
                (
                    "thrown(() => r.evaluate('() => { throw new Error(\"called\"); }')())",
                    "TypeError: called",
                ),
                (
                    "thrown(() => r.evaluate('f => f()')(() => { throw new Error('parent'); }))",
                    "TypeError: parent",
                ),
            ] {
                assert_eq!(run_text(&mut parent, source), expected, "{source}");
            }
            assert_js(&mut parent, "r.evaluate('globalThis.ran') === undefined");
            let parse = run_text(&mut parent, "thrown(() => r.evaluate('('))");
            assert!(parse.starts_with("SyntaxError: "), "{parse}");
            assert_js(
                &mut parent,
                "(() => {
                    try { r.evaluate('throw new Error(\"a\".repeat(1000))'); }
                    catch (e) { return e.constructor === TypeError && e.message === 'a'.repeat(1000); }
                })()",
            );
        }

        #[test]
        fn shadow_realm_wraps_the_receiver() {
            let (_runtime, mut parent, _realms) = shadow_parent();
            run(&mut parent, "globalThis.r = new ShadowRealm()");
            for check in [
                "r.evaluate('(function () { return typeof this; })').call(1) === 'object'",
                "r.evaluate('(function () { \"use strict\"; return typeof this; })').call(1) === 'number'",
                "r.evaluate('(function () { return this === globalThis; })')()",
                "r.evaluate('(function () { \"use strict\"; return this === undefined; })')()",
                "r.evaluate('(function () { \"use strict\"; return typeof this === \"function\" ? this() : -1; })')
                     .call(() => 7) === 7",
            ] {
                assert_js(&mut parent, check);
            }
            let thrown = run_text(
                &mut parent,
                "thrown(() => r.evaluate('(function () { return 1; })').call({}))",
            );
            assert!(thrown.starts_with("TypeError: "), "{thrown}");
        }

        #[test]
        fn shadow_realm_import_value_resolves_a_wrapped_export_of_the_child() {
            let (mut runtime, mut parent, realms) = shadow_parent();
            runtime
                .register_module_source(
                    "app:counter",
                    "export let count = 0;
                     export function bump() { count += 1; return count; }
                     export function where() { return globalThis.marker; }",
                )
                .unwrap();
            run(
                &mut parent,
                "globalThis.r = new ShadowRealm();
                 r.evaluate('globalThis.marker = \"child\"');
                 globalThis.marker = 'parent';
                 globalThis.results = [];
                 r.importValue('app:counter', 'bump')
                     .then((bump) => { results.push(bump(), bump()); return r.importValue('app:counter', 'where'); })
                     .then((where) => results.push(where(), typeof where));",
            );
            runtime.drain_pending_jobs(&parent).unwrap();
            assert_eq!(
                run_text(&mut parent, "results.join()"),
                "1,2,child,function"
            );
            assert!(parent.module_namespace("app:counter").is_err());
            assert!(
                realms.borrow_mut()[0]
                    .module_namespace("app:counter")
                    .is_ok()
            );
            run(
                &mut parent,
                "import('app:counter').then((m) => results.push(m.bump()))",
            );
            runtime.drain_pending_jobs(&parent).unwrap();
            assert_eq!(
                run_text(&mut parent, "results.join()"),
                "1,2,child,function,1"
            );
        }

        #[test]
        fn shadow_realm_import_value_failures_reject_in_the_caller() {
            let (mut runtime, mut parent, realms) = shadow_parent();
            runtime
                .register_module_source(
                    "app:answer",
                    "export const answer = 42; export const data = {};",
                )
                .unwrap();
            runtime
                .register_module_source("app:throws", "throw new Error('module boom');")
                .unwrap();
            run(
                &mut parent,
                "globalThis.r = new ShadowRealm();
                 globalThis.reasons = [];
                 const note = (p) => p.then(
                     () => reasons.push('fulfilled'),
                     (e) => reasons.push((e.constructor === TypeError ? 'TypeError: ' : 'foreign: ') + e.message));
                 note(r.importValue('app:answer', 'missing'));
                 note(r.importValue('app:throws', 'anything'));
                 note(r.importValue('app:none', 'anything'));
                 note(r.importValue('app:answer', 'data'));",
            );
            runtime.drain_pending_jobs(&parent).unwrap();
            assert_eq!(
                run_text(&mut parent, "reasons.sort().join('\\n')"),
                "TypeError: an object that is not callable cannot cross a ShadowRealm boundary\n\
                 TypeError: module 'app:answer' has no export named 'missing'\n\
                 TypeError: module 'app:none' is not preloaded\n\
                 TypeError: module boom"
            );
            for source in [
                "thrown(() => r.importValue('app:answer', 1))",
                "thrown(() => r.importValue.call({}, 'app:answer', 'answer'))",
            ] {
                let thrown = run_text(&mut parent, source);
                assert!(thrown.starts_with("TypeError: "), "{source}: {thrown}");
            }
            assert_eq!(
                run_text(
                    &mut parent,
                    "thrown(() => r.importValue({ toString() { throw new Error('own'); } }, 'x'))",
                ),
                "Error: own"
            );
            run(
                &mut parent,
                "r.importValue('app:none', 'answer'); undefined",
            );
            runtime
                .drain_pending_jobs(&realms.borrow()[0])
                .expect("the child has nothing unhandled");
            let error = runtime
                .drain_pending_jobs(&parent)
                .expect_err("the caller's rejection");
            assert_eq!(error.name.as_deref(), Some("TypeError"));
            assert!(error.message.contains("app:none"), "{error:?}");
        }

        #[test]
        fn shadow_realm_import_value_defers_to_the_childs_own_loader() {
            let mut runtime = Runtime::new().unwrap();
            let mut parent = runtime.create_context().unwrap();
            let realms = Realms::default();
            let kept = Rc::downgrade(&realms);
            parent
                .install_shadow_realm(move |mut child| {
                    child.enable_module_loading(|_, name| Ok(name.to_owned()));
                    kept.upgrade()
                        .ok_or("the test let its realms go")?
                        .borrow_mut()
                        .push(child);
                    Ok(())
                })
                .unwrap();
            run(
                &mut parent,
                "(() => {
                    const r = new ShadowRealm();
                    r.importValue('app:///late.js', 'value').then((v) => { globalThis.late = v; });
                 })();",
            );
            runtime.run_gc();
            assert!(realms.borrow()[0].is_referenced_across_realms());
            assert_eq!(parent.take_module_request(), None);
            {
                let mut realms = realms.borrow_mut();
                let child = &mut realms[0];
                assert_eq!(
                    child.take_module_request().as_deref(),
                    Some("app:///late.js")
                );
                child
                    .complete_module(
                        "app:///late.js",
                        Ok(("app:///late.js", "export const value = 7;")),
                    )
                    .unwrap();
                child.resume_module_loads().unwrap();
            }
            runtime.drain_pending_jobs(&parent).unwrap();
            assert_js(&mut parent, "late === 7");
            runtime.run_gc();
            assert!(!realms.borrow()[0].is_referenced_across_realms());
        }

        #[test]
        fn shadow_realm_hook_receives_a_full_realm() {
            let mut runtime = Runtime::new().unwrap();
            runtime
                .register_module_source(
                    "app:uses-host",
                    "import { answer } from 'bobcat-internal:host'; export const get = () => answer();",
                )
                .unwrap();
            let mut parent = runtime.create_context().unwrap();
            let realms = Realms::default();
            let kept = Rc::downgrade(&realms);
            parent
                .install_shadow_realm(move |child| {
                    child
                        .register_host_module_function("bobcat-internal:host", "answer", 0, |_| {
                            Ok(HostValue::Number(42.0))
                        })
                        .map_err(|error| error.message)?;
                    child
                        .evaluate(
                            EvalSource::new("globalThis.seeded = 5"),
                            EvalOptions::default(),
                        )
                        .map_err(|error| error.message)?;
                    kept.upgrade()
                        .ok_or("the test let its realms go")?
                        .borrow_mut()
                        .push(child);
                    Ok(())
                })
                .unwrap();
            run(
                &mut parent,
                "globalThis.r = new ShadowRealm();
                 r.importValue('app:uses-host', 'get').then((get) => { globalThis.got = get(); });",
            );
            runtime.drain_pending_jobs(&parent).unwrap();
            assert_js(&mut parent, "got === 42 && r.evaluate('seeded') === 5");
        }

        #[test]
        fn shadow_realm_hook_refusals_are_type_errors() {
            let cases: [(Box<ShadowRealmHook>, &str); 3] = [
                (
                    Box::new(|_child| Err("no realms\0 today".to_owned())),
                    "TypeError: no realms today",
                ),
                (
                    Box::new(|_child| panic!("the hook failed")),
                    "TypeError: the ShadowRealm host hook panicked",
                ),
                (
                    Box::new(|_child| Ok(())),
                    "TypeError: the host released the ShadowRealm during its initialization",
                ),
            ];
            for (hook, expected) in cases {
                let (_runtime, mut parent) = runtime_and_realm();
                parent.install_shadow_realm(hook).unwrap();
                run(&mut parent, SHADOW_PRELUDE);
                assert_eq!(
                    run_text(&mut parent, "thrown(() => new ShadowRealm())"),
                    expected
                );
                assert_eq!(
                    run_text(&mut parent, "thrown(() => new ShadowRealm())"),
                    expected
                );
            }
        }

        #[test]
        fn shadow_realms_nest() {
            let (_runtime, mut parent, realms) = shadow_parent();
            assert_js(
                &mut parent,
                "const outer = new ShadowRealm();
                 outer.evaluate('new ShadowRealm().evaluate(\"x => x * 2\")')(21) === 42",
            );
            assert_eq!(realms.borrow().len(), 2);
        }

        #[test]
        fn a_released_shadow_realm_throws_at_every_boundary() {
            let (mut runtime, mut parent, realms) = shadow_parent();
            assert_js(
                &mut parent,
                "globalThis.r = new ShadowRealm(); globalThis.f = r.evaluate('() => 1'); f() === 1",
            );
            realms.borrow_mut().clear();
            runtime.run_gc();
            for source in [
                "thrown(() => r.evaluate('1'))",
                "thrown(() => f())",
                "thrown(() => r.importValue('app:x', 'y'))",
            ] {
                assert_eq!(
                    run_text(&mut parent, source),
                    "TypeError: this ShadowRealm's realm has been released",
                    "{source}"
                );
            }
        }

        #[test]
        fn a_child_released_during_a_call_into_it_is_never_reached_again() {
            let runtime = Runtime::new().unwrap();
            let mut parent = runtime.create_context().unwrap();
            let realms = Realms::default();
            let kept = Rc::downgrade(&realms);
            parent
                .install_shadow_realm(move |mut child| {
                    let releasing = kept.clone();
                    child
                        .define_global_function("release", 0, move |_| {
                            if let Some(realms) = releasing.upgrade() {
                                let released = mem::take(&mut *realms.borrow_mut());
                                drop(released);
                            }
                            Ok(HostValue::Undefined)
                        })
                        .map_err(|error| error.message)?;
                    kept.upgrade()
                        .ok_or("the test let its realms go")?
                        .borrow_mut()
                        .push(child);
                    Ok(())
                })
                .unwrap();
            run(&mut parent, SHADOW_PRELUDE);
            assert_eq!(
                run_text(
                    &mut parent,
                    "globalThis.r = new ShadowRealm();
                     thrown(() => r.evaluate('() => { release(); return () => 1; }')())",
                ),
                "TypeError: this ShadowRealm's realm has been released"
            );
            assert!(realms.borrow().is_empty());
            assert_eq!(
                run_text(&mut parent, "thrown(() => r.evaluate('1'))"),
                "TypeError: this ShadowRealm's realm has been released"
            );
        }

        fn releasing_parent(
            fail: fn() -> Result<HostValue, HostFunctionError>,
        ) -> (Context, Realms) {
            let runtime = Runtime::new().unwrap();
            let mut parent = runtime.create_context().unwrap();
            let realms = Realms::default();
            let kept = Rc::downgrade(&realms);
            parent
                .install_shadow_realm(move |mut child| {
                    let releasing = kept.clone();
                    child
                        .define_global_function("release", 0, move |_| {
                            if let Some(realms) = releasing.upgrade() {
                                drop(mem::take(&mut *realms.borrow_mut()));
                            }
                            fail()
                        })
                        .map_err(|error| error.message)?;
                    kept.upgrade()
                        .ok_or("the test let its realms go")?
                        .borrow_mut()
                        .push(child);
                    Ok(())
                })
                .unwrap();
            run(&mut parent, SHADOW_PRELUDE);
            (parent, realms)
        }

        #[test]
        fn a_child_released_by_a_failing_call_into_it_throws_the_failure() {
            let (mut parent, realms) =
                releasing_parent(|| Err(HostFunctionError::new("released, then refused")));
            assert_eq!(
                run_text(
                    &mut parent,
                    "globalThis.r = new ShadowRealm();
                     thrown(() => r.evaluate('() => release()')())",
                ),
                "TypeError: released, then refused"
            );
            assert!(realms.borrow().is_empty());
            assert_eq!(
                run_text(&mut parent, "thrown(() => r.evaluate('1'))"),
                "TypeError: this ShadowRealm's realm has been released"
            );
        }

        #[test]
        fn a_child_released_by_a_panicking_call_into_it_throws_the_panic() {
            let (mut parent, realms) = releasing_parent(|| panic!("released, then panicked"));
            assert_eq!(
                run_text(
                    &mut parent,
                    "globalThis.r = new ShadowRealm();
                     thrown(() => r.evaluate('() => release()')())",
                ),
                "TypeError: the host function panicked"
            );
            assert!(realms.borrow().is_empty());
        }

        #[test]
        fn a_child_released_by_its_require_loader_fails_the_load() {
            let mut runtime = Runtime::new().unwrap();
            let mut parent = runtime.create_context().unwrap();
            let realms = Realms::default();
            let kept = Rc::downgrade(&realms);
            parent
                .install_shadow_realm(move |mut child| {
                    let releasing = kept.clone();
                    child
                        .register_synchronous_loader("bobcat:module", "loadModuleSync", move |_| {
                            if let Some(realms) = releasing.upgrade() {
                                drop(mem::take(&mut *realms.borrow_mut()));
                            }
                            Ok(RequiredSource {
                                url: "app:///a.js".to_owned(),
                                body: RequiredBody::Text(Arc::from("module.exports = 1;")),
                                kind: RequiredKind::CommonJs,
                            })
                        })
                        .map_err(|error| error.message)?;
                    kept.upgrade()
                        .ok_or("the test let its realms go")?
                        .borrow_mut()
                        .push(child);
                    Ok(())
                })
                .unwrap();
            run(&mut parent, SHADOW_PRELUDE);
            run(
                &mut parent,
                "globalThis.r = new ShadowRealm();
                 r.importValue('bobcat:module', 'loadModuleSync').then((load) => {
                     globalThis.outcome = thrown(() => load('app:///a.js', ''));
                 });",
            );
            runtime.drain_pending_jobs(&parent).unwrap();
            assert_eq!(
                run_text(&mut parent, "outcome"),
                "TypeError: the host released this realm during its require loader"
            );
            assert!(realms.borrow().is_empty());
        }

        thread_local! {
            static NORMALIZER_RELEASES: RefCell<Option<Realms>> = const { RefCell::new(None) };
        }

        #[test]
        fn a_child_released_by_its_module_normalizer_fails_the_import() {
            let mut runtime = Runtime::new().unwrap();
            let mut parent = runtime.create_context().unwrap();
            let realms = Realms::default();
            NORMALIZER_RELEASES.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&realms)));
            let kept = Rc::downgrade(&realms);
            parent
                .install_shadow_realm(move |mut child| {
                    child.enable_module_loading(|_, _| {
                        let released = NORMALIZER_RELEASES.with(|slot| {
                            slot.borrow()
                                .as_ref()
                                .map(|realms| mem::take(&mut *realms.borrow_mut()))
                        });
                        drop(released);
                        Ok("app:///never.js".to_owned())
                    });
                    kept.upgrade()
                        .ok_or("the test let its realms go")?
                        .borrow_mut()
                        .push(child);
                    Ok(())
                })
                .unwrap();
            run(&mut parent, SHADOW_PRELUDE);
            run(
                &mut parent,
                "globalThis.r = new ShadowRealm();
                 globalThis.outcome = 'pending';
                 r.importValue('./x.js', 'x').then(
                     () => { globalThis.outcome = 'fulfilled'; },
                     (e) => { globalThis.outcome = e.constructor.name + ': ' + e.message; });",
            );
            runtime.drain_pending_jobs(&parent).unwrap();
            NORMALIZER_RELEASES.with(|slot| slot.borrow_mut().take());
            assert!(realms.borrow().is_empty());
            assert_eq!(
                run_text(&mut parent, "outcome"),
                "TypeError: the host released this realm during its module normalizer"
            );
        }

        #[test]
        fn a_child_released_by_a_nested_require_load_fails_the_require() {
            let mut runtime = Runtime::new().unwrap();
            let mut parent = runtime.create_context().unwrap();
            let realms = Realms::default();
            let kept = Rc::downgrade(&realms);
            parent
                .install_shadow_realm(move |mut child| {
                    let releasing = kept.clone();
                    child
                        .register_synchronous_loader(
                            "bobcat:module",
                            "loadModuleSync",
                            move |url| {
                                if url == "app:///a.mjs" {
                                    return Ok(RequiredSource {
                                        url: "app:///a.mjs".to_owned(),
                                        body: RequiredBody::Text(Arc::from(
                                            "import 'app:///b.mjs'; export const a = 1;",
                                        )),
                                        kind: RequiredKind::Module,
                                    });
                                }
                                if let Some(realms) = releasing.upgrade() {
                                    drop(mem::take(&mut *realms.borrow_mut()));
                                }
                                Ok(RequiredSource {
                                    url: url.to_owned(),
                                    body: RequiredBody::Text(Arc::from("export const b = 2;")),
                                    kind: RequiredKind::Module,
                                })
                            },
                        )
                        .map_err(|error| error.message)?;
                    kept.upgrade()
                        .ok_or("the test let its realms go")?
                        .borrow_mut()
                        .push(child);
                    Ok(())
                })
                .unwrap();
            run(&mut parent, SHADOW_PRELUDE);
            run(
                &mut parent,
                "globalThis.r = new ShadowRealm();
                 globalThis.outcome = 'pending';
                 r.importValue('bobcat:module', 'loadModuleSync').then((load) => {
                     globalThis.outcome = thrown(() => load('app:///a.mjs', ''));
                 });",
            );
            runtime.drain_pending_jobs(&parent).unwrap();
            let outcome = run_text(&mut parent, "outcome");
            assert_eq!(
                outcome,
                "TypeError: the host released this realm during its require loader"
            );
            assert!(realms.borrow().is_empty());
            assert_eq!(run_text(&mut parent, "String(1 + 1)"), "2");
            assert_eq!(
                run_text(&mut parent, "thrown(() => r.evaluate('1'))"),
                "TypeError: this ShadowRealm's realm has been released"
            );
        }

        #[test]
        fn a_child_released_by_a_required_module_body_fails_the_require() {
            let mut runtime = Runtime::new().unwrap();
            let mut parent = runtime.create_context().unwrap();
            let realms = Realms::default();
            let kept = Rc::downgrade(&realms);
            parent
                .install_shadow_realm(move |mut child| {
                    let releasing = kept.clone();
                    child
                        .define_global_function("release", 0, move |_| {
                            if let Some(realms) = releasing.upgrade() {
                                drop(mem::take(&mut *realms.borrow_mut()));
                            }
                            Ok(HostValue::Undefined)
                        })
                        .map_err(|error| error.message)?;
                    child
                        .register_synchronous_loader("bobcat:module", "loadModuleSync", |url| {
                            Ok(RequiredSource {
                                url: url.to_owned(),
                                body: RequiredBody::Text(Arc::from(
                                    "release(); export const a = 1;",
                                )),
                                kind: RequiredKind::Module,
                            })
                        })
                        .map_err(|error| error.message)?;
                    kept.upgrade()
                        .ok_or("the test let its realms go")?
                        .borrow_mut()
                        .push(child);
                    Ok(())
                })
                .unwrap();
            run(&mut parent, SHADOW_PRELUDE);
            run(
                &mut parent,
                "globalThis.r = new ShadowRealm();
                 globalThis.outcome = 'pending';
                 r.importValue('bobcat:module', 'loadModuleSync').then((load) => {
                     globalThis.outcome = thrown(() => load('app:///a.mjs', ''));
                 });",
            );
            runtime.drain_pending_jobs(&parent).unwrap();
            let outcome = run_text(&mut parent, "outcome");
            assert_eq!(outcome, "TypeError: this realm is being released");
            assert!(realms.borrow().is_empty());
            assert_eq!(run_text(&mut parent, "String(1 + 1)"), "2");
            assert_eq!(
                run_text(&mut parent, "thrown(() => r.evaluate('1'))"),
                "TypeError: this ShadowRealm's realm has been released"
            );
        }

        #[test]
        fn a_child_released_by_a_compiled_module_it_requires_fails_the_require() {
            let mut runtime = Runtime::new().unwrap();
            let mut parent = runtime.create_context().unwrap();
            let realms = Realms::default();
            let kept = Rc::downgrade(&realms);
            parent
                .install_shadow_realm(move |mut child| {
                    let releasing = kept.clone();
                    child
                        .define_global_function("release", 0, move |_| {
                            if let Some(realms) = releasing.upgrade() {
                                drop(mem::take(&mut *realms.borrow_mut()));
                            }
                            Ok(HostValue::Undefined)
                        })
                        .map_err(|error| error.message)?;
                    child
                        .register_synchronous_loader("bobcat:module", "loadModuleSync", |url| {
                            let text = match url {
                                "app:///a.mjs" => "import 'app:///b.mjs'; import 'app:///c.mjs';",
                                "app:///b.mjs" => "release(); export const b = 1;",
                                _ => return Err("refused".to_owned()),
                            };
                            Ok(RequiredSource {
                                url: url.to_owned(),
                                body: RequiredBody::Text(Arc::from(text)),
                                kind: RequiredKind::Module,
                            })
                        })
                        .map_err(|error| error.message)?;
                    kept.upgrade()
                        .ok_or("the test let its realms go")?
                        .borrow_mut()
                        .push(child);
                    Ok(())
                })
                .unwrap();
            run(&mut parent, SHADOW_PRELUDE);
            run(
                &mut parent,
                "globalThis.r = new ShadowRealm();
                 r.importValue('bobcat:module', 'loadModuleSync').then((load) => {
                     globalThis.load = load;
                 });",
            );
            runtime.drain_pending_jobs(&parent).unwrap();
            assert_eq!(
                run_text(&mut parent, "thrown(() => load('app:///a.mjs', ''))"),
                "TypeError: cannot load 'app:///c.mjs': refused"
            );
            assert_eq!(
                run_text(&mut parent, "thrown(() => load('app:///b.mjs', ''))"),
                "TypeError: this realm is being released"
            );
            assert!(realms.borrow().is_empty());
            assert_eq!(run_text(&mut parent, "String(1 + 1)"), "2");
            assert_eq!(
                run_text(&mut parent, "thrown(() => r.evaluate('1'))"),
                "TypeError: this ShadowRealm's realm has been released"
            );
        }

        #[test]
        fn a_child_released_by_its_transfer_list_fails_the_call() {
            let runtime = Runtime::new().unwrap();
            let mut parent = runtime.create_context().unwrap();
            let realms = Realms::default();
            let kept = Rc::downgrade(&realms);
            parent
                .install_shadow_realm(move |mut child| {
                    let releasing = kept.clone();
                    child
                        .define_global_function("release", 0, move |_| {
                            if let Some(realms) = releasing.upgrade() {
                                drop(mem::take(&mut *realms.borrow_mut()));
                            }
                            Ok(HostValue::Undefined)
                        })
                        .map_err(|error| error.message)?;
                    let post = child
                        .function_with_transfer("post", 2, 0, |_| Ok(HostValue::Undefined))
                        .map_err(|error| error.message)?;
                    let global = child.global_object().map_err(|error| error.message)?;
                    child
                        .set_property(&global, "post", &post)
                        .map_err(|error| error.message)?;
                    drop((post, global));
                    kept.upgrade()
                        .ok_or("the test let its realms go")?
                        .borrow_mut()
                        .push(child);
                    Ok(())
                })
                .unwrap();
            run(&mut parent, SHADOW_PRELUDE);
            let outcome = run_text(
                &mut parent,
                "globalThis.r = new ShadowRealm();
                 thrown(() => r.evaluate(`() => {
                     const list = new Proxy([], {
                         get(target, key, receiver) {
                             if (key === 'length') { release(); return 0; }
                             return Reflect.get(target, key, receiver);
                         },
                     });
                     post('message', list);
                 }`)())",
            );
            assert_eq!(outcome, "TypeError: this realm is being released");
            assert!(realms.borrow().is_empty());
            assert_eq!(run_text(&mut parent, "String(1 + 1)"), "2");
            assert_eq!(
                run_text(&mut parent, "thrown(() => r.evaluate('1'))"),
                "TypeError: this ShadowRealm's realm has been released"
            );
        }

        #[test]
        fn a_child_outlives_its_released_parent() {
            let (mut runtime, mut parent, realms) = shadow_parent();
            run(
                &mut parent,
                "globalThis.r = new ShadowRealm(); r.evaluate('g => { globalThis.keep = g; }')(() => 1);",
            );
            drop(parent);
            runtime.run_gc();
            let error = realms.borrow_mut()[0]
                .evaluate(EvalSource::new("keep()"), EvalOptions::default())
                .expect_err("the parent is gone");
            assert_eq!(error.name.as_deref(), Some("TypeError"));
            assert!(error.message.contains("released"), "{error:?}");
        }

        #[test]
        fn wrappers_outlive_the_shadow_realm_object() {
            let (mut runtime, mut parent, realms) = shadow_parent();
            run(
                &mut parent,
                "globalThis.f = new ShadowRealm().evaluate('() => 5');",
            );
            runtime.run_gc();
            assert_js(&mut parent, "f() === 5");
            assert!(realms.borrow()[0].is_referenced_across_realms());
            assert!(!parent.is_referenced_across_realms());
            run(&mut parent, "delete globalThis.f");
            runtime.run_gc();
            assert!(!realms.borrow()[0].is_referenced_across_realms());
        }

        #[test]
        fn a_cycle_through_a_shadow_realm_is_freed_with_its_parent() {
            let runtime = Runtime::new().unwrap();
            let mut parent = runtime.create_context().unwrap();
            let realms = Realms::default();
            let watcher = Rc::downgrade(&realms);
            parent
                .install_shadow_realm(move |child| {
                    realms.borrow_mut().push(child);
                    Ok(())
                })
                .unwrap();
            run(
                &mut parent,
                "globalThis.r = new ShadowRealm();
                 r.evaluate('g => { globalThis.keep = g; }')(() => r);
                 globalThis.back = r.evaluate('() => keep');",
            );
            assert!(parent.is_referenced_across_realms());
            drop(parent);
            assert!(watcher.upgrade().is_none(), "the children go with the hook");
            drop(runtime);
        }

        #[test]
        fn shadow_realm_code_runs_under_the_parent_entrys_deadline() {
            let results = run_with_watchdog(|| {
                let (_runtime, parent, _realms) = shadow_parent_with(RuntimeOptions {
                    execution_timeout: Some(TEST_EXECUTION_TIMEOUT),
                    ..RuntimeOptions::default()
                });
                let results: Vec<_> = [
                    "new ShadowRealm().evaluate('for (;;) {}')",
                    "try { new ShadowRealm().evaluate('for (;;) {}'); } catch (e) { 'caught'; }",
                    "new ShadowRealm().evaluate('try { for (;;) {} } catch (e) {}')",
                    "const f = new ShadowRealm().evaluate('() => { for (;;) {} }');
                     try { f(); } catch (e) { 'caught'; }",
                    "new ShadowRealm().evaluate('f => f()')(() => { for (;;) {} })",
                ]
                .into_iter()
                .map(|source| {
                    let error = parent
                        .evaluate(EvalSource::new(source), EvalOptions::default())
                        .map(|value| format!("{value:?}"));
                    (source, error.map_err(|error| (error.kind, error.phase)))
                })
                .collect();
                let reused = parent
                    .evaluate(EvalSource::new("21 * 2"), EvalOptions::default())
                    .expect("realm should remain reusable")
                    .as_number();
                (results, reused)
            });
            let (results, reused) = results;
            for (source, result) in results {
                assert_eq!(
                    result,
                    Err((ErrorKind::ExecutionTimeout, ErrorPhase::Evaluate)),
                    "{source}"
                );
            }
            assert_eq!(reused, Some(42.0));
        }

        #[test]
        fn a_host_interrupt_reaches_through_a_shadow_realm() {
            let (kind, phase, reused) =
                run_with_external_interrupt(|runtime, realm, handle_sender| {
                    let realms = Realms::default();
                    realm.install_shadow_realm(keep_realms(&realms)).unwrap();
                    handle_sender
                        .send(runtime.interrupt_handle())
                        .expect("test should receive interrupt handle");
                    realm
                        .evaluate(
                            EvalSource::new(
                                "try { new ShadowRealm().evaluate('for (;;) {}'); } catch (e) {}",
                            ),
                            EvalOptions::default(),
                        )
                        .expect_err("host request must interrupt the child")
                });
            assert_eq!(kind, ErrorKind::Interrupted);
            assert_eq!(phase, ErrorPhase::Evaluate);
            assert_eq!(reused, Some(42.0));
        }

        #[test]
        fn a_childs_own_rejection_waits_for_its_own_drain() {
            let (mut runtime, mut parent, realms) = shadow_parent();
            run(
                &mut parent,
                "globalThis.r = new ShadowRealm(); r.evaluate('Promise.reject(new Error(\"child\")); undefined');",
            );
            runtime.drain_pending_jobs(&parent).unwrap();
            let error = runtime
                .drain_pending_jobs(&realms.borrow()[0])
                .expect_err("the child's rejection");
            assert_eq!(error.message, "child");
            run(
                &mut parent,
                "r.evaluate('Promise.reject(new Error(\"again\")); undefined');",
            );
            assert_eq!(runtime.discard_unhandled_rejections(&realms.borrow()[0]), 1);
            runtime.drain_pending_jobs(&realms.borrow()[0]).unwrap();
            runtime.drain_pending_jobs(&parent).unwrap();
        }

        #[test]
        fn shadow_realm_installs_once_and_child_values_stay_in_their_realm() {
            let (_runtime, mut parent, realms) = shadow_parent();
            let error = parent
                .install_shadow_realm(|_| Ok(()))
                .expect_err("a second install");
            assert_eq!(
                (error.kind, error.phase),
                (ErrorKind::InvalidInput, ErrorPhase::CreateContext)
            );
            run(&mut parent, "globalThis.r = new ShadowRealm()");
            let child_value = realms.borrow()[0].number(1.0).unwrap();
            let global = parent.global_object().unwrap();
            let error = parent
                .set_property(&global, "leak", &child_value)
                .expect_err("a child value");
            assert_eq!(error.kind, ErrorKind::WrongRealm);
            let identity = parent
                .evaluate(EvalSource::new("(x) => x"), EvalOptions::default())
                .unwrap();
            let error = parent
                .call(&identity, None, &[child_value])
                .expect_err("a child value");
            assert_eq!(error.kind, ErrorKind::WrongRealm);
        }
    }

    #[cfg(test)]
    mod transfer_tests {
        use super::*;

        #[test]
        fn a_transferred_stream_lends_and_copies_its_bytes() {
            let stream = [5_u8, 1, 2, 3];
            let lent = TransferredBytes::new(&stream, 2).unwrap();
            assert_eq!(lent.bytes(), &stream);
            assert_eq!(lent.slots(), 2);
            let owned = lent.to_owned();
            assert_eq!(owned.as_bytes(), lent);
            assert_eq!(
                HostArgument::Transferred(lent).to_value(),
                HostValue::Transferred(owned.clone())
            );
            let described = HostArgument::Transferred(owned.as_bytes()).descriptor();
            assert_eq!(described.kind, ffi::HOST_ARG_TRANSFERRED);
            assert!((described.number - 2.0).abs() < f64::EPSILON);
            // SAFETY: the descriptor borrows `owned`, which is alive.
            let read = unsafe { std::slice::from_raw_parts(described.text, described.text_len) };
            assert_eq!(read, &stream);
            assert_eq!(TransferredBytes::new(&[], 0).unwrap().bytes(), []);
        }

        #[test]
        fn a_revival_keeps_its_descriptors_where_the_shim_reads_them_after_a_move() {
            let owned = TransferredBytes::new(&[5, 1, 2, 3], 2).unwrap().to_owned();
            let text = String::from("slot zero");
            let made = Revival::new(
                owned.as_bytes(),
                &[HostArgument::String(&text), HostArgument::Number(7.0)],
            )
            .unwrap();
            let moved = Box::new(made);
            let described = HostArgument::Revive(&moved).descriptor();
            assert_eq!(described.kind, ffi::HOST_ARG_REVIVE);
            assert!(ptr::eq(described.text, ptr::from_ref(&moved.raw).cast()));
            // SAFETY: `moved.raw`'s pointers name `owned`, `moved.descriptors`
            // and `text`, all alive.
            unsafe {
                let raw = &moved.raw;
                assert_eq!(
                    std::slice::from_raw_parts(raw.bytes, raw.length),
                    &[5, 1, 2, 3]
                );
                let descriptors = std::slice::from_raw_parts(raw.descriptors, raw.slots);
                assert_eq!(descriptors[0].kind, ffi::HOST_ARG_STRING);
                assert_eq!(
                    std::slice::from_raw_parts(descriptors[0].text, descriptors[0].text_len),
                    text.as_bytes()
                );
                assert_eq!(descriptors[1].kind, ffi::HOST_ARG_NUMBER);
            }
            assert_eq!(moved.message(), owned.as_bytes());
            assert_eq!(
                HostArgument::Revive(&moved).to_value(),
                HostValue::Transferred(owned.clone())
            );
            assert_eq!(
                Revival::new(owned.as_bytes(), &[HostArgument::Null])
                    .unwrap_err()
                    .kind,
                ErrorKind::InvalidInput
            );
            assert_eq!(
                Revival::new(
                    owned.as_bytes(),
                    &[
                        HostArgument::Null,
                        HostArgument::Transferred(owned.as_bytes())
                    ],
                )
                .unwrap_err()
                .kind,
                ErrorKind::InvalidInput
            );
        }
    }

    #[cfg(test)]
    mod leaf_and_return_bytes_tests {
        use super::*;

        fn eval_module(realm: &Context, source: &str) {
            realm
                .evaluate(
                    EvalSource::new(source),
                    EvalOptions {
                        source_type: SourceType::Module,
                        ..EvalOptions::default()
                    },
                )
                .unwrap();
        }

        fn return_bytes_capacity(realm: &Context) -> usize {
            realm.inner.runtime.hosts.return_bytes.borrow().capacity()
        }

        #[test]
        fn return_bytes_capacity_shrinks_after_large_returns_and_failures() {
            let mut runtime = Runtime::new().unwrap();
            let realm = runtime.create_context().unwrap();
            let large_len = MAX_RETAINED_RETURN_BYTES * 4;

            realm
                .register_host_module_function_leaf("test:leaf", "bigString", 0, move |_| {
                    Ok(HostValue::String("a".repeat(large_len)))
                })
                .unwrap();
            realm
                .register_host_module_function("test:leaf", "bigStructured", 1, |arguments| {
                    Ok(arguments[0].to_value())
                })
                .unwrap();
            realm
                .register_host_module_function_leaf("test:leaf", "bigFail", 0, move |_| {
                    Err(HostFunctionError::new("e".repeat(large_len)))
                })
                .unwrap();
            realm
                .register_host_module_function("test:leaf", "noop", 0, |_| Ok(HostValue::Undefined))
                .unwrap();
            realm
                .register_host_module_function("test:leaf", "smallString", 0, |_| {
                    Ok(HostValue::String("ok".to_owned()))
                })
                .unwrap();

            eval_module(
                &realm,
                "import { bigString } from 'test:leaf'; globalThis.strLen = bigString().length;",
            );
            assert!(return_bytes_capacity(&realm) >= large_len);
            eval_module(&realm, "import { noop } from 'test:leaf'; noop();");
            assert!(
                return_bytes_capacity(&realm) <= MAX_RETAINED_RETURN_BYTES,
                "return_bytes capacity {} exceeded cap {} after subsequent host_dispatch",
                return_bytes_capacity(&realm),
                MAX_RETAINED_RETURN_BYTES
            );

            eval_module(
                &realm,
                "import { bigStructured } from 'test:leaf';
                 globalThis.structLen = bigStructured({ bytes: new Uint8Array(262144) }).bytes.length;",
            );
            assert!(return_bytes_capacity(&realm) > MAX_RETAINED_RETURN_BYTES);
            runtime.run_gc();
            assert!(
                return_bytes_capacity(&realm) <= MAX_RETAINED_RETURN_BYTES,
                "return_bytes capacity {} exceeded cap {} after run_gc on bigStructured",
                return_bytes_capacity(&realm),
                MAX_RETAINED_RETURN_BYTES
            );

            eval_module(
                &realm,
                "import { bigFail } from 'test:leaf';
                 globalThis.errLen = (() => { try { bigFail(); return 0; } catch (e) { return e.message.length; } })();",
            );
            assert!(return_bytes_capacity(&realm) >= large_len);
            runtime.run_gc();
            assert!(
                return_bytes_capacity(&realm) <= MAX_RETAINED_RETURN_BYTES,
                "return_bytes capacity {} exceeded cap {} after run_gc on bigFail",
                return_bytes_capacity(&realm),
                MAX_RETAINED_RETURN_BYTES
            );

            eval_module(
                &realm,
                "import { smallString } from 'test:leaf'; globalThis.small = smallString();",
            );
            assert!(return_bytes_capacity(&realm) <= MAX_RETAINED_RETURN_BYTES);

            let check = realm
                .evaluate(
                    EvalSource::new(
                        "[globalThis.strLen, globalThis.structLen, globalThis.errLen > 0, globalThis.small].join(':')",
                    ),
                    EvalOptions::default(),
                )
                .unwrap();
            let units = check.to_utf16().unwrap();
            assert_eq!(
                String::from_utf16(&units).unwrap(),
                format!("{large_len}:262144:true:ok")
            );
        }

        #[test]
        fn return_bytes_capacity_shrinks_after_large_transfer_return() {
            let mut runtime = Runtime::new().unwrap();
            let realm = runtime.create_context().unwrap();
            realm
                .register_host_module_transfer_members("test:xfer", "mark", "revive")
                .unwrap();
            realm
                .register_host_module_function_with_transfer(
                    "test:xfer",
                    "echo",
                    2,
                    0,
                    |arguments| Ok(arguments[0].to_value()),
                )
                .unwrap();

            eval_module(
                &realm,
                "import { echo } from 'test:xfer';
                 globalThis.echoed = echo({ payload: new Uint8Array(262144) }, []);",
            );
            assert!(return_bytes_capacity(&realm) > MAX_RETAINED_RETURN_BYTES);
            runtime.run_gc();
            assert!(
                return_bytes_capacity(&realm) <= MAX_RETAINED_RETURN_BYTES,
                "return_bytes capacity {} exceeded cap {} after run_gc",
                return_bytes_capacity(&realm),
                MAX_RETAINED_RETURN_BYTES
            );
        }
    }
}

pub use ffi::MemoryUsage;
#[cfg(feature = "bytecode-abi")]
pub use implementation::RegExpCompiler;
#[cfg(feature = "devtools")]
pub use implementation::devtools::{
    DescribeLimits, ObjectClass, OwnKeys, OwnProperty, PromiseState, PropertyKey, PropertySlot,
    Reflected,
};
pub use implementation::{
    CallOutcome, Compiled, CompiledKind, Context, Error, ErrorKind, ErrorPhase, EvalOptions,
    EvalSource, HostArgument, HostFunctionError, HostValue, InterruptHandle, Member,
    ModuleBytecode, ModuleCode, ModuleNormalizer, RequiredBody, RequiredCode, RequiredKind,
    RequiredSource, Revival, Runtime, RuntimeOptions, SourceLocation, SourceType, StructuredBytes,
    StructuredClone, TransferredBytes, TransferredClone, Value, ValueKind, bytecode_engine_id,
    frame_bytecode, is_framed_bytecode,
};

pub const TOP_LEVEL_FUNCTION_SOURCE_UNUSED: &str = env!("QJS_TOP_LEVEL_FUNCTION_SOURCE_UNUSED");
