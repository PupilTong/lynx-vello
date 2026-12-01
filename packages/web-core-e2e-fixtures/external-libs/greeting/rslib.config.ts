// Copyright 2025 The Lynx Authors. All rights reserved.
// Licensed under the Apache License Version 2.0 that can be found in the
// LICENSE file in the root directory of this source tree.
import path from 'node:path';

import { defineExternalBundleRslibConfig } from '@lynx-js/lynx-bundle-rslib-config';
import { pluginReactLynx } from '@lynx-js/react-rsbuild-plugin';

import { ENGINE_VERSION } from '../../groups.js';

// Builds a real external `.lynx.bundle` as a WEB binary bundle (decodable by
// @lynx-js/web-core). The `greeting` entry is emitted as a `greeting`
// (background) section, a `greeting__main-thread` section, and a CSS section.
//
// Upstream writes it into the `resources/` its dev server serves. Here it goes
// into `dist/external-libs/`, because every bundle at the top level of `dist/`
// is a page.
export default defineExternalBundleRslibConfig(
  {
    source: {
      entry: {
        greeting: path.join(import.meta.dirname, 'src', 'index.ts'),
      },
    },
    id: 'greeting',
    output: {
      distPath: {
        root: path.join(
          import.meta.dirname,
          '..',
          '..',
          'dist',
          'external-libs',
        ),
      },
    },
    // Upstream passes no version here, which is '3.2'. Below 3.9 a lazy import
    // compiles to `__QueryComponent` (`resolveLazyBundleFetcher` in
    // react-rsbuild-plugin's `dist/index.js`), which this engine does not
    // implement. This library has no lazy import, so today the output is the
    // same for both values.
    plugins: [pluginReactLynx({ engineVersion: ENGINE_VERSION })],
  },
  // Upstream passes '3.5', the default. On the web target this value is only
  // written as the `targetSdkVersion` string of the Configurations section
  // (`lib/externalBundleRslibConfig.js`, then template-webpack-plugin's
  // `lib/LynxTemplatePlugin.js` and `lib/WebEncodePlugin.js`). The two builds
  // differ in that string alone, and neither web-core nor this engine
  // (`crates/bobcat-source/src/web/config.rs`) reads it, so the library
  // declares the version the cards are compiled for.
  { target: 'web', engineVersion: ENGINE_VERSION },
);
