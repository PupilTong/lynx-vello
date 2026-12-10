// Web bundles for the `@lynx-example` demos this showcase links to whose
// packages ship none, compiled from the sources those packages ship.
//
// `animation/animate` and `layout/relative` are left out of their packages'
// own web builds and `lazy-bundle` has no web build at all; the native
// Explorer loads their `.lynx.bundle`, which Bobcat does not read. Each environment reproduces the
// package's own native configuration for the web target, writing into
// `dist-examples/<category>/`, which `packages/github-pages` publishes at
// `showcase/<category>/` beside the package's own `dist/`.
//
// `lazy-bundle` is compiled at `engineVersion` 3.9, its package's FetchBundle
// variant, because a lower version compiles to `__QueryComponent`, which this
// engine does not implement. Its chunks are named relative to the page
// (`assetPrefix: './'`), which Pages serves under a base path. Its
// `standalone` page asks for `MyLazyBundle.lynx.bundle` by name in
// `src/standalone/entry-url.ts`; that module is replaced here by one that
// names the web producer bundle built beside it.

import { createRequire } from 'node:module';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

import { pluginReactLynx } from '@lynx-js/react-rsbuild-plugin';
import { pluginLynx } from '@lynx-js/rsbuild-plugin';
import { defineConfig } from '@rsbuild/core';
import { pluginSass } from '@rsbuild/plugin-sass';

const packageDirectory = path.dirname(fileURLToPath(import.meta.url));
const requireFromShowcase = createRequire(import.meta.url);

function exampleFile(name: string, file: string): string {
  return path.join(
    path.dirname(requireFromShowcase.resolve(`@lynx-example/${name}/package.json`)),
    file,
  );
}

function distPath(category: string): string {
  return path.join(packageDirectory, 'dist-examples', category);
}

const LAZY_BUNDLE_ENGINE_VERSION = '3.9';

export default defineConfig({
  plugins: [
    pluginLynx({ output: { filename: { bundle: '[name].web.bundle' } } }),
    pluginSass({}),
  ],
  environments: {
    'web-animation': {
      source: {
        entry: { animate: exampleFile('animation', 'src/animate/index.tsx') },
      },
      output: { distPath: { root: distPath('animation') } },
      plugins: [pluginReactLynx()],
    },
    'web-layout': {
      source: {
        entry: { relative: exampleFile('layout', 'src/relative_layout/index.tsx') },
      },
      output: { distPath: { root: distPath('layout') } },
      plugins: [pluginReactLynx({ enableCSSInheritance: true })],
    },
    'web-lazy-bundle': {
      source: {
        entry: {
          main: exampleFile('lazy-bundle', 'src/index.tsx'),
          standalone: exampleFile('lazy-bundle', 'src/standalone/index.tsx'),
        },
      },
      output: {
        distPath: { root: distPath('lazy-bundle') },
        assetPrefix: './',
      },
      tools: {
        rspack: (config, { rspack }) => {
          config.plugins ??= [];
          config.plugins.push(
            new rspack.NormalModuleReplacementPlugin(
              /^\.\/entry-url\.js$/,
              path.join(packageDirectory, 'examples', 'lazy-bundle-entry-url.ts'),
            ),
          );
        },
      },
      plugins: [pluginReactLynx({ engineVersion: LAZY_BUNDLE_ENGINE_VERSION })],
    },
    'web-lazy-bundle-producer': {
      source: {
        entry: { MyLazyBundle: exampleFile('lazy-bundle', 'src/MyLazyBundle.tsx') },
      },
      output: {
        distPath: { root: distPath('lazy-bundle/producer') },
        assetPrefix: './',
      },
      plugins: [
        pluginReactLynx({
          experimental_isLazyBundle: true,
          engineVersion: LAZY_BUNDLE_ENGINE_VERSION,
        }),
      ],
    },
  },
});
