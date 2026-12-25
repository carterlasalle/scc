//! Go language extractor (tree-sitter based).
//!
//! Pure, deterministic extraction: `(path, content) -> ExtractedFile`.
//! Syntax-level only; cross-file resolution happens in `resolve.rs`.
//! Mirrors `python.rs` structurally: document-order walk, defensive
//! unwraps_or everywhere — hostile input never panics.

use crate::facts;
use crate::model::{
    Call, Entrypoint, ExtractedFile, FnRhs, Import, ImportType, LanguageExtractor, SemanticFact,
    SourceFile, StoreOp, StoreRef, Symbol, SymbolKind, TypeBind,
};
use tree_sitter::{Node, Parser};
use std::collections::{BTreeMap, BTreeSet};
// trace:v1 id=impl.scc.extract.go work=WORK-SCC-004 satisfies=REQ-SCC-IR

/// Go extractor. Uses the tree-sitter-go grammar.
pub struct GoExtractor {
    language: tree_sitter::Language,
}

// trace:exempt reason=internal-detail
impl Default for GoExtractor {
    fn default() -> Self {
        GoExtractor {
            language: tree_sitter_go::LANGUAGE.into(),
        }
    }
}

// trace:exempt reason=internal-detail
impl LanguageExtractor for GoExtractor {
    fn language(&self) -> &'static str {
        "go"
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
        let mut ctx = Ctx {
            module_name: facts::module_stem(&file.path),
            path: file.path.clone(),
            ..Default::default()
        };
        // prepass: `var cmd = ...cobra.Command{Use: "x"}` bindings, used to
        // name `rootCmd.AddCommand(cmd)` subcommands.
        scan_cobra_commands(tree.root_node(), src, &mut ctx.command_uses);
        // prepass: router variable → framework receiver bindings
        // (`r := gin.Default()` → *gin.Engine, `api := r.Group("/api")` →
        // *gin.RouterGroup, `r := mux.NewRouter()` → *mux.Router).
        let mut router_scan = RouterScanner::default();
        scan_router_bindings(tree.root_node(), src, &mut router_scan);
        ctx.router_bindings = router_scan.bindings;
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
fn collapse(s: &str) -> String {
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

/// Strip Go string-literal quoting: `'x'`, `"x"`, or `` `x` `` (raw).
fn strip_quotes(raw: &str) -> Option<String> {
    let s = raw.trim();
    let bytes = s.as_bytes();
    if bytes.len() < 2 {
        return None;
    }
    let q = bytes[0];
    if q != b'\'' && q != b'"' && q != b'`' {
        return None;
    }
    if bytes[bytes.len() - 1] != q {
        return None;
    }
    Some(s[1..s.len() - 1].to_string())
}

/// Value of a Go string-literal node (interpreted or raw).
fn string_literal_value(node: Node, src: &[u8]) -> Option<String> {
    match node.kind() {
        "interpreted_string_literal" | "raw_string_literal" => {
            strip_quotes(node_text(Some(node), src))
        }
        _ => None,
    }
}

/// First string-literal argument of a call.
fn first_string_arg(call: Node, src: &[u8]) -> Option<String> {
    let args = call.child_by_field_name("arguments")?;
    args_string_literals(args, src).into_iter().next()
}

/// String-literal arguments of a call, in argument order.
fn string_literal_args(call: Node, src: &[u8]) -> Vec<String> {
    let Some(args) = call.child_by_field_name("arguments") else {
        return Vec::new();
    };
    args_string_literals(args, src)
}

/// String-literal children of an `arguments` node, in order.
fn args_string_literals(args: Node, src: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = args.walk();
    for child in args.named_children(&mut cursor) {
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

/// Client variable roots that identify a store access. `sql` is
/// deliberately absent: `sql.Open(...)` is a package call, not a store ref.
const STORE_RECEIVERS: &[&str] = &[
    "db", "database", "conn", "client", "pool", "session", "engine", "redis", "r", "kafka",
    "producer", "consumer", "queue", "mongo", "collection", "s3", "bucket", "cache", "es",
    "elasticsearch", "supabase", "firestore", "dynamodb", "table",
];

/// Roots for which a string literal argument names the target (key/topic).
const STRING_TARGET_ROOTS: &[&str] = &[
    "redis", "r", "kafka", "producer", "consumer", "broker", "queue",
];

fn classify_op(name: &str) -> Option<StoreOp> {
    match name {
        "Exec" | "Query" | "QueryRow" => Some(StoreOp::Query), // refined by SQL sniff
        "Insert" | "Update" | "Delete" | "Create" | "Set" | "Save" | "Add" | "Remove" | "Upsert"
        | "Commit" => Some(StoreOp::Write),
        "Get" | "Fetch" | "Read" | "Find" | "Count" | "Scan" => Some(StoreOp::Read),
        "Publish" | "Send" | "Produce" => Some(StoreOp::Publish),
        "Subscribe" | "Consume" => Some(StoreOp::Subscribe),
        _ => None,
    }
}

fn technology_for(root: &str) -> Option<String> {
    match root {
        "redis" | "r" => Some("redis".to_string()),
        "kafka" | "producer" | "consumer" | "broker" => Some("kafka".to_string()),
        "mongo" | "collection" => Some("mongodb".to_string()),
        "s3" | "bucket" => Some("s3".to_string()),
        "session" | "engine" | "conn" | "pool" | "db" | "database" => Some("sql".to_string()),
        "supabase" => Some("postgres".to_string()),
        "es" | "elasticsearch" => Some("elasticsearch".to_string()),
        "firestore" => Some("firestore".to_string()),
        "dynamodb" => Some("dynamodb".to_string()),
        _ => None,
    }
}

/// CFG evidence for a call site: `(conditional, control_block, inside_loop)`,
/// walking ancestors up to the nearest function boundary. Go has no
/// try/catch; control blocks are if/else/for/switch/select. The nearest
/// block wins; loop nesting accumulates (a call inside `if` within a `for`
/// is still `inside_loop`).
fn call_cfg(node: tree_sitter::Node) -> (bool, Option<&'static str>, bool) {
    let mut cur = node.parent();
    let mut inside_loop = false;
    let mut block: Option<&'static str> = None;
    while let Some(anc) = cur {
        match anc.kind() {
            "function_declaration" | "method_declaration" | "func_literal"
            | "source_file" => break,
            "if_statement" => {
                block.get_or_insert("if");
            }
            "else_clause" => {
                block.get_or_insert("else");
            }
            "for_statement" => {
                inside_loop = true;
                block.get_or_insert("for");
            }
            "switch_statement" | "type_switch_statement" => {
                block.get_or_insert("switch");
            }
            "select_statement" => {
                block.get_or_insert("select");
            }
            _ => {}
        }
        cur = anc.parent();
    }
    (block.is_some(), block, inside_loop)
}

/// True when the call is spawned: it sits inside a `go` statement (go-stmt),
/// which fires the goroutine asynchronously — the flow edge is Async.
fn call_is_awaited(node: tree_sitter::Node) -> bool {
    let mut cur = node.parent();
    while let Some(anc) = cur {
        match anc.kind() {
            "function_declaration" | "method_declaration" | "func_literal"
            | "source_file" => return false,
            "go_statement" => return true,
            _ => cur = anc.parent(),
        }
    }
    false
}

/// True when the call's result is consumed (assigned/returned/compared/
/// passed) rather than discarded as a bare expression statement.
fn call_returns_value(node: tree_sitter::Node) -> bool {
    let mut cur = node.parent();
    while let Some(anc) = cur {
        match anc.kind() {
            "function_declaration" | "method_declaration" | "func_literal"
            | "source_file" | "expression_statement" => return false,
            "parenthesized_expression" => cur = anc.parent(),
            _ => return true,
        }
    }
    false
}

// ---------------------------------------------------------------------------
// Extraction context
// ---------------------------------------------------------------------------

/// Enclosing symbol names; the last entry is the current caller.
#[derive(Default)]
// trace:exempt reason=internal-detail
struct Ctx {
    symbols: Vec<Symbol>,
    imports: Vec<Import>,
    calls: Vec<Call>,
    store_refs: Vec<StoreRef>,
    entrypoints: Vec<Entrypoint>,
    scopes: Vec<String>,
    /// `var name = ...cobra.Command{Use: "x"}` map (prepass).
    command_uses: BTreeMap<String, String>,
    /// Router variable → framework receiver type + group path prefix
    /// (prepass), e.g. `r := gin.Default()` → `engine`, `api := r.Group(
    /// "/api")` → `routergroup` with prefix `/api`.
    router_bindings: BTreeMap<String, GinBinding>,
    /// Wave 9 semantic facts (exports, fields, registrations, callbacks).
    facts: Vec<SemanticFact>,
    /// CLI flags per owning symbol (cobra `Flags().StringP(...)`),
    /// `--` prefixed, sorted + deduped.
    cli_flags: BTreeMap<String, BTreeSet<String>>,
    /// Subcommand names already emitted as entrypoints.
    seen_subcommands: BTreeSet<String>,
    /// Module-symbol name (file stem) owning package-level STATE facts.
    module_name: String,
    /// Per-caller call-site counter (source order) — CFG lexical evidence.
    call_seq: BTreeMap<Option<String>, u32>,
    /// Repo-relative source path for stable field-binding keys.
    path: String,
    /// Store binding keys keyed by StoreRef fingerprint.
    store_keys: std::collections::BTreeMap<String, String>,
    /// Struct-field and method-receiver type binds. Extract-time only.
    type_binds: Vec<TypeBind>,
    /// Function-alias binds (`f := helper`). Extract-time only.
    fn_binds: Vec<crate::model::FnBind>,
}

// trace:exempt reason=internal-detail
impl Ctx {
    fn caller(&self) -> Option<String> {
        self.scopes.last().cloned()
    }
    /// Local name of the gin import (`gin` / `github.com/gin-gonic/gin` or
    /// any module ending in `/gin`), honoring aliases.
    fn gin_local(&self) -> Option<&str> {
        self.imports
            .iter()
            .find(|i| is_gin_module(&i.module))
            .and_then(|i| i.names.first())
            .map(|(n, _)| n.as_str())
    }
    /// Local name of the gorilla mux import, honoring aliases.
    fn mux_local(&self) -> Option<&str> {
        self.imports
            .iter()
            .find(|i| i.module == "github.com/gorilla/mux")
            .and_then(|i| i.names.first())
            .map(|(n, _)| n.as_str())
    }
    /// Local name of the `net/http` import, honoring aliases.
    fn http_local(&self) -> Option<&str> {
        self.imports
            .iter()
            .find(|i| i.module == "net/http")
            .and_then(|i| i.names.first())
            .map(|(n, _)| n.as_str())
    }
// trace:exempt reason=internal-detail
    fn into_extracted(self) -> ExtractedFile {
        let cli_flags = self
            .cli_flags
            .into_iter()
            .map(|(k, v)| (k, v.into_iter().collect()))
            .collect();
        // Contract subclass evidence (Contract ontology): serializer/
        // deserializer pairs around a type. A type with both the
        // `encoding/json` interface pair `MarshalJSON` + `UnmarshalJSON` is
        // a Serialization contract; the surface is the pair string.
        // Deterministic: types sorted, method names from symbols.
        let mut ser_pairs: BTreeMap<String, String> = BTreeMap::new();
        {
            let mut type_methods: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
            for s in &self.symbols {
                if s.kind == SymbolKind::Method {
                    if let Some(parent) = &s.parent {
                        let plain = s.name.rsplit_once('.').map(|(_, n)| n).unwrap_or(&s.name);
                        type_methods
                            .entry(parent.clone())
                            .or_default()
                            .insert(plain.to_string());
                    }
                }
            }
            for (ty, members) in type_methods {
                if members.contains("MarshalJSON") && members.contains("UnmarshalJSON") {
                    ser_pairs.insert(ty, "MarshalJSON/UnmarshalJSON".to_string());
                }
            }
        }
        // deterministic fact order: (owning symbol, family, detail)
        let mut facts = self.facts;
        for (ty, pair) in ser_pairs {
            facts.push(SemanticFact::Registration {
                owner: ty,
                kind: "serialization".to_string(),
                target: pair,
            });
        }
        facts.sort_by_key(fact_sort_key);
        // Package-level `var` bindings are STATE facts owned by the module
        // symbol (file stem). Ensure it exists unless a real same-named
        // symbol is declared in this file (Field facts then attach to it —
        // same file, same component attribution, no id clash).
        let module_owned = facts
            .iter()
            .any(|f| matches!(f, SemanticFact::Field { owner, .. } if owner == &self.module_name));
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
        ExtractedFile {
            symbols,
            imports: self.imports,
            calls: self.calls,
            store_refs: self.store_refs,
            store_keys: self.store_keys,
            entrypoints: self.entrypoints,
            cli_flags,
            facts,
            type_binds: self.type_binds,
            fn_binds: crate::model::normalize_fn_binds(self.fn_binds),
            ..ExtractedFile::default()
        }
    }

    // trace:exempt reason=internal-detail
    fn push_type_bind(&mut self, name: String, type_name: String, line: u32) {
        self.push_type_bind_in(self.caller().unwrap_or_default(), name, type_name, line);
    }

    // trace:exempt reason=internal-detail
    fn push_type_bind_in(&mut self, scope: String, name: String, type_name: String, line: u32) {
        if name.is_empty() || type_name.is_empty() {
            return;
        }
        if name == "_" {
            return;
        }
        self.type_binds.push(TypeBind {
            scope,
            name,
            type_name,
            line,
        });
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

    /// Same-file type_spec already recorded — used to treat `Order(v)` as
    /// conversion fuel when tree-sitter parses it as a call.
    // trace:exempt reason=internal-detail
    fn has_type(&self, name: &str) -> bool {
        self.symbols
            .iter()
            .any(|s| s.kind == SymbolKind::Type && s.name == name)
    }
}

// ---------------------------------------------------------------------------
// Walker
// ---------------------------------------------------------------------------

// trace:exempt reason=internal-detail
impl GoExtractor {
    // trace:exempt reason=internal-detail
    fn walk(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        match node.kind() {
            "function_declaration" => self.walk_function(node, ctx, src),
            "method_declaration" => self.walk_method(node, ctx, src),
            "func_literal" => self.walk_func_literal(node, ctx, src),
            "type_declaration" => {
                self.walk_type_decl(node, ctx, src);
                self.walk_children(node, ctx, src);
            }
            "const_declaration" => {
                self.walk_value_decl(node, ctx, src, SymbolKind::Const);
                self.walk_children(node, ctx, src);
            }
            "var_declaration" => {
                self.walk_value_decl(node, ctx, src, SymbolKind::Const);
                self.walk_children(node, ctx, src);
            }
            "var_spec" => self.record_var_spec(node, ctx, src),
            "short_var_declaration" => self.record_short_var(node, ctx, src),
            "import_declaration" => self.record_import(node, ctx, src),
            "call_expression" => self.record_call(node, ctx, src),
            "assignment_statement" => self.record_field_assign(node, ctx, src),
            _ => self.walk_children(node, ctx, src),
        }
    }

    fn walk_children(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            self.walk(child, ctx, src);
        }
    }

// trace:v1 id=impl.scc.extract.go.func-literal-params work=WORK-SI-MMMJA4G6 satisfies=REQ-SCC-IR
    fn walk_func_literal(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        // Anonymous closures bind their params in their own scope so calls
        // like `c.JSON(...)` inside `func(c *Context)` resolve to the
        // parameter type instead of dropping.
        self.bind_params(node, ctx, src);
        self.walk_children(node, ctx, src);
    }

// trace:exempt reason=internal-detail
    fn walk_function(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let name = clean(node_text(node.child_by_field_name("name"), src));
        if name.is_empty() {
            self.walk_children(node, ctx, src);
            return;
        }
        let start_line = node.start_position().row as u32 + 1;
        let end_line = node.end_position().row as u32 + 1;
        let header = decl_header(node, src);
        ctx.symbols.push(Symbol {
            name: name.clone(),
            kind: SymbolKind::Function,
            signature: Some(signature(&name, node, src)),
            decl_header: header,
            start_line,
            end_line,
            exported: is_exported(&name),
            docstring: leading_doc(node, src),
            parent: None,
        });
        if name == "main" && ctx.scopes.is_empty() {
            ctx.entrypoints.push(Entrypoint {
                symbol: "main".to_string(),
                kind: "bin".to_string(),
                line: start_line,
            });
        }
        if is_exported(&name) {
            ctx.facts.push(SemanticFact::PublicExport {
                symbol: name.clone(),
                kind: "function".to_string(),
            });
        }
        // Package-level `New*` factory functions (zerolog `New(w) Logger`,
        // `NewConsoleWriter`...): the result type names what they construct.
        if ctx.scopes.is_empty() && facts::is_factory_name("go", &name) {
            let target = result_type_root(node, src).unwrap_or_else(|| name.clone());
            ctx.facts.push(SemanticFact::Registration {
                owner: name.clone(),
                kind: "factory".to_string(),
                target,
            });
        }
        ctx.scopes.push(name);
        self.bind_params(node, ctx, src);
        self.walk_children(node, ctx, src);
        ctx.scopes.pop();
    }

// trace:exempt reason=internal-detail
    fn walk_method(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let name = clean(node_text(node.child_by_field_name("name"), src));
        if name.is_empty() {
            self.walk_children(node, ctx, src);
            return;
        }
        let parent = receiver_type(node.child_by_field_name("receiver"), src);
        let sym_name = match &parent {
            Some(t) if !t.is_empty() => format!("{t}.{name}"),
            _ => name.clone(),
        };
        let start_line = node.start_position().row as u32 + 1;
        let end_line = node.end_position().row as u32 + 1;
        let header = decl_header(node, src);
        ctx.symbols.push(Symbol {
            name: sym_name.clone(),
            kind: SymbolKind::Method,
            signature: Some(signature(&name, node, src)),
            decl_header: header,
            start_line,
            end_line,
            exported: is_exported(&name),
            docstring: leading_doc(node, src),
            parent: parent.clone(),
        });
        if is_exported(&name) {
            ctx.facts.push(SemanticFact::PublicExport {
                symbol: sym_name.clone(),
                kind: "method".to_string(),
            });
        }
        // Fluent builder / compositional methods on a type: `.WithX()/
        // .SetX()/.AddX()` returning the receiver type, or `.AddX()` taking
        // the receiver type (cobra `Command.AddCommand(cmds ...*Command)`).
        let recv = parent.clone().unwrap_or_default();
        if !recv.is_empty() && facts::is_builder_chain_method(&name) {
            let chain_returns =
                result_type_root(node, src).as_deref() == Some(recv.as_str());
            let composes = name.starts_with("Add")
                && method_has_own_type_param(node, &recv, src);
            if chain_returns || composes {
                ctx.facts.push(SemanticFact::Registration {
                    owner: recv.clone(),
                    kind: "builder".to_string(),
                    target: recv,
                });
            }
        }
        ctx.scopes.push(sym_name);
        if let Some((rname, rty)) = receiver_name_and_type(node.child_by_field_name("receiver"), src)
        {
            ctx.push_type_bind(rname, rty, start_line);
        }
        self.bind_params(node, ctx, src);
        self.walk_children(node, ctx, src);
        ctx.scopes.pop();
    }

    /// `type_declaration` → one `type` symbol per `type_spec`.
// trace:exempt reason=internal-detail
    fn walk_type_decl(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let mut specs: Vec<Node> = Vec::new();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            match child.kind() {
                "type_spec" => specs.push(child),
                "type_spec_list" => {
                    let mut c2 = child.walk();
                    for s in child.named_children(&mut c2) {
                        if s.kind() == "type_spec" {
                            specs.push(s);
                        }
                    }
                }
                _ => {}
            }
        }
        for spec in specs {
            let name = clean(node_text(spec.child_by_field_name("name"), src));
            if name.is_empty() {
                continue;
            }
            let header = type_decl_header(node, spec, src);
            ctx.symbols.push(Symbol {
                name: name.clone(),
                kind: SymbolKind::Type,
                signature: None,
                decl_header: header,
                start_line: spec.start_position().row as u32 + 1,
                end_line: spec.end_position().row as u32 + 1,
                exported: is_exported(&name),
                docstring: leading_doc(spec, src),
                parent: None,
            });
            if is_exported(&name) {
                ctx.facts.push(SemanticFact::PublicExport {
                    symbol: name.clone(),
                    kind: "type".to_string(),
                });
            }
            // struct fields → Field facts (Go fields are always mutable)
            let ty = spec.child_by_field_name("type");
            if let Some(ty) = ty {
                if ty.kind() == "struct_type" {
                    // Wave 11: json/xml-tagged structs are schema contracts
                    // (encoding/json|xml or go-playground/validator imports
                    // gate emission).
                    let has_tags_fw = ctx.imports.iter().any(|i| {
                        i.module == "encoding/json"
                            || i.module == "encoding/xml"
                            || i.module.contains("go-playground/validator")
                    });
                    let mut has_json_tag = false;
                    let mut has_validate_tag = false;
                    let mut embedded: Option<String> = None;
                    let mut c3 = ty.walk();
                    for child in ty.named_children(&mut c3) {
                        if child.kind() != "field_declaration_list" {
                            continue;
                        }
                        let mut c4 = child.walk();
                        for fd in child.named_children(&mut c4) {
                            if fd.kind() != "field_declaration" {
                                continue;
                            }
                            let tag = node_text(fd.child_by_field_name("tag"), src);
                            if tag.contains("json:") || tag.contains("xml:") {
                                has_json_tag = true;
                            }
                            if tag.contains("validate:") {
                                has_validate_tag = true;
                            }
                            let mut field_names: Vec<String> = Vec::new();
                            let mut c5 = fd.walk();
                            for n in fd.children_by_field_name("name", &mut c5) {
                                let t = clean(node_text(Some(n), src));
                                if !t.is_empty() {
                                    field_names.push(t);
                                }
                            }
                            if field_names.is_empty() {
                                // embedded field: named by its type
                                if let Some(et) = fd.child_by_field_name("type") {
                                    if et.kind() == "type_identifier" {
                                        let t = clean(node_text(Some(et), src));
                                        if !t.is_empty() {
                                            field_names.push(t.clone());
                                            embedded.get_or_insert(t);
                                        }
                                    }
                                }
                            }
                            let field_ty = go_simple_type_name(fd.child_by_field_name("type"), src);
                            let fline = fd.start_position().row as u32 + 1;
                            for fname in field_names {
                                ctx.facts.push(SemanticFact::Field {
                                    owner: name.clone(),
                                    name: fname.clone(),
                                    mutable: true,
                                });
                                self.bind_field_type(
                                    ctx,
                                    name.clone(),
                                    fname,
                                    field_ty.clone(),
                                    fline,
                                );
                            }
                        }
                    }
                    if has_tags_fw && has_json_tag {
                        ctx.facts.push(SemanticFact::SchemaDefinition {  
                            owner: name.clone(),
                            name: name.clone(), expr: String::new() });
                        if let Some(parent) = embedded {
                            ctx.facts.push(SemanticFact::SchemaComposition {  
                                owner: name.clone(),
                                name: name.clone(),
                                parent, expr: String::new() });
                        }
                    }
                    if has_validate_tag {
                        ctx.facts.push(SemanticFact::SchemaValidation {  
                            owner: name.clone(),
                            target: name.clone(), expr: String::new() });
                    }
                }
            }
        }
    }

    /// Struct-scoped field type from the declared (pointer-stripped) type.
    // trace:v1 id=impl.scc.extract.go.field-type work=WORK-phase-10-of-scc-x-ripwire-lessons-go-one-hop-receiver-field-type-narrow satisfies=REQ-implement-phase-10-of-scc-x-ripwire-lessons-go-one-hop-receiver-field implements=PLAN-phase-10-of-scc-x-ripwire-lessons-go-one-hop-receiver-field-type-narrow
    fn bind_field_type(
        &self,
        ctx: &mut Ctx,
        owner: String,
        field: String,
        declared_ty: Option<String>,
        line: u32,
    ) {
        if let Some(ty) = declared_ty {
            ctx.push_type_bind_in(owner, field, ty, line);
        }
    }

    /// `s.owned = &Invoice{}` — class-scoped field bind from a one-hop
    /// assignment whose root is uniquely typed as the owner. A different
    /// type than the struct declaration tombstones at resolve time.
    // trace:v1 id=impl.scc.extract.go.field-assign work=WORK-phase-13-of-scc-x-ripwire-lessons-1-go-extract-time-receiver-field-as satisfies=REQ-implement-phase-13-of-scc-x-ripwire-lessons-1-go-extract-time-recei implements=PLAN-phase-13-of-scc-x-ripwire-lessons-1-go-extract-time-receiver-field-as
    fn record_field_assign(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let lefts = expr_nodes(node.child_by_field_name("left"));
        let rights = expr_nodes(node.child_by_field_name("right"));
        let line = node.start_position().row as u32 + 1;
        for (i, left) in lefts.iter().enumerate() {
            let rhs = rights.get(i).and_then(|n| go_rhs_type_name(*n, src, ctx));
            if let Some((root, field)) = one_hop_selector(*left, src) {
                if let Some(owner) = ctx.unique_local_type(&root) {
                    if let Some(ty) = rhs {
                        ctx.push_type_bind_in(owner, field, ty, line);
                    }
                }
            } else if left.kind() == "identifier" {
                let name = clean(node_text(Some(*left), src));
                if let Some(rhs) = rights.get(i).copied() {
                    go_record_fn_alias(ctx, name.clone(), rhs, src, line);
                }
                if let Some(ty) = rhs {
                    ctx.push_type_bind(name, ty, line);
                }
            }
        }
        self.walk_children(node, ctx, src);
    }

    /// `x := &Order{}` — caller-scoped local type bind (Ripwire Rule 2).
    // trace:v1 id=impl.scc.extract.go.local-type work=WORK-phase-15-of-scc-x-ripwire-lessons-go-and-rust-extract-time-local-and-pa satisfies=REQ-implement-phase-15-of-scc-x-ripwire-lessons-go-and-rust-extract-time implements=PLAN-phase-15-of-scc-x-ripwire-lessons-go-and-rust-extract-time-local-and-pa
    fn record_short_var(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let lefts = expr_nodes(node.child_by_field_name("left"));
        let rights = expr_nodes(node.child_by_field_name("right"));
        let line = node.start_position().row as u32 + 1;
        for (i, left) in lefts.iter().enumerate() {
            if left.kind() != "identifier" {
                continue;
            }
            let name = clean(node_text(Some(*left), src));
            if let Some(rhs) = rights.get(i).copied() {
                go_record_fn_alias(ctx, name.clone(), rhs, src, line);
            }
            if let Some(ty) = rights.get(i).and_then(|n| go_rhs_type_name(*n, src, ctx)) {
                ctx.push_type_bind(name, ty, line);
            }
        }
        self.walk_children(node, ctx, src);
    }

    /// `var x *Order` / `var x = &Order{}` — declared type and RHS both bind.
    // trace:exempt reason=internal-detail
    fn record_var_spec(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let mut names: Vec<String> = Vec::new();
        let mut nc = node.walk();
        for n in node.children_by_field_name("name", &mut nc) {
            let name = clean(node_text(Some(n), src));
            if !name.is_empty() {
                names.push(name);
            }
        }
        let declared = go_simple_type_name(node.child_by_field_name("type"), src);
        let rights = expr_nodes(node.child_by_field_name("value"));
        let line = node.start_position().row as u32 + 1;
        for (i, name) in names.into_iter().enumerate() {
            if let Some(rhs) = rights.get(i).copied() {
                go_record_fn_alias(ctx, name.clone(), rhs, src, line);
            }
            if let Some(ty) = declared.clone() {
                ctx.push_type_bind(name.clone(), ty, line);
            }
            if let Some(ty) = rights.get(i).and_then(|n| go_rhs_type_name(*n, src, ctx)) {
                ctx.push_type_bind(name, ty, line);
            }
        }
        self.walk_children(node, ctx, src);
    }

    /// Typed parameters (`func handle(x *Order)`) bind in the current callable.
    // trace:exempt reason=internal-detail
    fn bind_params(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let Some(params) = node.child_by_field_name("parameters") else {
            return;
        };
        let mut cursor = params.walk();
        for p in params.named_children(&mut cursor) {
            if p.kind() != "parameter_declaration" {
                continue;
            }
            let Some(ty) = go_simple_type_name(p.child_by_field_name("type"), src) else {
                continue;
            };
            let line = p.start_position().row as u32 + 1;
            let mut nc = p.walk();
            for n in p.children_by_field_name("name", &mut nc) {
                ctx.push_type_bind(clean(node_text(Some(n), src)), ty.clone(), line);
            }
        }
    }

    /// `const_declaration` / `var_declaration` → one symbol per spec.
// trace:exempt reason=internal-detail
    fn walk_value_decl(
        &self,
        node: Node,
        ctx: &mut Ctx,
        src: &[u8],
        kind: SymbolKind,
    ) {
        let mut specs: Vec<Node> = Vec::new();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            match child.kind() {
                "const_spec" | "var_spec" => specs.push(child),
                "const_spec_list" | "var_spec_list" => {
                    let mut c2 = child.walk();
                    for s in child.named_children(&mut c2) {
                        if matches!(s.kind(), "const_spec" | "var_spec") {
                            specs.push(s);
                        }
                    }
                }
                _ => {}
            }
        }
        for spec in specs {
            // `a, b = 1, 2` binds several names; collect them all.
            let mut names: Vec<String> = Vec::new();
            let mut c2 = spec.walk();
            for n in spec.children_by_field_name("name", &mut c2) {
                let t = clean(node_text(Some(n), src));
                if !t.is_empty() {
                    names.push(t);
                }
            }
            for name in names {
                // Package-level `var` bindings are mutable module state
                // (go `const` is compile-time immutable — not state).
                if node.kind() == "var_declaration"
                    && ctx.scopes.is_empty()
                    && !ctx.module_name.is_empty()
                {
                    ctx.facts.push(SemanticFact::Field {
                        owner: ctx.module_name.clone(),
                        name: name.clone(),
                        mutable: true,
                    });
                }
                ctx.symbols.push(Symbol {
                    name: name.clone(),
                    kind,
                    signature: None,
                    decl_header: None,
                    start_line: spec.start_position().row as u32 + 1,
                    end_line: spec.end_position().row as u32 + 1,
                    exported: is_exported(&name),
                    docstring: None,
                    parent: None,
                });
                if is_exported(&name) {
                    ctx.facts.push(SemanticFact::PublicExport {
                        symbol: name,
                        kind: "const".to_string(),
                    });
                }
            }
        }
    }

    fn record_import(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let line = node.start_position().row as u32 + 1;
        let mut specs: Vec<Node> = Vec::new();
        let mut cursor = node.walk();
        for child in node.named_children(&mut cursor) {
            match child.kind() {
                "import_spec" => specs.push(child),
                "import_spec_list" => {
                    let mut c2 = child.walk();
                    for s in child.named_children(&mut c2) {
                        if s.kind() == "import_spec" {
                            specs.push(s);
                        }
                    }
                }
                _ => {}
            }
        }
        for spec in specs {
            let path = spec
                .child_by_field_name("path")
                .and_then(|p| string_literal_value(p, src))
                .unwrap_or_default();
            if path.is_empty() {
                continue;
            }
            let alias = clean(node_text(spec.child_by_field_name("name"), src));
            // `.` (dot import) and `_` (blank import) bind nothing locally.
            if alias == "." || alias == "_" {
                continue;
            }
            let local = if alias.is_empty() {
                path.rsplit('/').next().unwrap_or("").to_string()
            } else {
                alias.clone()
            };
            if local.is_empty() || local == "_" {
                continue;
            }
            let names = if alias.is_empty() {
                vec![(local.clone(), local.clone())]
            } else {
                // like python `import a.b as c`: (local, module specifier)
                vec![(local.clone(), path.clone())]
            };
            ctx.imports.push(Import {
                module: path,
                names,
                line,
                r#type: ImportType::Module,
            });
        }
    }

    fn record_call(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        if let Some(fn_node) = node.child_by_field_name("function") {
            let callee = collapse(node_text(Some(fn_node), src));
            if !callee.is_empty() {
                let root = callee_root(fn_node);
                let known_receiver =
                    matches!(root.kind(), "identifier" | "type_identifier" | "field_identifier");
                let caller = ctx.caller();
                let lexical_order = {
                    let seq = ctx.call_seq.entry(caller.clone()).or_insert(0);
                    *seq += 1;
                    *seq - 1
                };
                let (conditional, control_block, inside_loop) = call_cfg(node);
                self.record_cli_surface(node, &callee, ctx, src);
                ctx.calls.push(
                    Call {
                        caller,
                        callee,
                        line: node.start_position().row as u32 + 1,
                        known_receiver,
                        conditional,
                        lexical_order,
                        control_block: control_block.map(str::to_string),
                        inside_loop,
                        inside_try: false,
                        awaited: call_is_awaited(node),
                        returns_value: call_returns_value(node),
                        ..Default::default()
                    }
                    .finish(),
                );
                self.record_store_ref(node, &fn_node, &root, ctx, src);
                self.record_framework_facts(node, ctx, src);
            }
        }
        self.walk_children(node, ctx, src);
    }

    /// cobra CLI surface: `rootCmd.AddCommand(serveCmd)` registers
    /// subcommand entrypoints (named via the prepass `Use` map or an inline
    /// `cobra.Command{Use: ...}` literal); `cmd.Flags().StringP("paging",
    /// ...)` contributes `--` flags to the enclosing function (the parser
    /// owner).
    fn record_cli_surface(&self, node: Node, callee: &str, ctx: &mut Ctx, src: &[u8]) {
        let line = node.start_position().row as u32 + 1;
        if callee.ends_with(".AddCommand") {
            let Some(args) = node.child_by_field_name("arguments") else {
                return;
            };
            let mut cursor = args.walk();
            for arg in args.named_children(&mut cursor) {
                let name = match arg.kind() {
                    "identifier" => ctx
                        .command_uses
                        .get(&clean(node_text(Some(arg), src)))
                        .cloned(),
                    // inline `&cobra.Command{Use: "serve"}` literal
                    _ => cobra_command_use(arg, src),
                };
                let Some(name) = name else { continue };
                if !ctx.seen_subcommands.insert(name.clone()) {
                    continue;
                }
                ctx.entrypoints.push(Entrypoint {
                    symbol: name,
                    kind: "cli-subcommand".to_string(),
                    line,
                });
            }
            return;
        }
        if !(callee.contains(".Flags().") || callee.contains(".PersistentFlags().")) {
            return;
        }
        let method = if callee.contains(".Flags().") {
            callee.rsplit(".Flags().").next().unwrap_or("")
        } else if callee.contains(".PersistentFlags().") {
            callee.rsplit(".PersistentFlags().").next().unwrap_or("")
        } else {
            return;
        };
        if !PFLAG_METHODS.contains(&method) {
            return;
        }
        let Some(caller) = ctx.caller() else {
            return;
        };
        let Some(name) = first_string_arg(node, src) else {
            return;
        };
        ctx.cli_flags
            .entry(caller)
            .or_default()
            .insert(format!("--{name}"));
    }

    fn record_store_ref(
        &self,
        node: Node,
        fn_node: &Node,
        root: &Node,
        ctx: &mut Ctx,
        src: &[u8],
    ) {
        if !matches!(root.kind(), "identifier" | "type_identifier") {
            return;
        }
        let mut segs: Vec<String> = Vec::new();
        attribute_segments(*fn_node, &mut segs, src);
        if segs.len() < 2 {
            return;
        }
        // `db.Exec(...)` (store = first segment) or receiver-field pattern
        // `s.db.Exec(...)` / `s.redis.Get(...)` (store = second segment).
        let start = if STORE_RECEIVERS.contains(&segs[0].as_str()) {
            0
        } else if segs.len() >= 3 && STORE_RECEIVERS.contains(&segs[1].as_str()) {
            1
        } else {
            return;
        };
        let store = segs[start].clone();
        let field_key = if start == 1 {
            let owner = ctx
                .caller()
                .and_then(|c| c.split_once('.').map(|(t, _)| t.to_string()))
                .unwrap_or_else(|| segs[0].clone());
            format!("go:{}:field:{}:{}", ctx.path, owner, store)
        } else {
            String::new()
        };
        let op_name = segs.last().unwrap().clone();
        let Some(op) = classify_op(&op_name) else {
            return;
        };
        let mut target = if segs.len() >= start + 3 {
            Some(segs[segs.len() - 2].clone())
        } else {
            None
        };
        // string-literal keys/topics for redis/kafka-ish roots
        if STRING_TARGET_ROOTS.contains(&store.as_str()) {
            if let Some(s) = first_string_arg(node, src) {
                target = Some(s);
            }
        }
        // SQL sniffing for Exec/Query-family ops overrides op + target
        let caller = ctx.caller();
        if matches!(op_name.as_str(), "Exec" | "Query" | "QueryRow") {
            if let Some(sql) = first_string_arg(node, src) {
                let (sniff_op, sniff_target) = sql_op_table(&sql);
                crate::model::push_store_ref(
                    &mut ctx.store_refs,
                    &mut ctx.store_keys,
                    StoreRef { caller: caller.clone(),
                    technology: technology_for(&store),
                    store,
                    op: sniff_op,
                    target: sniff_target,
                    line: node.start_position().row as u32 + 1, },
                    field_key,
                );
                return;
            }
        }
        crate::model::push_store_ref(
            &mut ctx.store_refs,
            &mut ctx.store_keys,
            StoreRef { caller,
            technology: technology_for(&store),
            store,
            op,
            target,
            line: node.start_position().row as u32 + 1, },
            field_key,
        );
    }

    /// Wave 9 framework facts. Framework verification rules:
    /// - gin routes/middleware need the gin import AND a receiver bound to
    ///   `*gin.Engine` / `*gin.RouterGroup` (from `gin.New()`/`gin.Default()`
    ///   / `Group(...)` chains or a gin-typed parameter);
    /// - gorilla `r.HandleFunc` needs the gorilla/mux import AND a receiver
    ///   bound to `*mux.Router`;
    /// - `http.HandleFunc` needs a `net/http` import whose local name heads
    ///   the call. Plain methods named `get()` are never routes.
    fn record_framework_facts(&self, node: Node, ctx: &mut Ctx, src: &[u8]) {
        let Some(fn_node) = node.child_by_field_name("function") else {
            return;
        };
        let mut segs: Vec<String> = Vec::new();
        attribute_segments(fn_node, &mut segs, src);
        if segs.len() < 2 {
            return;
        }
        let recv = segs[0].clone();
        let method = segs.last().unwrap().clone();
        let Some(owner) = ctx.caller() else {
            return;
        };

        // net/http: `http.HandleFunc("/path", handler)` → callback
        if method == "HandleFunc" && ctx.http_local() == Some(recv.as_str()) {
            if let Some(handler) = handler_arg(node, 2, src) {
                ctx.facts.push(SemanticFact::Callback {
                    owner,
                    callback: handler,
                });
            }
            return;
        }

        // Wave 11: nats/rabbit queue consumers (import-gated) → SUBSCRIBES.
        let has_nats = ctx
            .imports
            .iter()
            .any(|i| i.module == "github.com/nats-io/nats.go" || i.module.ends_with("/nats.go"));
        let has_rabbit = ctx.imports.iter().any(|i| {
            i.module == "github.com/rabbitmq/amqp091-go"
                || i.module == "github.com/streadway/amqp"
        });
        let nats_sub = has_nats && matches!(method.as_str(), "Subscribe" | "QueueSubscribe");
        if nats_sub || (has_rabbit && method == "Consume") {
            let store = if nats_sub { "nats" } else { "rabbitmq" };
            ctx.store_refs.push(StoreRef { caller: Some(owner.clone()),
            store: store.to_string(),
            technology: Some(store.to_string()),
            op: StoreOp::Subscribe,
            target: first_string_arg(node, src),
            line: node.start_position().row as u32 + 1, });
            return;
        }
        // Wave 11: robfig/cron + gocron schedule registrations → Schedule.
        let has_cron = ctx.imports.iter().any(|i| {
            i.module.starts_with("github.com/robfig/cron") || i.module.contains("go-co-op/gocron")
        });
        if has_cron && matches!(method.as_str(), "AddFunc" | "AddJob" | "AddFuncWithSeconds") {
            let symbol = positional_identifier(node, 2, src).unwrap_or_else(|| owner.clone());
            ctx.entrypoints.push(Entrypoint {
                symbol,
                kind: "schedule".to_string(),
                line: node.start_position().row as u32 + 1,
            });
            return;
        }
        if has_cron && method == "Do" {
            let symbol = positional_identifier(node, 1, src).unwrap_or_else(|| owner.clone());
            ctx.entrypoints.push(Entrypoint {
                symbol,
                kind: "schedule".to_string(),
                line: node.start_position().row as u32 + 1,
            });
            return;
        }
        // Wave 11: stdlib `plugin.Open("x.so")` — a plugin loading surface.
        let has_go_plugin = ctx.imports.iter().any(|i| i.module == "plugin");
        if has_go_plugin && method == "Open" && recv == "plugin" {
            ctx.facts.push(SemanticFact::Registration {
                owner: owner.clone(),
                kind: "plugin".to_string(),
                target: first_string_arg(node, src).unwrap_or_else(|| "plugin".to_string()),
            });
            return;
        }
        // Wave 11: `json.Unmarshal(data, &x)` validates the schema of x's
        // type (encoding/json-import-gated).
        let has_json = ctx.imports.iter().any(|i| i.module == "encoding/json");
        if has_json && method == "Unmarshal" && recv == "json" {
            if let Some(target) = unmarshal_target(node, src) {
                ctx.facts.push(SemanticFact::SchemaValidation {  
                    owner: owner.clone(),
                    target, expr: String::new() });
            }
            return;
        }

        let Some(binding) = ctx.router_bindings.get(&recv).cloned() else {
            return;
        };

        // gin routes + middleware chains
        if (binding.receiver == "engine" || binding.receiver == "routergroup")
            && ctx.gin_local().is_some()
        {
            if GIN_ROUTE_METHODS.contains(&method.as_str()) {
                let strings = string_literal_args(node, src);
                let (m, p) = if method == "Handle" {
                    (
                        strings.first().cloned().unwrap_or_default().to_uppercase(),
                        strings.get(1).cloned().unwrap_or_default(),
                    )
                } else {
                    (method.to_uppercase(), strings.first().cloned().unwrap_or_default())
                };
                if binding.prefix.is_empty() && p.is_empty() {
                    return;
                }
                let target = join_path(&binding.prefix, &p);
                ctx.facts.push(SemanticFact::Registration {
                    owner,
                    kind: "route".to_string(),
                    target: format!("{m} {target}"),
                });
            } else if method == "Use" {
                for handler in handler_args(node, src) {
                    ctx.facts.push(SemanticFact::Callback {
                        owner: owner.clone(),
                        callback: handler,
                    });
                }
            }
            return;
        }

        // gorilla mux: `r.HandleFunc("/path", handler)` on *mux.Router
        if binding.receiver == "muxrouter" && method == "HandleFunc" && ctx.mux_local().is_some() {
            let p = first_string_arg(node, src).unwrap_or_default();
            if p.is_empty() {
                return;
            }
            ctx.facts.push(SemanticFact::Registration {
                owner,
                kind: "route".to_string(),
                target: p,
            });
        }
    }
}

// ---------------------------------------------------------------------------
// Wave 9 semantic fact helpers (router bindings, route/middleware facts)
// ---------------------------------------------------------------------------

/// gin HTTP-verb methods that register a route. `Handle` takes the method as
/// its first string argument; the rest take the path first.
const GIN_ROUTE_METHODS: &[&str] = &[
    "GET", "POST", "PUT", "DELETE", "PATCH", "OPTIONS", "HEAD", "Any", "Handle",
];

fn is_gin_module(module: &str) -> bool {
    module == "gin" || module.ends_with("/gin")
}

/// A router variable's framework receiver, with any `Group` path prefix.
#[derive(Clone, Debug)]
struct GinBinding {
    /// `engine` (*gin.Engine) | `routergroup` (*gin.RouterGroup) |
    /// `muxrouter` (*mux.Router).
    receiver: String,
    /// Path prefix accumulated through `r.Group("/api")` chains.
    prefix: String,
}

/// Prepass state for router bindings: framework import local names (aliases
/// honored) plus the variable → binding map.
#[derive(Default)]
struct RouterScanner {
    gin_local: Option<String>,
    mux_local: Option<String>,
    bindings: BTreeMap<String, GinBinding>,
}

/// Join a group prefix and a route path: `"/api"` + `"/users"` →
/// `"/api/users"`.
fn join_path(prefix: &str, path: &str) -> String {
    if prefix.is_empty() {
        return path.to_string();
    }
    if path.is_empty() {
        return prefix.to_string();
    }
    let a = prefix.trim_end_matches('/');
    let b = path.trim_start_matches('/');
    if a.is_empty() {
        return b.to_string();
    }
    format!("{a}/{b}")
}

/// nth (1-indexed) argument of a call when it is a bare identifier
/// (cron `c.AddFunc("0 * * * *", fn)` / gocron `s.Do(fn)`).
fn positional_identifier(call: Node, index: usize, src: &[u8]) -> Option<String> {
    let args = call.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    let mut i = 0;
    for arg in args.named_children(&mut cursor) {
        i += 1;
        if i != index {
            continue;
        }
        if arg.kind() == "identifier" {
            let t = clean(node_text(Some(arg), src));
            return if t.is_empty() { None } else { Some(t) };
        }
        return None;
    }
    None
}

/// Target variable name of `json.Unmarshal(data, &user)`: the second
/// argument with a leading `&` stripped (`&user` → `user`).
fn unmarshal_target(call: Node, src: &[u8]) -> Option<String> {
    let args = call.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    let mut i = 0;
    for arg in args.named_children(&mut cursor) {
        i += 1;
        if i != 2 {
            continue;
        }
        if arg.kind() == "prefix_expression"
            && arg.child_by_field_name("operator").map(|o| node_text(Some(o), src) == "&").unwrap_or(false)
        {
            let inner = arg.child_by_field_name("operand")?;
            if inner.kind() == "identifier" {
                let t = clean(node_text(Some(inner), src));
                return if t.is_empty() { None } else { Some(t) };
            }
        }
        if arg.kind() == "identifier" {
            let t = clean(node_text(Some(arg), src));
            return if t.is_empty() { None } else { Some(t) };
        }
        return None;
    }
    None
}

/// nth (1-indexed) argument of a call as a handler name: an identifier's
/// text, `(anonymous)` for a function literal, else the collapsed text.
fn handler_arg(node: Node, index: usize, src: &[u8]) -> Option<String> {
    let args = node.child_by_field_name("arguments")?;
    let mut cursor = args.walk();
    let mut i = 0;
    for arg in args.named_children(&mut cursor) {
        i += 1;
        if i != index {
            continue;
        }
        let name = match arg.kind() {
            "identifier" => clean(node_text(Some(arg), src)),
            "func_literal" => "(anonymous)".to_string(),
            _ => collapse(node_text(Some(arg), src)),
        };
        let name = truncate_chars(&name, 80);
        return if name.is_empty() { None } else { Some(name) };
    }
    None
}

/// All handler arguments of a call (for `r.Use(...)` chains): identifiers by
/// name, calls by their function text, literals as `(anonymous)`.
fn handler_args(node: Node, src: &[u8]) -> Vec<String> {
    let mut out = Vec::new();
    let Some(args) = node.child_by_field_name("arguments") else {
        return out;
    };
    let mut cursor = args.walk();
    for arg in args.named_children(&mut cursor) {
        let name = match arg.kind() {
            "func_literal" => "(anonymous)".to_string(),
            "call_expression" => arg
                .child_by_field_name("function")
                .map(|f| collapse(node_text(Some(f), src)))
                .unwrap_or_default(),
            _ => collapse(node_text(Some(arg), src)),
        };
        let name = truncate_chars(&name, 80);
        if !name.is_empty() {
            out.push(name);
        }
    }
    out
}

/// Deterministic ordering for facts: (owning symbol, family, detail).
fn fact_sort_key(f: &SemanticFact) -> (String, String, String) {
    match f {
        SemanticFact::PublicExport { symbol, kind } => {
            (symbol.clone(), "export".to_string(), kind.clone())
        }
        SemanticFact::Annotation { name, target } => {
            (target.clone(), "annotation".to_string(), name.clone())
        }
        SemanticFact::Field { owner, name, .. } => {
            (owner.clone(), "field".to_string(), name.clone())
        }
        SemanticFact::Registration { owner, kind, target } => (
            owner.clone(),
            "registration".to_string(),
            format!("{kind}\u{0}{target}"),
        ),
        SemanticFact::Configuration { owner, key } => {
            (owner.clone(), "configuration".to_string(), key.clone())
        }
        SemanticFact::Callback { owner, callback } => {
            (owner.clone(), "callback".to_string(), callback.clone())
        }
        SemanticFact::SchemaDefinition {   owner, name, .. }=> {
            (owner.clone(), "schema".to_string(), name.clone())
        }
        SemanticFact::SchemaComposition {   owner, name, parent, .. }=> {
            (owner.clone(), "schema".to_string(), format!("{name}\u{0}composes:{parent}"))
        }
        SemanticFact::SchemaValidation {   owner, target, .. }=> {
            (owner.clone(), "schema-validation".to_string(), target.clone())
        }
        SemanticFact::ReactiveState {   owner, name, access, .. }=> {
            (owner.clone(), "reactive".to_string(), format!("{name}\u{0}{access}"))
        }
    }
}

/// Prepass: collect framework import local names and map router variables to
/// their receiver bindings (`r := gin.Default()`, `api := r.Group("/api")`,
/// `r := mux.NewRouter()`, plus gin/mux-typed function parameters).
fn scan_router_bindings(node: Node, src: &[u8], s: &mut RouterScanner) {
    match node.kind() {
        "import_declaration" => {
            let mut cursor = node.walk();
            for c in node.named_children(&mut cursor) {
                match c.kind() {
                    "import_spec" => record_router_import(c, src, s),
                    "import_spec_list" => {
                        let mut c2 = c.walk();
                        for spec in c.named_children(&mut c2) {
                            if spec.kind() == "import_spec" {
                                record_router_import(spec, src, s);
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        "var_declaration" => {
            let mut cursor = node.walk();
            for spec in node.named_children(&mut cursor) {
                if spec.kind() != "var_spec" {
                    continue;
                }
                let mut names: Vec<String> = Vec::new();
                let mut c2 = spec.walk();
                for n in spec.children_by_field_name("name", &mut c2) {
                    let t = clean(node_text(Some(n), src));
                    if !t.is_empty() {
                        names.push(t);
                    }
                }
                let mut exprs: Vec<Node> = Vec::new();
                if let Some(value) = spec.child_by_field_name("value") {
                    let mut c3 = value.walk();
                    for e in value.named_children(&mut c3) {
                        exprs.push(e);
                    }
                }
                bind_names(names, exprs, src, s);
            }
        }
        "short_var_declaration" => {
            let mut names: Vec<String> = Vec::new();
            let mut lc = node.walk();
            for left in node.children_by_field_name("left", &mut lc) {
                // the field is an expression_list wrapper; the identifiers
                // are its named children
                let mut c2 = left.walk();
                for n in left.named_children(&mut c2) {
                    if matches!(n.kind(), "identifier" | "type_identifier") {
                        let t = clean(node_text(Some(n), src));
                        if !t.is_empty() {
                            names.push(t);
                        }
                    }
                }
            }
            let mut exprs: Vec<Node> = Vec::new();
            let mut rc = node.walk();
            for right in node.children_by_field_name("right", &mut rc) {
                let mut c2 = right.walk();
                for e in right.named_children(&mut c2) {
                    exprs.push(e);
                }
            }
            bind_names(names, exprs, src, s);
        }
        "function_declaration" | "method_declaration" => {
            if let Some(params) = node.child_by_field_name("parameters") {
                let mut cursor = params.walk();
                for p in params.named_children(&mut cursor) {
                    if p.kind() != "parameter_declaration" {
                        continue;
                    }
                    let ty = clean(node_text(p.child_by_field_name("type"), src));
                    let Some(binding) = binding_for_type(&ty, s) else {
                        continue;
                    };
                    let mut c2 = p.walk();
                    for n in p.children_by_field_name("name", &mut c2) {
                        let name = clean(node_text(Some(n), src));
                        if !name.is_empty() {
                            s.bindings.insert(name, binding.clone());
                        }
                    }
                }
            }
            // recurse into the body: `r := gin.Default()` / `api := r.Group(...)`
            let mut cursor = node.walk();
            for c in node.named_children(&mut cursor) {
                scan_router_bindings(c, src, s);
            }
        }
        _ => {
            let mut cursor = node.walk();
            for c in node.named_children(&mut cursor) {
                scan_router_bindings(c, src, s);
            }
        }
    }
}

fn record_router_import(spec: Node, src: &[u8], s: &mut RouterScanner) {
    let Some(path) = spec
        .child_by_field_name("path")
        .and_then(|p| string_literal_value(p, src))
    else {
        return;
    };
    let alias = clean(node_text(spec.child_by_field_name("name"), src));
    if alias == "." || alias == "_" {
        return;
    }
    let local = if alias.is_empty() {
        path.rsplit('/').next().unwrap_or("").to_string()
    } else {
        alias.clone()
    };
    if local.is_empty() || local == "_" {
        return;
    }
    if is_gin_module(&path) && s.gin_local.is_none() {
        s.gin_local = Some(local);
    } else if path == "github.com/gorilla/mux" && s.mux_local.is_none() {
        s.mux_local = Some(local);
    }
}

/// Bind `names` to router receivers from the positional `exprs`.
fn bind_names(names: Vec<String>, exprs: Vec<Node>, src: &[u8], s: &mut RouterScanner) {
    for (name, expr) in names.iter().zip(exprs.iter()) {
        if let Some(b) = eval_router_binding(*expr, s, src) {
            s.bindings.insert(name.clone(), b);
        }
    }
}

/// Receiver binding for a parameter type text like `*gin.Engine`,
/// `*gin.RouterGroup`, or `*mux.Router` (aliases honored).
fn binding_for_type(ty: &str, s: &RouterScanner) -> Option<GinBinding> {
    let t = ty.trim().trim_start_matches('*').trim();
    let (pkg, name) = t.split_once('.')?;
    if s.gin_local.as_deref() == Some(pkg) {
        match name {
            "Engine" => Some(GinBinding {
                receiver: "engine".to_string(),
                prefix: String::new(),
            }),
            "RouterGroup" => Some(GinBinding {
                receiver: "routergroup".to_string(),
                prefix: String::new(),
            }),
            _ => None,
        }
    } else if s.mux_local.as_deref() == Some(pkg) && name == "Router" {
        Some(GinBinding {
            receiver: "muxrouter".to_string(),
            prefix: String::new(),
        })
    } else {
        None
    }
}

/// Evaluate a right-hand side expression to a router binding:
/// `gin.New()`/`gin.Default()` → engine; `mux.NewRouter()` → muxrouter;
/// `<engine>.Group("/api")` → routergroup (prefix joined); a plain
/// identifier resolves through previously bound names. `None` for anything
/// unverifiable.
fn eval_router_binding(expr: Node, s: &RouterScanner, src: &[u8]) -> Option<GinBinding> {
    let mut n = expr;
    while matches!(n.kind(), "parenthesized_expression" | "unary_expression") {
        n = n.named_child(0)?;
    }
    if n.kind() == "identifier" {
        return s
            .bindings
            .get(&clean(node_text(Some(n), src)))
            .cloned();
    }
    if n.kind() != "call_expression" {
        return None;
    }
    let fn_node = n.child_by_field_name("function")?;
    // collect the selector chain outer → inner; the innermost identifier is
    // the root (package or variable), each field a method call.
    let mut methods: Vec<(String, Option<Node>)> = Vec::new();
    let mut cur = fn_node;
    let root: Option<String>;
    loop {
        match cur.kind() {
            "selector_expression" => {
                let field = clean(node_text(cur.child_by_field_name("field"), src));
                if field.is_empty() {
                    return None;
                }
                let args = cur
                    .parent()
                    .filter(|p| p.kind() == "call_expression")
                    .and_then(|p| p.child_by_field_name("arguments"));
                methods.push((field, args));
                cur = cur.child_by_field_name("operand")?;
            }
            "call_expression" => {
                cur = cur.child_by_field_name("function")?;
            }
            "identifier" | "type_identifier" => {
                root = Some(clean(node_text(Some(cur), src)));
                break;
            }
            _ => return None,
        }
    }
    let root = root?;
    let from_package = s.gin_local.as_deref() == Some(root.as_str())
        || s.mux_local.as_deref() == Some(root.as_str());
    let mut binding = if from_package {
        None
    } else {
        s.bindings.get(&root).cloned()
    };
    for (method, args) in methods.iter().rev() {
        let path = args
            .map(|a| args_string_literals(a, src).into_iter().next())
            .flatten();
        match method.as_str() {
            "New" | "Default" if s.gin_local.as_deref() == Some(root.as_str()) => {
                binding = Some(GinBinding {
                    receiver: "engine".to_string(),
                    prefix: String::new(),
                });
            }
            "NewRouter" if s.mux_local.as_deref() == Some(root.as_str()) => {
                binding = Some(GinBinding {
                    receiver: "muxrouter".to_string(),
                    prefix: String::new(),
                });
            }
            "Group" => {
                let cur = binding?;
                if cur.receiver == "engine" || cur.receiver == "routergroup" {
                    let prefix = join_path(&cur.prefix, &path.unwrap_or_default());
                    binding = Some(GinBinding {
                        receiver: "routergroup".to_string(),
                        prefix,
                    });
                } else {
                    return None;
                }
            }
            _ => return None,
        }
    }
    binding
}

// ---------------------------------------------------------------------------
// cobra CLI surface helpers
// ---------------------------------------------------------------------------

/// pflag `FlagSet` registration methods whose first string argument is the
/// flag name (`StringP("paging", "p", ...)`, `BoolVar(&x, "theme", ...)`).
const PFLAG_METHODS: &[&str] = &[
    "Bool", "BoolP", "BoolVar", "BoolVarP", "Count", "CountP", "Duration", "DurationP",
    "DurationVar", "DurationVarP", "Float64", "Float64P", "Float64Var", "Float64VarP", "IP",
    "IPP", "IPVar", "IPVarP", "IPSlice", "IPSliceP", "Int", "IntP", "IntVar", "IntVarP", "Int64",
    "Int64P", "Int64Var", "Int64VarP", "IntSlice", "IntSliceP", "String", "StringP", "StringVar",
    "StringVarP", "StringArray", "StringArrayP", "StringSlice", "StringSliceP", "StringToInt",
    "StringToIntP", "StringToInt64", "StringToInt64P", "StringToString", "StringToStringP",
    "StringToUint", "StringToUintP", "Uint", "UintP", "UintVar", "UintVarP", "Uint64", "Uint64P",
    "Uint64Var", "Uint64VarP", "UintSlice", "UintSliceP", "Var", "VarP",
];

/// The `Use` value of a `cobra.Command{Use: "serve", ...}` literal value
/// (unwrapping `&`/parens), or `None` for anything else.
fn cobra_command_use(expr: Node, src: &[u8]) -> Option<String> {
    let mut n = expr;
    while matches!(n.kind(), "unary_expression" | "parenthesized_expression") {
        let inner = n.named_child(0)?;
        n = inner;
    }
    if n.kind() != "composite_literal" {
        return None;
    }
    // the type is a plain child (`cobra.Command` qualified_type); some
    // grammar versions expose it as a `type` field instead.
    let ty = match n.child_by_field_name("type") {
        Some(t) => t,
        None => {
            let mut cursor = n.walk();
            let mut found: Option<Node> = None;
            for c in n.named_children(&mut cursor) {
                if matches!(c.kind(), "qualified_type" | "type_identifier") {
                    found = Some(c);
                    break;
                }
            }
            found?
        }
    };
    let ty = clean(node_text(Some(ty), src));
    if ty != "cobra.Command" && !ty.ends_with(".cobra.Command") {
        return None;
    }
    let mut cursor = n.walk();
    for c in n.named_children(&mut cursor) {
        if c.kind() != "literal_value" {
            continue;
        }
        let mut c2 = c.walk();
        for el in c.named_children(&mut c2) {
            if el.kind() != "keyed_element" {
                continue;
            }
            // key/value are wrapped in `literal_element` nodes.
            let key = el
                .child_by_field_name("key")
                .map(|k| literal_inner(k))
                .map(|k| clean(node_text(Some(k), src)))
                .unwrap_or_default();
            if key != "Use" {
                continue;
            }
            let v = el.child_by_field_name("value")?;
            return string_literal_value(literal_inner(v), src);
        }
    }
    None
}

/// Descend through `literal_element` wrappers to the underlying value node.
fn literal_inner(mut n: Node) -> Node {
    while n.kind() == "literal_element" {
        match n.named_child(0) {
            Some(inner) => n = inner,
            None => break,
        }
    }
    n
}

/// Prepass: map `var serveCmd = &cobra.Command{Use: "serve"}` (and
/// `serveCmd := ...`) bindings to their `Use` names.
fn scan_cobra_commands(node: Node, src: &[u8], out: &mut BTreeMap<String, String>) {
    let mut cursor = node.walk();
    for c in node.named_children(&mut cursor) {
        match c.kind() {
            "var_declaration" => {
                let mut c2 = c.walk();
                for spec in c.named_children(&mut c2) {
                    if spec.kind() != "var_spec" {
                        continue;
                    }
                    let name = clean(node_text(spec.child_by_field_name("name"), src));
                    let Some(value) = spec.child_by_field_name("value") else {
                        continue;
                    };
                    let mut c3 = value.walk();
                    for expr in value.named_children(&mut c3) {
                        if let Some(u) = cobra_command_use(expr, src) {
                            out.insert(name.clone(), u);
                        }
                    }
                }
            }
            "short_var_declaration" => {
                let mut lefts: Vec<String> = Vec::new();
                let mut lc = c.walk();
                for n in c.children_by_field_name("left", &mut lc) {
                    let t = clean(node_text(Some(n), src));
                    if !t.is_empty() {
                        lefts.push(t);
                    }
                }
                let mut rights: Vec<Node> = Vec::new();
                let mut rc = c.walk();
                for n in c.children_by_field_name("right", &mut rc) {
                    rights.push(n);
                }
                for (name, expr_list) in lefts.iter().zip(rights.iter()) {
                    let mut ec = expr_list.walk();
                    for expr in expr_list.named_children(&mut ec) {
                        if let Some(u) = cobra_command_use(expr, src) {
                            out.insert(name.clone(), u);
                        }
                    }
                }
            }
            _ => scan_cobra_commands(c, src, out),
        }
    }
}

// ---------------------------------------------------------------------------
// Small walker helpers
// ---------------------------------------------------------------------------

/// Innermost object of a selector chain (identifier, literal, call, ...).
fn callee_root(mut node: Node) -> Node {
    loop {
        match node.kind() {
            "selector_expression" => match node.child_by_field_name("operand") {
                Some(op) => node = op,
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

/// Selector chain segments from outermost (root) to method, e.g.
/// `s.db.Exec` → `["s", "db", "Exec"]`.
fn attribute_segments(mut node: Node, out: &mut Vec<String>, src: &[u8]) {
    let mut stack: Vec<String> = Vec::new();
    loop {
        match node.kind() {
            "selector_expression" => {
                let field = node_text(node.child_by_field_name("field"), src);
                if !field.is_empty() {
                    stack.push(field.to_string());
                }
                match node.child_by_field_name("operand") {
                    Some(op) => node = op,
                    None => break,
                }
            }
            "identifier" | "type_identifier" => {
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

// trace:exempt reason=internal-detail
/// Body / comment node kinds excluded from the declaration-header span.
// trace:exempt reason=internal-detail
fn is_body_kind(kind: &str) -> bool {
    matches!(kind, "block" | "comment" | "line_comment" | "multiline_comment")
}

// trace:exempt reason=internal-detail
/// Exact declaration header as written: the source byte span from the
/// `func` keyword through the furthest header-bearing child (result
/// clause, parameter list), excluding the body. Multi-line preserved; the
/// receiver is included verbatim.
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

// trace:exempt reason=internal-detail
/// Length of the first whitespace-delimited word of `s` (byte length).
// trace:exempt reason=internal-detail
fn first_word_len(s: &str) -> usize {
    s.find(char::is_whitespace).unwrap_or(s.len())
}

// trace:exempt reason=internal-detail
/// Exact declaration header of a Go type declaration as written: from the
/// `type` keyword through the type keyword (`struct` / `interface`), e.g.
/// `type Incident struct`. Only struct/interface types are captured (the
/// class/interface analogs); plain aliases get `None`.
// trace:exempt reason=internal-detail
fn type_decl_header(decl: Node, spec: Node, src: &[u8]) -> Option<String> {
    let ty = spec.child_by_field_name("type")?;
    if !matches!(ty.kind(), "struct_type" | "interface_type") {
        return None;
    }
    let start = decl.start_byte();
    let ty_text = node_text(Some(ty), src);
    let kw_len = first_word_len(ty_text);
    let end = ty.start_byte() + kw_len;
    if end <= start {
        return None;
    }
    let h = std::str::from_utf8(&src[start..end]).ok()?;
    let h = h.trim_end();
    if h.is_empty() {
        None
    } else {
        Some(h.to_string())
    }
}

/// One-line signature: `func name(args) result`.
fn signature(name: &str, fn_node: Node, src: &[u8]) -> String {
    let mut sig = format!("func {name}(");
    let mut parts: Vec<String> = Vec::new();
    if let Some(params) = fn_node.child_by_field_name("parameters") {
        let mut cursor = params.walk();
        for child in params.named_children(&mut cursor) {
            let t = collapse(node_text(Some(child), src));
            if !t.is_empty() {
                parts.push(t);
            }
        }
    }
    sig.push_str(&parts.join(", "));
    sig.push(')');
    if let Some(result) = fn_node.child_by_field_name("result") {
        let t = collapse(node_text(Some(result), src));
        if !t.is_empty() {
            sig.push(' ');
            sig.push_str(&t);
        }
    }
    truncate_chars(&sig, 120)
}

/// Receiver type of a method: `(s *Store)` / `(s Store)` / `(s *pkg.Store)`
/// → `Store`. Drops pointer/package prefixes and generic instantiation.
/// Root identifier of a function/method result type: `*Context` →
/// `Context`, `pkg.Context` → `Context`, `[]*Thing` → `Thing`. `None` for
/// no result or multi-return `(a, b)`.
fn result_type_root(fn_node: Node, src: &[u8]) -> Option<String> {
    let result = fn_node.child_by_field_name("result")?;
    let mut t = collapse(node_text(Some(result), src));
    while let Some(rest) = t.strip_prefix('*') {
        t = rest.trim().to_string();
    }
    while let Some(rest) = t.strip_prefix('[') {
        t = rest.trim().to_string();
    }
    if t.starts_with('(') {
        return None; // multi-return
    }
    let last = t.rsplit('.').next().unwrap_or(&t);
    let end = last
        .find(|c: char| !(c.is_alphanumeric() || c == '_'))
        .unwrap_or(last.len());
    if end == 0 {
        None
    } else {
        Some(last[..end].to_string())
    }
}

/// Whether any parameter of `method` mentions the receiver's type name
/// (`AddCommand(cmds ...*Command)` on `*Command`).
fn method_has_own_type_param(method: Node, ty: &str, src: &[u8]) -> bool {
    let Some(params) = method.child_by_field_name("parameters") else {
        return false;
    };
    let mut cur = params.walk();
    for p in params.named_children(&mut cur) {
        let t = collapse(node_text(Some(p), src));
        if t.split(['*', '[', ']', ' ', '.', '<', '>'])
            .any(|seg| seg == ty)
        {
            return true;
        }
    }
    false
}

// trace:exempt reason=internal-detail
fn receiver_type(receiver: Option<Node>, src: &[u8]) -> Option<String> {
    go_simple_type_name(
        receiver.and_then(|plist| {
            let mut cursor = plist.walk();
            let pd = plist.named_children(&mut cursor).next()?;
            pd.child_by_field_name("type")
        }),
        src,
    )
}

// trace:exempt reason=internal-detail
fn receiver_name_and_type(receiver: Option<Node>, src: &[u8]) -> Option<(String, String)> {
    let plist = receiver?;
    let mut cursor = plist.walk();
    let pd = plist.named_children(&mut cursor).next()?;
    let name = clean(node_text(pd.child_by_field_name("name"), src));
    let ty = go_simple_type_name(pd.child_by_field_name("type"), src)?;
    if name.is_empty() {
        None
    } else {
        Some((name, ty))
    }
}

// trace:exempt reason=internal-detail
fn go_is_simple_ident(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == '_') {
        return false;
    }
    chars.all(|c| c.is_ascii_alphanumeric() || c == '_')
        && !matches!(
            s,
            "bool"
                | "byte"
                | "complex64"
                | "complex128"
                | "error"
                | "float32"
                | "float64"
                | "int"
                | "int8"
                | "int16"
                | "int32"
                | "int64"
                | "rune"
                | "string"
                | "uint"
                | "uint8"
                | "uint16"
                | "uint32"
                | "uint64"
                | "uintptr"
                | "any"
                | "comparable"
                | "true"
                | "false"
                | "nil"
        )
}

/// `left`/`right` of an assignment is an `expression_list` or a single expr.
// trace:exempt reason=internal-detail
fn expr_nodes(node: Option<Node>) -> Vec<Node> {
    let Some(n) = node else {
        return Vec::new();
    };
    if n.kind() == "expression_list" {
        let mut c = n.walk();
        n.named_children(&mut c).collect()
    } else {
        vec![n]
    }
}

/// One-hop `root.field` selector; longer chains and non-identifiers are skipped.
// trace:exempt reason=internal-detail
fn one_hop_selector(node: Node, src: &[u8]) -> Option<(String, String)> {
    if node.kind() != "selector_expression" {
        return None;
    }
    let field = clean(node_text(node.child_by_field_name("field"), src));
    let op = node.child_by_field_name("operand")?;
    if op.kind() != "identifier" {
        return None;
    }
    let root = clean(node_text(Some(op), src));
    if root.is_empty() || field.is_empty() {
        None
    } else {
        Some((root, field))
    }
}

/// `f := helper` / `f := func() {}` — function-alias fuel for bare `f()`.
// trace:v1 id=impl.scc.extract.go.fn-alias work=WORK-phase-25-of-scc-x-ripwire-lessons-absorb-extract-time-function-alias-bi satisfies=REQ-implement-phase-25-of-scc-x-ripwire-lessons-absorb-extract-time-funct implements=PLAN-phase-25-of-scc-x-ripwire-lessons-absorb-extract-time-function-alias-bi
fn go_record_fn_alias(ctx: &mut Ctx, name: String, rhs: Node, src: &[u8], line: u32) {
    let typed = go_rhs_type_name(rhs, src, ctx).is_some();
    let scope = ctx.caller().unwrap_or_default();
    crate::model::record_fn_rhs(
        &mut ctx.fn_binds,
        scope,
        name,
        go_fn_rhs(rhs, src),
        typed,
        line,
    );
}

// trace:exempt reason=internal-detail
fn go_fn_rhs(mut n: Node, src: &[u8]) -> FnRhs {
    loop {
        match n.kind() {
            "parenthesized_expression" => {
                let Some(inner) = n.named_child(0) else {
                    return FnRhs::Other;
                };
                n = inner;
            }
            "unary_expression" => {
                let op = clean(node_text(n.child(0), src));
                if op != "&" {
                    return FnRhs::Other;
                }
                let Some(inner) = n.named_child(0) else {
                    return FnRhs::Other;
                };
                n = inner;
            }
            _ => break,
        }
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
        "func_literal" => FnRhs::Lambda,
        _ => FnRhs::Other,
    }
}

/// Type name from `&T{}` / `T{}` / `new(T)` / assertion / conversion / typed ident.
// trace:exempt reason=internal-detail
fn go_rhs_type_name(mut n: Node, src: &[u8], ctx: &Ctx) -> Option<String> {
    while matches!(n.kind(), "unary_expression" | "parenthesized_expression") {
        n = n.named_child(0)?;
    }
    match n.kind() {
        "composite_literal" => go_simple_type_name(n.child_by_field_name("type"), src),
        "identifier" => ctx.unique_local_type(&clean(node_text(Some(n), src))),
        "type_assertion_expression" | "type_conversion_expression" => go_cast_type_name(n, src),
        "call_expression" => {
            let fn_n = n.child_by_field_name("function")?;
            let name = clean(node_text(Some(fn_n), src));
            if name == "new" {
                let args = n.child_by_field_name("arguments")?;
                return go_simple_type_name(args.named_child(0), src);
            }
            if fn_n.kind() == "identifier" && ctx.has_type(&name) {
                return go_is_simple_ident(&name).then_some(name);
            }
            None
        }
        _ => None,
    }
}

/// `v.(*Order)` / `Order(v)` — simple types only. Generic conversions are
/// skipped because tree-sitter-go also parses `fs[i](3)` that way.
// trace:v1 id=impl.scc.extract.go.type-assert work=WORK-phase-16-of-scc-x-ripwire-lessons-extract-time-type-assertion-conversi satisfies=REQ-implement-phase-16-of-scc-x-ripwire-lessons-extract-time-type-asserti implements=PLAN-phase-16-of-scc-x-ripwire-lessons-extract-time-type-assertion-conversi
fn go_cast_type_name(n: Node, src: &[u8]) -> Option<String> {
    let ty = n.child_by_field_name("type")?;
    if ty.kind() == "generic_type" {
        return None;
    }
    go_simple_type_name(Some(ty), src)
}

/// Pointer-stripped simple type name. Slices, maps, and channels stay unbound.
// trace:exempt reason=internal-detail
fn go_simple_type_name(node: Option<Node>, src: &[u8]) -> Option<String> {
    let mut n = node?;
    loop {
        match n.kind() {
            "pointer_type" | "parenthesized_type" => {
                let Some(inner) = n.named_child(0) else {
                    break;
                };
                n = inner;
            }
            "qualified_type" => {
                let Some(name) = n.child_by_field_name("name") else {
                    break;
                };
                n = name;
            }
            "slice_type" | "array_type" | "map_type" | "channel_type" | "function_type"
            | "interface_type" => return None,
            _ => break,
        }
    }
    let text = clean(node_text(Some(n), src));
    let text = text.split('[').next().unwrap_or("").trim();
    if go_is_simple_ident(text) {
        Some(text.to_string())
    } else {
        None
    }
}

/// Go export convention: the first rune is an uppercase ASCII letter.
fn is_exported(name: &str) -> bool {
    name.chars().next().map(|c| c.is_ascii_uppercase()).unwrap_or(false)
}

/// Immediately preceding `//` or `/* */` comment; first paragraph only.
fn leading_doc(node: Node, src: &[u8]) -> Option<String> {
    let mut prev = node.prev_named_sibling();
    if prev.is_none() {
        prev = node.parent().and_then(|p| p.prev_named_sibling());
    }
    let c = prev?;
    if c.kind() != "comment" {
        return None;
    }
    let raw = node_text(Some(c), src);
    let text = raw
        .strip_prefix("//")
        .map(str::to_string)
        .or_else(|| {
            raw.strip_prefix("/*")
                .map(|rest| rest.strip_suffix("*/").unwrap_or(rest).to_string())
        })?;
    Some(first_paragraph(&text))
}

fn first_paragraph(s: &str) -> String {
    let t = s.trim();
    let mut lines: Vec<&str> = Vec::new();
    for line in t.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            if !lines.is_empty() {
                break;
            }
            continue;
        }
        let stripped = trimmed.strip_prefix("//").unwrap_or(trimmed);
        let stripped = stripped.strip_prefix('*').unwrap_or(stripped);
        lines.push(stripped.trim_end());
    }
    let joined = lines.join(" ");
    truncate_chars(joined.trim(), 200)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::SymbolKind;

    fn extract(src: &str) -> ExtractedFile {
        let f = SourceFile::new("main.go", src);
        GoExtractor::default().extract(&f)
        }

    fn find_symbol<'a>(ef: &'a ExtractedFile, name: &str) -> &'a Symbol {
        ef.symbols
            .iter()
            .find(|s| s.name == name)
            .unwrap_or_else(|| panic!("symbol {name} not found"))
    }

    #[test]
    fn symbols_functions_methods_types_consts() {
        let ef = extract(
            "package app\n\n// Greet says hello.\nfunc Greet(name string) string {\n    return \"hi\" + name\n}\n\nconst MaxRetries = 3\nconst (\n    A = 1\n    B = 2\n)\n\nvar Version = \"1.0\"\n\ntype Store struct {\n    db *sql.DB\n}\n\nfunc (s *Store) Save(order string) error {\n    return nil\n}\n\nfunc main() {\n    Greet(\"x\")\n}\n",
        );
        assert_eq!(ef.symbols.len(), 8);

        let greet = find_symbol(&ef, "Greet");
        assert_eq!(greet.kind, SymbolKind::Function);
        assert!(greet.exported);
        assert_eq!(greet.signature.as_deref(), Some("func Greet(name string) string"));
        assert_eq!(greet.start_line, 4);
        assert_eq!(greet.end_line, 6);
        assert_eq!(greet.parent, None);
        assert_eq!(greet.docstring.as_deref(), Some("Greet says hello."));

        let max = find_symbol(&ef, "MaxRetries");
        assert_eq!(max.kind, SymbolKind::Const);
        assert!(max.exported);
        assert_eq!(max.start_line, 8);

        assert_eq!(find_symbol(&ef, "A").kind, SymbolKind::Const);
        assert_eq!(find_symbol(&ef, "B").kind, SymbolKind::Const);
        assert_eq!(find_symbol(&ef, "B").start_line, 11);

        let version = find_symbol(&ef, "Version");
        assert_eq!(version.kind, SymbolKind::Const); // var modeled as const symbol
        assert!(version.exported); // capitalized = exported in Go

        let store = find_symbol(&ef, "Store");
        assert_eq!(store.kind, SymbolKind::Type);
        assert!(store.exported);
        assert_eq!(store.signature, None);

        let save = find_symbol(&ef, "Store.Save");
        assert_eq!(save.kind, SymbolKind::Method);
        assert!(save.exported);
        assert_eq!(save.parent.as_deref(), Some("Store"));
        assert_eq!(save.signature.as_deref(), Some("func Save(order string) error"));

        let main = find_symbol(&ef, "main");
        assert_eq!(main.kind, SymbolKind::Function);
        assert!(!main.exported);
    }

    #[test]
    fn imports_plain_grouped_aliased() {
        let ef = extract(
            "package app\n\nimport \"database/sql\"\n\nimport (\n    \"fmt\"\n    svc \"go-service/internal/service\"\n    _ \"embed\"\n)\n",
        );
        let imps = &ef.imports;
        assert_eq!(imps.len(), 3);

        assert_eq!(imps[0].module, "database/sql");
        assert_eq!(imps[0].names, vec![("sql".into(), "sql".into())]);
        assert_eq!(imps[0].r#type, ImportType::Module);
        assert_eq!(imps[0].line, 3);

        assert_eq!(imps[1].module, "fmt");
        assert_eq!(imps[1].names, vec![("fmt".into(), "fmt".into())]);

        // aliased import binds the alias; module keeps the full path
        assert_eq!(imps[2].module, "go-service/internal/service");
        assert_eq!(
            imps[2].names,
            vec![("svc".into(), "go-service/internal/service".into())]
        );
    }

    #[test]
    fn calls_and_receivers() {
        let ef = extract(
            "package app\n\nfunc top() {\n    helper()\n    fmt.Println(\"x\")\n    srv.serve(1)\n    panic(\"boom\")\n}\n\nfunc helper() {\n    return\n}\n",
        );
        let calls = &ef.calls;
        assert_eq!(calls.len(), 4);
        assert_eq!(calls[0].caller.as_deref(), Some("top"));
        assert_eq!(calls[0].callee, "helper");
        assert!(calls[0].known_receiver);
        assert_eq!(calls[0].line, 4);

        assert_eq!(calls[1].caller.as_deref(), Some("top"));
        assert_eq!(calls[1].callee, "fmt.Println");
        assert!(calls[1].known_receiver);

        assert_eq!(calls[2].caller.as_deref(), Some("top"));
        assert_eq!(calls[2].callee, "srv.serve");
        assert!(calls[2].known_receiver);

        assert_eq!(calls[3].caller.as_deref(), Some("top"));
        assert_eq!(calls[3].callee, "panic");
        assert!(calls[3].known_receiver);
    }

    #[test]
    // trace:v1 id=test.scc.extract.go.func-literal-params verifies=REQ-SCC-IR exercises=impl.scc.extract.go.func-literal-params
    fn func_literal_binds_params() {
        let ef = extract(
            "package app\n\ntype Context struct{}\n\nfunc (c *Context) JSON(code int) {}\n\nfunc bench() {\n    run(func(c *Context) {\n        c.JSON(200)\n    })\n}\n\nfunc run(f func(*Context)) {}\n",
        );
        let typed: Vec<_> = ef.type_binds.iter().filter(|b| b.name == "c").collect();
        assert!(!typed.is_empty(), "closure param c bound: {:?}", ef.type_binds);
        assert!(typed.iter().all(|b| b.type_name == "Context"), "{typed:?}");
    }

    #[test]
    fn methods_scope_calls_to_receiver_name() {
        let ef = extract(
            "package app\n\ntype Svc struct{}\n\nfunc (s *Svc) Run() {\n    s.Help(1)\n    done()\n}\n\nfunc (s *Svc) Help(x int) {}\n\nfunc done() {}\n",
        );
        let calls = &ef.calls;
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].caller.as_deref(), Some("Svc.Run"));
        assert_eq!(calls[0].callee, "s.Help");
        assert!(calls[0].known_receiver);
        assert_eq!(calls[1].caller.as_deref(), Some("Svc.Run"));
        assert_eq!(calls[1].callee, "done");
    }

    #[test]
    fn store_refs_sql_and_clients() {
        let ef = extract(
            "package app\n\nfunc worker(db *sql.DB, redis *client.Redis) {\n    db.Exec(\"INSERT INTO users (name) VALUES (?)\", \"x\")\n    db.Query(\"SELECT * FROM orders WHERE id = 1\")\n    redis.Get(\"user:1\")\n    s := &svc{}\n    s.db.Exec(\"UPDATE accounts SET bal = 0\")\n    sql.Open(\"sqlite3\", \"x.db\")\n}\n",
        );
        let refs = &ef.store_refs;
        assert_eq!(refs.len(), 4, "refs: {refs:?}");
        let caller = Some("worker".to_string());

        assert_eq!(refs[0].store, "db");
        assert_eq!(refs[0].technology.as_deref(), Some("sql"));
        assert_eq!(refs[0].op, StoreOp::Write);
        assert_eq!(refs[0].target.as_deref(), Some("users"));
        assert_eq!(refs[0].caller, caller);

        assert_eq!(refs[1].store, "db");
        assert_eq!(refs[1].op, StoreOp::Query);
        assert_eq!(refs[1].target.as_deref(), Some("orders"));

        // redis string-literal target
        assert_eq!(refs[2].store, "redis");
        assert_eq!(refs[2].technology.as_deref(), Some("redis"));
        assert_eq!(refs[2].op, StoreOp::Read);
        assert_eq!(refs[2].target.as_deref(), Some("user:1"));

        // receiver-field pattern: `s.db.Exec(...)`
        assert_eq!(refs[3].store, "db");
        assert_eq!(refs[3].op, StoreOp::Write);
        assert_eq!(refs[3].target.as_deref(), Some("accounts"));

        // fields on a receiver share one binding key across methods
        let field_ef = extract(
            "package app\n\ntype S struct{}\n\nfunc (s *S) A() { s.db.Exec(\"SELECT 1\") }\nfunc (s *S) B() { s.db.Exec(\"SELECT 2\") }\n",
        );
        assert_eq!(field_ef.store_refs.len(), 2, "{:?}", field_ef.store_refs);
        let fk0 = field_ef
            .store_keys
            .get(&crate::model::store_ref_fingerprint(&field_ef.store_refs[0]))
            .cloned()
            .unwrap();
        let fk1 = field_ef
            .store_keys
            .get(&crate::model::store_ref_fingerprint(&field_ef.store_refs[1]))
            .cloned()
            .unwrap();
        assert_eq!(fk0, fk1, "receiver field binding must be stable across methods");
        assert!(!fk0.is_empty());
        // `sql.Open` is a package call, never a store ref
        assert!(
            !refs.iter().any(|r| r.store == "sql"),
            "sql.Open must not be a store ref"
        );
    }

    #[test]
    fn entrypoint_main() {
        let ef = extract(
            "package main\n\nfunc helper() {}\n\nfunc main() {\n    helper()\n}\n",
        );
        let eps = &ef.entrypoints;
        assert_eq!(eps.len(), 1);
        assert_eq!(eps[0].symbol, "main");
        assert_eq!(eps[0].kind, "bin");
        assert_eq!(eps[0].line, 5);
    }

    #[test]
    fn cobra_subcommands_and_flags() {
        let ef = extract(
            "package main\n\nimport \"github.com/spf13/cobra\"\n\nvar rootCmd = &cobra.Command{Use: \"cli-service\"}\n\nvar serveCmd = &cobra.Command{\n    Use:   \"serve\",\n    Short: \"serve requests\",\n    Run:   func(cmd *cobra.Command, args []string) {},\n}\n\nvar deployCmd = &cobra.Command{Use: \"deploy\"}\n\nfunc init() {\n    rootCmd.AddCommand(serveCmd, deployCmd)\n    rootCmd.AddCommand(&cobra.Command{Use: \"inline\"})\n    serveCmd.Flags().IntP(\"port\", \"p\", 8080, \"port to listen on\")\n    serveCmd.Flags().Bool(\"paging\", false, \"paged output\")\n    deployCmd.PersistentFlags().StringVar(&env, \"env\", \"dev\", \"target env\")\n}\n\nfunc main() {\n    rootCmd.Execute()\n}\n",
        );
        let eps = &ef.entrypoints;
        assert_eq!(eps.len(), 4, "eps: {eps:?}");
        assert_eq!(eps[0].symbol, "serve");
        assert_eq!(eps[0].kind, "cli-subcommand");
        assert_eq!(eps[0].line, 16);
        assert_eq!(eps[1].symbol, "deploy");
        assert_eq!(eps[1].kind, "cli-subcommand");
        // inline `&cobra.Command{Use: "inline"}` literal arg
        assert_eq!(eps[2].symbol, "inline");
        assert_eq!(eps[2].kind, "cli-subcommand");
        assert_eq!(eps[3].symbol, "main");
        assert_eq!(eps[3].kind, "bin");
        // flags attach to the function that owns the parser (init),
        // `--` prefixed, sorted + deduped
        let flags = ef.cli_flags.get("init").expect("flags on init");
        assert_eq!(flags, &["--env", "--paging", "--port"]);
        assert_eq!(ef.cli_flags.len(), 1);
    }

    #[test]
    fn cobra_use_map_short_decl() {
        let ef = extract(
            "package main\n\nfunc main() {\n    serveCmd := &cobra.Command{Use: \"serve\"}\n    root.AddCommand(serveCmd)\n}\n",
        );
        let eps = &ef.entrypoints;
        assert_eq!(eps.len(), 2, "eps: {eps:?}");
        assert_eq!(eps[0].symbol, "main");
        assert_eq!(eps[0].kind, "bin");
        assert_eq!(eps[1].symbol, "serve");
        assert_eq!(eps[1].kind, "cli-subcommand");
    }

    #[test]
    fn receiver_types() {
        let ef = extract(
            "package app\n\ntype Store struct{}\n\nfunc (s Store) A() {}\nfunc (s *Store) B() {}\nfunc (s *pkg.Store) C() {}\nfunc (s *Store[T]) D() {}\n",
        );
        assert_eq!(find_symbol(&ef, "Store.A").parent.as_deref(), Some("Store"));
        assert_eq!(find_symbol(&ef, "Store.B").parent.as_deref(), Some("Store"));
        assert_eq!(find_symbol(&ef, "Store.C").parent.as_deref(), Some("Store"));
        assert_eq!(find_symbol(&ef, "Store.D").parent.as_deref(), Some("Store"));
    }

    #[test]
    fn malformed_input_does_not_panic() {
        let cases = [
            "func broken(",
            "func broken(\n    return",
            "package \n\nfunc {\n}",
            "\u{0}\u{1}\u{2}\u{ff}\u{fe}",
            "import (",
            "type (",
            "func x() {\n    ((\n}",
            "x := ((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((((\n",
        ];
        for c in cases {
            let _ = extract(c);
        }
    }

    #[test]
    fn deterministic_output() {
        let src = "package main\n\nimport \"fmt\"\n\nfunc main() {\n    fmt.Println(\"hi\")\n}\n";
        let a = extract(src);
        let b = extract(src);
        let ja = serde_json::to_string(&a).unwrap();
        let jb = serde_json::to_string(&b).unwrap();
        assert_eq!(ja, jb);
    }

    #[test]
    fn facts_public_exports() {
        let ef = extract(
            "package app\n\nfunc Exported() {}\nfunc hidden() {}\ntype Store struct{}\nconst MaxRetries = 3\nvar Version = \"1.0\"\nfunc (s *Store) Save() {}\n",
        );
        let exports: Vec<String> = ef
            .facts
            .iter()
            .filter_map(|f| match f {
                SemanticFact::PublicExport { symbol, kind } => {
                    Some(format!("{symbol}:{kind}"))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            exports,
            [
                "Exported:function",
                "MaxRetries:const",
                "Store:type",
                "Store.Save:method",
                "Version:const",
            ]
        );
        // hidden() is not exported
        assert!(
            !exports.iter().any(|e| e.starts_with("hidden")),
            "hidden must not be exported: {exports:?}"
        );
    }

    #[test]
    fn facts_struct_fields() {
        let ef = extract(
            "package app\n\ntype User struct {\n    ID   int64\n    Name string\n    Age, Email string\n}\n\ntype Inner struct{}\n\ntype Outer struct {\n    Inner\n    db *sql.DB\n}\n",
        );
        let fields: Vec<String> = ef
            .facts
            .iter()
            .filter_map(|f| match f {
                SemanticFact::Field { owner, name, mutable } => {
                    Some(format!("{owner}.{name}:{mutable}"))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            fields,
            [
                "Outer.Inner:true",
                "Outer.db:true",
                "User.Age:true",
                "User.Email:true",
                "User.ID:true",
                "User.Name:true",
            ]
        );
    }

    #[test]
    fn facts_gin_routes_require_import_and_receiver() {
        let ef = extract(
            "package main\n\nimport \"github.com/gin-gonic/gin\"\n\nfunc Ping(c *gin.Context) {}\n\nfunc setup(r *gin.Engine) {\n    r.GET(\"/ping\", Ping)\n    r.POST(\"/users\", Ping)\n    r.Handle(\"DELETE\", \"/users/:id\", Ping)\n}\n",
        );
        let regs: Vec<String> = ef
            .facts
            .iter()
            .filter_map(|f| match f {
                SemanticFact::Registration { owner, kind, target } => {
                    Some(format!("{owner}:{kind}:{target}"))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            regs,
            [
                "setup:route:DELETE /users/:id",
                "setup:route:GET /ping",
                "setup:route:POST /users",
            ]
        );
    }

    #[test]
    fn facts_gin_group_prefix_resolves_paths() {
        let ef = extract(
            "package main\n\nimport (\n    \"github.com/gin-gonic/gin\"\n)\n\nfunc H(c *gin.Context) {}\n\nfunc setup() {\n    r := gin.Default()\n    api := r.Group(\"/api\")\n    v1 := api.Group(\"/v1\")\n    r.GET(\"/health\", H)\n    api.GET(\"/users\", H)\n    v1.GET(\"/items\", H)\n}\n",
        );
        let targets: Vec<&str> = ef
            .facts
            .iter()
            .filter_map(|f| match f {
                SemanticFact::Registration { target, .. } => Some(target.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(targets, ["GET /api/users", "GET /api/v1/items", "GET /health"]);
    }

    #[test]
    fn facts_gin_plain_methods_are_not_routes() {
        // no gin import → no route facts, even with get()/post() calls
        let ef = extract(
            "package app\n\nfunc get() {}\n\nfunc run() {\n    r := router.New()\n    r.get(\"/x\")\n    r.GET(\"/x\")\n}\n",
        );
        assert!(
            !ef.facts
                .iter()
                .any(|f| matches!(f, SemanticFact::Registration { .. })),
            "plain methods must not become routes: {:?}",
            ef.facts
                .iter()
                .filter(|f| matches!(f, SemanticFact::Registration { .. }))
                .collect::<Vec<_>>()
        );
        // gin imported but receiver never bound to a gin type → still no route
        let ef = extract(
            "package app\n\nimport \"github.com/gin-gonic/gin\"\n\nfunc run() {\n    var r other.Router\n    r.GET(\"/x\")\n}\n",
        );
        assert!(
            !ef.facts
                .iter()
                .any(|f| matches!(f, SemanticFact::Registration { .. })),
            "unbound receiver must not become routes: {:?}",
            ef.facts
        );
    }

    #[test]
    fn facts_gorilla_mux_routes() {
        let ef = extract(
            "package main\n\nimport \"github.com/gorilla/mux\"\n\nfunc H(w http.ResponseWriter, r *http.Request) {}\n\nfunc setup() *mux.Router {\n    r := mux.NewRouter()\n    r.HandleFunc(\"/items\", H)\n    r.HandleFunc(\"/items/{id}\", H)\n    return r\n}\n",
        );
        let regs: Vec<String> = ef
            .facts
            .iter()
            .filter_map(|f| match f {
                SemanticFact::Registration { kind, target, .. } => {
                    Some(format!("{kind}:{target}"))
                }
                _ => None,
            })
            .collect();
        assert_eq!(regs, ["route:/items", "route:/items/{id}"]);
    }

    #[test]
    fn facts_http_handlefunc_and_gin_use_callbacks() {
        let ef = extract(
            "package main\n\nimport (\n    \"net/http\"\n\n    \"github.com/gin-gonic/gin\"\n)\n\nfunc Legacy(w http.ResponseWriter, r *http.Request) {}\nfunc Logger(c *gin.Context) {}\n\nfunc setup(r *gin.Engine) {\n    r.Use(Logger)\n    http.HandleFunc(\"/legacy\", Legacy)\n}\n",
        );
        let callbacks: Vec<String> = ef
            .facts
            .iter()
            .filter_map(|f| match f {
                SemanticFact::Callback { owner, callback } => {
                    Some(format!("{owner}:{callback}"))
                }
                _ => None,
            })
            .collect();
        assert_eq!(callbacks, ["setup:Legacy", "setup:Logger"]);
    }

    #[test]
    fn facts_gin_import_missing_blocks_http_and_gin_use() {
        // http.HandleFunc with no net/http import local named `http`
        let ef = extract(
            "package app\n\nfunc run() {\n    http.HandleFunc(\"/x\", h)\n}\n",
        );
        assert!(
            !ef.facts
                .iter()
                .any(|f| matches!(f, SemanticFact::Callback { .. })),
            "no import → no callbacks: {:?}",
            ef.facts
        );
    }

    #[test]
    fn facts_deterministic_order() {
        let src = "package main\n\nimport \"github.com/gin-gonic/gin\"\n\ntype User struct {\n    ID int64\n}\n\nfunc Ping(c *gin.Context) {}\n\nfunc setup(r *gin.Engine) {\n    r.GET(\"/ping\", Ping)\n    r.POST(\"/users\", Ping)\n}\n";
        let a = extract(src);
        let b = extract(src);
        assert_eq!(
            serde_json::to_string(&a.facts).unwrap(),
            serde_json::to_string(&b.facts).unwrap()
        );
        // sorted by (owner, family, detail)
        let keys: Vec<(String, String, String)> = a
            .facts
            .iter()
            .map(fact_sort_key)
            .collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted, "facts must be emitted in sorted order");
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

    #[test]
    fn facts_zerolog_style_new_factories() {
        // zerolog `func New(w io.Writer) Logger` + `NewConsoleWriter(...)
        // ConsoleWriter`: package-level New* functions are factories whose
        // target is the result type.
        let ef = extract(
            "package zerolog\n\nfunc New(w io.Writer) Logger { return Logger{} }\nfunc NewConsoleWriter(opts ...func(w *ConsoleWriter)) ConsoleWriter { return ConsoleWriter{} }\nfunc helpers() {}\n",
        );
        let rs = regs(&ef);
        assert!(
            rs.contains(&("New".into(), "factory".into(), "Logger".into())),
            "New factory missing: {rs:?}"
        );
        assert!(
            rs.contains(&(
                "NewConsoleWriter".into(),
                "factory".into(),
                "ConsoleWriter".into()
            )),
            "NewConsoleWriter factory missing: {rs:?}"
        );
        assert!(
            !rs.iter().any(|(o, _, _)| o == "helpers"),
            "plain function must not be a factory: {rs:?}"
        );
    }

    #[test]
    fn facts_package_vars_are_state_and_cobra_builder() {
        // `var` at package level → mutable module state (owner = module
        // symbol); a `func (c *Command) AddCommand(cmds ...*Command)`
        // method makes Command a compositional builder.
        let ef = extract(
            "package main\n\nvar SecretKey = \"dev\"\n\nconst Max = 3\n\ntype Command struct{ sub []*Command }\n\nfunc (c *Command) AddCommand(cmds ...*Command) { c.sub = append(c.sub, cmds...) }\nfunc (c *Command) WithName(n string) *Command { return c }\n",
        );
        let fields: Vec<(String, String, bool)> = ef
            .facts
            .iter()
            .filter_map(|f| match f {
                SemanticFact::Field { owner, name, mutable } => {
                    Some((owner.clone(), name.clone(), *mutable))
                }
                _ => None,
            })
            .collect();
        assert!(
            fields.contains(&("main".into(), "SecretKey".into(), true)),
            "package var state missing: {fields:?}"
        );
        assert!(
            !fields.iter().any(|(_, n, _)| n == "Max"),
            "const must not be state: {fields:?}"
        );
        assert!(
            ef.symbols
                .iter()
                .any(|s| s.name == "main" && s.kind == SymbolKind::Module),
            "module symbol missing: {:?}",
            ef.symbols.iter().map(|s| s.name.as_str()).collect::<Vec<_>>()
        );
        let rs = regs(&ef);
        assert!(
            rs.contains(&("Command".into(), "builder".into(), "Command".into())),
            "AddCommand builder missing: {rs:?}"
        );
    }

    // -------------------------------------------------------------------
    // Wave 11: schema contracts + queue/schedule/plugin surfaces
    // -------------------------------------------------------------------

    #[test]
    fn wave11_go_schema_definition_composition_validation() {
        let ef = extract(
            "import \"encoding/json\"\n\n// Parent has json tags.\ntype Parent struct {\n\tID string `json:\"id\"`\n}\n\ntype User struct {\n\tParent\n\tName string `json:\"name\" validate:\"required\"`\n}\n\nfunc load(data []byte, u *User) error {\n\treturn json.Unmarshal(data, u)\n}\n",
        );
        let schemas: Vec<&SemanticFact> = ef
            .facts
            .iter()
            .filter(|f| matches!(
                f,
                SemanticFact::SchemaDefinition { .. }
                    | SemanticFact::SchemaComposition { .. }
                    | SemanticFact::SchemaValidation { .. }
            ))
            .collect();
        assert!(
            schemas.iter().any(|f| matches!(
                f,
                SemanticFact::SchemaDefinition {   owner, name, .. }if owner == "User" && name == "User"
            )),
            "json-tagged struct must be a SchemaDefinition: {schemas:?}"
        );
        assert!(
            schemas.iter().any(|f| matches!(
                f,
                SemanticFact::SchemaComposition {   owner, name, parent, .. }if owner == "User" && name == "User" && parent == "Parent"
            )),
            "embedded struct must be a SchemaComposition: {schemas:?}"
        );
        assert!(
            schemas.iter().any(|f| matches!(
                f,
                SemanticFact::SchemaValidation {   owner, target, .. }if owner == "User" && target == "User"
            )),
            "validate tag must emit SchemaValidation: {schemas:?}"
        );
        assert!(
            schemas.iter().any(|f| matches!(
                f,
                SemanticFact::SchemaValidation {   owner, target, .. }if owner == "load" && target == "u"
            )),
            "json.Unmarshal must emit SchemaValidation: {schemas:?}"
        );
        // no json/xml import → no schema definition facts
        let ef2 = extract(
            "type Plain struct {\n\tID string `json:\"id\"`\n}\n",
        );
        assert!(
            !ef2.facts.iter().any(|f| matches!(
                f,
                SemanticFact::SchemaDefinition { .. } | SemanticFact::SchemaComposition { .. }
            )),
            "no json import → no schema definition facts: {:?}",
            ef2.facts
        );
    }

    #[test]
    fn wave11_go_queue_schedule_plugin() {
        // nats consumer → SUBSCRIBES.
        let ef = extract(
            "import \"github.com/nats-io/nats.go\"\n\nfunc start(nc *nats.Conn) {\n\tnc.Subscribe(\"orders.created\", handler)\n}\n",
        );
        assert!(
            ef.store_refs.iter().any(|sr| {
                sr.op == StoreOp::Subscribe
                    && sr.store == "nats"
                    && sr.target.as_deref() == Some("orders.created")
            }),
            "nats consumer missing: {:?}",
            ef.store_refs
        );
        // robfig/cron AddFunc → schedule entrypoint.
        let ef2 = extract(
            "import \"github.com/robfig/cron/v3\"\n\nfunc main() {\n\tc := cron.New()\n\tc.AddFunc(\"0 * * * *\", sweep)\n}\n\nfunc sweep() {}\n",
        );
        assert!(
            ef2.entrypoints
                .iter()
                .any(|e| e.kind == "schedule" && e.symbol == "sweep"),
            "cron AddFunc schedule missing: {:?}",
            ef2.entrypoints
        );
        // stdlib plugin.Open → plugin registration.
        let ef3 = extract(
            "import \"plugin\"\n\nfunc load() {\n\tp, err := plugin.Open(\"widgets.so\")\n}\n",
        );
        assert!(
            regs(&ef3).iter().any(|(_, k, t)| k == "plugin" && t == "widgets.so"),
            "plugin.Open missing: {:?}",
            regs(&ef3)
        );
    }

    // trace:v1 id=test.scc.extract.go.decl-header verifies=REQ-SCC-IR exercises=impl.scc.extract.go
    #[test]
// trace:exempt reason=internal-detail
    fn decl_header_is_exact_source_span() {
        let ef = extract(
            "package surface\n\ntype Incident struct {\n\tID string `json:\"id\"`\n}\n\ntype Notifier interface {\n\tNotify(message string) error\n}\n\nfunc (r *Reporter) Summarize(\n\tincidents []*Incident,\n\tlimit int,\n) ([]string, error) {\n\treturn nil, nil\n}\n\nfunc (r *Reporter) Merge(values ...string) string {\n\treturn \"\"\n}\n",
        );
        let inc = find_symbol(&ef, "Incident");
        assert_eq!(inc.decl_header.as_deref(), Some("type Incident struct"));
        let n = find_symbol(&ef, "Notifier");
        assert_eq!(n.decl_header.as_deref(), Some("type Notifier interface"));
        // Receiver, multi-return, and line breaks preserved verbatim.
        let m = find_symbol(&ef, "Reporter.Summarize");
        assert_eq!(
            m.decl_header.as_deref(),
            Some(
                "func (r *Reporter) Summarize(\n\
                 \x09incidents []*Incident,\n\
                 \x09limit int,\n\
                 ) ([]string, error)"
            )
        );
        // The lossy signature drops the receiver.
        assert_eq!(
            m.signature.as_deref(),
            Some("func Summarize(incidents []*Incident, limit int) ([]string, error)")
        );
        let v = find_symbol(&ef, "Reporter.Merge");
        assert_eq!(
            v.decl_header.as_deref(),
            Some("func (r *Reporter) Merge(values ...string) string")
        );
    }

    #[test]
    // trace:v1 id=test.scc.extract.go.field-type verifies=REQ-implement-phase-10-of-scc-x-ripwire-lessons-go-one-hop-receiver-field exercises=impl.scc.extract.go.field-type
    fn field_type_binds_from_struct_and_receiver() {
        let ef = extract(
            r#"
package app

type Order struct{}

func (o *Order) Process() {}

type Invoice struct{}

func (i *Invoice) Process() {}

type Svc struct {
	repo  *Order
	owned *Order
}

func (s *Svc) Run() {
	s.owned.Process()
}
"#,
        );
        assert!(
            ef.type_binds
                .iter()
                .any(|b| b.scope == "Svc" && b.name == "repo" && b.type_name == "Order"),
            "struct field bind missing: {:?}",
            ef.type_binds
        );
        assert!(
            ef.type_binds
                .iter()
                .any(|b| b.scope == "Svc" && b.name == "owned" && b.type_name == "Order"),
            "owned field bind missing: {:?}",
            ef.type_binds
        );
        assert!(
            ef.type_binds
                .iter()
                .any(|b| b.scope == "Svc.Run" && b.name == "s" && b.type_name == "Svc"),
            "receiver bind missing: {:?}",
            ef.type_binds
        );
        assert!(
            !ef.type_binds
                .iter()
                .any(|b| b.type_name == "Process" || b.name == "s" && b.scope == "Svc"),
            "must not bind methods as fields: {:?}",
            ef.type_binds
        );
        let mixed = extract(
            r#"
package app
type Order struct{}
func (o *Order) Process() {}
type Invoice struct{}
func (i *Invoice) Process() {}
type Svc struct { owned *Order }
func (s *Svc) Run() {
	s.owned = &Invoice{}
	s.owned.Process()
}
"#,
        );
        let types: Vec<_> = mixed
            .type_binds
            .iter()
            .filter(|b| b.scope == "Svc" && b.name == "owned")
            .map(|b| b.type_name.as_str())
            .collect();
        assert!(
            types.contains(&"Order") && types.contains(&"Invoice"),
            "assignment tombstone fuel missing: {types:?}"
        );
        let same = extract(
            r#"
package app
type Order struct{}
func (o *Order) Process() {}
type Svc struct { owned *Order }
func (s *Svc) Run() {
	s.owned = &Order{}
	s.owned.Process()
}
"#,
        );
        let same_types: Vec<_> = same
            .type_binds
            .iter()
            .filter(|b| b.scope == "Svc" && b.name == "owned")
            .map(|b| b.type_name.as_str())
            .collect();
        assert!(
            same_types.iter().all(|t| *t == "Order") && !same_types.is_empty(),
            "same-type assignment must stay unique Order: {same_types:?}"
        );
    }

    #[test]
    // trace:v1 id=test.scc.extract.go.local-type verifies=REQ-implement-phase-15-of-scc-x-ripwire-lessons-go-and-rust-extract-time exercises=impl.scc.extract.go.local-type
    fn local_type_binds_from_short_var_and_params() {
        let ef = extract(
            r#"
package app
type Order struct{}
func (o *Order) Process() {}
type Invoice struct{}
func (i *Invoice) Process() {}
func handle(x *Order) {
	y := &Order{}
	y.Process()
	x.Process()
	y.inner.Process()
}
func mixed() {
	z := &Order{}
	z = &Invoice{}
	z.Process()
}
func factory() {
	x := MakeOrder()
	x.Process()
}
"#,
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
            "short-var bind missing: {:?}",
            ef.type_binds
        );
        let z: Vec<_> = ef
            .type_binds
            .iter()
            .filter(|b| b.scope == "mixed" && b.name == "z")
            .map(|b| b.type_name.as_str())
            .collect();
        assert!(
            z.contains(&"Order") && z.contains(&"Invoice"),
            "conflicting local assignment must tombstone fuel: {z:?}"
        );
        assert!(
            !ef.type_binds
                .iter()
                .any(|b| b.scope == "factory" && b.name == "x"),
            "opaque factory call must not mint a type bind: {:?}",
            ef.type_binds
        );
    }

    #[test]
    // trace:v1 id=test.scc.extract.go.fn-alias verifies=REQ-implement-phase-25-of-scc-x-ripwire-lessons-absorb-extract-time-funct exercises=impl.scc.extract.go.fn-alias
    fn function_alias_binds_from_ident_literal_and_clobber() {
        let ef = extract(
            r#"
package app
func helper() {}
func other() {}
func run() {
	f := helper
	f()
}
func mixed() {
	g := helper
	g = other
	g()
}
func lam() {
	h := func() {}
	h()
}
"#,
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
            "func literal must tombstone: {:?}",
            ef.fn_binds
        );
    }

    #[test]
    // trace:v1 id=test.scc.extract.go.type-assert verifies=REQ-implement-phase-16-of-scc-x-ripwire-lessons-extract-time-type-asserti exercises=impl.scc.extract.go.type-assert
    fn type_assert_and_conversion_binds() {
        let ef = extract(
            r#"
package app
type Order struct{}
func (o *Order) Process() {}
type Invoice struct{}
func (i *Invoice) Process() {}
func handle(v any) {
	x := v.(*Order)
	x.Process()
	y := Order(v)
	y.Process()
}
func mixed(v any) {
	z := v.(*Order)
	z = v.(*Invoice)
	z.Process()
}
func indexed(fs []func(int), i int) {
	w := fs[i](3)
	w.Process()
}
"#,
        );
        assert!(
            ef.type_binds
                .iter()
                .any(|b| b.scope == "handle" && b.name == "x" && b.type_name == "Order"),
            "type assertion bind missing: {:?}",
            ef.type_binds
        );
        assert!(
            ef.type_binds
                .iter()
                .any(|b| b.scope == "handle" && b.name == "y" && b.type_name == "Order"),
            "type conversion bind missing: {:?}",
            ef.type_binds
        );
        let z: Vec<_> = ef
            .type_binds
            .iter()
            .filter(|b| b.scope == "mixed" && b.name == "z")
            .map(|b| b.type_name.as_str())
            .collect();
        assert!(
            z.contains(&"Order") && z.contains(&"Invoice"),
            "conflicting assertion must tombstone fuel: {z:?}"
        );
        assert!(
            !ef.type_binds
                .iter()
                .any(|b| b.scope == "indexed" && b.name == "w"),
            "index-then-call must not mint a type bind: {:?}",
            ef.type_binds
        );
    }

    #[test]
    // trace:v1 id=test.scc.extract.go.issue65-sql-boundaries verifies=REQ-SCC-IR exercises=impl.scc.extract.go
    fn issue65_sql_keyword_word_boundaries() {
        let ef = extract(
            "package app\n\nfunc run(db *sql.DB) {\n    db.Query(\"SELECT from_date FROM users\")\n    db.Exec(\"WITH updated_rows AS (SELECT id FROM events) SELECT * FROM updated_rows\")\n}\n",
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
