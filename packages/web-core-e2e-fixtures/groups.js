// The compile-time configuration each case family is built with.
//
// At its commit `d07d40d5b`, upstream keeps this in rspeedy config files under
// `packages/web-platform/web-core-e2e/tests/reactlynx/`, 22 in all. Fifteen
// are in the directory of the case they build. Of the rest, five build every
// case a glob matches, and `external-bundle` and `async-external-env` build
// one case each. This repository builds ReactLynx with Rsbuild directly, so
// the same information lives here as data — one group per distinct compiler
// configuration, matched by case name.
//
// Four of those config files have no group: `config-css-selector-false`,
// `basic-lazy-component-css-selector-false` and `config-mixed-01` set
// `enableCSSSelector: false`, and their cases are not vendored (README, "What
// is not vendored"); `async-external-env` and its case are newer than `src/`.
//
// Keep this table in step with upstream when re-syncing `src/`: a case whose
// family moved would otherwise be compiled with the wrong switches and fail
// the suite for a reason that is not the engine's.
import { pluginExternalBundle } from "@lynx-js/external-bundle-rsbuild-plugin";

// The engine version every card, and the library one of them fetches, is
// compiled for. It is the one difference from upstream's own build, and it is
// the point of vendoring the corpus: ReactLynx picks its lazy-bundle
// implementation at compile time, and only 3.9 and above compile against
// `lynx.fetchBundle` rather than the legacy `__QueryComponent` path this
// engine does not implement.
export const ENGINE_VERSION = "4.1.0";

/** Cases compiled together, in upstream's own grouping. */
export const groups = [
  // `basic.config.ts` and `api.config.ts`: the plain compiler defaults, which
  // is what the overwhelming majority of the corpus wants.
  {
    name: "default",
    matches: (name) => name.startsWith("basic-") || name.startsWith("api-"),
  },
  // `config-lazy-component.config.ts`. These are lazy-bundle containers, not
  // cards: they carry no `lepusCode.root` and no page opens them — upstream's
  // spec never navigates to one. They go to their own directory so that
  // enumerating `dist/*.web.bundle` yields pages and only pages.
  {
    name: "lazy-component",
    options: { experimental_isLazyBundle: true },
    matches: (name) => name.startsWith("config-lazy-component-"),
    directory: "containers",
  },
  {
    name: "remove-css-scope-false",
    options: { enableRemoveCSSScope: false },
    matches: (name) => name.startsWith("config-css-remove-scope-false"),
  },
  {
    name: "remove-css-scope-true",
    options: { enableRemoveCSSScope: true },
    matches: (name) => name === "config-css-remove-scope-true",
  },
  {
    name: "css-inheritance-true",
    options: { enableCSSInheritance: true },
    matches: (name) => name === "config-css-inheritance-true",
  },
  // Two more cards over the same source, to be read against the one above.
  // Upstream gives each its own config file; the entry is what differs.
  {
    name: "css-inheritance-false",
    options: { enableCSSInheritance: false },
    entries: { "config-css-inheritance-false": "config-css-inheritance-true" },
  },
  {
    name: "css-inheritance-default",
    entries: { "config-css-inheritance-default": "config-css-inheritance-true" },
  },
  {
    name: "default-display-linear-false",
    options: { defaultDisplayLinear: false },
    matches: (name) => name === "config-css-default-display-linear-false",
  },
  // Upstream passes no switch here: the case is about the page default the
  // engine applies when the card says nothing.
  {
    name: "default-overflow-visible-unset",
    matches: (name) => name === "config-css-default-overflow-visible-unset",
  },
  // The three split-chunk cases each own a directory under `dist/`, because
  // their vendor chunks are separate files the card fetches by relative path.
  {
    name: "splitchunk-single-vendor",
    options: { firstScreenSyncTiming: "jsReady" },
    matches: (name) => name === "config-splitchunk-single-vendor",
    ownDirectory: true,
    splitChunks: { preset: "single-vendor", filename: "[name].[contenthash:8].js" },
  },
  {
    name: "splitchunk-split-by-experience",
    options: { firstScreenSyncTiming: "jsReady" },
    matches: (name) => name === "config-splitchunk-split-by-experience",
    ownDirectory: true,
    // Upstream names rspeedy's `split-by-experience`; Rsbuild 2 calls that
    // same strategy `default` (`chunkSplit.strategy || 'split-by-experience'`).
    splitChunks: { preset: "default", filename: "[name].[contenthash:8].js" },
  },
  {
    name: "splitchunk-split-by-module",
    options: { firstScreenSyncTiming: "jsReady" },
    matches: (name) => name === "config-splitchunk-split-by-module",
    ownDirectory: true,
    // Rsbuild 2's nearest name for rspeedy's `split-by-module`: a chunk per
    // package rather than per module. The card is about loading more than one
    // chunk, which either strategy gives it.
    splitChunks: { preset: "per-package", filename: "[name].[contenthash:8].js" },
  },
  // A development-mode card whose asset prefix deliberately points nowhere:
  // the case is that a card still comes up when its own assets 404.
  {
    name: "mode-dev-with-all-in-one",
    matches: (name) => name === "config-mode-dev-with-all-in-one",
    ownDirectory: true,
    mode: "development",
    assetPrefix: "error://example.com/",
  },
  // `external-bundle.config.ts`. The card imports `greeting-lib` from a bundle
  // it fetches, which `scripts/build.js` builds first from
  // `external-libs/<externalLibrary>`. The URL is upstream's without its dev
  // server's host: the suite registers the built library under that path.
  {
    name: "external-bundle",
    matches: (name) => name === "external-bundle",
    externalLibrary: "greeting",
    plugins: [
      pluginExternalBundle({
        externals: {
          "greeting-lib": {
            url: "/resources/external-bundle/greeting.web.bundle",
            libraryName: "Greeting",
            background: { sectionPath: "greeting" },
            mainThread: { sectionPath: "greeting__main-thread" },
            async: true,
          },
        },
      }),
    ],
  },
];

/** The group a case belongs to, or undefined when nothing claims it. */
export function groupOf(caseName) {
  return groups.find((group) => group.matches?.(caseName));
}
