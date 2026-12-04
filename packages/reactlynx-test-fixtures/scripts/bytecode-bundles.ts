// Native bundles whose scripts the encoder wrote as bytecode, for the tests of
// `bobcat-source`'s script decoder hook (`ScriptDecoder`). The engine does not
// read such a section itself: a test decoder answers for each one from the
// card's own source files.
//
// Writes, under dist/bytecode/ (removed and rebuilt on every run), for every
// card in bytecode-cards/:
// - cards/<card>/<card>.lynx.bundle: the root as ROOT_LEPUS, each Lepus chunk as
//   a LEPUS_CHUNK entry, each listed custom section as `JsBytecode`, and the
//   manifest as JS source;
// - cards/<card>/<card>.js-bytecode.lynx.bundle: the same with the manifest as
//   JS_BYTECODE;
// - cards/<card>/<lazy path>: each lazy bundle the card fetches, its
//   `main-thread` section as `JsBytecode`;
// - cards/<card>/source/: the source twin of each, every script a string
//   custom section;
// - cards/<card>/tasm/: the encoder input of each;
// - index.rs, the registry `bytecode.rs` includes.
import { mkdir, readFile, rm, writeFile } from 'node:fs/promises';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

import { encode } from '@lynx-js/tasm';

const packageRoot = fileURLToPath(new URL('../', import.meta.url));
const cardsRoot = join(packageRoot, 'bytecode-cards');
const output = join(packageRoot, 'dist', 'bytecode');

function encodeBundle(options: unknown): Buffer {
  // `encode` throws on a non-zero status; the encoder also prints the
  // compiler's message to stdout.
  return Buffer.from(encode(options).buffer);
}

// One card of bytecode-cards/<name>/. File names are relative to that directory.
interface CardSpec {
  name: string;
  // The main-thread root script (ROOT_LEPUS).
  root: string;
  // Lepus chunk name -> file (LEPUS_CHUNK entries, loaded by `__LoadLepusChunk`).
  lepusChunks?: Record<string, string>;
  // Custom section name -> file, encoded as `JsBytecode`.
  jsBytecodeSections?: Record<string, string>;
  // Manifest path -> file (the background thread: JS, or JS_BYTECODE in the js-bytecode page).
  manifest?: Record<string, string>;
  // Lazy bundle path, relative to the page -> file of its `main-thread` section.
  lazy?: Record<string, string>;
  // The console lines every form logs, in no fixed order across the two threads.
  expected: string[];
}

const cards: CardSpec[] = [
  {
    name: 'chunk-twice',
    root: 'root.js',
    lepusChunks: { counter: 'counter.js' },
    expected: ['chunk-twice true,true run1,run2'],
  },
  {
    name: 'custom-section-bytecode',
    root: 'root.js',
    jsBytecodeSections: { 'answer__main-thread': 'answer.js' },
    expected: ['custom-section-bytecode answer:42'],
  },
  {
    name: 'lazy-bundle',
    root: 'root.js',
    lazy: { 'lazy-bundle/lazy.lynx.bundle': 'main-thread.js' },
    expected: ['lazy-bundle loaded 1'],
  },
  {
    name: 'background-bytecode-min',
    root: 'root.js',
    manifest: { '/app-service.js': 'app-service.js' },
    expected: ['background-bytecode-min main', 'background-bytecode-min background 2,4,6'],
  },
];

// The options the cards are encoded with: a fiber-architecture LepusNG page
// targeting 4.1.0, the engine version the ReactLynx fixtures are built for.
const cardCompilerOptions = {
  enableFiberArch: true,
  useLepusNG: true,
  bundleModuleMode: 'ReturnByFunction',
  templateDebugUrl: '',
  debugInfoOutside: true,
  targetSdkVersion: '4.1.0',
  experimental_encodeQuickjsBytecode: false,
};

const rust = (value: string) => JSON.stringify(value);
const cardEntries: string[] = [];

await rm(output, { recursive: true, force: true });

for (const card of cards) {
  const read = (file: string) => readFile(join(cardsRoot, card.name, file), 'utf8');
  const root = await read(card.root);
  const lepusChunk: Record<string, string> = {};
  for (const [name, file] of Object.entries(card.lepusChunks ?? {})) lepusChunk[name] = await read(file);
  const bytecodeSections: Record<string, string> = {};
  for (const [name, file] of Object.entries(card.jsBytecodeSections ?? {})) bytecodeSections[name] = await read(file);
  const manifest: Record<string, string> = {};
  for (const [path, file] of Object.entries(card.manifest ?? {})) manifest[path] = await read(file);

  // The name each bytecode section is offered to a decoder under, with the
  // file it was encoded from: `root` for ROOT_LEPUS, then the names the
  // container gives them.
  const offered: [string, string][] = [['root', card.root]];
  for (const [name, file] of Object.entries(card.lepusChunks ?? {})) offered.push([name, file]);
  for (const [name, file] of Object.entries(card.jsBytecodeSections ?? {})) offered.push([name, file]);
  for (const [path, file] of Object.entries(card.manifest ?? {})) offered.push([path, file]);
  for (const file of Object.values(card.lazy ?? {})) offered.push(['main-thread', file]);

  const pageInput = (jsBytecode: boolean) => ({
    compilerOptions: { ...cardCompilerOptions, experimental_encodeQuickjsBytecode: jsBytecode },
    sourceContent: { dsl: 'react_nodiff', appType: 'card', config: {} },
    css: { cssMap: {}, cssSource: {} },
    lepusCode: { root, lepusChunk },
    manifest,
    customSections: Object.fromEntries(Object.entries(bytecodeSections)
      .map(([name, content]) => [name, { encoding: 'JsBytecode', content }])),
  });
  // The source twin, as scripts/source-bundles.ts repacks a page: every body
  // a string custom section, the root as `<card>__main-thread`, a Lepus chunk
  // `n` as `n__main-thread`, a manifest path without its leading `/`.
  const sourceEntry = `${card.name}__main-thread`;
  const sourceSections: Record<string, { content: string }> = { [sourceEntry]: { content: root } };
  for (const [name, content] of Object.entries(lepusChunk)) sourceSections[`${name}__main-thread`] = { content };
  for (const [name, content] of Object.entries(bytecodeSections)) sourceSections[name] = { content };
  for (const [path, content] of Object.entries(manifest)) sourceSections[path.replace(/^\//, '')] = { content };
  const sourceInput = {
    compilerOptions: { ...cardCompilerOptions },
    sourceContent: { dsl: 'react_nodiff', appType: 'DynamicComponent', config: {} },
    customSections: sourceSections,
  };

  const dir = `cards/${card.name}`;
  const pagePath = `${dir}/${card.name}.lynx.bundle`;
  const bothPath = `${dir}/${card.name}.js-bytecode.lynx.bundle`;
  const sourcePath = `${dir}/source/${card.name}.lynx.bundle`;
  const files: [string, unknown][] = [[pagePath, pageInput(false)], [bothPath, pageInput(true)], [sourcePath, sourceInput]];
  const lazy: string[] = [];
  for (const [path, file] of Object.entries(card.lazy ?? {})) {
    const content = await read(file);
    const lazyInput = (bytecode: boolean) => ({
      compilerOptions: { ...cardCompilerOptions },
      sourceContent: { dsl: 'react_nodiff', appType: 'DynamicComponent', config: {} },
      css: { cssMap: {}, cssSource: {} },
      manifest: {},
      customSections: { 'main-thread': bytecode ? { encoding: 'JsBytecode', content } : { content } },
    });
    files.push([`${dir}/${path}`, lazyInput(true)], [`${dir}/source/${path}`, lazyInput(false)]);
    lazy.push(path);
  }
  for (const [path, input] of files) {
    const bundle = encodeBundle(structuredClone(input));
    const tasm = `${dir}/tasm/${path.slice(dir.length + 1).replace(/\.lynx\.bundle$/, '').replaceAll('/', '_')}.json`;
    await mkdir(dirname(join(output, path)), { recursive: true });
    await mkdir(dirname(join(output, tasm)), { recursive: true });
    await writeFile(join(output, path), bundle);
    await writeFile(join(output, tasm), JSON.stringify(input, null, 2) + '\n');
  }

  const lines = (values: string[]) => `&[${values.map(rust).join(', ')}]`;
  const chunkList = (prefix: string) =>
    `&[${lazy.map(path => `(${rust(path)}, include_bytes!(${rust(`${prefix}${path}`)}))`).join(', ')}]`;
  const sources = offered
    .map(([name, file]) => `(${rust(name)}, include_str!(${rust(`../../bytecode-cards/${card.name}/${file}`)}))`)
    .join(', ');
  cardEntries.push(`    Card {
        name: ${rust(card.name)},
        page: include_bytes!(${rust(pagePath)}),
        js_bytecode_page: include_bytes!(${rust(bothPath)}),
        chunks: ${chunkList(`${dir}/`)},
        sources: &[${sources}],
        expected: ${lines(card.expected)},
        source: SourceCard {
            page: include_bytes!(${rust(sourcePath)}),
            entry: ${rust(sourceEntry)},
            lepus_chunks: &[${Object.keys(lepusChunk).map(name => `(${rust(`${name}__main-thread`)}, ${rust(name)})`).join(', ')}],
            chunks: ${chunkList(`${dir}/source/`)},
        },
    },`);
}

await writeFile(join(output, 'index.rs'), `// Generated by scripts/bytecode-bundles.ts. Do not commit.
#[rustfmt::skip]
pub static CARDS: &[Card] = &[
${cardEntries.join('\n')}
];
`);

console.log(`bytecode bundles: ${cardEntries.length} cards`);
