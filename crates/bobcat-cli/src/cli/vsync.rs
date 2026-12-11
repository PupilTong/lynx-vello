//! The display's own clock, for the window this embedder owns.
//!
//! The callback only posts one wakeup into the run loop: the view lives on
//! the main thread and nothing here may touch it. The turn that wakeup opens
//! is where the frame is actually drawn, which is why the callback carries no
//! timestamp — the engine reads its own clock when it composes.
//!
//! It runs only while [`bobcat_core::LynxView::owes_frame`] holds. An idle
//! window would otherwise be woken sixty times a second to decide it has
//! nothing to do.
//!
//! A window `CoreVideo` gives no link is paced by [`TimerVsync`] instead: the
//! run loop's own wait, one refresh period of the window's monitor apart (60
//! Hz when the monitor reports no rate), armed under the same condition the
//! link runs under.

use std::ffi::c_void;
use std::time::{Duration, Instant};

#[allow(
    unsafe_code,
    reason = "CoreVideo is a C API with no Rust binding in this workspace"
)]
mod core_video {
    use std::ffi::c_void;

    pub(super) type DisplayLinkRef = *mut c_void;
    pub(super) type DisplayId = u32;
    pub(super) type Return = i32;

    pub(super) type OutputCallback = extern "C" fn(
        link: DisplayLinkRef,
        now: *const c_void,
        output_time: *const c_void,
        flags_in: u64,
        flags_out: *mut u64,
        context: *mut c_void,
    ) -> Return;

    #[link(name = "CoreVideo", kind = "framework")]
    unsafe extern "C" {
        pub(super) fn CVDisplayLinkCreateWithCGDisplay(
            display: DisplayId,
            link: *mut DisplayLinkRef,
        ) -> Return;
        pub(super) fn CVDisplayLinkSetOutputCallback(
            link: DisplayLinkRef,
            callback: OutputCallback,
            context: *mut c_void,
        ) -> Return;
        pub(super) fn CVDisplayLinkStart(link: DisplayLinkRef) -> Return;
        pub(super) fn CVDisplayLinkStop(link: DisplayLinkRef) -> Return;
        pub(super) fn CVDisplayLinkRelease(link: DisplayLinkRef);
    }
}

use self::core_video::{DisplayId, DisplayLinkRef, Return};

const SUCCESS: Return = 0;

type Wake = Box<dyn Fn() + Send>;

pub(crate) struct DisplayLink {
    link: DisplayLinkRef,
    wake: *mut Wake,
    running: bool,
}

impl std::fmt::Debug for DisplayLink {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("DisplayLink")
            .field("running", &self.running)
            .finish_non_exhaustive()
    }
}

#[allow(
    unsafe_code,
    reason = "the C callback reconstructs the context pointer DisplayLink gave it"
)]
extern "C" fn on_vsync(
    _link: DisplayLinkRef,
    _now: *const c_void,
    _output_time: *const c_void,
    _flags_in: u64,
    _flags_out: *mut u64,
    context: *mut c_void,
) -> Return {
    // SAFETY: `context` is the `*mut Wake` handed to
    // `CVDisplayLinkSetOutputCallback` in `DisplayLink::new`. It is owned by
    // the `DisplayLink`, which stops this callback before it frees it, so the
    // pointer is valid for the whole time the callback can run, and this is
    // the only thread that dereferences it while the link is started.
    let wake = unsafe { &*context.cast::<Wake>() };
    wake();
    SUCCESS
}

impl DisplayLink {
    #[allow(
        unsafe_code,
        reason = "creating and configuring a CVDisplayLink is three C calls"
    )]
    pub(crate) fn new(display: DisplayId, wake: impl Fn() + Send + 'static) -> Option<Self> {
        let mut link: DisplayLinkRef = std::ptr::null_mut();
        // SAFETY: `link` is a live out-parameter for the whole call, and
        // CoreVideo writes a retained link into it only on success.
        let created =
            unsafe { core_video::CVDisplayLinkCreateWithCGDisplay(display, &raw mut link) };
        if created != SUCCESS || link.is_null() {
            return None;
        }

        let wake: *mut Wake = Box::into_raw(Box::new(Box::new(wake) as Wake));
        // SAFETY: `link` was just created, and `wake` is a live allocation
        // this struct owns and outlives every call the link can make: `Drop`
        // stops the link before it frees it.
        let armed =
            unsafe { core_video::CVDisplayLinkSetOutputCallback(link, on_vsync, wake.cast()) };
        if armed != SUCCESS {
            // SAFETY: `link` is a live link this call has sole ownership of,
            // and it was never started, so no callback can be running.
            unsafe { core_video::CVDisplayLinkRelease(link) };
            // SAFETY: `wake` came from `Box::into_raw` above and the link
            // that could have read it is released.
            drop(unsafe { Box::from_raw(wake) });
            return None;
        }

        Some(Self {
            link,
            wake,
            running: false,
        })
    }

    #[allow(
        unsafe_code,
        reason = "starting and stopping a CVDisplayLink are one C call each"
    )]
    pub(crate) fn set_running(&mut self, running: bool) {
        if running == self.running {
            return;
        }
        // SAFETY: `self.link` is live for this struct's whole life, and both
        // calls are the documented way to drive it. `CVDisplayLinkStop`
        // returns only once the callback is no longer running.
        let changed = unsafe {
            if running {
                core_video::CVDisplayLinkStart(self.link)
            } else {
                core_video::CVDisplayLinkStop(self.link)
            }
        };
        self.running = running && changed == SUCCESS;
    }
}

impl Drop for DisplayLink {
    #[allow(
        unsafe_code,
        reason = "releasing the link and its context, in that order"
    )]
    fn drop(&mut self) {
        self.set_running(false);
        // SAFETY: the link is stopped, so no callback is running or can
        // start, and this is the only owner of both allocations. The link
        // goes first: it is what could still reach the context.
        unsafe {
            core_video::CVDisplayLinkRelease(self.link);
            drop(Box::from_raw(self.wake));
        }
    }
}

const UNREPORTED_REFRESH_PERIOD: Duration = Duration::from_micros(16_667);

pub(crate) fn refresh_period(millihertz: Option<u32>) -> Duration {
    millihertz
        .filter(|&millihertz| millihertz > 0)
        .map_or(UNREPORTED_REFRESH_PERIOD, |millihertz| {
            Duration::from_secs_f64(1000.0 / f64::from(millihertz))
        })
}

#[derive(Debug, Default)]
pub(crate) struct TimerVsync {
    due: Option<Instant>,
}

impl TimerVsync {
    pub(crate) fn take_due(&mut self, now: Instant) -> bool {
        if self.due.is_some_and(|due| now >= due) {
            self.due = None;
            return true;
        }
        false
    }

    pub(crate) fn arm(&mut self, owed: bool, now: Instant, period: Duration) -> Option<Instant> {
        if !owed {
            self.due = None;
            return None;
        }
        Some(*self.due.get_or_insert(now + period))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_timer_vsync_comes_due_once_a_period_while_a_frame_is_owed() {
        let period = Duration::from_millis(16);
        let start = Instant::now();
        let mut vsync = TimerVsync::default();
        assert!(
            !vsync.take_due(start),
            "nothing is armed before a frame is owed"
        );
        assert_eq!(vsync.arm(true, start, period), Some(start + period));
        assert_eq!(
            vsync.arm(true, start + period / 2, period),
            Some(start + period),
            "a turn before the vsync keeps its time"
        );
        assert!(!vsync.take_due(start + period / 2));
        assert!(vsync.take_due(start + period));
        assert!(!vsync.take_due(start + period), "and it comes due once");
        assert_eq!(
            vsync.arm(true, start + period, period),
            Some(start + 2 * period)
        );
    }

    #[test]
    fn a_timer_vsync_stops_once_no_frame_is_owed() {
        let period = Duration::from_millis(16);
        let start = Instant::now();
        let mut vsync = TimerVsync::default();
        let _ = vsync.arm(true, start, period);
        assert_eq!(vsync.arm(false, start, period), None);
        assert!(!vsync.take_due(start + 2 * period));
    }

    #[test]
    fn the_refresh_period_is_the_monitors_or_sixty_hertz() {
        assert_eq!(
            refresh_period(Some(120_000)),
            Duration::from_secs_f64(1.0 / 120.0)
        );
        assert_eq!(refresh_period(None), UNREPORTED_REFRESH_PERIOD);
        assert_eq!(refresh_period(Some(0)), UNREPORTED_REFRESH_PERIOD);
    }
}
