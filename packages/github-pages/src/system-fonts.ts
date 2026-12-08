// The system font the page gives the engine for Chinese text, read through
// the Local Font Access API once the user has agreed.
//
// The bytes are copied into the engine's Wasm memory, which never shrinks, so
// the page registers two faces of the family and no more: the upright face
// nearest weight 400 and the upright face nearest 700, the weights `normal`
// and `bold` ask for. Text of any other weight matches the nearer of the two.
// A family is often one collection file holding every face of several
// families: macOS's PingFang.ttc is 78 MB, six weights of about 13 MB that
// its SC, TC, HK and MO families share, and Local Font Access answers each
// face with the whole file. A face of a collection is therefore copied out
// into a font file of its own, its tables and nothing else.

// The Local Font Access API, which TypeScript's DOM library does not declare.
export interface LocalFontData {
  readonly family: string;
  readonly postscriptName: string;
  blob(): Promise<Blob>;
}

// The families read from the system for Chinese, the first one installed
// winning: macOS, Windows, then the usual Linux and Android ones.
const SYSTEM_FALLBACK_FAMILIES = [
  'PingFang SC',
  'Hiragino Sans GB',
  'Microsoft YaHei',
  'Noto Sans CJK SC',
  'Noto Sans SC',
  'Source Han Sans SC',
  'WenQuanYi Micro Hei',
  'Heiti SC',
  'SimSun',
  'Droid Sans Fallback',
];

const COLLECTION_TAG = 0x74746366; // 'ttcf'
const SFNT_VERSIONS = new Set([0x00010000, 0x4f54544f, 0x74727565]); // 1.0, 'OTTO', 'true'
const REGULAR_WEIGHT = 400;
const BOLD_WEIGHT = 700;

interface Face {
  file: Uint8Array;
  // Where the face's table directory starts in `file`.
  directory: number;
  weight: number;
  italic: boolean;
}

interface TableRecord {
  tag: number;
  checksum: number;
  offset: number;
  length: number;
}

function tables(file: Uint8Array, directory: number): TableRecord[] {
  const view = new DataView(file.buffer, file.byteOffset, file.byteLength);
  const count = view.getUint16(directory + 4);
  return Array.from({ length: count }, (_, index) => {
    const record = directory + 12 + index * 16;
    return {
      tag: view.getUint32(record),
      checksum: view.getUint32(record + 4),
      offset: view.getUint32(record + 8),
      length: view.getUint32(record + 12),
    };
  });
}

function table(file: Uint8Array, directory: number, tag: string): TableRecord | undefined {
  const wanted = new DataView(new TextEncoder().encode(tag).buffer).getUint32(0);
  return tables(file, directory).find((record) => record.tag === wanted);
}

// Name ID 6, in the Windows (UTF-16BE) or the Macintosh (ASCII) record.
function postscriptName(file: Uint8Array, directory: number): string | undefined {
  const name = table(file, directory, 'name');
  if (name === undefined) return undefined;
  const view = new DataView(file.buffer, file.byteOffset, file.byteLength);
  const count = view.getUint16(name.offset + 2);
  const strings = name.offset + view.getUint16(name.offset + 4);
  for (let index = 0; index < count; index += 1) {
    const record = name.offset + 6 + index * 12;
    const platform = view.getUint16(record);
    if (view.getUint16(record + 6) !== 6 || (platform !== 3 && platform !== 1)) continue;
    const bytes = file.subarray(
      strings + view.getUint16(record + 10),
      strings + view.getUint16(record + 10) + view.getUint16(record + 8),
    );
    return new TextDecoder(platform === 3 ? 'utf-16be' : 'latin1').decode(bytes);
  }
  return undefined;
}

// The table directories of a font file: one, or one per face of a collection.
function directories(file: Uint8Array): number[] {
  const view = new DataView(file.buffer, file.byteOffset, file.byteLength);
  if (view.getUint32(0) === COLLECTION_TAG) {
    return Array.from({ length: view.getUint32(8) }, (_, index) => view.getUint32(12 + index * 4));
  }
  return SFNT_VERSIONS.has(view.getUint32(0)) ? [0] : [];
}

function face(file: Uint8Array, font: LocalFontData): Face | undefined {
  const directory = directories(file).find(
    (candidate) => postscriptName(file, candidate) === font.postscriptName,
  );
  if (directory === undefined) return undefined;
  const os2 = table(file, directory, 'OS/2');
  if (os2 === undefined) return undefined;
  const view = new DataView(file.buffer, file.byteOffset, file.byteLength);
  return {
    file,
    directory,
    weight: view.getUint16(os2.offset + 4),
    italic: (view.getUint16(os2.offset + 62) & 1) !== 0,
  };
}

// A collection's face as a font file of its own: its table directory with
// the offsets of the copied tables, and `head`'s checksum adjustment
// recomputed over the new file.
function standalone(chosen: Face): Uint8Array {
  const { file, directory } = chosen;
  if (directory === 0) return file;
  const records = tables(file, directory);
  const header = 12 + records.length * 16;
  const size = records.reduce((total, record) => total + Math.ceil(record.length / 4) * 4, header);
  const output = new Uint8Array(size);
  const view = new DataView(output.buffer);
  output.set(file.subarray(directory, directory + 12));
  let offset = header;
  let head: number | undefined;
  records.forEach((record, index) => {
    const entry = 12 + index * 16;
    view.setUint32(entry, record.tag);
    view.setUint32(entry + 4, record.checksum);
    view.setUint32(entry + 8, offset);
    view.setUint32(entry + 12, record.length);
    output.set(file.subarray(record.offset, record.offset + record.length), offset);
    if (record.tag === 0x68656164) head = offset; // 'head'
    offset += Math.ceil(record.length / 4) * 4;
  });
  if (head !== undefined) {
    view.setUint32(head + 8, 0);
    let sum = 0;
    for (let word = 0; word < size; word += 4) {
      sum = (sum + view.getUint32(word)) >>> 0;
    }
    view.setUint32(head + 8, (0xb1b0afba - sum) >>> 0);
  }
  return output;
}

function nearest(faces: Face[], weight: number): Face | undefined {
  return faces.reduce<Face | undefined>(
    (best, candidate) =>
      best === undefined || Math.abs(candidate.weight - weight) < Math.abs(best.weight - weight)
        ? candidate
        : best,
    undefined,
  );
}

export async function readSystemFallbackFonts(
  query: () => Promise<LocalFontData[]>,
): Promise<Uint8Array[]> {
  const installed = await query();
  const family = SYSTEM_FALLBACK_FAMILIES.find((name) =>
    installed.some((font) => font.family === name),
  );
  // Every face of a collection answers with the same file: read it once.
  const files = new Map<number, Promise<Uint8Array>>();
  const faces: Face[] = [];
  for (const font of installed) {
    if (font.family !== family) continue;
    const blob = await font.blob();
    let file = files.get(blob.size);
    if (file === undefined) {
      file = blob.arrayBuffer().then((buffer) => new Uint8Array(buffer));
      files.set(blob.size, file);
    }
    const found = face(await file, font);
    if (found !== undefined && !found.italic) faces.push(found);
  }
  const regular = nearest(faces, REGULAR_WEIGHT);
  if (regular === undefined) return [];
  const bold = nearest(
    faces.filter((candidate) => candidate.weight > regular.weight),
    BOLD_WEIGHT,
  );
  return (bold === undefined ? [regular] : [regular, bold]).map(standalone);
}
