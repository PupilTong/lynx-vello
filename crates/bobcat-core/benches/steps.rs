//! The step setup the update cases of every suite share: a booted realm whose
//! module-level function `step` is armed with `setTimeout(step, 0)`, after one
//! empty timer has resolved the `__BobcatRunTimer` export as a running view
//! has. A case times `ScriptHarness::run_due_timers`, so no step compiles or
//! links a module inside the timed region.

use bobcat_core::bench_support::ScriptHarness;

pub(crate) fn harness_with_step(source: &str, step_module: &str) -> ScriptHarness {
    let mut harness = ScriptHarness::new();
    harness.boot(source);
    harness.evaluate("setTimeout(() => {}, 0);");
    harness.run_due_timers();
    harness.evaluate(&format!("{step_module}\nsetTimeout(step, 0);\n"));
    harness
}
