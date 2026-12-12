//! Driving a realm once it is open: the one driver a view's page on
//! `bobcat-main` and a worker on `bobcat-workers` both run.
//!
//! Each of the two owns one realm and drives it the same way, so the driver
//! is written once. [`RealmOwner`] is what each supplies; what only one role
//! has is a hook of it, run at a fixed place, and empty for a role that does
//! not need it. The order of the epilogue's steps is the contract, and
//! [`epilogue`] lists it.
//!
//! The job that opens a realm cannot go through [`enter`], because the realm
//! does not exist until that job stores it; it runs [`enter_now`] inline
//! once it has, for the realm's first epilogue.
//!
//! An entry's caller says whether the entry may hold its commit for the
//! painter's next frame post ([`enter_holding`]), and the hook before the
//! operation is told, with the runtime's checkpoint generation: a page holds
//! only when no script ran over the entry, and lays the document out ahead of
//! the operation only for an entry that cannot hold.
//!
//! Module requests and future settles wait for their answer in a task,
//! outside any job, and then enter the realm to hand it over. A realm's
//! `ShadowRealm` children have no entries of their own, because their code
//! runs inside the owner's, so the epilogue services them beside the realm.
//! A request for `lynx:<name>` never reaches the host: it is completed from
//! the bytecode the view's outbox carries.
//!
//! A root module that settled is marked booted in one call that carries
//! whether it was fulfilled: a page keeps the outcome and the report it owes
//! as one state, and with the outcome in a call of its own, a mark made before
//! it would leave that state with no report owed.
//!
//! Each report goes through a latch of its own on the lifetime, so one end
//! is one report and a panic after it is still reported. A panic that
//! unwinds an owner's own task or a whole engine thread is not reported
//! here: the `Rc` of the owner that task held is dropped with it, so the
//! report is the thread's, built from the same Panic row [`trapped`]
//! reports through.

use std::any::Any;
use std::cell::RefCell;
use std::future::Future;
use std::rc::Rc;

use quickjs_rust_bridge::ModuleBytecode;

use super::RealmCore;
use super::child::{ChildKey, ChildRealms};
use super::policy::{self, Row, Scene};
use crate::clock::ClockInstant;
use crate::esm::NATIVE_MODULE_ESM_PREFIX;
use crate::future::HostFuture;
use crate::jobs::{JobKind, JsThreadName};
use crate::lifetime::{EndOnUnwind, Lifetime, Settles, run_job};
use crate::link::{HostOutbox, SourceAnswer};
use crate::main::quickjs::{LoadedModule, ScriptRuntime, SharedRuntime};
use crate::resource::{LoadedSource, SourceRequest, unanswered_source};
use crate::script::ScriptError;
use crate::view::LynxViewError;

pub(crate) trait RealmOwner: Sized + 'static {
    type Realm: 'static;
    type Event;

    const THREAD: JsThreadName;

    fn lifetime(&self) -> &Lifetime;

    fn runtime(&self) -> &SharedRuntime;

    fn realm(&self) -> &RefCell<Option<Box<Self::Realm>>>;

    fn core(realm: &mut Self::Realm) -> &RealmCore;

    fn host(&self) -> &HostOutbox;

    fn send(&self, event: Self::Event);

    fn row(scene: Scene) -> Row<Self::Event>;

    fn panic_row() -> Row<Self::Event>;

    fn before_operation(&self, _realm: &mut Self::Realm, _js: &ScriptRuntime, _may_hold: bool) {}

    #[cfg(feature = "devtools")]
    fn console(&self) -> Option<&crate::devtools::runtime::ConsoleTap>;

    fn run_due_timers(realm: &mut Self::Realm, js: &mut ScriptRuntime) -> Vec<ScriptError>;

    fn after_timers(_owner: &Rc<Self>, _realm: &mut Self::Realm, _js: &ScriptRuntime) {}

    fn booted(&self) -> bool;

    fn mark_booted(&self, fulfilled: bool);

    const BOOT_REJECTION: Option<(Scene, Option<&'static str>)>;

    fn after_boot(&self) {}

    fn entry_name(&self, _realm: &Self::Realm) -> Option<String> {
        None
    }

    fn after_settles(_owner: &Rc<Self>, _realm: &mut Self::Realm, _js: &ScriptRuntime) {}

    fn next_deadline(realm: &mut Self::Realm) -> Option<ClockInstant> {
        Self::core(realm).timers.next_deadline()
    }

    fn on_end(&self) {}

    fn before_release(_owner: &Rc<Self>) -> impl Future<Output = ()> {
        std::future::ready(())
    }
}

pub(crate) fn spawn<O: RealmOwner>(owner: &Rc<O>, future: impl Future<Output = ()> + 'static) {
    let guard = EndOnUnwind::new(owner);
    owner.lifetime().spawn(async move {
        let _guard = guard;
        future.await;
    });
}

pub(crate) fn end<O: RealmOwner>(owner: &Rc<O>) {
    if owner.lifetime().end() {
        owner.on_end();
    }
}

pub(crate) fn terminal<O: RealmOwner>(owner: &Rc<O>, event: O::Event) {
    if owner.lifetime().report_terminal() {
        owner.send(event);
    }
    end(owner);
}

pub(crate) fn trapped<O: RealmOwner>(owner: &Rc<O>, payload: &(dyn Any + Send)) {
    if owner.lifetime().report_panic() {
        owner.send(O::panic_row().event_for_panic(payload));
    }
    end(owner);
}

pub(crate) fn enter<O, T, F>(
    owner: &Rc<O>,
    kind: JobKind,
    operation: F,
) -> impl Future<Output = Option<T>> + use<O, T, F>
where
    O: RealmOwner,
    T: 'static,
    F: FnOnce(&mut O::Realm, &mut ScriptRuntime) -> T + 'static,
{
    enter_holding(owner, kind, false, operation)
}

pub(crate) fn enter_holding<O, T, F>(
    owner: &Rc<O>,
    kind: JobKind,
    may_hold: bool,
    operation: F,
) -> impl Future<Output = Option<T>> + use<O, T, F>
where
    O: RealmOwner,
    T: 'static,
    F: FnOnce(&mut O::Realm, &mut ScriptRuntime) -> T + 'static,
{
    run_job(owner, kind, move |owner| {
        enter_entry(owner, may_hold, operation)
    })
}

pub(crate) fn queue<O, F>(owner: &Rc<O>, kind: JobKind, operation: F)
where
    O: RealmOwner,
    F: FnOnce(&mut O::Realm, &mut ScriptRuntime) + 'static,
{
    drop(enter(owner, kind, operation));
}

pub(crate) fn enter_now<O: RealmOwner, T>(
    owner: &Rc<O>,
    operation: impl FnOnce(&mut O::Realm, &mut ScriptRuntime) -> T,
) -> Option<T> {
    enter_entry(owner, false, operation)
}

fn enter_entry<O: RealmOwner, T>(
    owner: &Rc<O>,
    may_hold: bool,
    operation: impl FnOnce(&mut O::Realm, &mut ScriptRuntime) -> T,
) -> Option<T> {
    if owner.lifetime().ended() {
        return None;
    }
    let mut js = owner.runtime().borrow_mut();
    let Ok(js) = js.as_mut() else {
        return None;
    };
    let mut realm = owner.realm().borrow_mut();
    let realm = realm.as_deref_mut()?;
    owner.before_operation(realm, js, may_hold);
    let value = operation(realm, js);
    epilogue(owner, realm, js);
    Some(value)
}

fn epilogue<O: RealmOwner>(owner: &Rc<O>, realm: &mut O::Realm, js: &mut ScriptRuntime) {
    let lifetime = owner.lifetime();
    if lifetime.ended() {
        return;
    }
    #[cfg(test)]
    lifetime.count_epilogue();
    for error in O::run_due_timers(realm, js) {
        policy::report(owner, Scene::Timer, error);
    }
    if lifetime.ended() {
        return;
    }
    O::core(realm).settle_drawn_canvases();
    O::after_timers(owner, realm, js);
    if lifetime.ended() {
        return;
    }
    if !owner.booted() {
        match O::core(realm).engine.module_finished() {
            Ok(false) => {}
            Ok(true) => owner.mark_booted(true),
            Err(error) => {
                owner.mark_booted(false);
                if let Some((scene, context)) = O::BOOT_REJECTION {
                    let error = match context {
                        Some(context) => policy::context_of(context, error),
                        None => error,
                    };
                    policy::report(owner, scene, error);
                }
            }
        }
    }
    if lifetime.ended() {
        return;
    }
    owner.after_boot();
    while let Some(url) = O::core(realm).engine.take_module_request() {
        if owner.entry_name(realm).is_some_and(|entry| entry == url) {
            continue;
        }
        if url.starts_with(NATIVE_MODULE_ESM_PREFIX) {
            let module = owner.host().native_esms().get(&url).cloned();
            spawn(owner, load_native_esm(Rc::clone(owner), url, module));
            continue;
        }
        let answer = owner.host().request(SourceRequest::Module(url.clone()));
        spawn(owner, load_module(Rc::clone(owner), url, answer));
    }
    let children = Rc::clone(&O::core(realm).children);
    for (child, url) in children.take_module_requests() {
        if url.starts_with(NATIVE_MODULE_ESM_PREFIX) {
            let refused = Err(format!(
                "module '{url}': a native module's ES module loads only in a worker realm, \
                 not in a ShadowRealm"
            ));
            spawn(
                owner,
                complete_child_module(Rc::clone(owner), child, url, refused),
            );
            continue;
        }
        let answer = owner.host().request(SourceRequest::Module(url.clone()));
        spawn(
            owner,
            load_child_module(Rc::clone(owner), child, url, answer),
        );
    }
    for (id, future) in O::core(realm).futures.take_settle_requests() {
        spawn(owner, settle_future(Rc::clone(owner), id, future));
    }
    for (child, id, future) in children.take_settle_requests() {
        spawn(
            owner,
            settle_child_future(Rc::clone(owner), child, id, future),
        );
    }
    report_shadow_realm_rejections(owner, realm, js, &children);
    if lifetime.ended() {
        return;
    }
    O::after_settles(owner, realm, js);
    children.release_unneeded();
    let deadline = match (O::next_deadline(realm), children.next_deadline()) {
        (Some(own), Some(child)) => Some(own.min(child)),
        (own, child) => own.or(child),
    };
    lifetime.arm_deadline(deadline);
    lifetime.record_checkpoint(js.checkpoint_generation());
}

fn report_shadow_realm_rejections<O: RealmOwner>(
    owner: &Rc<O>,
    realm: &mut O::Realm,
    js: &mut ScriptRuntime,
    children: &ChildRealms,
) {
    if children.is_empty() {
        return;
    }
    for error in children.take_unhandled_rejections(js) {
        policy::report(owner, Scene::ShadowRealm, error);
    }
    match O::core(realm).engine.take_unhandled_rejection(js) {
        Ok(executed) if executed > 0 => js.mark_checkpoint(),
        Ok(_) => {}
        Err(error) => policy::report(owner, Scene::ShadowRealm, error),
    }
}

async fn load_module<O: RealmOwner>(owner: Rc<O>, url: String, answer: SourceAnswer) {
    let loaded = await_source(answer)
        .await
        .map_err(|error| error.to_string())
        .and_then(|answer| module_answer(&url, answer))
        .map_err(|reason| format!("module '{url}': {reason}"));
    let completing = Rc::clone(&owner);
    enter(&owner, JobKind::Module, move |realm, js| {
        let loaded = loaded
            .as_ref()
            .map(|(response, module)| (response.as_str(), module.body()))
            .map_err(String::as_str);
        if let Err(error) = O::core(realm).engine.complete_module(js, &url, loaded) {
            policy::report(&completing, Scene::Module, error);
        }
    })
    .await;
}

async fn load_native_esm<O: RealmOwner>(owner: Rc<O>, url: String, module: Option<ModuleBytecode>) {
    let completing = Rc::clone(&owner);
    enter(&owner, JobKind::Module, move |realm, js| {
        let engine = &O::core(realm).engine;
        let completed = if let Some(module) = &module {
            engine.complete_module_bytecode(js, &url, module)
        } else {
            let name = &url[NATIVE_MODULE_ESM_PREFIX.len()..];
            engine.complete_module(
                js,
                &url,
                Err(&format!(
                    "module '{url}': this view has no native module `{name}` that supplies an \
                     ES module"
                )),
            )
        };
        if let Err(error) = completed {
            policy::report(&completing, Scene::Module, error);
        }
    })
    .await;
}

async fn load_child_module<O: RealmOwner>(
    owner: Rc<O>,
    child: ChildKey,
    url: String,
    answer: SourceAnswer,
) {
    let loaded = await_source(answer)
        .await
        .map_err(|error| error.to_string())
        .and_then(|answer| module_answer(&url, answer))
        .map_err(|reason| format!("module '{url}': {reason}"));
    complete_child_module(owner, child, url, loaded).await;
}

async fn complete_child_module<O: RealmOwner>(
    owner: Rc<O>,
    child: ChildKey,
    url: String,
    loaded: Result<(String, LoadedModule), String>,
) {
    let completing = Rc::clone(&owner);
    enter(&owner, JobKind::Module, move |realm, js| {
        let loaded = loaded
            .as_ref()
            .map(|(response, module)| (response.as_str(), module.body()))
            .map_err(String::as_str);
        let children = Rc::clone(&O::core(realm).children);
        if let Some(Err(error)) = children.complete_module(js, child, &url, loaded) {
            policy::report(&completing, Scene::Module, error);
        }
    })
    .await;
}

async fn settle_child_future<O: RealmOwner>(
    owner: Rc<O>,
    child: ChildKey,
    id: u32,
    future: HostFuture,
) {
    let outcome = future.await;
    let settling = Rc::clone(&owner);
    enter(&owner, JobKind::Future, move |realm, js| {
        let children = Rc::clone(&O::core(realm).children);
        if let Some(Err(error)) = children.deliver_future(js, child, id, outcome) {
            policy::report(&settling, Scene::Future, error);
        }
    })
    .await;
}

async fn settle_future<O: RealmOwner>(owner: Rc<O>, id: u32, future: HostFuture) {
    let outcome = future.await;
    let settling = Rc::clone(&owner);
    enter(&owner, JobKind::Future, move |realm, js| {
        let core = O::core(realm);
        let delivered = crate::future::deliver(&core.engine, &core.futures, js, id, outcome);
        if let Err(error) = delivered {
            policy::report(&settling, Scene::Future, error);
        }
    })
    .await;
}

pub(crate) async fn await_source(answer: SourceAnswer) -> Result<LoadedSource, LynxViewError> {
    answer
        .await
        .unwrap_or_else(|_| Err(unanswered_source().into()))
}

pub(crate) fn module_answer(
    requested: &str,
    answer: LoadedSource,
) -> Result<(String, LoadedModule), String> {
    let kind = match answer {
        LoadedSource::Module { source, url } => return Ok((url, LoadedModule::Text(source))),
        LoadedSource::ModuleBytecode { module, url } => {
            return Ok((url, LoadedModule::Bytecode(module)));
        }
        LoadedSource::StyleSheet(_) => "stylesheet",
        LoadedSource::Font(_) => "font",
        LoadedSource::Fetched(_) => "plain fetch",
    };
    Err(format!("the fetcher returned a {kind} for {requested}"))
}

pub(crate) fn after_end<O, T, F>(
    owner: &Rc<O>,
    operation: F,
) -> impl Future<Output = Option<T>> + use<O, T, F>
where
    O: RealmOwner,
    T: 'static,
    F: FnOnce(&mut Option<Box<O::Realm>>, &mut ScriptRuntime) -> T + 'static,
{
    run_job(owner, JobKind::Release, move |owner| {
        let mut js = owner.runtime().borrow_mut();
        let Ok(js) = js.as_mut() else {
            return None;
        };
        Some(operation(&mut owner.realm().borrow_mut(), js))
    })
}

pub(crate) async fn run_owner<O: RealmOwner>(owner: &Rc<O>) {
    owner
        .lifetime()
        .serve(&mut |payload| trapped(owner, payload.as_ref()))
        .await;
    end(owner);
    owner
        .lifetime()
        .reap(&mut |payload| trapped(owner, payload.as_ref()))
        .await;
    O::before_release(owner).await;
    after_end(owner, |realm, _| *realm = None).await;
}

impl<O: RealmOwner> Settles for O {
    fn lifetime(&self) -> &Lifetime {
        RealmOwner::lifetime(self)
    }

    const THREAD: JsThreadName = <Self as RealmOwner>::THREAD;

    fn outbox(&self) -> &HostOutbox {
        RealmOwner::host(self)
    }

    fn settle(owner: &Rc<Self>, kind: JobKind) -> impl Future<Output = Option<()>> {
        enter(owner, kind, |_, _| ())
    }

    fn end(owner: &Rc<Self>) {
        end(owner);
    }

    fn trapped(owner: &Rc<Self>, payload: &(dyn Any + Send)) {
        trapped(owner, payload);
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::oneshot;

    use super::*;
    use crate::resource::{FetchOutcome, ResourceErrorKind, StyleSheetSource};
    use crate::test_support::block_on;

    const REQUESTED: &str = "app:///dep.js";

    #[test]
    fn a_script_answer_is_its_response_url_and_its_source() {
        let answered = module_answer(
            REQUESTED,
            LoadedSource::Module {
                source: "export {};".into(),
                url: "app:///redirected.js".to_owned(),
            },
        );
        let Ok((url, source)) = answered else {
            panic!("a script answer is read as one: {answered:?}");
        };
        assert_eq!(url, "app:///redirected.js");
        assert_eq!(source, LoadedModule::Text("export {};".into()));
        let runtime = quickjs_rust_bridge::Runtime::new().unwrap();
        let compiler = runtime.create_context().unwrap();
        let module =
            ModuleBytecode::compile(&compiler, "app:///compiled.js", "export {};").unwrap();
        let answered = module_answer(
            REQUESTED,
            LoadedSource::ModuleBytecode {
                module: module.clone(),
                url: "app:///compiled.js".to_owned(),
            },
        );
        assert_eq!(
            answered,
            Ok((
                "app:///compiled.js".to_owned(),
                LoadedModule::Bytecode(module)
            ))
        );
    }

    #[test]
    fn an_answer_of_another_kind_is_refused_naming_the_request_and_the_kind() {
        for (answer, kind) in [
            (
                LoadedSource::StyleSheet(StyleSheetSource::Text(String::new())),
                "stylesheet",
            ),
            (
                LoadedSource::Font(terminus::link::FontBlob::from_static(b"not a font")),
                "font",
            ),
            (
                LoadedSource::Fetched(FetchOutcome::default()),
                "plain fetch",
            ),
        ] {
            let answered = module_answer(REQUESTED, answer);
            assert_eq!(
                answered,
                Err(format!("the fetcher returned a {kind} for {REQUESTED}"))
            );
        }
    }

    #[test]
    fn an_answer_that_never_comes_is_an_unanswered_source() {
        let (completion, answer) = oneshot::channel();
        drop(completion);
        let answered = block_on(await_source(answer));
        let Err(LynxViewError::Resource(error)) = answered else {
            panic!("a dropped completion is a failed load: {answered:?}");
        };
        assert!(matches!(error.kind, ResourceErrorKind::Unavailable));
        assert_eq!(error.message, unanswered_source().message);
    }
}
