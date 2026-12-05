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
//! [`MAX_IDLE_HANDLES`]) and reset with `curl_easy_reset` before reuse so
//! libcurl retains live keep-alive connections, TLS session IDs, and DNS
//! entries across requests without carrying per-request state. The byte-tier
//! lookup, the transfer and the cache write are one synchronous transaction on
//! that thread.

#![expect(
    unsafe_code,
    reason = "a C library loaded at runtime is reached only through FFI; every call site \
              states the invariant it relies on"
)]

use std::ffi::{CStr, CString, c_char, c_int, c_long, c_void};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use http::StatusCode;
use http::header::{HeaderMap, HeaderName, HeaderValue};
use libloading::Library;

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

const MAX_IDLE_HANDLES: usize = 8;

struct EasyHandle(Handle);

// SAFETY: A libcurl easy handle is not bound to the thread that created it;
// libcurl permits transferring an idle handle across threads provided only one
// thread touches it at a time and `curl_easy_reset` has cleared all
// caller-borrowed pointers before it enters the pool.
unsafe impl Send for EasyHandle {}

struct HandlePool {
    handles: Mutex<Vec<EasyHandle>>,
    max_idle: usize,
    easy_cleanup: EasyCleanup,
}

impl HandlePool {
    fn new(max_idle: usize, easy_cleanup: EasyCleanup) -> Self {
        Self {
            handles: Mutex::new(Vec::new()),
            max_idle,
            easy_cleanup,
        }
    }

    fn checkout(&self) -> Option<Handle> {
        let mut handles = self.handles.lock().unwrap_or_else(PoisonError::into_inner);
        handles.pop().map(|handle| handle.0)
    }

    /// Stores a reset easy handle in the idle pool, or cleans it up if the pool
    /// is already at capacity.
    ///
    /// # Safety
    ///
    /// `handle` must be an owned, non-null easy handle with no transfer in
    /// progress and with `curl_easy_reset` already called so zero caller-owned
    /// pointers remain attached.
    unsafe fn checkin(&self, handle: Handle) {
        let overflow = {
            let mut handles = self.handles.lock().unwrap_or_else(PoisonError::into_inner);
            if handles.len() < self.max_idle {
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
    // Declared after `pool` so pooled handles are cleaned up before `dlclose`.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "kept alive to keep libcurl mapped")
    )]
    library: Arc<Library>,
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
const CURLOPT_NOSIGNAL: c_int = 99;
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
        let pool = HandlePool::new(MAX_IDLE_HANDLES, symbols.easy_cleanup);
        Ok(Self {
            inner: Arc::new(Inner {
                symbols,
                pool,
                library: Arc::new(library),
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
        let strings = Self::configure(&mut guard, request, &mut transfer, &mut error_buffer)?;

        // SAFETY: the handle is fully configured and every pointer it holds
        // — the strings, the error buffer, the transfer state — is live for
        // the duration of this call.
        let code = unsafe { (symbols.easy_perform)(handle) };
        drop(strings);
        if code != CURLE_OK {
            let message = CStr::from_bytes_until_nul(&error_buffer)
                .ok()
                .map(|message| message.to_string_lossy().into_owned())
                .filter(|message| !message.is_empty())
                .unwrap_or_else(|| self.strerror(code));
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

    fn configure(
        guard: &mut HandleGuard<'_>,
        request: &HttpRequest,
        transfer: &mut Transfer,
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
        // the error buffer, the transfer state — outlives `easy_perform`,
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
            setopt(handle, CURLOPT_NOSIGNAL, 1 as c_long);
            setopt(handle, CURLOPT_TIMEOUT_MS, millis(request.timeout));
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
            setopt(
                handle,
                CURLOPT_WRITEFUNCTION,
                write_callback as DataCallback,
            );
            setopt(
                handle,
                CURLOPT_WRITEDATA,
                std::ptr::from_mut(transfer).cast::<c_void>(),
            );
            setopt(
                handle,
                CURLOPT_HEADERFUNCTION,
                header_callback as DataCallback,
            );
            setopt(
                handle,
                CURLOPT_HEADERDATA,
                std::ptr::from_mut(transfer).cast::<c_void>(),
            );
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
    fn with_pool_capacity(&self, max_idle: usize) -> Self {
        Self {
            inner: Arc::new(Inner {
                symbols: self.inner.symbols,
                pool: HandlePool::new(max_idle, self.inner.symbols.easy_cleanup),
                library: Arc::clone(&self.inner.library),
            }),
        }
    }

    #[cfg(test)]
    fn idle_handles(&self) -> usize {
        self.inner.pool.idle_len()
    }
}

pub(crate) type Raw<T> = T;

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

#[derive(Debug, Default)]
pub(crate) struct HeaderCollector {
    current: HeaderMap,
}

impl HeaderCollector {
    pub(crate) fn line(&mut self, line: &[u8]) {
        let trimmed = line.trim_ascii_end();
        if trimmed.len() >= 5 && trimmed[..5].eq_ignore_ascii_case(b"HTTP/") {
            self.current.clear();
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

    #[test]
    fn unsupported_schemes_and_dead_hosts_are_precise_errors() {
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

    #[test]
    fn pooled_handles_are_reused_reset_and_bounded() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let address = listener.local_addr().expect("address");
        let saw_stale_header = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(4));
        let gate_active = Arc::new(std::sync::atomic::AtomicBool::new(false));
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

        let base = format!("http://{address}");
        let isolated = curl().with_pool_capacity(2);
        assert_eq!(isolated.idle_handles(), 0);

        // Request 1 carries a custom header; afterwards one reset handle is idle.
        let mut with_header = HttpRequest::new(format!("{base}/with-header"));
        with_header
            .headers
            .push(("X-Stale".to_owned(), "secret".to_owned()));
        assert_eq!(isolated.get(&with_header).expect("first").body, b"ok");
        assert_eq!(isolated.idle_handles(), 1);

        // Request 2 reuses the pooled handle without custom headers; `easy_reset`
        // must have cleared `CURLOPT_HTTPHEADER` so `X-Stale` is not sent again.
        assert_eq!(
            isolated
                .get(&HttpRequest::new(format!("{base}/plain")))
                .expect("second")
                .body,
            b"ok"
        );
        assert_eq!(saw_stale_header.load(Ordering::SeqCst), 0);
        assert_eq!(isolated.idle_handles(), 1);

        // Failed transfers must not return a handle to the pool.
        let fresh = curl().with_pool_capacity(2);
        let mut capped = HttpRequest::new(format!("{base}/big"));
        capped.max_body = 100;
        assert!(matches!(
            fresh.get(&capped),
            Err(TransportError::TooLarge { limit: 100 })
        ));
        assert_eq!(fresh.idle_handles(), 0);

        // Four concurrent in-flight transfers exceed `max_idle = 2`; excess
        // handles must be cleaned up instead of growing the pool past its cap.
        gate_active.store(true, Ordering::SeqCst);
        let handles: Vec<_> = (0..4)
            .map(|i| {
                let client = fresh.clone();
                let url = format!("{base}/concurrent-{i}");
                std::thread::spawn(move || client.get(&HttpRequest::new(url)).expect("concurrent"))
            })
            .collect();
        for handle in handles {
            assert_eq!(handle.join().expect("join").body, b"ok");
        }
        assert_eq!(fresh.idle_handles(), 2);
    }

    #[test]
    fn sequential_requests_reuse_keep_alive_tcp_connection() {
        use std::sync::atomic::{AtomicUsize, Ordering};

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
        let client = curl().with_pool_capacity(MAX_IDLE_HANDLES);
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
        assert_eq!(client.idle_handles(), 1);
    }

    #[test]
    fn handle_pool_recycles_resets_and_caps_real_easy_handles() {
        let client = curl().with_pool_capacity(2);
        let symbols = &client.inner.symbols;
        let pool = &client.inner.pool;
        assert_eq!(pool.idle_len(), 0);
        assert!(pool.checkout().is_none());

        // Allocate three real libcurl easy handles and configure options on them.
        // SAFETY: `easy_init` allocates independent easy handles and `easy_setopt`
        // receives a NUL-terminated static URL for each valid handle.
        let (h1, h2, h3) = unsafe {
            let h1 = (symbols.easy_init)();
            let h2 = (symbols.easy_init)();
            let h3 = (symbols.easy_init)();
            assert!(!h1.is_null() && !h2.is_null() && !h3.is_null());
            let url = c"https://example.invalid/asset";
            (symbols.easy_setopt)(h1, CURLOPT_URL, url.as_ptr());
            (symbols.easy_setopt)(h2, CURLOPT_URL, url.as_ptr());
            (symbols.easy_setopt)(h3, CURLOPT_URL, url.as_ptr());
            (h1, h2, h3)
        };

        // Recycle h1 via HandleGuard::recycle -> easy_reset + checkin.
        HandleGuard {
            handle: Some(h1),
            symbols,
            header_list: std::ptr::null_mut(),
        }
        .recycle(pool);
        assert_eq!(pool.idle_len(), 1);

        // Checking out returns the exact same handle pointer, and checking back in
        // three handles with max_idle = 2 retains 2 and cleans up the excess handle.
        let popped = pool.checkout().expect("recycled handle available");
        assert_eq!(popped, h1);
        assert_eq!(pool.idle_len(), 0);

        for handle in [popped, h2, h3] {
            HandleGuard {
                handle: Some(handle),
                symbols,
                header_list: std::ptr::null_mut(),
            }
            .recycle(pool);
        }
        assert_eq!(pool.idle_len(), 2);

        // Checking out from another thread verifies `HandlePool` is `Send + Sync`
        // and hands an idle handle across threads cleanly.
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
        assert_eq!(client.idle_handles(), 2);
    }
}
