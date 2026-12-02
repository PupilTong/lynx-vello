// Cards that were read against their own source and upstream's test, and whose
// rendering is wrong, or cannot be judged from a frame, in the way the reason
// names. No golden belongs to any of them; see `web_core_e2e.rs`.
//
// A reason starting `awaiting a ruling` is a card where native Lynx and
// web-core disagree and nobody has said which this engine follows.
//
// Moving one into `verified.rs` is the whole job this suite exists for: read
// what the case tests, decide whether this engine answers it correctly, and
// only then accept the picture.

pending! {
    "api-devtool-event" =>
        "IGNORED for now (user, 2026-10-23), the JS API is not being built yet: the card shows `ready` once it has a listener on `lynx.getDevtool()`, then the host's `sendDevtoolEvent` payload; it shows `waiting` because `lynx.getDevtool` does not exist (the background thread throws `TypeError: not a function`), and a view has no devtool-event call for a host to make",
    "api-lynx-performance" =>
        "IGNORED for now (user, 2026-10-23), the JS API is not being built yet: the box turns green once `lynx.performance.addTimingListener` has seen `__lynx_timing_actual_fmp` and a flagged update; `lynx.performance` is undefined on the background thread, so it stays pink. Upstream also reads the keys of the host's `timing` event, which the view does not report",
    "api-updateData-callback" =>
        "IGNORED for now (user, 2026-10-23), the JS API is not being built yet: two things stand in the way: the suite never calls `update_data`, and this engine's host API has no completion callback at all — `LynxView::update_data(data, processor_name)` reports no completion, where web-core takes a third callback argument. Upstream asserts only the console line it produces",
    "config-mode-dev-with-all-in-one" =>
        "kept pending until the background thread has a `WebSocket` (user, 2026-12-01), and the taps do nothing: upstream's two taps turn the box green and then pink again, and here it stays pink. The development build runs its hot-update client before the card's own module, and that client calls `new WebSocket(url)` as it is evaluated. The background thread has no `WebSocket` and throws `ReferenceError: 'WebSocket' is not defined`, so the card's module never runs there. web-core's background thread is a browser Worker, which has the constructor; a build for native gets it from `@lynx-js/websocket`, and the plugin adds that to no web build. With only that call replaced in the built bundle, the two taps gave green and then pink, with no error",
}
