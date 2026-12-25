//! Python language extractor (tree-sitter based).
//!
//! Pure, deterministic extraction: `(path, content) -> ExtractedFile`.
//! Syntax-level only; cross-file resolution happens in `resolve.rs`.

use crate::facts;
use crate::model::{
    push_store_ref, Call, Entrypoint, ExtractedFile, FnRhs, Import, ImportType, LanguageExtractor,
    Retry, Route, SemanticFact, SourceFile, StoreBinding, StoreOp, StoreRef, Symbol, SymbolKind,
    Test, TestKind, TypeBind,
};
use tree_sitter::{Node, Parser};
use std::collections::{BTreeMap, BTreeSet};
// trace:v1 id=impl.scc.extract.python work=WORK-SCC-004 satisfies=REQ-SCC-IR

/// Python extractor. Uses the tree-sitter-python grammar.
pub struct PythonExtractor {
    language: tree_sitter::Language,
}

// trace:exempt reason=internal-detail
impl Default for PythonExtractor {
    fn default() -> Self {
        PythonExtractor {
            language: tree_sitter_python::LANGUAGE.into(),
        }
    }
}

// trace:exempt reason=internal-detail
impl LanguageExtractor for PythonExtractor {
    fn language(&self) -> &'static str {
        "python"
    }

    fn extract(&self, file: &SourceFile) -> ExtractedFile {
        let src = file.content.as_bytes();
        let mut parser = Parser::new();
        if parser.set_language(&self.language).is_err() {
            return ExtractedFile::default();
        }
        let Some(tree) = parser.parse(&file.content, None) else {
            return ExtractedFile::default();
        };
        let module_name = facts::module_stem(&file.path);
        let path = file.path.clone();
        // Two binding prepasses seed definitions that source-order uses can
        // refer to (later module globals, factories, and earlier methods
        // reading class fields initialized later in __init__).
        let mut pre: Option<Ctx> = None;
        for _ in 0..2 {
            let mut pre_ctx = Ctx {
                module_name: module_name.clone(),
                path: path.clone(),
                ..Default::default()
            };
            if let Some(prev) = &pre {
                pre_ctx.store_bindings = prev.store_bindings.clone();
                pre_ctx.field_store_bindings = prev.field_store_bindings.clone();
                pre_ctx.function_store_bindings = prev.function_store_bindings.clone();
                pre_ctx.function_params = prev.function_params.clone();
                pre_ctx.callable_aliases = prev.callable_aliases.clone();
            }
            self.prepass_walk(tree.root_node(), &mut pre_ctx, src);
            pre = Some(pre_ctx);
        }
        let pre = pre.unwrap_or_default();
        let mut ctx = Ctx {
            module_name,
            path,
            field_store_bindings: pre.field_store_bindings,
            function_store_bindings: pre.function_store_bindings,
            function_params: pre.function_params,
            pre_store_bindings: pre.pre_store_bindings,
            ..Default::default()
        };
        self.walk(tree.root_node(), &mut ctx, src);
        ctx.into_extracted()
        }
}

// ---------------------------------------------------------------------------
// Node helpers
// ---------------------------------------------------------------------------

fn node_text<'a>(node: Option<Node<'a>>, src: &'a [u8]) -> &'a str {
    match node {
        Some(n) => n.utf8_text(src).unwrap_or(""),
        None => "",
    }
}

/// Collapse internal whitespace runs to single spaces; trim ends.
// trace:exempt reason=internal-detail
pub(crate) fn collapse(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut pending_ws = false;
    for ch in s.chars() {
        if ch.is_whitespace() {
            pending_ws = !out.is_empty();
        } else {
            if pending_ws {
                out.push(' ');
            }
            pending_ws = false;
            out.push(ch);
        }
    }
    out
}

fn clean(s: &str) -> String {
    collapse(s.trim())
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// Strip Python string literal quoting (and r/f/b/u prefixes).
fn strip_quotes(raw: &str) -> Option<String> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len()
        && matches!(
            bytes[i].to_ascii_lowercase(),
            b'r' | b'f' | b'b' | b'u'
        )
    {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let q = bytes[i];
    if q != b'\'' && q != b'"' {
        return None;
    }
    let mut count = 0;
    while i + count < bytes.len() && bytes[i + count] == q {
        count += 1;
    }
    let start = i + count;
    let mut j = bytes.len();
    while j > start && bytes[j - 1] == q {
        j -= 1;
    }
    if j <= start {
        return None;
    }
    Some(s[start..j].to_string())
}

/// Value of a string literal node (or concatenated string).
fn string_literal_value(node: Node, src: &[u8]) -> Option<String> {
    match node.kind() {
        "string" => strip_quotes(node_text(Some(node), src)),
        "concatenated_string" => {
            let mut out = String::new();
            let mut cursor = node.walk();
            for c in node.named_children(&mut cursor) {
                if c.kind() == "string" {
                    if let Some(p) = strip_quotes(node_text(Some(c), src)) {
                        out.push_str(&p);
                    }
                }
            }
            Some(out)
        }
        _ => None,
    }
}

/// First positional string argument of a call.
fn first_string_arg(call: Node, src: &[u8]) -> Option<String> {
    string_args(call, src).into_iter().next()
}

/// All positional string-literal arguments of a call, in order.
fn string_args(call: Node, src: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let Some(args) = call.child_by_field_name("arguments") else {
        return out;
    };
    let mut cursor = args.walk();
    for child in args.named_children(&mut cursor) {
        if child.kind() == "keyword_argument" {
            continue;
        }
        if let Some(s) = string_literal_value(child, src) {
            out.push(s);
        }
    }
    out
}

/// Case-insensitive keyword search with identifier boundaries; returns index
/// into the original string. `from` does not match `from_date` and `update`
/// does not match `updated_rows`.
fn find_ci(hay: &str, needle: &str) -> Option<usize> {
    let h = hay.as_bytes();
    let n = needle.as_bytes();
    if n.is_empty() || n.len() > h.len() {
        return None;
    }
    let ident = |c: char| c.is_alphanumeric() || c == '_' || c == '$';
    'outer: for i in 0..=(h.len() - n.len()) {
        let end = i + n.len();
        if !hay.is_char_boundary(i) || !hay.is_char_boundary(end) {
            continue;
        }
        if i > 0 && hay[..i].chars().next_back().is_some_and(&ident) {
            continue;
        }
        if end < hay.len() && hay[end..].chars().next().is_some_and(&ident) {
            continue;
        }
        for j in 0..n.len() {
            if !h[i + j].eq_ignore_ascii_case(&n[j]) {
                continue 'outer;
            }
        }
        return Some(i);
    }
    None
}

/// Recognized web-router receivers for decorators in files without a direct
/// FastAPI/Flask import (e.g. a `router` imported from a submodule).
fn is_python_router_receiver(dotted: &str) -> bool {
    let mut parts: Vec<&str> = dotted.split('.').collect();
    if parts.len() < 2 {
        return false;
    }
    parts.pop(); // drop the decorated method/path name
    let recognized = |name: &str| {
        matches!(
            name,
            "app" | "application" | "router" | "api" | "bp" | "blueprint"
        ) || name.ends_with("_router")
            || name.ends_with("_app")
            || name.ends_with("_bp")
            || name.ends_with("_blueprint")
            || name.starts_with("router_")
    };
    parts.iter().any(|part| recognized(part))
}

/// First dotted identifier (`foo` or `schema.foo`) at/after byte `from`.
fn first_dotted_after(s: &str, from: usize) -> Option<String> {
    let bytes = s.as_bytes();
    let mut i = from.min(bytes.len());
    while i < bytes.len() && !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    let start = i;
    let mut end = i;
    while end < bytes.len() {
        let c = bytes[end];
        if c.is_ascii_alphanumeric() || c == b'_' || c == b'.' {
            end += 1;
        } else {
            break;
        }
    }
    while end > start && bytes[end - 1] == b'.' {
        end -= 1;
    }
    if end == start {
        None
    } else {
        Some(s[start..end].to_string())
    }
}

fn words_after(s: &str, from: usize) -> Vec<String> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = from.min(bytes.len());
    while i < bytes.len() {
        while i < bytes.len() && !(bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        let mut end = i;
        while end < bytes.len() {
            let c = bytes[end];
            if c.is_ascii_alphanumeric() || c == b'_' || c == b'.' {
                end += 1;
            } else {
                break;
            }
        }
        while end > start && bytes[end - 1] == b'.' {
            end -= 1;
        }
        if end > start {
            out.push(s[start..end].to_string());
        }
        i = end;
    }
    out
}

/// Classify a SQL statement and extract its target table.
fn sql_op_table(sql: &str) -> (StoreOp, Option<String>) {
    const WRITE_KW: &[&str] = &["insert", "update", "delete", "replace", "merge"];
    const MIGRATE_KW: &[&str] = &["create", "alter", "drop"];
    const QUERY_KW: &[&str] = &["select", "show", "describe"];
    let mut best: Option<(usize, &str, StoreOp)> = None;
    for kw in WRITE_KW {
        if let Some(p) = find_ci(sql, kw) {
            if best.map(|(bp, _, _)| p < bp).unwrap_or(true) {
                best = Some((p, kw, StoreOp::Write));
            }
        }
    }
    for kw in MIGRATE_KW {
        if let Some(p) = find_ci(sql, kw) {
            if best.map(|(bp, _, _)| p < bp).unwrap_or(true) {
                best = Some((p, kw, StoreOp::Migrate));
            }
        }
    }
    for kw in QUERY_KW {
        if let Some(p) = find_ci(sql, kw) {
            if best.map(|(bp, _, _)| p < bp).unwrap_or(true) {
                best = Some((p, kw, StoreOp::Query));
            }
        }
    }
    let Some((pos, verb, op)) = best else {
        return (StoreOp::Query, None);
    };
    let table = extract_table(sql, verb, pos);
    (op, table)
}

fn extract_table(sql: &str, verb: &str, verb_pos: usize) -> Option<String> {
    match verb {
        "insert" | "replace" | "merge" => {
            let pos = find_ci(sql, "into")?;
            first_dotted_after(sql, pos + 4)
        }
        "update" => first_dotted_after(sql, verb_pos + 6),
        "delete" => {
            let pos = find_ci(sql, "from")?;
            first_dotted_after(sql, pos + 4)
        }
        "select" => {
            let pos = find_ci(sql, "from")?;
            first_dotted_after(sql, pos + 4)
        }
        "show" | "describe" => first_dotted_after(sql, verb_pos + verb.len()),
        "create" | "alter" | "drop" => {
            let words = words_after(sql, verb_pos + verb.len());
            if words.is_empty() {
                return None;
            }
            // CREATE INDEX [name] ON table
            if words.iter().take(3).any(|w| w.eq_ignore_ascii_case("index")) {
                for (i, w) in words.iter().enumerate() {
                    if w.eq_ignore_ascii_case("on") && i + 1 < words.len() {
                        return Some(words[i + 1].clone());
                    }
                }
                return None;
            }
            let mut i = 0;
            while i < words.len() {
                let lower = words[i].to_ascii_lowercase();
                if matches!(
                    lower.as_str(),
                    "table"
                        | "view"
                        | "sequence"
                        | "unique"
                        | "temporary"
                        | "temp"
                        | "materialized"
                        | "global"
                        | "local"
                        | "or"
                        | "replace"
                        | "if"
                        | "not"
                        | "exists"
                ) {
                    i += 1;
                } else {
                    break;
                }
            }
            words.get(i).cloned()
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Tables
// ---------------------------------------------------------------------------

const STORE_RECEIVERS: &[&str] = &[
    "db", "database", "session", "conn", "cursor", "pool", "engine", "client", "redis", "r",
    "mongo", "collection", "kafka", "producer", "consumer", "queue", "publisher", "broker", "es",
    "elasticsearch", "s3", "bucket", "storage", "supabase", "firestore", "dynamodb", "table",
    "cache",
];

/// Roots for which a string literal argument names the target (key/topic).
const STRING_TARGET_ROOTS: &[&str] = &[
    "redis", "r", "kafka", "producer", "consumer", "broker", "publisher", "queue",
];

const ROUTE_VERBS: &[&str] = &["get", "post", "put", "delete", "patch", "options", "head", "route"];

/// CFG evidence for a call site: `(conditional, control_block, inside_loop,
/// inside_try)`, walking ancestors from the call node up to (but excluding)
/// the nearest function/class/module boundary. A call inside a nested
/// function definition is NOT conditional (it is conditionally *defined*,
/// not conditionally *called*). The nearest control-flow block wins for
/// `control_block`; loop/try nesting accumulates independently, so a call
/// inside `if` within a `for` is still `inside_loop`.
fn call_cfg(node: tree_sitter::Node) -> (bool, Option<&'static str>, bool, bool) {
    let mut cur = node.parent();
    let mut inside_loop = false;
    let mut inside_try = false;
    let mut block: Option<&'static str> = None;
    // A `finally` body runs on every path — guaranteed, not an alternative —
    // so it contributes no branch evidence; skip the try_statement it
    // belongs to (the walk continues to any *outer* construct).
    let mut skip_next_try = false;
    while let Some(anc) = cur {
        match anc.kind() {
            "function_definition" | "class_definition" | "module" => break,
            "if_statement" => {
                block.get_or_insert("if");
            }
            "else_clause" => {
                block.get_or_insert("else");
            }
            "for_statement" | "while_statement" => {
                inside_loop = true;
                block
                    .get_or_insert(if anc.kind() == "for_statement" { "for" } else { "while" });
            }
            "try_statement" => {
                inside_try = true;
                if skip_next_try {
                    skip_next_try = false;
                } else {
                    block.get_or_insert("try");
                }
            }
            "except_clause" => {
                inside_try = true;
                block.get_or_insert("catch");
            }
            "finally_clause" => {
                inside_try = true;
                skip_next_try = true;
            }
            "with_statement" => {
                block.get_or_insert("with");
            }
            "match_statement" => {
                block.get_or_insert("match");
            }
            _ => {}
        }
        cur = anc.parent();
    }
    (block.is_some(), block, inside_loop, inside_try)
}

/// True when the call sits under an `await` expression (python) within its
/// enclosing function — the call is awaited, so its flow edge is Async.
fn call_is_awaited(node: tree_sitter::Node) -> bool {
    let mut cur = node.parent();
    while let Some(anc) = cur {
        match anc.kind() {
            "function_definition" | "class_definition" | "module" => return false,
            "await" => return true,
            _ => cur = anc.parent(),
        }
    }
    false
}

/// True when the call's result is consumed (assigned/returned/compared/
/// passed/awaited) rather than discarded as a bare statement. `await` and
/// parenthesized wrappers are skipped: `await foo()` as a statement
/// discards the value, `x = await foo()` uses it.
fn call_returns_value(node: tree_sitter::Node) -> bool {
    let mut cur = node.parent();
    while let Some(anc) = cur {
        match anc.kind() {
            "function_definition" | "class_definition" | "module" | "expression_statement" => {
                return false
            }
            "await" | "parenthesized_expression" => cur = anc.parent(),
            _ => return true,
        }
    }
    false
}

fn classify_op(name: &str) -> Option<StoreOp> {
    match name {
        "execute" | "executemany" | "executescript" => Some(StoreOp::Query), // refined by SQL sniff
        "commit" | "save" | "add" | "delete" | "update" | "insert" | "remove" | "set" | "upsert"
        | "create" | "create_many" | "createMany" => {
            Some(StoreOp::Write)
        }
        "get" | "fetch" | "read" | "count" => Some(StoreOp::Read),
        "query" | "select" | "find" | "find_many" | "findMany" | "find_one" | "findOne"
        | "find_first" | "findFirst" => Some(StoreOp::Query),
        "publish" | "send" | "produce" => Some(StoreOp::Publish),
        "subscribe" | "consume" | "on_message" | "on_event" => Some(StoreOp::Subscribe),
        "incr" | "decr" | "push" | "pop" => Some(StoreOp::Write),
        _ => None,
    }
}

fn technology_for(root: &str) -> Option<String> {
    match root {
        "redis" | "r" => Some("redis".to_string()),
        "kafka" | "producer" | "consumer" | "broker" => Some("kafka".to_string()),
        "mongo" | "collection" => Some("mongodb".to_string()),
        "s3" | "bucket" => Some("s3".to_string()),
        "session" | "engine" | "conn" | "cursor" | "pool" | "db" | "database" => {
            Some("sql".to_string())
        }
        "supabase" => Some("postgres".to_string()),
        "es" | "elasticsearch" => Some("elasticsearch".to_string()),
        "firestore" => Some("firestore".to_string()),
        "dynamodb" => Some("dynamodb".to_string()),
        _ => None,
    }
}

/// Serialize-side method names (general, cross-repo idioms) for the
/// serializer/deserializer pair rule: a class exposing both a serialize
/// and a deserialize method is a Serialization contract around that type.
fn is_serialize_side(name: &str) -> bool {
    matches!(name, "to_dict" | "to_json" | "serialize" | "to_serializable")
}

/// Deserialize-side method names for the same pair rule.
fn is_deserialize_side(name: &str) -> bool {
    matches!(name, "from_dict" | "from_json" | "deserialize" | "from_serializable")
}

// trace:exempt reason=internal-detail
fn simple_type_ident(text: &str) -> Option<String> {
    let t = text.trim();
    if is_simple_ident(t) {
        return Some(t.to_string());
    }
    for wrap in ["Optional[", "list[", "List[", "Sequence["] {
        if let Some(rest) = t.strip_prefix(wrap) {
            if let Some(inner) = rest.strip_suffix(']') {
                let inner = inner.trim();
                if is_simple_ident(inner) {
                    return Some(inner.to_string());
                }
            }
        }
    }
    None
}

// trace:exempt reason=internal-detail
fn is_simple_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// Simple-ident bases for Rule 2c CHA (`IERS_B(IERS)` → `["IERS"]`).
// trace:v1 id=impl.scc.extract.python.class-bases work=WORK-phase-22-of-scc-x-ripwire-lessons-absorb-rule-2c-cha-method-on-type-or-ba satisfies=REQ-implement-phase-22-of-scc-x-ripwire-lessons-absorb-rule-2c-cha-meth implements=PLAN-phase-22-of-scc-x-ripwire-lessons-absorb-rule-2c-cha-method-on-type-or-ba
fn python_class_bases(raw: &[(String, Vec<String>)]) -> Vec<(String, Vec<String>)> {
    crate::model::normalize_class_bases(raw)
}

// trace:exempt reason=internal-detail
fn constructor_type_name(right: Node, src: &[u8]) -> Option<String> {
    if right.kind() != "call" {
        return None;
    }
    let fn_node = right.child_by_field_name("function")?;
    if fn_node.kind() != "identifier" {
        return None;
    }
    let n = clean(node_text(Some(fn_node), src));
    if n.is_empty() {
        None
    } else {
        Some(n)
    }
}

/// `f = helper` / `f = lambda` — function-alias fuel for bare `f()`.
// trace:v1 id=impl.scc.extract.python.fn-alias work=WORK-phase-25-of-scc-x-ripwire-lessons-absorb-extract-time-function-alias-bi satisfies=REQ-implement-phase-25-of-scc-x-ripwire-lessons-absorb-extract-time-funct implements=PLAN-phase-25-of-scc-x-ripwire-lessons-absorb-extract-time-function-alias-bi
fn python_record_fn_alias(ctx: &mut Ctx, name: String, rhs: Node, src: &[u8], line: u32) {
    let typed = python_rhs_type_name(rhs, src, ctx).is_some();
    let scope = ctx.caller().unwrap_or_default();
    crate::model::record_fn_rhs(
        &mut ctx.fn_binds,
        scope,
        name,
        python_fn_rhs(rhs, src),
        typed,
        line,
    );
}

// trace:exempt reason=internal-detail
fn python_fn_rhs(mut n: Node, src: &[u8]) -> FnRhs {
    while n.kind() == "parenthesized_expression" {
        let Some(inner) = n.named_child(0) else {
            return FnRhs::Other;
        };
        n = inner;
    }
    match n.kind() {
        "identifier" => {
            let name = clean(node_text(Some(n), src));
            if name.is_empty() {
                FnRhs::Other
            } else {
                FnRhs::Ident(name)
            }
        }
        "lambda" => FnRhs::Lambda,
        _ => FnRhs::Other,
    }
}

/// `Order()` / uniquely typed ident (`x = y`).
// trace:v1 id=impl.scc.extract.python.ident-copy work=WORK-phase-17-of-scc-x-ripwire-lessons-python-extract-time-identifier-rhs-co satisfies=REQ-implement-phase-17-of-scc-x-ripwire-lessons-python-extract-time-ident implements=PLAN-phase-17-of-scc-x-ripwire-lessons-python-extract-time-identifier-rhs-co
fn python_rhs_type_name(n: Node, src: &[u8], ctx: &Ctx) -> Option<String> {
    if let Some(ty) = constructor_type_name(n, src) {
        return Some(ty);
    }
    if n.kind() == "identifier" {
        return ctx.unique_local_type(&clean(node_text(Some(n), src)));
    }
    None
}

// ---------------------------------------------------------------------------
// Extraction context
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Scope {
    name: String,
    is_class: bool,
    /// Lexical binding scope key (`Class.method`, `outer.inner`, class name).
    lexical: String,
}

type PreStoreBindings =
    BTreeMap<(String, String), Vec<(u32, Option<crate::model::StoreBinding>)>>;

#[derive(Default)]
// trace:exempt reason=internal-detail
struct Ctx {
    symbols: Vec<Symbol>,
    imports: Vec<Import>,
    calls: Vec<Call>,
    routes: Vec<Route>,
    tests: Vec<Test>,
    store_refs: Vec<StoreRef>,
    /// Binding keys for `store_refs`, keyed by store_ref_fingerprint.
    store_keys: BTreeMap<String, String>,
    retries: Vec<Retry>,
    entrypoints: Vec<Entrypoint>,
    /// CLI flags per owning symbol (argparse `add_argument` / click
    /// `@click.option`), `-`/`--` prefixed, sorted + deduped.
    cli_flags: BTreeMap<String, BTreeSet<String>>,
    scopes: Vec<Scope>,
    /// Wave 9 semantic facts (annotations, registrations, configuration,
    /// callbacks). Deterministic order is applied in `into_extracted`.
    facts: Vec<SemanticFact>,
    /// Class fields: (owner, name) -> mutable. `true` wins on re-assignment.
    fields: BTreeMap<(String, String), bool>,
    /// `__all__` entries (module-level public surface).
    all_exports: Vec<String>,
    /// Wave 11: class inheritance evidence `(class, superclass names)` —
    /// pydantic model/schema detection is verified in `into_extracted`
    /// once imports are complete.
    class_bases: Vec<(String, Vec<String>)>,
    /// Root module names imported in this file (framework verification).
    imported_modules: BTreeSet<String>,
    /// Store receiver bindings keyed by `(scope, variable)`: scope is the
    /// caller symbol (`Class.method`/function) or class name for class-body
    /// fields; module-level uses `""`.
    store_bindings: BTreeMap<(String, String), crate::model::StoreBinding>,
    /// Class field receiver bindings keyed by `(class, field)`.
    field_store_bindings: BTreeMap<(String, String), crate::model::StoreBinding>,
    /// Local factory functions whose return expression resolves to a store
    /// binding (e.g. `def get_conn(): return sqlite3.connect("app.db")`).
    function_store_bindings: BTreeMap<String, crate::model::StoreBinding>,
    /// Positional parameter names per callable symbol (excluding self/cls),
    /// for substituting factory placeholders at call sites.
    function_params: BTreeMap<String, Vec<String>>,
    /// Callable aliases (`open_conn = sqlite3.connect`) keyed by
    /// `(lexical scope, local name)` → resolved dotted callable.
    callable_aliases: BTreeMap<(String, String), String>,
    /// Prepass assignment history for forward module/scope bindings:
    /// `(lexical scope, name)` → source-ordered `(line, binding)` entries.
    pre_store_bindings: PreStoreBindings,
    /// Repo-relative source path, for scope-qualified store keys.
    path: String,
    /// Module-symbol name (file stem) owning module-level STATE facts.
    module_name: String,
    /// Module-level factory functions (name → class it constructs, when a
    /// `return ClassName(...)` is statically visible; resolved against
    /// collected class symbols in `into_extracted`).
    factory_returns: BTreeMap<String, String>,
    /// Per-caller call-site counter (source order) — CFG lexical evidence.
    call_seq: BTreeMap<Option<String>, u32>,
    /// Local constructor / annotation / parameter type binds.
    type_binds: Vec<TypeBind>,
    /// Function-alias binds (`f = helper`). Extract-time only.
    fn_binds: Vec<crate::model::FnBind>,
}

// trace:exempt reason=internal-detail
impl Ctx {
    fn has_framework(&self, root: &str) -> bool {
        self.imported_modules.contains(root)
    }
}

// trace:exempt reason=internal-detail
impl Ctx {
    fn caller(&self) -> Option<String> {
        self.scopes.last().map(|s| s.name.clone())
    }
    fn top_is_class(&self) -> bool {
        self.scopes.last().map(|s| s.is_class).unwrap_or(false)
    }
    fn top_name(&self) -> String {
        self.scopes.last().map(|s| s.name.clone()).unwrap_or_default()
    }
    fn current_scope_key(&self) -> String {
        self.scopes.last().map(|s| s.lexical.clone()).unwrap_or_default()
    }
    /// Scope-qualified key for a non-shared store binding. `slot` keeps
    /// distinct same-scope receivers (and field names) from sharing an id.
    fn store_key(&self, scope: &str, identity: &str, slot: &str) -> String {
        let scope = if scope.is_empty() { "module" } else { scope };
        if slot.is_empty() {
            format!("python:{}:{}:{}", self.path, scope, identity)
        } else {
            format!("python:{}:{}:{}:{}", self.path, scope, identity, slot)
        }
    }
    fn push_store_ref(&mut self, sr: StoreRef, key: String) {
        push_store_ref(&mut self.store_refs, &mut self.store_keys, sr, key);
    }
    // trace:exempt reason=internal-detail
    fn push_type_bind(&mut self, name: String, type_name: String, line: u32) {
        self.push_type_bind_in(self.caller().unwrap_or_default(), name, type_name, line);
    }

    // trace:exempt reason=internal-detail
    fn push_type_bind_in(&mut self, scope: String, name: String, type_name: String, line: u32) {
        if name.is_empty() || type_name.is_empty() || name == "self" || name == "cls" {
            return;
        }
        self.type_binds.push(TypeBind {
            scope,
            name,
            type_name,
            line,
        });
    }

    /// Untyped local/param of `name` — veto fuel for class-name receivers.
    // trace:v1 id=impl.scc.extract.python.param-shadow work=WORK-phase-21-of-scc-x-ripwire-lessons-absorb-rule-2c-class-name-receiver-p satisfies=REQ-implement-phase-21-of-scc-x-ripwire-lessons-absorb-rule-2c-class-name implements=PLAN-phase-21-of-scc-x-ripwire-lessons-absorb-rule-2c-class-name-receiver-p
    fn push_local_shadow(&mut self, name: String, line: u32) {
        let scope = self.caller().unwrap_or_default();
        if name.is_empty() || name == "self" || name == "cls" {
            return;
        }
        if self
            .type_binds
            .iter()
            .any(|b| b.scope == scope && b.name == name)
        {
            return;
        }
        self.type_binds.push(TypeBind {
            scope,
            name,
            type_name: String::new(),
            line,
        });
    }

    /// Class name for `Class.method` scopes; `None` at module level.
    // trace:exempt reason=internal-detail
    fn enclosing_class_name(&self) -> Option<String> {
        self.scopes
            .iter()
            .rev()
            .find(|s| s.is_class)
            .map(|s| s.name.clone())
            .filter(|n| !n.is_empty())
    }

    /// Unique type bound to `name` in the current callable scope.
    // trace:exempt reason=internal-detail
    fn unique_local_type(&self, name: &str) -> Option<String> {
        let scope = self.caller().unwrap_or_default();
        let mut types: Vec<&str> = self
            .type_binds
            .iter()
            .filter(|b| b.scope == scope && b.name == name)
            .map(|b| b.type_name.as_str())
            .collect();
        types.sort_unstable();
        types.dedup();
        (types.len() == 1).then(|| types[0].to_string())
    }

    /// Class-scoped field type from annotation, constructor call, or unique RHS ident.
    // trace:v1 id=impl.scc.extract.python.field-type work=WORK-phase-8-of-scc-x-ripwire-lessons-one-hop-field-type-narrowing-unique-c satisfies=REQ-implement-phase-8-of-scc-x-ripwire-lessons-one-hop-field-type-narrowi
    fn bind_field_type(
        &mut self,
        class: String,
        field: String,
        right: Option<Node>,
        type_node: Option<Node>,
        line: u32,
        src: &[u8],
    ) {
        if let Some(ty_node) = type_node {
            if let Some(ty) = simple_type_ident(&collapse(node_text(Some(ty_node), src))) {
                self.push_type_bind_in(class.clone(), field.clone(), ty, line);
            }
        }
        if let Some(r) = right {
            if let Some(ty) = constructor_type_name(r, src) {
                self.push_type_bind_in(class, field, ty, line);
            } else if r.kind() == "identifier" {
                let rhs = clean(node_text(Some(r), src));
                if let Some(ty) = self.unique_local_type(&rhs) {
                    self.push_type_bind_in(class, field, ty, line);
                }
            }
        }
    }
// trace:exempt reason=internal-detail
    fn into_extracted(self) -> ExtractedFile {
        let cli_flags = self
            .cli_flags
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect();
        let mut facts = self.facts;
        // Contract subclass evidence (Contract ontology): serializer/
        // deserializer pairs around a type. A class with both a
        // serialize-side method (`to_dict`/`to_json`/`serialize`) and a
        // deserialize-side method (`from_dict`/`from_json`/`deserialize`)
        // is a Serialization contract; the surface is the `ser/de` pair
        // string. Deterministic: classes sorted, first matching side wins.
        {
            let mut class_members: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for s in &self.symbols {
                if s.kind == SymbolKind::Method {
                    if let Some(parent) = &s.parent {
                        let plain = s
                            .name
                            .rsplit_once('.')
                            .map(|(_, n)| n)
                            .unwrap_or(&s.name);
                        class_members
                            .entry(parent.clone())
                            .or_default()
                            .insert(plain.to_string());
                    }
                }
            }
            for (class, members) in class_members {
                let ser = members.iter().find(|m| is_serialize_side(m));
                let de = members.iter().find(|m| is_deserialize_side(m));
                if let (Some(ser), Some(de)) = (ser, de) {
                    facts.push(SemanticFact::Registration {
                        owner: class.clone(),
                        kind: "serialization".to_string(),
                        target: format!("{ser}/{de}"),
                    });
                }
            }
        }
        // Module-level globals are STATE facts owned by the module symbol.
        // Ensure the module symbol exists (named after the file stem) unless
        // a real symbol of the same name is declared in this file — then the
        // Field facts attach to that symbol instead (same file → same
        // component attribution, no id collision).
        let module_owned = self
            .fields
            .keys()
            .any(|(owner, _)| owner == &self.module_name);
        let mut symbols = self.symbols;
        if module_owned
            && !self.module_name.is_empty()
            && !symbols.iter().any(|s| s.name == self.module_name)
        {
            symbols.push(Symbol {
                name: self.module_name.clone(),
                kind: SymbolKind::Module,
                signature: None,
                decl_header: None,
                start_line: 1,
                end_line: 1,
                exported: false,
                docstring: None,
                parent: None,
            });
        }
        // Resolve `__all__` entries against module-level symbols so the
        // export kind is function/class where we can prove it.
        let module_symbols: BTreeMap<&str, SymbolKind> = symbols
            .iter()
            .filter(|s| s.parent.is_none())
            .map(|s| (s.name.as_str(), s.kind))
            .collect();
        for name in &self.all_exports {
            let kind = match module_symbols.get(name.as_str()) {
                Some(SymbolKind::Function) => "function",
                Some(SymbolKind::Class) => "class",
                _ => "module",
            };
            facts.push(SemanticFact::PublicExport {
                symbol: name.clone(),
                kind: kind.to_string(),
            });
        }
        // Module-level factory functions: resolve the constructed class as
        // the registration target when statically visible.
        for (fn_name, candidate) in &self.factory_returns {
            if module_symbols.get(candidate.as_str()) == Some(&SymbolKind::Class) {
                facts.push(SemanticFact::Registration {
                    owner: fn_name.clone(),
                    kind: "factory".to_string(),
                    target: candidate.clone(),
                });
            } else {
                facts.push(SemanticFact::Registration {
                    owner: fn_name.clone(),
                    kind: "factory".to_string(),
                    target: fn_name.clone(),
                });
            }
        }
        for ((owner, name), mutable) in self.fields {
            facts.push(SemanticFact::Field { owner, name, mutable });
        }
        // Wave 11: schema contracts. Pydantic BaseModel subclasses are
        // SchemaDefinition; a base that is another locally-declared class is
        // SchemaComposition. Framework-import-gated on pydantic.
        let has_pydantic = self.imported_modules.contains("pydantic");
        if has_pydantic {
            // Local names bound to pydantic's BaseModel (`from pydantic
            // import BaseModel as BM` → "BM"; `import pydantic` → the
            // attribute form `pydantic.BaseModel`).
            let mut pydantic_base_names: BTreeSet<String> = BTreeSet::new();
            for imp in &self.imports {
                if imp.module == "pydantic" || imp.module.starts_with("pydantic.") {
                    for (local, imported) in &imp.names {
                        if imported == "BaseModel" {
                            pydantic_base_names.insert(local.clone());
                        }
                    }
                }
            }
            let is_pydantic_base = |b: &str| -> bool {
                pydantic_base_names.contains(b)
                    || b == "BaseModel"
                    || b.ends_with(".BaseModel")
            };
            let local_classes: BTreeSet<String> = symbols
                .iter()
                .filter(|s| s.kind == SymbolKind::Class)
                .map(|s| s.name.clone())
                .collect();
            // A class is a pydantic model when it inherits pydantic's
            // BaseModel directly, or inherits another local model that is
            // itself a pydantic model (transitive, resolved in document
            // order over `class_bases`).
            let mut pydantic_models: BTreeSet<String> = BTreeSet::new();
            for (class, bases) in &self.class_bases {
                let is_model = bases.iter().any(|b| is_pydantic_base(b))
                    || bases
                        .iter()
                        .any(|b| local_classes.contains(b) && pydantic_models.contains(b));
                if is_model {
                    pydantic_models.insert(class.clone());
                }
            }
            for (class, bases) in &self.class_bases {
                if !pydantic_models.contains(class) {
                    continue;
                }
                facts.push(SemanticFact::SchemaDefinition {  
                    owner: class.clone(),
                    name: class.clone(), expr: String::new() });
                // Composition: the base is another model declared in this
                // file (first local base wins, deterministic).
                if let Some(parent) = bases
                    .iter()
                    .find(|b| local_classes.contains(*b) && pydantic_models.contains(*b))
                {
                    facts.push(SemanticFact::SchemaComposition {  
                        owner: class.clone(),
                        name: class.clone(),
                        parent: parent.clone(), expr: String::new() });
                }
            }
        }
        facts.sort_by_key(fact_sort_key);
        facts.dedup_by(|a, b| a == b);
        let known: BTreeSet<String> = symbols
            .iter()
            .filter(|s| {
                matches!(
                    s.kind,
                    SymbolKind::Class | SymbolKind::Interface | SymbolKind::Type
                )
            })
            .map(|s| s.name.clone())
            .chain(
                self.imports
                    .iter()
                    .flat_map(|i| i.names.iter().map(|(local, _)| local.clone())),
            )
            .collect();
        let mut type_binds = self.type_binds;
        type_binds.retain(|b| b.type_name.is_empty() || known.contains(&b.type_name));
        type_binds.sort_by(|a, b| {
            (&a.scope, &a.name, a.line, &a.type_name).cmp(&(
                &b.scope,
                &b.name,
                b.line,
                &b.type_name,
            ))
        });
        let class_bases = python_class_bases(&self.class_bases);
        ExtractedFile {
            symbols,
            imports: self.imports,
            calls: self.calls,
            routes: self.routes,
            tests: self.tests,
            store_refs: self.store_refs,
            store_keys: self.store_keys,
            retries: self.retries,
            entrypoints: self.entrypoints,
            cli_flags,
            facts,
            type_binds,
            fn_binds: crate::model::normalize_fn_binds(self.fn_binds),
            class_bases,
        }
        }
}

/// Deterministic sort key for semantic facts: (owning symbol, family).
fn fact_sort_key(f: &SemanticFact) -> (String, String, String) {
    match f {
        SemanticFact::PublicExport { symbol, kind } => {
            (symbol.clone(), format!("export:{kind}"), String::new())
        }
        SemanticFact::Annotation { name, target } => {
            (target.clone(), format!("annotation:{name}"), String::new())
        }
        SemanticFact::Field { owner, name, mutable } => {
            (owner.clone(), format!("field:{name}:{mutable}"), String::new())
        }
        SemanticFact::Registration { owner, kind, target } => (
            owner.clone(),
            format!("registration:{kind}:{target}"),
            String::new(),
        ),
        SemanticFact::Configuration { owner, key } => {
            (owner.clone(), format!("configuration:{key}"), String::new())
        }
        SemanticFact::Callback { owner, callback } => {
            (owner.clone(), format!("callback:{callback}"), String::new())
        }
        SemanticFact::SchemaDefinition {   owner, name, .. }=> {
            (owner.clone(), format!("schema:{name}"), String::new())
        }
        SemanticFact::SchemaComposition {   owner, name, parent, .. }=> {
            (owner.clone(), format!("schema:{name}:composes:{parent}"), String::new())
        }
        SemanticFact::SchemaValidation {   owner, target, .. }=> {
            (owner.clone(), format!("schema-validation:{target}"), String::new())
        }
        SemanticFact::ReactiveState {   owner, name, access, .. }=> {
            (owner.clone(), format!("reactive:{name}:{access}"), String::new())
        }
    }
}

// ---------------------------------------------------------------------------
// Walker
// ---------------------------------------------------------------------------

// trace:exempt reason=internal-detail
impl PythonExtractor {
    fn walk(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        match node.kind() {
            "function_definition" => self.walk_function(node, ctx, src),
            "class_definition" => self.walk_class(node, ctx, src),
            "decorated_definition" => self.walk_decorated(node, ctx, src),
            "call" => self.record_call(node, ctx, src),
            "return_statement" => {
                self.record_return_store_binding(node, ctx, src);
                self.walk_children(node, ctx, src);
            }
            "assignment" => {
                self.record_assignment(node, ctx, src);
                self.walk_children(node, ctx, src);
            }
            "attribute" => {
                self.record_config_attr(node, ctx, src);
                self.walk_children(node, ctx, src);
            }
            "subscript" => {
                self.record_config_subscript(node, ctx, src);
                self.walk_children(node, ctx, src);
            }
            "import_statement" => self.record_import(node, ctx, src),
            "import_from_statement" => self.record_from_import(node, ctx, src),
            "if_statement" => {
                self.maybe_entrypoint(node, ctx, src);
                self.walk_children(node, ctx, src);
            }
            _ => self.walk_children(node, ctx, src),
        }
    }

    fn walk_children(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.walk(child, ctx, src);
        }
    }

    /// Symbol full name for a definition node given the current scope.
    fn def_symbol_name(&self, def: Node, ctx: &Ctx, src: &[u8]) -> String {
        let name = clean(node_text(def.child_by_field_name("name"), src));
        if def.kind() == "function_definition" && ctx.top_is_class() {
            format!("{}.{}", ctx.top_name(), name)
        } else {
            name
        }
    }

// trace:exempt reason=internal-detail
    fn walk_function(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let name = clean(node_text(node.child_by_field_name("name"), src));
        let in_class = ctx.top_is_class();
        let exported = ctx.scopes.is_empty();
        let (sym_name, kind, parent) = if in_class {
            let class = ctx.top_name();
            (format!("{class}.{name}"), SymbolKind::Method, Some(class))
        } else {
            (name.clone(), SymbolKind::Function, None)
        };
        let start_line = node.start_position().row as u32 + 1;
        let end_line = node.end_position().row as u32 + 1;
        let doc = first_docstring(node.child_by_field_name("body"), src);
        let sig = signature(&name, node, src, in_class);
        let header = decl_header(node, src);
        ctx.symbols.push(Symbol {
            name: sym_name.clone(),
            kind,
            signature: Some(sig),
            decl_header: header,
            start_line,
            end_line,
            exported,
            docstring: doc,
            parent,
        });
        // public API surface: module-level defs not starting with `_`.
        // Pytest-style tests are `ctx.tests`, not API surface (#21).
        if exported && !name.starts_with('_') && !name.starts_with("test_") {
            ctx.facts.push(SemanticFact::PublicExport {
                symbol: sym_name.clone(),
                kind: "function".to_string(),
            });
        }
        // module-level pytest-style tests
        if !in_class && exported && name.starts_with("test_") {
            ctx.tests.push(Test {
                name: name.clone(),
                symbol: Some(name.clone()),
                kind: TestKind::Unit,
                line: start_line,
            });
        }
        // Wave 9 builder/factory contracts.
        if in_class {
            // Fluent builder method: `.set_x()/.with_x()/.add_x()` returning
            // self makes the class a builder (requests-style request/
            // session configuration).
            if facts::is_builder_chain_method(&name) && fn_returns_self(node, src) {
                let class = ctx.top_name();
                ctx.facts.push(SemanticFact::Registration {
                    owner: class.clone(),
                    kind: "builder".to_string(),
                    target: class,
                });
            }
        } else if facts::is_factory_name("python", &name) {
            // Module-level factory function (create_session, make_client...).
            let target = factory_return_class(node, src)
                .unwrap_or_else(|| name.clone());
            ctx.factory_returns.entry(name.clone()).or_insert(target);
        }
        let lexical = if in_class {
            sym_name.clone()
        } else if let Some(parent) = ctx.scopes.last() {
            format!("{}.{}", parent.lexical, name)
        } else {
            name.clone()
        };
        ctx.scopes.push(Scope {
            name: sym_name,
            is_class: false,
            lexical,
        });
        if let Some(params) = node.child_by_field_name("parameters") {
            self.record_param_types(params, ctx, src);
        }
        self.walk_children(node, ctx, src);
        ctx.scopes.pop();
    }

// trace:exempt reason=internal-detail
    fn walk_class(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let name = clean(node_text(node.child_by_field_name("name"), src));
        let exported = ctx.scopes.is_empty();
        let start_line = node.start_position().row as u32 + 1;
        let end_line = node.end_position().row as u32 + 1;
        let doc = first_docstring(node.child_by_field_name("body"), src);
        let header = decl_header(node, src);
        ctx.symbols.push(Symbol {
            name: name.clone(),
            kind: SymbolKind::Class,
            signature: None,
            decl_header: header,
            start_line,
            end_line,
            exported,
            docstring: doc,
            parent: None,
        });
        if is_test_class(node, &name, src) {
            ctx.tests.push(Test {
                name: name.clone(),
                symbol: Some(name.clone()),
                kind: TestKind::Unit,
                line: start_line,
            });
        }
        // public API surface: module-level classes not starting with `_`
        if exported && !name.starts_with('_') {
            ctx.facts.push(SemanticFact::PublicExport {
                symbol: name.clone(),
                kind: "class".to_string(),
            });
        }
        // Wave 11: inheritance evidence (pydantic models are resolved in
        // `into_extracted` against the import surface).
        if let Some(supers) = node.child_by_field_name("superclasses") {
            let mut bases: Vec<String> = Vec::new();
            let mut cursor = supers.walk();
            for s in supers.named_children(&mut cursor) {
                let t = collapse(node_text(Some(s), src));
                if !t.is_empty() {
                    bases.push(t);
                }
            }
            if !bases.is_empty() {
                ctx.class_bases.push((name.clone(), bases));
            }
        }
        ctx.scopes.push(Scope {
            name: name.clone(),
            is_class: true,
            lexical: name.clone(),
        });
        self.walk_children(node, ctx, src);
        ctx.scopes.pop();
    }

    fn walk_decorated(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let mut cursor = node.walk();
        let defs: Vec<Node> = node
            .named_children(&mut cursor)
            .filter(|c| matches!(c.kind(), "function_definition" | "class_definition"))
            .collect();
        let def = defs.first().copied();
        let def_symbol = def.map(|d| self.def_symbol_name(d, ctx, src));
        let def_plain = def.map(|d| clean(node_text(d.child_by_field_name("name"), src)));
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            if child.kind() == "decorator" {
                self.process_decorator(
                    child,
                    ctx,
                    src,
                    def,
                    def_plain.as_deref(),
                    def_symbol.as_deref(),
                );
            }
            self.walk(child, ctx, src);
        }
    }

    // trace:v1 id=impl.scc.extract.python.process-decorator work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    fn process_decorator(
        &self,
        dec: Node,
        ctx: &mut Ctx,
        src: &[u8],
        def: Option<Node>,
        def_plain: Option<&str>,
        def_symbol: Option<&str>,
    ) {
        let line = dec.start_position().row as u32 + 1;
        let policy = node_text(Some(dec), src)
            .trim()
            .trim_start_matches('@')
            .trim()
            .to_string();
        let mut cursor = dec.walk();
        let Some(expr) = dec.named_children(&mut cursor).next() else {
            return;
        };
        // dotted name of the decorated expression (call -> function part)
        let dotted = match expr.kind() {
            "call" => expr
                .child_by_field_name("function")
                .map(|f| collapse(node_text(Some(f), src)))
                .unwrap_or_default(),
            _ => collapse(node_text(Some(expr), src)),
        };
        let method = dotted.rsplit('.').next().unwrap_or("").to_string();
        // Wave 9 facts: annotations, framework callbacks, celery tasks.
        if let Some(sym) = def_symbol {
            if !dotted.is_empty() && self.annotation_allowed(ctx, &dotted) {
                ctx.facts.push(SemanticFact::Annotation {
                    name: dotted.clone(),
                    target: sym.to_string(),
                });
            }
            if let Some(cb) = self.callback_for(ctx, &dotted, &method, expr, src) {
                ctx.facts.push(SemanticFact::Callback {
                    owner: sym.to_string(),
                    callback: cb,
                });
            }
            if method == "task" && ctx.has_framework("celery") {
                ctx.facts.push(SemanticFact::Registration {
                    owner: ctx.caller().unwrap_or_else(|| sym.to_string()),
                    kind: "task".to_string(),
                    target: sym.to_string(),
                });
            }
            // `@classmethod` / `@staticmethod` factories (`of`, `from_`,
            // `create`, `build`, ...) make the class a factory.
            if matches!(method.as_str(), "classmethod" | "staticmethod") {
                let class = sym.rsplit_once('.').map(|(c, _)| c).unwrap_or("");
                let plain = def_plain.unwrap_or("");
                if !class.is_empty()
                    && sym.contains('.')
                    && facts::is_factory_name("python", plain)
                {
                    ctx.facts.push(SemanticFact::Registration {
                        owner: class.to_string(),
                        kind: "factory".to_string(),
                        target: class.to_string(),
                    });
                }
            }
            // Wave 11: pydantic field validators (`@validator(...)` /
            // `@field_validator(...)`) are schema-validation surfaces on
            // the owning model class.
            if ctx.has_framework("pydantic")
                && matches!(method.as_str(), "validator" | "field_validator" | "validates")
            {
                let class = sym.rsplit_once('.').map(|(c, _)| c).unwrap_or("");
                if !class.is_empty() {
                    ctx.facts.push(SemanticFact::SchemaValidation {  
                        owner: sym.to_string(),
                        target: class.to_string(), expr: String::new() });
                }
            }
            // Wave 11: apscheduler `@scheduler.scheduled_job(...)` marks the
            // decorated function as a scheduled job.
            if ctx.has_framework("apscheduler") && method == "scheduled_job" {
                ctx.entrypoints.push(Entrypoint {
                    symbol: sym.to_string(),
                    kind: "schedule".to_string(),
                    line,
                });
            }
            // Wave 11: `@dataclass` classes with a `__post_init__` validation
            // hook are schema definitions (stdlib dataclasses or pydantic).
            if method == "dataclass"
                && (ctx.has_framework("dataclasses") || ctx.has_framework("pydantic"))
            {
                let is_class = defs_contains_class(def);
                if is_class && class_defines_method(def, "__post_init__", src) {
                    ctx.facts.push(SemanticFact::SchemaDefinition {  
                        owner: sym.to_string(),
                        name: sym.to_string(), expr: String::new() });
                }
            }
            // Wave 11: a `@consumer` decorator registers the function as a
            // queue consumer (the decorator name is the registration
            // evidence).
            if method == "consumer" {
                let key = ctx.store_key(sym, "queue", "queue");
                ctx.push_store_ref(
                    StoreRef {
                        caller: Some(sym.to_string()),
                        store: "queue".to_string(),
                        technology: None,
                        op: StoreOp::Subscribe,
                        target: None,
                        line,
                    },
                    key,
                );
            }
        }
        // retry/backoff decoration
        let lower = dotted.to_ascii_lowercase();
        if !dotted.is_empty() && (lower.contains("retry") || lower.contains("backoff")) {
            if let Some(sym) = def_symbol {
                ctx.retries.push(Retry {
                    symbol: sym.to_string(),
                    policy,
                    line,
                });
            }
        }
        // click CLI commands/groups and their options
        if expr.kind() == "call" {
            let verb = dotted.rsplit('.').next().unwrap_or("");
            match verb {
                "command" | "group" => {
                    if let Some(sym) = def_symbol {
                        ctx.entrypoints.push(Entrypoint {
                            symbol: sym.to_string(),
                            kind: "cli-subcommand".to_string(),
                            line,
                        });
                    }
                }
                "option" => {
                    if let Some(sym) = def_symbol {
                        let flags: Vec<String> = string_args(expr, src)
                            .into_iter()
                            .filter(|s| s.starts_with('-') && s.len() > 1)
                            .collect();
                        if !flags.is_empty() {
                            ctx.cli_flags.entry(sym.to_string()).or_default().extend(flags);
                        }
                    }
                }
                _ => {}
            }
        }
        // route decoration
        if expr.kind() != "call" {
            return;
        }
        let Some(fn_node) = expr.child_by_field_name("function") else {
            return;
        };
        let fname = collapse(node_text(Some(fn_node), src));
        let Some(verb) = fname.rsplit('.').next() else {
            return;
        };
        if !ROUTE_VERBS.contains(&verb) {
            return;
        }
        // `@mock.patch(...)` / `@patch(...)` test doubles share the `patch`
        // verb with HTTP PATCH. Two layers (either suffices alone, both are
        // cheap): route emission requires a web-framework import — the same
        // gate `annotation_allowed` applies — and a `patch` verb whose
        // receiver is a known mock library (or a bare `patch`, which real
        // Flask/FastAPI code never uses as a decorator) is never a route,
        // even in a file that imports a web framework (#17).
        if verb == "patch" {
            let root = fname.split('.').next().unwrap_or("");
            if matches!(root, "patch" | "mock" | "mocker" | "unittest") {
                return;
            }
        }
        let Some(path) = first_string_arg(expr, src) else {
            return;
        };
        // Direct framework imports gate routes. Without one, only an
        // absolute path on a recognized router/blueprint receiver is a
        // route (e.g. a router imported from a submodule); arbitrary
        // decorators with a route verb and path are not HTTP routes.
        let has_framework = ctx.has_framework("fastapi") || ctx.has_framework("flask");
        if !has_framework
            && (!path.starts_with('/') || !is_python_router_receiver(&fname))
        {
            return;
        }
        let methods: Vec<String> = if verb == "route" {
            let mut m = methods_kwarg(expr, src);
            if m.is_empty() {
                m.push("GET".to_string());
            }
            m
        } else {
            vec![verb.to_uppercase()]
        };
        for method in methods {
            ctx.routes.push(Route {
                method,
                path: path.clone(),
                handler: def_plain.map(str::to_string),
                line,
                framework: "http".to_string(),
            });
        }
    }

    fn record_call(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        if let Some(fn_node) = node.child_by_field_name("function") {
            let callee = collapse(node_text(Some(fn_node), src));
            if !callee.is_empty() {
                let root = callee_root(fn_node);
                let known_receiver = root.kind() == "identifier";
                let caller = ctx.caller();
                let lexical_order = {
                    let seq = ctx.call_seq.entry(caller.clone()).or_insert(0);
                    *seq += 1;
                    *seq - 1
                };
                let (conditional, control_block, inside_loop, inside_try) = call_cfg(node);
                self.record_cli_surface(node, &callee, ctx, src);
                self.record_wave11_call(node, fn_node, &callee, ctx, src);
                ctx.calls.push(
                    Call {
                        caller,
                        callee,
                        line: node.start_position().row as u32 + 1,
                        column: Some(crate::callsite::python_token_column(fn_node)),
                        known_receiver,
                        conditional,
                        lexical_order,
                        control_block: control_block.map(str::to_string),
                        inside_loop,
                        inside_try,
                        awaited: call_is_awaited(node),
                        returns_value: call_returns_value(node),
                        ..Default::default()
                    }
                    .finish(),
                );
                self.record_store_ref(node, fn_node, &root, ctx, src);
                self.record_config_call(node, fn_node, ctx, src);
                self.record_framework_registration(node, fn_node, ctx, src);
            }
        }
        self.walk_children(node, ctx, src);
    }

    fn record_store_ref(&self, node: Node, fn_node: Node, root: &Node, ctx: &mut Ctx, src: &[u8]) {
        if root.kind() != "identifier" {
            return;
        }
        let mut segs: Vec<String> = Vec::new();
        attribute_segments(fn_node, &mut segs, src);
        if segs.len() < 2 {
            return;
        }
        let line = node.start_position().row as u32 + 1;
        // `self.db.execute(...)` / `cls.redis.set(...)` / `this.db.query(...)`:
        // unwrap the instance prefix and treat the next segment as the store.
        let is_field = matches!(segs[0].as_str(), "self" | "cls" | "this") && segs.len() >= 3;
        if is_field {
            segs.remove(0);
        }
        let store = segs[0].clone();
        let allow_name = STORE_RECEIVERS.contains(&store.as_str());
        let field_class = if is_field {
            ctx.enclosing_class_name()
        } else {
            None
        };
        let binding = if is_field {
            field_class.as_ref().and_then(|c| {
                ctx.field_store_bindings
                    .get(&(c.clone(), store.clone()))
                    .cloned()
            })
        } else {
            python_lookup_binding(ctx, &store, line).or_else(|| {
                if ctx.top_is_class() {
                    ctx.field_store_bindings
                        .get(&(ctx.current_scope_key(), store.clone()))
                        .cloned()
                } else {
                    None
                }
            })
        };
        let (identity, binding_tech, shared, binding_scope, binding_slot) = match binding {
            Some(b) if b.store_like => (b.identity, b.technology, b.shared, Some(b.scope), b.slot),
            Some(b) if allow_name && b.identity.starts_with("param:") => {
                (b.identity, b.technology, b.shared, Some(b.scope), b.slot)
            }
            Some(_) => return,
            None if allow_name => (
                format!("name:{store}"),
                None,
                false,
                None,
                store.clone(),
            ),
            None => return,
        };
        let op_name = segs.last().unwrap().clone();
        let Some(op) = classify_op(&op_name) else {
            return;
        };
        let technology = binding_tech.or_else(|| technology_for(&store));
        let scope = binding_scope.unwrap_or_else(|| {
            if is_field {
                field_class.unwrap_or_default()
            } else {
                ctx.current_scope_key()
            }
        });
        let key = if shared {
            format!("python:{identity}")
        } else {
            ctx.store_key(&scope, &identity, &binding_slot)
        };
        // mid-chain segment is the entity (table/model/collection) when present
        let mut target = if segs.len() >= 3 {
            Some(segs[segs.len() - 2].clone())
        } else {
            None
        };
        // string-literal keys/topics for redis/kafka-ish roots
        let string_root = STRING_TARGET_ROOTS.contains(&store.as_str())
            || matches!(
                technology.as_deref(),
                Some("redis") | Some("kafka") | Some("rabbit") | Some("rabbitmq")
            );
        if string_root {
            if let Some(s) = first_string_arg(node, src) {
                target = Some(s);
            }
        }
        // SQL sniffing for execute-family ops overrides op + target
        if matches!(op_name.as_str(), "execute" | "executemany" | "executescript") {
            if let Some(sql) = first_string_arg(node, src) {
                let (sniff_op, sniff_target) = sql_op_table(&sql);
                ctx.push_store_ref(
                    StoreRef {
                        caller: ctx.caller(),
                        store,
                        technology,
                        op: sniff_op,
                        target: sniff_target,
                        line,
                    },
                    key,
                );
                return;
            }
        }
        ctx.push_store_ref(
            StoreRef {
                caller: ctx.caller(),
                store,
                technology,
                op,
                target,
                line,
            },
            key,
        );
    }

    /// Resolve a call target through imports, callable aliases, and
    /// `self`/`cls` bound method names (`self.get_conn` -> `Service.get_conn`).
    fn python_resolve_callable(&self, ctx: &Ctx, callee: &str) -> String {
        let mut callee = callee.trim().to_string();
        for _ in 0..4 {
            if let Some(rest) = callee
                .strip_prefix("self.")
                .or_else(|| callee.strip_prefix("cls."))
            {
                if let Some(class) = ctx.enclosing_class_name() {
                    callee = format!("{class}.{rest}");
                }
            }
            if !callee.contains('.') && !callee.is_empty() {
                if let Some(alias) = python_lookup_callable_alias(ctx, &callee) {
                    if alias != callee {
                        callee = alias;
                        continue;
                    }
                }
            }
            break;
        }
        self.python_resolve_dotted(ctx, &callee)
    }

    fn python_callable_alias(&self, rhs: Node, ctx: &Ctx, src: &[u8]) -> Option<String> {
        let mut n = rhs;
        while n.kind() == "parenthesized_expression" {
            n = n.named_child(0)?;
        }
        if !matches!(n.kind(), "identifier" | "attribute") {
            return None;
        }
        let text = collapse(node_text(Some(n), src));
        if text.is_empty() {
            return None;
        }
        let root = text.split('.').next().unwrap_or(&text);
        let imported = ctx.imported_modules.contains(root)
            || ctx
                .imports
                .iter()
                .any(|imp| imp.names.iter().any(|(local, _)| local == root));
        let looks_callable = text.starts_with("self.")
            || text.starts_with("cls.")
            || imported;
        looks_callable.then(|| self.python_resolve_callable(ctx, &text))
    }

    /// Resolve a dotted Python name through the file's imports
    /// (`httpx.Client` stays; `from sqlite3 import connect` -> `sqlite3.connect`).
    fn python_resolve_dotted(&self, ctx: &Ctx, dotted: &str) -> String {
        let first = dotted.split('.').next().unwrap_or(dotted);
        if first.is_empty() {
            return dotted.to_string();
        }
        for imp in ctx.imports.iter().rev() {
            for (local, imported) in &imp.names {
                if local != first {
                    continue;
                }
                let rest = &dotted[first.len()..];
                if matches!(imp.r#type, ImportType::Member) {
                    return format!("{}.{}{}", imp.module, imported, rest);
                }
                if imported == local {
                    if imp.module == *local || imp.module.starts_with(&format!("{local}.")) {
                        return dotted.to_string();
                    }
                    return format!("{}{}", imp.module, rest);
                }
                return format!("{}{}", imported, rest);
            }
        }
        dotted.to_string()
    }

    /// Resolve an environment-variable reference (`os.getenv("K")`,
    /// `os.environ["K"]`, `os.environ.K`, plus import/alias spellings).
    fn python_env_ref(&self, node: Node, ctx: &Ctx, src: &[u8]) -> Option<String> {
        match node.kind() {
            "call" => {
                let f = node.child_by_field_name("function")?;
                let dotted = collapse(node_text(Some(f), src));
                let resolved = self.python_resolve_callable(ctx, &dotted);
                let is_env_get = matches!(
                    resolved.as_str(),
                    "os.getenv" | "getenv" | "os.environ.get" | "environ.get"
                );
                if is_env_get {
                    return first_string_arg(node, src);
                }
                None
            }
            "subscript" => {
                let value = node.child_by_field_name("value")?;
                let val = collapse(node_text(Some(value), src));
                let resolved = self.python_resolve_callable(ctx, &val);
                if matches!(resolved.as_str(), "os.environ" | "environ") {
                    let sub = node.child_by_field_name("subscript")?;
                    return string_literal_value(sub, src);
                }
                None
            }
            "attribute" => {
                let text = collapse(node_text(Some(node), src));
                let resolved = self.python_resolve_callable(ctx, &text);
                let rest = resolved
                    .strip_prefix("os.environ.")
                    .or_else(|| resolved.strip_prefix("environ."))?;
                if !rest.is_empty() && !rest.contains('.') {
                    Some(rest.to_string())
                } else {
                    None
                }
            }
            _ => None,
        }
    }

    /// Resolve a RHS expression into a store receiver binding.
    fn python_binding_from_expr(
        &self,
        expr: Node,
        ctx: &Ctx,
        src: &[u8],
    ) -> Option<StoreBinding> {
        let mut node = expr;
        while node.kind() == "parenthesized_expression" {
            let inner = node.named_child(0)?;
            node = inner;
        }
        if let Some(env) = self.python_env_ref(node, ctx, src) {
            return Some(StoreBinding {
                identity: format!("env:{env}"),
                technology: None,
                store_like: false,
                shared: true,
                scope: String::new(),
                slot: String::new(),
            });
        }
        if let Some(s) = string_literal_value(node, src) {
            let shared = !memory_target(&s) && !s.is_empty();
            return Some(StoreBinding {
                identity: format!("value:{}", opaque_target(&s)),
                technology: None,
                store_like: false,
                shared,
                scope: if shared {
                    String::new()
                } else {
                    ctx.current_scope_key()
                },
                slot: String::new(),
            });
        }
        match node.kind() {
            "call" => {
                let fn_node = node.child_by_field_name("function")?;
                let callee = collapse(node_text(Some(fn_node), src));
                let resolved = self.python_resolve_callable(ctx, &callee);
                if let Some(b) = ctx.function_store_bindings.get(&resolved) {
                    return Some(self.instantiate_factory_binding(node, ctx, src, &resolved, b.clone()));
                }
                let (technology, store_like) = python_binding_props(&resolved);
                let target = self.python_target_for_call(
                    node,
                    ctx,
                    src,
                    &resolved,
                    technology.as_deref(),
                );
                let (identity, shared) = match target {
                    Some(PythonCallTarget::Shared(arg)) => {
                        (format!("{resolved}:{arg}"), true)
                    }
                    Some(PythonCallTarget::Param(name)) => {
                        (format!("{resolved}:param:{name}"), false)
                    }
                    None => (resolved, false),
                };
                Some(StoreBinding {
                    identity,
                    technology,
                    store_like,
                    shared,
                    scope: ctx.current_scope_key(),
                    slot: String::new(),
                })
            }
            "identifier" => {
                let name = clean(node_text(Some(node), src));
                if name.is_empty() {
                    return None;
                }
                let line = node.start_position().row as u32 + 1;
                python_lookup_binding(ctx, &name, line).or_else(|| {
                    if ctx.top_is_class() {
                        ctx.field_store_bindings
                            .get(&(ctx.current_scope_key(), name.clone()))
                            .cloned()
                    } else {
                        None
                    }
                })
            }
            "attribute" => {
                let mut segs = Vec::new();
                attribute_segments(node, &mut segs, src);
                if segs.len() == 2 && matches!(segs[0].as_str(), "self" | "cls") {
                    if let Some(class) = ctx.enclosing_class_name() {
                        return ctx
                            .field_store_bindings
                            .get(&(class, segs[1].clone()))
                            .cloned();
                    }
                }
                None
            }
            _ => None,
        }
    }

    fn instantiate_factory_binding(
        &self,
        call: Node,
        ctx: &Ctx,
        src: &[u8],
        resolved: &str,
        template: StoreBinding,
    ) -> StoreBinding {
        if let Some(idx) = template.identity.find(":param:") {
            let base = template.identity[..idx].to_string();
            let pname = template.identity[idx + 7..]
                .split(':')
                .next()
                .unwrap_or("")
                .to_string();
            let token = self
                .python_call_param_expr(call, ctx, resolved, &pname, src)
                .and_then(|e| self.python_target_scalar(e, ctx, src));
            if let Some(PythonCallTarget::Shared(t)) = token {
                let mut b = template;
                b.identity = format!("{base}:{t}");
                b.shared = true;
                b.scope = String::new();
                b.slot = String::new();
                return b;
            }
            let mut b = template;
            b.identity = base;
            b.shared = false;
            b.scope = ctx.current_scope_key();
            b.slot = String::new();
            return b;
        }
        let mut b = template;
        if !b.shared {
            b.scope = ctx.current_scope_key();
            b.slot = String::new();
        }
        b
    }

    fn python_call_param_expr<'a>(
        &self,
        call: Node<'a>,
        ctx: &Ctx,
        resolved: &str,
        pname: &str,
        src: &[u8],
    ) -> Option<Node<'a>> {
        let params = ctx.function_params.get(resolved)?;
        let args = call.child_by_field_name("arguments")?;
        let mut positional = 0usize;
        let mut cursor = args.walk();
        for c in args.named_children(&mut cursor) {
            if c.kind() == "comment" {
                continue;
            }
            if c.kind() == "keyword_argument" {
                let k = clean(node_text(c.child_by_field_name("name"), src));
                if k == pname {
                    return c.child_by_field_name("value");
                }
            } else {
                if params.get(positional).map(String::as_str) == Some(pname) {
                    return Some(c);
                }
                positional += 1;
            }
        }
        None
    }

    fn python_target_for_call(
        &self,
        call: Node,
        ctx: &Ctx,
        src: &[u8],
        resolved: &str,
        technology: Option<&str>,
    ) -> Option<PythonCallTarget> {
        if !python_constructor_has_shared_target(resolved, technology) {
            return None;
        }
        let args = call.child_by_field_name("arguments")?;
        let mut entries: Vec<(String, Node)> = Vec::new();
        let mut positional = 0usize;
        let mut cursor = args.walk();
        for c in args.named_children(&mut cursor) {
            if c.kind() == "comment" {
                continue;
            }
            if c.kind() == "keyword_argument" {
                let k = clean(node_text(c.child_by_field_name("name"), src));
                let v = c.child_by_field_name("value")?;
                entries.push((format!("k:{k}"), v));
            } else {
                entries.push((format!("p{positional}"), c));
                positional += 1;
            }
        }
        if entries.is_empty() {
            return None;
        }
        let mut parts: Vec<(String, String)> = Vec::new();
        let mut param: Option<String> = None;
        for (key, expr) in &entries {
            match self.python_target_scalar(*expr, ctx, src)? {
                PythonCallTarget::Shared(token) => parts.push((key.clone(), token)),
                PythonCallTarget::Param(name) => param = Some(name),
            }
        }
        if let Some(name) = param {
            if entries.len() == 1 {
                return Some(PythonCallTarget::Param(name));
            }
            return None;
        }
        if parts.len() == 1 {
            return Some(PythonCallTarget::Shared(parts[0].1.clone()));
        }
        parts.sort_by(|a, b| a.0.cmp(&b.0));
        let canonical = parts
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join(";");
        Some(PythonCallTarget::Shared(format!(
            "args:{}",
            opaque_target(&canonical)
        )))
    }

    fn python_target_scalar(
        &self,
        expr: Node,
        ctx: &Ctx,
        src: &[u8],
    ) -> Option<PythonCallTarget> {
        let mut node = expr;
        while node.kind() == "parenthesized_expression" {
            node = node.named_child(0)?;
        }
        if let Some(env) = self.python_env_ref(node, ctx, src) {
            return Some(PythonCallTarget::Shared(format!("env:{env}")));
        }
        if let Some(s) = string_literal_value(node, src) {
            if memory_target(&s) || s.is_empty() {
                return None;
            }
            return Some(PythonCallTarget::Shared(format!(
                "value:{}",
                opaque_target(&s)
            )));
        }
        if matches!(node.kind(), "integer" | "float" | "true" | "false" | "none") {
            let raw = collapse(node_text(Some(node), src));
            return Some(PythonCallTarget::Shared(format!("lit:{raw}")));
        }
        if node.kind() == "identifier" {
            let name = clean(node_text(Some(node), src));
            if name.is_empty() {
                return None;
            }
            let line = node.start_position().row as u32 + 1;
            if let Some(b) = python_lookup_binding(ctx, &name, line) {
                if b.shared && (b.identity.starts_with("env:") || b.identity.starts_with("value:")) {
                    return Some(PythonCallTarget::Shared(b.identity));
                }
                if !b.store_like {
                    if let Some(p) = b.identity.strip_prefix("param:") {
                        return Some(PythonCallTarget::Param(p.to_string()));
                    }
                }
            }
        }
        None
    }

    /// Resolve an annotation into a store receiver binding.
    fn python_binding_from_type(
        &self,
        type_node: Node,
        ctx: &Ctx,
        src: &[u8],
    ) -> Option<StoreBinding> {
        let raw = collapse(node_text(Some(type_node), src));
        let mut text = raw.trim();
        if let Some(inner) = text
            .strip_prefix("Optional[")
            .and_then(|s| s.strip_suffix(']'))
        {
            text = inner.trim();
        }
        if let Some(first) = text.split('|').next() {
            text = first.trim();
        }
        if text.is_empty() {
            return None;
        }
        let resolved = self.python_resolve_dotted(ctx, text);
        let (technology, store_like) = python_binding_props(&resolved);
        Some(StoreBinding {
            identity: resolved,
            technology,
            store_like,
            shared: false,
            scope: ctx.current_scope_key(),
            slot: String::new(),
        })
    }

    /// Record a factory function's returned store binding so callers that
    /// bind through it (`conn = get_conn()`) share the same target identity.
    fn record_return_store_binding(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let Some(caller) = ctx.caller() else {
            return;
        };
        let mut cursor = node.walk();
        let Some(expr) = node.named_children(&mut cursor).next() else {
            return;
        };
        if let Some(binding) = self.python_binding_from_expr(expr, ctx, src) {
            ctx.function_store_bindings.insert(caller, binding);
        }
    }

    /// argparse CLI surface: `sub.add_parser("serve")` registers a
    /// subcommand entrypoint; `p.add_argument("--port", ...)` contributes
    /// `--`/`-` flags to the enclosing function (the parser owner).
    // trace:v1 id=impl.scc.extract.python.cli-dedup work=WORK-SI-Z1KJWXDQ satisfies=REQ-SI-503JSBGP
    fn record_cli_surface(&self, node: Node, callee: &str, ctx: &mut Ctx, src: &[u8]) {
        let method = callee.rsplit('.').next().unwrap_or("");
        match method {
            "add_parser" => {
                if let Some(name) = first_string_arg(node, src) {
                    // Dedup (mockingbird receipt: 12 cli modules each call
                    // add_ingest_*_parser registering the same subcommand
                    // names — without this the atlas lists _demo ×6).
                    // Same (symbol, kind) from another file is the same
                    // subcommand, not a new entrypoint.
                    if !ctx.entrypoints.iter().any(|e| e.symbol == name && e.kind == "cli-subcommand") {
                        ctx.entrypoints.push(Entrypoint {
                            symbol: name,
                            kind: "cli-subcommand".to_string(),
                            line: node.start_position().row as u32 + 1,
                        });
                    }
                }
            }
            "add_argument" => {
                let Some(caller) = ctx.caller() else {
                    return;
                };
                let flags: Vec<String> = string_args(node, src)
                    .into_iter()
                    .filter(|s| s.starts_with('-') && s.len() > 1)
                    .collect();
                if !flags.is_empty() {
                    ctx.cli_flags.entry(caller).or_default().extend(flags);
                }
            }
            _ => {}
        }
    }

    // -------------------------------------------------------------------
    // Wave 9 semantic facts
    // -------------------------------------------------------------------

    /// Class fields (class-level assignments, `self.x` in `__init__`) and
    /// module-level `__all__` public surface.
    // trace:exempt reason=internal-detail
    fn record_assignment(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let left = node.child_by_field_name("left");
        let right = node.child_by_field_name("right");
        if ctx.top_is_class() {
            if let Some(l) = left {
                if l.kind() == "identifier" {
                    let owner = ctx.top_name();
                    let name = clean(node_text(Some(l), src));
                    if !name.is_empty() {
                        let mutable = value_is_mutable(right);
                        ctx.fields
                            .entry((owner.clone(), name.clone()))
                            .and_modify(|m| *m = *m || mutable)
                            .or_insert(mutable);
                        let line = node.start_position().row as u32 + 1;
                        ctx.bind_field_type(
                            owner,
                            name,
                            right,
                            node.child_by_field_name("type"),
                            line,
                            src,
                        );
                    }
                }
            }
        } else if ctx.top_name().ends_with(".__init__") {
            if let Some(l) = left {
                if l.kind() == "attribute" {
                    let mut segs: Vec<String> = Vec::new();
                    attribute_segments(l, &mut segs, src);
                    if segs.len() == 2 && segs[0] == "self" {
                        let owner = ctx.top_name().trim_end_matches(".__init__").to_string();
                        let mutable = value_is_mutable(right);
                        ctx.fields
                            .entry((owner, segs[1].clone()))
                            .and_modify(|m| *m = *m || mutable)
                            .or_insert(mutable);
                    }
                }
            }
        }
        if !ctx.top_is_class() {
            if let Some(l) = left {
                if l.kind() == "attribute" {
                    let mut segs: Vec<String> = Vec::new();
                    attribute_segments(l, &mut segs, src);
                    if segs.len() == 2 && segs[0] == "self" {
                        if let Some(class) = ctx.enclosing_class_name() {
                            let line = node.start_position().row as u32 + 1;
                            ctx.bind_field_type(
                                class,
                                segs[1].clone(),
                                right,
                                node.child_by_field_name("type"),
                                line,
                                src,
                            );
                        }
                    }
                }
            }
        }
        // `__all__ = [...]` at module level + module-level globals (STATE
        // facts owned by the module symbol; python has no const, so every
        // module binding is mutable state).
        if ctx.scopes.is_empty() {
            if let Some(l) = left {
                // Wave 11: celery beat `beat_schedule = {...}` /
                // `app.conf.beat_schedule = {...}` — the module schedules
                // periodic tasks (celery-import-gated).
                if ctx.has_framework("celery") && !ctx.module_name.is_empty() {
                    let ltext = collapse(node_text(Some(l), src));
                    if ltext.ends_with("beat_schedule") {
                        ctx.entrypoints.push(Entrypoint {
                            symbol: ctx.module_name.clone(),
                            kind: "schedule".to_string(),
                            line: node.start_position().row as u32 + 1,
                        });
                    }
                }
                if l.kind() == "identifier" && node_text(Some(l), src) == "__all__" {
                    if let Some(r) = right {
                        if matches!(r.kind(), "list" | "tuple") {
                            let mut cursor = r.walk();
                            for s in r.named_children(&mut cursor) {
                                if let Some(v) = string_literal_value(s, src) {
                                    ctx.all_exports.push(v);
                                }
                            }
                        }
                    }
                } else if l.kind() == "identifier" && !ctx.module_name.is_empty() {
                    let name = clean(node_text(Some(l), src));
                    if !name.is_empty() {
                        let owner = ctx.module_name.clone();
                        ctx.fields
                            .entry((owner, name))
                            .and_modify(|m| *m = true)
                            .or_insert(true);
                    }
                }
            }
        }
        if !ctx.top_is_class() {
            if let Some(l) = left {
                if l.kind() == "identifier" {
                    let name = clean(node_text(Some(l), src));
                    let line = node.start_position().row as u32 + 1;
                    if let Some(ty_node) = node.child_by_field_name("type") {
                        if let Some(ty) = simple_type_ident(&collapse(node_text(Some(ty_node), src)))
                        {
                            ctx.push_type_bind(name.clone(), ty, line);
                        }
                    }
                    if let Some(r) = right {
                        python_record_fn_alias(ctx, name.clone(), r, src, line);
                        if let Some(ty) = python_rhs_type_name(r, src, ctx) {
                            ctx.push_type_bind(name, ty, line);
                        }
                    }
                }
            }
        }
        self.update_store_assignment(node, ctx, src, false);
    }

    /// Resolve/apply one assignment's store binding and callable alias.
    /// `prepass` additionally records source-line history for forward refs.
    fn update_store_assignment(&self, node: Node, ctx: &mut Ctx, src: &[u8], prepass: bool) {
        let left = node.child_by_field_name("left");
        let right = node.child_by_field_name("right");
        let type_node = node.child_by_field_name("type");
        let line = node.start_position().row as u32 + 1;
        if let Some(l) = left {
            if l.kind() == "identifier" {
                let name = clean(node_text(Some(l), src));
                if !name.is_empty() && name != "_" && name != "__all__" {
                    let scope = ctx.current_scope_key();
                    if let Some(alias) = right.and_then(|r| self.python_callable_alias(r, ctx, src)) {
                        ctx.callable_aliases.insert((scope.clone(), name.clone()), alias);
                    } else {
                        ctx.callable_aliases.remove(&(scope.clone(), name.clone()));
                    }
                }
            }
        }
        let binding = right
            .and_then(|r| self.python_binding_from_expr(r, ctx, src))
            .or_else(|| type_node.and_then(|t| self.python_binding_from_type(t, ctx, src)));
        let target = left.and_then(|l| {
            if l.kind() == "identifier" {
                let name = clean(node_text(Some(l), src));
                if name.is_empty() || name == "_" || name == "__all__" {
                    return None;
                }
                if ctx.top_is_class() {
                    let class = ctx.top_name();
                    Some((true, class.clone(), class, name))
                } else {
                    Some((false, ctx.current_scope_key(), String::new(), name))
                }
            } else if l.kind() == "attribute" {
                let mut segs: Vec<String> = Vec::new();
                attribute_segments(l, &mut segs, src);
                if segs.len() == 2 && segs[0] == "self" {
                    ctx.enclosing_class_name()
                        .map(|class| (true, class.clone(), class, segs[1].clone()))
                } else {
                    None
                }
            } else {
                None
            }
        });
        let Some((is_field, map_scope, field_scope, name)) = target else {
            return;
        };
        let prepared = binding.map(|mut b| {
            if b.slot.is_empty() {
                b.slot = name.clone();
            }
            if is_field {
                b.scope = field_scope;
            }
            b
        });
        if is_field {
            let key = (map_scope, name);
            if let Some(b) = prepared {
                ctx.field_store_bindings.insert(key, b);
            } else {
                ctx.field_store_bindings.remove(&key);
            }
        } else {
            let key = (map_scope, name);
            if let Some(b) = prepared.clone() {
                ctx.store_bindings.insert(key.clone(), b);
            } else {
                ctx.store_bindings.remove(&key);
            }
            if prepass {
                ctx.pre_store_bindings
                    .entry(key)
                    .or_default()
                    .push((line, prepared));
            }
        }
    }

    /// Binding-only prepass mirroring the main walker's scopes/definitions.
    fn prepass_walk(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        match node.kind() {
            "import_statement" => self.record_import(node, ctx, src),
            "import_from_statement" => self.record_from_import(node, ctx, src),
            "function_definition" => {
                let name = clean(node_text(node.child_by_field_name("name"), src));
                let in_class = ctx.top_is_class();
                let sym_name = if in_class {
                    format!("{}.{}", ctx.top_name(), name)
                } else {
                    name.clone()
                };
                let lexical = if in_class {
                    sym_name.clone()
                } else if let Some(parent) = ctx.scopes.last() {
                    format!("{}.{}", parent.lexical, name)
                } else {
                    name.clone()
                };
                ctx.scopes.push(Scope {
                    name: sym_name,
                    is_class: false,
                    lexical,
                });
                if let Some(params) = node.child_by_field_name("parameters") {
                    self.record_param_types(params, ctx, src);
                }
                if let Some(body) = node.child_by_field_name("body") {
                    self.prepass_walk(body, ctx, src);
                }
                ctx.scopes.pop();
            }
            "class_definition" => {
                let name = clean(node_text(node.child_by_field_name("name"), src));
                ctx.scopes.push(Scope {
                    name: name.clone(),
                    is_class: true,
                    lexical: name,
                });
                if let Some(body) = node.child_by_field_name("body") {
                    self.prepass_walk(body, ctx, src);
                }
                ctx.scopes.pop();
            }
            "decorated_definition" => {
                let mut cursor = node.walk();
                for c in node.named_children(&mut cursor) {
                    if matches!(c.kind(), "function_definition" | "class_definition") {
                        self.prepass_walk(c, ctx, src);
                    }
                }
            }
            "assignment" => {
                self.update_store_assignment(node, ctx, src, true);
            }
            "return_statement" => {
                self.record_return_store_binding(node, ctx, src);
            }
            _ => {
                let mut cursor = node.walk();
                for c in node.named_children(&mut cursor) {
                    self.prepass_walk(c, ctx, src);
                }
            }
        }
    }

    // trace:exempt reason=internal-detail
    fn record_param_types(&self, params: Node, ctx: &mut Ctx, src: &[u8]) {
        let scope = ctx.caller().unwrap_or_default();
        let store_scope = ctx.current_scope_key();
        let mut param_names: Vec<String> = Vec::new();
        let mut cursor = params.walk();
        for p in params.named_children(&mut cursor) {
            let line = p.start_position().row as u32 + 1;
            let (name, type_node, default_node) = match p.kind() {
                "typed_parameter" | "typed_default_parameter" => {
                    let Some(n) = p.named_child(0) else {
                        continue;
                    };
                    if n.kind() != "identifier" {
                        continue;
                    }
                    let name = clean(node_text(Some(n), src));
                    if name.is_empty() || name == "self" || name == "cls" {
                        continue;
                    }
                    (
                        name,
                        p.child_by_field_name("type"),
                        p.child_by_field_name("value"),
                    )
                }
                "identifier" => {
                    let name = clean(node_text(Some(p), src));
                    if name.is_empty() || name == "self" || name == "cls" {
                        continue;
                    }
                    (name, None, None)
                }
                "default_parameter" => {
                    let Some(n) = p.named_child(0) else {
                        continue;
                    };
                    if n.kind() != "identifier" {
                        continue;
                    }
                    let name = clean(node_text(Some(n), src));
                    if name.is_empty() || name == "self" || name == "cls" {
                        continue;
                    }
                    (name, None, p.child_by_field_name("value"))
                }
                _ => continue,
            };
            param_names.push(name.clone());
            if let Some(ty_node) = type_node {
                if let Some(ty) = simple_type_ident(&collapse(node_text(Some(ty_node), src))) {
                    ctx.push_type_bind(name.clone(), ty, line);
                } else {
                    ctx.push_local_shadow(name.clone(), line);
                }
            } else {
                ctx.push_local_shadow(name.clone(), line);
            }
            let binding = default_node
                .and_then(|d| self.python_binding_from_expr(d, ctx, src))
                .or_else(|| type_node.and_then(|t| self.python_binding_from_type(t, ctx, src)));
            let binding = match binding {
                Some(mut b) => {
                    if !b.store_like {
                        b.identity = format!("param:{name}");
                        b.shared = false;
                        b.scope = store_scope.clone();
                    }
                    if b.slot.is_empty() {
                        b.slot = name.clone();
                    }
                    b
                }
                None => StoreBinding {
                    identity: format!("param:{name}"),
                    technology: None,
                    store_like: false,
                    shared: false,
                    scope: store_scope.clone(),
                    slot: name.clone(),
                },
            };
            ctx.store_bindings
                .insert((store_scope.clone(), name), binding);
        }
        ctx.function_params.insert(scope, param_names);
    }

    /// Configuration reads via attribute chains: `settings.X`, `config.X`,
    /// `app.config.X`, `django.conf.settings.X`. Skips the inner segments of
    /// a chain and call functions (those are handled as calls).
    fn record_config_attr(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        if let Some(p) = node.parent() {
            if p.kind() == "attribute" {
                return; // outer attribute of the chain handles it
            }
            if p.kind() == "call"
                && p.child_by_field_name("function")
                    .map(|f| f.id() == node.id())
                    .unwrap_or(false)
            {
                return; // a config *call* (e.g. settings.get(...)) — handled in record_config_call
            }
        }
        let mut segs: Vec<String> = Vec::new();
        attribute_segments(node, &mut segs, src);
        let n = segs.len();
        if n < 2 {
            return;
        }
        let is_config = segs[0] == "settings"
            || segs[0] == "config"
            || (n >= 3 && segs[n - 2] == "config")
            || (n >= 3 && segs[n - 2] == "settings");
        if !is_config {
            return;
        }
        let Some(caller) = ctx.caller() else { return; };
        ctx.facts.push(SemanticFact::Configuration {
            owner: caller,
            key: segs[n - 1].clone(),
        });
    }

    /// Configuration reads via subscripts: `os.environ["KEY"]`,
    /// `app.config["KEY"]`.
    fn record_config_subscript(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        if node.parent().map(|p| p.kind() == "subscript").unwrap_or(false) {
            return;
        }
        let Some(value) = node.child_by_field_name("value") else {
            return;
        };
        let Some(sub) = node.child_by_field_name("subscript") else {
            return;
        };
        let Some(key) = string_literal_value(sub, src) else {
            return;
        };
        let mut segs: Vec<String> = Vec::new();
        attribute_segments(value, &mut segs, src);
        let is_config = (segs.len() == 2 && segs[0] == "os" && segs[1] == "environ")
            || segs.last().map(|s| s == "config").unwrap_or(false);
        if !is_config {
            return;
        }
        let Some(caller) = ctx.caller() else { return; };
        ctx.facts.push(SemanticFact::Configuration {
            owner: caller,
            key,
        });
    }

    /// Configuration reads through calls: `os.getenv("K")`,
    /// `os.environ.get("K")`, `settings.get("K")`, `config.get("K")`,
    /// `app.config.get("K")`.
    fn record_config_call(&self, node: Node, fn_node: Node, ctx: &mut Ctx, src: &[u8]) {
        let mut segs: Vec<String> = Vec::new();
        attribute_segments(fn_node, &mut segs, src);
        if segs.len() < 2 {
            return;
        }
        let method = segs.last().unwrap().clone();
        if method != "get" && method != "getenv" {
            return;
        }
        let is_env = segs[0] == "os"
            && (segs[1] == "getenv" || (segs.len() >= 3 && segs[1] == "environ"));
        let is_settings = ((segs[0] == "settings" || segs[0] == "config")
            || (segs.len() >= 3
                && (segs[segs.len() - 2] == "config" || segs[segs.len() - 2] == "settings")))
            && method == "get";
        if !is_env && !is_settings {
            return;
        }
        let Some(key) = first_string_arg(node, src) else { return; };
        let Some(caller) = ctx.caller() else { return; };
        ctx.facts.push(SemanticFact::Configuration {
            owner: caller,
            key,
        });
    }

    /// Framework registrations: fastapi `include_router`/`add_middleware`/
    /// `add_exception_handler`, flask `register_blueprint` and the
    /// `Blueprint("name", ...)` constructor. Owners are the enclosing symbol
    /// (so the writer can attach the fact); framework imports gate emission.
    fn record_framework_registration(&self, node: Node, fn_node: Node, ctx: &mut Ctx, src: &[u8]) {
        let mut segs: Vec<String> = Vec::new();
        attribute_segments(fn_node, &mut segs, src);
        if segs.is_empty() {
            return;
        }
        let method = segs.last().unwrap().clone();
        let receiver = segs[0].clone();
        let caller = ctx.caller();
        if method == "Blueprint"
            && (segs.len() == 1 || receiver == "flask")
            && ctx.has_framework("flask")
        {
            if let Some(name) = first_string_arg(node, src) {
                let owner = caller.unwrap_or_else(|| {
                    self.assignment_target(node, src)
                        .unwrap_or_else(|| "Blueprint".to_string())
                });
                ctx.facts.push(SemanticFact::Registration {
                    owner,
                    kind: "blueprint".to_string(),
                    target: name,
                });
            }
            return;
        }
        let kind = match method.as_str() {
            "include_router" | "add_middleware" | "add_exception_handler"
                if ctx.has_framework("fastapi") =>
            {
                Some(method.clone())
            }
            "register_blueprint" if ctx.has_framework("flask") => Some(method.clone()),
            _ => None,
        };
        if let Some(kind) = kind {
            if let Some(t) = first_positional_arg_text(node, src) {
                if !t.is_empty() {
                    ctx.facts.push(SemanticFact::Registration {
                        owner: caller.unwrap_or(receiver),
                        kind,
                        target: t,
                    });
                }
            }
        }
    }

    /// Wave 11 general evidence, all framework-import-gated:
    /// - aiokafka `AIOKafkaConsumer("topic", ...)` → Queue consumer
    ///   (SUBSCRIBES).
    /// - pika `channel.basic_consume(queue="q", ...)` → Queue consumer.
    /// - apscheduler `scheduler.add_job(fn, "cron", ...)` → Schedule.
    /// - setuptools `setup(entry_points=...)` → Plugin registration point.
    /// - pydantic `Model.model_validate(...)` → SchemaValidation.
    fn record_wave11_call(
        &self,
        node: Node,
        fn_node: Node,
        callee: &str,
        ctx: &mut Ctx,
        src: &[u8],
    ) {
        let line = node.start_position().row as u32 + 1;
        let caller = ctx.caller();
        // aiokafka consumer construction (`AIOKafkaConsumer("topic")` or
        // `aiokafka.AIOKafkaConsumer("topic")`).
        if callee.rsplit('.').next() == Some("AIOKafkaConsumer")
            && ctx.has_framework("aiokafka")
        {
            let scope = ctx.current_scope_key();
            let key = ctx.store_key(&scope, "kafka", "kafka");
            ctx.push_store_ref(
                StoreRef {
                    caller,
                    store: "kafka".to_string(),
                    technology: Some("kafka".to_string()),
                    op: StoreOp::Subscribe,
                    target: first_string_arg(node, src),
                    line,
                },
                key,
            );
            return;
        }
        let mut segs: Vec<String> = Vec::new();
        attribute_segments(fn_node, &mut segs, src);
        let method = segs.last().cloned().unwrap_or_default();
        // pika channel.basic_consume(queue="q", ...).
        if method == "basic_consume" && ctx.has_framework("pika") {
            let target = first_string_arg(node, src).or_else(|| {
                let args = node.child_by_field_name("arguments")?;
                let mut cursor = args.walk();
                for c in args.named_children(&mut cursor) {
                    if c.kind() == "keyword_argument"
                        && node_text(c.child_by_field_name("name"), src) == "queue"
                    {
                        return string_literal_value(c.child_by_field_name("value")?, src);
                    }
                }
                None
            });
            let scope = ctx.current_scope_key();
            let key = ctx.store_key(&scope, "rabbit", "queue");
            ctx.push_store_ref(
                StoreRef {
                    caller,
                    store: "queue".to_string(),
                    technology: Some("rabbit".to_string()),
                    op: StoreOp::Subscribe,
                    target,
                    line,
                },
                key,
            );
            return;
        }
        // apscheduler scheduler.add_job(fn, ...): the first positional arg
        // names the scheduled callable when it is a bare identifier.
        if method == "add_job" && ctx.has_framework("apscheduler") {
            if let Some(name) = first_positional_identifier(node, src) {
                ctx.entrypoints.push(Entrypoint {
                    symbol: name,
                    kind: "schedule".to_string(),
                    line,
                });
            }
            return;
        }
        // setuptools setup(entry_points={...}) — an entry-points
        // registration surface (plugin extension points).
        if method == "setup"
            && (segs.len() == 1 || segs[0] == "setuptools")
            && ctx.has_framework("setuptools")
            && has_kwarg(node, "entry_points", src)
        {
            let owner = caller
                .clone()
                .filter(|o| !o.is_empty())
                .unwrap_or_else(|| ctx.module_name.clone());
            if !owner.is_empty() {
                ctx.facts.push(SemanticFact::Registration {
                    owner,
                    kind: "plugin".to_string(),
                    target: "entry_points".to_string(),
                });
            }
            return;
        }
        // pydantic model_validate / parse_obj calls validate a schema.
        if ctx.has_framework("pydantic")
            && matches!(
                method.as_str(),
                "model_validate" | "model_validate_json" | "parse_obj"
            )
            && segs.len() == 2
            && !matches!(segs[0].as_str(), "self" | "cls")
        {
            if let Some(owner) = caller {
                ctx.facts.push(SemanticFact::SchemaValidation {  
                    owner,
                    target: segs[0].clone(), expr: String::new() });
            }
        }
    }

    /// Left-hand identifier of an enclosing `x = ...` assignment.
    fn assignment_target(&self, node: Node, src: &[u8]) -> Option<String> {
        let parent = node.parent()?;
        if parent.kind() != "assignment" {
            return None;
        }
        let left = parent.child_by_field_name("left")?;
        if left.kind() != "identifier" {
            return None;
        }
        Some(clean(node_text(Some(left), src)))
    }

    /// Whether a decorator's Annotation fact may be emitted: framework
    /// decorators (routes, celery tasks, lifecycle hooks, flask request
    /// hooks) require the corresponding framework import.
    fn annotation_allowed(&self, ctx: &Ctx, dotted: &str) -> bool {
        let method = dotted.rsplit('.').next().unwrap_or("");
        if ROUTE_VERBS.contains(&method) {
            return ctx.has_framework("fastapi") || ctx.has_framework("flask");
        }
        if method == "task" {
            return ctx.has_framework("celery");
        }
        if matches!(method, "on_event" | "on_startup" | "on_shutdown") {
            return ctx.has_framework("fastapi");
        }
        if matches!(
            method,
            "before_request"
                | "after_request"
                | "teardown_request"
                | "errorhandler"
                | "before_app_request"
                | "after_app_request"
                | "teardown_app_request"
                | "teardown_appcontext"
        ) {
            return ctx.has_framework("flask");
        }
        if method == "connect" {
            return ctx.has_framework("celery") && is_celery_signal(dotted);
        }
        true
    }

    /// Callback/hook name when a decorator registers a framework-invoked
    /// callback: fastapi `@app.on_event("startup")`, flask
    /// `@app.before_request`, celery signal `@sig.connect`.
    fn callback_for(
        &self,
        ctx: &Ctx,
        dotted: &str,
        method: &str,
        expr: Node,
        src: &[u8],
    ) -> Option<String> {
        match method {
            "on_event" if ctx.has_framework("fastapi") => first_string_arg(expr, src),
            "on_startup" | "on_shutdown" if ctx.has_framework("fastapi") => {
                Some(method.to_string())
            }
            "before_request"
            | "after_request"
            | "teardown_request"
            | "errorhandler"
            | "before_app_request"
            | "after_app_request"
            | "teardown_app_request"
            | "teardown_appcontext"
                if ctx.has_framework("flask") =>
            {
                Some(method.to_string())
            }
            "connect" if ctx.has_framework("celery") && is_celery_signal(dotted) => {
                dotted.rsplit('.').nth(1).map(str::to_string)
            }
            _ => None,
        }
    }

    fn record_import(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let line = node.start_position().row as u32 + 1;
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            match child.kind() {
                "import_list" => {
                    let mut c2 = child.walk();
                    for c in child.named_children(&mut c2) {
                        self.push_import_group(c, ctx, src, line);
                    }
                }
                "dotted_name" | "aliased_import" => {
                    self.push_import_group(child, ctx, src, line);
                }
                _ => {}
            }
        }
    }

    fn push_import_group(&self, node: Node, ctx: &mut Ctx, src: &[u8], line: u32) {
        let (dotted, alias) = match node.kind() {
            "aliased_import" => self.aliased_import(node, src),
            _ => (collapse(node_text(Some(node), src)), None),
        };
        if dotted.is_empty() {
            return;
        }
        if let Some(root) = dotted.split('.').next() {
            if root.chars().next().map(|c| c.is_ascii_alphabetic() || c == '_').unwrap_or(false) {
                ctx.imported_modules.insert(root.to_string());
            }
        }
        let names = match alias {
            Some(a) => vec![(a, dotted.clone())],
            None => {
                let root = dotted.split('.').next().unwrap_or("").to_string();
                if root.is_empty() {
                    return;
                }
                vec![(root.clone(), root)]
            }
        };
        ctx.imports.push(Import {
            module: dotted,
            names,
            line,
            r#type: ImportType::Module,
        });
    }

    /// Returns `(imported_name, alias)`. Handles `a.b as c` (dotted) and
    /// `x as y` (two identifiers, from-imports).
    fn aliased_import(&self, node: Node, src: &[u8]) -> (String, Option<String>) {
        let mut dotted = String::new();
        let mut idents: Vec<String> = Vec::new();
        let mut cursor = node.walk();
        for c in node.named_children(&mut cursor) {
            match c.kind() {
                "dotted_name" => dotted = collapse(node_text(Some(c), src)),
                "identifier" => {
                    let n = clean(node_text(Some(c), src));
                    if !n.is_empty() {
                        idents.push(n);
                    }
                }
                _ => {}
            }
        }
        if !dotted.is_empty() {
            (dotted, idents.first().cloned())
        } else {
            match idents.len() {
                2 => (idents[0].clone(), Some(idents[1].clone())),
                1 => (idents[0].clone(), None),
                _ => (String::new(), None),
            }
        }
    }

    fn record_from_import(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let line = node.start_position().row as u32 + 1;
        let module_node = node.child_by_field_name("module_name");
        let module = module_node
            .map(|m| collapse(node_text(Some(m), src)))
            .unwrap_or_default();
        if let Some(root) = module.split('.').next() {
            if root.chars().next().map(|c| c.is_ascii_alphabetic() || c == '_').unwrap_or(false) {
                ctx.imported_modules.insert(root.to_string());
            }
        }
        let mut names: Vec<(String, String)> = Vec::new();
        let mut wildcard = false;
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            // the module specifier itself is a dotted_name child too
            if let Some(mn) = module_node {
                if child.id() == mn.id() {
                    continue;
                }
            }
            match child.kind() {
                "dotted_name" => {
                    // `from m import a` / `from m import a.b` (binds root)
                    let t = clean(node_text(Some(child), src));
                    if !t.is_empty() {
                        let root = t.split('.').next().unwrap_or("").to_string();
                        if !root.is_empty() {
                            names.push((root.clone(), root));
                        }
                    }
                }
                "aliased_import" => {
                    let (imported, alias) = self.aliased_import(child, src);
                    if let Some(a) = alias {
                        if !imported.is_empty() {
                            names.push((a, imported));
                        }
                    }
                }
                "wildcard_import" | "_" => wildcard = true,
                _ => {
                    if collapse(node_text(Some(child), src)) == "*" {
                        wildcard = true;
                    }
                }
            }
        }
        if wildcard {
            names.clear();
        }
        ctx.imports.push(Import {
            module,
            names,
            line,
            r#type: ImportType::Member,
        });
    }

    fn maybe_entrypoint(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        if !ctx.scopes.is_empty() {
            return;
        }
        let cond = node_text(node.child_by_field_name("condition"), src);
        if !cond.contains("__name__") || !cond.contains("__main__") || !cond.contains("==") {
            return;
        }
        let line = node.start_position().row as u32 + 1;
        if let Some(cons) = node.child_by_field_name("consequence") {
            if let Some(sym) = find_main_call(cons, src) {
                ctx.entrypoints.push(Entrypoint {
                    symbol: sym,
                    kind: "main-guard".to_string(),
                    line,
                });
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Small walker helpers
// ---------------------------------------------------------------------------

/// Innermost object of an attribute chain (identifier, literal, call, ...).
fn callee_root(mut node: Node) -> Node {
    loop {
        match node.kind() {
            "attribute" => match node.child_by_field_name("object") {
                Some(obj) => node = obj,
                None => return node,
            },
            "parenthesized_expression" => match node.named_child(0) {
                Some(inner) => node = inner,
                None => return node,
            },
            _ => return node,
        }
    }
}

/// Attribute chain segments from outermost (root) to method.
fn attribute_segments(mut node: Node, out: &mut Vec<String>, src: &[u8]) {
    let mut stack: Vec<String> = Vec::new();
    loop {
        match node.kind() {
            "attribute" => {
                let attr = node_text(node.child_by_field_name("attribute"), src);
                if !attr.is_empty() {
                    stack.push(attr.to_string());
                }
                match node.child_by_field_name("object") {
                    Some(obj) => node = obj,
                    None => break,
                }
            }
            "identifier" => {
                let t = node_text(Some(node), src);
                if !t.is_empty() {
                    stack.push(t.to_string());
                }
                break;
            }
            _ => break,
        }
    }
    out.extend(stack.into_iter().rev());
}

enum PythonCallTarget {
    Shared(String),
    Param(String),
}

fn opaque_target(value: &str) -> String {
    format!("blake3:{}", blake3::hash(value.as_bytes()).to_hex())
}

fn memory_target(value: &str) -> bool {
    value == ":memory:" || (value.starts_with("file::memory:") && !value.contains("cache=shared"))
}

/// Only constructors whose scalar arguments identify the backing store may
/// share an identity across call sites/files. HTTP clients and arbitrary
/// config constructors stay scope-qualified.
fn python_constructor_has_shared_target(resolved: &str, technology: Option<&str>) -> bool {
    let Some(tech) = technology else {
        return false;
    };
    let lower = resolved.to_ascii_lowercase();
    let last = lower.rsplit('.').next().unwrap_or(&lower);
    match tech {
        "sql" => matches!(
            last,
            "connect" | "create_engine" | "create_async_engine" | "from_uri" | "open"
        ),
        "redis" | "mongodb" | "kafka" | "rabbit" | "rabbitmq" | "s3" | "elasticsearch"
        | "firestore" | "postgres" => true,
        _ => false,
    }
}

fn python_lookup_callable_alias(ctx: &Ctx, name: &str) -> Option<String> {
    for scope in ctx.scopes.iter().rev() {
        if let Some(alias) = ctx
            .callable_aliases
            .get(&(scope.lexical.clone(), name.to_string()))
        {
            return Some(alias.clone());
        }
    }
    ctx.callable_aliases
        .get(&(String::new(), name.to_string()))
        .cloned()
}

/// Lexical lookup for a Python receiver binding: innermost enclosing scope
/// outward (captured closures), then module globals, then forward module/
/// enclosing definitions recorded by the prepass.
fn python_lookup_binding(ctx: &Ctx, name: &str, line: u32) -> Option<StoreBinding> {
    for scope in ctx.scopes.iter().rev() {
        if let Some(b) = ctx
            .store_bindings
            .get(&(scope.lexical.clone(), name.to_string()))
        {
            return Some(b.clone());
        }
    }
    if let Some(b) = ctx
        .store_bindings
        .get(&(String::new(), name.to_string()))
    {
        return Some(b.clone());
    }
    for scope in ctx
        .scopes
        .iter()
        .rev()
        .map(|s| s.lexical.clone())
        .chain(std::iter::once(String::new()))
    {
        if let Some(hist) = ctx
            .pre_store_bindings
            .get(&(scope, name.to_string()))
        {
            if let Some((_, binding)) = hist.iter().find(|(l, _)| *l > line) {
                return binding.clone();
            }
        }
    }
    None
}

fn python_binding_props(resolved: &str) -> (Option<String>, bool) {
    let lower = resolved.to_ascii_lowercase();
    let technology = python_technology_for_resolved(&lower);
    let store_like = technology.is_some() || python_is_store_like_resolved(&lower);
    (technology, store_like)
}

fn python_technology_for_resolved(lower: &str) -> Option<String> {
    let root = lower.split(['.', ':']).next().unwrap_or(lower);
    match root {
        "sqlite3" | "sqlalchemy" | "sqlmodel" | "peewee" | "databases" | "aiosqlite"
        | "psycopg" | "psycopg2" | "asyncpg" | "pymysql" | "mysqldb" | "mysql" => {
            Some("sql".to_string())
        }
        "redis" | "aioredis" | "fakeredis" => Some("redis".to_string()),
        "pymongo" | "motor" | "mongoengine" => Some("mongodb".to_string()),
        "kafka" | "aiokafka" | "confluent_kafka" => Some("kafka".to_string()),
        "pika" | "aio_pika" | "kombu" | "celery" => Some("rabbit".to_string()),
        "boto3" | "botocore" | "minio" => Some("s3".to_string()),
        "elasticsearch" | "opensearchpy" => Some("elasticsearch".to_string()),
        "firebase_admin" => Some("firestore".to_string()),
        "supabase" => Some("postgres".to_string()),
        "django" if lower.contains(".db") => Some("sql".to_string()),
        _ => None,
    }
}

fn python_is_store_like_resolved(lower: &str) -> bool {
    let root = lower.split(['.', ':']).next().unwrap_or(lower);
    if matches!(
        root,
        "httpx" | "requests" | "aiohttp" | "urllib3" | "http" | "grpc" | "paramiko" | "docker"
    ) {
        return true;
    }
    let last = lower.rsplit(['.', ':']).next().unwrap_or(lower);
    last.ends_with("client")
        || last.ends_with("connection")
        || last.ends_with("session")
        || last.ends_with("engine")
        || last.ends_with("pool")
        || last.ends_with("redis")
        || last.ends_with("producer")
        || last.ends_with("consumer")
        || last.ends_with("queue")
        || last.ends_with("database")
        || last.ends_with("store")
        || last.ends_with("repository")
        || last.ends_with("cache")
        || last.ends_with("bucket")
        || last.ends_with("storage")
}

// trace:exempt reason=internal-detail
/// Body / comment node kinds excluded from the declaration-header span.
// trace:exempt reason=internal-detail
fn is_body_kind(kind: &str) -> bool {
    matches!(kind, "block" | "comment" | "line_comment" | "multiline_comment")
}

// trace:exempt reason=internal-detail
/// Exact declaration header as written: the source byte span from the
/// declaration keyword (`def` / `async def` / `class`) through the furthest
/// header-bearing child (return annotation, parameter list, superclass
/// clause, name), excluding the body. Multi-line preserved.
// trace:exempt reason=internal-detail
fn decl_header(node: Node, src: &[u8]) -> Option<String> {
    let mut end = node.start_byte();
    let mut cursor = node.walk();
    for c in node.named_children(&mut cursor) {
        if is_body_kind(c.kind()) {
            continue;
        }
        end = end.max(c.end_byte());
    }
    if end <= node.start_byte() {
        return None;
    }
    let h = std::str::from_utf8(&src[node.start_byte()..end]).ok()?;
    let h = h.trim_end();
    if h.is_empty() {
        None
    } else {
        Some(h.to_string())
    }
}

fn signature(name: &str, fn_node: Node, src: &[u8], is_method: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    if let Some(params) = fn_node.child_by_field_name("parameters") {
        let mut cursor = params.walk();
        for child in params.named_children(&mut cursor) {
            if child.kind() == "type" {
                continue; // return annotation inside parameters (older grammar)
            }
            let t = collapse(node_text(Some(child), src));
            if t.is_empty() {
                continue;
            }
            if is_method && is_self_param(&t) {
                continue;
            }
            parts.push(t);
        }
    }
    let mut sig = format!("def {name}({})", parts.join(", "));
    if let Some(rt) = fn_node.child_by_field_name("return_type") {
        let t = collapse(node_text(Some(rt), src));
        if !t.is_empty() {
            sig.push_str(" -> ");
            sig.push_str(&t);
        }
    }
    truncate_chars(&sig, 120)
}

fn is_self_param(p: &str) -> bool {
    p == "self"
        || p == "cls"
        || p.starts_with("self:")
        || p.starts_with("cls:")
        || p.starts_with("self=")
        || p.starts_with("cls=")
}

/// First statement of a body, if it is a string literal.
fn first_docstring(body: Option<Node>, src: &[u8]) -> Option<String> {
    let block = body?;
    let mut cursor = block.walk();
    let first = block.named_children(&mut cursor).next()?;
    if first.kind() != "expression_statement" {
        return None;
    }
    let mut c2 = first.walk();
    for child in first.named_children(&mut c2) {
        if matches!(child.kind(), "string" | "concatenated_string") {
            return docstring_value(child, src);
        }
    }
    None
}

fn docstring_value(node: Node, src: &[u8]) -> Option<String> {
    let content = string_literal_value(node, src)?;
    Some(first_paragraph(&content))
}

fn first_paragraph(s: &str) -> String {
    let t = s.trim();
    let mut lines: Vec<&str> = Vec::new();
    for line in t.lines() {
        if line.trim().is_empty() {
            if !lines.is_empty() {
                break;
            }
            continue;
        }
        lines.push(line.trim_end());
    }
    let joined = lines.join("\n");
    truncate_chars(joined.trim(), 200)
}

/// True when a class looks like a test suite: inherits (unittest.)TestCase,
/// name starts with `Test`, or defines `test_*` methods.
fn is_test_class(class: Node, class_name: &str, src: &[u8]) -> bool {
    if class_name.starts_with("Test") {
        return true;
    }
    if let Some(supers) = class.child_by_field_name("superclasses") {
        let mut cursor = supers.walk();
        for s in supers.named_children(&mut cursor) {
            let t = node_text(Some(s), src);
            if t.trim_end().ends_with("TestCase") {
                return true;
            }
        }
    }
    if let Some(body) = class.child_by_field_name("body") {
        let mut cursor = body.walk();
        for stmt in body.named_children(&mut cursor) {
            if stmt.kind() == "function_definition" {
                let n = node_text(stmt.child_by_field_name("name"), src);
                if n.starts_with("test_") {
                    return true;
                }
            }
        }
    }
    false
}

/// True when a decorated definition node is a `class_definition` (vs a
/// function) — used to scope class-only decorator rules (`@dataclass`).
fn defs_contains_class(def: Option<Node>) -> bool {
    matches!(def, Some(d) if d.kind() == "class_definition")
}

/// True when a class body defines a method named `method` (e.g.
/// `__post_init__` — the stdlib dataclass validation hook).
fn class_defines_method(class: Option<Node>, method: &str, src: &[u8]) -> bool {
    let Some(class) = class else {
        return false;
    };
    if class.kind() != "class_definition" {
        return false;
    }
    let Some(body) = class.child_by_field_name("body") else {
        return false;
    };
    let mut cursor = body.walk();
    for stmt in body.named_children(&mut cursor) {
        if stmt.kind() == "function_definition"
            && node_text(stmt.child_by_field_name("name"), src) == method
        {
            return true;
        }
    }
    false
}

/// First bare-identifier call in document order (for `__main__` guards).
fn find_main_call(node: Node, src: &[u8]) -> Option<String> {
    if node.kind() == "call" {
        if let Some(f) = node.child_by_field_name("function") {
            if f.kind() == "identifier" {
                let n = clean(node_text(Some(f), src));
                if !n.is_empty() {
                    return Some(n);
                }
            }
        }
    }
    let mut cursor = node.walk();
    for child in node.named_children(&mut cursor) {
        if let Some(n) = find_main_call(child, src) {
            return Some(n);
        }
    }
    None
}

/// `methods=[...]` keyword argument value of a call.
fn methods_kwarg(call: Node, src: &[u8]) -> Vec<String> {
    let Some(args) = call.child_by_field_name("arguments") else {
        return Vec::new();
    };
    let mut cursor = args.walk();
    for child in args.named_children(&mut cursor) {
        if child.kind() != "keyword_argument" {
            continue;
        }
        if node_text(child.child_by_field_name("name"), src) != "methods" {
            continue;
        }
        let Some(val) = child.child_by_field_name("value") else {
            continue;
        };
        let mut out = Vec::new();
        if val.kind() == "list" {
            let mut c2 = val.walk();
            for s in val.named_children(&mut c2) {
                if let Some(v) = string_literal_value(s, src) {
                    out.push(v.to_uppercase());
                }
            }
        } else if let Some(v) = string_literal_value(val, src) {
            out.push(v.to_uppercase());
        }
        return out;
    }
    Vec::new()
}

/// First positional (non-keyword) argument of a call as source text.
fn first_positional_arg_text(call: Node, src: &[u8]) -> Option<String> {
    let args = call.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    for child in args.named_children(&mut cursor) {
        if child.kind() == "keyword_argument" {
            continue;
        }
        let t = collapse(node_text(Some(child), src));
        if !t.is_empty() {
            return Some(t);
        }
    }
    None
}

/// First positional (non-keyword) argument when it is a bare identifier
/// (apscheduler `scheduler.add_job(myfunc, ...)` names the callable).
fn first_positional_identifier(call: Node, src: &[u8]) -> Option<String> {
    let args = call.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    for child in args.named_children(&mut cursor) {
        if child.kind() == "keyword_argument" {
            continue;
        }
        if child.kind() == "identifier" {
            let n = clean(node_text(Some(child), src));
            if !n.is_empty() {
                return Some(n);
            }
        }
        return None;
    }
    None
}

/// True when a call has a keyword argument named `name`
/// (setuptools `setup(entry_points={...})`).
fn has_kwarg(call: Node, name: &str, src: &[u8]) -> bool {
    let Some(args) = call.child_by_field_name("arguments") else {
        return false;
    };
    let mut cursor = args.walk();
    for child in args.named_children(&mut cursor) {
        if child.kind() == "keyword_argument"
            && node_text(child.child_by_field_name("name"), src) == name
        {
            return true;
        }
    }
    false
}

/// Heuristic mutability of a field initializer: mutable containers and call
/// results are treated as mutable state; literals (str/int/bool/None) are not.
///
/// True when a method body contains a bare `return self` (fluent builder
/// evidence for `.set_x()/.with_x()/.add_x()` chains). The returned
/// expression is a direct named child of the `return_statement` (no
/// `value` field in this grammar version).
fn fn_returns_self(node: Node, src: &[u8]) -> bool {
    let Some(body) = node.child_by_field_name("body") else {
        return false;
    };
    let mut cursor = body.walk();
    for c in body.named_children(&mut cursor) {
        if c.kind() != "return_statement" {
            continue;
        }
        if let Some(v) = c.named_children(&mut c.walk()).next() {
            if v.kind() == "identifier" && node_text(Some(v), src) == "self" {
                return true;
            }
        }
    }
    false
}

/// Class a module-level factory function constructs: the first
/// `return ClassName(...)` with a plain identifier callee.
fn factory_return_class(node: Node, src: &[u8]) -> Option<String> {
    let body = node.child_by_field_name("body")?;
    let mut cursor = body.walk();
    for c in body.named_children(&mut cursor) {
        if c.kind() != "return_statement" {
            continue;
        }
        let v = c.named_children(&mut c.walk()).next()?;
        if v.kind() != "call" {
            continue;
        }
        let f = v.child_by_field_name("function")?;
        if f.kind() != "identifier" {
            continue;
        }
        let n = clean(node_text(Some(f), src));
        if !n.is_empty() {
            return Some(n);
        }
    }
    None
}

fn value_is_mutable(right: Option<Node>) -> bool {
    let Some(r) = right else {
        return false;
    };
    matches!(
        r.kind(),
        "list"
            | "dictionary"
            | "set"
            | "call"
            | "await"
            | "list_comprehension"
            | "dictionary_comprehension"
            | "set_comprehension"
            | "generator_expression"
    )
}

/// True when a dotted decorator name looks like a celery signal handler
/// (`@task_postrun.connect`, `@celery.signals.task_success.connect`, ...).
fn is_celery_signal(dotted: &str) -> bool {
    let root = dotted.rsplit('.').nth(1).unwrap_or(dotted);
    root.contains("celery")
        || root.starts_with("task_")
        || root.starts_with("worker_")
        || root.contains("_signal")
        || root.ends_with("_prerun")
        || root.ends_with("_postrun")
        || root.ends_with("_success")
        || root.ends_with("_failure")
        || root.ends_with("_retry")
        || root.ends_with("_revoked")
        || root.ends_with("_received")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ImportType, StoreOp, SymbolKind, TestKind};

    fn extract(src: &str) -> ExtractedFile {
        let f = SourceFile::new("test.py", src);
        PythonExtractor::default().extract(&f)
        }

    fn ref_key(ef: &ExtractedFile, sr: &StoreRef) -> String {
        ef.store_keys
            .get(&crate::model::store_ref_fingerprint(sr))
            .cloned()
            .unwrap_or_default()
    }

    fn find_symbol<'a>(ef: &'a ExtractedFile, name: &str) -> &'a Symbol {
        ef.symbols
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("symbol {name} not found"))
    }

    #[test]
    fn symbols_methods_signatures() {
        let ef = extract(
            "def add(a, b):\n    return a + b\n\nclass Calculator:\n    \"\"\"Calc docs.\"\"\"\n\n    def helper(self, x: int) -> int:\n        return x\n\n    @staticmethod\n    def make(cls, y):\n        return y\n\n    async def go(self, *args, **kw):\n        pass\n",
        );
        assert_eq!(ef.symbols.len(), 5);

        let add = find_symbol(&ef, "add");
        assert_eq!(add.kind, SymbolKind::Function);
        assert!(add.exported);
        assert_eq!(add.signature.as_deref(), Some("def add(a, b)"));
        assert_eq!(add.start_line, 1);
        assert_eq!(add.end_line, 2);
        assert_eq!(add.parent, None);
        assert_eq!(add.docstring, None);

        let calc = find_symbol(&ef, "Calculator");
        assert_eq!(calc.kind, SymbolKind::Class);
        assert!(calc.exported);
        assert_eq!(calc.signature, None);
        assert_eq!(calc.docstring.as_deref(), Some("Calc docs."));

        let helper = find_symbol(&ef, "Calculator.helper");
        assert_eq!(helper.kind, SymbolKind::Method);
        assert!(!helper.exported);
        assert_eq!(helper.parent.as_deref(), Some("Calculator"));
        // self dropped from signature
        assert_eq!(helper.signature.as_deref(), Some("def helper(x: int) -> int"));

        let make = find_symbol(&ef, "Calculator.make");
        assert_eq!(make.kind, SymbolKind::Method);
        assert_eq!(make.parent.as_deref(), Some("Calculator"));
        // cls dropped from signature
        assert_eq!(make.signature.as_deref(), Some("def make(y)"));

        let go = find_symbol(&ef, "Calculator.go");
        assert_eq!(go.signature.as_deref(), Some("def go(*args, **kw)"));
        assert_eq!(go.start_line, 14);
        assert_eq!(go.end_line, 15);
    }

    #[test]
    fn imports_all_forms() {
        let ef = extract(
            "import os\nimport json.decoder\nimport a.b as c\nimport x, y.z as w\nfrom flask import Flask, request as req\nfrom . import local\nfrom .models import User\nfrom .utils import *\nfrom typing import List\n",
        );
        let imps = &ef.imports;
        assert_eq!(imps.len(), 10);

        assert_eq!(imps[0].module, "os");
        assert_eq!(imps[0].names, vec![("os".into(), "os".into())]);
        assert_eq!(imps[0].r#type, ImportType::Module);
        assert_eq!(imps[0].line, 1);

        assert_eq!(imps[1].module, "json.decoder");
        assert_eq!(imps[1].names, vec![("json".into(), "json".into())]);

        assert_eq!(imps[2].module, "a.b");
        assert_eq!(imps[2].names, vec![("c".into(), "a.b".into())]);

        // `import x, y.z as w` splits into two module imports
        assert_eq!(imps[3].module, "x");
        assert_eq!(imps[3].names, vec![("x".into(), "x".into())]);
        assert_eq!(imps[4].module, "y.z");
        assert_eq!(imps[4].names, vec![("w".into(), "y.z".into())]);

        let flask = &imps[5];
        assert_eq!(flask.module, "flask");
        assert_eq!(
            flask.names,
            vec![("Flask".into(), "Flask".into()), ("req".into(), "request".into())]
        );
        assert_eq!(flask.r#type, ImportType::Member);

        assert_eq!(imps[6].module, ".");
        assert_eq!(imps[6].names, vec![("local".into(), "local".into())]);

        assert_eq!(imps[7].module, ".models");
        assert_eq!(imps[7].names, vec![("User".into(), "User".into())]);

        // wildcard: no bound names
        assert_eq!(imps[8].module, ".utils");
        assert!(imps[8].names.is_empty());
        assert_eq!(imps[8].r#type, ImportType::Member);

        assert_eq!(imps[9].module, "typing");
        assert_eq!(imps[9].names, vec![("List".into(), "List".into())]);
    }

    #[test]
    fn calls_and_receivers() {
        let ef = extract(
            "import client\n\ndef top():\n    client.execute(\"SELECT 1\")\n    return helper()\n\ndef helper():\n    return 1\n\nx = factory()\n\nclass Svc:\n    def run(self):\n        self.do(1)\n        return done()\n\n    def do(self, x):\n        return x\n",
        );
        let calls = &ef.calls;
        assert_eq!(calls.len(), 5);
        // document order
        assert_eq!(calls[0].caller.as_deref(), Some("top"));
        assert_eq!(calls[0].callee, "client.execute");
        assert!(calls[0].known_receiver);
        assert_eq!(calls[0].line, 4);

        assert_eq!(calls[1].caller.as_deref(), Some("top"));
        assert_eq!(calls[1].callee, "helper");
        assert!(calls[1].known_receiver);

        // module-level call: no caller
        assert_eq!(calls[2].caller, None);
        assert_eq!(calls[2].callee, "factory");

        assert_eq!(calls[3].caller.as_deref(), Some("Svc.run"));
        assert_eq!(calls[3].callee, "self.do");
        assert!(calls[3].known_receiver);
        assert_eq!(calls[3].line, 14);

        assert_eq!(calls[4].caller.as_deref(), Some("Svc.run"));
        assert_eq!(calls[4].callee, "done");
    }

    #[test]
    fn call_columns_are_callee_token_byte_columns() {
        let ef = extract(
            "def f(a, b):\n    return a.m() + b.m()  # m is documented in m.md\n",
        );
        assert_eq!(ef.calls.len(), 2);
        assert_eq!(ef.calls[0].callee, "a.m");
        assert_eq!(ef.calls[0].column, Some(13));
        assert_eq!(ef.calls[1].callee, "b.m");
        assert_eq!(ef.calls[1].column, Some(21));

        // Non-ASCII prefix: the recorded column is a UTF-8 byte offset and
        // converts to a different UTF-16 code-unit offset for LSP.
        let unicode = extract("def g(a):\n    café = 1; a.m()\n");
        let call = unicode.calls.iter().find(|c| c.callee == "a.m").unwrap();
        assert_eq!(call.column, Some(17));
        let line = "    café = 1; a.m()";
        assert_eq!(crate::callsite::utf16_column(line, 17), 16);
    }

    #[test]
    fn calls_unknown_receiver() {
        let ef = extract(
            "def f():\n    dct[\"k\"]()\n    \"abc\".join(\"x\")\n    obj.method()\n    (factory)(1)\n",
        );
        let calls = &ef.calls;
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0].callee, "dct[\"k\"]");
        assert!(!calls[0].known_receiver);
        assert_eq!(calls[1].callee, "\"abc\".join");
        assert!(!calls[1].known_receiver);
        assert_eq!(calls[2].callee, "obj.method");
        assert!(calls[2].known_receiver);
        assert_eq!(calls[3].callee, "(factory)");
        assert!(calls[3].known_receiver);
    }

    #[test]
    fn cfg_evidence_lexical_order_blocks_await() {
        let ef = extract(
            "import asyncio\n\n\
             def process(payload):\n\
             \x20   try:\n\
             \x20       valid = validate(payload)\n\
             \x20       if valid:\n\
             \x20           save(payload)\n\
             \x20       else:\n\
             \x20           reject(payload)\n\
             \x20   finally:\n\
             \x20       cleanup()\n\
             \x20   second_try(payload)\n\
             \x20   third_try(payload)\n\
             \nasync def persist():\n\
             \x20   await tick()\n\
             \x20   await asyncio.sleep(0)\n",
        );
        let calls = &ef.calls;
        // validate, save, reject, cleanup, second_try, third_try, tick, sleep
        assert_eq!(calls.len(), 8, "{calls:?}");

        // per-function lexical counter in source order
        let orders: Vec<u32> = calls.iter().map(|c| c.lexical_order).collect();
        assert_eq!(orders, vec![0, 1, 2, 3, 4, 5, 0, 1], "{orders:?}");

        let by_callee = |name: &str| -> &Call {
            calls.iter().find(|c| c.callee == name).unwrap_or_else(|| panic!("call {name}"))
        };

        // control blocks: try body -> try, if -> if, else -> else; finally
        // and straight-line calls are NOT branch evidence.
        let validate = by_callee("validate");
        assert!(validate.conditional);
        assert_eq!(validate.control_block.as_deref(), Some("try"));
        assert!(validate.inside_try);
        assert!(!validate.inside_loop);

        let save = by_callee("save");
        assert_eq!(save.control_block.as_deref(), Some("if"));
        let reject = by_callee("reject");
        assert_eq!(reject.control_block.as_deref(), Some("else"));

        let cleanup = by_callee("cleanup");
        assert!(!cleanup.conditional, "finally body is guaranteed, not a branch");
        assert_eq!(cleanup.control_block, None);
        assert!(cleanup.inside_try, "finally still belongs to the try construct");

        // straight-line calls after the try/finally: no block, sequential.
        let second = by_callee("second_try");
        assert!(!second.conditional);
        assert_eq!(second.control_block, None);

        // awaited: `await` ancestors flag the call; lexical order resets per
        // function.
        let tick = by_callee("tick");
        assert!(tick.awaited);
        assert_eq!(tick.lexical_order, 0);
        let sleep = by_callee("asyncio.sleep");
        assert!(sleep.awaited);
        assert_eq!(sleep.lexical_order, 1);

        // returns_value: assigned result used, bare statements discarded.
        assert!(validate.returns_value, "valid = validate(...) uses the result");
        assert!(!save.returns_value, "bare statement discards the result");
        assert!(!sleep.returns_value, "bare `await asyncio.sleep(0)` discards the result");
    }

    #[test]
    fn cfg_evidence_loops_and_nesting() {
        let ef = extract(
            "def scan(items):\n    for item in items:\n        if item.ok:\n            probe(item)\n        else:\n            drop(item)\n    while running:\n        poll()\n",
        );
        let calls = &ef.calls;
        let probe = calls.iter().find(|c| c.callee == "probe").unwrap();
        assert_eq!(probe.control_block.as_deref(), Some("if"));
        assert!(probe.inside_loop, "if nested inside for is still in a loop");
        assert!(probe.conditional);
        let drop = calls.iter().find(|c| c.callee == "drop").unwrap();
        assert_eq!(drop.control_block.as_deref(), Some("else"));
        assert!(drop.inside_loop);
        let poll = calls.iter().find(|c| c.callee == "poll").unwrap();
        assert_eq!(poll.control_block.as_deref(), Some("while"));
        assert!(poll.inside_loop);
        assert_eq!(poll.lexical_order, 2, "for/if/else/while sites: 0,1,2");
    }

    #[test]
    fn routes_decorators() {
        let ef = extract(
            "from flask import Flask\n\napp = Flask(__name__)\n\n@app.get(\"/ping\")\ndef ping():\n    return \"pong\"\n\n@app.post(\"/items\")\ndef create():\n    pass\n\n@blueprint.route(\"/p\", methods=[\"GET\", \"POST\"])\ndef page():\n    pass\n\n@app.route(\"/x\")\ndef x():\n    pass\n\n@router.put(\"/y\")\ndef y():\n    pass\n",
        );
        let routes = &ef.routes;
        assert_eq!(routes.len(), 6);
        assert_eq!(routes[0].method, "GET");
        assert_eq!(routes[0].path, "/ping");
        assert_eq!(routes[0].handler.as_deref(), Some("ping"));
        assert_eq!(routes[0].framework, "http");
        assert_eq!(routes[0].line, 5);

        assert_eq!(routes[1].method, "POST");
        assert_eq!(routes[1].path, "/items");
        assert_eq!(routes[1].handler.as_deref(), Some("create"));

        // methods= kwarg expands to one route per verb
        assert_eq!(routes[2].method, "GET");
        assert_eq!(routes[2].path, "/p");
        assert_eq!(routes[2].handler.as_deref(), Some("page"));
        assert_eq!(routes[3].method, "POST");
        assert_eq!(routes[3].path, "/p");
        assert_eq!(routes[3].handler.as_deref(), Some("page"));
        assert_eq!(routes[3].line, 13);

        // .route without methods= defaults to GET
        assert_eq!(routes[4].method, "GET");
        assert_eq!(routes[4].path, "/x");

        assert_eq!(routes[5].method, "PUT");
        assert_eq!(routes[5].path, "/y");
        assert_eq!(routes[5].handler.as_deref(), Some("y"));
    }

    // #17: `@mock.patch(...)` / `@patch(...)` test doubles share the `patch`
    // verb with HTTP PATCH. They must not emit routes even when the file
    // also imports a web framework (their test-method handlers became
    // dangling `handles` subjects in mac_messages_mcp).
    #[test]
    // trace:v1 id=test.scc.extract.python.mock-patch-no-route verifies=REQ-SI-503JSBGP exercises=impl.scc.extract.python
    fn mock_patch_decorators_emit_no_routes() {
        let ef = extract(
            "from unittest import mock\nfrom unittest.mock import patch\n\nclass TestMessages:\n    @mock.patch(\"subprocess.Popen\")\n    def test_run_ok(self):\n        pass\n\n    @patch(\"mac_messages_mcp.messages.query_messages_db\")\n    def test_query(self):\n        pass\n",
        );
        assert!(
            ef.routes.is_empty(),
            "mock.patch must not become a route: {:?}",
            ef.routes
        );
        // same doubles, but the file also imports flask: the receiver check
        // still refuses them (a bare/framework-gated test is not enough).
        let efw = extract(
            "from flask import Flask\nfrom unittest import mock\napp = Flask(__name__)\n\nclass TestMessages:\n    @mock.patch(\"subprocess.Popen\")\n    def test_run_ok(self):\n        pass\n",
        );
        assert!(
            efw.routes.is_empty(),
            "mock.patch beside flask import must not route: {:?}",
            efw.routes
        );
        // and a real flask route in the same file shape still emits
        let ef2 = extract(
            "from flask import Flask\napp = Flask(__name__)\n\n@app.patch(\"/items\")\ndef update():\n    pass\n",
        );
        assert_eq!(ef2.routes.len(), 1);
        assert_eq!(ef2.routes[0].method, "PATCH");
        assert_eq!(ef2.routes[0].handler.as_deref(), Some("update"));
    }

    #[test]
    fn tests_detection() {
        let ef = extract(
            "import unittest\n\ndef test_add():\n    pass\n\nasync def test_async():\n    pass\n\nclass TestCalculator(unittest.TestCase):\n    def test_add(self):\n        pass\n\nclass MyTests:\n    def test_x(self):\n        pass\n\nclass NotATest:\n    def helper(self):\n        pass\n\ndef normal():\n    pass\n",
        );
        let tests = &ef.tests;
        assert_eq!(tests.len(), 4);
        assert_eq!(tests[0].name, "test_add");
        assert_eq!(tests[0].symbol.as_deref(), Some("test_add"));
        assert_eq!(tests[0].kind, TestKind::Unit);
        assert_eq!(tests[0].line, 3);

        assert_eq!(tests[1].name, "test_async");

        assert_eq!(tests[2].name, "TestCalculator");
        assert_eq!(tests[2].symbol.as_deref(), Some("TestCalculator"));

        assert_eq!(tests[3].name, "MyTests");
        assert_eq!(tests[3].kind, TestKind::Unit);
    }

    #[test]
    fn store_refs_sql_and_clients() {
        let ef = extract(
            "def worker(db, conn, redis, r, producer, consumer, collection, cursor, session, mongo):\n    db.execute(\"INSERT INTO users (name) VALUES (?)\", (\"x\",))\n    conn.execute(\"SELECT * FROM orders WHERE id = 1\")\n    cursor.executemany(\"UPDATE accounts SET bal = 0\")\n    session.execute(\"CREATE TABLE logs (id int)\")\n    db.execute(\"DROP TABLE old_events\")\n    redis.get(\"user:1\")\n    r.set(\"k\", \"v\")\n    producer.send(\"events\", {\"a\": 1})\n    consumer.subscribe(\"orders\")\n    collection.find({\"x\": 1})\n    mongo.db.users.count({\"active\": True})\n    db.commit()\n",
        );
        let refs = &ef.store_refs;
        assert_eq!(refs.len(), 12);
        let caller = Some("worker".to_string());

        assert_eq!(refs[0].store, "db");
        assert_eq!(refs[0].technology.as_deref(), Some("sql"));
        assert_eq!(refs[0].op, StoreOp::Write);
        assert_eq!(refs[0].target.as_deref(), Some("users"));
        assert_eq!(refs[0].caller, caller);

        assert_eq!(refs[1].store, "conn");
        assert_eq!(refs[1].op, StoreOp::Query);
        assert_eq!(refs[1].target.as_deref(), Some("orders"));

        assert_eq!(refs[2].store, "cursor");
        assert_eq!(refs[2].op, StoreOp::Write);
        assert_eq!(refs[2].target.as_deref(), Some("accounts"));

        assert_eq!(refs[3].store, "session");
        assert_eq!(refs[3].op, StoreOp::Migrate);
        assert_eq!(refs[3].target.as_deref(), Some("logs"));

        assert_eq!(refs[4].store, "db");
        assert_eq!(refs[4].op, StoreOp::Migrate);
        assert_eq!(refs[4].target.as_deref(), Some("old_events"));

        assert_eq!(refs[5].store, "redis");
        assert_eq!(refs[5].technology.as_deref(), Some("redis"));
        assert_eq!(refs[5].op, StoreOp::Read);
        assert_eq!(refs[5].target.as_deref(), Some("user:1"));

        assert_eq!(refs[6].store, "r");
        assert_eq!(refs[6].technology.as_deref(), Some("redis"));
        assert_eq!(refs[6].op, StoreOp::Write);
        assert_eq!(refs[6].target.as_deref(), Some("k"));

        assert_eq!(refs[7].store, "producer");
        assert_eq!(refs[7].technology.as_deref(), Some("kafka"));
        assert_eq!(refs[7].op, StoreOp::Publish);
        assert_eq!(refs[7].target.as_deref(), Some("events"));

        assert_eq!(refs[8].store, "consumer");
        assert_eq!(refs[8].technology.as_deref(), Some("kafka"));
        assert_eq!(refs[8].op, StoreOp::Subscribe);
        assert_eq!(refs[8].target.as_deref(), Some("orders"));

        assert_eq!(refs[9].store, "collection");
        assert_eq!(refs[9].technology.as_deref(), Some("mongodb"));
        assert_eq!(refs[9].op, StoreOp::Query);
        assert_eq!(refs[9].target, None);

        // member chain: root.mid.op -> target = mid
        assert_eq!(refs[10].store, "mongo");
        assert_eq!(refs[10].technology.as_deref(), Some("mongodb"));
        assert_eq!(refs[10].op, StoreOp::Read);
        assert_eq!(refs[10].target.as_deref(), Some("users"));

        assert_eq!(refs[11].store, "db");
        assert_eq!(refs[11].op, StoreOp::Write);
        assert_eq!(refs[11].target, None);
    }

    #[test]
    fn store_refs_not_flagged_for_unknown_receivers() {
        let ef = extract(
            "def f(client, http):\n    http.get(\"/x\")\n    client.fetch_data()\n    other.execute(\"INSERT INTO nope\")\n    client.get(\"foo\")\n",
        );
        // client.get IS flagged (client is in the receiver list) but
        // fetch_data / http.get / other.execute are not.
        let refs = &ef.store_refs;
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].store, "client");
        assert_eq!(refs[0].op, StoreOp::Read);
    }

    #[test]
    fn store_refs_detect_renamed_bindings_and_connection_targets() {
        let ef = extract(
            "import httpx\nimport sqlite3\n\ndef fetch(url):\n    api = httpx.Client()\n    api.get(url)\n    handle = sqlite3.connect('x.db')\n    handle.execute('SELECT * FROM users')\n",
        );
        let refs = &ef.store_refs;
        assert_eq!(refs.len(), 2, "refs: {refs:?}");
        let get = refs.iter().find(|r| r.store == "api").expect("api.get");
        assert_eq!(get.op, StoreOp::Read);
        let get_key = ref_key(&ef, get);
        assert!(get_key.contains("httpx.Client"), "key: {get_key}");
        assert!(get_key.ends_with(":api"), "slot keeps receiver distinct: {get_key}");
        let exec = refs.iter().find(|r| r.store == "handle").expect("handle.execute");
        assert_eq!(exec.technology.as_deref(), Some("sql"));
        let exec_key = ref_key(&ef, exec);
        assert!(exec_key.contains("sqlite3.connect"), "key: {exec_key}");
        assert!(!exec_key.contains("x.db"), "raw connection string must not persist: {exec_key}");
    }

    #[test]
    fn store_refs_scope_locals_but_share_connection_strings() {
        let extract_path = |path: &str, src: &str| {
            PythonExtractor::default().extract(&SourceFile::new(path, src))
        };
        let body = "import httpx\n\ndef fetch(url):\n    client = httpx.Client()\n    client.get(url)\n";
        let billing = extract_path("billing/service.py", body);
        let shipping = extract_path("shipping/service.py", body);
        assert_eq!(billing.store_refs.len(), 1);
        assert_eq!(shipping.store_refs.len(), 1);
        assert_ne!(
            ref_key(&billing, &billing.store_refs[0]),
            ref_key(&shipping, &shipping.store_refs[0]),
            "unrelated service-local clients must not share a store id"
        );
        let c1 = extract(
            "import sqlite3\n\ndef f():\n    conn = sqlite3.connect('app.db')\n    conn.execute('SELECT 1')\n",
        );
        let c2 = extract(
            "import sqlite3\n\ndef g():\n    handle = sqlite3.connect('app.db')\n    handle.execute('SELECT 1')\n",
        );
        let expected_db = format!("python:sqlite3.connect:value:{}", opaque_target("app.db"));
        assert_eq!(ref_key(&c1, &c1.store_refs[0]), expected_db);
        assert_eq!(ref_key(&c2, &c2.store_refs[0]), expected_db);
        assert_eq!(ref_key(&c1, &c1.store_refs[0]), ref_key(&c2, &c2.store_refs[0]));
        let module_client = extract(
            "import httpx\nclient = httpx.Client()\n\ndef fetch(url):\n    api = client\n    api.get(url)\n",
        );
        assert_eq!(module_client.store_refs.len(), 1);
        assert_eq!(
            ref_key(&module_client, &module_client.store_refs[0]),
            "python:test.py:module:httpx.Client:client"
        );
    }

    #[test]
    fn store_refs_import_aliases_env_and_connection_variables() {
        let ef = extract(
            "import sqlite3 as sqldb\nfrom sqlite3 import connect as open_db\nimport os\n\nDB_PATH = os.getenv('DB_PATH')\nDSN = 'app.db'\n\ndef save():\n    conn = open_db(DB_PATH)\n    conn.execute('SELECT 1')\n    h = sqldb.connect(DSN)\n    h.execute('SELECT 1')\n",
        );
        assert_eq!(ef.store_refs.len(), 2, "refs: {:?}", ef.store_refs);
        let conn = ef.store_refs.iter().find(|r| r.store == "conn").expect("conn");
        assert_eq!(ref_key(&ef, conn), "python:sqlite3.connect:env:DB_PATH");
        assert_eq!(conn.technology.as_deref(), Some("sql"));
        let h = ef.store_refs.iter().find(|r| r.store == "h").expect("h");
        assert_eq!(
            ref_key(&ef, h),
            format!("python:sqlite3.connect:value:{}", opaque_target("app.db"))
        );
        assert_eq!(h.technology.as_deref(), Some("sql"));
    }

    #[test]
    fn store_refs_follow_factory_return_binding() {
        let ef = extract(
            "import sqlite3\n\ndef get_conn():\n    return sqlite3.connect('app.db')\n\ndef save():\n    conn = get_conn()\n    conn.execute('SELECT 1')\n",
        );
        assert_eq!(ef.store_refs.len(), 1, "refs: {:?}", ef.store_refs);
        assert_eq!(ef.store_refs[0].store, "conn");
        assert_eq!(
            ref_key(&ef, &ef.store_refs[0]),
            format!("python:sqlite3.connect:value:{}", opaque_target("app.db"))
        );
    }

    #[test]
    fn store_refs_typed_injected_params_and_class_fields() {
        let ef = extract(
            "import httpx\nfrom sqlite3 import Connection\n\nclass Service:\n    def __init__(self):\n        self.client = httpx.Client()\n\n    def fetch(self, conn: Connection):\n        self.client.get('/x')\n        conn.execute('SELECT 1')\n",
        );
        let refs = &ef.store_refs;
        assert_eq!(refs.len(), 2, "refs: {refs:?}");
        let client = refs.iter().find(|r| r.store == "client").expect("self.client");
        let client_key = ref_key(&ef, client);
        assert!(client_key.contains("httpx.Client"), "key: {client_key}");
        let conn = refs.iter().find(|r| r.store == "conn").expect("conn");
        assert_eq!(conn.technology.as_deref(), Some("sql"));
        let conn_key = ref_key(&ef, conn);
        assert!(conn_key.contains("sqlite3.Connection"), "key: {conn_key}");
    }

    #[test]
    // trace:v1 id=test.scc.extract.python.store-bindings verifies=REQ-SI-503JSBGP exercises=impl.scc.extract.python
    fn store_refs_hash_credentials_and_isolate_memory_and_config_targets() {
        let cred = extract(
            "import sqlite3\n\ndef f():\n    conn = sqlite3.connect('postgres://user:secret@db/app')\n    conn.execute('SELECT 1')\n",
        );
        let key = ref_key(&cred, &cred.store_refs[0]);
        assert!(!key.contains("secret") && !key.contains("user") && !key.contains("postgres://"), "{key}");
        let same_a = extract(
            "import sqlite3\n\ndef f():\n    conn = sqlite3.connect('app.db')\n    conn.execute('SELECT 1')\n",
        );
        let same_b = extract(
            "import sqlite3\n\ndef g():\n    handle = sqlite3.connect('app.db')\n    handle.execute('SELECT 1')\n",
        );
        assert_eq!(
            ref_key(&same_a, &same_a.store_refs[0]),
            ref_key(&same_b, &same_b.store_refs[0])
        );
        let mem = extract(
            "import sqlite3\n\ndef f():\n    a = sqlite3.connect(':memory:')\n    a.execute('SELECT 1')\n\ndef g():\n    b = sqlite3.connect(':memory:')\n    b.execute('SELECT 1')\n",
        );
        assert_eq!(mem.store_refs.len(), 2, "{:?}", mem.store_refs);
        assert_ne!(
            ref_key(&mem, &mem.store_refs[0]),
            ref_key(&mem, &mem.store_refs[1])
        );
        let r0 = extract(
            "import redis\n\ndef f():\n    c = redis.Redis(host='cache', port=6379, db=0)\n    c.get('k')\n",
        );
        let r1 = extract(
            "import redis\n\ndef f():\n    c = redis.Redis(host='cache', port=6379, db=1)\n    c.get('k')\n",
        );
        let r0b = extract(
            "import redis\n\ndef g():\n    c = redis.Redis(host='cache', port=6379, db=0)\n    c.get('k')\n",
        );
        assert_ne!(
            ref_key(&r0, &r0.store_refs[0]),
            ref_key(&r1, &r1.store_refs[0]),
            "connection configuration must distinguish stores"
        );
        assert_eq!(
            ref_key(&r0, &r0.store_refs[0]),
            ref_key(&r0b, &r0b.store_refs[0])
        );
    }

    #[test]
    fn store_refs_factory_params_bound_methods_aliases_and_later_defs() {
        let ef = extract(
            "import sqlite3\n\ndef get_conn(path):\n    return sqlite3.connect(path)\n\ndef a():\n    conn = get_conn('a.db')\n    conn.execute('SELECT 1')\n\ndef b():\n    conn = get_conn('b.db')\n    conn.execute('SELECT 1')\n",
        );
        assert_eq!(ef.store_refs.len(), 2, "{:?}", ef.store_refs);
        let ka = ef
            .store_refs
            .iter()
            .find(|r| r.caller.as_deref() == Some("a"))
            .map(|r| ref_key(&ef, r))
            .unwrap();
        let kb = ef
            .store_refs
            .iter()
            .find(|r| r.caller.as_deref() == Some("b"))
            .map(|r| ref_key(&ef, r))
            .unwrap();
        assert!(ka.contains("sqlite3.connect") && kb.contains("sqlite3.connect"), "{ka} / {kb}");
        assert_ne!(ka, kb, "different factory args must not merge");

        let bm = extract(
            "import sqlite3\n\nclass Service:\n    def get_conn(self, p):\n        return sqlite3.connect(p)\n\n    def save(self):\n        conn = self.get_conn('app.db')\n        conn.execute('SELECT 1')\n",
        );
        assert_eq!(bm.store_refs.len(), 1, "{:?}", bm.store_refs);
        assert_eq!(
            ref_key(&bm, &bm.store_refs[0]),
            format!("python:sqlite3.connect:value:{}", opaque_target("app.db"))
        );

        let alias = extract(
            "import sqlite3\nopen_conn = sqlite3.connect\n\ndef f():\n    handle = open_conn('app.db')\n    handle.execute('SELECT 1')\n",
        );
        assert_eq!(alias.store_refs.len(), 1, "{:?}", alias.store_refs);
        assert_eq!(
            ref_key(&alias, &alias.store_refs[0]),
            format!("python:sqlite3.connect:value:{}", opaque_target("app.db"))
        );

        let later = extract(
            "import httpx\n\ndef fetch():\n    api.get('/x')\n\napi = httpx.Client()\n",
        );
        assert_eq!(later.store_refs.len(), 1, "{:?}", later.store_refs);
        assert!(ref_key(&later, &later.store_refs[0]).contains("httpx.Client"));

        let later_factory = extract(
            "import sqlite3\n\ndef save():\n    conn = get_conn('app.db')\n    conn.execute('SELECT 1')\n\ndef get_conn(path):\n    return sqlite3.connect(path)\n",
        );
        assert_eq!(later_factory.store_refs.len(), 1, "{:?}", later_factory.store_refs);
        assert_eq!(
            ref_key(&later_factory, &later_factory.store_refs[0]),
            format!("python:sqlite3.connect:value:{}", opaque_target("app.db"))
        );
    }

    #[test]
    fn store_refs_capture_env_alias_reassign_early_fields_and_same_scope_slots() {
        let capture = extract(
            "import httpx\ndef outer():\n    client = httpx.Client()\n    def inner():\n        client.get('/x')\n    inner()\n",
        );
        assert_eq!(capture.store_refs.len(), 1, "{:?}", capture.store_refs);
        assert!(ref_key(&capture, &capture.store_refs[0]).contains("httpx.Client"));

        let env_alias = extract(
            "import sqlite3\nfrom os import getenv as env_get\n\ndef f():\n    conn = sqlite3.connect(env_get('DB_URL'))\n    conn.execute('SELECT 1')\n",
        );
        assert_eq!(env_alias.store_refs.len(), 1, "{:?}", env_alias.store_refs);
        assert_eq!(
            ref_key(&env_alias, &env_alias.store_refs[0]),
            "python:sqlite3.connect:env:DB_URL"
        );

        let reassign = extract(
            "import httpx\n\ndef f():\n    client = httpx.Client()\n    client.get('/ok')\n    client = object()\n    client.get('/stale')\n",
        );
        assert_eq!(reassign.store_refs.len(), 1, "stale binding emitted: {:?}", reassign.store_refs);
        assert_eq!(reassign.store_refs[0].line, 5);

        let early_field = extract(
            "import httpx\nclass Service:\n    def fetch(self):\n        self.client.get('/x')\n\n    def __init__(self):\n        self.client = httpx.Client()\n",
        );
        assert_eq!(early_field.store_refs.len(), 1, "{:?}", early_field.store_refs);
        assert!(ref_key(&early_field, &early_field.store_refs[0]).contains("httpx.Client"));

        let same_scope = extract(
            "import httpx\n\ndef f():\n    a = httpx.Client()\n    b = httpx.Client()\n    a.get('/a')\n    b.get('/b')\n",
        );
        assert_eq!(same_scope.store_refs.len(), 2, "{:?}", same_scope.store_refs);
        assert_ne!(
            ref_key(&same_scope, &same_scope.store_refs[0]),
            ref_key(&same_scope, &same_scope.store_refs[1]),
            "distinct same-scope receivers must not merge"
        );

        let module_shared = extract(
            "import httpx\nclient = httpx.Client()\n\ndef f():\n    client.get('/x')\n\ndef g():\n    client.get('/y')\n",
        );
        assert_eq!(module_shared.store_refs.len(), 2);
        assert_eq!(
            ref_key(&module_shared, &module_shared.store_refs[0]),
            ref_key(&module_shared, &module_shared.store_refs[1])
        );
    }

    #[test]
    fn retry_decorators() {
        let ef = extract(
            "@retry\ndef a():\n    pass\n\n@tenacity.retry(wait=1)\ndef b():\n    pass\n\n@backoff.on_exception(backoff.expo)\ndef c():\n    pass\n\n@other\ndef d():\n    pass\n",
        );
        let retries = &ef.retries;
        assert_eq!(retries.len(), 3);
        assert_eq!(retries[0].symbol, "a");
        assert_eq!(retries[0].policy, "retry");
        assert_eq!(retries[0].line, 1);
        assert_eq!(retries[1].symbol, "b");
        assert_eq!(retries[1].policy, "tenacity.retry(wait=1)");
        assert_eq!(retries[2].symbol, "c");
        assert_eq!(retries[2].policy, "backoff.on_exception(backoff.expo)");
    }

    #[test]
    fn entrypoint_main_guard() {
        let ef = extract(
            "def main():\n    pass\n\nif __name__ == \"__main__\":\n    main()\n",
        );
        let eps = &ef.entrypoints;
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].symbol, "main");
        assert_eq!(eps[0].kind, "main-guard");
        assert_eq!(eps[0].line, 4);
    }

    #[test]
    fn cli_subcommands_argparse() {
        let ef = extract(
            "import argparse\n\n\ndef build_parser():\n    parser = argparse.ArgumentParser(prog=\"app\")\n    sub = parser.add_subparsers(dest=\"command\")\n    serve = sub.add_parser(\"serve\")\n    serve.add_argument(\"--port\", type=int)\n    serve.add_argument(\"--paging\", action=\"store_true\")\n    deploy = sub.add_parser(\"deploy\")\n    deploy.add_argument(\"--env\", choices=[\"dev\", \"prod\"])\n    parser.add_argument(\"--verbose\")\n    return parser\n",
        );
        let eps = &ef.entrypoints;
        assert_eq!(eps.len(), 2, "eps: {eps:?}");
        assert_eq!(eps[0].symbol, "serve");
        assert_eq!(eps[0].kind, "cli-subcommand");
        assert_eq!(eps[0].line, 7);
        assert_eq!(eps[1].symbol, "deploy");
        assert_eq!(eps[1].kind, "cli-subcommand");
        // flags attach to the parser-owning function, sorted + deduped
        let flags = ef.cli_flags.get("build_parser").expect("flags on build_parser");
        assert_eq!(flags, &["--env", "--paging", "--port", "--verbose"]);
    }

    #[test]
    fn cli_subcommands_click() {
        let ef = extract(
            "import click\n\n\n@click.group()\ndef cli():\n    pass\n\n\n@cli.command()\n@click.option(\"--paging\", is_flag=True)\n@click.option(\"-p\", \"--port\", default=8080)\ndef serve(paging, port):\n    pass\n\n\n@cli.command()\ndef deploy():\n    pass\n",
        );
        let eps = &ef.entrypoints;
        assert_eq!(eps.len(), 3, "eps: {eps:?}");
        assert_eq!(eps[0].symbol, "cli");
        assert_eq!(eps[0].kind, "cli-subcommand");
        assert_eq!(eps[1].symbol, "serve");
        assert_eq!(eps[2].symbol, "deploy");
        // options land on the decorated function, deduped; byte order puts
        // `--...` before `-p`
        let flags = ef.cli_flags.get("serve").expect("flags on serve");
        assert_eq!(flags, &["--paging", "--port", "-p"]);
        assert!(!ef.cli_flags.contains_key("deploy"));
    }

    #[test]
    fn store_refs_prisma_sqlalchemy_ops() {
        let ef = extract(
            "def q(session, client):\n    session.add(user)\n    session.commit()\n    session.query(User).all()\n    client.user.create({\"name\": \"x\"})\n    client.post.findMany({})\n    client.post.createMany([{\"a\": 1}])\n",
        );
        let refs = &ef.store_refs;
        assert_eq!(refs.len(), 6, "refs: {refs:?}");
        assert_eq!(refs[0].store, "session");
        assert_eq!(refs[0].op, StoreOp::Write);
        assert_eq!(refs[1].store, "session");
        assert_eq!(refs[1].op, StoreOp::Write);
        assert_eq!(refs[2].store, "session");
        assert_eq!(refs[2].op, StoreOp::Query);
        assert_eq!(refs[2].target, None);
        assert_eq!(refs[3].store, "client");
        assert_eq!(refs[3].op, StoreOp::Write);
        assert_eq!(refs[3].target.as_deref(), Some("user"));
        assert_eq!(refs[4].store, "client");
        assert_eq!(refs[4].op, StoreOp::Query);
        assert_eq!(refs[4].target.as_deref(), Some("post"));
        assert_eq!(refs[5].store, "client");
        assert_eq!(refs[5].op, StoreOp::Write);
        assert_eq!(refs[5].target.as_deref(), Some("post"));
    }

    #[test]
    fn docstrings_first_paragraph() {
        let ef = extract(
            "def f():\n    \"\"\"Sum two.\n\n    More here.\n    \"\"\"\n    return 1\n\nclass A:\n    \"\"\"Class doc.\"\"\"\n    pass\n\ndef g():\n    x = 1\n    return x\n\ndef h():\n    'single line'\n    pass\n",
        );
        let f = find_symbol(&ef, "f");
        assert_eq!(f.docstring.as_deref(), Some("Sum two."));
        let a = find_symbol(&ef, "A");
        assert_eq!(a.docstring.as_deref(), Some("Class doc."));
        let g = find_symbol(&ef, "g");
        assert_eq!(g.docstring, None);
        let h = find_symbol(&ef, "h");
        assert_eq!(h.docstring.as_deref(), Some("single line"));
    }

    #[test]
    fn malformed_input_does_not_panic() {
        let cases = [
            "def broken(:",
            "def broken(:\n    return",
            "\u{0}\u{1}\u{2}\u{ff}\u{fe}",
            "class :\n def ",
            "@\n@@@\n@",
            "import",
            "from import",
            "def xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx(\n",
            "x = ((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((\n",
        ];
        for c in cases {
            let _ = extract(c);
        }
    }

    #[test]
    fn deterministic_output() {
        let src = "import os\n\ndef add(a, b):\n    return a + b\n\n@app.get(\"/x\")\ndef x():\n    pass\n\nif __name__ == \"__main__\":\n    add(1, 2)\n";
        let a = extract(src);
        let b = extract(src);
        let ja = serde_json::to_string(&a).unwrap();
        let jb = serde_json::to_string(&b).unwrap();
        assert_eq!(ja, jb);
    }

    // -------------------------------------------------------------------
    // Wave 9 semantic facts
    // -------------------------------------------------------------------

    fn facts_of<'a>(ef: &'a ExtractedFile, want: &SemanticFact) -> Vec<&'a SemanticFact> {
        ef.facts.iter().filter(|f| *f == want).collect()
    }

    #[test]
    fn facts_public_exports() {
        let ef = extract(
            "from fastapi import FastAPI\n\n__all__ = [\"create_app\", \"ping\", \"Item\", \"external\"]\n\ndef create_app():\n    pass\n\ndef ping():\n    pass\n\nclass Item:\n    pass\n\ndef _private():\n    pass\n",
        );
        let exports: Vec<&SemanticFact> = ef
            .facts
            .iter()
            .filter(|f| matches!(f, SemanticFact::PublicExport { .. }))
            .collect();
        // defs create_app/ping/Item + __all__-only "external" (create_app,
        // ping, Item dedup with the def facts)
        assert_eq!(exports.len(), 4, "exports: {exports:?}");
        assert_eq!(
            facts_of(&ef, &SemanticFact::PublicExport { symbol: "create_app".into(), kind: "function".into() }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::PublicExport { symbol: "ping".into(), kind: "function".into() }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::PublicExport { symbol: "Item".into(), kind: "class".into() }).len(),
            1
        );
        // __all__ entry with no matching symbol resolves to module kind
        assert_eq!(
            facts_of(&ef, &SemanticFact::PublicExport { symbol: "external".into(), kind: "module".into() }).len(),
            1
        );
        // private defs are not public exports
        assert!(!ef
            .facts
            .iter()
            .any(|f| matches!(f, SemanticFact::PublicExport { symbol, .. } if symbol == "_private")));
        // facts are sorted by (symbol, kind)
        let keys: Vec<String> = exports.iter().map(|f| match f {
            SemanticFact::PublicExport { symbol, kind } => format!("{symbol}:{kind}"),
            _ => unreachable!(),
        }).collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted);
    }

    #[test]
    fn facts_annotations_framework_gated() {
        // route decorator without a fastapi/flask import → no annotation
        let ef = extract("@app.get(\"/x\")\ndef x():\n    pass\n\n@staticmethod\ndef y():\n    pass\n");
        assert_eq!(
            facts_of(&ef, &SemanticFact::Annotation { name: "staticmethod".into(), target: "y".into() }).len(),
            1
        );
        assert!(!ef
            .facts
            .iter()
            .any(|f| matches!(f, SemanticFact::Annotation { name, .. } if name == "app.get")));

        // with fastapi import the route decorator IS annotated
        let ef2 = extract(
            "from fastapi import FastAPI\n\n@app.get(\"/x\")\ndef x():\n    pass\n\n@dataclass\nclass C:\n    pass\n",
        );
        assert_eq!(
            facts_of(&ef2, &SemanticFact::Annotation { name: "app.get".into(), target: "x".into() }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef2, &SemanticFact::Annotation { name: "dataclass".into(), target: "C".into() }).len(),
            1
        );

        // celery.task annotation needs a celery import
        let ef3 = extract("@celery.task\ndef send():\n    pass\n");
        assert!(!ef3
            .facts
            .iter()
            .any(|f| matches!(f, SemanticFact::Annotation { name, .. } if name == "celery.task")));
        let ef4 = extract("from celery import Celery\n\n@celery.task\ndef send():\n    pass\n");
        assert_eq!(
            facts_of(&ef4, &SemanticFact::Annotation { name: "celery.task".into(), target: "send".into() }).len(),
            1
        );
    }

    #[test]
    fn facts_fields() {
        let ef = extract(
            "class Cart:\n    capacity = 5\n    default_items = []\n\n    def __init__(self, owner):\n        self.owner = owner\n        self.items = []\n        self.tags = {}\n\nclass Item:\n    name: str\n    tags: list = field(default_factory=list)\n",
        );
        let fields: Vec<&SemanticFact> = ef
            .facts
            .iter()
            .filter(|f| matches!(f, SemanticFact::Field { .. }))
            .collect();
        assert_eq!(fields.len(), 7, "fields: {fields:?}");
        assert_eq!(
            facts_of(&ef, &SemanticFact::Field { owner: "Cart".into(), name: "capacity".into(), mutable: false }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::Field { owner: "Cart".into(), name: "default_items".into(), mutable: true }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::Field { owner: "Cart".into(), name: "owner".into(), mutable: false }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::Field { owner: "Cart".into(), name: "items".into(), mutable: true }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::Field { owner: "Cart".into(), name: "tags".into(), mutable: true }).len(),
            1
        );
        // dataclass-style call initializer counts as mutable
        assert_eq!(
            facts_of(&ef, &SemanticFact::Field { owner: "Item".into(), name: "tags".into(), mutable: true }).len(),
            1
        );
        // typed annotation without a value is still a declared field
        assert_eq!(
            facts_of(&ef, &SemanticFact::Field { owner: "Item".into(), name: "name".into(), mutable: false }).len(),
            1
        );
    }

    #[test]
    fn facts_registration_fastapi_flask_celery() {
        let ef = extract(
            "from fastapi import FastAPI, APIRouter\nfrom flask import Flask, Blueprint\n\nrouter = APIRouter()\n\nclass RequestLogger:\n    pass\n\ndef create_app():\n    app = FastAPI()\n    app.include_router(router)\n    app.add_middleware(RequestLogger)\n    app.add_exception_handler(ValueError, handler)\n    return app\n\ndef make_web():\n    bp = Blueprint(\"admin\", __name__)\n    web = Flask(__name__)\n    web.register_blueprint(bp)\n    return web\n",
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::Registration { owner: "create_app".into(), kind: "include_router".into(), target: "router".into() }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::Registration { owner: "create_app".into(), kind: "add_middleware".into(), target: "RequestLogger".into() }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::Registration { owner: "create_app".into(), kind: "add_exception_handler".into(), target: "ValueError".into() }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::Registration { owner: "make_web".into(), kind: "blueprint".into(), target: "admin".into() }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::Registration { owner: "make_web".into(), kind: "register_blueprint".into(), target: "bp".into() }).len(),
            1
        );

        // no framework import → framework registrations suppressed; the
        // module-level factory contract (`create_app`) still surfaces.
        let bare = extract("def create_app():\n    app.include_router(router)\n    return app\n");
        assert!(bare.facts.iter().all(|f| !matches!(
            f,
            SemanticFact::Registration { kind, .. } if kind != "factory"
        )));
        assert_eq!(
            facts_of(
                &bare,
                &SemanticFact::Registration {
                    owner: "create_app".into(),
                    kind: "factory".into(),
                    target: "create_app".into(),
                }
            )
            .len(),
            1
        );

        // celery task registration targets the decorated function
        let celery = extract("from celery import Celery\n\ncelery = Celery(\"facts\")\n\n@celery.task\ndef send_email(address):\n    return None\n");
        assert_eq!(
            facts_of(&celery, &SemanticFact::Registration { owner: "send_email".into(), kind: "task".into(), target: "send_email".into() }).len(),
            1
        );
    }

    #[test]
    fn facts_configuration() {
        let ef = extract(
            "import os\n\ndef boot():\n    port = os.getenv(\"PORT\", \"8080\")\n    url = os.environ[\"DATABASE_URL\"]\n    debug = settings.DEBUG\n    api = config.api_key\n    return port, url, debug, api\n",
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::Configuration { owner: "boot".into(), key: "PORT".into() }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::Configuration { owner: "boot".into(), key: "DATABASE_URL".into() }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::Configuration { owner: "boot".into(), key: "DEBUG".into() }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::Configuration { owner: "boot".into(), key: "api_key".into() }).len(),
            1
        );
        // app.config["KEY"] (flask) and django.conf.settings reads
        let ef2 = extract(
            "def make_web():\n    app.config[\"DEBUG\"] = True\n    return app\n\ndef setup():\n    from django.conf import settings\n    return settings.DATABASES\n",
        );
        assert_eq!(
            facts_of(&ef2, &SemanticFact::Configuration { owner: "make_web".into(), key: "DEBUG".into() }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef2, &SemanticFact::Configuration { owner: "setup".into(), key: "DATABASES".into() }).len(),
            1
        );
        // module-level reads have no owning symbol → skipped
        let ef3 = extract("import os\n\nURL = os.environ[\"URL\"]\n");
        assert!(ef3.facts.is_empty() || !ef3
            .facts
            .iter()
            .any(|f| matches!(f, SemanticFact::Configuration { .. })));
    }

    #[test]
    fn facts_callback() {
        let ef = extract(
            "from fastapi import FastAPI\nfrom flask import Flask\n\ndef create_app():\n    app = FastAPI()\n\n    @app.on_event(\"startup\")\n    def on_start():\n        pass\n\n    @app.on_event(\"shutdown\")\n    def on_stop():\n        pass\n\n    return app\n\ndef make_web():\n    web = Flask(__name__)\n\n    @web.before_request\n    def log_req():\n        pass\n\n    return web\n",
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::Callback { owner: "on_start".into(), callback: "startup".into() }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::Callback { owner: "on_stop".into(), callback: "shutdown".into() }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::Callback { owner: "log_req".into(), callback: "before_request".into() }).len(),
            1
        );
        // the hooks are annotated too, framework-gated
        assert_eq!(
            facts_of(&ef, &SemanticFact::Annotation { name: "app.on_event".into(), target: "on_start".into() }).len(),
            1
        );
        assert_eq!(
            facts_of(&ef, &SemanticFact::Annotation { name: "web.before_request".into(), target: "log_req".into() }).len(),
            1
        );
        // without the fastapi import, on_event yields no callback
        let bare = extract("@app.on_event(\"startup\")\ndef s():\n    pass\n");
        assert!(bare
            .facts
            .iter()
            .all(|f| !matches!(f, SemanticFact::Callback { .. })));
    }

    #[test]
    fn facts_sorted_and_deduplicated() {
        let src = "from fastapi import FastAPI\n\n@app.get(\"/x\")\ndef x():\n    pass\n\n@app.get(\"/x\")\ndef x2():\n    pass\n\nclass Cart:\n    items = []\n\n__all__ = [\"x\", \"x\", \"Cart\"]\n";
        let ef = extract(src);
        // stable across runs
        let again = extract(src);
        assert_eq!(
            serde_json::to_string(&ef).unwrap(),
            serde_json::to_string(&again).unwrap()
        );
        // no duplicate facts
        let mut seen = std::collections::BTreeSet::new();
        for f in &ef.facts {
            assert!(seen.insert(format!("{f:?}")), "duplicate fact: {f:?}");
        }
    }

    fn regs(ef: &ExtractedFile) -> Vec<(String, String, String)> {
        ef.facts
            .iter()
            .filter_map(|f| match f {
                SemanticFact::Registration { owner, kind, target } => {
                    Some((owner.clone(), kind.clone(), target.clone()))
                }
                _ => None,
            })
            .collect()
    }

    fn fields(ef: &ExtractedFile) -> Vec<(String, String, bool)> {
        ef.facts
            .iter()
            .filter_map(|f| match f {
                SemanticFact::Field { owner, name, mutable } => {
                    Some((owner.clone(), name.clone(), *mutable))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn facts_module_globals_are_state() {
        // Module-level assignments are mutable STATE owned by the module
        // symbol (file stem `test`), with `__all__` excluded.
        let ef = extract(
            "import logging\n\nDEFAULT_TIMEOUT = 30\nlogger = logging.getLogger(\"app\")\n__all__ = [\"DEFAULT_TIMEOUT\"]\n",
        );
        let fs = fields(&ef);
        assert!(
            fs.contains(&("test".into(), "DEFAULT_TIMEOUT".into(), true)),
            "module global missing: {fs:?}"
        );
        assert!(
            fs.contains(&("test".into(), "logger".into(), true)),
            "module global (call result) missing: {fs:?}"
        );
        assert!(
            !fs.iter().any(|(_, n, _)| n == "__all__"),
            "__all__ must not be state: {fs:?}"
        );
        // the module symbol owns the globals
        assert!(
            ef.symbols
                .iter()
                .any(|s| s.name == "test" && s.kind == SymbolKind::Module),
            "module symbol missing: {:?}",
            ef.symbols.iter().map(|s| s.name.as_str()).collect::<Vec<_>>()
        );
    }

    #[test]
    fn facts_fluent_builder_and_factories_python() {
        // requests-style: Session.with_timeout returns self → builder;
        // @classmethod from_config → factory; create_session → module
        // factory resolving its constructed class.
        let ef = extract(
            "class Session:\n    def __init__(self):\n        self._timeout = 30\n    def with_timeout(self, t):\n        self._timeout = t\n        return self\n    @classmethod\n    def from_config(cls, cfg):\n        return cls(cfg)\n\ndef create_session(cfg):\n    return Session(cfg)\n",
        );
        let rs = regs(&ef);
        assert!(
            rs.contains(&("Session".into(), "builder".into(), "Session".into())),
            "fluent builder missing: {rs:?}"
        );
        assert!(
            rs.contains(&("Session".into(), "factory".into(), "Session".into())),
            "classmethod factory missing: {rs:?}"
        );
        assert!(
            rs.contains(&("create_session".into(), "factory".into(), "Session".into())),
            "module factory must resolve its class: {rs:?}"
        );
    }

    // -------------------------------------------------------------------
    // Wave 11: schema contracts + invocation surfaces
    // -------------------------------------------------------------------

    fn schemas(ef: &ExtractedFile) -> Vec<(String, String, String)> {
        ef.facts
            .iter()
            .filter_map(|f| match f {
                SemanticFact::SchemaDefinition {   owner, name, .. }=> {
                    Some(("def".to_string(), owner.clone(), name.clone()))
                }
                SemanticFact::SchemaComposition {   owner, name: _, parent, .. }=> {
                    Some(("compose".to_string(), owner.clone(), parent.clone()))
                }
                SemanticFact::SchemaValidation {   owner, target, .. }=> {
                    Some(("validate".to_string(), owner.clone(), target.clone()))
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn wave11_pydantic_schema_definition_and_validation() {
        let ef = extract(
            "from pydantic import BaseModel, field_validator\n\nclass User(BaseModel):\n    name: str\n\n    @field_validator(\"name\")\n    def check_name(cls, v):\n        return v\n\nclass Admin(User):\n    pass\n\ndef create_user(data):\n    return User.model_validate(data)\n",
        );
        let sc = schemas(&ef);
        assert!(
            sc.contains(&("def".into(), "User".into(), "User".into())),
            "pydantic model must be a SchemaDefinition: {sc:?}"
        );
        assert!(
            sc.contains(&("def".into(), "Admin".into(), "Admin".into())),
            "derived pydantic model must be a SchemaDefinition: {sc:?}"
        );
        assert!(
            sc.contains(&("compose".into(), "Admin".into(), "User".into())),
            "local-model inheritance must be a SchemaComposition: {sc:?}"
        );
        assert!(
            sc.contains(&("validate".into(), "User.check_name".into(), "User".into())),
            "@field_validator must emit SchemaValidation: {sc:?}"
        );
        assert!(
            sc.contains(&("validate".into(), "create_user".into(), "User".into())),
            "model_validate call must emit SchemaValidation: {sc:?}"
        );
    }

    #[test]
    fn wave11_pydantic_requires_import() {
        // A BaseModel-named superclass without the pydantic import is not a
        // schema; `import pydantic` attribute form still counts.
        let ef = extract(
            "class User(BaseModel):\n    name: str\n",
        );
        assert!(
            !ef.facts
                .iter()
                .any(|f| matches!(f, SemanticFact::SchemaDefinition { .. })),
            "no pydantic import → no schema facts: {:?}",
            ef.facts
        );
        let ef2 = extract(
            "import pydantic\n\nclass User(pydantic.BaseModel):\n    name: str\n",
        );
        assert!(
            ef2.facts.iter().any(|f| matches!(
                f,
                SemanticFact::SchemaDefinition {   owner, name, .. }if owner == "User" && name == "User"
            )),
            "import pydantic attribute form must count: {:?}",
            ef2.facts
        );
    }

    #[test]
    fn wave11_dataclass_with_validator_is_schema() {
        let ef = extract(
            "from dataclasses import dataclass\n\n@dataclass\nclass Point:\n    x: int\n    y: int\n\n    def __post_init__(self):\n        if self.x < 0:\n            raise ValueError(\"x\")\n",
        );
        let sc = schemas(&ef);
        assert!(
            sc.contains(&("def".into(), "Point".into(), "Point".into())),
            "validated dataclass must be a SchemaDefinition: {sc:?}"
        );
        // a dataclass without the validation hook is not a schema
        let ef2 = extract(
            "from dataclasses import dataclass\n\n@dataclass\nclass Plain:\n    x: int\n",
        );
        assert!(
            !ef2
                .facts
                .iter()
                .any(|f| matches!(f, SemanticFact::SchemaDefinition { .. })),
            "plain dataclass must not be a schema: {:?}",
            ef2.facts
        );
    }

    #[test]
    fn wave11_queue_schedule_plugin_surfaces() {
        // aiokafka consumer → SUBSCRIBES store ref.
        let ef = extract(
            "import aiokafka\n\nasync def consume():\n    consumer = aiokafka.AIOKafkaConsumer(\"orders\")\n    await consumer.start()\n",
        );
        assert!(
            ef.store_refs.iter().any(|sr| {
                sr.op == StoreOp::Subscribe && sr.store == "kafka" && sr.target.as_deref() == Some("orders")
            }),
            "aiokafka consumer missing: {:?}",
            ef.store_refs
        );
        // pika basic_consume → SUBSCRIBES (import-gated).
        let ef2 = extract(
            "import pika\n\nchannel = pika.BlockingConnection(pika.ConnectionParameters(\"x\")).channel()\nchannel.basic_consume(queue=\"jobs\", on_message_callback=lambda c, m, p, b: None)\n",
        );
        assert!(
            ef2.store_refs.iter().any(|sr| {
                sr.op == StoreOp::Subscribe && sr.target.as_deref() == Some("jobs")
            }),
            "pika consumer missing: {:?}",
            ef2.store_refs
        );
        // apscheduler add_job → schedule entrypoint.
        let ef3 = extract(
            "from apscheduler.schedulers.background import BackgroundScheduler\n\nscheduler = BackgroundScheduler()\ndef sweep():\n    pass\nscheduler.add_job(sweep, \"cron\", hour=3)\n",
        );
        assert!(
            ef3.entrypoints
                .iter()
                .any(|e| e.kind == "schedule" && e.symbol == "sweep"),
            "apscheduler schedule entrypoint missing: {:?}",
            ef3.entrypoints
        );
        // setuptools entry_points → plugin registration.
        let ef4 = extract(
            "import setuptools\n\nsetuptools.setup(name=\"x\", entry_points={\"console_scripts\": [\"x=x.cli:main\"]})\n",
        );
        assert!(
            regs(&ef4).iter().any(|(_o, k, t)| k == "plugin" && t == "entry_points"),
            "setuptools plugin registration missing: {:?}",
            regs(&ef4)
        );
        // celery beat_schedule → schedule entrypoint on the module symbol.
        let ef5 = extract(
            "from celery import Celery\n\napp = Celery(\"x\")\napp.conf.beat_schedule = {\"every-minute\": {\"task\": \"t\", \"schedule\": 60.0}}\n",
        );
        assert!(
            ef5.entrypoints
                .iter()
                .any(|e| e.kind == "schedule" && e.symbol == "test"),
            "celery beat schedule entrypoint missing: {:?}",
            ef5.entrypoints
        );
        // a `@consumer` decorator marks a queue consumer.
        let ef6 = extract(
            "def consumer(fn):\n    return fn\n\n@consumer\ndef handle_event(event):\n    pass\n",
        );
        assert!(
            ef6.store_refs.iter().any(|sr| {
                sr.op == StoreOp::Subscribe
                    && sr.store == "queue"
                    && sr.caller.as_deref() == Some("handle_event")
            }),
            "@consumer decorator missing: {:?}",
            ef6.store_refs
        );
    }

    #[test]
    fn wave11_plain_files_emit_nothing() {
        // No framework imports, no decorators, no queue/schema/schedule
        // idioms → zero wave-11 facts.
        let ef = extract(
            "def add(a, b):\n    return a + b\n\nclass Calc:\n    def double(self, x):\n        return x * 2\n",
        );
        assert!(ef.store_refs.is_empty(), "no store refs: {:?}", ef.store_refs);
        assert!(ef.entrypoints.is_empty(), "no entrypoints: {:?}", ef.entrypoints);
        assert!(
            !ef.facts.iter().any(|f| matches!(
                f,
                SemanticFact::SchemaDefinition { .. }
                    | SemanticFact::SchemaComposition { .. }
                    | SemanticFact::SchemaValidation { .. }
                    | SemanticFact::ReactiveState { .. }
            )),
            "no schema/reactive facts: {:?}",
            ef.facts
        );
    }

    // trace:v1 id=test.scc.extract.python.decl-header verifies=REQ-SCC-IR exercises=impl.scc.extract.python
    #[test]
// trace:exempt reason=internal-detail
    fn decl_header_is_exact_source_span() {
        let ef = extract(
            r#"from typing import List, Optional


async def fetch_all(
    endpoint: str,
    limit: int = 20,
    retries: Optional[int] = None,
) -> List[dict]:
    return []


class QueryBuilder:
    def build(
        self,
        fields: List[str],
        where: Optional[str] = None,
        order_by: str = "id",
    ) -> "QueryBuilder":
        return self
"#,
        );
        let f = find_symbol(&ef, "fetch_all");
        assert_eq!(
            f.decl_header.as_deref(),
            Some(
                "async def fetch_all(\n\
                 \x20   endpoint: str,\n\
                 \x20   limit: int = 20,\n\
                 \x20   retries: Optional[int] = None,\n\
                 ) -> List[dict]"
            )
        );
        // The lossy signature collapses to one line and drops `async`.
        assert_eq!(
            f.signature.as_deref(),
            Some("def fetch_all(endpoint: str, limit: int = 20, retries: Optional[int] = None) -> List[dict]")
        );
        let m = find_symbol(&ef, "QueryBuilder.build");
        assert_eq!(
            m.decl_header.as_deref(),
            Some(
                "def build(\n\
                 \x20       self,\n\
                 \x20       fields: List[str],\n\
                 \x20       where: Optional[str] = None,\n\
                 \x20       order_by: str = \"id\",\n\
                 \x20   ) -> \"QueryBuilder\""
            )
        );
        let c = find_symbol(&ef, "QueryBuilder");
        assert_eq!(c.decl_header.as_deref(), Some("class QueryBuilder"));
    }

    #[test]
    // trace:v1 id=test.scc.extract.python.type-binds verifies=REQ-implement-phase-7-of-scc-x-ripwire-lessons-1-one-hop-type-narrowing exercises=impl.scc.resolve.type-narrow
    fn constructor_and_param_type_binds_are_captured() {
        let ef = extract(
            "class Order:\n    def process(self):\n        pass\n\nclass Invoice:\n    def process(self):\n        pass\n\ndef handle(x: Order):\n    y = Order()\n    y.process()\n    x.process()\n\ndef mixed():\n    z = Order()\n    z = Invoice()\n    z.process()\n",
        );
        assert!(
            ef.type_binds
                .iter()
                .any(|b| b.scope == "handle" && b.name == "x" && b.type_name == "Order"),
            "param bind missing: {:?}",
            ef.type_binds
        );
        assert!(
            ef.type_binds
                .iter()
                .any(|b| b.scope == "handle" && b.name == "y" && b.type_name == "Order"),
            "constructor bind missing: {:?}",
            ef.type_binds
        );
        let mixed: Vec<_> = ef
            .type_binds
            .iter()
            .filter(|b| b.scope == "mixed" && b.name == "z")
            .map(|b| b.type_name.as_str())
            .collect();
        assert!(mixed.contains(&"Order") && mixed.contains(&"Invoice"));
        assert!(
            !ef.type_binds
                .iter()
                .any(|b| b.type_name == "process" || b.name == "self"),
            "must not bind methods or self: {:?}",
            ef.type_binds
        );
    }

    #[test]
    // trace:v1 id=test.scc.extract.python.param-shadow verifies=REQ-implement-phase-21-of-scc-x-ripwire-lessons-absorb-rule-2c-class-name exercises=impl.scc.extract.python.param-shadow
    fn untyped_params_are_empty_shadow_binds() {
        let ef = extract(
            "class Order:\n    def process(self):\n        pass\n\ndef handle(Order, x: Order, y=1):\n    Order.process()\n    x.process()\n",
        );
        assert!(
            ef.type_binds.iter().any(|b| b.scope == "handle"
                && b.name == "Order"
                && b.type_name.is_empty()),
            "untyped param must shadow: {:?}",
            ef.type_binds
        );
        assert!(
            ef.type_binds
                .iter()
                .any(|b| b.scope == "handle" && b.name == "x" && b.type_name == "Order"),
            "typed param must still bind: {:?}",
            ef.type_binds
        );
        assert!(
            ef.type_binds.iter().any(|b| b.scope == "handle"
                && b.name == "y"
                && b.type_name.is_empty()),
            "default param must shadow: {:?}",
            ef.type_binds
        );
        assert!(
            !ef.type_binds.iter().any(|b| b.name == "self"),
            "must not shadow self: {:?}",
            ef.type_binds
        );
    }

    #[test]
    // trace:v1 id=test.scc.extract.python.ident-copy verifies=REQ-implement-phase-17-of-scc-x-ripwire-lessons-python-extract-time-ident exercises=impl.scc.extract.python.ident-copy
    fn identifier_rhs_copy_binds_from_unique_source() {
        let ef = extract(
            "class Order:\n    def process(self):\n        pass\n\nclass Invoice:\n    def process(self):\n        pass\n\ndef handle(x: Order):\n    y = x\n    y.process()\n\ndef mixed():\n    z = Order()\n    w = z\n    w = Invoice()\n    w.process()\n",
        );
        assert!(
            ef.type_binds
                .iter()
                .any(|b| b.scope == "handle" && b.name == "y" && b.type_name == "Order"),
            "ident copy bind missing: {:?}",
            ef.type_binds
        );
        let w: Vec<_> = ef
            .type_binds
            .iter()
            .filter(|b| b.scope == "mixed" && b.name == "w")
            .map(|b| b.type_name.as_str())
            .collect();
        assert!(
            w.contains(&"Order") && w.contains(&"Invoice"),
            "conflicting copy/ctor must tombstone fuel: {w:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.extract.python.fn-alias verifies=REQ-implement-phase-25-of-scc-x-ripwire-lessons-absorb-extract-time-funct exercises=impl.scc.extract.python.fn-alias
    fn function_alias_binds_from_ident_lambda_and_clobber() {
        let ef = extract(
            "def helper():\n    return 1\ndef other():\n    return 2\nclass Order:\n    def process(self):\n        pass\ndef run():\n    f = helper\n    f()\ndef mixed():\n    g = helper\n    g = other\n    g()\ndef lam():\n    h = lambda: 1\n    h()\ndef typed(x: Order):\n    y = x\n    y()\n",
        );
        assert!(
            ef.fn_binds
                .iter()
                .any(|b| b.scope == "run" && b.name == "f" && b.target == "helper"),
            "ident alias missing: {:?}",
            ef.fn_binds
        );
        let g: Vec<_> = ef
            .fn_binds
            .iter()
            .filter(|b| b.scope == "mixed" && b.name == "g")
            .map(|b| b.target.as_str())
            .collect();
        assert!(
            g.contains(&"helper") && g.contains(&"other"),
            "two function idents must tombstone fuel: {g:?}"
        );
        assert!(
            ef.fn_binds
                .iter()
                .any(|b| b.scope == "lam" && b.name == "h" && b.target.is_empty()),
            "lambda must tombstone: {:?}",
            ef.fn_binds
        );
        assert!(
            !ef.fn_binds
                .iter()
                .any(|b| b.scope == "typed" && b.name == "y"),
            "type-copy ident must not mint a fn bind: {:?}",
            ef.fn_binds
        );
    }

    #[test]
    // trace:v1 id=test.scc.extract.python.field-type verifies=REQ-implement-phase-8-of-scc-x-ripwire-lessons-one-hop-field-type-narrowi exercises=impl.scc.extract.python.field-type
    fn field_type_binds_from_init_annotation_and_param() {
        let ef = extract(
            "class Order:\n    def process(self):\n        pass\n\nclass Invoice:\n    def process(self):\n        pass\n\nclass Svc:\n    repo: Order\n    def __init__(self, other: Invoice):\n        self.owned = Order()\n        self.other = other\n    def run(self):\n        return self.owned.process()\n",
        );
        assert!(
            ef.type_binds
                .iter()
                .any(|b| b.scope == "Svc" && b.name == "repo" && b.type_name == "Order"),
            "class annotation bind missing: {:?}",
            ef.type_binds
        );
        assert!(
            ef.type_binds
                .iter()
                .any(|b| b.scope == "Svc" && b.name == "owned" && b.type_name == "Order"),
            "self.owned = Order() bind missing: {:?}",
            ef.type_binds
        );
        assert!(
            ef.type_binds
                .iter()
                .any(|b| b.scope == "Svc" && b.name == "other" && b.type_name == "Invoice"),
            "self.other = param bind missing: {:?}",
            ef.type_binds
        );
        let mixed = extract(
            "class Order:\n    def process(self):\n        pass\nclass Invoice:\n    def process(self):\n        pass\nclass Svc:\n    def __init__(self):\n        self.x = Order()\n        self.x = Invoice()\n",
        );
        let types: Vec<_> = mixed
            .type_binds
            .iter()
            .filter(|b| b.scope == "Svc" && b.name == "x")
            .map(|b| b.type_name.as_str())
            .collect();
        assert!(
            types.contains(&"Order") && types.contains(&"Invoice"),
            "tombstone fuel missing: {types:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.extract.python.class-bases verifies=REQ-implement-phase-22-of-scc-x-ripwire-lessons-absorb-rule-2c-cha-meth exercises=impl.scc.extract.python.class-bases
    fn class_bases_are_simple_idents() {
        let ef = extract(
            "class IERS:\n    def open(self):\n        pass\nclass IERS_B(IERS):\n    pass\nclass Mix(pkg.Base, Generic[T]):\n    pass\n",
        );
        assert!(
            ef.class_bases
                .iter()
                .any(|(c, b)| c == "IERS_B" && b == &["IERS"]),
            "IERS_B bases missing: {:?}",
            ef.class_bases
        );
        assert!(
            ef.class_bases.iter().any(|(c, b)| {
                c == "Mix" && b.contains(&"Base".to_string()) && b.contains(&"Generic".to_string())
            }),
            "dotted/generic bases must keep last ident: {:?}",
            ef.class_bases
        );
        assert!(
            !ef.class_bases.iter().any(|(c, _)| c == "IERS"),
            "class with no bases must be omitted: {:?}",
            ef.class_bases
        );
    }

    #[test]
    // trace:v1 id=test.scc.extract.python.issue65-prefixes-tuple-routes verifies=REQ-SCC-IR exercises=impl.scc.extract.python.process-decorator
    fn issue65_python_prefixes_tuple_all_and_submodule_routes() {
        let ef = extract(
            "from fastapi import FastAPI\napp = FastAPI()\n__all__ = (\"ping\", R\"pong\")\n\n@app.get(R\"/ping\")\ndef ping():\n    pass\n",
        );
        assert_eq!(
            ef.routes.len(),
            1,
            "raw-prefixed route path must be extracted: {:?}",
            ef.routes
        );
        assert_eq!(ef.routes[0].path, "/ping");
        assert!(
            ef.facts.iter().any(|f| matches!(
                f,
                SemanticFact::PublicExport { symbol, kind }
                    if symbol == "pong" && kind == "module"
            )),
            "tuple __all__ entries must export: {:?}",
            ef.facts
        );

        let sub = extract(
            "from .app import app\n\n@app.get(\"/sub\")\ndef sub():\n    pass\n",
        );
        assert_eq!(
            sub.routes.len(),
            1,
            "submodule route without direct framework import must be extracted: {:?}",
            sub.routes
        );
        assert_eq!(sub.routes[0].path, "/sub");
        assert_eq!(
            sub.routes[0].handler.as_deref(),
            Some("sub"),
        );

        let phantom = extract("@cache.get(\"/phantom\")\ndef phantom():\n    pass\n");
        assert!(
            phantom.routes.is_empty(),
            "non-router decorator must not create a route: {:?}",
            phantom.routes
        );
    }

    #[test]
    // trace:v1 id=test.scc.extract.python.issue65-uppercase-prefixes verifies=REQ-SCC-IR exercises=impl.scc.extract.python
    fn issue65_python_uppercase_string_prefixes() {
        assert_eq!(strip_quotes("R'raw'").as_deref(), Some("raw"));
        assert_eq!(strip_quotes("F\"fmt\"").as_deref(), Some("fmt"));
        assert_eq!(strip_quotes("B'bytes'").as_deref(), Some("bytes"));
        assert_eq!(strip_quotes("U'uni'").as_deref(), Some("uni"));
    }

    #[test]
    // trace:v1 id=test.scc.extract.python.issue65-sql-boundaries verifies=REQ-SCC-IR exercises=impl.scc.extract.python
    fn issue65_sql_keyword_word_boundaries() {
        let ef = extract(
            "def run(db):\n    db.execute(\"SELECT from_date FROM users\")\n    db.execute(\"WITH updated_rows AS (SELECT id FROM events) SELECT * FROM updated_rows\")\n",
        );
        let refs: Vec<_> = ef
            .store_refs
            .iter()
            .filter(|r| r.technology.as_deref() == Some("sql"))
            .collect();
        assert_eq!(refs.len(), 2, "refs: {:?}", ef.store_refs);
        assert_eq!(refs[0].op, StoreOp::Query);
        assert_eq!(
            refs[0].target.as_deref(),
            Some("users"),
            "from_date must not yield a phantom table"
        );
        assert_eq!(refs[1].op, StoreOp::Query, "updated_rows CTE is not an UPDATE");
        assert_eq!(
            refs[1].target.as_deref(),
            Some("events"),
            "CTE extraction must skip updated_rows"
        );
        assert!(find_ci("fromé", "from").is_none(), "Unicode identifier after keyword");
        assert!(find_ci("éfrom", "from").is_none(), "Unicode identifier before keyword");
    }
}
