//! HTTP(S) through the platform's own libcurl, loaded at runtime.
//!
//! macOS ships `libcurl.4.dylib` and every desktop Linux ships
//! `libcurl.so.4`, and both carry the platform's TLS stack, proxy settings
//! and certificate trust. Using them through `dlopen` gives this crate a
//! real HTTP client with no HTTP or TLS code of its own and no build-time
//! link — the `linux-cli` CI job, which installs no curl headers, still
//! compiles it — and a host without the library gets a precise
//! [`TransportError::Unavailable`] instead of a load failure at startup.
//!
//! Only the "easy" interface is used, one blocking transfer per call, on a
//! thread of the fetcher's blocking pool. Idle easy handles are pooled (up to
//! [`MAX_IDLE_HANDLES`], LIFO) and reset with `curl_easy_reset` before reuse,
//! with `CURLOPT_MAXCONNECTS` set to `2` so at most 16 idle sockets are
//! retained across the pool while preserving live keep-alive connections, TLS
//! session IDs, and DNS entries across sequential requests. The byte-tier
//! lookup, the transfer and the cache write are one synchronous transaction on
//! that thread.
//!
//! [`Curl::stream`] is the streaming GET an `EventSource` reads: one transfer
//! on a thread of its own using an unpooled easy handle (`curl_easy_cleanup`
//! on completion or abort), with no total timeout and no body limit. The head
//! is handed over when the header block of the final response ends (1xx
//! blocks, the blocks of redirects libcurl follows and a proxy's CONNECT
//! answer are skipped), before any body byte, with `CURLINFO_EFFECTIVE_URL`;
//! each body chunk then goes through a bounded channel with `blocking_send`,
//! so a slow reader holds the transfer. The progress callback, which libcurl
//! calls at least once a second, ends the transfer when the reader is gone,
//! and when no head arrived within the request's timeout.

#![expect(
    unsafe_code,
    reason = "a C library loaded at runtime is reached only through FFI; every call site \
              states the invariant it relies on"
)]

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::StatusCode;
use http::header::{HeaderMap, HeaderName, HeaderValue, LOCATION};
use libloading::Library;
use tokio::sync::{mpsc, oneshot};

#[derive(Clone)]
pub struct Curl {
    inner: Arc<Inner>,
}

#[derive(Debug, thiserror::Error)]
pub enum TransportError {
    #[error("libcurl is not available: {0}")]
    Unavailable(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("could not resolve the host")]
    Dns,
    #[error("could not connect: {0}")]
    Connect(String),
    #[error("TLS failure: {0}")]
    Tls(String),
    #[error("too many redirects")]
    TooManyRedirects,
    #[error("the response exceeded {limit} bytes")]
    TooLarge { limit: usize },
    #[error("transfer timed out")]
    Timeout,
    #[error("curl error {code}: {message}")]
    Curl { code: i32, message: String },
}

#[derive(Clone, Debug)]
pub struct HttpRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub timeout: Duration,
    pub max_body: usize,
    pub max_redirects: u32,
    pub user_agent: String,
}

impl HttpRequest {
    #[must_use]
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            headers: Vec::new(),
            timeout: Duration::from_secs(30),
            max_body: 64 * 1024 * 1024,
            max_redirects: 10,
            user_agent: concat!("bobcat-resources/", env!("CARGO_PKG_VERSION")).to_owned(),
        }
    }
}

#[derive(Clone, Debug)]
pub struct StreamHead {
    pub status: u16,
    pub headers: HeaderMap,
    pub effective_url: String,
}

pub type HeadSender = oneshot::Sender<Result<StreamHead, TransportError>>;

pub type BodySender = mpsc::Sender<Result<Bytes, TransportError>>;

#[derive(Clone, Debug)]
pub struct HttpResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub body: Vec<u8>,
    pub effective_url: String,
}

type Handle = *mut c_void;
type EasyInit = unsafe extern "C" fn() -> Handle;
type EasyReset = unsafe extern "C" fn(Handle);
type EasyCleanup = unsafe extern "C" fn(Handle);
type EasySetopt = unsafe extern "C" fn(Handle, c_int, ...) -> c_int;
type EasyPerform = unsafe extern "C" fn(Handle) -> c_int;
type EasyGetinfo = unsafe extern "C" fn(Handle, c_int, ...) -> c_int;
type EasyStrerror = unsafe extern "C" fn(c_int) -> *const c_char;
type GlobalInit = unsafe extern "C" fn(c_long) -> c_int;
type VersionFn = unsafe extern "C" fn() -> *const c_char;
type SlistAppend = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
type SlistFreeAll = unsafe extern "C" fn(*mut c_void);
type DataCallback = unsafe extern "C" fn(*mut c_char, usize, usize, *mut c_void) -> usize;
type ProgressCallback = unsafe extern "C" fn(*mut c_void, i64, i64, i64, i64) -> c_int;

const MAX_IDLE_HANDLES: usize = 8;

struct EasyHandle(Handle);

// SAFETY: A libcurl easy handle is not bound to the thread that created it;
// libcurl permits transferring an idle handle across threads provided only one
// thread touches it at a time and `curl_easy_reset` has cleared all
// caller-borrowed pointers before it enters the pool.
unsafe impl Send for EasyHandle {}

struct HandlePool {
    handles: Mutex<Vec<EasyHandle>>,
    easy_cleanup: EasyCleanup,
}

impl HandlePool {
    fn new(easy_cleanup: EasyCleanup) -> Self {
        Self {
            handles: Mutex::new(Vec::new()),
            easy_cleanup,
        }
    }

    fn checkout(&self) -> Option<Handle> {
        let mut handles = self.handles.lock().unwrap_or_else(PoisonError::into_inner);
        handles.pop().map(|handle| handle.0)
    }

    /// # Safety
    ///
    /// `handle` must be an owned, non-null easy handle with no transfer in
    /// progress and with `curl_easy_reset` already called so zero caller-owned
    /// pointers remain attached.
    unsafe fn checkin(&self, handle: Handle) {
        let overflow = {
            let mut handles = self.handles.lock().unwrap_or_else(PoisonError::into_inner);
            if handles.len() < MAX_IDLE_HANDLES {
                handles.push(EasyHandle(handle));
                None
            } else {
                Some(handle)
            }
        };
        if let Some(handle) = overflow {
            // SAFETY: `handle` was not stored in the pool, so this caller
            // retains exclusive ownership and cleans it up once.
            unsafe { (self.easy_cleanup)(handle) };
        }
    }

    #[cfg(test)]
    fn idle_len(&self) -> usize {
        self.handles
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }
}

impl Drop for HandlePool {
    fn drop(&mut self) {
        let handles = std::mem::take(
            self.handles
                .get_mut()
                .unwrap_or_else(PoisonError::into_inner),
        );
        for handle in handles {
            // SAFETY: `HandlePool` owns every idle handle in `handles`, and on
            // `Inner` the `pool` field precedes `_library` so `easy_cleanup`
            // remains mapped until every pooled handle is freed.
            unsafe { (self.easy_cleanup)(handle.0) };
        }
    }
}

struct Inner {
    symbols: Symbols,
    pool: HandlePool,
    _library: Library,
}

#[derive(Clone, Copy)]
struct Symbols {
    easy_init: EasyInit,
    easy_reset: EasyReset,
    easy_cleanup: EasyCleanup,
    easy_setopt: EasySetopt,
    easy_perform: EasyPerform,
    easy_getinfo: EasyGetinfo,
    easy_strerror: EasyStrerror,
    version: VersionFn,
    slist_append: SlistAppend,
    slist_free_all: SlistFreeAll,
}

const CURL_GLOBAL_DEFAULT: c_long = 3;
const CURLOPT_WRITEDATA: c_int = 10001;
const CURLOPT_URL: c_int = 10002;
const CURLOPT_ERRORBUFFER: c_int = 10010;
const CURLOPT_USERAGENT: c_int = 10018;
const CURLOPT_HTTPHEADER: c_int = 10023;
const CURLOPT_HEADERDATA: c_int = 10029;
const CURLOPT_WRITEFUNCTION: c_int = 20011;
const CURLOPT_HEADERFUNCTION: c_int = 20079;
const CURLOPT_FOLLOWLOCATION: c_int = 52;
const CURLOPT_MAXREDIRS: c_int = 68;
const CURLOPT_MAXCONNECTS: c_int = 71;
const CURLOPT_NOSIGNAL: c_int = 99;
const MAX_CONNECTS_PER_HANDLE: c_long = 2;
const CURLOPT_NOPROGRESS: c_int = 43;
const CURLOPT_XFERINFODATA: c_int = 10057;
const CURLOPT_XFERINFOFUNCTION: c_int = 20219;
const CURLOPT_SUPPRESS_CONNECT_HEADERS: c_int = 265;
const CURLOPT_ACCEPT_ENCODING: c_int = 10102;
const CURLOPT_TIMEOUT_MS: c_int = 155;
const CURLOPT_CONNECTTIMEOUT_MS: c_int = 156;
const CURLOPT_NOPROXY: c_int = 10177;
const CURLOPT_PROTOCOLS: c_int = 181;
const CURLOPT_REDIR_PROTOCOLS: c_int = 182;
const CURLOPT_PROTOCOLS_STR: c_int = 10318;
const CURLOPT_REDIR_PROTOCOLS_STR: c_int = 10319;
const CURLPROTO_HTTP_HTTPS: c_long = 1 | 2;
const CURLINFO_EFFECTIVE_URL: c_int = 0x0010_0001;
const CURLINFO_RESPONSE_CODE: c_int = 0x0020_0002;
const CURL_ERROR_SIZE: usize = 256;

const CURLE_OK: c_int = 0;
const CURLE_UNSUPPORTED_PROTOCOL: c_int = 1;
const CURLE_URL_MALFORMAT: c_int = 3;
const CURLE_COULDNT_RESOLVE_HOST: c_int = 6;
const CURLE_COULDNT_CONNECT: c_int = 7;
const CURLE_WRITE_ERROR: c_int = 23;
const CURLE_OPERATION_TIMEDOUT: c_int = 28;
const CURLE_TOO_MANY_REDIRECTS: c_int = 47;

#[cfg(target_os = "macos")]
const LIBRARY_CANDIDATES: &[&str] = &[
    "/usr/lib/libcurl.4.dylib",
    "libcurl.4.dylib",
    "libcurl.dylib",
];
#[cfg(all(unix, not(target_os = "macos")))]
const LIBRARY_CANDIDATES: &[&str] = &[
    "libcurl.so.4",
    "libcurl.so",
    "libcurl-gnutls.so.4",
    "libcurl-nss.so.4",
];
#[cfg(not(unix))]
const LIBRARY_CANDIDATES: &[&str] = &[];

static LOADED: OnceLock<Result<Curl, String>> = OnceLock::new();

impl std::fmt::Debug for Curl {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Curl")
            .field("version", &self.version())
            .finish()
    }
}

impl Curl {
    pub fn load() -> Result<Self, TransportError> {
        LOADED
            .get_or_init(|| Self::load_uncached().map_err(|error| error.to_string()))
            .clone()
            .map_err(TransportError::Unavailable)
    }

    fn load_uncached() -> Result<Self, TransportError> {
        let mut failures = Vec::new();
        for candidate in LIBRARY_CANDIDATES {
            // SAFETY: libcurl's initialisation routines run in its constructor
            // and are safe to run in any process; nothing here executes
            // untrusted code beyond loading the system library by its
            // well-known name.
            match unsafe { Library::new(candidate) } {
                Ok(library) => return Self::from_library(library),
                Err(error) => failures.push(format!("{candidate}: {error}")),
            }
        }
        Err(TransportError::Unavailable(if failures.is_empty() {
            "no libcurl candidate exists for this platform".to_owned()
        } else {
            failures.join("; ")
        }))
    }

    fn from_library(library: Library) -> Result<Self, TransportError> {
        macro_rules! symbol {
            ($name:literal) => {{
                // SAFETY: the symbol is declared with the signature libcurl's
                // public header gives it, and it is copied out of the
                // `Symbol` into a struct that keeps the library mapped for as
                // long as the pointer can be called.
                let symbol = unsafe { library.get::<$crate::transport::curl::Raw<_>>($name) }
                    .map_err(|error| {
                        TransportError::Unavailable(format!(
                            "{} is missing: {error}",
                            String::from_utf8_lossy(&$name[..$name.len() - 1])
                        ))
                    })?;
                *symbol
            }};
        }
        let symbols = Symbols {
            easy_init: symbol!(b"curl_easy_init\0"),
            easy_reset: symbol!(b"curl_easy_reset\0"),
            easy_cleanup: symbol!(b"curl_easy_cleanup\0"),
            easy_setopt: symbol!(b"curl_easy_setopt\0"),
            easy_perform: symbol!(b"curl_easy_perform\0"),
            easy_getinfo: symbol!(b"curl_easy_getinfo\0"),
            easy_strerror: symbol!(b"curl_easy_strerror\0"),
            version: symbol!(b"curl_version\0"),
            slist_append: symbol!(b"curl_slist_append\0"),
            slist_free_all: symbol!(b"curl_slist_free_all\0"),
        };
        let global_init: GlobalInit = symbol!(b"curl_global_init\0");
        // SAFETY: called exactly once per process, from inside the `OnceLock`
        // initialiser, before any easy handle exists — the one ordering
        // libcurl documents as required.
        let code = unsafe { global_init(CURL_GLOBAL_DEFAULT) };
        if code != CURLE_OK {
            return Err(TransportError::Unavailable(format!(
                "curl_global_init failed with code {code}"
            )));
        }
        let pool = HandlePool::new(symbols.easy_cleanup);
        Ok(Self {
            inner: Arc::new(Inner {
                symbols,
                pool,
                _library: library,
            }),
        })
    }

    #[must_use]
    pub fn version(&self) -> String {
        // SAFETY: `curl_version` returns a pointer to a static NUL-terminated
        // string owned by libcurl.
        unsafe { CStr::from_ptr((self.inner.symbols.version)()) }
            .to_string_lossy()
            .into_owned()
    }

    pub fn get(&self, request: &HttpRequest) -> Result<HttpResponse, TransportError> {
        let symbols = &self.inner.symbols;
        let handle = if let Some(handle) = self.inner.pool.checkout() {
            handle
        } else {
            // SAFETY: plain constructor call; a null return is checked below.
            let handle = unsafe { (symbols.easy_init)() };
            if handle.is_null() {
                return Err(TransportError::Curl {
                    code: -1,
                    message: "curl_easy_init returned null".to_owned(),
                });
            }
            handle
        };
        let mut guard = HandleGuard {
            handle: Some(handle),
            symbols,
            header_list: std::ptr::null_mut(),
        };
        let mut transfer = Transfer {
            collector: HeaderCollector::default(),
            body: Vec::new(),
            max_body: request.max_body,
            overflowed: false,
        };
        let mut error_buffer = [0_u8; CURL_ERROR_SIZE];
        let strings = Self::configure(
            &mut guard,
            request,
            Callbacks {
                data: std::ptr::from_mut(&mut transfer).cast::<c_void>(),
                write: write_callback,
                header: header_callback,
                total_timeout: true,
            },
            &mut error_buffer,
        )?;

        // SAFETY: the handle is fully configured and every pointer it holds
        // — the strings, the error buffer, the transfer state — is live for
        // the duration of this call.
        let code = unsafe { (symbols.easy_perform)(handle) };
        drop(strings);
        if code != CURLE_OK {
            let message = self.message(code, &error_buffer);
            return Err(map_error(
                code,
                message,
                transfer.overflowed,
                request.max_body,
            ));
        }

        let mut response_code: c_long = 0;
        let mut effective_url: *const c_char = std::ptr::null();
        // SAFETY: `getinfo` writes exactly one value of the documented type
        // through each out-pointer; the effective URL points into the
        // handle and is copied before `recycle` resets it.
        unsafe {
            let getinfo = symbols.easy_getinfo;
            getinfo(handle, CURLINFO_RESPONSE_CODE, &raw mut response_code);
            getinfo(handle, CURLINFO_EFFECTIVE_URL, &raw mut effective_url);
        }
        let effective_url = if effective_url.is_null() {
            request.url.clone()
        } else {
            // SAFETY: a non-null effective URL is a NUL-terminated string
            // owned by the still-live handle.
            unsafe { CStr::from_ptr(effective_url) }
                .to_string_lossy()
                .into_owned()
        };
        let status = u16::try_from(response_code)
            .ok()
            .and_then(|code| StatusCode::from_u16(code).ok())
            .ok_or_else(|| TransportError::Curl {
                code: -1,
                message: format!("libcurl reported an impossible status {response_code}"),
            })?;
        guard.recycle(&self.inner.pool);
        let Transfer {
            collector, body, ..
        } = transfer;
        Ok(HttpResponse {
            status,
            headers: collector.finish(),
            body,
            effective_url,
        })
    }

    pub fn stream(&self, request: &HttpRequest, head: HeadSender, body: BodySender) {
        let symbols = &self.inner.symbols;
        // SAFETY: plain constructor call; a null return is checked below.
        let handle = unsafe { (symbols.easy_init)() };
        if handle.is_null() {
            let _ = head.send(Err(TransportError::Curl {
                code: -1,
                message: "curl_easy_init returned null".to_owned(),
            }));
            return;
        }
        let mut guard = HandleGuard {
            handle: Some(handle),
            symbols,
            header_list: std::ptr::null_mut(),
        };
        let mut transfer = StreamTransfer {
            collector: HeaderCollector::default(),
            handle,
            getinfo: symbols.easy_getinfo,
            fallback_url: request.url.clone(),
            head: Some(head),
            body,
            head_deadline: Instant::now() + request.timeout,
            timed_out: false,
            cancelled: false,
        };
        let mut error_buffer = [0_u8; CURL_ERROR_SIZE];
        let data = std::ptr::from_mut(&mut transfer).cast::<c_void>();
        let strings = match Self::configure(
            &mut guard,
            request,
            Callbacks {
                data,
                write: stream_write_callback,
                header: stream_header_callback,
                total_timeout: false,
            },
            &mut error_buffer,
        ) {
            Ok(strings) => strings,
            Err(error) => {
                if let Some(head) = transfer.head.take() {
                    let _ = head.send(Err(error));
                }
                return;
            }
        };
        // SAFETY: as in `configure`: `handle` is live, each option gets the C
        // type curl.h documents for it (a long, the progress function, and
        // the `StreamTransfer` it is handed), and the transfer state outlives
        // `easy_perform`. `CURLOPT_SUPPRESS_CONNECT_HEADERS` (7.54.0) may be
        // refused by an older libcurl, which only leaves a proxy's CONNECT
        // answer to the header block check.
        unsafe {
            let setopt = symbols.easy_setopt;
            setopt(handle, CURLOPT_SUPPRESS_CONNECT_HEADERS, 1 as c_long);
            setopt(
                handle,
                CURLOPT_XFERINFOFUNCTION,
                stream_progress_callback as ProgressCallback,
            );
            setopt(handle, CURLOPT_XFERINFODATA, data);
            setopt(handle, CURLOPT_NOPROGRESS, 0 as c_long);
        }
        // SAFETY: the handle is fully configured and every pointer it holds
        // — the strings, the error buffer, the stream state — is live for
        // the duration of this call.
        let code = unsafe { (symbols.easy_perform)(handle) };
        drop(strings);
        let failure = (code != CURLE_OK).then(|| {
            if transfer.timed_out {
                TransportError::Timeout
            } else {
                map_error(code, self.message(code, &error_buffer), false, usize::MAX)
            }
        });
        if transfer.head.is_some() {
            match failure {
                Some(error) => {
                    if let Some(head) = transfer.head.take() {
                        let _ = head.send(Err(error));
                    }
                }
                None => transfer.deliver_head(),
            }
        } else if let Some(error) = failure
            && !transfer.cancelled
        {
            let _ = transfer.body.blocking_send(Err(error));
        }
        drop(guard);
    }

    fn message(&self, code: c_int, error_buffer: &[u8; CURL_ERROR_SIZE]) -> String {
        CStr::from_bytes_until_nul(error_buffer)
            .ok()
            .map(|message| message.to_string_lossy().into_owned())
            .filter(|message| !message.is_empty())
            .unwrap_or_else(|| self.strerror(code))
    }

    fn configure(
        guard: &mut HandleGuard<'_>,
        request: &HttpRequest,
        callbacks: Callbacks,
        error_buffer: &mut [u8; CURL_ERROR_SIZE],
    ) -> Result<Vec<CString>, TransportError> {
        let symbols = guard.symbols;
        let handle = guard.handle();
        let url = c_string(&request.url)?;
        let user_agent = c_string(&request.user_agent)?;
        let accept_encoding = c_string("")?;
        let no_proxy = c_string("localhost,127.0.0.1,::1")?;
        let protocols = c_string("http,https")?;
        for (name, value) in &request.headers {
            let line = c_string(&format!("{name}: {value}"))?;
            // SAFETY: `slist_append` copies the string; the list head is
            // freed by the guard, and a null head is what an empty list is.
            guard.header_list = unsafe { (symbols.slist_append)(guard.header_list, line.as_ptr()) };
        }

        // SAFETY: for every `setopt` below, `handle` is a live easy handle owned
        // by `guard`, each option is passed exactly the C type libcurl
        // documents for it, and every pointer handed over — the CStrings,
        // the error buffer, the transfer state behind `callbacks.data`, of
        // the type `callbacks`' functions read — outlives `easy_perform`,
        // after which libcurl no longer touches them.
        unsafe {
            let setopt = symbols.easy_setopt;
            setopt(handle, CURLOPT_URL, url.as_ptr());
            setopt(handle, CURLOPT_USERAGENT, user_agent.as_ptr());
            setopt(handle, CURLOPT_ACCEPT_ENCODING, accept_encoding.as_ptr());
            setopt(handle, CURLOPT_NOPROXY, no_proxy.as_ptr());
            setopt(handle, CURLOPT_FOLLOWLOCATION, 1 as c_long);
            setopt(
                handle,
                CURLOPT_MAXREDIRS,
                c_long::from(request.max_redirects),
            );
            setopt(handle, CURLOPT_MAXCONNECTS, MAX_CONNECTS_PER_HANDLE);
            setopt(handle, CURLOPT_NOSIGNAL, 1 as c_long);
            if callbacks.total_timeout {
                setopt(handle, CURLOPT_TIMEOUT_MS, millis(request.timeout));
            }
            setopt(
                handle,
                CURLOPT_CONNECTTIMEOUT_MS,
                millis(request.timeout.min(Duration::from_secs(30))),
            );
            if setopt(handle, CURLOPT_PROTOCOLS_STR, protocols.as_ptr()) != CURLE_OK {
                setopt(handle, CURLOPT_PROTOCOLS, CURLPROTO_HTTP_HTTPS);
            }
            if setopt(handle, CURLOPT_REDIR_PROTOCOLS_STR, protocols.as_ptr()) != CURLE_OK {
                setopt(handle, CURLOPT_REDIR_PROTOCOLS, CURLPROTO_HTTP_HTTPS);
            }
            setopt(handle, CURLOPT_ERRORBUFFER, error_buffer.as_mut_ptr());
            setopt(handle, CURLOPT_WRITEFUNCTION, callbacks.write);
            setopt(handle, CURLOPT_WRITEDATA, callbacks.data);
            setopt(handle, CURLOPT_HEADERFUNCTION, callbacks.header);
            setopt(handle, CURLOPT_HEADERDATA, callbacks.data);
            if !guard.header_list.is_null() {
                setopt(handle, CURLOPT_HTTPHEADER, guard.header_list);
            }
        }
        Ok(vec![url, user_agent, accept_encoding, no_proxy, protocols])
    }

    fn strerror(&self, code: c_int) -> String {
        // SAFETY: `curl_easy_strerror` returns a static string for any code.
        unsafe { CStr::from_ptr((self.inner.symbols.easy_strerror)(code)) }
            .to_string_lossy()
            .into_owned()
    }

    #[cfg(test)]
    fn idle_handles(&self) -> usize {
        self.inner.pool.idle_len()
    }
}

pub(crate) type Raw<T> = T;

#[derive(Clone, Copy)]
struct Callbacks {
    data: *mut c_void,
    write: DataCallback,
    header: DataCallback,
    total_timeout: bool,
}

fn c_string(value: &str) -> Result<CString, TransportError> {
    CString::new(value)
        .map_err(|_| TransportError::InvalidRequest("a value contains a NUL byte".to_owned()))
}

fn millis(duration: Duration) -> c_long {
    c_long::try_from(duration.as_millis()).unwrap_or(c_long::MAX)
}

struct HandleGuard<'a> {
    handle: Option<Handle>,
    symbols: &'a Symbols,
    header_list: *mut c_void,
}

impl HandleGuard<'_> {
    fn handle(&self) -> Handle {
        self.handle.expect("handle is live while guard is active")
    }

    fn recycle(mut self, pool: &HandlePool) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        // SAFETY: `handle` is live and idle (no transfer is running), so
        // `easy_reset` clears all per-request options and caller-borrowed
        // pointers while preserving live connections, DNS cache, and TLS
        // session IDs. `slist_free_all` then frees the detached header list.
        unsafe {
            (self.symbols.easy_reset)(handle);
            if !self.header_list.is_null() {
                (self.symbols.slist_free_all)(self.header_list);
                self.header_list = std::ptr::null_mut();
            }
            pool.checkin(handle);
        }
    }
}

impl Drop for HandleGuard<'_> {
    fn drop(&mut self) {
        // SAFETY: if `handle` was not recycled, this guard owns it and cleans
        // it up once; the header list is either null or owned by this guard and
        // freed after the handle that referenced it is gone or reset.
        unsafe {
            if let Some(handle) = self.handle.take() {
                (self.symbols.easy_cleanup)(handle);
            }
            if !self.header_list.is_null() {
                (self.symbols.slist_free_all)(self.header_list);
            }
        }
    }
}

struct Transfer {
    collector: HeaderCollector,
    body: Vec<u8>,
    max_body: usize,
    overflowed: bool,
}

struct StreamTransfer {
    collector: HeaderCollector,
    handle: Handle,
    getinfo: EasyGetinfo,
    fallback_url: String,
    head: Option<HeadSender>,
    body: BodySender,
    head_deadline: Instant,
    timed_out: bool,
    cancelled: bool,
}

impl StreamTransfer {
    fn header_line(&mut self, line: &[u8]) -> bool {
        self.collector.line(line);
        if self.head.is_none() || !line.trim_ascii_end().is_empty() {
            return true;
        }
        let status = self.collector.status.unwrap_or(0);
        let informational = (100..200).contains(&status);
        let followed = (300..400).contains(&status)
            && status != 304
            && self.collector.current.contains_key(LOCATION);
        if !informational && !followed {
            self.deliver_head();
        }
        !self.cancelled
    }

    fn deliver_head(&mut self) {
        let Some(head) = self.head.take() else {
            return;
        };
        let mut effective_url: *const c_char = std::ptr::null();
        // SAFETY: `handle` is the live easy handle this transfer runs on;
        // libcurl allows `getinfo` from inside its callbacks, and it writes
        // one `char *` through the out-pointer.
        unsafe { (self.getinfo)(self.handle, CURLINFO_EFFECTIVE_URL, &raw mut effective_url) };
        let effective_url = if effective_url.is_null() {
            self.fallback_url.clone()
        } else {
            // SAFETY: a non-null effective URL is a NUL-terminated string
            // owned by the still-live handle, copied here.
            unsafe { CStr::from_ptr(effective_url) }
                .to_string_lossy()
                .into_owned()
        };
        let collector = std::mem::take(&mut self.collector);
        let status = collector.status.unwrap_or(0);
        if head
            .send(Ok(StreamHead {
                status,
                headers: collector.finish(),
                effective_url,
            }))
            .is_err()
        {
            self.cancelled = true;
        }
    }

    fn write(&mut self, chunk: &[u8]) -> bool {
        self.deliver_head();
        if self.cancelled {
            return false;
        }
        if self
            .body
            .blocking_send(Ok(Bytes::copy_from_slice(chunk)))
            .is_err()
        {
            self.cancelled = true;
        }
        !self.cancelled
    }

    fn progress(&mut self) -> bool {
        if self.head.as_ref().is_some_and(oneshot::Sender::is_closed) || self.body.is_closed() {
            self.cancelled = true;
            return false;
        }
        if self.head.is_some() && Instant::now() >= self.head_deadline {
            self.timed_out = true;
            return false;
        }
        true
    }
}

#[derive(Debug, Default)]
pub(crate) struct HeaderCollector {
    current: HeaderMap,
    status: Option<u16>,
}

impl HeaderCollector {
    pub(crate) fn line(&mut self, line: &[u8]) {
        let trimmed = line.trim_ascii_end();
        if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case(b"HTTP/") {
            self.current.clear();
            self.status = trimmed
                .split(u8::is_ascii_whitespace)
                .nth(1)
                .and_then(|code| std::str::from_utf8(code).ok())
                .and_then(|code| code.parse().ok());
            return;
        }
        if trimmed.is_empty() {
            return;
        }
        let Some(colon) = trimmed.iter().position(|byte| *byte == b':') else {
            return;
        };
        let name = trimmed[..colon].trim_ascii();
        let value = trimmed[colon + 1..].trim_ascii();
        let (Ok(name), Ok(value)) = (HeaderName::from_bytes(name), HeaderValue::from_bytes(value))
        else {
            return;
        };
        self.current.append(name, value);
    }

    pub(crate) fn finish(self) -> HeaderMap {
        self.current
    }
}

unsafe extern "C" fn write_callback(
    ptr: *mut c_char,
    size: usize,
    nmemb: usize,
    userdata: *mut c_void,
) -> usize {
    let Some(total) = size.checked_mul(nmemb) else {
        return 0;
    };
    if total == 0 || ptr.is_null() {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: libcurl passes the `Transfer` registered as `WRITEDATA`,
        // which outlives the transfer, and `total` bytes readable at `ptr`,
        // which is non-null and `total` nonzero, both checked above.
        let (transfer, chunk) = unsafe {
            (
                &mut *userdata.cast::<Transfer>(),
                std::slice::from_raw_parts(ptr.cast::<u8>(), total),
            )
        };
        if transfer.body.len().saturating_add(chunk.len()) > transfer.max_body {
            transfer.overflowed = true;
            return 0;
        }
        transfer.body.extend_from_slice(chunk);
        total
    }))
    .unwrap_or(0)
}

unsafe extern "C" fn header_callback(
    ptr: *mut c_char,
    size: usize,
    nmemb: usize,
    userdata: *mut c_void,
) -> usize {
    let Some(total) = size.checked_mul(nmemb) else {
        return 0;
    };
    if total == 0 || ptr.is_null() {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as for `write_callback`, with `HEADERDATA`; `ptr` is
        // non-null and `total` nonzero, both checked above.
        let (transfer, line) = unsafe {
            (
                &mut *userdata.cast::<Transfer>(),
                std::slice::from_raw_parts(ptr.cast::<u8>(), total),
            )
        };
        transfer.collector.line(line);
        total
    }))
    .unwrap_or(0)
}

unsafe extern "C" fn stream_write_callback(
    ptr: *mut c_char,
    size: usize,
    nmemb: usize,
    userdata: *mut c_void,
) -> usize {
    let Some(total) = size.checked_mul(nmemb) else {
        return 0;
    };
    if total == 0 || ptr.is_null() {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: libcurl passes the `StreamTransfer` registered as
        // `WRITEDATA`, which outlives the transfer, and `total` bytes
        // readable at `ptr`, which is non-null and `total` nonzero, both
        // checked above.
        let (transfer, chunk) = unsafe {
            (
                &mut *userdata.cast::<StreamTransfer>(),
                std::slice::from_raw_parts(ptr.cast::<u8>(), total),
            )
        };
        if transfer.write(chunk) { total } else { 0 }
    }))
    .unwrap_or(0)
}

unsafe extern "C" fn stream_header_callback(
    ptr: *mut c_char,
    size: usize,
    nmemb: usize,
    userdata: *mut c_void,
) -> usize {
    let Some(total) = size.checked_mul(nmemb) else {
        return 0;
    };
    if total == 0 || ptr.is_null() {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: as for `stream_write_callback`, with `HEADERDATA`.
        let (transfer, line) = unsafe {
            (
                &mut *userdata.cast::<StreamTransfer>(),
                std::slice::from_raw_parts(ptr.cast::<u8>(), total),
            )
        };
        if transfer.header_line(line) { total } else { 0 }
    }))
    .unwrap_or(0)
}

unsafe extern "C" fn stream_progress_callback(
    userdata: *mut c_void,
    _download_total: i64,
    _downloaded: i64,
    _upload_total: i64,
    _uploaded: i64,
) -> c_int {
    if userdata.is_null() {
        return 1;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: libcurl passes the `StreamTransfer` registered as
        // `XFERINFODATA`, which is non-null (checked above) and outlives the
        // transfer; no other callback runs at the same time.
        let transfer = unsafe { &mut *userdata.cast::<StreamTransfer>() };
        c_int::from(!transfer.progress())
    }))
    .unwrap_or(1)
}

pub(crate) fn map_error(
    code: c_int,
    message: String,
    overflowed: bool,
    limit: usize,
) -> TransportError {
    match code {
        CURLE_WRITE_ERROR if overflowed => TransportError::TooLarge { limit },
        CURLE_UNSUPPORTED_PROTOCOL | CURLE_URL_MALFORMAT => TransportError::InvalidRequest(message),
        CURLE_COULDNT_RESOLVE_HOST => TransportError::Dns,
        CURLE_COULDNT_CONNECT => TransportError::Connect(message),
        CURLE_OPERATION_TIMEDOUT => TransportError::Timeout,
        CURLE_TOO_MANY_REDIRECTS => TransportError::TooManyRedirects,
        35 | 51 | 53 | 54 | 58 | 59 | 60 | 77 | 80 | 82 | 83 | 90 | 91 | 98 => {
            TransportError::Tls(message)
        }
        other => TransportError::Curl {
            code: other,
            message,
        },
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::{TcpListener, TcpStream};

    use super::*;

    #[test]
    fn header_lines_keep_only_the_last_block() {
        let mut collector = HeaderCollector::default();
        for line in [
            &b"HTTP/1.1 302 Found\r\n"[..],
            b"Location: /second\r\n",
            b"Set-Cookie: a=1\r\n",
            b"\r\n",
            b"HTTP/1.1 301 Moved\r\n",
            b"location: http://final.test/x\r\n",
            b"\r\n",
            b"HTTP/1.1 200 OK\r\n",
            b"Content-Type: image/png\r\n",
            b"garbage line without colon\r\n",
            b"Bad Name!: x\r\n",
            b"X-Dup: 1\r\n",
            b"X-Dup: 2\r\n",
            b"\r\n",
        ] {
            collector.line(line);
        }
        let headers = collector.finish();
        assert_eq!(headers.get("content-type").unwrap(), "image/png");
        assert!(
            headers.get("set-cookie").is_none(),
            "a redirect's headers are dropped"
        );
        assert_eq!(headers.get_all("x-dup").iter().count(), 2);
        assert!(headers.get("location").is_none());
    }

    #[test]
    fn curl_codes_map_to_the_transport_vocabulary() {
        assert!(matches!(
            map_error(6, String::new(), false, 1),
            TransportError::Dns
        ));
        assert!(matches!(
            map_error(7, String::new(), false, 1),
            TransportError::Connect(_)
        ));
        assert!(matches!(
            map_error(28, String::new(), false, 1),
            TransportError::Timeout
        ));
        assert!(matches!(
            map_error(47, String::new(), false, 1),
            TransportError::TooManyRedirects
        ));
        assert!(matches!(
            map_error(60, String::new(), false, 1),
            TransportError::Tls(_)
        ));
        assert!(matches!(
            map_error(23, String::new(), true, 9),
            TransportError::TooLarge { limit: 9 }
        ));
        assert!(matches!(
            map_error(23, String::new(), false, 9),
            TransportError::Curl { code: 23, .. }
        ));
        assert!(matches!(
            map_error(3, String::new(), false, 1),
            TransportError::InvalidRequest(_)
        ));
    }

    fn serve() -> String {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { break };
                std::thread::spawn(move || handle(stream));
            }
        });
        format!("http://{address}")
    }

    fn handle(mut stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut request_line = String::new();
        reader.read_line(&mut request_line).expect("request line");
        let path = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or("/")
            .to_owned();
        let mut request_headers = Vec::new();
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("header");
            if line.trim().is_empty() {
                break;
            }
            request_headers.push(line.trim().to_owned());
        }
        let response: Vec<u8> = match path.as_str() {
            "/ok" => {
                let body = b"pixels";
                let mut response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: image/png\r\nETag: \"v1\"\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .into_bytes();
                response.extend_from_slice(body);
                response
            }
            "/redirect" => b"HTTP/1.1 302 Found\r\nLocation: /redirect2\r\nSet-Cookie: hop=1\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            "/redirect2" => b"HTTP/1.1 301 Moved Permanently\r\nLocation: /ok\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".to_vec(),
            "/echo" => {
                let echoed = request_headers
                    .iter()
                    .find(|header| header.to_ascii_lowercase().starts_with("if-none-match:"))
                    .cloned()
                    .unwrap_or_default();
                let body = echoed.into_bytes();
                let mut response = format!(
                    "HTTP/1.1 304 Not Modified\r\nX-Echo-Length: {}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .into_bytes();
                response.extend_from_slice(&[]);
                response
            }
            "/big" => {
                let body = vec![b'x'; 200_000];
                let mut response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .into_bytes();
                response.extend_from_slice(&body);
                response
            }
            _ => b"HTTP/1.1 404 Not Found\r\nContent-Type: text/plain\r\nContent-Length: 9\r\nConnection: close\r\n\r\nnot found".to_vec(),
        };
        stream.write_all(&response).expect("write");
        stream.flush().expect("flush");
        let mut sink = Vec::new();
        let _ = reader.read_to_end(&mut sink);
    }

    static POOL_LOCK: Mutex<()> = Mutex::new(());

    fn lock_pool() -> std::sync::MutexGuard<'static, ()> {
        POOL_LOCK.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn curl() -> Curl {
        Curl::load().expect("this platform's libcurl loads")
    }

    #[test]
    fn the_platform_libcurl_loads_and_reports_a_version() {
        let version = curl().version();
        assert!(version.starts_with("libcurl/"), "{version}");
    }

    #[test]
    fn a_plain_get_returns_status_headers_and_body() {
        let _lock = lock_pool();
        let base = serve();
        let response = curl()
            .get(&HttpRequest::new(format!("{base}/ok")))
            .expect("get");
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(response.body, b"pixels");
        assert_eq!(response.headers.get("content-type").unwrap(), "image/png");
        assert_eq!(response.headers.get("etag").unwrap(), "\"v1\"");
        assert_eq!(response.effective_url, format!("{base}/ok"));
    }

    #[test]
    fn redirects_are_followed_and_only_the_final_headers_survive() {
        let _lock = lock_pool();
        let base = serve();
        let response = curl()
            .get(&HttpRequest::new(format!("{base}/redirect")))
            .expect("get");
        assert_eq!(response.status, StatusCode::OK);
        assert_eq!(response.body, b"pixels");
        assert_eq!(response.effective_url, format!("{base}/ok"));
        assert!(response.headers.get("set-cookie").is_none());
        assert!(response.headers.get("location").is_none());

        let mut capped = HttpRequest::new(format!("{base}/redirect"));
        capped.max_redirects = 1;
        assert!(matches!(
            curl().get(&capped),
            Err(TransportError::TooManyRedirects)
        ));
    }

    #[test]
    fn a_404_is_a_response_and_request_headers_reach_the_server() {
        let _lock = lock_pool();
        let base = serve();
        let response = curl()
            .get(&HttpRequest::new(format!("{base}/missing")))
            .expect("get");
        assert_eq!(response.status, StatusCode::NOT_FOUND);
        assert_eq!(response.body, b"not found");

        let mut conditional = HttpRequest::new(format!("{base}/echo"));
        conditional
            .headers
            .push(("If-None-Match".to_owned(), "\"v1\"".to_owned()));
        let response = curl().get(&conditional).expect("get");
        assert_eq!(response.status, StatusCode::NOT_MODIFIED);
        assert_eq!(
            response.headers.get("x-echo-length").unwrap(),
            "19",
            "`if-none-match: \"v1\"` is 19 bytes, so the header arrived"
        );
    }

    #[test]
    fn a_body_past_the_limit_aborts_the_transfer() {
        let _lock = lock_pool();
        let base = serve();
        let mut request = HttpRequest::new(format!("{base}/big"));
        request.max_body = 1000;
        assert!(matches!(
            curl().get(&request),
            Err(TransportError::TooLarge { limit: 1000 })
        ));
        assert_eq!(
            curl()
                .get(&HttpRequest::new(format!("{base}/big")))
                .expect("get")
                .body
                .len(),
            200_000
        );
    }

    struct Streamed {
        head: oneshot::Receiver<Result<StreamHead, TransportError>>,
        body: mpsc::Receiver<Result<Bytes, TransportError>>,
        thread: std::thread::JoinHandle<()>,
    }

    fn stream(url: String) -> Streamed {
        let (head, head_receiver) = oneshot::channel();
        let (body, body_receiver) = mpsc::channel(4);
        let curl = curl();
        let thread = std::thread::spawn(move || {
            let mut request = HttpRequest::new(url);
            request.timeout = Duration::from_secs(5);
            curl.stream(&request, head, body);
        });
        Streamed {
            head: head_receiver,
            body: body_receiver,
            thread,
        }
    }

    fn held_server() -> (
        String,
        std::sync::mpsc::Sender<&'static [u8]>,
        std::sync::mpsc::Receiver<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let (writes, written) = std::sync::mpsc::channel::<&'static [u8]>();
        let (closed, closed_receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut reader = BufReader::new(stream.try_clone().expect("clone"));
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).expect("request");
                if line.trim().is_empty() {
                    break;
                }
            }
            stream
                .write_all(b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n")
                .expect("head");
            stream.flush().expect("flush");
            while let Ok(bytes) = written.recv() {
                if bytes.is_empty() {
                    return;
                }
                stream.write_all(bytes).expect("body");
                stream.flush().expect("flush");
            }
            let mut sink = [0_u8; 64];
            while reader.read(&mut sink).is_ok_and(|read| read > 0) {}
            let _ = closed.send(());
        });
        (format!("http://{address}/events"), writes, closed_receiver)
    }

    fn body(receiver: &mut mpsc::Receiver<Result<Bytes, TransportError>>) -> Vec<u8> {
        let mut body = Vec::new();
        while let Some(chunk) = receiver.blocking_recv() {
            body.extend_from_slice(&chunk.expect("a chunk"));
        }
        body
    }

    #[test]
    fn a_stream_answers_the_head_before_any_body_byte_and_then_its_chunks_in_order() {
        let (url, writes, _closed) = held_server();
        let mut streamed = stream(url.clone());
        let head = streamed
            .head
            .blocking_recv()
            .expect("an answer")
            .expect("a head");
        assert_eq!(head.status, 200);
        assert_eq!(
            head.headers.get("content-type").unwrap(),
            "text/event-stream"
        );
        assert_eq!(head.effective_url, url);
        writes.send(b"data: 1\n\n").unwrap();
        let first = streamed.body.blocking_recv().unwrap().unwrap();
        assert_eq!(&first[..], b"data: 1\n\n");
        writes.send(b"data: 2").unwrap();
        writes.send(b"\n\n").unwrap();
        writes.send(b"").unwrap();
        assert_eq!(body(&mut streamed.body), b"data: 2\n\n");
        streamed.thread.join().unwrap();
    }

    #[test]
    fn a_stream_follows_redirects_and_answers_the_final_head() {
        let base = serve();
        let mut streamed = stream(format!("{base}/redirect"));
        let head = streamed.head.blocking_recv().unwrap().expect("a head");
        assert_eq!(head.status, 200);
        assert_eq!(head.effective_url, format!("{base}/ok"));
        assert_eq!(head.headers.get("content-type").unwrap(), "image/png");
        assert!(head.headers.get("set-cookie").is_none());
        assert_eq!(body(&mut streamed.body), b"pixels");
        streamed.thread.join().unwrap();
    }

    #[test]
    fn dropping_a_stream_ends_its_transfer() {
        let _lock = lock_pool();
        let client = curl();
        if client.idle_handles() == MAX_IDLE_HANDLES {
            drop(HandleGuard {
                handle: client.inner.pool.checkout(),
                symbols: &client.inner.symbols,
                header_list: std::ptr::null_mut(),
            });
        }
        let idle_before = client.idle_handles();
        let (url, writes, closed) = held_server();
        drop(writes);
        let streamed = stream(url);
        let Streamed { head, body, thread } = streamed;
        head.blocking_recv().unwrap().expect("a head");
        drop(body);
        closed
            .recv_timeout(Duration::from_secs(5))
            .expect("the server sees the connection close");
        thread.join().unwrap();
        assert_eq!(client.idle_handles(), idle_before);
    }

    #[test]
    fn a_stream_that_cannot_connect_answers_a_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().unwrap();
        drop(listener);
        let streamed = stream(format!("http://{address}/events"));
        assert!(matches!(
            streamed.head.blocking_recv().unwrap(),
            Err(TransportError::Connect(_) | TransportError::Timeout)
        ));
        streamed.thread.join().unwrap();
    }

    #[test]
    fn unsupported_schemes_and_dead_hosts_are_precise_errors() {
        let _lock = lock_pool();
        assert!(matches!(
            curl().get(&HttpRequest::new("ftp://127.0.0.1:1/x")),
            Err(TransportError::InvalidRequest(_) | TransportError::Curl { .. })
        ));
        let mut request = HttpRequest::new("http://127.0.0.1:9/closed");
        request.timeout = Duration::from_secs(5);
        assert!(matches!(
            curl().get(&request),
            Err(TransportError::Connect(_) | TransportError::Timeout)
        ));
    }

    fn pool_test_server(
        burst_count: usize,
    ) -> (
        String,
        Arc<std::sync::atomic::AtomicUsize>,
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let saw_stale_header = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(burst_count));
        let gate_active = Arc::new(AtomicBool::new(false));
        let server_stale = Arc::clone(&saw_stale_header);
        let server_barrier = Arc::clone(&barrier);
        let server_gate = Arc::clone(&gate_active);

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let stale = Arc::clone(&server_stale);
                let barrier = Arc::clone(&server_barrier);
                let gate = Arc::clone(&server_gate);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                    let mut request_line = String::new();
                    if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
                        return;
                    }
                    let path = request_line
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .to_owned();
                    let mut headers = Vec::new();
                    loop {
                        let mut line = String::new();
                        reader.read_line(&mut line).expect("header");
                        if line.trim().is_empty() {
                            break;
                        }
                        headers.push(line.trim().to_ascii_lowercase());
                    }
                    if path == "/plain"
                        && headers.iter().any(|header| header.starts_with("x-stale:"))
                    {
                        stale.fetch_add(1, Ordering::SeqCst);
                    }
                    if gate.load(Ordering::SeqCst) {
                        barrier.wait();
                    }
                    let response = if path == "/big" {
                        let body = vec![b'x'; 20_000];
                        let mut out = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            body.len()
                        )
                        .into_bytes();
                        out.extend_from_slice(&body);
                        out
                    } else {
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok"
                            .to_vec()
                    };
                    let _ = stream.write_all(&response);
                    let _ = stream.flush();
                });
            }
        });

        (format!("http://{address}"), saw_stale_header, gate_active)
    }

    #[test]
    fn pooled_handles_are_reused_reset_and_bounded() {
        use std::sync::atomic::Ordering;

        let _lock = lock_pool();
        let burst_count = MAX_IDLE_HANDLES + 1;
        let (base, saw_stale_header, gate_active) = pool_test_server(burst_count);
        let client = curl();
        let before = client.idle_handles();

        let mut with_header = HttpRequest::new(format!("{base}/with-header"));
        with_header
            .headers
            .push(("X-Stale".to_owned(), "secret".to_owned()));
        assert_eq!(client.get(&with_header).expect("first").body, b"ok");
        let after_first = client.idle_handles();
        assert_eq!(after_first, before.max(1));

        assert_eq!(
            client
                .get(&HttpRequest::new(format!("{base}/plain")))
                .expect("second")
                .body,
            b"ok"
        );
        assert_eq!(saw_stale_header.load(Ordering::SeqCst), 0);
        assert_eq!(client.idle_handles(), after_first);

        let mut capped = HttpRequest::new(format!("{base}/big"));
        capped.max_body = 100;
        assert!(matches!(
            client.get(&capped),
            Err(TransportError::TooLarge { limit: 100 })
        ));
        assert_eq!(client.idle_handles(), after_first - 1);

        gate_active.store(true, Ordering::SeqCst);
        let handles: Vec<_> = (0..burst_count)
            .map(|i| {
                let client = client.clone();
                let url = format!("{base}/concurrent-{i}");
                std::thread::spawn(move || client.get(&HttpRequest::new(url)).expect("concurrent"))
            })
            .collect();
        for handle in handles {
            assert_eq!(handle.join().expect("join").body, b"ok");
        }
        assert_eq!(client.idle_handles(), MAX_IDLE_HANDLES);
    }

    #[test]
    fn sequential_requests_reuse_keep_alive_tcp_connection() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let _lock = lock_pool();
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let accepted_connections = Arc::new(AtomicUsize::new(0));
        let requests_served = Arc::new(AtomicUsize::new(0));
        let server_connections = Arc::clone(&accepted_connections);
        let server_requests = Arc::clone(&requests_served);

        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                server_connections.fetch_add(1, Ordering::SeqCst);
                let requests = Arc::clone(&server_requests);
                std::thread::spawn(move || {
                    let mut reader = BufReader::new(stream.try_clone().expect("clone"));
                    loop {
                        let mut request_line = String::new();
                        match reader.read_line(&mut request_line) {
                            Ok(0) | Err(_) => break,
                            Ok(_) => {}
                        }
                        let path = request_line
                            .split_whitespace()
                            .nth(1)
                            .unwrap_or("/")
                            .to_owned();
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0
                                || line.trim().is_empty()
                            {
                                break;
                            }
                        }
                        requests.fetch_add(1, Ordering::SeqCst);
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{}",
                            path.len(),
                            path
                        );
                        if stream.write_all(response.as_bytes()).is_err() || stream.flush().is_err()
                        {
                            break;
                        }
                    }
                });
            }
        });

        let base = format!("http://{address}");
        let client = curl();
        let before = client.idle_handles();
        for index in 0..5 {
            let path = format!("/item-{index}");
            let response = client
                .get(&HttpRequest::new(format!("{base}{path}")))
                .expect("keep-alive request");
            assert_eq!(response.status, StatusCode::OK);
            assert_eq!(response.body, path.as_bytes());
        }
        assert_eq!(requests_served.load(Ordering::SeqCst), 5);
        assert_eq!(
            accepted_connections.load(Ordering::SeqCst),
            1,
            "pooled easy handle must keep the TCP connection alive across requests"
        );
        assert_eq!(client.idle_handles(), before.max(1));
    }

    #[test]
    fn handle_pool_recycles_resets_and_caps_real_easy_handles() {
        let _lock = lock_pool();
        let client = curl();
        let symbols = &client.inner.symbols;
        let pool = &client.inner.pool;
        while let Some(handle) = pool.checkout() {
            // SAFETY: `checkout` transfers exclusive ownership of an idle easy
            // handle, which we clean up once to start from an empty pool.
            unsafe { (symbols.easy_cleanup)(handle) };
        }
        assert_eq!(pool.idle_len(), 0);
        assert!(pool.checkout().is_none());

        let mut handles = Vec::with_capacity(MAX_IDLE_HANDLES + 1);
        for _ in 0..=MAX_IDLE_HANDLES {
            // SAFETY: `easy_init` allocates an independent easy handle and
            // `easy_setopt` receives a NUL-terminated static URL and a `c_long`
            // for `CURLOPT_MAXCONNECTS`.
            let handle = unsafe {
                let handle = (symbols.easy_init)();
                assert!(!handle.is_null());
                let url = c"https://example.invalid/asset";
                assert_eq!(
                    (symbols.easy_setopt)(handle, CURLOPT_URL, url.as_ptr()),
                    CURLE_OK
                );
                assert_eq!(
                    (symbols.easy_setopt)(handle, CURLOPT_MAXCONNECTS, MAX_CONNECTS_PER_HANDLE),
                    CURLE_OK
                );
                handle
            };
            handles.push(handle);
        }

        let first = handles.remove(0);
        HandleGuard {
            handle: Some(first),
            symbols,
            header_list: std::ptr::null_mut(),
        }
        .recycle(pool);
        assert_eq!(pool.idle_len(), 1);

        let popped = pool.checkout().expect("recycled handle available");
        assert_eq!(popped, first);
        assert_eq!(pool.idle_len(), 0);

        HandleGuard {
            handle: Some(popped),
            symbols,
            header_list: std::ptr::null_mut(),
        }
        .recycle(pool);
        for handle in handles {
            HandleGuard {
                handle: Some(handle),
                symbols,
                header_list: std::ptr::null_mut(),
            }
            .recycle(pool);
        }
        assert_eq!(pool.idle_len(), MAX_IDLE_HANDLES);

        let pool_client = client.clone();
        std::thread::spawn(move || {
            let sent = pool_client
                .inner
                .pool
                .checkout()
                .expect("pooled handle from main thread");
            HandleGuard {
                handle: Some(sent),
                symbols: &pool_client.inner.symbols,
                header_list: std::ptr::null_mut(),
            }
            .recycle(&pool_client.inner.pool);
        })
        .join()
        .expect("worker checks out and returns handle");
        assert_eq!(client.idle_handles(), MAX_IDLE_HANDLES);
    }
}
