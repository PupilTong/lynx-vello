// Copyright 2024 The Lynx Authors. All rights reserved.
// Licensed under the Apache License Version 2.0 that can be found in the
// LICENSE file in the root directory of this source tree.

import { pluginQRCode } from '@lynx-js/qrcode-rsbuild-plugin';
import { pluginReactLynx } from '@lynx-js/react-rsbuild-plugin';
import { defineConfig } from '@rsbuild/core';
import { pluginSass } from '@rsbuild/plugin-sass';

import { benchmarkCases } from './benchmark/catalog.ts';

export default defineConfig({
  source: {
    entry: {
      main: './index.tsx',
      benchmark: './sub-menu/benchmark.tsx',
      ...Object.fromEntries(
        benchmarkCases.map(({ id, entry }) => [`benchmark/${id}`, entry]),
      ),
      animation: './sub-menu/animation.tsx',
      css: './sub-menu/css.tsx',
      layout: './sub-menu/layout.tsx',
      list: './sub-menu/list.tsx',
      scrollview: './sub-menu/scrollview.tsx',
      text: './sub-menu/text.tsx',
    },
    alias: {
      '@components': './components',
      '@assets': './assets',
    },
  },
  // The benchmark cards measure ReactLynx with global CSS and the W3C
  // selector engine. Both switches are the plugin's defaults; they are
  // written out so that a change of default upstream cannot change the mode.
  plugins: [
    pluginReactLynx({ enableRemoveCSSScope: true, enableCSSSelector: true }),
    pluginSass({}),
    pluginQRCode(),
  ],
  // Upstream builds only native bundles; Bobcat consumes the web ones.
  environments: {
    web: {},
    lynx: {},
  },
});
