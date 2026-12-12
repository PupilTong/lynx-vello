//! A page's boot report: whether `ScriptFinished` is still owed, as one state.
//!
//! `ScriptFinished` says that the MTS boot module was fulfilled and that a
//! frame is published, and it follows that frame. The two facts arrive in
//! either order: a view a painter had bound by boot's own epilogue has both
//! there, while an unbound view's boot is fulfilled long before its first
//! frame goes out. Two flags (settled, owed) admitted a report owed by a boot
//! that had not settled; one state of three admits only what can happen.
//!
//! | state     | event                   | next      | action           |
//! |-----------|-------------------------|-----------|------------------|
//! | `Running` | `fulfilled`             | `Owed`    |                  |
//! | `Running` | `settled`               | `Done`    |                  |
//! | `Running` | `epilogue(_)`           | `Running` |                  |
//! | `Owed`    | `settled`               | `Owed`    |                  |
//! | `Owed`    | `epilogue(false)`       | `Owed`    |                  |
//! | `Owed`    | `epilogue(true)`        | `Done`    | `ReportFinished` |
//! | `Owed`    | `fulfilled` (illegal)   | `Owed`    |                  |
//! | `Done`    | `epilogue(_)`           | `Done`    |                  |
//! | `Done`    | `fulfilled` (illegal)   | `Done`    |                  |
//! | `Done`    | `settled` (illegal)     | `Done`    |                  |
//!
//! The realm driver's epilogue delivers the boot module's outcome only while
//! `booted` is false: `fulfilled` and then `settled` for a module that
//! finished, `settled` alone for one that rejected. So `settled` from `Owed`
//! is the fulfilled module's own, and the rows marked illegal are never
//! delivered; they leave the state as it is, so no event can make a second
//! report. `Done` is final: a report is made at most once, and a rejected boot
//! never makes one. The view's end is not an event: an owner that has ended
//! runs no epilogue, so a report still owed then is never made.
//!
//! `epilogue` asks whether a frame is published only while a report is owed,
//! because the question reads the view's publication watch.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub(super) enum BootReport {
    Running,
    Owed,
    Done,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub(super) enum BootAction {
    None,
    ReportFinished,
}

impl BootReport {
    pub(super) const fn booted(self) -> bool {
        !matches!(self, Self::Running)
    }

    pub(super) const fn fulfilled(self) -> Self {
        match self {
            Self::Running => Self::Owed,
            Self::Owed | Self::Done => self,
        }
    }

    pub(super) const fn settled(self) -> Self {
        match self {
            Self::Running => Self::Done,
            Self::Owed | Self::Done => self,
        }
    }

    pub(super) fn epilogue(self, published: impl FnOnce() -> bool) -> (Self, BootAction) {
        match self {
            Self::Owed if published() => (Self::Done, BootAction::ReportFinished),
            Self::Running | Self::Owed | Self::Done => (self, BootAction::None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{BootAction, BootReport};

    const STATES: [BootReport; 3] = [BootReport::Running, BootReport::Owed, BootReport::Done];

    #[test]
    fn a_fulfilled_boot_owes_its_report_until_a_frame_is_published() {
        let owed = BootReport::Running.fulfilled().settled();
        assert_eq!(owed, BootReport::Owed);
        assert!(owed.booted());
        assert_eq!(
            owed.epilogue(|| false),
            (BootReport::Owed, BootAction::None)
        );
        assert_eq!(
            owed.epilogue(|| true),
            (BootReport::Done, BootAction::ReportFinished)
        );
    }

    #[test]
    fn a_rejected_boot_never_reports() {
        let rejected = BootReport::Running.settled();
        assert_eq!(rejected, BootReport::Done);
        assert!(rejected.booted());
        assert_eq!(
            rejected.epilogue(|| true),
            (BootReport::Done, BootAction::None)
        );
    }

    #[test]
    fn a_running_boot_reports_nothing_and_reads_no_frame() {
        assert!(!BootReport::Running.booted());
        assert_eq!(
            BootReport::Running.epilogue(|| unreachable!("nothing is owed")),
            (BootReport::Running, BootAction::None)
        );
    }

    #[test]
    fn the_done_state_reads_no_frame() {
        assert_eq!(
            BootReport::Done.epilogue(|| unreachable!("nothing is owed")),
            (BootReport::Done, BootAction::None)
        );
    }

    #[test]
    fn the_illegal_events_change_nothing() {
        assert_eq!(BootReport::Owed.fulfilled(), BootReport::Owed);
        assert_eq!(BootReport::Done.fulfilled(), BootReport::Done);
        assert_eq!(BootReport::Done.settled(), BootReport::Done);
    }

    #[test]
    fn every_state_reports_at_most_once_whatever_the_events() {
        let events: [fn(BootReport) -> (BootReport, BootAction); 4] = [
            |state| (state.fulfilled(), BootAction::None),
            |state| (state.settled(), BootAction::None),
            |state| state.epilogue(|| false),
            |state| state.epilogue(|| true),
        ];
        for start in STATES {
            for first in events {
                for second in events {
                    for third in events {
                        let mut state = start;
                        let mut reports = 0;
                        for event in [first, second, third] {
                            let (next, action) = event(state);
                            reports += usize::from(action == BootAction::ReportFinished);
                            assert!(
                                !state.booted() || next.booted(),
                                "a booted page stays booted"
                            );
                            state = next;
                        }
                        assert!(reports <= 1, "{start:?} reported {reports} times");
                        if start == BootReport::Done {
                            assert_eq!(reports, 0, "Done is final");
                        }
                    }
                }
            }
        }
    }
}
