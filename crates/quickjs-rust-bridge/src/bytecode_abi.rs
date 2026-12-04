//! The pinned `QuickJS` fork's bytecode format, as data: the format version,
//! the opcode table of the final bytecode, the built-in atom table, and the
//! constants a writer of the serialized format needs. It is the
//! `bytecode-abi` feature's, and holds no reader, writer or verifier.
//!
//! Everything here is generated at build time from `vendor/quickjs`
//! (`quickjs-opcode.h`, `quickjs-atom.h`, and the `enum`s and `#define`s of
//! `quickjs.c` and `libregexp.h`) by `build/bytecode_abi.rs`. With the
//! feature the build compiles `quickjs.c` in one translation unit with a
//! static assertion for every value generated here, so a table that
//! disagrees with the compiled engine fails the build; the atom texts and
//! kinds, which C cannot compare at compile time, are compared with a new
//! runtime's atom table by this module's tests.
//!
//! Each opcode's `size` counts the opcode byte and its operands; `pops` and
//! `pushes` are its fixed stack effect, to which the `npop` formats add the
//! 16-bit operand and the `npopx` format (`call0`..`call3`) the opcode's
//! distance from `call0`, as the fork's stack-size computation does.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opcode {
    pub name: &'static str,
    pub size: u8,
    pub pops: u8,
    pub pushes: u8,
    pub format: OperandFormat,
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
    pub name: &'static str,
    pub text: &'static str,
    pub kind: AtomKind,
}

#[must_use]
pub fn builtin_string_atom(text: &str) -> Option<u32> {
    ATOMS
        .iter()
        .position(|atom| atom.kind == AtomKind::String && atom.text == text)
        .and_then(|index| u32::try_from(index).ok())
}

include!(concat!(env!("OUT_DIR"), "/bytecode_abi.rs"));

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::{
        ATOMS, AtomKind, BC_VERSION, JS_ATOM_END, OP_COUNT, OPCODES, OperandFormat,
        builtin_string_atom, export_type, op, tag,
    };
    use crate::ffi;
    use crate::implementation::{Context, ErrorKind, RegExpCompiler, Runtime};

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
        assert_eq!(bytes[0], BC_VERSION);
        let mut position = 1;
        let atom_count = leb128(bytes, &mut position);
        for _ in 0..atom_count {
            let header = leb128(bytes, &mut position);
            position += ((header >> 1) as usize) << (header & 1);
        }
        assert_eq!(bytes[position], tag::MODULE);
        position += 1;
        leb128(bytes, &mut position);
        for _ in 0..leb128(bytes, &mut position) {
            leb128(bytes, &mut position);
            assert_eq!(bytes[position], tag::UNDEFINED);
            position += 1;
        }
        for _ in 0..leb128(bytes, &mut position) {
            let export_type = bytes[position];
            position += 1;
            leb128(bytes, &mut position);
            if export_type != export_type::LOCAL {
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
        assert_eq!(bytes[position], tag::FUNCTION_BYTECODE);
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
        let mut encoded = vec![tag::STRING];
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
    #[allow(
        unsafe_code,
        reason = "the atom check is a C function of the generated QuickJS unit"
    )]
    fn atom_table_equals_a_new_runtimes_atoms() {
        // SAFETY: the function makes and frees a runtime of its own.
        let mismatch = unsafe { ffi::qjs_bytecode_abi_atom_mismatch() };
        assert_eq!(mismatch, -1, "first built-in atom that differs");
    }

    #[test]
    fn tables_have_the_shapes_the_format_needs() {
        assert_eq!(OPCODES.len(), OP_COUNT);
        assert_eq!(OPCODES[usize::from(op::INVALID)].name, "invalid");
        assert_eq!(OPCODES[usize::from(op::GOTO)].name, "goto");
        assert_eq!(OPCODES[usize::from(op::GOTO)].size, 5);
        assert_eq!(OPCODES[usize::from(op::GOTO)].format, OperandFormat::Label);
        assert_eq!(OPCODES[usize::from(op::CALL0)].format, OperandFormat::Npopx);
        assert_eq!(op::PUSH_MINUS1, op::NOP + 1);
        for opcode in &OPCODES {
            assert!(opcode.size >= 1, "{}", opcode.name);
        }

        assert_eq!(ATOMS.len(), JS_ATOM_END as usize);
        assert_eq!(ATOMS[0].kind, AtomKind::Null);
        assert_eq!(ATOMS[1].text, "null");
        let private: Vec<_> = ATOMS
            .iter()
            .filter(|atom| atom.kind == AtomKind::PrivateSymbol)
            .map(|atom| atom.text)
            .collect();
        assert_eq!(private, ["<brand>"]);
        let length = builtin_string_atom("length").expect("a built-in atom");
        assert_eq!(ATOMS[length as usize].text, "length");
        assert_eq!(builtin_string_atom("Symbol.iterator"), None);
        let mut texts = HashSet::new();
        for atom in ATOMS.iter().filter(|atom| atom.kind == AtomKind::String) {
            assert!(
                texts.insert(atom.text),
                "two string atoms read {}",
                atom.text
            );
        }
    }

    #[test]
    fn the_compilers_instructions_decode_by_the_opcode_table() {
        let (_runtime, realm) = realm();
        for source in [
            "export default 1;",
            "let n = 0; for (let i = 0; i < 5; i++) { n += i; } export { n };",
            "export function f(a, ...rest) { try { return a ?? rest.length; } \
             finally { globalThis.x = 1; } }",
            "export const g = async function* () { yield await 1; };",
            "export class A { #x = 1; static s = 'S'; get x() { return this.#x; } }",
            "var o = {p: 1}; export function w() { return o?.p + `${o.p}`; }",
        ] {
            let bytes = realm
                .compile_module_bytecode("abi.mjs", source)
                .unwrap_or_else(|error| panic!("{source}: {error}"));
            assert_eq!(bytes[0], BC_VERSION, "{source}");
            let (start, length) = module_function_code(&bytes);
            let mut position = start;
            while position < start + length {
                let opcode = usize::from(bytes[position]);
                assert!(opcode < OP_COUNT, "{source}: byte {opcode} at {position}");
                assert_ne!(opcode, usize::from(op::INVALID), "{source}");
                position += usize::from(OPCODES[opcode].size);
            }
            assert_eq!(
                position,
                start + length,
                "{source}: the code decodes to its length"
            );
        }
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
