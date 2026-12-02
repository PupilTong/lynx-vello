// The compiled BTS module ABI: the factory ABI a bundle body defines modules
// through, and the one load every bundle path goes through.
//
// There is no table and no boot-time import here any more: `requireModule`,
// `loadScript` and `loadScriptInit` each build the URL their path names and
// load it synchronously, as `__LoadLepusChunk` does on MTS. What is stood in
// for is that one pair of host members, as in module.test.ts: the mock
// resolves with Node's own `URL`, refusing what the engine's normalizer
// refuses, and answers a body `PageSource` registered as the `"module"` it is
// — a namespace object — and a file nothing wrote into a bundle as the
// `"commonjs"` wrapper `new Function` builds. `requireModuleAsync` adds
// `requestModule`, whose future a test delivers with `deliver`. The real
// boundary, where the engine itself compiles and evaluates the module and the
// host lends it a requested source, runs in
// crates/bobcat-core/src/background/tests.rs.

import { beforeEach, describe, expect, it, rstest } from "@rstest/core";
import * as sectionUrl from "../src/section-url.ts";
rstest.mockRequire("bobcat:section-url", () => sectionUrl);
import * as future from "../src/future.ts";
rstest.mockRequire("bobcat:future", () => future);
import { createLynxModules, type RequireModuleCallback } from "../src/lynx-modules.ts";

// Only the functions this returns read the tables below, and they run when
// `lynx-modules.ts` calls them: the factory is hoisted above this file's
// bindings.
rstest.mockRequire("bobcat-internal:host", () => ({
  resolveModuleUrl: (base: string, specifier: string): string =>
    resolveModuleUrl(base, specifier),
  loadModuleSync: (url: string, parameters: string): LoadedModuleSource =>
    loadModuleSync(url, parameters),
  requestModule: (url: string): number => requestModule(url),
  settleFuture: (): undefined => undefined,
}));

/**
 * The whole parameter list a bundle path is asked for in: `module`, `exports`
 * and the names `environment` binds. It is read only where the response is a
 * plain CommonJS file, which is what a path no container carried normally is.
 */
const EXTERNAL_PARAMETERS = "module, exports, lynx, SystemInfo, window";

/** One file the mock host serves, as one of the three shapes a load answers. */
type HostFile =
  | { kind: "commonjs"; text: string }
  | { kind: "json"; value: unknown }
  | { kind: "module"; namespace: object };

const files: Map<string, HostFile> = new Map();
/** Every URL a load was asked for, in order. */
const loads: string[] = [];
/** The `parameters` argument of every load, in order. */
const parameterLists: string[] = [];

/** Every URL `requestModule` was asked for, in order. */
const requests: string[] = [];
/** The futures no test has delivered, as the URL each requested. */
const pending: Map<number, string> = new Map();

/** A file nothing wrote into a bundle: plain CommonJS text. */
function commonjs(text: string): HostFile {
  return { kind: "commonjs", text };
}
/** A `.json` response, which the host parses rather than compiling. */
function json(value: unknown): HostFile {
  return { kind: "json", value };
}
/**
 * One body as `PageSource` registered it: an ES module whose **default
 * export** is what native's host would have kept as that script's completion
 * value — the compiler's `{init}` object, a CommonJS body's `module.exports`,
 * a JSON body's value.
 */
function body(value: unknown): HostFile {
  return { kind: "module", namespace: { default: value } };
}
/** A hand-written ES module, which need not export a `default` at all. */
function esModule(namespace: object): HostFile {
  return { kind: "module", namespace };
}

/** As strict as the engine's normalizer, and as plain in how it says so. */
function resolveModuleUrl(base: string, specifier: string): string {
  if (typeof base !== "string") {
    throw new Error("resolveModuleUrl expects a string for argument 0");
  }
  const absolute = parsed(specifier);
  if (absolute) return absolute.href;
  if (!/^\.{0,2}\//.test(specifier)) {
    throw new Error(`bare module specifier '${specifier}' is not supported`);
  }
  const joined = parsed(specifier, base);
  if (joined === undefined) {
    throw new Error(`cannot resolve module '${specifier}' from '${base}'`);
  }
  return joined.href;
}

/** `specifier` as a URL against `base`, or nothing when it is not one. */
function parsed(specifier: string, base?: string): URL | undefined {
  try {
    return new URL(specifier, base);
  } catch {
    return undefined;
  }
}

/**
 * The three shapes the engine answers a synchronous load with: the wrapper
 * function of a CommonJS file, whose `module.exports` is what it answers; the
 * parsed value of a JSON one; the namespace object of an ES module, which the
 * engine compiled, linked and evaluated before answering.
 */
function loadModuleSync(url: string, parameters: string): LoadedModuleSource {
  loads.push(url);
  parameterLists.push(parameters);
  const file = files.get(url);
  if (file === undefined) {
    throw new Error(`cannot load '${url}': no such file: ${url}`);
  }
  if (file.kind === "json") return { url, kind: "json", value: file.value };
  if (file.kind === "module") {
    return { url, kind: "module", value: file.namespace };
  }
  return {
    url,
    kind: "commonjs",
    value: new Function(...parameters.split(", "), file.text),
  };
}

function requestModule(url: string): number {
  requests.push(url);
  pending.set(requests.length, url);
  return requests.length;
}

/** Lets every promise job run. */
function promiseJobs(): Promise<void> {
  return new Promise(resolve => setTimeout(resolve, 0));
}

/**
 * Delivers the oldest request for `url`, and lets what follows it run: its
 * source where the mock host has the file, and otherwise the reason
 * `loadModuleSync` gives for the same failure.
 */
async function deliver(url: string): Promise<void> {
  await promiseJobs();
  const entry = [...pending].find(([, requested]) => requested === url);
  if (entry === undefined) throw new Error(`nothing has requested ${url}`);
  pending.delete(entry[0]);
  if (files.has(url)) {
    future.__BobcatSettleFuture(entry[0], false, undefined);
  } else {
    future.__BobcatSettleFuture(entry[0], true, `cannot load '${url}': no such file: ${url}`);
  }
  await promiseJobs();
}

type Values = Record<string, unknown>;

function environment(templateUrl?: string) {
  const app = { _apiList: { native: true } };
  /** What `lynx.reportError` was called with. */
  const diagnosed: unknown[] = [];
  /** What the realm's `report` was called with. */
  const reported: unknown[] = [];
  const lynx = {
    SystemInfo: { platform: "headless" },
    reportError: (error: unknown) => { diagnosed.push(error); },
  };
  const scope = { SystemInfo: lynx.SystemInfo };
  const modules = createLynxModules(app, lynx, console, {
    bindings: [
      ["lynx", () => lynx],
      ["SystemInfo", () => scope.SystemInfo],
      ["window", () => undefined],
    ],
    report: error => { reported.push(error); },
  });
  Object.assign(app, modules);
  modules.registerTemplateUrl(templateUrl);
  return { app, lynx, scope, modules, diagnosed, reported };
}

/** One answer `requireModuleAsync` gave, as a recording callback keeps it. */
type Answer = [label: string, error: unknown, exports: unknown];

/** A callback that records each call it gets in `answers`, under `label`. */
function recording(answers: Answer[], label: string): RequireModuleCallback {
  return (error, exports) => { answers.push([label, error, exports]); };
}

function reset(): void {
  files.clear();
  loads.length = 0;
  parameterLists.length = 0;
  requests.length = 0;
  pending.clear();
}

/** The entry name a body's `{init}` is initialized under. */
function entryWhileInitializing(): unknown {
  return Reflect.get(globalThis, "globDynamicComponentEntry");
}

describe("one load per bundle path, and the factory ABI over it", () => {
  beforeEach(reset);

  it("initializes a body's {init} default export with this realm's app object", () => {
    let seenEntry: unknown;
    const value = {
      init(this: unknown, inject: {tt: {define: Function; require: Function}}) {
        seenEntry = entryWhileInitializing();
        const owner = inject.tt;
        owner.define("late.js", function (
          this: unknown, _require: unknown, module: {exports: unknown},
          _exports: unknown, _Card: unknown, _setTimeout: unknown,
          _setInterval: unknown, _clearInterval: unknown, _clearTimeout: unknown,
          _NativeModules: unknown, api: unknown,
        ) {
          module.exports = {owner, receiver: this, api, holder: value};
        });
        return owner.require("late.js");
      },
    };
    const {app, modules} = environment("https://cdn.test/app/x.web.bundle");
    // A `.lynx.bundle` body: `PageSource` wrote `export default <the
    // compiler's own IIFE>`, so its default export is the `{init}` object.
    files.set("https://cdn.test/app/x.web.bundle/late.js", body(value));

    const result = modules.requireModule("/late.js");
    // lynx-core's `_$executeInit`: `init` is called on the object that carries
    // it, with this realm's one app object as `{tt}`.
    expect(result).toEqual({
      owner: app, receiver: app, api: app._apiList, holder: value,
    });
    expect(seenEntry).toBe("__Card__");
    expect(loads).toEqual(["https://cdn.test/app/x.web.bundle/late.js"]);
    // Published for the init alone.
    expect(Object.hasOwn(globalThis, "globDynamicComponentEntry")).toBe(false);
    // Cached under the bare path, as in lynx-core, so nothing is loaded
    // again, and the module the body defined is `require`able afterwards.
    expect(modules.requireModule("/late.js")).toBe(result);
    expect(loads).toEqual(["https://cdn.test/app/x.web.bundle/late.js"]);
    expect(modules.require("late.js")).toBe(result);
    expect(() => modules.require("absent.js")).toThrow("is not defined");
  });

  it("answers a body whose default export carries no init as it stands", () => {
    const exports = {answer: 42};
    const {modules} = environment("https://cdn.test/app/x.web.bundle");
    // A `.web.bundle` body: its module exported the `module.exports` its
    // CommonJS text left behind.
    files.set("https://cdn.test/app/x.web.bundle/raw.js", body(exports));
    files.set("https://cdn.test/app/x.web.bundle/data.json", json({message: "parsed by the host"}));
    files.set("https://cdn.test/app/x.web.bundle/nothing.js", body(undefined));

    expect(modules.requireModule("/raw.js")).toBe(exports);
    expect(modules.requireModule("/data.json")).toEqual({message: "parsed by the host"});
    // A body whose value is `undefined` answers that, and is asked for again
    // because nothing cacheable came back.
    expect(modules.requireModule("/nothing.js")).toBeUndefined();
    expect(loads).toEqual([
      "https://cdn.test/app/x.web.bundle/raw.js",
      "https://cdn.test/app/x.web.bundle/data.json",
      "https://cdn.test/app/x.web.bundle/nothing.js",
    ]);
    // Every load asks in the one parameter list, which only a CommonJS
    // response is compiled in.
    expect(parameterLists).toEqual(Array(3).fill(EXTERNAL_PARAMETERS));
  });

  it("answers an ES module with no default export with its namespace", () => {
    const {modules} = environment("https://cdn.test/app/x.web.bundle");
    files.set("https://cdn.test/app/x.web.bundle/hand-written.js",
      esModule({answer: 42, other: "kept"}));

    expect(modules.requireModule("/hand-written.js")).toEqual(
      {answer: 42, other: "kept"});
    expect(loads).toEqual(["https://cdn.test/app/x.web.bundle/hand-written.js"]);
  });

  it("hangs both spellings of a name under the container, as one URL", () => {
    const {modules} = environment("https://cdn.test/app/x.web.bundle");
    // A manifest path is written rooted and a section name is not, while a
    // caller may write either — native roots every path before it looks one
    // up (`js_app.cc` `App::LoadScript`), and `lynx.loadScript` is called
    // with bare section names. A manifest path is the path it is under the
    // container; a section is an encoded `.js` file there.
    files.set("https://cdn.test/app/x.web.bundle/app-service.js", body({rooted: true}));
    files.set("https://cdn.test/app/x.web.bundle/background.js", body({section: true}));

    expect(modules.requireModule("/app-service.js")).toEqual({rooted: true});
    expect(modules.requireModule("app-service.js")).toEqual({rooted: true});
    expect(modules.loadScript("background", {})).toEqual({section: true});
    expect(modules.loadScript("/background", {})).toEqual({section: true});
    expect(loads).toEqual([
      "https://cdn.test/app/x.web.bundle/app-service.js",
      "https://cdn.test/app/x.web.bundle/app-service.js",
      "https://cdn.test/app/x.web.bundle/background.js",
      "https://cdn.test/app/x.web.bundle/background.js",
    ]);
  });

  it("answers a named section once per entry and per key", () => {
    const {app, modules} = environment("https://cdn.test/app/x.web.bundle");
    files.set("https://cdn.test/app/x.web.bundle/background.js",
      body({init: ({tt}: {tt: unknown}) => ({app: tt})}));

    const result = modules.loadScript("background", {});
    expect(result).toEqual({app});
    expect(modules.loadScript("background", {})).toBe(result);
    expect(loads).toEqual(["https://cdn.test/app/x.web.bundle/background.js"]);
    // A section is no part of `requireModule`'s own cache, which asks for the
    // manifest path instead: the URL a native container files the same
    // section under too, which is another module.
    files.set("https://cdn.test/app/x.web.bundle/background",
      body({init: ({tt}: {tt: unknown}) => ({app: tt})}));
    expect(modules.requireModule("background")).not.toBe(result);
    expect(loads.at(-1)).toBe("https://cdn.test/app/x.web.bundle/background");
    // A `bundleName` no container URL was registered for is a *lazy
    // container*, the container URL itself, so its sections hang under it by
    // the same rule — and it is an entry of its own, so its sections are
    // cached separately.
    files.set("https://lazy.test/bundle/lazy.bundle/background.js", body({lazy: true}));
    expect(modules.loadScript("background", {bundleName: "https://lazy.test/bundle/lazy.bundle"}))
      .toEqual({lazy: true});
    expect(modules.loadScript("background", {})).toBe(result);
  });

  it("loads a path no bundle carries as a plain CommonJS file", () => {
    const {lynx, scope, modules} = environment("https://cdn.test/app/x.web.bundle");
    const text = "'use strict'; const original = module.exports;"
      + " module.exports = {receiver: this, count: arguments.length, lynx, SystemInfo,"
      + " window, exportsAlias: exports === original};";
    files.set("https://cdn.test/app/x.web.bundle/chunk.js", commonjs(text));
    files.set("https://cdn.test/app/x.web.bundle/later.js", commonjs(text));

    const result = modules.requireModule("/chunk.js");
    expect(loads).toEqual(["https://cdn.test/app/x.web.bundle/chunk.js"]);
    expect(parameterLists).toEqual([EXTERNAL_PARAMETERS]);
    expect(result.receiver).toBeUndefined();
    expect(result.exportsAlias).toBe(true);
    expect(result.count).toBe(5);
    // The names the realm binds, the ones that are `undefined` included.
    expect(result.lynx).toBe(lynx);
    expect(result.SystemInfo).toBe(lynx.SystemInfo);
    expect(result.window).toBeUndefined();

    expect(modules.requireModule("/chunk.js")).toBe(result);
    expect(loads).toEqual(["https://cdn.test/app/x.web.bundle/chunk.js"]);

    // Each value is read at the call that runs the file, whichever member
    // loads it.
    scope.SystemInfo = { platform: "replaced" };
    expect(modules.loadScriptInit("/later.js").init().SystemInfo).toBe(scope.SystemInfo);
    expect(modules.loadScript("later", {}).SystemInfo).toBe(scope.SystemInfo);
    expect(modules.requireModule("/later.js").SystemInfo).toBe(scope.SystemInfo);
    expect(new Set(parameterLists)).toEqual(new Set([EXTERNAL_PARAMETERS]));
  });

  it("hangs a lazy container's manifest paths under its bundleName", () => {
    const {modules} = environment("https://cdn.test/app/x.web.bundle");
    // A manifest path is the path it is under the container — one leading
    // `/` stripped, no `.js` appended — the string `bundle_path_url`
    // registered it at.
    files.set("https://lazy.test/bundle/lazy.bundle/chunk.js",
      commonjs("exports.lazy = true;"));

    // An entry no `__BobcatRegisterBundle` named is a lazy container's
    // `bundleName`, the string `lynx.fetchBundle` was given: nothing is
    // resolved, and the path hangs under that URL's path.
    expect(modules.requireModule("/chunk.js", "https://lazy.test/bundle/lazy.bundle"))
      .toEqual({lazy: true});
    expect(loads).toEqual(["https://lazy.test/bundle/lazy.bundle/chunk.js"]);
  });

  it("keeps a lazy bundleName's own query suffix after the section", () => {
    const {modules} = environment("https://cdn.test/app/x.web.bundle");
    files.set("https://lazy.test/lazy.bundle/main-thread.js?v=1", body({mts: true}));

    expect(modules.loadScript("main-thread", {bundleName: "https://lazy.test/lazy.bundle?v=1"}))
      .toEqual({mts: true});
    expect(loads).toEqual(["https://lazy.test/lazy.bundle/main-thread.js?v=1"]);
  });

  it("leaves a rooted lazy bundleName rooted, for the fetcher to resolve", () => {
    const {modules} = environment("https://cdn.test/app/x.web.bundle");
    files.set("/lazy-bundle/child.bundle/background.js", body({lazy: true}));

    // The container itself was fetched from this very string, so its sections
    // are named from it unchanged and the fetcher resolves them the same way.
    expect(modules.loadScript("background", {bundleName: "/lazy-bundle/child.bundle"}))
      .toEqual({lazy: true});
    expect(loads).toEqual(["/lazy-bundle/child.bundle/background.js"]);
  });

  it("asks for an absolute path as it is, whatever the container URL", () => {
    const {modules} = environment("https://cdn.test/app/x.web.bundle");
    files.set("https://other.test/a.js", commonjs("exports.absolute = true;"));

    expect(modules.requireModule("https://other.test/a.js")).toEqual({absolute: true});
    expect(loads).toEqual(["https://other.test/a.js"]);
  });

  it("answers a JSON response with the value the host parsed", () => {
    const {modules} = environment("https://cdn.test/app/x.web.bundle");
    files.set("https://cdn.test/app/x.web.bundle/data.json", json({value: 7}));

    expect(modules.requireModule("/data.json")).toEqual({value: 7});
    expect(loads).toEqual(["https://cdn.test/app/x.web.bundle/data.json"]);
  });

  it("publishes partial CommonJS exports for cycles and resolves relative names", () => {
    const {modules} = environment("https://cdn.test/app/x.web.bundle");
    files.set("https://cdn.test/app/x.web.bundle/dir.js", body({
      init({tt}: {tt: {define: Function}}) {
        tt.define("dir/a.js", function (require: Function, module: {exports: Values}) {
          module.exports["a"] = 1;
          module.exports["fromB"] = (require("./b") as Values)["fromA"];
        });
        tt.define("dir/b.js", function (require: Function, module: {exports: Values}) {
          module.exports["fromA"] = (require("../dir/a") as Values)["a"];
        });
      },
    }));

    modules.requireModule("/dir.js");
    expect(modules.require("dir/a.js")).toEqual({a: 1, fromB: 1});
  });

  it("throws a refused load through and caches nothing", () => {
    const {modules} = environment("https://cdn.test/app/x.web.bundle");

    expect(() => modules.requireModule("/absent.js")).toThrow(
      "cannot load 'https://cdn.test/app/x.web.bundle/absent.js'");
    files.set("https://cdn.test/app/x.web.bundle/absent.js", commonjs("exports.late = true;"));
    expect(modules.requireModule("/absent.js")).toEqual({late: true});
    expect(loads).toEqual([
      "https://cdn.test/app/x.web.bundle/absent.js",
      "https://cdn.test/app/x.web.bundle/absent.js",
    ]);
  });

  it("retains no factory for a body whose init threw", () => {
    let runs = 0;
    const {modules} = environment("https://cdn.test/app/x.web.bundle");
    files.set("https://cdn.test/app/x.web.bundle/failing.js", body({
      init() {
        if (runs++ === 0) throw new Error("the first init failed");
        return {runs};
      },
    }));

    // Neither table is written until the factory has returned, so the next
    // call runs the whole path again — a second load, answered in the engine
    // from the module the realm has already evaluated.
    expect(() => modules.requireModule("/failing.js")).toThrow("the first init failed");
    expect(modules.requireModule("/failing.js")).toEqual({runs: 2});
    expect(loads).toEqual([
      "https://cdn.test/app/x.web.bundle/failing.js",
      "https://cdn.test/app/x.web.bundle/failing.js",
    ]);
    expect(entryWhileInitializing()).toBeUndefined();
  });

  it("refuses a relative path with no container URL and still loads an absolute one", () => {
    const {modules} = environment();

    expect(() => modules.requireModule("/chunk.js")).toThrow(TypeError);
    expect(() => modules.requireModule("/chunk.js")).toThrow(
      "cannot resolve '/chunk.js': no container URL is registered for '__Card__'");
    expect(() => modules.loadScript("background", {})).toThrow(TypeError);
    expect(loads).toEqual([]);

    files.set("https://other.test/a.js", commonjs("exports.absolute = true;"));
    expect(modules.requireModule("https://other.test/a.js")).toEqual({absolute: true});
  });

  it("answers nativeApp.loadScript with an init that feeds no requireModule cache", () => {
    const {app, modules} = environment("https://cdn.test/app/x.web.bundle");
    files.set("https://cdn.test/app/x.web.bundle/lynx.js",
      body({init: ({tt}: {tt: unknown}) => ({api: tt})}));
    files.set("https://cdn.test/app/x.web.bundle/raw.js", commonjs("exports.raw = true;"));
    files.set("https://cdn.test/app/x.web.bundle/data.json", json({value: 7}));

    // The load is `loadScript`'s own, not `init`'s, as web-core's is.
    expect(modules.loadScriptInit("/lynx.js").init({tt: app}).api).toBe(app);
    expect(modules.loadScriptInit("/raw.js").init({tt: app})).toEqual({raw: true});
    expect(modules.loadScriptInit("/data.json").init({tt: app})).toEqual({value: 7});
    expect(loads).toEqual([
      "https://cdn.test/app/x.web.bundle/lynx.js",
      "https://cdn.test/app/x.web.bundle/raw.js",
      "https://cdn.test/app/x.web.bundle/data.json",
    ]);

    // Nothing of that reached `requireModule`'s tables, so this asks again.
    expect(modules.requireModule("/raw.js")).toEqual({raw: true});
    expect(loads).toEqual([
      "https://cdn.test/app/x.web.bundle/lynx.js",
      "https://cdn.test/app/x.web.bundle/raw.js",
      "https://cdn.test/app/x.web.bundle/data.json",
      "https://cdn.test/app/x.web.bundle/raw.js",
    ]);
  });
});

describe("requireModuleAsync, over one request per load", () => {
  const CONTAINER = "https://cdn.test/app/x.web.bundle";
  const CHUNK = `${CONTAINER}/chunk.js`;

  beforeEach(reset);

  it("answers every shape after its source has arrived, and never inside the call", async () => {
    const {app, modules} = environment(CONTAINER);
    const answers: Answer[] = [];
    files.set(`${CONTAINER}/init.js`, body({
      init: ({tt}: {tt: unknown}) => ({app: tt, entry: entryWhileInitializing()}),
    }));
    files.set(`${CONTAINER}/raw.js`, body({raw: true}));
    files.set(CHUNK, commonjs("exports.external = true;"));
    files.set(`${CONTAINER}/data.json`, json({value: 7}));

    for (const path of ["/init.js", "/raw.js", "/chunk.js", "/data.json"]) {
      modules.requireModuleAsync(path, recording(answers, path));
    }
    await promiseJobs();
    // Each request went out in its call, and nothing is answered by then.
    expect(requests).toEqual([
      `${CONTAINER}/init.js`, `${CONTAINER}/raw.js`, CHUNK, `${CONTAINER}/data.json`,
    ]);
    expect(answers).toEqual([]);
    expect(loads).toEqual([]);

    // A load is answered as its own source arrives, in whatever order.
    for (const path of ["/data.json", "/chunk.js", "/raw.js", "/init.js"]) {
      await deliver(`${CONTAINER}${path}`);
    }
    expect(answers).toEqual([
      ["/data.json", null, {value: 7}],
      ["/chunk.js", null, {external: true}],
      ["/raw.js", null, {raw: true}],
      ["/init.js", null, {app, entry: "__Card__"}],
    ]);
    expect(parameterLists).toEqual(Array(4).fill(EXTERNAL_PARAMETERS));
  });

  it("shares requireModule's cache in both directions, and answers a hit inside the call", async () => {
    const {modules} = environment(CONTAINER);
    const answers: Answer[] = [];
    files.set(CHUNK, commonjs("exports.external = true;"));
    files.set(`${CONTAINER}/other.js`, body({raw: true}));

    modules.requireModuleAsync("/chunk.js", recording(answers, "load"));
    await deliver(CHUNK);
    const exports = answers[0]![2];
    expect(modules.requireModule("/chunk.js")).toBe(exports);
    modules.requireModuleAsync("/chunk.js", recording(answers, "hit"));
    expect(answers).toHaveLength(2);
    expect(answers[1]).toEqual(["hit", null, exports]);
    expect(answers[1]![2]).toBe(exports);

    const other = modules.requireModule("/other.js");
    modules.requireModuleAsync("/other.js", recording(answers, "other"));
    expect(answers[2]![2]).toBe(other);
    // What a callback throws inside the call reaches the caller, and is not
    // answered with a second call.
    const thrown = new Error("the callback failed");
    let calls = 0;
    expect(() => modules.requireModuleAsync("/other.js", () => {
      calls += 1;
      throw thrown;
    })).toThrow(thrown);
    expect(calls).toBe(1);

    expect(requests).toEqual([CHUNK]);
    expect(loads).toEqual([CHUNK, `${CONTAINER}/other.js`]);
  });

  it("answers a path whose value is falsy inside the call, through its known factory", async () => {
    const {modules} = environment(CONTAINER);
    const answers: Answer[] = [];
    let runs = 0;
    files.set(CHUNK, body({init: () => { runs += 1; return 0; }}));

    modules.requireModuleAsync("/chunk.js", recording(answers, "load"));
    modules.requireModuleAsync("/chunk.js", recording(answers, "joined"));
    await deliver(CHUNK);
    // One run answers every call that waited, whatever its value is.
    expect(answers).toEqual([["load", null, 0], ["joined", null, 0]]);
    expect(runs).toBe(1);

    // A later call runs the factory again, as a `requireModule` does.
    modules.requireModuleAsync("/chunk.js", recording(answers, "later"));
    expect(answers[2]).toEqual(["later", null, 0]);
    expect(runs).toBe(2);
    expect(modules.requireModule("/chunk.js")).toBe(0);
    expect(runs).toBe(3);
    expect(requests).toEqual([CHUNK]);
    expect(loads).toEqual([CHUNK]);
  });

  it("fails each call of a load with its own Error, and requireModule's text", async () => {
    const {modules, reported, diagnosed} = environment(CONTAINER);
    const answers: Answer[] = [];
    function firstCaller() {
      modules.requireModuleAsync("/chunk.js", recording(answers, "first"));
    }
    function secondCaller() {
      modules.requireModuleAsync("/chunk.js", recording(answers, "second"));
    }
    firstCaller();
    secondCaller();
    await deliver(CHUNK);

    let thrown: unknown;
    try { modules.requireModule("/chunk.js"); } catch (error) { thrown = error; }
    expect(answers.map(([label]) => label)).toEqual(["first", "second"]);
    const errors = answers.map(([, error]) => error as Error);
    for (const error of errors) {
      expect(error).toBeInstanceOf(Error);
      expect(error.message).toBe((thrown as Error).message);
    }
    expect(errors[0]).not.toBe(errors[1]);
    expect(errors[0]!.stack).toContain("firstCaller");
    expect(errors[1]!.stack).toContain("secondCaller");
    expect(requests).toEqual([CHUNK]);
    expect([...reported, ...diagnosed]).toEqual([]);
  });

  it("caches no failure: a callback's own call starts a new load", async () => {
    const {modules} = environment(CONTAINER);
    const answers: Answer[] = [];
    modules.requireModuleAsync("/chunk.js", (error, exports) => {
      answers.push(["first", error, exports]);
      files.set(CHUNK, commonjs("exports.late = true;"));
      modules.requireModuleAsync("/chunk.js", recording(answers, "retry"));
    });
    modules.requireModuleAsync("/chunk.js", recording(answers, "joined"));
    await deliver(CHUNK);

    // The retry joined nothing: it is a load of its own, and the call that
    // had joined the failed one still got that failure.
    expect(answers.map(([label]) => label)).toEqual(["first", "joined"]);
    expect(requests).toEqual([CHUNK, CHUNK]);
    await deliver(CHUNK);
    expect(answers[2]).toEqual(["retry", null, {late: true}]);
    expect(modules.requireModule("/chunk.js")).toBe(answers[2]![2]);
  });

  it("answers a path that names no URL later, with requireModule's text", async () => {
    const {modules} = environment();
    for (const path of ["/chunk.js", "https://"]) {
      const answers: Answer[] = [];
      modules.requireModuleAsync(path, recording(answers, path));
      expect(answers).toEqual([]);
      await promiseJobs();

      let thrown: unknown;
      try { modules.requireModule(path); } catch (error) { thrown = error; }
      expect(thrown).toBeInstanceOf(TypeError);
      expect(answers).toHaveLength(1);
      expect((answers[0]![1] as Error).message).toBe((thrown as Error).message);
    }
    expect(requests).toEqual([]);
    expect(loads).toEqual([]);
  });

  it("passes what the body or its init throws on as it is, and runs it again next time", async () => {
    const {modules} = environment(CONTAINER);
    const answers: Answer[] = [];
    const failure = new RangeError("the first init failed");
    let runs = 0;
    files.set(CHUNK, body({
      init() {
        if (runs++ === 0) throw failure;
        return {runs};
      },
    }));

    modules.requireModuleAsync("/chunk.js", recording(answers, "first"));
    modules.requireModuleAsync("/chunk.js", recording(answers, "second"));
    await deliver(CHUNK);
    expect(answers.map(([label]) => label)).toEqual(["first", "second"]);
    expect(answers[0]![1]).toBe(failure);
    expect(answers[1]![1]).toBe(failure);
    expect(failure.message).toBe("the first init failed");
    expect(runs).toBe(1);

    modules.requireModuleAsync("/chunk.js", recording(answers, "again"));
    await deliver(CHUNK);
    expect(answers[2]).toEqual(["again", null, {runs: 2}]);
    expect(requests).toEqual([CHUNK, CHUNK]);
  });

  it("joins the load in progress: one request, one run, answers in call order", async () => {
    const {modules} = environment(CONTAINER);
    const answers: Answer[] = [];
    const runs: number[] = [];
    files.set(CHUNK, body({init: () => { runs.push(1); return {runs}; }}));

    modules.requireModuleAsync("/chunk.js", (error, exports) => {
      answers.push(["first", error, exports]);
      // The load is over, so this is a hit: it is answered before the calls
      // that are still to be.
      modules.requireModuleAsync("/chunk.js", recording(answers, "nested"));
    });
    await promiseJobs();
    modules.requireModuleAsync("/chunk.js", recording(answers, "second"));
    modules.requireModuleAsync("/chunk.js", recording(answers, "third"));
    await deliver(CHUNK);

    expect(answers.map(([label]) => label)).toEqual(["first", "nested", "second", "third"]);
    for (const [, error, exports] of answers) {
      expect(error).toBeNull();
      expect(exports).toBe(answers[0]![2]);
    }
    expect(runs).toEqual([1]);
    expect(requests).toEqual([CHUNK]);
    expect(loads).toEqual([CHUNK]);
  });

  it("answers with what a synchronous requireModule cached meanwhile, and runs nothing", async () => {
    const {modules} = environment(CONTAINER);
    for (const value of [{answer: 42}, 0]) {
      reset();
      const answers: Answer[] = [];
      let runs = 0;
      const path = `/${typeof value}.js`;
      const url = `${CONTAINER}${path}`;
      files.set(url, body({init: () => { runs += 1; return value; }}));

      modules.requireModuleAsync(path, recording(answers, "async"));
      expect(modules.requireModule(path)).toBe(value);
      expect(answers).toEqual([]);
      await deliver(url);
      expect(answers).toEqual([["async", null, value]]);
      expect(answers[0]![2]).toBe(value);
      expect(runs).toBe(1);
      expect(loads).toEqual([url]);
    }
  });

  it("goes on with its own load when a synchronous requireModule throws", async () => {
    const {modules} = environment(CONTAINER);
    const answers: Answer[] = [];
    modules.requireModuleAsync("/chunk.js", recording(answers, "async"));
    expect(() => modules.requireModule("/chunk.js")).toThrow("cannot load");
    expect(answers).toEqual([]);

    files.set(CHUNK, commonjs("exports.external = true;"));
    await deliver(CHUNK);
    expect(answers).toEqual([["async", null, {external: true}]]);
    expect(requests).toEqual([CHUNK]);
  });

  it("answers a call the body makes while it runs", async () => {
    const {modules} = environment(CONTAINER);
    const answers: Answer[] = [];
    let runs = 0;
    files.set(CHUNK, body({
      init() {
        runs += 1;
        modules.requireModuleAsync("/chunk.js", recording(answers, "body"));
        return {runs};
      },
    }));

    modules.requireModuleAsync("/chunk.js", recording(answers, "first"));
    await deliver(CHUNK);
    expect(answers.map(([label]) => label)).toEqual(["first", "body"]);
    expect(answers[1]![2]).toBe(answers[0]![2]);
    expect(runs).toBe(1);
    expect(requests).toEqual([CHUNK]);

    // The same for a body that a synchronous call runs. No load is in
    // progress then, so the call starts one, and the cached value answers it.
    const synchronous = `${CONTAINER}/synchronous.js`;
    files.set(synchronous, body({
      init() {
        modules.requireModuleAsync("/synchronous.js", recording(answers, "late"));
        return {synchronous: true};
      },
    }));
    const value = modules.requireModule("/synchronous.js");
    expect(answers).toHaveLength(2);
    await deliver(synchronous);
    expect(answers).toHaveLength(3);
    expect(answers[2]![2]).toBe(value);
    expect(loads).toEqual([CHUNK, synchronous]);
  });

  it("calls a callback that threw once more, and reports only what throws again", async () => {
    const {modules, reported, diagnosed} = environment(CONTAINER);
    const answers: Answer[] = [];
    const install = new Error("installChunk failed");
    const again = new Error("and the second call failed");
    files.set(CHUNK, commonjs("exports.external = true;"));

    modules.requireModuleAsync("/chunk.js", (error, exports) => {
      answers.push(["rejects", error, exports]);
      if (!error) throw install;
    });
    modules.requireModuleAsync("/chunk.js", (error, exports) => {
      answers.push(["throws twice", error, exports]);
      throw error ? again : install;
    });
    modules.requireModuleAsync("/chunk.js", recording(answers, "last"));
    await deliver(CHUNK);

    expect(answers).toEqual([
      ["rejects", null, {external: true}],
      ["rejects", install, undefined],
      ["throws twice", null, {external: true}],
      ["throws twice", install, undefined],
      ["last", null, {external: true}],
    ]);
    expect(reported).toEqual([again]);

    // A failure is told once. What that call throws is reported, and the
    // calls behind it still get theirs.
    reported.length = 0;
    answers.length = 0;
    modules.requireModuleAsync("/absent.js", () => { throw again; });
    modules.requireModuleAsync("/absent.js", recording(answers, "behind"));
    await deliver(`${CONTAINER}/absent.js`);
    expect(reported).toEqual([again]);
    expect(answers.map(([label]) => label)).toEqual(["behind"]);

    // The same for a body that throws.
    reported.length = 0;
    answers.length = 0;
    files.set(`${CONTAINER}/broken.js`, commonjs("throw new Error('broken');"));
    modules.requireModuleAsync("/broken.js", () => { throw again; });
    modules.requireModuleAsync("/broken.js", recording(answers, "behind"));
    await deliver(`${CONTAINER}/broken.js`);
    expect(reported).toEqual([again]);
    expect((answers[0]![1] as Error).message).toBe("broken");
    expect(diagnosed).toEqual([]);
  });

  it("reports a failure through lynx.reportError when it was given no callback", async () => {
    const {modules, reported, diagnosed} = environment(CONTAINER);
    files.set(CHUNK, commonjs("exports.external = true;"));
    files.set(`${CONTAINER}/broken.js`, commonjs("throw new RangeError('broken');"));

    modules.requireModuleAsync("/chunk.js");
    modules.requireModuleAsync("/absent.js");
    modules.requireModuleAsync("/broken.js", null);
    await deliver(CHUNK);
    expect(diagnosed).toEqual([]);
    expect(modules.requireModule("/chunk.js")).toEqual({external: true});
    modules.requireModuleAsync("/chunk.js");

    await deliver(`${CONTAINER}/absent.js`);
    await deliver(`${CONTAINER}/broken.js`);
    expect(diagnosed.map(error => (error as Error).message)).toEqual([
      `cannot load '${CONTAINER}/absent.js': no such file: ${CONTAINER}/absent.js`,
      "broken",
    ]);
    expect(reported).toEqual([]);
  });
});
