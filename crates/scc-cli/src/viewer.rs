//! Web viewer, architecture diagram, and snap-bitmap recipe
//! (SPEC-SCC-VIEWER): human-readable HTML over the live store, a
//! deterministic Mermaid/SVG diagram from the L1 architecture layer, and
//! the repo-map text plus pinned Pillow recipe behind `scc snap`.
//!
//! The viewer reuses `httpd.rs` routing and the loopback gate; the diagram
//! reuses the `export_ccg` L1 filter; the snap recipe carries the same map
//! text the CLI prints. One IR, three surfaces.


/// Diagram model + Mermaid/SVG rendering live in the engine
/// (`scc_engine::diagram`) so every transport renders the same bytes.
/// This module re-exports the engine implementation; the CLI only parses
/// args and prints.
pub use scc_engine::diagram::{DiagramEdge, DiagramModel, DiagramNode};
pub use scc_engine::diagram::{
    MAX_DIAGRAM_NODES, MAX_EDGES_PER_NODE, build_diagram_model, render_mermaid, render_svg,
};

/// The repo-map text behind `scc snap`: overview line plus component
/// lines plus surface symbol names. Same text the CLI prints; the PNG
/// recipe renders exactly these bytes.
// trace:v1 id=impl.crates-scc-cli-src-viewer.map-text work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub fn map_text(store: &scc_store::Store, max_chars: usize) -> crate::Result<String> {
    let repo = store.repository();
    let mut lines = vec![format!("SCC REPO MAP: {} ({})", repo.name, repo.id)];
    let mut comps = store.components()?;
    comps.sort_by(|a, b| a.name.cmp(&b.name));
    for c in &comps {
        lines.push(format!("[{}] {}", c.kind, c.name));
    }
    let mut syms = store.all_entities()?;
    syms.sort_by(|a, b| a.name.cmp(&b.name));
    for e in syms.iter().filter(|e| e.kind == "symbol").take(400) {
        lines.push(format!("  {} {}", e.kind, e.name));
    }
    let mut out = lines.join("\n");
    if let Some((idx, _)) = out.char_indices().nth(max_chars) {
        out.truncate(idx);
    }
    Ok(out)
}

/// Pinned Pillow recipe rendering `map_text` bytes to PNG. Grid: 8px
/// cols and 16px rows on a 1568px canvas (196 chars per row), height
/// padded to a multiple of 28px (vision patch alignment).
// trace:v1 id=impl.crates-scc-cli-src-viewer.snap-recipe work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub fn snap_recipe() -> &'static str {
    concat!(
        "from PIL import Image, ImageDraw, ImageFont\n",
        "import sys\n",
        "COLS, ROW_H, WIDTH = 196, 16, 1568\n",
        "FONTS = (\"DejaVuSansMono.ttf\", \"/System/Library/Fonts/Supplemental/Courier New.ttf\", \"/System/Library/Fonts/Menlo.ttc\")\n",
        "def load_font(size=16):\n",
        "    for spec in FONTS:\n",
        "        try:\n",
        "            return ImageFont.truetype(spec, size)\n",
        "        except Exception:\n",
        "            continue\n",
        "    return ImageFont.load_default(size=size)\n",
        "def snap(text, out):\n",
        "    font = load_font()\n",
        "    rows = text.splitlines()\n",
        "    h = max(28, ((len(rows) * ROW_H + 27) // 28) * 28)\n",
        "    img = Image.new(\"RGB\", (WIDTH, h), \"white\")\n",
        "    d = ImageDraw.Draw(img)\n",
        "    for i, line in enumerate(rows):\n",
        "        d.text((4, i * ROW_H), line[:COLS], font=font, fill=\"black\")\n",
        "    img.save(out)\n",
        "if __name__ == \"__main__\":\n",
        "    snap(open(sys.argv[1]).read(), sys.argv[2])\n",
    )
}

/// Honesty line: text tokens (chars divided by 4) versus PNG image
/// tokens (Anthropic pixel formula at the snapped canvas size).
// trace:v1 id=impl.crates-scc-cli-src-viewer.token-estimate work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub fn token_estimate(map_chars: usize, rows: usize) -> (usize, usize) {
    let text_tokens = map_chars / 4;
    let h = (rows.max(1) * 16).div_ceil(28) * 28;
    let image_tokens = 1568 * h / 750;
    (text_tokens, image_tokens)
}

// trace:v1 id=impl.crates-scc-cli-src-viewer.page-html-esc work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// trace:exempt reason=internal-helper
fn percent_encode_path(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[(b >> 4) as usize] as char);
            out.push(HEX[(b & 0x0f) as usize] as char);
        }
    }
    out
}

/// Minimal page shell: no framework, no build step, loopback only.
// trace:v1 id=impl.crates-scc-cli-src-viewer.page-shell work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub fn page(title: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>{}</title><style>body{{font-family:sans-serif;max-width:1100px;margin:2em auto;padding:0 1em}}nav a{{margin-right:1em}}pre{{background:#f4f4f4;padding:1em;overflow:auto}}table{{border-collapse:collapse}}td,th{{border:1px solid #ccc;padding:.3em .6em;text-align:left}}</style></head><body><nav><a href=\"/\">overview</a><a href=\"/components\">components</a><a href=\"/flows\">flows</a><a href=\"/diagram\">diagram</a><a href=\"/panels\">panels</a><form style=\"display:inline\" action=\"/search\"><input name=\"q\" placeholder=\"search\"></form></nav><h1>{}</h1>{}<hr><p><small>served by scc view (loopback only)</small></p></body></html>",
        esc(title),
        esc(title),
        body
    )
}

/// Overview page from live store reads.
// trace:v1 id=impl.crates-scc-cli-src-viewer.overview-page work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub fn overview_page(store: &scc_store::Store) -> crate::Result<String> {
    let repo = store.repository();
    let stats = store.stats().unwrap_or_default();
    let mut keys: Vec<&String> = stats.keys().collect();
    keys.sort();
    let mut rows = String::new();
    for k in keys {
        rows.push_str(&format!("<tr><td>{}</td><td>{}</td></tr>", esc(k), stats[k]));
    }
    let stale = crate::stale_paths(store).unwrap_or_default();
    let fresh = if stale.is_empty() {
        "<p>freshness: CURRENT</p>".to_string()
    } else {
        format!("<p>freshness: STALE - {} file(s) changed</p>", stale.len())
    };
    let body = format!(
        "<p>repo {} ({})</p>{fresh}<table>{rows}</table>{}",
        esc(&repo.name),
        esc(&repo.id),
        plugin_panels_html(store)?
    );
    Ok(page(&format!("SCC: {}", repo.name), &body))
}

// trace:exempt reason=internal-detail
fn plugin_panels_html(store: &scc_store::Store) -> crate::Result<String> {
    let config = crate::load_config(&store.root)?;
    let (panels, notes) = scc_engine::plugins::viewer_panels(&store.root, &config)
        .map_err(|e| crate::CliError::Other(e.to_string()))?;
    if panels.is_empty() && notes.is_empty() {
        return Ok(String::new());
    }
    let mut out = String::from("<section id=\"plugin-panels\"><h2>Plugin panels</h2>");
    for panel in panels {
        let id = panel.get("id").and_then(|v| v.as_str()).unwrap_or("");
        let plugin = panel.get("plugin").and_then(|v| v.as_str()).unwrap_or("");
        let title = panel.get("title").and_then(|v| v.as_str()).unwrap_or(id);
        let html = panel.get("html").and_then(|v| v.as_str()).unwrap_or("");
        out.push_str(&format!(
            "<article class=\"plugin-panel\" data-plugin=\"{}\" data-panel=\"{}\"><h3>{}</h3>{}</article>",
            esc(plugin),
            esc(id),
            esc(title),
            html
        ));
    }
    for note in notes {
        out.push_str(&format!("<p><small>plugin panel: {}</small></p>", esc(&note)));
    }
    out.push_str("</section>");
    Ok(out)
}

// trace:exempt reason=internal-detail
fn panels_page(store: &scc_store::Store) -> crate::Result<String> {
    let body = plugin_panels_html(store)?;
    let body_str: &str = if body.is_empty() {
        "<p>no plugin panels</p>"
    } else {
        body.as_str()
    };
    Ok(page("Plugin panels", body_str))
}

/// Component list page.
// trace:v1 id=impl.crates-scc-cli-src-viewer.components-page work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub fn components_page(store: &scc_store::Store) -> crate::Result<String> {
    let mut comps = store.components()?;
    comps.sort_by(|a, b| a.name.cmp(&b.name));
    let mut body = String::from("<ul>");
    for c in comps {
        body.push_str(&format!(
            "<li><a href=\"/components/{}\">{} [{}]</a></li>",
            percent_encode_path(&c.id),
            esc(&c.name),
            esc(&c.kind)
        ));
    }
    body.push_str("</ul>");
    Ok(page("Components", &body))
}

/// Component detail page; None when the id is unknown.
// trace:v1 id=impl.crates-scc-cli-src-viewer.component-detail work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub fn component_detail_page(store: &scc_store::Store, id: &str) -> crate::Result<Option<String>> {
    for c in store.components()? {
        if c.id == id {
            let body = format!(
                "<p>[{}] {}</p><pre>{}</pre><h2>evidence</h2><pre>{}</pre>",
                esc(&c.kind),
                esc(&c.name),
                esc(&serde_json::to_string_pretty(&c.attributes).unwrap_or_default()),
                esc(&serde_json::to_string_pretty(&c.evidence).unwrap_or_default())
            );
            return Ok(Some(page(&c.name, &body)));
        }
    }
    Ok(None)
}

/// Flow list page.
// trace:v1 id=impl.crates-scc-cli-src-viewer.flow-pages work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub fn flows_page(store: &scc_store::Store) -> crate::Result<String> {
    let mut flows = store.flows()?;
    flows.sort_by(|a, b| a.name.cmp(&b.name));
    let mut body = String::from("<ul>");
    for f in flows {
        body.push_str(&format!(
            "<li><a href=\"/flows/{}\">{} [{}]</a></li>",
            percent_encode_path(&f.id),
            esc(&f.name),
            esc(crate::flow_kind_str(&f.kind))
        ));
    }
    body.push_str("</ul>");
    Ok(page("Flows", &body))
}

/// Flow detail page; None when the id is unknown.
// trace:v1 id=impl.crates-scc-cli-src-viewer.flow-detail work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub fn flow_detail_page(store: &scc_store::Store, id: &str) -> crate::Result<Option<String>> {
    for f in store.flows()? {
        if f.id == id {
            let mut steps = f.steps.clone();
            steps.sort_by_key(|s| s.order);
            let mut body = format!(
                "<p>[{}] {}</p><ol>",
                esc(crate::flow_kind_str(&f.kind)),
                esc(&f.name)
            );
            for s in steps {
                body.push_str(&format!("<li>{}: {}</li>", esc(&s.actor), esc(&s.operation)));
            }
            body.push_str("</ol>");
            return Ok(Some(page(&f.name, &body)));
        }
    }
    Ok(None)
}

/// Lexical search page reusing the store FTS path.
// trace:v1 id=impl.crates-scc-cli-src-viewer.search-page work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub fn search_page(store: &scc_store::Store, q: &str) -> crate::Result<String> {
    let mut body = format!("<p>query: {}</p>", esc(q));
    if !q.is_empty() {
        let mut entities = store.search_entities(q, 20)?;
        let mut symbols = store.search_symbols(q, 20)?;
        if entities.is_empty() && symbols.is_empty() {
            entities = store.search_entities_like(q, 20)?;
            symbols = store.search_symbols_like(q, 20)?;
        }
        body.push_str("<h2>entities</h2><ul>");
        for e in &entities {
            body.push_str(&format!(
                "<li>{} [{}]</li>",
                esc(&e.name),
                esc(&e.kind)
            ));
        }
        body.push_str("</ul><h2>symbols</h2><ul>");
        for (name, signature, kind, file, line) in &symbols {
            body.push_str(&format!(
                "<li>{} [{}] — {}:{} <code>{}</code></li>",
                esc(name),
                esc(kind),
                esc(file),
                line,
                esc(signature)
            ));
        }
        body.push_str("</ul>");
    }
    Ok(page("Search", &body))
}

/// Diagram page: inline SVG plus copyable Mermaid source.
// trace:v1 id=impl.crates-scc-cli-src-viewer.diagram-page work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub fn diagram_page(store: &scc_store::Store) -> crate::Result<String> {
    // Same default as `scc diagram`: component graph only. Flow detail has
    // its own page (`/flows`); `--flows` is the CLI opt-in.
    let model = build_diagram_model(store, false).map_err(|e| crate::CliError::Other(e.to_string()))?;
    let svg = render_svg(&model);
    let mermaid = render_mermaid(&model);
    let body = format!(
        "<p>{} nodes, {} edges (caps: {}/{}); flow step detail on <a href=\"/flows\">/flows</a></p>{}<h2>mermaid</h2><pre>{}</pre>",
        model.nodes.len(),
        model.edges.len(),
        MAX_DIAGRAM_NODES,
        MAX_EDGES_PER_NODE,
        svg,
        esc(&mermaid)
    );
    Ok(page("Diagram", &body))
}

/// Viewer route predicate: exact pages plus `/components/<id>`,
/// `/flows/<id>`, and `/search` with query string.
// trace:v1 id=impl.crates-scc-cli-src-viewer.is-viewer-path work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub fn is_viewer_path(url: &str) -> bool {
    let path = url.split('?').next().unwrap_or(url);
    path == "/"
        || path == "/components"
        || path == "/flows"
        || path == "/diagram"
        || path == "/search"
        || path == "/panels"
        || path.starts_with("/components/")
        || path.starts_with("/flows/")
}

/// Serve one viewer route: (status, HTML body). Query strings honored on
/// `/search?q=`; unknown ids yield 404, render failures 500 with escaped HTML.
// trace:v1 id=impl.crates-scc-cli-src-viewer.serve-viewer work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
pub fn serve_viewer(store: &scc_store::Store, url: &str) -> (u16, String) {
    // trace:exempt reason=internal-helper
    fn page_or_error(result: crate::Result<String>) -> (u16, String) {
        match result {
            Ok(html) => (200, html),
            Err(e) => (
                500,
                page("Error", &format!("<pre>error: {}</pre>", esc(&e.to_string()))),
            ),
        }
    }
    let (path, query) = match url.split_once('?') {
        Some((p, q)) => (p, q),
        None => (url, ""),
    };
    let q = query
        .split('&')
        .find_map(|kv| kv.strip_prefix("q="))
        .map(percent_decode_query)
        .unwrap_or_default();
    match path {
        "/" => page_or_error(overview_page(store)),
        "/components" => page_or_error(components_page(store)),
        "/flows" => page_or_error(flows_page(store)),
        "/diagram" => page_or_error(diagram_page(store)),
        "/search" => page_or_error(search_page(store, &q)),
        "/panels" => page_or_error(panels_page(store)),
        p if p.starts_with("/components/") => {
            let id = percent_decode_path(p.trim_start_matches("/components/"));
            match component_detail_page(store, &id) {
                Ok(Some(html)) => (200, html),
                Ok(None) => (404, page("Not found", "<p>unknown component</p>")),
                Err(e) => page_or_error(Err(e)),
            }
        }
        p if p.starts_with("/flows/") => {
            let id = percent_decode_path(p.trim_start_matches("/flows/"));
            match flow_detail_page(store, &id) {
                Ok(Some(html)) => (200, html),
                Ok(None) => (404, page("Not found", "<p>unknown flow</p>")),
                Err(e) => page_or_error(Err(e)),
            }
        }
        _ => (404, page("Not found", "<p>no such viewer route</p>")),
    }
}

/// Percent-decoding for route ids and `q=` values. Decodes bytes first and
/// converts to UTF-8 (so `%C3%A9` is `é`), keeps invalid `%` escapes literal
/// (never NUL), and treats `+` as space only in query values.
// trace:v1 id=impl.crates-scc-cli-src-viewer.percent-decode work=WORK-SCC-VIEWER satisfies=SPEC-SCC-VIEWER
fn percent_decode_with(s: &str, plus_as_space: bool) -> String {
    // trace:exempt reason=internal-helper
    fn hex(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == b'%' && i + 2 < bytes.len() {
            if let (Some(hi), Some(lo)) = (hex(bytes[i + 1]), hex(bytes[i + 2])) {
                out.push(hi * 16 + lo);
                i += 3;
                continue;
            }
        }
        if plus_as_space && b == b'+' {
            out.push(b' ');
        } else {
            out.push(b);
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// trace:exempt reason=internal-helper
fn percent_decode_path(s: &str) -> String {
    percent_decode_with(s, false)
}

// trace:exempt reason=internal-helper
fn percent_decode_query(s: &str) -> String {
    percent_decode_with(s, true)
}

#[cfg(test)]
mod tests {
// trace:exempt reason=unit-test
    use super::*;

    #[test]
    // trace:exempt reason=unit-test
    fn token_estimate_matches_pixel_formula() {
        let (text, img) = token_estimate(40000, 250);
        assert_eq!(text, 10000);
        assert_eq!(img, 1568 * (250_usize * 16).div_ceil(28) * 28 / 750);
    }

    #[test]
    // trace:exempt reason=unit-test
    fn labels_truncate_without_panic() {
        assert_eq!(scc_engine::diagram::truncate_label("abc", 10), "abc");
        assert!(scc_engine::diagram::truncate_label("abcdefghij", 5).ends_with("..."));
        let unicode = scc_engine::diagram::truncate_label("日本語日本語日本語", 10);
        assert_eq!(unicode, "日本...");
        assert_eq!(esc("<a>&"), "&lt;a&gt;&amp;");
    }

    #[test]
    // trace:exempt reason=unit-test
    fn overview_page_renders_plugin_panels() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("repo");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("main.py"), "def hi():\n    return 1\n").unwrap();
        let plugdir = root.join(".scc").join("plugins").join("acme.panel");
        std::fs::create_dir_all(&plugdir).unwrap();
        std::fs::write(
            plugdir.join("scc-plugin.toml"),
            "[plugin]\nid = \"acme.panel\"\nname = \"P\"\nversion = \"1.0.0\"\napi = \"1\"\noperations = [\"viewer.panel\"]\n\n[runtime]\ncommand = [\"python3\", \"plugin.py\"]\n\n[extensions]\n\"viewer-panel:acme.panel\" = {priority=1}\n\n[permissions]\nrepo_read = true\n",
        )
        .unwrap();
        std::fs::write(
            plugdir.join("plugin.py"),
            "import json\nprint(json.dumps({'output': {'title': 'Taint', 'html': '<p>panel-body</p>'}}))\n",
        )
        .unwrap();
        std::fs::write(
            root.join(".scc").join("config.yaml"),
            "schema: 1\nplugins:\n  enabled:\n    - acme.panel\n",
        )
        .unwrap();
        scc_engine::index::full(&root, &scc_indexer::Config::default()).unwrap();
        let store = scc_engine::workspace::open_store(&root).unwrap();
        let html = overview_page(&store).unwrap();
        assert!(html.contains("panel-body"), "overview must render plugin panels: {html}");
        assert!(html.contains("Taint"), "panel title rendered: {html}");
        let (status, body) = serve_viewer(&store, "/");
        assert_eq!(status, 200);
        assert!(body.contains("panel-body"), "{body}");
        let (status, body) = serve_viewer(&store, "/panels");
        assert_eq!(status, 200);
        assert!(body.contains("panel-body"), "{body}");
    }

    #[test]
    // trace:exempt reason=unit-test
    fn percent_decode_handles_utf8_and_invalid_escapes() {
        assert_eq!(percent_decode_path("%C3%A9+%ZZ%"), "é+%ZZ%");
        assert_eq!(percent_decode_query("a+b%20c"), "a b c");
    }

    #[test]
    // trace:exempt reason=unit-test
    fn path_ids_are_percent_encoded() {
        assert_eq!(
            percent_encode_path("web/src:café"),
            "web%2Fsrc%3Acaf%C3%A9"
        );
    }

    #[test]
    // trace:exempt reason=unit-test
    fn empty_snap_uses_valid_height_and_real_font() {
        let (text, img) = token_estimate(0, 0);
        assert_eq!(text, 0);
        assert_eq!(img, 1568 * 28 / 750);
        let recipe = snap_recipe();
        assert!(recipe.contains("/System/Library/Fonts/Menlo.ttc"));
        assert!(!recipe.contains("/System/Library/Fonts/Supplemental/Menlo.ttf"));
        assert!(recipe.contains("max(28,"));
    }

    #[test]
    // trace:exempt reason=unit-test
    fn map_text_truncates_on_char_boundary() {
        let dir = tempfile::TempDir::new().unwrap();
        let root = dir.path().join("répo-café-日本語");
        std::fs::create_dir_all(&root).unwrap();
        let store = scc_store::Store::open(&root.join("scc.db"), &root).unwrap();
        let text = super::map_text(&store, 30).unwrap();
        assert_eq!(text.chars().count(), 30);
    }
}
