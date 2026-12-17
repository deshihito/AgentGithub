//! Structural AST symbol & public contract collision detector (Layer 2 Build Conflicts, Phase 4-2 / #19).
//!
//! Extracts public symbols and normalized signatures across Rust, Python, and TypeScript
//! using a fast, zero-external-dependency structural parser with deterministic FNV-1a
//! signature hashing, and detects cross-file semantic contract collisions where one branch
//! mutates or removes a public symbol while another branch adds or retains an incompatible
//! call site in a disjoint file.

use agh_core::types::ResourceRef;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// Supported source languages for structural symbol and call-site extraction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    Rust,
    Python,
    TypeScript,
}

impl Language {
    /// Detect language from a file path extension.
    pub fn from_path(path: &str) -> Option<Self> {
        let lower = path.to_ascii_lowercase();
        if lower.ends_with(".rs") {
            Some(Self::Rust)
        } else if lower.ends_with(".py") {
            Some(Self::Python)
        } else if lower.ends_with(".ts")
            || lower.ends_with(".tsx")
            || lower.ends_with(".mts")
            || lower.ends_with(".cts")
        {
            Some(Self::TypeScript)
        } else {
            None
        }
    }
}

/// Kind of extracted public symbol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SymbolKind {
    Function,
    Struct,
    Trait,
    Class,
    Interface,
}

/// A public symbol and its normalized signature extracted from a source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PublicSymbol {
    pub language: Language,
    pub path: String,
    pub name: String,
    pub kind: SymbolKind,
    pub arity: Option<usize>,
    pub signature: String,
    pub signature_hash: String,
}

/// A function call site and argument arity extracted from a source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallSite {
    pub path: String,
    pub line: usize,
    pub callee: String,
    pub arg_count: usize,
}

/// Classification of a detected Layer 2 semantic contract collision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CollisionKind {
    ArityMismatch,
    SignatureChanged,
    SymbolRemoved,
}

/// A detected cross-branch Layer 2 Build Conflict between a public symbol change and a call site.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractCollision {
    pub kind: CollisionKind,
    pub symbol_name: String,
    pub definition_path: String,
    pub call_site: CallSite,
    pub producer_branch: String,
    pub consumer_branch: String,
    pub base_signature: Option<String>,
    pub updated_signature: Option<String>,
    pub reason: String,
}

/// Compute a deterministic 64-bit FNV-1a hash formatted as 16 lowercase hex characters.
pub fn fnv1a_64_hex(input: &str) -> String {
    const OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = OFFSET_BASIS;
    for byte in input.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(PRIME);
    }
    format!("{hash:016x}")
}

/// Convert an extracted `PublicSymbol` into an `agh_core::types::ResourceRef::Contract`
/// for integration with `ChangeIntent`.
pub fn to_contract_resource(symbol: &PublicSymbol) -> ResourceRef {
    ResourceRef::Contract {
        symbol: format!("{}::{}", symbol.path, symbol.name),
        signature_hash: symbol.signature_hash.clone(),
    }
}

/// Extract all public symbols from `source` for a file at `path`.
pub fn extract_public_symbols(path: &str, source: &str) -> Vec<PublicSymbol> {
    let Some(language) = Language::from_path(path) else {
        return Vec::new();
    };
    let clean = strip_comments_and_strings(source, language);
    match language {
        Language::Rust => extract_rust_symbols(path, &clean),
        Language::Python => extract_python_symbols(path, &clean),
        Language::TypeScript => extract_typescript_symbols(path, &clean),
    }
}

/// Extract all function call sites and their argument arities from `source` at `path`.
pub fn extract_call_sites(path: &str, source: &str) -> Vec<CallSite> {
    let Some(language) = Language::from_path(path) else {
        return Vec::new();
    };
    let clean = strip_comments_and_strings(source, language);
    let bytes = clean.as_bytes();
    let len = bytes.len();
    let mut calls = Vec::new();
    let mut line = 1usize;
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        if b == b'\n' {
            line += 1;
            i += 1;
            continue;
        }
        if is_ident_start(b) {
            let start = i;
            let ident_line = line;
            i += 1;
            while i < len && is_ident_continue(bytes[i]) {
                i += 1;
            }
            let ident = &clean[start..i];

            // Skip Rust macro invocations (`foo!(...)`).
            if language == Language::Rust && i < len && bytes[i] == b'!' {
                continue;
            }

            // Skip horizontal whitespace (and optional turbofish `::<...>`) before `(`.
            let mut j = i;
            while j < len && (bytes[j] == b' ' || bytes[j] == b'\t') {
                j += 1;
            }
            if language == Language::Rust
                && j + 2 < len
                && bytes[j] == b':'
                && bytes[j + 1] == b':'
                && bytes[j + 2] == b'<'
                && let Some(end_angle) = find_matching_angle(bytes, j + 2)
            {
                j = end_angle + 1;
                while j < len && (bytes[j] == b' ' || bytes[j] == b'\t') {
                    j += 1;
                }
            }

            if j < len && bytes[j] == b'(' {
                if is_non_call_keyword(ident, language)
                    || is_declaration_context(&clean, start, language)
                {
                    continue;
                }
                if let Some(close_idx) = find_matching_delim(bytes, j, b'(', b')') {
                    let arg_slice = &clean[j + 1..close_idx];
                    let arg_count = count_arguments(arg_slice);
                    calls.push(CallSite {
                        path: path.to_string(),
                        line: ident_line,
                        callee: ident.to_string(),
                        arg_count,
                    });
                }
            }
            continue;
        }
        i += 1;
    }

    calls
}

/// Detect Layer 2 Build Conflicts across `base_files`, `branch_a_files`, and `branch_b_files`.
///
/// Checks both directions symmetrically:
/// - `branch_a` mutates or removes a public symbol while `branch_b` adds or retains an
///   incompatible call site.
/// - `branch_b` mutates or removes a public symbol while `branch_a` adds or retains an
///   incompatible call site.
pub fn detect_contract_collisions(
    base_files: &BTreeMap<String, String>,
    branch_a_files: &BTreeMap<String, String>,
    branch_b_files: &BTreeMap<String, String>,
) -> Vec<ContractCollision> {
    let mut collisions = Vec::new();
    detect_one_direction(
        base_files,
        branch_a_files,
        branch_b_files,
        "branch_a",
        "branch_b",
        &mut collisions,
    );
    detect_one_direction(
        base_files,
        branch_b_files,
        branch_a_files,
        "branch_b",
        "branch_a",
        &mut collisions,
    );

    collisions.sort_by(|a, b| {
        (
            &a.definition_path,
            &a.symbol_name,
            &a.call_site.path,
            a.call_site.line,
            &a.producer_branch,
        )
            .cmp(&(
                &b.definition_path,
                &b.symbol_name,
                &b.call_site.path,
                b.call_site.line,
                &b.producer_branch,
            ))
    });
    collisions.dedup();
    collisions
}

fn detect_one_direction(
    base_files: &BTreeMap<String, String>,
    producer_files: &BTreeMap<String, String>,
    consumer_files: &BTreeMap<String, String>,
    producer_branch: &str,
    consumer_branch: &str,
    out: &mut Vec<ContractCollision>,
) {
    let base_symbols = extract_repo_symbols(base_files);
    let producer_symbols = extract_repo_symbols(producer_files);

    type SymbolChange = (PublicSymbol, Option<PublicSymbol>);

    // Collect every public symbol that the producer branch mutated or removed relative to base.
    let mut changed_symbols: Vec<SymbolChange> = Vec::new();
    for (key, base_sym) in &base_symbols {
        match producer_symbols.get(key) {
            None => changed_symbols.push((base_sym.clone(), None)),
            Some(prod_sym) if prod_sym.signature_hash != base_sym.signature_hash => {
                changed_symbols.push((base_sym.clone(), Some(prod_sym.clone())));
            }
            Some(_) => {}
        }
    }

    if changed_symbols.is_empty() {
        return;
    }

    // Index changed symbols by (language, symbol_name).
    let mut by_name: BTreeMap<(Language, String), Vec<SymbolChange>> = BTreeMap::new();
    for entry in changed_symbols {
        by_name
            .entry((entry.0.language, entry.0.name.clone()))
            .or_default()
            .push(entry);
    }

    // Inspect call sites in consumer_files.
    for (call_path, consumer_src) in consumer_files {
        let Some(call_lang) = Language::from_path(call_path) else {
            continue;
        };

        let consumer_modified = base_files.get(call_path) != Some(consumer_src);
        let producer_modified = producer_files.get(call_path) != base_files.get(call_path);

        // If consumer did not touch this file AND producer updated it, producer's update wins
        // in a 3-way merge so this file does not retain a stale call site.
        if !consumer_modified && producer_modified {
            continue;
        }

        let call_sites = extract_call_sites(call_path, consumer_src);
        for call in call_sites {
            let Some(candidates) = by_name.get(&(call_lang, call.callee.clone())) else {
                continue;
            };

            for (base_sym, prod_opt) in candidates {
                match prod_opt {
                    None => {
                        out.push(ContractCollision {
                            kind: CollisionKind::SymbolRemoved,
                            symbol_name: base_sym.name.clone(),
                            definition_path: base_sym.path.clone(),
                            call_site: call.clone(),
                            producer_branch: producer_branch.to_string(),
                            consumer_branch: consumer_branch.to_string(),
                            base_signature: Some(base_sym.signature.clone()),
                            updated_signature: None,
                            reason: format!(
                                "{producer_branch} removed public symbol '{}' in '{}' while {consumer_branch} calls it at '{}:{}'",
                                base_sym.name, base_sym.path, call.path, call.line
                            ),
                        });
                    }
                    Some(prod_sym) => {
                        if let Some((kind, reason)) = check_call_compatibility(
                            base_sym,
                            prod_sym,
                            &call,
                            producer_branch,
                            consumer_branch,
                        ) {
                            out.push(ContractCollision {
                                kind,
                                symbol_name: base_sym.name.clone(),
                                definition_path: base_sym.path.clone(),
                                call_site: call.clone(),
                                producer_branch: producer_branch.to_string(),
                                consumer_branch: consumer_branch.to_string(),
                                base_signature: Some(base_sym.signature.clone()),
                                updated_signature: Some(prod_sym.signature.clone()),
                                reason,
                            });
                        }
                    }
                }
            }
        }
    }
}

fn check_call_compatibility(
    base_sym: &PublicSymbol,
    prod_sym: &PublicSymbol,
    call: &CallSite,
    producer_branch: &str,
    consumer_branch: &str,
) -> Option<(CollisionKind, String)> {
    if prod_sym.kind == SymbolKind::Function {
        let (min_arity, max_arity) = signature_arity_bounds(&prod_sym.signature, prod_sym.language);
        let too_few = call.arg_count < min_arity;
        let too_many = max_arity.is_some_and(|max| call.arg_count > max);

        if too_few || too_many {
            let expected = match max_arity {
                Some(max) if min_arity == max => format!("{min_arity}"),
                Some(max) => format!("{min_arity}..={max}"),
                None => format!(">={min_arity}"),
            };
            return Some((
                CollisionKind::ArityMismatch,
                format!(
                    "{producer_branch} changed '{}' in '{}' to require {expected} args ('{}'), incompatible with {consumer_branch} call with {} arg(s) at '{}:{}'",
                    prod_sym.name,
                    prod_sym.path,
                    prod_sym.signature,
                    call.arg_count,
                    call.path,
                    call.line
                ),
            ));
        }

        // If the call's arity is within bounds, check whether the change is strictly an
        // additive optional/default parameter extension (backwards-compatible).
        if is_additive_optional_extension(base_sym, prod_sym) {
            return None;
        }
    }

    Some((
        CollisionKind::SignatureChanged,
        format!(
            "{producer_branch} mutated public contract '{}' in '{}' ('{}' -> '{}') while {consumer_branch} calls it at '{}:{}'",
            prod_sym.name,
            prod_sym.path,
            base_sym.signature,
            prod_sym.signature,
            call.path,
            call.line
        ),
    ))
}

fn is_additive_optional_extension(base_sym: &PublicSymbol, prod_sym: &PublicSymbol) -> bool {
    let (Some(base_params), Some(prod_params)) = (
        extract_signature_params(&base_sym.signature),
        extract_signature_params(&prod_sym.signature),
    ) else {
        return false;
    };

    if prod_params.len() <= base_params.len() {
        return false;
    }

    // All original parameters must remain identical in order, and every newly appended
    // parameter must be optional/defaulted.
    if base_params != prod_params[..base_params.len()] {
        return false;
    }
    prod_params[base_params.len()..]
        .iter()
        .all(|p| is_optional_param(p, prod_sym.language))
}

fn extract_repo_symbols(
    files: &BTreeMap<String, String>,
) -> BTreeMap<(String, String, SymbolKind), PublicSymbol> {
    let mut map = BTreeMap::new();
    for (path, content) in files {
        for sym in extract_public_symbols(path, content) {
            map.insert((sym.path.clone(), sym.name.clone(), sym.kind), sym);
        }
    }
    map
}

// ---------------------------------------------------------------------------
// Rust structural symbol extractor
// ---------------------------------------------------------------------------

fn extract_rust_symbols(path: &str, clean: &str) -> Vec<PublicSymbol> {
    let mut symbols = Vec::new();
    let bytes = clean.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        if let Some(word_end) = match_keyword_at(clean, i, "pub") {
            let mut cursor = skip_ws(bytes, word_end);

            // Skip crate/super-restricted visibility such as `pub(crate)` or `pub(super)`.
            if cursor < len && bytes[cursor] == b'(' {
                i = word_end;
                continue;
            }

            // Consume optional Rust function qualifiers: `default`, `const`, `async`, `unsafe`, `extern "..."`.
            let mut qualifiers: Vec<&str> = Vec::new();
            loop {
                let mut matched = false;
                for kw in ["const", "async", "unsafe"] {
                    if let Some(end) = match_keyword_at(clean, cursor, kw) {
                        qualifiers.push(kw);
                        cursor = skip_ws(bytes, end);
                        matched = true;
                        break;
                    }
                }
                if !matched && let Some(end) = match_keyword_at(clean, cursor, "extern") {
                    cursor = skip_ws(bytes, end);
                    if cursor < len && bytes[cursor] == b'"' {
                        cursor += 1;
                        while cursor < len && bytes[cursor] != b'"' {
                            cursor += 1;
                        }
                        if cursor < len {
                            cursor += 1;
                        }
                        cursor = skip_ws(bytes, cursor);
                    }
                    qualifiers.push("extern");
                    matched = true;
                }
                if !matched {
                    break;
                }
            }

            if let Some(fn_end) = match_keyword_at(clean, cursor, "fn") {
                if let Some((sym, next_i)) = parse_rust_fn(path, clean, fn_end, &qualifiers) {
                    symbols.push(sym);
                    i = next_i;
                    continue;
                }
            } else if let Some(struct_end) = match_keyword_at(clean, cursor, "struct") {
                if let Some((sym, next_i)) =
                    parse_rust_type_decl(path, clean, struct_end, SymbolKind::Struct, "struct")
                {
                    symbols.push(sym);
                    i = next_i;
                    continue;
                }
            } else if let Some(trait_end) = match_keyword_at(clean, cursor, "trait")
                && let Some((sym, next_i)) =
                    parse_rust_type_decl(path, clean, trait_end, SymbolKind::Trait, "trait")
            {
                symbols.push(sym);
                i = next_i;
                continue;
            }

            i = word_end;
            continue;
        }
        i += 1;
    }

    symbols
}

fn parse_rust_fn(
    path: &str,
    clean: &str,
    after_fn: usize,
    qualifiers: &[&str],
) -> Option<(PublicSymbol, usize)> {
    let bytes = clean.as_bytes();
    let name_start = skip_ws(bytes, after_fn);
    let (name, mut cursor) = read_ident(clean, name_start)?;
    cursor = skip_ws(bytes, cursor);

    let mut generics = String::new();
    if cursor < bytes.len()
        && bytes[cursor] == b'<'
        && let Some(end_angle) = find_matching_angle(bytes, cursor)
    {
        generics = normalize_ws(&clean[cursor..=end_angle]);
        cursor = skip_ws(bytes, end_angle + 1);
    }

    if cursor >= bytes.len() || bytes[cursor] != b'(' {
        return None;
    }
    let close_paren = find_matching_delim(bytes, cursor, b'(', b')')?;
    let raw_params = &clean[cursor + 1..close_paren];
    let params = split_top_level(raw_params, b',');
    let arity = count_rust_params(&params);
    let norm_params = params
        .iter()
        .map(|p| normalize_ws(p))
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(", ");

    let mut after_params = skip_ws(bytes, close_paren + 1);
    let mut ret_clause = String::new();
    if after_params + 1 < bytes.len()
        && bytes[after_params] == b'-'
        && bytes[after_params + 1] == b'>'
    {
        let ret_start = after_params;
        let mut end = after_params + 2;
        while end < bytes.len() && bytes[end] != b'{' && bytes[end] != b';' {
            if match_keyword_at(clean, end, "where").is_some() {
                break;
            }
            end += 1;
        }
        ret_clause = format!(" {}", normalize_ws(&clean[ret_start..end]));
        after_params = end;
    }

    let qual_prefix = if qualifiers.is_empty() {
        String::new()
    } else {
        format!("{} ", qualifiers.join(" "))
    };
    let signature = format!("pub {qual_prefix}fn {name}{generics}({norm_params}){ret_clause}");
    let signature_hash = fnv1a_64_hex(&signature);

    Some((
        PublicSymbol {
            language: Language::Rust,
            path: path.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            arity: Some(arity),
            signature,
            signature_hash,
        },
        after_params,
    ))
}

fn parse_rust_type_decl(
    path: &str,
    clean: &str,
    after_kw: usize,
    kind: SymbolKind,
    kw: &str,
) -> Option<(PublicSymbol, usize)> {
    let bytes = clean.as_bytes();
    let name_start = skip_ws(bytes, after_kw);
    let (name, mut cursor) = read_ident(clean, name_start)?;
    let header_end = find_decl_body_start(bytes, cursor);
    let header_tail = normalize_ws(&clean[cursor..header_end]);

    let body_sig = if header_end < bytes.len() && bytes[header_end] == b'{' {
        if let Some(close_brace) = find_matching_delim(bytes, header_end, b'{', b'}') {
            cursor = close_brace + 1;
            format!(
                " {{ {} }}",
                normalize_ws(&clean[header_end + 1..close_brace])
            )
        } else {
            cursor = header_end + 1;
            String::new()
        }
    } else {
        cursor = header_end.min(bytes.len());
        String::new()
    };

    let tail_part = if header_tail.is_empty() {
        String::new()
    } else {
        format!(" {header_tail}")
    };
    let signature = format!("pub {kw} {name}{tail_part}{body_sig}");
    let signature_hash = fnv1a_64_hex(&signature);

    Some((
        PublicSymbol {
            language: Language::Rust,
            path: path.to_string(),
            name: name.to_string(),
            kind,
            arity: None,
            signature,
            signature_hash,
        },
        cursor,
    ))
}

// ---------------------------------------------------------------------------
// Python structural symbol extractor
// ---------------------------------------------------------------------------

fn extract_python_symbols(path: &str, clean: &str) -> Vec<PublicSymbol> {
    let mut symbols = Vec::new();
    let bytes = clean.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // Only inspect starts of lines (after optional indentation).
        let line_start = i;
        while i < len && (bytes[i] == b' ' || bytes[i] == b'\t') {
            i += 1;
        }

        let mut cursor = i;
        let is_async = if let Some(end) = match_keyword_at(clean, cursor, "async") {
            cursor = skip_ws(bytes, end);
            true
        } else {
            false
        };

        if let Some(def_end) = match_keyword_at(clean, cursor, "def") {
            if let Some((sym, next_i)) = parse_python_def(path, clean, def_end, is_async) {
                symbols.push(sym);
                i = advance_to_next_line(bytes, next_i);
                continue;
            }
        } else if !is_async
            && let Some(class_end) = match_keyword_at(clean, cursor, "class")
            && let Some((sym, next_i)) = parse_python_class(path, clean, class_end)
        {
            symbols.push(sym);
            i = advance_to_next_line(bytes, next_i);
            continue;
        }

        i = advance_to_next_line(bytes, line_start);
    }

    symbols
}

fn parse_python_def(
    path: &str,
    clean: &str,
    after_def: usize,
    is_async: bool,
) -> Option<(PublicSymbol, usize)> {
    let bytes = clean.as_bytes();
    let name_start = skip_ws(bytes, after_def);
    let (name, mut cursor) = read_ident(clean, name_start)?;
    if name.starts_with('_') {
        return None;
    }
    cursor = skip_ws(bytes, cursor);
    if cursor >= bytes.len() || bytes[cursor] != b'(' {
        return None;
    }
    let close_paren = find_matching_delim(bytes, cursor, b'(', b')')?;
    let raw_params = &clean[cursor + 1..close_paren];
    let params = split_top_level(raw_params, b',');
    let arity = count_python_params(&params);
    let norm_params = params
        .iter()
        .map(|p| normalize_ws(p))
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(", ");

    let mut end = close_paren + 1;
    while end < bytes.len() && bytes[end] != b':' && bytes[end] != b'\n' {
        end += 1;
    }
    let ret_part = normalize_ws(&clean[close_paren + 1..end]);
    let ret_clause = if ret_part.is_empty() {
        String::new()
    } else {
        format!(" {ret_part}")
    };
    let async_prefix = if is_async { "async " } else { "" };
    let signature = format!("{async_prefix}def {name}({norm_params}){ret_clause}");
    let signature_hash = fnv1a_64_hex(&signature);

    Some((
        PublicSymbol {
            language: Language::Python,
            path: path.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            arity: Some(arity),
            signature,
            signature_hash,
        },
        end,
    ))
}

fn parse_python_class(
    path: &str,
    clean: &str,
    after_class: usize,
) -> Option<(PublicSymbol, usize)> {
    let bytes = clean.as_bytes();
    let name_start = skip_ws(bytes, after_class);
    let (name, cursor) = read_ident(clean, name_start)?;
    if name.starts_with('_') {
        return None;
    }

    let mut end = cursor;
    while end < bytes.len() && bytes[end] != b':' && bytes[end] != b'\n' {
        end += 1;
    }
    let bases = normalize_ws(&clean[cursor..end]);
    let signature = if bases.is_empty() {
        format!("class {name}")
    } else {
        format!("class {name}{bases}")
    };
    let signature_hash = fnv1a_64_hex(&signature);

    Some((
        PublicSymbol {
            language: Language::Python,
            path: path.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Class,
            arity: None,
            signature,
            signature_hash,
        },
        end,
    ))
}

// ---------------------------------------------------------------------------
// TypeScript structural symbol extractor
// ---------------------------------------------------------------------------

fn extract_typescript_symbols(path: &str, clean: &str) -> Vec<PublicSymbol> {
    let mut symbols = Vec::new();
    let bytes = clean.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        if let Some(export_end) = match_keyword_at(clean, i, "export") {
            let mut cursor = skip_ws(bytes, export_end);
            let mut qualifiers: Vec<&str> = Vec::new();
            loop {
                let mut matched = false;
                for kw in ["default", "declare", "async", "abstract"] {
                    if let Some(end) = match_keyword_at(clean, cursor, kw) {
                        qualifiers.push(kw);
                        cursor = skip_ws(bytes, end);
                        matched = true;
                        break;
                    }
                }
                if !matched {
                    break;
                }
            }

            if let Some(fn_end) = match_keyword_at(clean, cursor, "function") {
                if let Some((sym, next_i)) = parse_ts_function(path, clean, fn_end, &qualifiers) {
                    symbols.push(sym);
                    i = next_i;
                    continue;
                }
            } else if let Some(iface_end) = match_keyword_at(clean, cursor, "interface") {
                if let Some((sym, next_i)) =
                    parse_ts_type_decl(path, clean, iface_end, SymbolKind::Interface, "interface")
                {
                    symbols.push(sym);
                    i = next_i;
                    continue;
                }
            } else if let Some(class_end) = match_keyword_at(clean, cursor, "class")
                && let Some((sym, next_i)) =
                    parse_ts_type_decl(path, clean, class_end, SymbolKind::Class, "class")
            {
                symbols.push(sym);
                i = next_i;
                continue;
            }

            i = export_end;
            continue;
        }
        i += 1;
    }

    symbols
}

fn parse_ts_function(
    path: &str,
    clean: &str,
    after_fn: usize,
    qualifiers: &[&str],
) -> Option<(PublicSymbol, usize)> {
    let bytes = clean.as_bytes();
    let name_start = skip_ws(bytes, after_fn);
    let (name, mut cursor) = read_ident(clean, name_start)?;
    cursor = skip_ws(bytes, cursor);

    let mut generics = String::new();
    if cursor < bytes.len()
        && bytes[cursor] == b'<'
        && let Some(end_angle) = find_matching_angle(bytes, cursor)
    {
        generics = normalize_ws(&clean[cursor..=end_angle]);
        cursor = skip_ws(bytes, end_angle + 1);
    }

    if cursor >= bytes.len() || bytes[cursor] != b'(' {
        return None;
    }
    let close_paren = find_matching_delim(bytes, cursor, b'(', b')')?;
    let raw_params = &clean[cursor + 1..close_paren];
    let params = split_top_level(raw_params, b',');
    let arity = count_ts_params(&params);
    let norm_params = params
        .iter()
        .map(|p| normalize_ws(p))
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(", ");

    let mut after_params = skip_ws(bytes, close_paren + 1);
    let mut ret_clause = String::new();
    if after_params < bytes.len() && bytes[after_params] == b':' {
        let ret_start = after_params;
        let mut end = after_params + 1;
        while end < bytes.len() && bytes[end] != b'{' && bytes[end] != b';' {
            end += 1;
        }
        ret_clause = format!(" {}", normalize_ws(&clean[ret_start..end]));
        after_params = end;
    }

    let qual_prefix = if qualifiers.is_empty() {
        String::new()
    } else {
        format!("{} ", qualifiers.join(" "))
    };
    let signature =
        format!("export {qual_prefix}function {name}{generics}({norm_params}){ret_clause}");
    let signature_hash = fnv1a_64_hex(&signature);

    Some((
        PublicSymbol {
            language: Language::TypeScript,
            path: path.to_string(),
            name: name.to_string(),
            kind: SymbolKind::Function,
            arity: Some(arity),
            signature,
            signature_hash,
        },
        after_params,
    ))
}

fn parse_ts_type_decl(
    path: &str,
    clean: &str,
    after_kw: usize,
    kind: SymbolKind,
    kw: &str,
) -> Option<(PublicSymbol, usize)> {
    let bytes = clean.as_bytes();
    let name_start = skip_ws(bytes, after_kw);
    let (name, cursor) = read_ident(clean, name_start)?;
    let header_end = find_decl_body_start(bytes, cursor);
    let header_tail = normalize_ws(&clean[cursor..header_end]);

    let (body_sig, next_i) = if header_end < bytes.len() && bytes[header_end] == b'{' {
        if let Some(close_brace) = find_matching_delim(bytes, header_end, b'{', b'}') {
            let body = if kind == SymbolKind::Interface {
                format!(
                    " {{ {} }}",
                    normalize_ws(&clean[header_end + 1..close_brace])
                )
            } else {
                String::new()
            };
            (body, close_brace + 1)
        } else {
            (String::new(), header_end + 1)
        }
    } else {
        (String::new(), header_end.min(bytes.len()))
    };

    let tail_part = if header_tail.is_empty() {
        String::new()
    } else {
        format!(" {header_tail}")
    };
    let signature = format!("export {kw} {name}{tail_part}{body_sig}");
    let signature_hash = fnv1a_64_hex(&signature);

    Some((
        PublicSymbol {
            language: Language::TypeScript,
            path: path.to_string(),
            name: name.to_string(),
            kind,
            arity: None,
            signature,
            signature_hash,
        },
        next_i,
    ))
}

// ---------------------------------------------------------------------------
// Parameter & arity helpers
// ---------------------------------------------------------------------------

fn count_rust_params(params: &[String]) -> usize {
    params
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .filter(|p| !is_rust_self_param(p))
        .count()
}

fn is_rust_self_param(param: &str) -> bool {
    let p = param.trim();
    p == "self"
        || p == "&self"
        || p == "&mut self"
        || p == "mut self"
        || p.starts_with("&'") && p.ends_with("self")
}

fn count_python_params(params: &[String]) -> usize {
    params
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty() && *p != "/" && *p != "*")
        .enumerate()
        .filter(|(idx, p)| {
            !(*idx == 0
                && (*p == "self" || *p == "cls" || p.starts_with("self:") || p.starts_with("cls:")))
        })
        .count()
}

fn count_ts_params(params: &[String]) -> usize {
    params
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .filter(|p| !p.starts_with("this:"))
        .count()
}

fn extract_signature_params(signature: &str) -> Option<Vec<String>> {
    let bytes = signature.as_bytes();
    let open = bytes.iter().position(|&b| b == b'(')?;
    let close = find_matching_delim(bytes, open, b'(', b')')?;
    let raw = &signature[open + 1..close];
    let params = split_top_level(raw, b',')
        .into_iter()
        .map(|p| normalize_ws(&p))
        .filter(|p| !p.is_empty())
        .collect();
    Some(params)
}

fn signature_arity_bounds(signature: &str, lang: Language) -> (usize, Option<usize>) {
    let Some(params) = extract_signature_params(signature) else {
        return (0, Some(0));
    };

    let mut min_arity = 0usize;
    let mut max_arity = 0usize;
    let mut variadic = false;

    for (idx, raw) in params.iter().enumerate() {
        let p = raw.trim();
        if p.is_empty() {
            continue;
        }
        match lang {
            Language::Rust => {
                if is_rust_self_param(p) {
                    continue;
                }
                min_arity += 1;
                max_arity += 1;
            }
            Language::Python => {
                if p == "/" || p == "*" {
                    continue;
                }
                if idx == 0
                    && (p == "self"
                        || p == "cls"
                        || p.starts_with("self:")
                        || p.starts_with("cls:"))
                {
                    continue;
                }
                if p.starts_with('*') {
                    variadic = true;
                    continue;
                }
                max_arity += 1;
                if !is_optional_param(p, lang) {
                    min_arity += 1;
                }
            }
            Language::TypeScript => {
                if p.starts_with("this:") {
                    continue;
                }
                if p.starts_with("...") {
                    variadic = true;
                    continue;
                }
                max_arity += 1;
                if !is_optional_param(p, lang) {
                    min_arity += 1;
                }
            }
        }
    }

    (min_arity, if variadic { None } else { Some(max_arity) })
}

fn is_optional_param(param: &str, lang: Language) -> bool {
    let p = param.trim();
    match lang {
        Language::Rust => false,
        Language::Python => p.starts_with('*') || has_top_level_char(p, b'='),
        Language::TypeScript => {
            if p.starts_with("...") || has_top_level_char(p, b'=') {
                return true;
            }
            // Check `name?: Type`
            let bytes = p.as_bytes();
            let mut i = 0;
            while i < bytes.len() && is_ident_continue(bytes[i]) {
                i += 1;
            }
            i < bytes.len() && bytes[i] == b'?'
        }
    }
}

fn has_top_level_char(s: &str, target: u8) -> bool {
    let mut depth = 0usize;
    for b in s.bytes() {
        match b {
            b'(' | b'[' | b'{' | b'<' => depth += 1,
            b')' | b']' | b'}' | b'>' => depth = depth.saturating_sub(1),
            c if c == target && depth == 0 => return true,
            _ => {}
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Lexical & comment-stripping utilities
// ---------------------------------------------------------------------------

fn strip_comments_and_strings(source: &str, lang: Language) -> String {
    let bytes = source.as_bytes();
    let len = bytes.len();
    let mut out = Vec::with_capacity(len);
    let mut i = 0usize;

    while i < len {
        let b = bytes[i];
        match lang {
            Language::Rust | Language::TypeScript => {
                // Line comment `// ...`
                if b == b'/' && i + 1 < len && bytes[i + 1] == b'/' {
                    out.push(b' ');
                    out.push(b' ');
                    i += 2;
                    while i < len && bytes[i] != b'\n' {
                        out.push(b' ');
                        i += 1;
                    }
                    continue;
                }
                // Block comment `/* ... */`
                if b == b'/' && i + 1 < len && bytes[i + 1] == b'*' {
                    out.push(b' ');
                    out.push(b' ');
                    i += 2;
                    while i < len {
                        if bytes[i] == b'*' && i + 1 < len && bytes[i + 1] == b'/' {
                            out.push(b' ');
                            out.push(b' ');
                            i += 2;
                            break;
                        }
                        out.push(if bytes[i] == b'\n' { b'\n' } else { b' ' });
                        i += 1;
                    }
                    continue;
                }
                // Double-quoted string (and TS single-quoted / template string)
                if b == b'"' || (lang == Language::TypeScript && (b == b'\'' || b == b'`')) {
                    let quote = b;
                    out.push(quote);
                    i += 1;
                    while i < len {
                        if bytes[i] == b'\\' && i + 1 < len {
                            out.push(b' ');
                            out.push(if bytes[i + 1] == b'\n' { b'\n' } else { b' ' });
                            i += 2;
                            continue;
                        }
                        if bytes[i] == quote {
                            out.push(quote);
                            i += 1;
                            break;
                        }
                        out.push(if bytes[i] == b'\n' { b'\n' } else { b' ' });
                        i += 1;
                    }
                    continue;
                }
                // Rust char literal `'x'` or `'\n'` (must not eat lifetimes like `'a`)
                if lang == Language::Rust && b == b'\'' {
                    if i + 2 < len && bytes[i + 1] != b'\\' && bytes[i + 2] == b'\'' {
                        out.extend_from_slice(b"' '");
                        i += 3;
                        continue;
                    }
                    if i + 3 < len && bytes[i + 1] == b'\\' && bytes[i + 3] == b'\'' {
                        out.extend_from_slice(b"'  '");
                        i += 4;
                        continue;
                    }
                }
                out.push(b);
                i += 1;
            }
            Language::Python => {
                // Line comment `# ...`
                if b == b'#' {
                    while i < len && bytes[i] != b'\n' {
                        out.push(b' ');
                        i += 1;
                    }
                    continue;
                }
                // Triple-quoted string
                if (b == b'"' || b == b'\'')
                    && i + 2 < len
                    && bytes[i + 1] == b
                    && bytes[i + 2] == b
                {
                    let q = b;
                    out.extend_from_slice(&[q, q, q]);
                    i += 3;
                    while i < len {
                        if bytes[i] == b'\\' && i + 1 < len {
                            out.push(b' ');
                            out.push(if bytes[i + 1] == b'\n' { b'\n' } else { b' ' });
                            i += 2;
                            continue;
                        }
                        if i + 2 < len && bytes[i] == q && bytes[i + 1] == q && bytes[i + 2] == q {
                            out.extend_from_slice(&[q, q, q]);
                            i += 3;
                            break;
                        }
                        out.push(if bytes[i] == b'\n' { b'\n' } else { b' ' });
                        i += 1;
                    }
                    continue;
                }
                // Single or double-quoted string
                if b == b'"' || b == b'\'' {
                    let q = b;
                    out.push(q);
                    i += 1;
                    while i < len {
                        if bytes[i] == b'\\' && i + 1 < len {
                            out.push(b' ');
                            out.push(if bytes[i + 1] == b'\n' { b'\n' } else { b' ' });
                            i += 2;
                            continue;
                        }
                        if bytes[i] == q {
                            out.push(q);
                            i += 1;
                            break;
                        }
                        out.push(if bytes[i] == b'\n' { b'\n' } else { b' ' });
                        i += 1;
                    }
                    continue;
                }
                out.push(b);
                i += 1;
            }
        }
    }

    String::from_utf8(out).unwrap_or_default()
}

fn is_declaration_context(clean: &str, ident_start: usize, lang: Language) -> bool {
    let prefix = clean[..ident_start].trim_end();
    let prev_word = prefix
        .rsplit(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .next()
        .unwrap_or("");
    match lang {
        Language::Rust => matches!(prev_word, "fn" | "struct" | "enum" | "trait" | "type"),
        Language::Python => matches!(prev_word, "def" | "class"),
        Language::TypeScript => matches!(prev_word, "function" | "class" | "interface"),
    }
}

fn is_non_call_keyword(ident: &str, lang: Language) -> bool {
    let common = [
        "if", "else", "for", "while", "return", "match", "switch", "catch", "typeof", "sizeof",
        "await", "yield", "import", "from", "assert", "with", "elif", "except", "lambda", "del",
        "in", "not", "and", "or", "is", "new", "throw", "case", "default", "do",
    ];
    if common.contains(&ident) {
        return true;
    }
    match lang {
        Language::Rust => matches!(
            ident,
            "fn" | "pub" | "let" | "mut" | "where" | "impl" | "loop"
        ),
        Language::Python => matches!(ident, "def" | "class" | "async"),
        Language::TypeScript => {
            matches!(
                ident,
                "function" | "class" | "interface" | "export" | "const" | "let" | "var"
            )
        }
    }
}

fn count_arguments(arg_slice: &str) -> usize {
    let trimmed = arg_slice.trim();
    if trimmed.is_empty() {
        return 0;
    }
    split_top_level(trimmed, b',')
        .into_iter()
        .filter(|part| !part.trim().is_empty())
        .count()
}

fn split_top_level(input: &str, sep: u8) -> Vec<String> {
    let mut parts = Vec::new();
    let bytes = input.as_bytes();
    let mut start = 0usize;
    let mut paren = 0usize;
    let mut bracket = 0usize;
    let mut brace = 0usize;
    let mut angle = 0usize;

    for (i, &b) in bytes.iter().enumerate() {
        match b {
            b'(' => paren += 1,
            b')' => paren = paren.saturating_sub(1),
            b'[' => bracket += 1,
            b']' => bracket = bracket.saturating_sub(1),
            b'{' => brace += 1,
            b'}' => brace = brace.saturating_sub(1),
            b'<' => angle += 1,
            b'>' => angle = angle.saturating_sub(1),
            c if c == sep && paren == 0 && bracket == 0 && brace == 0 && angle == 0 => {
                parts.push(input[start..i].to_string());
                start = i + 1;
            }
            _ => {}
        }
    }
    if start <= input.len() {
        parts.push(input[start..].to_string());
    }
    parts
}

fn find_matching_delim(bytes: &[u8], open_idx: usize, open: u8, close: u8) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, &b) in bytes.iter().enumerate().skip(open_idx) {
        if b == open {
            depth += 1;
        } else if b == close {
            depth -= 1;
            if depth == 0 {
                return Some(idx);
            }
        }
    }
    None
}

fn find_matching_angle(bytes: &[u8], open_idx: usize) -> Option<usize> {
    let mut depth = 0usize;
    for (idx, &b) in bytes.iter().enumerate().skip(open_idx) {
        match b {
            b'<' => depth += 1,
            b'>' => {
                if idx > 0 && bytes[idx - 1] == b'-' {
                    continue;
                }
                depth -= 1;
                if depth == 0 {
                    return Some(idx);
                }
            }
            b'{' | b';' => return None,
            _ => {}
        }
    }
    None
}

fn find_decl_body_start(bytes: &[u8], start: usize) -> usize {
    let mut idx = start;
    while idx < bytes.len() && bytes[idx] != b'{' && bytes[idx] != b';' {
        idx += 1;
    }
    idx
}

fn match_keyword_at(s: &str, idx: usize, kw: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if idx > bytes.len() {
        return None;
    }
    if idx > 0 && is_ident_continue(bytes[idx - 1]) {
        return None;
    }
    if !bytes[idx..].starts_with(kw.as_bytes()) {
        return None;
    }
    let end = idx + kw.len();
    if end < bytes.len() && is_ident_continue(bytes[end]) {
        return None;
    }
    Some(end)
}

fn read_ident(s: &str, start: usize) -> Option<(&str, usize)> {
    let bytes = s.as_bytes();
    if start >= bytes.len() || !is_ident_start(bytes[start]) {
        return None;
    }
    let mut end = start + 1;
    while end < bytes.len() && is_ident_continue(bytes[end]) {
        end += 1;
    }
    Some((&s[start..end], end))
}

fn skip_ws(bytes: &[u8], mut idx: usize) -> usize {
    while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
        idx += 1;
    }
    idx
}

fn advance_to_next_line(bytes: &[u8], mut idx: usize) -> usize {
    while idx < bytes.len() && bytes[idx] != b'\n' {
        idx += 1;
    }
    if idx < bytes.len() && bytes[idx] == b'\n' {
        idx + 1
    } else {
        idx
    }
}

fn normalize_ws(s: &str) -> String {
    let tokens: Vec<&str> = s.split_whitespace().collect();
    tokens.join(" ")
}

fn is_ident_start(b: u8) -> bool {
    b.is_ascii_alphabetic() || b == b'_'
}

fn is_ident_continue(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Collect unique symbol names referenced across call sites (utility for downstream consumers).
pub fn referenced_callees(calls: &[CallSite]) -> BTreeSet<String> {
    calls.iter().map(|c| c.callee.clone()).collect()
}
