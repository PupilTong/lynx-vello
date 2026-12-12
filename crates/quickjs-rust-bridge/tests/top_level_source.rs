//! The source text a compile keeps for the functions at its top level.
//!
//! A text whose last line is `TOP_LEVEL_FUNCTION_SOURCE_UNUSED` keeps none for
//! the functions defined at its top level, and every function nested in them
//! keeps its own; the `CommonJS` wrapper a synchronous load compiles keeps none
//! with no comment asked of the file. What a realm keeps is read through
//! `Function.prototype.toString`, and what a compile writes as the number of
//! times a comment inside one nested function occurs in its bytecode: once
//! for that function's own source, and once more for a wrapper that kept its
//! source.

use std::sync::Arc;

use quickjs_rust_bridge::{
    CompiledKind, Context, EvalOptions, EvalSource, ModuleCode, RequiredBody, RequiredCode,
    RequiredKind, RequiredSource, Runtime, SourceType, TOP_LEVEL_FUNCTION_SOURCE_UNUSED, Value,
};

const MARK: &str = "/* a comment only the inner function holds */";

const NATIVE: &str = "() {\n    [native code]\n}";

fn inner() -> String {
    format!("function inner(a) {{ {MARK} return a + 1; }}")
}

fn comment_line() -> String {
    format!("\n{TOP_LEVEL_FUNCTION_SOURCE_UNUSED}")
}

fn wrapped(tail: &str) -> String {
    format!(
        "(function wrapper() {{\n{}\nclass Shape {{ area() {{ return 0; }} }}\n\
         globalThis.wrapper = wrapper;\n\
         globalThis.texts = [inner, Shape, Shape.prototype.area, (x) => x * 2].map(String);\n\
         }})();{tail}",
        inner()
    )
}

fn nested_texts() -> Vec<String> {
    vec![
        inner(),
        "class Shape { area() { return 0; } }".to_owned(),
        "area() { return 0; }".to_owned(),
        "(x) => x * 2".to_owned(),
    ]
}

fn marks(bytes: &[u8]) -> usize {
    bytes
        .windows(MARK.len())
        .filter(|window| *window == MARK.as_bytes())
        .count()
}

fn compile(text: &str) -> Vec<u8> {
    let runtime = Runtime::new().unwrap();
    let realm = runtime.create_context().unwrap();
    assert!(!realm.strips_source());
    realm
        .compile_module_bytecode("app:///card.js", text)
        .unwrap()
}

fn text_of(value: &Value) -> String {
    String::from_utf16(&value.to_utf16().unwrap()).unwrap()
}

fn global(realm: &Context, expression: &str) -> String {
    text_of(
        &realm
            .evaluate(EvalSource::new(expression), EvalOptions::default())
            .unwrap(),
    )
}

fn read_back(realm: &Context) -> (String, Vec<String>) {
    let texts = global(realm, "globalThis.texts.join('\\u0000')");
    (
        global(realm, "String(globalThis.wrapper)"),
        texts.split('\0').map(str::to_owned).collect(),
    )
}

fn evaluated(text: &str) -> (String, Vec<String>) {
    let mut runtime = Runtime::new().unwrap();
    let realm = runtime.create_context().unwrap();
    let evaluation = realm
        .evaluate(
            EvalSource::new(text),
            EvalOptions {
                source_type: SourceType::Module,
                ..EvalOptions::default()
            },
        )
        .unwrap();
    runtime.drain_pending_jobs(&realm).unwrap();
    assert!(realm.settled_promise_result(&evaluation).unwrap().is_some());
    read_back(&realm)
}

fn loaded(text: &str, code: ModuleCode<'_>) -> (String, Vec<String>, Vec<Vec<u8>>) {
    let mut runtime = Runtime::new().unwrap();
    let realm = runtime.create_context().unwrap();
    realm
        .complete_module_with("app:///card.js", "app:///card.js", text, code)
        .unwrap();
    let load = realm.load_module("app:///card.js").unwrap();
    runtime.drain_pending_jobs(&realm).unwrap();
    assert!(realm.settled_promise_result(&load).unwrap().is_some());
    let captured = std::iter::from_fn(|| realm.take_compiled())
        .map(|compiled| {
            assert_eq!(compiled.kind, CompiledKind::Module);
            compiled.bytecode
        })
        .collect();
    let (wrapper, texts) = read_back(&realm);
    (wrapper, texts, captured)
}

#[test]
fn the_comment_drops_the_wrappers_source_and_keeps_every_nested_functions() {
    let bare = compile(&format!("{}\nglobalThis.inner = inner;", inner()));
    assert_eq!(marks(&bare), 1, "a function's own source holds the mark");
    assert_eq!(
        marks(&compile(&wrapped(&comment_line()))),
        marks(&bare),
        "a wrapper whose text ends with the comment adds no copy of its body"
    );
    assert_eq!(marks(&compile(&wrapped(""))), 2, "without it, it does");
    assert_eq!(
        marks(&compile(&wrapped(&format!("\r{}", comment_line())))),
        1,
        "a CRLF line end before the comment"
    );
}

#[test]
fn only_a_last_line_that_is_exactly_the_comment_counts() {
    let comment = TOP_LEVEL_FUNCTION_SOURCE_UNUSED;
    let (head, tail) = comment.split_at(comment.len() - 1);
    for ending in [
        format!("\n{comment}\n"),
        format!("\n{comment}\nvoid 0;"),
        format!("\n{comment} "),
        format!("\n {comment}"),
        format!(" {comment}"),
        format!("\n{head}"),
        format!("\n{comment}d"),
        format!("\n{head}{}", tail.to_uppercase()),
        format!("\n/*{comment}*/"),
        format!("\n{}", comment.replacen("//#", "//@", 1)),
    ] {
        assert_eq!(marks(&compile(&wrapped(&ending))), 2, "{ending:?}");
    }
}

#[test]
fn a_realm_reads_no_source_for_the_wrapper_and_all_of_it_for_what_it_defines() {
    let native_wrapper = format!("function wrapper{NATIVE}");
    for (wrapper, texts) in [evaluated(&wrapped(&comment_line())), {
        let (wrapper, texts, _) = loaded(&wrapped(&comment_line()), ModuleCode::Compile);
        (wrapper, texts)
    }] {
        assert_eq!(wrapper, native_wrapper);
        assert_eq!(texts, nested_texts());
    }
    let (wrapper, texts) = evaluated(&wrapped(""));
    assert!(wrapper.starts_with("function wrapper() {\n"), "{wrapper}");
    assert_eq!(texts, nested_texts());
}

#[test]
fn a_capture_is_written_without_the_wrappers_source_and_reads_back_without_it() {
    let text = wrapped(&comment_line());
    let (wrapper, texts, captured) = loaded(&text, ModuleCode::Capture);
    assert_eq!(wrapper, format!("function wrapper{NATIVE}"));
    assert_eq!(texts, nested_texts());
    let [bytecode] = captured.as_slice() else {
        panic!("one capture, of the one module: {}", captured.len());
    };
    assert_eq!(marks(bytecode), 1);

    let (read_wrapper, read_texts, kept) = loaded(&text, ModuleCode::Cached(bytecode));
    assert!(
        kept.is_empty(),
        "a module read from bytecode is not captured"
    );
    assert_eq!((read_wrapper, read_texts), (wrapper, texts));
}

#[test]
fn every_function_at_the_top_level_loses_its_source() {
    let (_, texts) = evaluated(&format!(
        "{}\nclass Top {{ m() {{ return 1; }} }}\nconst arrow = () => 1;\n\
         globalThis.texts = [inner, Top, Top.prototype.m, arrow].map(String);\n\
         globalThis.wrapper = null;{}",
        inner(),
        comment_line()
    ));
    assert_eq!(
        texts,
        [
            format!("function inner{NATIVE}"),
            format!("function Top{NATIVE}"),
            format!("function m{NATIVE}"),
            format!("function arrow{NATIVE}"),
        ]
    );
}

fn required(kind: RequiredKind, text: &str) -> (String, Vec<u8>) {
    let mut runtime = Runtime::new().unwrap();
    let mut realm = runtime.create_context().unwrap();
    let text: Arc<str> = Arc::from(text);
    realm
        .register_synchronous_loader_with_code("test:require", "loadModuleSync", move |url, _| {
            Ok(RequiredCode {
                source: RequiredSource {
                    url: url.to_owned(),
                    body: RequiredBody::Text(Arc::clone(&text)),
                    kind,
                },
                cached: None,
                capture: true,
            })
        })
        .unwrap();
    let evaluation = realm
        .evaluate(
            EvalSource::new(
                "import { loadModuleSync } from 'test:require';\n\
                 const loaded = loadModuleSync('app:///lib.js', 'exports, require, module');\n\
                 if (loaded.kind === 'commonjs') {\n\
                   const module = { exports: {} };\n\
                   loaded.value.call(module.exports, module.exports, null, module);\n\
                   globalThis.texts = [module.exports.inner, module.exports.wrapper].map(String);\n\
                 }",
            ),
            EvalOptions {
                source_type: SourceType::Module,
                ..EvalOptions::default()
            },
        )
        .unwrap();
    runtime.drain_pending_jobs(&realm).unwrap();
    assert!(realm.settled_promise_result(&evaluation).unwrap().is_some());
    let compiled = realm.take_compiled().expect("a capture");
    assert!(realm.take_compiled().is_none());
    (
        global(&realm, "globalThis.texts.join('\\u0000')"),
        compiled.bytecode,
    )
}

#[test]
fn the_commonjs_wrapper_keeps_no_source_and_the_file_keeps_all_of_its_own() {
    let file = format!(
        "{}\nmodule.exports.inner = inner;\nmodule.exports.wrapper = arguments.callee;",
        inner()
    );
    let (texts, bytecode) = required(RequiredKind::CommonJs, &file);
    assert_eq!(texts, format!("{}\0function {NATIVE}", inner()));
    assert_eq!(marks(&bytecode), 1);
}

#[test]
fn a_module_a_synchronous_load_compiles_reads_the_comment_too() {
    for (tail, expected) in [(comment_line(), 1), (String::new(), 2)] {
        let (_, bytecode) = required(RequiredKind::Module, &wrapped(&tail));
        assert_eq!(marks(&bytecode), expected, "{tail:?}");
    }
}
