# Media & resource APIs: image loading, clipboard, video/audio

> Research: multi-agent sweep over `lynx/` and `lynx-stack/` (see [AGENTS.md](../../AGENTS.md) for the reference-repo shorthand and the W3C-first standards policy). Supersedes the earlier stub.

### Clipboard Interaction and Native Video/Audio Playback

Both items in this gap turn out to be **native-only, platform-layer features that have no web-platform counterpart** — they are not part of the shared C++ `core/renderer` DOM/TASM engine at all, but are registered per-platform as `LynxBehavior`/element plugins (Android Kotlin, iOS Obj-C). This matches Lynx's plugin-style "element/behavior" model where the core engine is agnostic to which tag names exist; `web-core`/`web-elements` (browser-based) simply never implemented equivalents, and grep across `core/renderer`, `core/renderer/dom`, `core/renderer/tasm` confirms zero references to `video` or `clipboard` in the shared engine.

**Video** (`<video>` tag, package `lynx_xelement_video`) is a full native UI component on both platforms: `platform/android/lynx_xelement/lynx_xelement_video/.../LynxUIVideo.kt` (`@LynxBehavior(tagName = ["video"])`, 522 lines) and `platform/darwin/ios/lynx_xelement/video/LynxUIVideo.m` (438 lines) implement an identical prop/method/event surface — confirmed by reading both files side-by-side. It is analogous to `x-audio-tt` (`lynx-stack/packages/web-platform/web-elements/src/elements/XAudioTT/`), which likewise has no video sibling.

**Clipboard** support in Lynx is copy-only and implicit, not a JS-exposed API: long-press-to-select on `<text>` triggers a native "Copy" system menu item that writes to the OS clipboard (Android `ClipboardManager`/`ILynxSystemInvokeService.setPrimaryClip`, iOS `UIPasteboard`/`LynxServiceSystemInvokeProtocol`). No Lepus/JS-facing clipboard module, no programmatic read-clipboard API, and no "paste" or "cut" menu item were found anywhere in `core/`, `platform/android`, or `platform/darwin` (iOS `canPerformAction:` explicitly whitelists only `selectAll:`/`copy:`). `x-input`/`x-textarea` get OS-native cut/copy/paste for free because they wrap real platform text-editing widgets (`AppCompatEditText` on Android; presumably `UITextField`/`UITextView` on iOS) — Lynx does not implement clipboard handling for them itself. There is also a separate, generic `GetClipboardData`/`SetClipboardData` hook in the headless/windowless embedder renderer (`platform/embedder/public/lynx_windowless_renderer.h`), used for non-mobile embedding scenarios (e.g. testing/CI rendering), unrelated to the text-selection copy feature.

| Item | Description | Tier | W3C-compliant? | Deviation & what we should do instead | Source refs |
|---|---|---|---|---|---|
| `<video>` element | Native video playback UI component; props `src`, `loop`, `volume`(0-1), `muted`, `speed`(0.1-2.0 clamped iOS), `object-fit` (contain/cover/fill), `mode` (`"queue"` default — serializes UI-method requests one at a time — vs other modes), `timeupdate-interval`; methods `play`/`pause`/`stop`/`seek({position})` via async callback with `{code, msg}`; events `firstframe`, `playing`, `paused`, `stopped`, `ended`, `looped`, `error({errorCode, errorMsg})`, `buffering({buffering})`, `timeupdate({current, duration})` | Core | Partial | Built as ruling 8's smallest useful element (`docs/picture-source-design.md`, "Video"): `src`, `loop`, `muted`, `object-fit` (UA attribute rules, `contain` by default); `play` and `pause` (code 0, `{success: true}`; `play` with no `src` answers 8 and fires `error`); `firstframe` (`{duration}`), `ended`, `error` (`{errorCode, errorMsg}`, iOS's `-1`/`-2`). The picture is filled by the platform's player as texture input: AVFoundation on macOS, the browser's `<video>` on the web, none on Linux (every open fails as `error`). Not built: `volume`, `speed`, `mode`, `timeupdate-interval`, `stop`, `seek`, `playing`, `paused`, `stopped`, `timeupdate`, `looped`, `buffering` (`docs/tracking/deviations.md`) | lynx/platform/android/lynx_xelement/lynx_xelement_video/src/main/java/com/lynx/xelement/video/LynxUIVideo.kt; lynx/platform/darwin/ios/lynx_xelement/video/LynxUIVideo.m; lynx/platform/darwin/ios/lynx_xelement/video/LynxVideoDefines.h; lynx/platform/darwin/ios/lynx_xelement/video/LynxVideoView.m; lynx/platform/android/lynx_xelement/lynx_xelement_video/src/main/java/com/lynx/xelement/video/LynxVideoPlayable.kt |
| `<video>` web-platform equivalent | — | — | N/A | Confirmed absent: no `XVideo` directory, no `video`-related file anywhere under `web-elements/src` (only `elements/{LynxWrapper,ScrollView,XAudioTT,XCanvas,XFoldViewNg,XImage,XInput,XList,XMarkdown,XOverlayNg,XRefreshView,XSvg,XSwiper,XText,XTextarea,XView,XViewpagerNg,XWebView}` exist) | Documented web-only gap in lynx-stack; not evidence that lynx-vello should skip it — native Android/iOS Lynx supports it, so ReactLynx apps built against it exist and must work in lynx-vello | lynx-stack/packages/web-platform/web-elements/src/elements/ (directory listing) |
| `<x-audio-tt>` element | Sibling native audio playback component (already covered in Built-in Components section) with a web-platform port | Core | Partial | Same style of deviation as video (custom event/method surface, not `HTMLMediaElement`); listed here only for cross-reference since video has no web counterpart but audio does | lynx-stack/packages/web-platform/web-elements/src/elements/XAudioTT/XAudioTT.ts |
| Text-selection copy-to-clipboard | Long-press select-text gesture on `<text>`/`x-text` shows a native system menu with "Copy" (Android) / "Copy"+"Select All" (iOS `canPerformAction:`); writes selected substring as plain text to OS clipboard | Extended | Partial | Standard browser behavior gives copy *and* paste *and* `copy`/`cut`/`paste` DOM `ClipboardEvent`s automatically; Lynx implements only the "copy selected text" system-menu action natively in UI code, with no scriptable `clipboard-write`/`clipboard-read`, no `cut`, and no dispatched JS event on copy. lynx-vello should replicate at minimum the same native "Copy" selection-menu behavior for text (via OS clipboard API per platform: `arboard`/platform clipboard crate), matching Lynx's UX rather than adding a full W3C Clipboard API surface Lynx itself lacks | lynx/platform/android/lynx_android/src/main/java/com/lynx/tasm/behavior/ui/text/AndroidText.java (lines ~1126-1163, `performCopy`/`copyToClipboard`); lynx/platform/darwin/ios/lynx/ui/text/LynxTextView.m (lines ~617-639, `copy:`/`canPerformAction:`) |
| Clipboard paste / cut | Any paste-into-clipboard or cut-from-selection API | — | No | No Lynx-authored paste or cut code found anywhere (grep for `paste`/`Paste` across `core/`, `platform/android`, `platform/darwin` returns zero Lynx-implementation hits, only `UIPasteboard`/comment references). `x-input`/`x-textarea` get OS paste for free by wrapping native text-editing widgets (`AppCompatEditText` Android), not via any Lynx clipboard code. lynx-vello gets the same "for free" behavior only if its text-input implementation routes through a real native text-input widget/IME on each platform; if lynx-vello renders its own custom text editor (likely, given vello/parley-based rendering), it must explicitly wire OS paste (and ideally cut) into that custom editor since Lynx does not model this as an app-facing feature to mirror beyond "it works because native widgets are used" | lynx/platform/android/lynx_xelement/lynx_xelement_input/src/main/java/com/lynx/xelement/input/LynxEditText.kt (extends `AppCompatEditText`); lynx/platform/darwin/ios/lynx_xelement/input/LynxUIBaseInput.m; grep result (no paste hits) across lynx/core, lynx/platform/android, lynx/platform/darwin |
| Generic embedder clipboard hook | `GetClipboardData`/`SetClipboardData` virtual hooks on the headless/windowless renderer C API, for embedding scenarios without a native mobile UI shell (e.g. CI/testing/desktop embedding) | Rare | N/A (host-provided) | Not a DOM/CSS feature — a host-callback abstraction so an embedder can supply clipboard data; unrelated to the text-selection copy UX above. lynx-vello, if it exposes an embeddable/headless mode, should offer an equivalent host-callback trait rather than assuming a specific OS clipboard API is always available | lynx/platform/embedder/public/lynx_windowless_renderer.h (lines ~131-149, 272-273); lynx/platform/embedder/public/capi/lynx_windowless_renderer_capi.h (lines ~176-193); lynx/platform/embedder/windowless/lynx_ui_renderer_windowless.cc (lines ~197-208) |
| Scriptable/Lepus-facing Clipboard API (e.g. `NativeModules.clipboard`, `lynx.getClipboardData()`) | Any JS/Lepus-callable module to read or write the system clipboard from application code | — | No | Confirmed absent engine-wide: no such module registered under `core/` (native module registry) or exposed via ReactLynx (`lynx-stack/packages/react`); the only clipboard-adjacent hit in `packages/react` (`testing-library/dist/pure.js`, referencing `ClipboardEvent`) is jsdom's bundled DOM type polyfill for the test environment, not a Lynx API. If ReactLynx apps need scripted clipboard access they must use a custom native module (out of scope for core behavior parity) — no gap to fill for baseline compatibility, but note for future custom-native-module support in lynx-vello | lynx-stack/packages/react/testing-library/dist/pure.js (lines 13492-14211, jsdom `ClipboardEvent` shim only); grep result across lynx-stack/packages/react and lynx-stack/packages/web-platform (no other hits) |

**W3C divergence flags:**
- `<video>` is not `HTMLMediaElement`-compatible in any respect (custom queued-command methods instead of direct property/method access, custom event names, no `<source>`/track children, no promise-returning `play()`). This is an intentional Lynx design choice, not a bug — lynx-vello should replicate **Lynx's** API surface for ReactLynx compatibility, not the W3C `<video>` API.
- Clipboard "copy" is implemented as an ad-hoc native text-selection menu action, not the W3C Clipboard API / `ClipboardEvent`s (`copy`/`cut`/`paste` events with `clipboardData`, async `navigator.clipboard.writeText/readText`). Since Lynx itself never implements the W3C model here, there is no "Lynx quirk vs. W3C standard" conflict to resolve in the way z-index is — this is simply a much narrower feature (system copy-menu action only) that lynx-vello should match at the same narrow scope, while being free to layer a fuller OS-clipboard integration under the hood as an implementation detail (not exposed to scripts) if useful for text-input paste support.

---

### Image Resource Loading Pipeline

Native Lynx's `<image>` (`x-image`/`XImage` in web-platform) does **not** route through the generic `LynxResourceLoader`/`clay/net/loader` machinery examined first (`lynx/core/public/lynx_resource_loader.h`, `lynx/core/resource/lynx_resource_loader_android.cc`, `lynx/core/resource/lynx_resource_loader_darwin.mm`). That path only ever handles `kAssets`/`kExternalJs`/`kLazyBundle`/`kFrame`/`kExternalByteCode` resource types — `LynxResourceType::kImage` is defined in `lynx/core/public/lynx_resource_loader.h` but `LynxResourceLoaderDarwin::LoadResourceInternalSync` (`lynx/core/resource/lynx_resource_loader_darwin.mm:280-356`) has no case for it and falls through to `"Unsupported type."`. Likewise `clay/net/loader/*` (`resource_loader.h`, `resource_loader_factory.cc`, `data_image_loader.cc`) is a separate, older Skia-era abstraction (only handles `data:` URIs and a generic byte-loader interface) that is not what backs the `<image>` element's `src`/`placeholder` in the current Android/iOS UI stack. Image loading is instead a **self-contained per-platform subsystem**: `LynxImageManager`/`LynxImageLoader`/`ILynxImageService` (Android, Fresco-backed) and `LynxUIImage`/`LynxImageManager`/`LynxImageLoader` (iOS, its own `LynxURL`/image-service abstraction), both ultimately delegating to an embedder-registered fetcher (`LynxMediaResourceFetcher` / `LynxGenericResourceFetcher` on Android, `LynxImageFetcher`/generic fetcher on iOS) with a default in-house implementation (Fresco on Android; no default iOS implementation was located, host app must supply `imageFetcher`/`genericResourceFetcher`). web-platform (`lynx-stack/packages/web-platform/web-elements/src/elements/XImage/*`) sidesteps all of this by delegating entirely to the browser's native `<img>` element — no custom Rust/TS resource loader, decode thread, or cache exists in `web-core`; HTTP fetch, HTTP caching, and image decode are 100% the browser's job. This is the biggest architectural gap for lynx-vello: with no browser underneath, lynx-vello must build the equivalent of Fresco/UIImage's fetch+decode+memory-cache+disk-cache pipeline itself (a natural fit for a Rust `image`/`zune-image`-based decoder plus an httpc + LRU cache, decoding off the render thread and handing vello-renderable textures back).

Key architectural facts (native): request lifecycle is driven by a dirty-flag diff (`SRC_CHANGED`, `PLACEHOLDER_CHANGED`, `MODE_CHANGED`, `BLUR_RADIUS_CHANGED`, `AUTO_SIZE_CHANGED`, `DOWN_SAMPLING_SCALE_CHANGED`, `REGION_TO_DECODE_CHANGED`, etc., `lynx/platform/android/.../LynxImageManager.java:81-107`) so a prop update or layout-size change re-issues a fetch only for the changed aspect. `src` and `placeholder` are **two independent, concurrently-issued requests** with independent listeners (`mSrcLoadListenerInner` / `mPlaceHolderListener` on Android; `requestImage:_src` + `requestImage:_placeholder` fired together on iOS, `lynx/platform/darwin/ios/lynx/ui/image/LynxUIImage.mm:654-658`) — there is no "try src, fall back to placeholder on error" logic in native; placeholder is purely an interim visual shown until `src` succeeds, and once `src` succeeds any later/racing placeholder result is discarded (`onSuccess` checks `requestInfo.getUrl() == mCurImageRequest.getUrl()` on Android; on iOS the completion block explicitly returns early for a placeholder result once `strongSelf.image` is already set — `LynxUIImage.mm:812-817`, and `LynxImageManager.mm:79-82` on the newer iOS image-service path literally states "If source image is loaded, placeholder image is not needed to be displayed"). **No automatic retry policy exists anywhere in native** (`ImageErrorCodeUtils.java`, `ImageUrlRedirectUtils.java`, `LynxImageService.java`, all iOS image files were grepped for "retry" — the only "retry" hits are `AutoSizeImage`'s unrelated `mNeedRetryAutoSize` layout re-measure flag); a failed load surfaces once as an `error` event and nothing else re-fires it unless the app resets `src`.

`auto-size` triggers a genuine **post-decode relayout**: `AutoSizeImage.measure()` (`lynx/platform/android/.../image/AutoSizeImage.java`) returns the *previous/placeholder* measured size until the real bitmap dimensions are known, then `justSizeIfNeeded()` calls `markDirty()`/relayout once decode completes and the intrinsic aspect ratio differs meaningfully (>0.05) from the current box — i.e. native Lynx has the same "layout jank on late-arriving intrinsic size" behavior as an `<img>` without explicit `width`/`height`, and a bitmap-size cache (`ILynxViewRuntimeCacheManager.setBitmapSizeCache`) is used to avoid the jank on repeat mounts of the same URL. web-platform sidesteps this entirely by keeping `auto-size` a pure-CSS affair (`x-image.css:55-81`: `display:contents` + `width/height: inherit`/`max-width/max-height:100%` on the inner `<img>`), relying on the browser's native intrinsic-size layout — no JS remeasurement needed.

lynx-vello keeps the engine out of it and puts the Fresco/UIImage equivalent
where native puts it: behind the embedder-supplied fetcher. Fetch, decode,
memory cache, disk cache and eviction are the `ResourceFetcher`'s — the seam
native reaches through `LynxMediaResourceFetcher`/`LynxImageFetcher`, placed
one layer lower so the engine never owns a byte. `crates/bobcat-resources` is
the reference implementation of that seam, and what both shipped embedders
use: platform decoding only (ImageIO, gdk-pixbuf, the browser's `createImageBitmap` and
`ImageDecoder` in the Render Worker — no codec is compiled in), a memory tier for bitmaps under a byte budget with the
frame's working set pinned, a disk tier for fetched bytes with HTTP freshness
and revalidation, a MIME-keyed preprocessing pipeline, and native's default
"decode to the view size" as the engine's `ImageSizeHint`: the frame reads
each image with the size it draws it at, and a bitmap far larger than its draw
is re-decoded at that size. The prefetch API row below maps to
`LynxView::prefetch_images`; the bitmap-size cache is the fetcher's remembered
intrinsic size, answered inline on a second request.

Animated GIF, APNG and WebP play wherever a URL picture is drawn — a CSS
image, and an `<image>`'s `placeholder` (`docs/picture-source-design.md`,
"Animated images", step 4a): automatically, for the loop count the file
states, on one playhead per URL shared by every draw, advancing only while
drawn and never skipping a frame, with a stated delay of 10 ms or less played
as 100 ms. An `<image>` whose own `src` loads animated presents a picture of
its own and plays it on a playhead of its own under native's policy (step
4b): `loop-count` (absent, zero, negative or not a number is forever; the
file's own count is not read) and `autoplay` (on unless `"false"`), read when
the `src` loads, the four UI methods, and `startplay` (before `load`),
`currentloopcomplete` and `finalloopcomplete` with empty details. Its frames
are the URL's, decoded once by the same store; only the playhead is the
element's. The URL image service says a loaded URL animates
(`ImageStatus::Bitmap`'s `animated`), and the document's thread asks the host
for the playback with `terminus::link::PlaybackRequest`, whose loop reports
come back as `ImageEvent::Playback`. Frames come from the platform's
decoder: `ImageIO` on macOS and WebCodecs' `ImageDecoder` in the browser decode
each by index; gdk-pixbuf on Linux, and a browser without `ImageDecoder`,
answer one frame, so an animated file there shows its first frame. The policy is `vant::image::animation`; the frame
store, its window of decoded frames and the timer that wakes the host at the
next frame are `bobcat-resources`'s. A CSS image playing the file's count
rather than looping forever is a deliberate deviation from native Lynx
(`docs/tracking/deviations.md`).

A `<video>` is ruling 8's smallest useful element (`docs/picture-source-design.md`,
"Video", step 6): `src`, `loop`, `muted` and `object-fit`; the `play` and
`pause` UI methods; and the `firstframe`, `ended` and `error` events with
native's details. It presents a picture of its own and opens it paused on
its first frame, as both platforms do: nothing plays until `play`. The
platform's player fills the picture (`vant::media::Media`, served by
`bobcat-resources`' `src/media/`): AVFoundation on macOS (`AVAssetReader`
frames as CPU pixels, timed by an `AVSampleBufferRenderSynchronizer` its
audio renderer drives), the page's `HTMLVideoElement` in the browser (its
`VideoFrame`s transferred to the Render Worker and copied with
`copyExternalImageToTexture`), and none on Linux, where every open fails as
the element's `error`. A source the player cannot read itself — a registered
resource, a `data:` URL — is fetched by the resource system and handed over
as bytes. A video no view draws keeps playing and publishes no frames.

The replaced-content handoff is one `terminus` primitive and one service.
`Document::set_picture` puts on a replaced box the picture it presents — a
URL the paint walk presents to the store, or a picture one element owns —
with its natural size, invalidating the node-to-root layout-cache path when
that size moves; the element above `terminus` decides both. It learns a URL's
outcome from the URL image service: `Document::request_image` asks for a URL
once and answers its `ImageStatus`, and `Document::apply_image_events`
answers each source a batch of reports settled. A frame before the URL loads
paints no image and lays out at the size the box was given. Native's bitmap-size cache — a second mount of a known URL publishing its
natural size in the commit that creates the node — is now the store's to
provide, since only the store knows what it has already decoded.

The Lynx `<image>` element surface is implemented in `bobcat_core`'s
`tree::image` as far as `src`, `placeholder`, `mode`, `auto-size`,
`blur-radius` and the `load`/`error` events (2026-09-06 and 2026-09-17),
and the animated-image surface (`loop-count`, `autoplay`, the four animation
methods and the three events, step 4b); `cap-insets` remains unimplemented.
It runs over the W3C `<img>` paint path: natural size into
layout,
`object-fit`/`object-position`/`image-rendering` at paint. The natural size
must not be encoded as `contain-intrinsic-size`, because natural replaced size
is content data rather than CSS size containment — note that `tree::image`'s
`contain: size` says the *inverse* and declares no `contain-intrinsic-size`:
it is how Lynx's own rule that an `<image>` box is never bitmap-sized reaches
a layout engine that would otherwise size a replaced leaf from its pixels.

Implementation note (2026-09-06): `bobcat_core`'s `tree::image` defines the
`image` tag as a `terminus::link::CustomElement` observing `src` alone and reflecting it
into `Document::set_image_source`, with an empty value and a removed attribute
both meaning no source — web-core relays `newval || placeholder` to its inner
`<img>`, which with no placeholder is the same case, and native refuses to
build a request for an empty URL. Nothing is trimmed, resolved or validated:
the registry keys on the raw string the page wrote, and resolving it against a
base URL is the embedder's. The source binds on write, which is itself what
asks the host for it, so an `<image>` needs no plumbing the `url(…)` layers
did not already have. Its UA rules are `box-sizing: border-box` (the common
block `web-elements` opens with, and native's own default), a `display: flex`
that pins `web-elements`' exclusion of `x-image` from the
`defaultDisplayLinear` toggle list, `contain: size`, and `image > * { display:
none; }`. That last one merely *ties* on specificity with `view`'s,
`wrapper`'s, `scroll-view`'s and `list`'s own `display` rules, so it wins by
being assembled last in the sheet and `nothing_inside_an_image_generates_a_box`
is the tripwire for that ordering. A `text`/`inline-text` child
was the one exception the sheet could not reach while `display: -lynx-text`
was UA-important, until 2026-10-15 (the value was removed on 2026-10-17, and a
text is a paragraph by its element kind); it is hidden like any other child
now, and a `src` masks every child anyway, since `terminus` hides every child of a
replaced box. Two enabling changes landed with it: `seldon`'s `compute_leaf_layout`
suppresses the natural aspect ratio under size containment (it otherwise fills
a missing axis before containment is consulted), and `terminus`'s `free_node`
unbinds a freed node from the image registry — without which a load completing
after its element was dropped reached `set_natural_size`'s stale-id panic.

Implementation note (2026-09-17): `terminus` now carries the second source a
placeholder needs, under the native race-and-lock model this table's
`src/placeholder concurrency model` row records and the user ruled for on
2026-09-17 (over web-core's error-fallback model).
`Document::set_image_source` takes an `ImageRole` naming which of the two it
writes — one setter, not a pair — and both roles bind on write, which is what
asks the host for them, so the two requests are concurrent and neither is
sequenced behind the other's failure. What the
element draws is its own source while that is loaded, the placeholder
otherwise, and its natural size always names that same bitmap — so a loaded
`src` permanently suppresses the placeholder (iOS `LynxImageManager.mm:79-82`),
a failed `src` leaves the placeholder showing, and swapping `src` blanks the
element until the new URL reports, as native does. `terminus` also produces what a
`load`/`error` needs: `Document::apply_image_events` returns an `ImageOutcome`
per element whose *own* source settled, and `Document::set_image_source`
returns one when it binds a URL this document had already settled — the case
no report will ever repeat, which is this engine's answer to native's
bitmap-size cache. A placeholder produces no outcome.

Implementation note (2026-09-17, the events): the dispatch is wired, following
web-core per the 2026-09-17 ruling. Both outcomes are queued rather than
dispatched where they form — one of the two producers is the `image`
component's own reaction, which runs inside the `__SetAttribute` that wrote
the `src` — and the batch is delivered by an entry of its own, posted the way
`contentvisibilityautostatechange` is: `Page`'s epilogue asks
`has_component_events()` (the queue the image and dialog components share)
after its commit, or after it held that commit for the painter's next frame
post (an entry of image reports alone, 2026-12-11,
`crates/bobcat-core/docs/painter.md`), and queues one fresh entry, behind
every job already queued, with an epilogue of its own. A listener
therefore never runs inside the entry that bound the source, and what it
mutates is committed by the delivery entry — which is what a browser does,
since an `<img>`'s `load` is a task even for a URL the cache already holds. A
one-bit latch on the page keeps that one entry per batch; it is cleared before
the drain, so an event a listener queues (a `load` handler writing a `src`
this document has already settled) is a batch of its own and gets an entry of
its own. `load` carries
`{width, height}` — the *intrinsic* pixel size, web-core's
`naturalWidth`/`naturalHeight` (`XImage/ImageEvents.ts:44-58`) — and `error`
carries `{}`. Both are non-bubbling, as web-core mints them
(`web-elements/src/elements/common/commonEventInitConfiguration.ts`), which
the `bubbles` flag every dispatch now carries into the realm expresses
generally. Neither detail is JSON: a `load` crosses as the W3C payload
`DETAIL_EMPTY` with two extras, `width` and `height`, which the realm makes its
Lynx `detail` (2026-10-13), and an `error` as `DETAIL_EMPTY` alone, on the same one
`__BobcatDispatchEvent` export a routed input event uses; see
[dom-events.md](dom-events.md). Their `timestamp` is the newest reading of the
view's timeline the main thread has been handed — a frame post's `now` or a
vsync's — because the timeline is read on the painting side, where the frame
clock is, and a source settles between frames. Same clock, same epoch, one
frame of staleness at most; before the first frame it is the time origin. Events fire for
`src` alone, which follows from the placeholder model above; the differences
from web-core that leaves are in [deviations.md](deviations.md).

Implementation note (2026-11-15, `docs/picture-source-design.md` step 3):
the `terminus` halves of the two notes above moved to `bobcat-core`, with no
change of behaviour. `terminus` no longer has `ImageRole`, `ImageOutcome`,
`set_image_source`, `set_image_document` or `image_source`: a replaced box
presents one picture at one natural size (`Document::set_picture`), and the
registry is offered as a URL image service with no element in it
(`Document::request_image`, `Document::image_status`,
`Document::insert_image_document`, and the `(source, ImageStatus)` pairs
`Document::apply_image_events` answers). `bobcat-core`'s
`tree::image_sources` (`ImageSources`) holds each `image` and `svg`
element's sources and who names each URL, presents `src` while it is loaded,
else a loaded `placeholder`, else whichever it names, at that picture's
natural size, and produces the `ImageOutcome` a `load` or `error` is built
from: at the write for a URL the document already settled, and from the
report otherwise. The record of a freed element goes in its component's
`CustomElement::freed`; the box's hold on a document handed over as bytes
goes in `terminus`'s `free_node`.

Implementation note (2026-09-17, the attribute half): `tree::image` now
observes `src`, `placeholder` and `blur-radius`, and matches `mode` and
`auto-size` as UA attribute selectors. `placeholder` is relayed exactly as
`src` is — same "an empty value names nothing" rule, nothing trimmed or
resolved — because in the native model it is a second concurrent request
rather than a fallback. `mode`'s three non-`fill` literals become
`object-fit: contain`/`cover`/`none`, case-sensitively, which is how web-core
writes them. `auto-size` is
`image[auto-size]:not([auto-size="false"]) { contain: none; max-width: 100%;
max-height: 100%; }`: the `:not()` covers `__SetAttribute`'s stringified
JavaScript `false` (`packages/bobcat-element/src/element-papi.ts:1377-1385`),
and the two maxima are what keeps a ratio-transferred main size inside the
parent. `blur-radius` is a `filter: blur(…)` presentational hint over the raw
attribute value, removed before each write because
`Document::set_presentational_hint` treats an unparsable value as a no-op and
would otherwise keep the previous radius. Since PR #273 that filter paints as
an offscreen bake of the whole element — background and border included, ink
overflowing the box — where both references blur the bitmap alone; ruled
2026-09-20 to stay so until a bitmap-only blur lands separately.
Every native-vs-web-core conflict the surface raised is recorded in
[deviations.md](deviations.md) under Components. The `auto-size` rule depends
on `seldon`'s `determine_flex_base_sizes` handing a stretched item's cross size
to the measurement that produces its flex base size (css-flexbox-1 §9.8 with
§9.2 step B, PR #287), without which an `auto-size` image in a parent that
stretches it reported its own pixels' main size.

`mode` (object-fit) is a direct, already-standards-aligned mapping in all three implementations: Android `ScalingUtils.ScaleType` (`FIT_XY`/`FIT_CENTER`/`CENTER_CROP`/`CENTER`, `lynx/platform/android/.../image/ScalingUtils.java`), iOS `UIViewContentMode` (`ScaleToFill`/`ScaleAspectFit`/`ScaleAspectFill`/`Center`, `LynxConverter (UIViewContentMode)` in `lynx/platform/darwin/ios/lynx/ui/image/LynxUIImage.mm:2063-2081`), and web-platform literally emits CSS `object-fit: fill/contain/cover` plus a `position:absolute` no-scale rule for `center` (`lynx-stack/packages/web-platform/web-elements/src/elements/XImage/x-image.css:38-53`). There is no Lynx equivalent of CSS `object-fit: scale-down` or `none` (as distinct from `center`) in any of the three stacks — a small, low-risk feature gap, not a divergence.

`cap-insets` (9-patch/9-slice stretching, `lynx/platform/android/.../image/NinePatchHelper.java`, `LynxNinePatchImageProcessor.m` on iOS) has no representation at all in web-platform's `x-image` — it is a native-only, non-W3C feature; the closest CSS primitive is `border-image-slice`/`border-image-width`/`border-image-repeat`, which only stretches border regions (not arbitrary interior tiling the way Lynx's cap-insets can), so a literal port isn't possible — lynx-vello should implement 9-slice compositing directly in the paint layer rather than trying to force it through a `border-image` shim.

Two real, per-platform default divergences worth flagging as risk (not clean W3C-vs-Lynx divergences, but native-Lynx internal inconsistency lynx-vello should normalize away by picking one behavior): (1) iOS's `LynxConverter (UIViewContentMode) toUIViewContentMode:` treats a *null* mode string as `aspectFill`/cover (`LynxUIImage.mm:2065-2080`), whereas the component's own `initProperties` default and Android's default are both `fill`/`FIT_XY`/`ScaleToFill` (`LynxUIImage.mm:284`, `LynxImageManager.java:134`) — i.e. `<image>` with no `mode` attribute renders as `fill` on both platforms in practice, but any other native code path that reuses that converter with a genuinely-nil value would silently diverge to `cover`. (2) `placeholder` reset semantics changed under a fix-flag (`enableImagePlaceholderResetFix`) so that clearing `placeholder` while `src` has already loaded does *not* blank the image (`LynxUIImage.mm:1314-1348`) — a subtlety worth matching exactly since it affects what a consumer sees mid-transition.

Lifecycle events are simply named `load` and `error` everywhere (Android: `LynxImageManager.EVENT_LOAD`/`EVENT_ERROR = "load"/"error"`, `lynx/platform/android/.../image/LynxImageManager.java:229-231`; iOS: `kLynxImageEventLoad`/`kLynxImageEventError`, `lynx/platform/darwin/ios/lynx/ui/image/LynxImageManager.mm:12-13`; web-platform: native DOM `load`/`error` events teleported 1:1 from the inner `<img>`, `lynx-stack/.../XImage/ImageEvents.ts:21-62`) — these are the ReactLynx `bindload`/`bindload`-equivalent hooks (JSX prop is `bindload`/`binderror`, mapped through the standard Lynx event-binding layer, not something image-specific). `load` detail payload is `{width, height}` (decoded/natural pixel dimensions) on all three platforms; `error` detail is `{errMsg, error_code, lynx_categorized_code}` on native (categorized via `ImageErrorCodeUtils.checkImageExceptionCategory`, buckets: user/design 1000s, network 1100s, decode/pic-source 1200s) vs. an empty `{}` detail on web-platform (browser doesn't expose a categorized decode-error code to JS) — lynx-vello should still emit `{}`-shaped detail by default for web-compat, and add categorized codes as an additive superset for native-parity consumers. Animated-image (GIF/WebP/APNG) loop-count and `startplay`/`currentloopcomplete`/`finalloopcomplete` custom events are native-only (Fresco `AnimatedDrawable2` callbacks, `LynxImageManager.java:439-461`); web-platform has no code for these at all (relies on native GIF looping in `<img>`, which has no equivalent lifecycle hooks) — a Lynx-only extension lynx-vello can only support via its own animated-codec + timer loop, not by any browser-standard mechanism.

Prefetch (`lynx.prefetchImage`/priority+cache-target API) exists only on Android (`LynxImageService.prefetchImage`, disk vs. bitmap cache target, `Priority.LOW/MEDIUM/HIGH`, `lynx/platform/android/lynx_service/lynx_service_image/.../LynxImageService.java:268-350`) with no equivalent found on iOS or web-platform in this pass — treat as Extended/Android-only, implement in lynx-vello's cache layer as a generic "warm the cache for this URL" op regardless of platform origin.

**W3C divergence flags:**
- `cap-insets` (9-slice) has no direct CSS equivalent (`border-image-slice` is the closest but semantically narrower — border-only, not arbitrary interior stretch). Not a "Lynx does it wrong" situation, just an extension with no standard mapping; implement natively rather than forcing a CSS shim.
- No genuine other Lynx-vs-W3C semantic divergence found in this subsystem: `object-fit` mapping, relative-URL resolution against the template's own base URL, and `load`/`error` event semantics are all already W3C/DOM-aligned in both native and web-platform Lynx. This subsystem is lower-risk for the "diverges from web platform" concern than most other Lynx built-ins.

| Item | Description | Tier | W3C-compliant? | Deviation & what we should do instead | Source refs |
|---|---|---|---|---|---|
| Resource-loader bypass for images | `<image>` src/placeholder never goes through `LynxResourceLoader`/`clay/net/loader`; it's a dedicated per-platform image subsystem | Core | N/A (impl detail) | — | `lynx/core/public/lynx_resource_loader.h`; `lynx/core/resource/lynx_resource_loader_darwin.mm:280-356` (no `kImage` case); `lynx/clay/net/loader/resource_loader.h`, `data_image_loader.cc` |
| Android fetch/decode/cache backend | `LynxImageManager` → `LynxImageLoader` → `ILynxImageService` (default impl = Fresco: `ImagePipeline.fetchDecodedImage`, `MemoryCache`, disk cache via Fresco) | Core | N/A | — | `lynx/platform/android/lynx_android/.../image/LynxImageManager.java:75-479`; `LynxImageLoader.java`; `lynx/platform/android/lynx_service/lynx_service_image/.../LynxImageService.java:124-191` |
| iOS fetch/decode/cache backend | `LynxUIImage`/`LynxImageManager` → `LynxImageLoader` → embedder-supplied `imageFetcher`/generic fetcher; no default in-repo decoder found | Core | N/A | — | `lynx/platform/darwin/ios/lynx/ui/image/LynxUIImage.mm:654-933`; `LynxImageManager.mm:15-138` |
| web-platform fetch/decode/cache backend | Delegates 100% to native `<img>` (browser HTTP cache + image decoder); no custom Rust/TS loader in web-core | Core | Yes (uses browser exactly as spec'd) | lynx-vello has no browser, must build this layer itself (decode off render thread, LRU memory + disk cache, GPU-uploadable output for vello) | `lynx-stack/packages/web-platform/web-elements/src/elements/XImage/ImageSrc.ts`; grep of `web-core` found no resource/loader abstraction for media |
| Request dirty-diffing | Prop/layout changes tracked via bitflags; only the changed aspect (`src`, `placeholder`, `mode`, `blur-radius`, layout size, region-to-decode…) re-triggers a fetch | Core | N/A | — | `lynx/platform/android/.../image/LynxImageManager.java:81-107, 943-1015` |
| src/placeholder concurrency model | `src` and `placeholder` are fetched **concurrently as independent requests**; whichever succeeds/last-wins is shown, with `src` success permanently suppressing a still-racing `placeholder` result | Core | N/A (no DOM `<img>` "placeholder" concept) | — | `lynx/platform/android/.../image/LynxImageManager.java:339-437` (URL-match guards in `onSuccess`); `lynx/platform/darwin/ios/lynx/ui/image/LynxUIImage.mm:654-658, 812-817`; `LynxImageManager.mm:76-90` |
| web-platform src/placeholder model | Placeholder is only used as **initial `src` value + error fallback** (browser's native image `error` event swaps `src` back to `placeholder`), not raced concurrently | Extended | Partial (simple, but diverges from native's race semantics — a `src` that later 404s reverts to placeholder on web but stays failed on native) | For ReactLynx compat, prefer native's race-and-lock model (never regress from a loaded `src` back to placeholder), not the simpler web-platform fallback | `lynx-stack/packages/web-platform/web-elements/src/elements/XImage/ImageSrc.ts:54-60` |
| Retry policy | None. A single failed fetch/decode emits one `error` event; no automatic backoff/retry anywhere in native or web-platform | Core | N/A | — | Verified via grep: no "retry" logic in `ImageErrorCodeUtils.java`, `ImageUrlRedirectUtils.java`, `LynxImageService.java`, or any iOS `ui/image/*.mm` file |
| `auto-size` relayout-on-decode | Shadow node returns provisional size, then `justSizeIfNeeded()` triggers `markDirty()`/relayout once real intrinsic dimensions arrive and differ >5% in aspect ratio from current box; bitmap-size cache avoids repeat jank | Core | Partial (same jank class as `<img>` w/o explicit dimensions; W3C has no "auto-size" concept, this is Lynx-only sizing-to-intrinsic behavior) | Implement as: measure with placeholder/last-known size, relayout once real decode completes, cache last-known intrinsic size per URL to avoid repeat jank on remount | `lynx/platform/android/lynx_android/.../image/AutoSizeImage.java:56-217`; web equivalent purely CSS, no relayout logic: `lynx-stack/.../XImage/x-image.css:55-81` |
| `mode` → object-fit mapping | `aspectFit→contain`, `aspectFill→cover`, default/`scaleToFill`→`fill`, `center`→no-scale/native-size-centered (not exactly CSS `object-fit:none`, closer to `object-fit:none` + `object-position:center`) | Core | Yes | — | `lynx/platform/android/lynx_android/.../image/ScalingUtils.java:40-137`; `lynx/platform/darwin/ios/lynx/ui/image/LynxUIImage.mm:41-46, 2063-2081`; `lynx-stack/.../XImage/x-image.css:6-53` |
| iOS null-mode default divergence | `LynxConverter toUIViewContentMode:` treats nil as `aspectFill`(cover), but component's actual default (`initProperties`) and Android's default are both `fill` | Core | N/A (internal inconsistency, not W3C-related) | Pick one canonical default (`fill`, matching CSS/HTML `<img>` default `object-fit:fill`) and apply everywhere; do not special-case a "null" mode to cover | `lynx/platform/darwin/ios/lynx/ui/image/LynxUIImage.mm:284, 2065-2080` |
| `cap-insets` (9-slice/9-patch) | Interior-preserving edge-stretch, similar to Android 9-patch drawables | Extended | No — no CSS primitive covers arbitrary interior 9-slice (only `border-image-slice` for border regions) | Implement as native paint-time 9-slice compositing in lynx-vello's image draw path; do not attempt to force through `border-image` | `lynx/platform/android/lynx_android/.../image/NinePatchHelper.java`; `lynx/platform/darwin/ios/lynx/ui/image/LynxNinePatchImageProcessor.m`; not present in web-platform `x-image.css` at all |
| `blur-radius` | Gaussian blur post-processor applied to decoded bitmap (native) vs. CSS `filter: blur()` custom-property (web-platform) | Extended | Yes (web-platform maps directly to CSS `filter: blur`) | — | `lynx/platform/android/.../image/LynxImageManager.java:1063-1072` (`ImageBlurPostProcessor`); `lynx/platform/darwin/ios/lynx/ui/image/LynxBlurImageProcessor.m`; `lynx-stack/.../XImage/ImageSrc.ts:40-46`, `x-image.css:20-29` |
| `region-to-decode` | Decode only a sub-rect of the source image (perf optimization) | Rare | N/A (no W3C image-decode-region concept) | Implement as an optional decode-time crop parameter in lynx-vello's decoder if perf profiling shows need; otherwise skip for v1 | `lynx/platform/android/lynx_android/.../image/LynxImageManager.java:1073-1075, 1562-1567`; iOS `regionToDecode`/`LynxImageRegionToDecode`, `LynxUIImage.mm:268, 920-922` |
| Down-sampling / resize-to-view-size | Default: image is decoded downsampled to view size (`ResizeOptions`) unless `disable-default-resize`/`auto-size`/`enable-resource-hint` is set | Core | N/A (perf optimization, no W3C parallel — browsers do their own internal downsampling opaquely) | Decode-time downsample to display size by default in lynx-vello too (perf-critical for memory), with an escape hatch matching `disable-default-resize` | `lynx/platform/android/lynx_android/.../image/LynxImageManager.java:1040, 948-952` |
| Animated image loop-count & play events | `loop-count`, `pauseAnimation`/`resumeAnimation`/`stopAnimation`/`startAnimate` UI methods; `startplay`/`currentloopcomplete`/`finalloopcomplete` custom events | Extended | N/A (native-only extension; browsers auto-loop GIF/APNG with no scripting hooks) | **Implemented** (steps 4a and 4b): platform frames, `vant`'s `Playhead` under `PlayPolicy` with the four `Control`s, `bobcat-resources`' frame store, per-picture playheads, slots, loop reports and timer; URL pictures on the file's own count, an `<image>`'s `src` on a picture and playhead of its own under `loop-count` and `autoplay` (`crates/bobcat-core/src/main/tree/image.rs`, `image_sources.rs`). The compiled `react-animated-image` card checks the events and two methods end to end on macOS (`crates/bobcat-source/tests/reactlynx_runtime.rs`); elsewhere the platform decoder answers one frame and nothing plays. Deviations from native and web-core: [deviations.md](deviations.md) | `lynx/platform/android/lynx_android/.../image/LynxImageManager.java:78-79, 439-461, 773-803`; `lynx/platform/darwin/ios/lynx/ui/image/LynxUIImage.mm` (`loopCount`, `handleAnimatedImage`) |
| `load`/`error` event names & payload | Event names are literally `"load"`/`"error"` on all platforms; `load` detail = `{width, height}`; native `error` detail additionally has `error_code`/`lynx_categorized_code` (web-platform's is empty `{}`) | Core | Yes (mirrors DOM `<img>` `load`/`error` events) | **Implemented 2026-09-17** as web-core's shape: `load` detail `{width, height}` from the intrinsic size, `error` detail `{}`, both non-bubbling, both for `src` alone. Categorized native error codes stay unimplemented — nothing below this layer produces one, since a failure reaches the engine as `ImageReports::failed` with no reason at all | `lynx/platform/android/lynx_android/.../image/LynxImageManager.java:229-231, 1405-1428`; `lynx/platform/darwin/ios/lynx/ui/image/LynxImageManager.mm:12-13, 91-111`; `lynx-stack/.../XImage/ImageEvents.ts:21-62` |
| Error categorization | Errors bucketed into `USER_OR_DESIGN`(1000s)/`NET`(1100s)/`PIC_SOURCE`(1200s) ranges for telemetry | Extended | N/A | Adopt similar buckets (network/decode/user-config) for lynx-vello's own error reporting/telemetry hooks | `lynx/platform/android/lynx_android/.../image/ImageErrorCodeUtils.java:20-116` |
| Relative URL resolution | `./relative.png` resolved against the template's own bundle URL (not app/document URL) | Core | Yes (matches relative-URL-against-base-URL semantics, just using the template as "document") | — | `lynx/platform/android/lynx_android/.../image/ImageUrlRedirectUtils.java:89-131` |
| URL redirect/interception hook | Embedder-registrable `ImageInterceptor`/`LynxMediaResourceFetcher.shouldRedirectUrl` to rewrite `src`/`placeholder` before fetch (e.g. CDN rewriting, `res:///name` → `res:///id` resolution) | Extended | N/A | Provide an equivalent pre-fetch URL-rewrite hook in lynx-vello's resource-loader trait | `lynx/platform/android/lynx_android/.../image/ImageUrlRedirectUtils.java:19-49`; `LynxImageMediaFetcherProxy.java:35-46` |
| `data:` URI images | Handled as a distinct, synchronous-capable loader branch (base64 decode), bypassing network entirely | Core | Yes (`data:` URI is a web standard) | — | `lynx/clay/net/loader/data_image_loader.cc:13-115` (older Skia path; confirms `data:image/*;base64,` handling exists in-tree even if not the active `<image>` path) |
| Image prefetch API | `lynx.prefetchImage(uri, {priority, cacheTarget})` — warms disk or bitmap cache ahead of render, found only in Android's `ILynxImageService` | Extended | N/A | Implement a generic "warm cache for URL" op in lynx-vello regardless of call-site platform | `lynx/platform/android/lynx_service/lynx_service_image/.../LynxImageService.java:268-350` |
| Memory-cache hit reporting | `origin == IMAGE_ORIGIN_MEMORY_BITMAP` marks a load as served from in-memory cache for perf telemetry (`hitMemoryCache`) | Rare | N/A | Track cache-hit/miss in lynx-vello's own image cache for parity with perf monitoring hooks ReactLynx apps may read | `lynx/platform/android/lynx_android/.../image/LynxImageManager.java:1430-1440`; iOS equivalent `res_from`/`from` fields, `LynxUIImage.mm:960-969, 1141-1161` |
| Fade-in transition on load | iOS-only: 0.3s `CATransition` fade when new (non-cached) image arrives, gated by `enableFadeIn` | Rare | N/A (cosmetic, not required for behavior parity) | Optional nice-to-have; skip for v1 functional parity, revisit for polish pass | `lynx/platform/darwin/ios/lynx/ui/image/LynxUIImage.mm:452-460` |
| "big image" OOM warning | iOS-only dev warning when decoded image is disproportionately larger than its view (memory-budget guardrail) | Rare | N/A | Consider a debug-only lint/warning in lynx-vello's dev tooling, not required for runtime behavior | `lynx/platform/darwin/ios/lynx/ui/image/LynxUIImage.mm:692-718` |

#### SVG

Where each reference renders an SVG document:

- **Native.** `<image>` does not: "Does `<image>` support SVG? No. For SVG
  images, please use the `<svg>` component"
  (`lynx/js_libraries/types/skills/image.md:268-269`). `<svg>` renders
  through ServalSVG for the element's frame: iOS rasterises a `UIImage` at
  frame size × screen scale (`lynx/platform/darwin/ios/lynx_xelement/svg/LynxUISVG.m:142-152`),
  Android records a `Picture` for the frame rect
  (`lynx/platform/android/lynx_xelement/lynx_xelement_svg/src/main/java/com/lynx/xelement/svg/LynxUISVG.kt:210-213`).
  It supports a fixed tag subset (`svg g defs use path rect circle ellipse
  line polyline polygon text image clipPath linearGradient radialGradient
  stop`, `lynx/js_libraries/types/skills/svg.md:40-60`), and its size must
  come from CSS `width`/`height`, not from the document's `viewBox`
  (`svg.md:117-118`). The typing exposes `src`, `content`, `current-color`
  (iOS, Android and Harmony only) and `bindload`
  (`lynx/js_libraries/types/types/common/element/svg.d.ts`). `mask-image`
  ships with the note "src(), image() functions and svg elements reference
  are not supported" on Android and iOS
  (`lynx/tools/css_generator/css_defines/170-mask-image.json:23,28`).
- **web-core.** `x-svg` is a shadow `<img>`: `src` is assigned to `img.src`,
  `content` becomes a `Blob` URL of type `image/svg+xml`
  (`lynx-stack/packages/web-platform/web-elements/src/elements/XSvg/XSvg.ts:35-48`),
  and `load` carries the `<img>`'s `naturalWidth`/`naturalHeight`
  (`XSvg.ts:64-69`). `_handleContent(null)` revokes the previous Blob URL
  and leaves `img.src` as it was. The tag map sends `svg` to `x-svg`
  (`lynx-stack/packages/web-platform/web-core/src/constants.rs:50`).
  `x-image` hands its `src` to an `<img>` as well (`XImage/ImageSrc.ts:28-31`),
  and CSS `url()` images go to the browser, so web-core renders SVG in
  `<image src>`, `background-image` and `mask-image`, with the browser's
  full SVG support.

lynx-vello (2026-10-09, design in `docs/svg-lynx-component-design.md`;
since 2026-11-23 every SVG is an SVG DOM subtree cascaded by stylo,
`docs/svg-dom-design.md`)
renders SVG documents in `<image src>`, `background-image` and `mask-image`,
following web-core (native's `<image>` refuses SVG), and in the Lynx
`<svg src|content>` component, as both references do. An SVG stays a vector
scene from the parse to the painter, which rasterises each draw at its device
size, as native does for the element's frame. A document has two producers,
a host's fetch (`<svg src>`, `<image src>`, CSS `url()`; step 1) and an
`<svg content>`'s markup (step 2); both are parsed by the host (step 3,
revision 4.1 of the design, ruled 2026-10-10):

1. **Fetch, in `bobcat-resources`.** When the MIME preprocessing step
   classifies a payload as `ImageFormat::Svg`, the host does not decode it:
   the load skips the platform decoder and parses the preprocessed bytes
   instead (step 3). The browser embedder does not decode SVG through
   `createImageBitmap`, so every target parses the same bytes.
2. **Markup, in `terminus`.** `<svg content>` (`crates/bobcat-core/src/main/tree/lynx_svg.rs`)
   hands its markup to `Document::insert_image_document` as bytes. The registry
   files it under a synthetic source, `svg-content:` and the 32 hex digits of
   a 128-bit SipHash-1-3 of the bytes, created pending with its bytes queued
   as a document request (`Document::take_document_requests`); identical
   markup on any number of elements is that one entry and one request. The
   page's epilogue drains the requests before its commit into
   `ViewNotice::RequestDocuments`, and the view hands each to the host's
   `ResourceFetcher::request_document`. The host is never asked to fetch the
   source, and the document forgets it when the last element presenting it
   lets go (another `content` or `src`, or its release). No `data:` URL is
   made.
3. **Parse, in the host.** `bobcat-resources` parses a document where it
   would decode a bitmap: under a decode permit, in a blocking closure of its
   own on its tokio pool natively, inside the load's local task on the
   Render Worker in the browser. The parse is `terminus`'s own
   (`crates/terminus/src/tree/xml/`, with the root checked in
   `crates/terminus/src/svg/image.rs`), reached through
   `terminus::link::ImageEvent::parse_document`: one `roxmltree` parse (DTD
   allowed) into an owned markup value, plus the natural size from the
   root's attributes. It reads nothing outside the document and needs no
   fonts. The host reports the parsed document
   through `ImageReports::parsed_document`, and it crosses to the Lynx main
   thread inside the existing `ToMain::ImageEvents` message as
   `ImageEvent::ParsedDocument`; a document that does not parse is reported
   with `failed` and fails its source in the document's registry (`error` on
   `<image>`, nothing on `<svg>`). The host keeps nothing of a parsed
   document (owner ruling 2026-10-11): the engine owns the display list
   it paints, nothing enters the bitmap memory tier or `memory_used_bytes`,
   and a later request, from any view, fetches (for a URL) and parses
   again. A document request files no entry at all, so two requests for
   one markup are two parses and two reports, and the document's registry
   applies the first that finds the source pending.
4. **Size.** The natural size reported to layout is CSS Images 3 §4.1
   default sizing (web-core), in CSS px rounded to whole px: `width` and
   `height` when both are absolute; one of them plus the viewBox ratio; the
   largest viewBox-ratio size that fits 300×150; else 300×150. A root
   dimension is absolute when it is a bare number or a length in `px`, `in`,
   `cm`, `mm`, `pt` or `pc`, converted at 96 px per inch (`10mm` is 38 px);
   `em`, `ex`, percentages and any other unit count as absent. An unsized
   `<svg>` lays out at it; `<image>` keeps its `contain: size` rule.
5. **Build, record, plan and paint, on the document thread.** Applying a parsed
   document builds it as an isolated SVG document of its own
   (`crates/terminus/src/svg/image.rs`): the markup's elements under the
   document element, its `style` elements as author sheets, its `use`
   elements instantiated, styles flushed by stylo. Its subtree is recorded
   from the computed styles, its text shaped through the page document's
   own `TextContext` (fonts from the SVG's own cascade, `@font-face` faces
   included), and the recording is planned and painted by the paint walk
   into one display list, which `terminus`'s image registry holds as a ready
   vector image; the isolated document is dropped unless it runs a CSS
   animation or transition. The painter's
   `FrameImages`, the bitmap atlas and `ImageSizeHint` never see it.
6. **Paint.** Where `paint/background.rs` would emit an image draw
   (replaced content for `<image>` and `<svg>`, a background layer, a mask
   layer), a vector records a `VectorDraw` (the scene, its key, its viewport,
   its `preserveAspectRatio`, the draw's device transform and extent) per
   visible tile, referenced by `ComposeOp::Vector`; destination rectangle,
   `object-fit`/`object-position`, `background-size`, position and repeat
   come from the same code as for a raster. The painter's raster cache
   (`crates/terminus/src/render/vector_textures.rs`) renders each draw's scene
   with `Raster::render_to_texture` at its device size, the viewport mapped onto it
   by `preserveAspectRatio`, keys the texture by `(image, width, height)`,
   keeps the textures under a byte budget (64 MiB native, 32 MiB wasm32;
   least recently used first, the frame's own draws pinned), and draws it as
   a texture.
7. **Events.** `<image>` with an SVG `src` fires `load` with the natural size,
   as for a raster, and `error` when the document does not parse. `<svg>`
   fires `load` with the element's border-box layout size read at delivery
   (native's detail), and no `error`.

The recorder draws path fills and strokes (fill rule, width, cap, join,
miter limit, dashes, paint order), solid colours, linear and radial gradients
(spread methods, focal circle, gradient transform, `href` chains), group
opacity (every layer `Normal`: `mix-blend-mode` is not recorded), `clipPath` (a multi-child clip uses the concatenated
child paths under the nonzero rule, an approximation of their union), `use`
and `symbol`, nested `svg`, and `<text>`/`<tspan>` as a subset (chunks
started by absolute `x`/`y`, `dx`/`dy`, `text-anchor`, `letter-spacing`).
Gaps, each documented in [components.md](components.md)'s `x-svg` row and in
[deviations.md](deviations.md): a group with a `mask` is skipped rather than
drawn unmasked, `filter` is ignored, `pattern` paint, `marker` and a nested
`<image>` draw nothing, `.svgz` fails to parse, the `current-color`
attribute is not read, and text shaped before a later
`@font-face` keeps its fallback glyphs. `mask-image: url(#id)` and
`clip-path: url(#id)` element references remain unsupported (see
[css-visual.md](css-visual.md)).

---

## Also see

Scope note: this is a spec for `.claude/agents/lynx-js-runtime-bridge.md` (native module/resource surface) and `.claude/agents/lynx-reactlynx-compat.md` (the `<image>`/media component behavior built on it). Added as a gap found by the completeness-critique pass.
