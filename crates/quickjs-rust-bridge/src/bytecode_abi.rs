//! The pinned `QuickJS` fork's bytecode format as data, for a writer of it
//! outside the engine (`bytecode-abi` feature): the format version, the
//! opcode table of the final bytecode and the built-in atom table. Each
//! table is the compiled engine's own data, read once at run time through
//! `src/bytecode_abi.c`, which the feature compiles in place of `quickjs.c`
//! and which includes it; the atom kinds are read from a new runtime's atom
//! table. The enum constants of the serialized layout are not exported, and
//! nothing here reads, writes or verifies bytecode.
//!
//! An opcode's index in [`opcodes`] is its byte in final bytecode, short
//! opcodes included. Its `size` counts the opcode byte and its operands;
//! `pops` and `pushes` are its fixed stack effect, to which the `npop`
//! formats add the 16-bit operand and the `npopx` format (`call0`..`call3`)
//! the opcode's distance from `call0`, as the fork's stack-size computation
//! does. An atom's index in [`atoms`] is its atom number.

use std::ffi::{CStr, c_char};
use std::ptr;
use std::sync::OnceLock;

use crate::ffi;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opcode {
    pub name: &'static str,
    pub size: u8,
    pub pops: u8,
    pub pushes: u8,
    pub format: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AtomKind {
    Null,
    String,
    Symbol,
    PrivateSymbol,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BuiltinAtom {
    pub text: &'static str,
    pub kind: AtomKind,
}

#[must_use]
pub fn format_version() -> u8 {
    // SAFETY: the function answers a constant.
    let version = unsafe { ffi::qjs_bytecode_abi_version() };
    u8::try_from(version).expect("the format version is one byte")
}

#[must_use]
pub fn opcodes() -> &'static [Opcode] {
    static OPCODES: OnceLock<Box<[Opcode]>> = OnceLock::new();
    OPCODES.get_or_init(|| {
        // SAFETY: the function answers a constant.
        let count = unsafe { ffi::qjs_bytecode_abi_opcode_count() };
        (0..count)
            .map(|byte| {
                let (mut size, mut pops, mut pushes) = (0, 0, 0);
                let mut format = ptr::null();
                // SAFETY: `byte` is below the opcode count, and every out
                // pointer is a live local.
                let name = unsafe {
                    ffi::qjs_bytecode_abi_opcode(
                        byte,
                        &raw mut size,
                        &raw mut pops,
                        &raw mut pushes,
                        &raw mut format,
                    )
                };
                Opcode {
                    // SAFETY: both point at string literals of the C unit.
                    name: unsafe { static_text(name) },
                    size,
                    pops,
                    pushes,
                    // SAFETY: as above.
                    format: unsafe { static_text(format) },
                }
            })
            .collect()
    })
}

#[must_use]
pub fn atoms() -> &'static [BuiltinAtom] {
    static ATOMS: OnceLock<Box<[BuiltinAtom]>> = OnceLock::new();
    ATOMS.get_or_init(|| {
        // SAFETY: the function answers a constant.
        let count = unsafe { ffi::qjs_bytecode_abi_atom_count() };
        let mut kinds = vec![0u8; usize::try_from(count).expect("a positive atom count")];
        // SAFETY: `kinds` holds `count` bytes; the function makes and frees
        // a runtime of its own.
        let status = unsafe { ffi::qjs_bytecode_abi_atom_kinds(kinds.as_mut_ptr(), count) };
        assert_eq!(
            status, 0,
            "QuickJS could not make a runtime to read its atoms"
        );
        // SAFETY: the function answers the engine's static atom text array.
        let mut text = unsafe { ffi::qjs_bytecode_abi_atom_texts() };
        kinds
            .iter()
            .map(|&kind| {
                let kind = match kind {
                    0 => {
                        return BuiltinAtom {
                            text: "",
                            kind: AtomKind::Null,
                        };
                    }
                    1 => AtomKind::String,
                    2 => AtomKind::Symbol,
                    3 => AtomKind::PrivateSymbol,
                    other => panic!("atom kind {other} is not one QuickJS has"),
                };
                // SAFETY: the array holds one NUL-terminated text for each
                // atom after the null atom, in atom order.
                let atom = unsafe { static_text(text) };
                // SAFETY: the next text, or the end of the array after the
                // last atom, which is not read.
                text = unsafe { text.add(atom.len() + 1) };
                BuiltinAtom { text: atom, kind }
            })
            .collect()
    })
}

/// # Safety
///
/// `text` points at a NUL-terminated string that lives as long as the
/// program and is never written.
unsafe fn static_text(text: *const c_char) -> &'static str {
    // SAFETY: the caller's contract.
    unsafe { CStr::from_ptr(text) }
        .to_str()
        .expect("the engine's names are ASCII")
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeSet, HashSet};

    use super::{AtomKind, atoms, format_version, opcodes};
    use crate::ffi;
    use crate::implementation::{Context, ErrorKind, RegExpCompiler, Runtime};

    const TAG_UNDEFINED: u8 = 2;
    const TAG_STRING: u8 = 7;
    const TAG_FUNCTION_BYTECODE: u8 = 12;
    const TAG_MODULE: u8 = 13;
    const EXPORT_TYPE_LOCAL: u8 = 0;

    fn realm() -> (Runtime, Context) {
        let runtime = Runtime::new().expect("runtime should initialize");
        let realm = runtime.create_context().expect("realm should initialize");
        (runtime, realm)
    }

    fn utf16(text: &str) -> Vec<u16> {
        text.encode_utf16().collect()
    }

    fn leb128(bytes: &[u8], position: &mut usize) -> u32 {
        let mut value = 0u32;
        for shift in 0..5 {
            let byte = bytes[*position];
            *position += 1;
            value |= u32::from(byte & 0x7f) << (shift * 7);
            if byte & 0x80 == 0 {
                return value;
            }
        }
        panic!("leb128 longer than five bytes");
    }

    fn module_function_code(bytes: &[u8]) -> (usize, usize) {
        assert_eq!(bytes[0], format_version());
        let mut position = 1;
        let atom_count = leb128(bytes, &mut position);
        for _ in 0..atom_count {
            let header = leb128(bytes, &mut position);
            position += ((header >> 1) as usize) << (header & 1);
        }
        assert_eq!(bytes[position], TAG_MODULE);
        position += 1;
        leb128(bytes, &mut position);
        for _ in 0..leb128(bytes, &mut position) {
            leb128(bytes, &mut position);
            assert_eq!(bytes[position], TAG_UNDEFINED);
            position += 1;
        }
        for _ in 0..leb128(bytes, &mut position) {
            let export_type = bytes[position];
            position += 1;
            leb128(bytes, &mut position);
            if export_type != EXPORT_TYPE_LOCAL {
                leb128(bytes, &mut position);
            }
            leb128(bytes, &mut position);
        }
        for _ in 0..leb128(bytes, &mut position) {
            leb128(bytes, &mut position);
        }
        for _ in 0..leb128(bytes, &mut position) {
            leb128(bytes, &mut position);
            position += 1;
            leb128(bytes, &mut position);
            leb128(bytes, &mut position);
        }
        position += 1;
        assert_eq!(bytes[position], TAG_FUNCTION_BYTECODE);
        position += 1 + 2 + 1;
        leb128(bytes, &mut position);
        for _ in 0..4 {
            leb128(bytes, &mut position);
        }
        leb128(bytes, &mut position);
        let closure_var_count = leb128(bytes, &mut position);
        leb128(bytes, &mut position);
        let code_length = leb128(bytes, &mut position) as usize;
        for _ in 0..leb128(bytes, &mut position) {
            leb128(bytes, &mut position);
            leb128(bytes, &mut position);
            leb128(bytes, &mut position);
            position += 1;
        }
        for _ in 0..closure_var_count {
            leb128(bytes, &mut position);
            leb128(bytes, &mut position);
            position += 2;
        }
        (position, code_length)
    }

    fn holds_string(haystack: &[u8], needle: &[u8]) -> bool {
        let mut encoded = vec![TAG_STRING];
        let mut header = u32::try_from(needle.len()).unwrap() << 1;
        loop {
            let byte = u8::try_from(header & 0x7f).unwrap();
            header >>= 7;
            if header == 0 {
                encoded.push(byte);
                break;
            }
            encoded.push(byte | 0x80);
        }
        encoded.extend_from_slice(needle);
        haystack
            .windows(encoded.len())
            .any(|window| window == encoded.as_slice())
    }

    #[test]
    #[allow(unsafe_code, reason = "the count is a C function of the QuickJS unit")]
    fn the_opcode_table_names_every_opcode_once() {
        let table = opcodes();
        // SAFETY: the function answers a constant.
        let count = unsafe { ffi::qjs_bytecode_abi_opcode_count() };
        assert_eq!(table.len(), usize::try_from(count).unwrap());
        assert!(table.len() <= 256);
        let mut names = HashSet::new();
        for opcode in table {
            assert_ne!(opcode.name, "");
            assert_ne!(opcode.format, "", "{}", opcode.name);
            assert!(opcode.size >= 1, "{}", opcode.name);
            assert!(
                names.insert(opcode.name),
                "two opcodes named {}",
                opcode.name
            );
        }
        for name in ["get_loc", "put_loc", "return", "regexp", "push_i32"] {
            assert!(names.contains(name), "{name}");
        }
    }

    #[test]
    fn the_compilers_instructions_decode_by_the_opcode_table() {
        let (_runtime, realm) = realm();
        let table = opcodes();
        for (source, emitted) in [
            (
                "export default 1;",
                &["push_1", "put_var_ref0", "return_async"][..],
            ),
            (
                "let n = 0; for (let i = 0; i < 5; i++) { n += i; } export { n };",
                &["push_0", "push_5", "lt", "post_inc", "goto8", "put_loc0"][..],
            ),
            (
                "export function f(a, ...rest) { try { return a ?? rest.length; } \
                 finally { globalThis.x = 1; } }",
                &["fclosure8"][..],
            ),
            (
                "export const g = async function* () { yield await 1; };",
                &[][..],
            ),
            (
                "export class A { #x = 1; static s = 'S'; get x() { return this.#x; } }",
                &["define_class", "private_symbol", "push_const8", "set_loc0"][..],
            ),
            (
                "var o = {p: 1}; export function w() { return o?.p + `${o.p}`; }",
                &["object", "define_field"][..],
            ),
            ("function f() {} f(1, 2);", &["call2", "push_2"][..]),
        ] {
            let bytes = realm
                .compile_module_bytecode("abi.mjs", source)
                .unwrap_or_else(|error| panic!("{source}: {error}"));
            assert_eq!(bytes[0], format_version(), "{source}");
            let (start, length) = module_function_code(&bytes);
            let mut position = start;
            let mut seen = BTreeSet::new();
            while position < start + length {
                let opcode = usize::from(bytes[position]);
                assert!(
                    opcode < table.len(),
                    "{source}: byte {opcode} at {position}"
                );
                assert_ne!(table[opcode].name, "invalid", "{source}");
                seen.insert(table[opcode].name);
                position += usize::from(table[opcode].size);
            }
            assert_eq!(
                position,
                start + length,
                "{source}: the code decodes to its length"
            );
            for name in emitted {
                assert!(seen.contains(name), "{source}: no {name} in {seen:?}");
            }
        }
    }

    #[test]
    fn the_atom_table_has_the_engines_kinds() {
        let table = atoms();
        assert_eq!(table[0].kind, AtomKind::Null);
        assert!(
            table
                .iter()
                .any(|atom| atom.kind == AtomKind::String && atom.text == "length")
        );
        assert!(
            table
                .iter()
                .any(|atom| atom.kind == AtomKind::Symbol && atom.text == "Symbol.iterator")
        );
        assert_eq!(
            table
                .iter()
                .filter(|atom| atom.kind == AtomKind::PrivateSymbol)
                .count(),
            1
        );
    }

    #[test]
    fn regexp_bytecode_equals_what_a_literal_carries() {
        let (_runtime, realm) = realm();
        let compiler = RegExpCompiler::new().unwrap();
        for (pattern, flags) in [
            ("a+b", "gi"),
            ("(\\d+)-(?<word>[a-z]+)", "y"),
            ("[\\u{1F600}-\\u{1F64F}]", "u"),
            ("é+[à-ÿ]", "i"),
            ("x", ""),
        ] {
            let regexp = compiler.compile(&utf16(pattern), flags).unwrap();
            let module = realm
                .compile_module_bytecode("re.mjs", &format!("export default /{pattern}/{flags};"))
                .unwrap();
            assert!(
                holds_string(&module, &regexp),
                "/{pattern}/{flags} carries other bytes"
            );
        }
    }

    #[test]
    fn regexp_syntax_errors_are_errors() {
        let compiler = RegExpCompiler::new().unwrap();
        for (pattern, flags) in [
            ("(", ""),
            ("[b-a]", ""),
            ("a", "gg"),
            ("a", "uv"),
            ("a", "q"),
        ] {
            let error = compiler
                .compile(&utf16(pattern), flags)
                .expect_err("refused");
            assert_eq!(
                error.kind,
                ErrorKind::Syntax,
                "/{pattern}/{flags}: {error:?}"
            );
        }
        assert!(compiler.compile(&utf16("a"), "g").is_ok());
    }

    #[test]
    fn regexp_patterns_are_code_units() {
        let compiler = RegExpCompiler::new().unwrap();
        let lone = compiler.compile(&[0xd800], "").unwrap();
        let replacement = compiler.compile(&[0xfffd], "").unwrap();
        assert_ne!(lone, replacement);
    }
}
