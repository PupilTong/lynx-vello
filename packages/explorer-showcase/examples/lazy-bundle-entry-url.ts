// `@lynx-example/lazy-bundle`'s `src/standalone/entry-url.ts`, for the web
// build in `rsbuild.examples.config.ts`: the producer bundle is the web one
// built beside the page, named relative to the page's own URL.
export function createProducerBundleUrl(bundleFileName: string): string {
  return `./producer/${bundleFileName.replace(/\.lynx\.bundle$/, '.web.bundle')}`;
}
