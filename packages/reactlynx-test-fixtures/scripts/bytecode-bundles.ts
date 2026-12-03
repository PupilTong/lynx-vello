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

// BinarySection values from lynx core/template_bundle/template_codec/template_binary.h.
const JS = 5;
const ROOT_LEPUS = 11;
const JS_BYTECODE = 14;
const LEPUS_CHUNK = 15;
const CUSTOM_SECTIONS = 16;
// CustomSectionEncodingType from template_binary.h: the `encoding` value a
// custom section's header carries; a header without one is STRING.
const CUSTOM_STRING = 0;
const CUSTOM_JS_BYTECODE = 1;

function encodeBundle(options: unknown): Buffer {
  // `encode` throws on a non-zero status; the encoder also prints the
  // compiler's message to stdout.
  return Buffer.from(encode(options).buffer);
}

// Locates the section route of a flexible template (docs/lynx-binary-template.md):
// u8 10, u32 count, then count entries of (u8 type, u32 start, u32 end) with
// offsets relative to the end of the table. The route follows the header,
// whose template_info value is skipped by accepting only a table that
// describes contiguous sections, each opening with its own type byte, that end
// at the end of the file.
function sections(bundle: Buffer): Map<number, Buffer> {
  let offset = 8;
  for (let i = 0; i < 4; i++) offset += 4 + bundle.readUInt32LE(offset);
  offset += bundle.readUInt32LE(offset);
  for (let route = offset; route + 5 <= bundle.length; route++) {
    if (bundle[route] !== 10) continue;
    const count = bundle.readUInt32LE(route + 1);
    const base = route + 5 + count * 9;
    if (count === 0 || base > bundle.length) continue;
    const found = new Map<number, Buffer>();
    let expected = 0;
    for (let i = 0; i < count; i++) {
      const entry = route + 5 + i * 9;
      const type = bundle.readUInt8(entry);
      const start = bundle.readUInt32LE(entry + 1);
      const end = bundle.readUInt32LE(entry + 5);
      if (start !== expected || end < start || base + end > bundle.length || bundle[base + start] !== type) break;
      found.set(type, bundle.subarray(base + start, base + end));
      expected = end;
    }
    if (found.size === count && base + expected === bundle.length) return found;
  }
  throw new Error('No section route found in an encoded bundle');
}

// JS_BYTECODE: u8 type, u32 engine, u32 count, then per file a u32-prefixed
// path, a u64 length and the payload. Answers the paths.
function jsBytecodePaths(bundle: Buffer): string[] {
  const section = sections(bundle).get(JS_BYTECODE);
  if (!section) return [];
  const paths: string[] = [];
  let offset = 5;
  const count = section.readUInt32LE(offset);
  offset += 4;
  for (let i = 0; i < count; i++) {
    const pathLength = section.readUInt32LE(offset);
    paths.push(section.toString('utf8', offset + 4, offset + 4 + pathLength));
    offset += 4 + pathLength;
    offset += 8 + Number(section.readBigUInt64LE(offset));
  }
  if (offset !== section.length) throw new Error('JS_BYTECODE section has trailing bytes');
  return paths;
}

// One Lepus value in header context (strings inline), as far as a custom
// section header needs: nil, double, bool, string, table, array, the integer
// types and undefined (lynx core/template_bundle/template_codec/binary_decoder/
// base_binary_reader.cc).
function skipValue(bytes: Buffer, offset: number): [unknown, number] {
  const tag = bytes[offset++];
  switch (tag) {
    case 0: case 17: return [undefined, offset];
    case 1: return [bytes.readDoubleLE(offset), offset + 8];
    case 2: return [bytes[offset] !== 0, offset + 1];
    case 3: {
      const length = bytes.readUInt32LE(offset);
      return [bytes.toString('utf8', offset + 4, offset + 4 + length), offset + 4 + length];
    }
    case 4: {
      const table: Record<string, unknown> = {};
      const count = bytes.readUInt32LE(offset);
      offset += 4;
      for (let i = 0; i < count; i++) {
        const length = bytes.readUInt32LE(offset);
        const key = bytes.toString('utf8', offset + 4, offset + 4 + length);
        [table[key], offset] = skipValue(bytes, offset + 4 + length);
      }
      return [table, offset];
    }
    case 5: {
      const array: unknown[] = [];
      const count = bytes.readUInt32LE(offset);
      offset += 4;
      for (let i = 0; i < count; i++) {
        let value: unknown;
        [value, offset] = skipValue(bytes, offset);
        array.push(value);
      }
      return [array, offset];
    }
    case 9: return [bytes.readInt32LE(offset), offset + 4];
    case 11: return [bytes.readUInt32LE(offset), offset + 4];
    case 10: case 12: return [Number(bytes.readBigUInt64LE(offset)), offset + 8];
    default: throw new Error(`Lepus value type ${tag} in a custom section header`);
  }
}

// CUSTOM_SECTIONS: u8 type, u32 count, then per section a u32-prefixed name,
// a header value, u32 start and u32 end (relative to the end of the headers).
// Answers each section's encoding by name.
function customSections(bundle: Buffer): Map<string, number> {
  const section = sections(bundle).get(CUSTOM_SECTIONS);
  const found = new Map<string, number>();
  if (!section) return found;
  let offset = 1;
  const count = section.readUInt32LE(offset);
  offset += 4;
  for (let i = 0; i < count; i++) {
    const length = section.readUInt32LE(offset);
    const name = section.toString('utf8', offset + 4, offset + 4 + length);
    let header: unknown;
    [header, offset] = skipValue(section, offset + 4 + length);
    offset += 8;
    const encoding = (header as { encoding?: unknown } | undefined)?.encoding;
    found.set(name, typeof encoding === 'number' ? encoding : CUSTOM_STRING);
  }
  return found;
}

// LEPUS_CHUNK: u8 type, u32 count, then per chunk a u32-prefixed name and its
// range. Answers the chunk names.
function lepusChunkNames(bundle: Buffer): string[] {
  const section = sections(bundle).get(LEPUS_CHUNK);
  if (!section) return [];
  const names: string[] = [];
  let offset = 1;
  const count = section.readUInt32LE(offset);
  offset += 4;
  for (let i = 0; i < count; i++) {
    const length = section.readUInt32LE(offset);
    names.push(section.toString('utf8', offset + 4, offset + 4 + length));
    offset += 4 + length + 8;
  }
  return names;
}

// What a test relies on in an encoded bundle: which top-level sections exist,
// the custom sections and their encodings, the Lepus chunk names and the
// JS_BYTECODE paths. Checked against what each output is meant to carry.
interface Layout {
  sections: number[];
  custom: Record<string, number>;
  lepusChunks: string[];
  jsBytecode: string[];
}

function layout(bundle: Buffer): Layout {
  return {
    sections: [...sections(bundle).keys()].sort((a, b) => a - b),
    custom: Object.fromEntries(customSections(bundle)),
    lepusChunks: lepusChunkNames(bundle).sort(),
    jsBytecode: jsBytecodePaths(bundle).sort(),
  };
}

function expectLayout(bundle: Buffer, expected: Partial<Layout> & { has?: number[]; lacks?: number[] }, what: string) {
  const actual = layout(bundle);
  const fail = (detail: string) => {
    throw new Error(`${what}: ${detail}; the encoder wrote ${JSON.stringify(actual)}`);
  };
  for (const type of expected.has ?? []) if (!actual.sections.includes(type)) fail(`no section ${type}`);
  for (const type of expected.lacks ?? []) if (actual.sections.includes(type)) fail(`a section ${type}`);
  const entries = (record: Record<string, number>) => JSON.stringify(Object.entries(record).sort());
  if (expected.custom && entries(actual.custom) !== entries(expected.custom)) fail('custom sections differ');
  if (expected.lepusChunks && JSON.stringify(actual.lepusChunks) !== JSON.stringify(expected.lepusChunks)) {
    fail('Lepus chunks differ');
  }
  if (expected.jsBytecode && JSON.stringify(actual.jsBytecode) !== JSON.stringify(expected.jsBytecode)) {
    fail('JS_BYTECODE files differ');
  }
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
  const written = new Map<string, Buffer>();
  for (const [path, input] of files) {
    const bundle = encodeBundle(structuredClone(input));
    const tasm = `${dir}/tasm/${path.slice(dir.length + 1).replace(/\.lynx\.bundle$/, '').replaceAll('/', '_')}.json`;
    await mkdir(dirname(join(output, path)), { recursive: true });
    await mkdir(dirname(join(output, tasm)), { recursive: true });
    await writeFile(join(output, path), bundle);
    await writeFile(join(output, tasm), JSON.stringify(input, null, 2) + '\n');
    written.set(path, bundle);
  }

  const bytecodeCustom = Object.fromEntries(Object.keys(bytecodeSections).map(name => [name, CUSTOM_JS_BYTECODE]));
  const lepusChunks = Object.keys(lepusChunk).sort();
  const manifestPaths = Object.keys(manifest).sort();
  expectLayout(written.get(pagePath)!, { has: [ROOT_LEPUS], lacks: [JS_BYTECODE], custom: bytecodeCustom, lepusChunks },
    `${card.name} page`);
  if (manifestPaths.length > 0) expectLayout(written.get(pagePath)!, { has: [JS] }, `${card.name} page`);
  expectLayout(written.get(bothPath)!, { has: [ROOT_LEPUS, JS_BYTECODE], lacks: [JS], custom: bytecodeCustom, lepusChunks,
    jsBytecode: manifestPaths }, `${card.name} js-bytecode page`);
  expectLayout(written.get(sourcePath)!, {
    lacks: [JS_BYTECODE, LEPUS_CHUNK],
    custom: Object.fromEntries(Object.keys(sourceSections).map(name => [name, CUSTOM_STRING])),
  }, `${card.name} source page`);
  for (const path of lazy) {
    expectLayout(written.get(`${dir}/${path}`)!, { custom: { 'main-thread': CUSTOM_JS_BYTECODE }, lacks: [JS_BYTECODE] },
      `${card.name} ${path}`);
    expectLayout(written.get(`${dir}/source/${path}`)!, { custom: { 'main-thread': CUSTOM_STRING } },
      `${card.name} source ${path}`);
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
