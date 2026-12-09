// The `bobcat:frame-boot` ESM: a nested card's main-thread boot, inside the
// `ShadowRealm` child `bobcat:frame` created for a `frame` element.
//
// It is the page's own boot, in the page's order, minus what a frame does
// not have: no `Document` is constructed, because the child shares the page
// realm's document and its page is the nested page the `frame` element built
// in its shadow root; and the entry is loaded synchronously rather than
// imported.
//
// Once the entry has loaded, a throwing one included, the boot dispatches
// the frame's `load` at the nested page (user rulings 2026-10-21 and
// 2026-10-23), bubbling and composed, so the parent hears it retargeted to
// the frame. It is web-core's event (`dispatchLynxViewLoadEvent`), not
// cancelable here, at native's time (`FrameElement::SendLoadEvent`, before
// the nested instance renders). Native's does not bubble and is also sent
// for a failed fetch, with a Lepus `frameLoaded` event; those two are not
// built, so a failed boot dispatches nothing. The parent's listeners run
// inside the dispatch, so one of them can let go of this card while it
// boots, and then boot stops there.
//
// The card has a background thread of its own, as a frame's card has in
// native and in web-core; the worker is this realm's, and the host keeps
// this realm while it runs.
//
// The `loadmetrics` event's `detail` is native's
// (`buildFrameLoadMetricsDetail`). `mode` is always `"standard"` because this
// engine has no embedded mode, and it is sent for every card load because
// native attaches its `FramePerformanceClient` to every frame's render.
//
// The card's exposure is its own: its BTS hears and stops its own elements
// alone. On `dispose` the card sends its exposed elements a last
// `disexposure`, as native's card does when it is torn down (user ruling
// 2026-10-16), and waits for this realm's next flush of records to reach the
// card's BTS (user ruling 2026-10-20, option A) before it disposes of the
// BTS. The parent's `resetFrame`, in `done`, frees the nested page, so this
// realm's page root then names a freed node: nothing on the way to
// `closeRealm` may read it, which is why `__DestroyLifetime` runs before
// `done` and what the BTS says meanwhile is ignored.
//
// `bobcat:runtime` is imported before `bobcat:element`, as the boot module
// imports them: the two import each other, and this order is what lets
// `bobcat:element` evaluate ahead of the module that reads its exports.

import {
  _ReportError,
  __BobcatConnectBackground,
  __BobcatDispose,
  __BobcatInitEntry,
  __BobcatInitializeMTS,
  __BobcatProcessInitData,
  __BobcatRenderPage,
  __BobcatUpdateData,
  __BobcatUpdateGlobalProps,
  lynx,
} from "bobcat:runtime";
import {
  __BobcatAfterExposureRecords,
  __BobcatSwitchExposure,
  __BobcatUsePageRoot,
  __CreateEvent,
  __DispatchEvent,
  __FlushElementTree,
  __GetPageElement,
} from "bobcat:element";
import { __BobcatCloseFrames } from "bobcat:frame";
import { Worker, __BobcatWorkerKey } from "bobcat-internal";
import {
  adoptStyleSheet,
  closeRealm,
  framePage,
  hasStyleSheet,
  loadModuleSync,
  markLoadTiming,
  parentNode,
} from "bobcat-internal:host";
import { backgroundThreadURL, bundleStyleSheetURL, sectionURL } from "bobcat:section-url";

/**
 * Whether `dispose` has run: the frame let go of this card, which a listener
 * of the parent's can do from inside `boot`'s `load` dispatch.
 */
let disposed = false;

/** The frame's `src` as written, which `loadmetrics` names: set by `boot`. */
let frameSrc = "";

/**
 * Boots the card at `url` into the frame `frameId`, and answers whether boot
 * ran through: `false` for a failure, which is reported here already, and
 * for a card the frame let go of during its own `load` dispatch.
 *
 * Every argument is a primitive, because only primitives cross into a
 * `ShadowRealm`'s wrapped function. `url` is the container URL — the frame's
 * `src` resolved against the view's base — and becomes this realm's
 * `__Card__`, the `bundleName` every `chunkURL` and `styleSheetURL` of the
 * card is written from and the base its workers resolve against — so they
 * name the URLs the container's installer registered under the same string.
 * `src` is the frame's `src` as written, which the frame's `load` names.
 * `nativeModuleTable` is the view's, as the parent realm holds it.
 *
 * The card's `root` is app code: what it throws is reported and boot goes
 * on to connect the BTS and render what it built, as the page's boot renders
 * a page whose entry threw. Between the two, the frame's `load` is
 * dispatched at the nested page ([`dispatchLoad`]); what that dispatch
 * throws is reported the same way — a listener's throw never reaches it,
 * being reported by the host — and boot goes on, unless a listener of the
 * parent's let go of this card meanwhile: then boot stops there and answers
 * `false`.
 */
export function boot(
  frameId: number,
  url: string,
  src: string,
  initDataJson: string,
  globalPropsJson: string,
  systemInfoJson: string,
  nativeModuleTable: string,
): boolean {
  frameSrc = src;
  try {
    // Refused past eight frames deep, so a card that embeds itself stops.
    const page = framePage(frameId);
    __BobcatUsePageRoot(page);
    __BobcatInitializeMTS({
      initData: JSON.parse(initDataJson),
      globalProps: JSON.parse(globalPropsJson),
      systemInfo: JSON.parse(systemInfoJson),
      enableJSDataProcessor: false,
      nativeModuleTable,
    });
    // The card's `root` may clear `lynx.__initData`; boot keeps its own copy.
    let data = lynx.__initData;
    __BobcatInitEntry(url);
    // The card's own page CSS, mounted on the frame's shadow root — the
    // nested page's parent — so it styles the nested tree alone. A card
    // without one has none registered.
    const sheet = bundleStyleSheetURL(url);
    if (hasStyleSheet(sheet)) adoptStyleSheet(sheet, shadowRootOf(page));
    // The card's load: it begins with its `root`'s evaluation, and ends at
    // this realm's first flush after the render below.
    markLoadTiming("vmExecuteStart", url);
    try {
      loadModuleSync(sectionURL("root", url), "module, exports");
    } catch (error) {
      _ReportError(error);
    }
    markLoadTiming("vmExecuteEnd");
    // The entry has loaded, whether or not it threw.
    try {
      dispatchLoad(src);
    } catch (error) {
      _ReportError(error);
    }
    // The parent's listeners run inside that dispatch, and one that gives
    // the frame a new `src` or lets go of it otherwise lets go of this card
    // there: `dispose` has run, and the parent may have freed the nested
    // page already. The card is gone, so boot stops: no BTS is connected and
    // nothing renders into the freed page.
    if (disposed) return false;
    data = __BobcatProcessInitData(data);
    // The card's BTS, after its `root` ran, so what the root sent before it
    // existed is flushed to it in order behind `initialize`, as on the page.
    const background = new Worker("bobcat:bts", { name: "lynx-bg" });
    __BobcatConnectBackground(
      background,
      data,
      backgroundThreadURL(url),
      __BobcatWorkerKey(background),
    );
    // In the same job as the connect, so what the render sends reaches the
    // BTS before the `start` the connect queued.
    __BobcatRenderPage(data);
    // Queued after the jobs the lifecycle hooks already scheduled, as the
    // page's boot queues its flush.
    void Promise.resolve().then(() => __FlushElementTree()).catch(error => {
      _ReportError(error);
    });
    return true;
  } catch (error) {
    _ReportError(error);
    return false;
  }
}

/**
 * Takes the frame's new `data`, JSON text of a plain object, as the page's
 * `update_data` takes the view's with no processor name and no reset: the
 * card's `processData` with the default processor, then its `updatePage`,
 * which is the card's own code, and merges the update into the card's data
 * as that code does; then the processed data is posted to the card's BTS as
 * `updateCardData`, which is what re-renders a ReactLynx card once its first
 * screen is out. What fails is the card's and is reported here, so nothing
 * crosses back.
 */
export function updateData(json: string): void {
  try {
    __BobcatUpdateData(json, "", false);
  } catch (error) {
    _ReportError(error);
  }
}

/**
 * Takes the frame's new `global-props`, JSON text of a plain object, as the
 * page's `update_global_props` takes the view's: merged over the card's
 * current global props, its top-level keys replacing theirs, and the merged
 * object handed to the card's BTS (`updateGlobalProps`) and then to the
 * card's own `updateGlobalProps`. What it merges over is what `boot` handed
 * `__BobcatInitializeMTS`, which seeds the same host copy the page's boot
 * seeds.
 */
export function updateGlobalProps(json: string): void {
  try {
    __BobcatUpdateGlobalProps(json);
  } catch (error) {
    _ReportError(error);
  }
}

/**
 * Dispatches the frame's `load` at this realm's page root, the nested page
 * `__BobcatUsePageRoot` chose: bubbling and composed, so the realm that holds
 * the frame's handle hears it retargeted to the frame, with web-core's
 * success `detail` and `src`, the frame's `src` as written — web-core's
 * `host.url`, native's `data->src` — for its `url`.
 */
function dispatchLoad(src: string): void {
  const event = __CreateEvent(
    // Native's `Event::EventType::kCustomEvent`, which `__CreateEvent`
    // accepts and ignores.
    8,
    "load",
    { bubbles: true, composed: true },
    { statusCode: 0, statusMessage: "success", url: src },
  );
  __DispatchEvent(__GetPageElement(), event);
}

/**
 * Dispatches the frame's `loadmetrics` at this realm's page root, as
 * [`dispatchLoad`] dispatches `load`: the host calls it once the card's
 * load has completed, with `json`, the card's `pipeline.loadBundle` entry
 * as Lynx's JSON text, which becomes the detail's `entry` object here, in
 * the realm that reads it. A card the frame let go of dispatches nothing.
 * What the dispatch throws is reported here; a listener's throw is reported
 * by the host, in the listener's realm.
 */
export function __BobcatLoadMetrics(json: string): void {
  if (disposed) return;
  try {
    const event = __CreateEvent(
      8,
      "loadmetrics",
      { bubbles: true, composed: true },
      // This engine has no embedded mode, so every card is native's
      // `standard` one.
      { url: frameSrc, mode: "standard", entry: JSON.parse(json) as unknown },
    );
    __DispatchEvent(__GetPageElement(), event);
  } catch (error) {
    _ReportError(error);
  }
}

/** The shadow root the nested page `page` sits in: its parent. */
function shadowRootOf(page: number): number {
  const shadow = parentNode(page);
  if (shadow === null) throw new Error("the nested page is in no frame");
  return shadow;
}

/**
 * Lets go of this card: stops its exposure with `sendEvent` — every element
 * this realm registered, and those it registers from here on — which
 * answers how many `disexposure` records it queued, and lets go of every
 * card a frame of this realm loaded; once those records are posted to the
 * card's BTS ([`__BobcatAfterExposureRecords`]) and every such card has
 * posted its own, the card's BTS — `__DestroyLifetime`, then `dispose`,
 * whose app cleanup (ReactLynx's `destroyCard`, its unmount effects) runs
 * before the BTS acknowledges and this realm terminates the Worker — then
 * `done`, the parent's, which resets the frame, and then this realm itself,
 * which the host frees outside every JavaScript call.
 *
 * Returns at once. When the stop queued nothing and no frame's card waits,
 * everything up to `done` has happened by then; otherwise it happens in the
 * host's next intersection delivery entry, one main-thread entry later,
 * after the records were dispatched at the card's still-live elements. The
 * host keeps this realm while its BTS runs, so the acknowledgement is
 * delivered here; a BTS that never answers keeps it until the view ends.
 * The nested page, with what the card built under it, is the parent's to
 * free, with `resetFrame`, in `done`, and this realm ignores what its BTS
 * says from its disposal on.
 */
export function dispose(done?: () => void): void {
  disposed = true;
  let pending = 2;
  const arrive = () => {
    pending -= 1;
    if (pending > 0) return;
    void __BobcatDispose()
      .catch(error => {
        _ReportError(error);
      })
      .finally(closeRealm);
    try {
      done?.();
    } catch (error) {
      _ReportError(error);
    }
  };
  let queued = 0;
  try {
    queued = __BobcatSwitchExposure(false, true);
  } catch (error) {
    _ReportError(error);
  }
  __BobcatCloseFrames(arrive);
  if (queued > 0) __BobcatAfterExposureRecords(arrive);
  else arrive();
}
