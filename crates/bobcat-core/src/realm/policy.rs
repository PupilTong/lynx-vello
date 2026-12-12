//! What a failure in a realm is reported as: one table per realm kind, read by
//! where the failure happened.
//!
//! Every failure the engine reports while it drives a realm is looked up here,
//! and nowhere else decides it. A table is a pure function from a [`Scene`]
//! to a [`Row`].
//!
//! Two rows are not scenes, so nothing that takes a [`Scene`] can produce
//! them. The Panic row is reported behind the lifetime's panic latch, also by
//! the thread-level reports an owner's own task cannot make. The Disposal row
//! is the MTS table's alone; disposal runs after the view has ended, so the
//! row does not end it.
//!
//! The Open failures `load_entry` meets are not reported through [`report`]:
//! each is already a `LynxViewError`, handed to `StartupFailed` as it is.
//!
//! [`Scene::ShadowRealm`] also covers a rejection the realm itself left
//! beside its children, because a child's timer or module load can run the
//! parent's code outside any entry of the parent's own.
//!
//! The epilogue reports the rejection of a realm's root module on the MTS
//! alone, as Open, because the two root modules are different code. The MTS
//! boot module is the engine's: it catches what the entry's evaluation
//! throws, and the runtime's `processData` and render hooks catch what those
//! throw, so what rejects it is the engine's own startup. A worker's root
//! module is the module at its URL, and only the host holds that load's
//! promise, so the checkpoint that ends the entry the load settled in reports
//! the rejection under that entry's row. In the MTS table Boot is the app's
//! startup code throwing; in the worker table Boot is what the boot job's own
//! load of the root module returned, and a fetched script's failure is
//! Module. In both, Open is something the engine could not make ready.
//!
//! A listed stylesheet has no row of its own. It is settled by the first
//! `__FlushElementTree`: boot's own, whose failure rejects boot and is
//! Open, or one app code called first, whose failure is reported under the
//! row of the entry that call ran in and is then thrown again by boot's own
//! flush.

use std::any::Any;
use std::rc::Rc;
use std::sync::Arc;

use super::owner::{self, RealmOwner};
use crate::background::WorkerPayload;
use crate::script::ScriptError;
use crate::threads::{panic_message, platform_script_error};
use crate::view::EngineEvent;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Scene {
    Open,
    Boot,
    Module,
    Future,
    Timer,
    Listener,
    Frame,
    HostCall,
    Collect,
    Connection,
    ShadowRealm,
    #[cfg(feature = "devtools")]
    Devtools,
}

pub(crate) struct Row<E> {
    pub(crate) event: fn(ScriptError) -> E,
    pub(crate) ends: bool,
    pub(crate) context: Option<&'static str>,
}

impl<E> Row<E> {
    pub(crate) fn event_for(&self, error: ScriptError) -> E {
        (self.event)(match self.context {
            Some(context) => context_of(context, error),
            None => error,
        })
    }

    pub(crate) fn event_for_panic(&self, payload: &(dyn Any + Send)) -> E {
        self.event_for(platform_script_error(panic_message(payload).to_owned()))
    }
}

pub(crate) fn report<O: RealmOwner>(owner: &Rc<O>, scene: Scene, error: ScriptError) {
    #[cfg(feature = "devtools")]
    if let Some(console) = owner.console()
        && console.is_on()
    {
        console.exception(&error);
    }
    let row = O::row(scene);
    let event = row.event_for(error);
    if row.ends {
        owner::terminal(owner, event);
    } else {
        owner.send(event);
    }
}

pub(crate) fn main_thread(scene: Scene) -> Row<EngineEvent> {
    let (event, ends, context): (fn(ScriptError) -> EngineEvent, _, _) = match scene {
        Scene::Open => (|error| EngineEvent::StartupFailed(error.into()), true, None),
        Scene::Boot | Scene::Frame | Scene::HostCall | Scene::Collect => {
            (EngineEvent::ScriptRunError, false, None)
        }
        Scene::ShadowRealm => (EngineEvent::ScriptRunError, false, Some("in a ShadowRealm")),
        Scene::Connection => (
            EngineEvent::ScriptRunError,
            false,
            Some("delivering a network event"),
        ),
        #[cfg(feature = "devtools")]
        Scene::Devtools => (
            EngineEvent::ScriptRunError,
            false,
            Some("in a devtools request"),
        ),
        Scene::Module => (
            EngineEvent::ScriptRunError,
            false,
            Some("loading an imported module"),
        ),
        Scene::Future => (
            EngineEvent::ScriptRunError,
            false,
            Some("settling a future"),
        ),
        Scene::Timer => (EngineEvent::TimerFailed, false, None),
        Scene::Listener => (EngineEvent::ListenerFailed, false, None),
    };
    Row {
        event,
        ends,
        context,
    }
}

pub(crate) fn main_thread_disposal() -> Row<EngineEvent> {
    Row {
        event: EngineEvent::ListenerFailed,
        ends: false,
        context: None,
    }
}

pub(crate) fn main_thread_panic() -> Row<EngineEvent> {
    Row {
        event: EngineEvent::from_panic,
        ends: true,
        context: Some("the Lynx main thread panicked"),
    }
}

pub(crate) fn observer_panic() -> Row<EngineEvent> {
    Row {
        event: EngineEvent::from_panic,
        ends: true,
        context: Some("the observer thread panicked"),
    }
}

pub(crate) fn worker(scene: Scene) -> Row<WorkerPayload> {
    let context = match scene {
        Scene::Open => {
            return Row {
                event: WorkerPayload::Failed,
                ends: true,
                context: None,
            };
        }
        Scene::Boot => "running the worker's script",
        Scene::Module => "loading a worker module",
        Scene::Future => "settling a worker's future",
        Scene::Timer => "running a worker's timer callback",
        Scene::Listener => "delivering a message to a worker",
        Scene::Frame => "running animation callbacks",
        Scene::HostCall => "running a native module callback",
        Scene::Collect => "collecting garbage",
        Scene::Connection => "delivering a network event to a worker",
        Scene::ShadowRealm => "running a ShadowRealm job",
        #[cfg(feature = "devtools")]
        Scene::Devtools => "in a devtools request",
    };
    Row {
        event: WorkerPayload::Errored,
        ends: false,
        context: Some(context),
    }
}

pub(crate) fn worker_panic() -> Row<WorkerPayload> {
    Row {
        event: WorkerPayload::Failed,
        ends: true,
        context: Some("the worker thread panicked"),
    }
}

pub(crate) fn context_of(context: &str, mut error: ScriptError) -> ScriptError {
    error.message = Arc::from(format!("{context}: {}", error.message));
    error
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::LynxViewError;

    const MESSAGE: &str = "the script threw";

    fn error() -> ScriptError {
        platform_script_error(MESSAGE.to_owned())
    }

    type Expected<E> = (
        &'static str,
        Row<E>,
        fn(&E) -> bool,
        bool,
        Option<&'static str>,
    );

    fn main_thread_rows() -> [Expected<EngineEvent>; 13] {
        let startup_failed: fn(&EngineEvent) -> bool =
            |event| matches!(event, EngineEvent::StartupFailed(LynxViewError::Script(_)));
        let script_run_error: fn(&EngineEvent) -> bool =
            |event| matches!(event, EngineEvent::ScriptRunError(_));
        let timer_failed: fn(&EngineEvent) -> bool =
            |event| matches!(event, EngineEvent::TimerFailed(_));
        let listener_failed: fn(&EngineEvent) -> bool =
            |event| matches!(event, EngineEvent::ListenerFailed(_));
        let panicked: fn(&EngineEvent) -> bool = |event| matches!(event, EngineEvent::Panicked(_));
        [
            ("Open", main_thread(Scene::Open), startup_failed, true, None),
            (
                "Boot",
                main_thread(Scene::Boot),
                script_run_error,
                false,
                None,
            ),
            (
                "Module",
                main_thread(Scene::Module),
                script_run_error,
                false,
                Some("loading an imported module"),
            ),
            (
                "Future",
                main_thread(Scene::Future),
                script_run_error,
                false,
                Some("settling a future"),
            ),
            (
                "Timer",
                main_thread(Scene::Timer),
                timer_failed,
                false,
                None,
            ),
            (
                "Listener",
                main_thread(Scene::Listener),
                listener_failed,
                false,
                None,
            ),
            (
                "Frame",
                main_thread(Scene::Frame),
                script_run_error,
                false,
                None,
            ),
            (
                "HostCall",
                main_thread(Scene::HostCall),
                script_run_error,
                false,
                None,
            ),
            (
                "Collect",
                main_thread(Scene::Collect),
                script_run_error,
                false,
                None,
            ),
            (
                "Connection",
                main_thread(Scene::Connection),
                script_run_error,
                false,
                Some("delivering a network event"),
            ),
            (
                "ShadowRealm",
                main_thread(Scene::ShadowRealm),
                script_run_error,
                false,
                Some("in a ShadowRealm"),
            ),
            (
                "Disposal",
                main_thread_disposal(),
                listener_failed,
                false,
                None,
            ),
            (
                "Panic",
                main_thread_panic(),
                panicked,
                true,
                Some("the Lynx main thread panicked"),
            ),
        ]
    }

    fn worker_rows() -> [Expected<WorkerPayload>; 12] {
        let failed: fn(&WorkerPayload) -> bool = |event| matches!(event, WorkerPayload::Failed(_));
        let errored: fn(&WorkerPayload) -> bool =
            |event| matches!(event, WorkerPayload::Errored(_));
        [
            ("Open", worker(Scene::Open), failed, true, None),
            (
                "Boot",
                worker(Scene::Boot),
                errored,
                false,
                Some("running the worker's script"),
            ),
            (
                "Module",
                worker(Scene::Module),
                errored,
                false,
                Some("loading a worker module"),
            ),
            (
                "Future",
                worker(Scene::Future),
                errored,
                false,
                Some("settling a worker's future"),
            ),
            (
                "Timer",
                worker(Scene::Timer),
                errored,
                false,
                Some("running a worker's timer callback"),
            ),
            (
                "Listener",
                worker(Scene::Listener),
                errored,
                false,
                Some("delivering a message to a worker"),
            ),
            (
                "Frame",
                worker(Scene::Frame),
                errored,
                false,
                Some("running animation callbacks"),
            ),
            (
                "HostCall",
                worker(Scene::HostCall),
                errored,
                false,
                Some("running a native module callback"),
            ),
            (
                "Collect",
                worker(Scene::Collect),
                errored,
                false,
                Some("collecting garbage"),
            ),
            (
                "Connection",
                worker(Scene::Connection),
                errored,
                false,
                Some("delivering a network event to a worker"),
            ),
            (
                "ShadowRealm",
                worker(Scene::ShadowRealm),
                errored,
                false,
                Some("running a ShadowRealm job"),
            ),
            (
                "Panic",
                worker_panic(),
                failed,
                true,
                Some("the worker thread panicked"),
            ),
        ]
    }

    fn expected_message(context: Option<&str>) -> String {
        context.map_or_else(
            || MESSAGE.to_owned(),
            |context| format!("{context}: {MESSAGE}"),
        )
    }

    fn engine_event_message(event: &EngineEvent) -> String {
        match event {
            EngineEvent::StartupFailed(LynxViewError::Script(error))
            | EngineEvent::ScriptRunError(error)
            | EngineEvent::TimerFailed(error)
            | EngineEvent::ListenerFailed(error)
            | EngineEvent::Panicked(error) => error.message.to_string(),
            _ => panic!("no row reports {event:?}"),
        }
    }

    #[test]
    fn every_row_of_the_main_thread_table() {
        for (name, row, is, ends, context) in main_thread_rows() {
            let event = row.event_for(error());
            assert!(is(&event), "the {name} row reports {event:?}");
            assert_eq!(row.ends, ends, "whether the {name} row ends the view");
            assert_eq!(row.context, context, "the {name} row's context");
            assert_eq!(
                engine_event_message(&event),
                expected_message(context),
                "the {name} row's message"
            );
        }
    }

    #[test]
    fn a_main_thread_row_ends_the_view_exactly_when_its_event_is_fatal() {
        for (name, row, ..) in main_thread_rows() {
            assert_eq!(
                row.event_for(error()).is_fatal(),
                row.ends,
                "the {name} row's event is fatal exactly when the row ends the view"
            );
        }
    }

    #[test]
    fn every_row_of_the_worker_table() {
        for (name, row, is, ends, context) in worker_rows() {
            let event = row.event_for(error());
            assert!(is(&event), "the {name} row reports the payload it names");
            assert_eq!(row.ends, ends, "whether the {name} row ends the worker");
            assert_eq!(row.context, context, "the {name} row's context");
            let (WorkerPayload::Errored(error) | WorkerPayload::Failed(error)) = event else {
                panic!("the {name} row reports a failure");
            };
            assert_eq!(
                &*error.message,
                expected_message(context),
                "the {name} row's message"
            );
        }
    }

    #[cfg(feature = "devtools")]
    #[test]
    fn the_devtools_rows_report_without_ending_the_owner() {
        let row = main_thread(Scene::Devtools);
        let event = row.event_for(error());
        assert!(matches!(event, EngineEvent::ScriptRunError(_)), "{event:?}");
        assert!(!row.ends);
        assert_eq!(
            engine_event_message(&event),
            expected_message(Some("in a devtools request"))
        );
        let row = worker(Scene::Devtools);
        assert!(!row.ends);
        let WorkerPayload::Errored(error) = row.event_for(error()) else {
            panic!("a worker's devtools row is Errored");
        };
        assert_eq!(
            &*error.message,
            expected_message(Some("in a devtools request"))
        );
    }

    #[test]
    fn a_panic_is_worded_by_its_row() {
        let EngineEvent::Panicked(error) = main_thread_panic().event_for_panic(&"boom") else {
            panic!("a main-thread panic is Panicked");
        };
        assert_eq!(&*error.message, "the Lynx main thread panicked: boom");
        let WorkerPayload::Failed(error) = worker_panic().event_for_panic(&String::from("boom"))
        else {
            panic!("a worker panic is Failed");
        };
        assert_eq!(&*error.message, "the worker thread panicked: boom");
    }
}
