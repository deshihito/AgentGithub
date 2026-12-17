use agh_core::types::ResourceRef;
use agh_verify::contracts::{
    CollisionKind, Language, SymbolKind, detect_contract_collisions, extract_call_sites,
    extract_public_symbols, fnv1a_64_hex, to_contract_resource,
};
use std::collections::BTreeMap;

#[test]
fn extract_rust_python_and_typescript_public_symbols() {
    let rust_src = r#"
// pub fn commented_out(x: i32) -> i32 { x }
fn private_helper() {}
pub(crate) fn crate_only() {}

pub fn compute(x: i32) -> i32 {
    x * 2
}

pub async fn fetch_item(id: u64, force: bool) -> String {
    format!("{id}:{force}")
}

pub struct Config {
    pub retries: u32,
}

pub trait Evaluator {
    fn score(&self, input: &str) -> f64;
}
"#;
    let rust_syms = extract_public_symbols("src/math.rs", rust_src);
    assert_eq!(rust_syms.len(), 4);

    let compute = rust_syms
        .iter()
        .find(|s| s.name == "compute")
        .expect("compute");
    assert_eq!(compute.language, Language::Rust);
    assert_eq!(compute.kind, SymbolKind::Function);
    assert_eq!(compute.arity, Some(1));
    assert_eq!(compute.signature, "pub fn compute(x: i32) -> i32");
    assert_eq!(compute.signature_hash, fnv1a_64_hex(&compute.signature));
    assert_eq!(compute.signature_hash.len(), 16);

    let contract_res = to_contract_resource(compute);
    assert_eq!(
        contract_res,
        ResourceRef::Contract {
            symbol: "src/math.rs::compute".to_string(),
            signature_hash: compute.signature_hash.clone(),
        }
    );

    let fetch = rust_syms
        .iter()
        .find(|s| s.name == "fetch_item")
        .expect("fetch_item");
    assert_eq!(fetch.arity, Some(2));
    assert!(
        rust_syms
            .iter()
            .any(|s| s.name == "Config" && s.kind == SymbolKind::Struct && s.arity.is_none())
    );
    assert!(
        rust_syms
            .iter()
            .any(|s| s.name == "Evaluator" && s.kind == SymbolKind::Trait && s.arity.is_none())
    );

    let py_src = r#"
# def commented(a): pass
def _private_fn(x):
    return x

def compute(x: int, y: int = 1) -> int:
    """def fake_in_docstring(z): pass"""
    return x + y

class Pipeline(Base):
    def run(self, item: str) -> bool:
        return True
"#;
    let py_syms = extract_public_symbols("pkg/math.py", py_src);
    assert_eq!(py_syms.len(), 3);
    let py_compute = py_syms
        .iter()
        .find(|s| s.name == "compute")
        .expect("compute");
    assert_eq!(py_compute.language, Language::Python);
    assert_eq!(py_compute.kind, SymbolKind::Function);
    assert_eq!(py_compute.arity, Some(2));

    let py_run = py_syms.iter().find(|s| s.name == "run").expect("run");
    assert_eq!(py_run.arity, Some(1)); // `self` excluded
    assert!(
        py_syms
            .iter()
            .any(|s| s.name == "Pipeline" && s.kind == SymbolKind::Class && s.arity.is_none())
    );

    let ts_src = r#"
/* export function ignored(a: number): void {} */
function internalHelper() {}

export function compute(x: number, y?: number): number {
    return x + (y ?? 0);
}

export interface ResultPayload {
    ok: boolean;
    value: number;
}

export class Engine extends BaseEngine {
    run() {}
}
"#;
    let ts_syms = extract_public_symbols("src/math.ts", ts_src);
    assert_eq!(ts_syms.len(), 3);
    let ts_compute = ts_syms
        .iter()
        .find(|s| s.name == "compute")
        .expect("compute");
    assert_eq!(ts_compute.language, Language::TypeScript);
    assert_eq!(ts_compute.kind, SymbolKind::Function);
    assert_eq!(ts_compute.arity, Some(2));
    assert!(
        ts_syms
            .iter()
            .any(|s| s.name == "ResultPayload" && s.kind == SymbolKind::Interface)
    );
    assert!(
        ts_syms
            .iter()
            .any(|s| s.name == "Engine" && s.kind == SymbolKind::Class)
    );
}

#[test]
fn cross_file_layer2_build_conflict_detected_with_precision() {
    // Base has `pub fn compute(x: i32) -> i32` in `src/math.rs`.
    let mut base = BTreeMap::new();
    base.insert(
        "src/math.rs".to_string(),
        "pub fn compute(x: i32) -> i32 {\n    x + 1\n}\n".to_string(),
    );

    // Branch A adds a required parameter `y: i32` in `src/math.rs`.
    let mut branch_a = base.clone();
    branch_a.insert(
        "src/math.rs".to_string(),
        "pub fn compute(x: i32, y: i32) -> i32 {\n    x + y\n}\n".to_string(),
    );

    // Branch B adds a disjoint file `src/caller.rs` calling `compute(42)` with 1 arg.
    // Textual git merge-tree would report ZERO conflict because files are disjoint.
    let mut branch_b = base.clone();
    branch_b.insert(
        "src/caller.rs".to_string(),
        "use crate::math::compute;\n\npub fn run() -> i32 {\n    compute(42)\n}\n".to_string(),
    );

    let collisions = detect_contract_collisions(&base, &branch_a, &branch_b);
    assert_eq!(collisions.len(), 1);
    let c = &collisions[0];
    assert_eq!(c.kind, CollisionKind::ArityMismatch);
    assert_eq!(c.symbol_name, "compute");
    assert_eq!(c.definition_path, "src/math.rs");
    assert_eq!(c.call_site.path, "src/caller.rs");
    assert_eq!(c.call_site.line, 4);
    assert_eq!(c.call_site.callee, "compute");
    assert_eq!(c.call_site.arg_count, 1);
    assert_eq!(c.producer_branch, "branch_a");
    assert_eq!(c.consumer_branch, "branch_b");
}

#[test]
fn compatible_changes_produce_zero_collisions() {
    let mut base = BTreeMap::new();
    base.insert(
        "src/math.rs".to_string(),
        "pub fn compute(x: i32) -> i32 {\n    x + 1\n}\n".to_string(),
    );
    base.insert(
        "pkg/calc.py".to_string(),
        "def scale(x: int) -> int:\n    return x * 2\n".to_string(),
    );

    // Branch A edits only the body of Rust `compute` (signature unchanged) and adds an
    // optional defaulted parameter in Python `scale(x: int, factor: int = 2)`.
    let mut branch_a = base.clone();
    branch_a.insert(
        "src/math.rs".to_string(),
        "pub fn compute(x: i32) -> i32 {\n    // faster implementation\n    x.saturating_add(1)\n}\n"
            .to_string(),
    );
    branch_a.insert(
        "pkg/calc.py".to_string(),
        "def scale(x: int, factor: int = 2) -> int:\n    return x * factor\n".to_string(),
    );

    // Branch B adds callers in completely disjoint files.
    let mut branch_b = base.clone();
    branch_b.insert(
        "src/caller.rs".to_string(),
        "pub fn run() -> i32 {\n    compute(42)\n}\n".to_string(),
    );
    branch_b.insert(
        "pkg/use_calc.py".to_string(),
        "def main():\n    return scale(10)\n".to_string(),
    );

    let collisions = detect_contract_collisions(&base, &branch_a, &branch_b);
    assert!(
        collisions.is_empty(),
        "expected zero collisions for compatible changes, got: {collisions:?}"
    );
}

#[test]
fn symbol_removal_and_symmetric_branch_b_mutation_detected() {
    let mut base = BTreeMap::new();
    base.insert(
        "src/api.ts".to_string(),
        "export function parseToken(raw: string): string {\n  return raw.trim();\n}\n".to_string(),
    );

    // Branch A adds a caller in `src/app.ts`.
    let mut branch_a = base.clone();
    branch_a.insert(
        "src/app.ts".to_string(),
        "import { parseToken } from './api';\nconst t = parseToken('abc');\n".to_string(),
    );

    // Branch B removes `parseToken` from `src/api.ts`.
    let mut branch_b = base.clone();
    branch_b.insert(
        "src/api.ts".to_string(),
        "export function decodeToken(raw: string): string {\n  return raw.trim();\n}\n".to_string(),
    );

    let collisions = detect_contract_collisions(&base, &branch_a, &branch_b);
    assert_eq!(collisions.len(), 1);
    assert_eq!(collisions[0].kind, CollisionKind::SymbolRemoved);
    assert_eq!(collisions[0].producer_branch, "branch_b");
    assert_eq!(collisions[0].consumer_branch, "branch_a");
    assert_eq!(collisions[0].symbol_name, "parseToken");
}

#[test]
fn call_site_extraction_handles_nested_args_strings_and_ignores_comments() {
    let rust_src = r#"
// compute(1, 2, 3)
pub fn caller() {
    println!("compute(1, 2)");
    let _ = compute(foo(1, 2), "a, b, c",);
}
"#;
    let calls = extract_call_sites("src/caller.rs", rust_src);
    assert_eq!(calls.len(), 2);
    let compute_call = calls
        .iter()
        .find(|c| c.callee == "compute")
        .expect("compute");
    assert_eq!(compute_call.arg_count, 2);
    assert_eq!(compute_call.line, 5);

    let foo_call = calls.iter().find(|c| c.callee == "foo").expect("foo");
    assert_eq!(foo_call.arg_count, 2);
}
