//! Call-site token columns (issue #34).
//!
//! Extractors record the callee token's 0-based UTF-8 byte column on each
//! [`crate::model::Call`]; semantic resolvers query that exact call site.
//! This module also provides a parse-once fallback for legacy evidence
//! written before columns were stored, and converts byte columns to the
//! UTF-16 code units LSP positions use.

use tree_sitter::{Language, Node, Parser};

/// 0-based UTF-8 byte column of the callee token for a Python call's
/// `function` node (`m` in `a.m()`, `helper` in `helper()`).
// trace:exempt reason=internal-detail
pub(crate) fn python_token_column(function: Node<'_>) -> u32 {
    let token = if function.kind() == "attribute" {
        function
            .child_by_field_name("attribute")
            .unwrap_or(function)
    } else {
        function
    };
    token.start_position().column as u32
}

/// 0-based UTF-8 byte column of the callee token for a TypeScript/JavaScript
/// call's `function` node (`m` in `a.m()`, `helper` in `helper()`).
// trace:exempt reason=internal-detail
pub(crate) fn typescript_token_column(function: &Node<'_>) -> u32 {
    let token = if function.kind() == "member_expression" {
        function.child_by_field_name("property").unwrap_or(*function)
    } else {
        *function
    };
    token.start_position().column as u32
}

/// Convert a 0-based UTF-8 byte column on `line` to LSP UTF-16 code units.
// trace:exempt reason=internal-detail
pub(crate) fn utf16_column(line: &str, byte_column: u32) -> usize {
    let mut end = (byte_column as usize).min(line.len());
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    line[..end].encode_utf16().count()
}

/// One extracted call site as seen by the legacy column fallback.
#[derive(Debug, Clone)]
struct CallSite {
    line: u32,
    callee: String,
    byte_column: u32,
}

/// Call sites parsed once per source file. Used only when evidence was
/// written before call columns were recorded (old stores, hand-seeded
/// fixtures); new extraction carries `start_column` directly.
// trace:exempt reason=internal-detail
pub(crate) struct CallSiteIndex {
    sites: Vec<CallSite>,
}

// trace:exempt reason=internal-detail
impl CallSiteIndex {
    // trace:exempt reason=internal-detail
    pub(crate) fn python(source: &str) -> Option<Self> {
        Self::parse(
            source,
            tree_sitter_python::LANGUAGE.into(),
            "call",
            "attribute",
            "attribute",
            crate::python::collapse,
        )
    }

    // trace:exempt reason=internal-detail
    pub(crate) fn typescript(source: &str, tsx: bool) -> Option<Self> {
        let language: Language = if tsx {
            tree_sitter_typescript::LANGUAGE_TSX.into()
        } else {
            tree_sitter_typescript::LANGUAGE_TYPESCRIPT.into()
        };
        Self::parse(
            source,
            language,
            "call_expression",
            "member_expression",
            "property",
            crate::typescript::normalize_callee,
        )
    }

    // trace:exempt reason=internal-detail
    fn parse(
        source: &str,
        language: Language,
        call_kind: &str,
        token_kind: &str,
        token_field: &str,
        normalize: fn(&str) -> String,
    ) -> Option<Self> {
        let mut parser = Parser::new();
        parser.set_language(&language).ok()?;
        let tree = parser.parse(source, None)?;
        let mut sites = Vec::new();
        let mut stack = vec![tree.root_node()];
        while let Some(node) = stack.pop() {
            if node.kind() == call_kind {
                if let Some(function) = node.child_by_field_name("function") {
                    if let Ok(raw) = function.utf8_text(source.as_bytes()) {
                        let callee = normalize(raw);
                        if !callee.is_empty() {
                            let token = if function.kind() == token_kind {
                                function.child_by_field_name(token_field).unwrap_or(function)
                            } else {
                                function
                            };
                            sites.push(CallSite {
                                line: node.start_position().row as u32 + 1,
                                callee,
                                byte_column: token.start_position().column as u32,
                            });
                        }
                    }
                }
            }
            let mut cursor = node.walk();
            let children: Vec<Node> = node.children(&mut cursor).collect();
            for child in children.into_iter().rev() {
                stack.push(child);
            }
        }
        Some(Self { sites })
    }

    /// Byte column of the `occurrence`-th same-callee call on `line`.
    /// Exact normalized-callee matches win; a bare-method-name match is the
    /// fallback when the recorded callee differs in receiver spelling.
    // trace:exempt reason=internal-detail
    pub(crate) fn byte_column(&self, line: u32, callee: &str, occurrence: usize) -> Option<u32> {
        let exact_on_line = self
            .sites
            .iter()
            .any(|s| s.line == line && s.callee == callee);
        if exact_on_line {
            return self
                .sites
                .iter()
                .filter(|s| s.line == line && s.callee == callee)
                .nth(occurrence)
                .map(|s| s.byte_column);
        }
        let needle = callee.rsplit('.').next().unwrap_or(callee);
        if needle.is_empty() {
            return None;
        }
        self.sites
            .iter()
            .filter(|s| s.line == line && s.callee.rsplit('.').next() == Some(needle))
            .nth(occurrence)
            .map(|s| s.byte_column)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    // trace:exempt reason=unit-test
    fn python_index_selects_own_call_site() {
        let src = "def f(a, b):\n    return a.m() + b.m()\n";
        let index = CallSiteIndex::python(src).unwrap();
        assert_eq!(index.byte_column(2, "a.m", 0), Some(13));
        assert_eq!(index.byte_column(2, "b.m", 0), Some(21));

        let twice = "def f(a):\n    return a.m() + a.m()\n";
        let index = CallSiteIndex::python(twice).unwrap();
        assert_eq!(index.byte_column(2, "a.m", 0), Some(13));
        assert_eq!(index.byte_column(2, "a.m", 1), Some(21));
    }

    #[test]
    // trace:exempt reason=unit-test
    fn python_index_ignores_trailing_comment() {
        let src = "def f(a):\n    return a.m()  # m is documented in m.md\n";
        let index = CallSiteIndex::python(src).unwrap();
        assert_eq!(index.byte_column(2, "a.m", 0), Some(13));
    }

    #[test]
    // trace:exempt reason=unit-test
    fn typescript_index_selects_own_call_site() {
        let src = "function f(a: A, b: B) {\n  return a.m() + b.m();\n}\n";
        let index = CallSiteIndex::typescript(src, false).unwrap();
        assert_eq!(index.byte_column(2, "a.m", 0), Some(11));
        assert_eq!(index.byte_column(2, "b.m", 0), Some(19));
    }

    #[test]
    // trace:exempt reason=unit-test
    fn utf16_column_converts_non_ascii_prefix() {
        let line = "café = 1; target()";
        // `target` starts at UTF-8 byte 11, UTF-16 code unit 10.
        assert_eq!(utf16_column(line, 11), 10);
        // Astral characters are two UTF-16 code units each.
        let emoji = "😀 target()";
        assert_eq!(emoji.find("target").unwrap(), 5);
        assert_eq!(utf16_column(emoji, 5), 3);
    }

    #[test]
    // trace:exempt reason=unit-test
    fn token_columns_point_at_method_name() {
        let src = "const café = 1; target();\n";
        let index = CallSiteIndex::typescript(src, false).unwrap();
        // `target` starts at UTF-8 byte 17 (café is two bytes for é).
        assert_eq!(index.byte_column(1, "target", 0), Some(17));
        assert_eq!(utf16_column(src.trim_end(), 17), 16);
    }
}
