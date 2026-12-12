# Lynx examples

These examples are adapted from `lynx-stack` commit
[`216b1b3adbd3b139a32f953f9d40b87c806f0b26`](https://github.com/lynx-family/lynx-stack/commit/216b1b3adbd3b139a32f953f9d40b87c806f0b26).
Their `workspace:*` dependencies have been replaced with the corresponding
published package versions so they can be installed independently of the
`lynx-stack` source tree. The original Apache 2.0 license and notice are
preserved in this directory.

TypeScript 7.0.2 at the workspace root type-checks every example: each
example's `tsconfig.json` extends the workspace `tsconfig.base.json`, and
`pnpm test:type` checks the whole workspace, examples included. Rsbuild loads
`rsbuild.config.ts` directly, so the examples use the workspace TypeScript
version without a separate compiler for the config loader.
The examples use `@types/react` 19, as upstream's do. React 19's types have no
global `JSX` namespace, so a file that names `JSX.Element` imports the type
from `@lynx-js/react`. The type tests (`test/*.test-d.ts[x]`) take their
assertions from `vitest` 5; `pnpm test:type` type-checks them, and no script
runs them.

From the repository root:

```sh
pnpm build:examples
pnpm test:type
pnpm test:examples
```

To work with a single example:

```sh
pnpm --filter @lynx-js/example-react dev
pnpm exec tsc -b examples/react
```

## `react-externals`

The `react-externals` build rebuilds React UMD from its published
TypeScript sources in both production and development modes. Its native preset
copies those local bundles instead of the dependency's precompiled bundles.
Run that example's package scripts so its external libraries are built first.

## `tailwindcss`

The `tailwindcss` example stays on Tailwind CSS 3, as upstream's does:
`@lynx-js/tailwind-preset` 0.6.0 peers `tailwindcss` ^3.4.0, and
`rsbuild-plugin-tailwindcss` 0.2.4 peers `tailwindcss` ^3.1.0.
