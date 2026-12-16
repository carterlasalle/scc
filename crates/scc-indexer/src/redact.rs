//! Secret detection and redaction (docs/SECURITY.md §4, SCC-220).
//!
//! SCC never persists file contents, but config values could still leak into
//! extracted attributes. This module scans env/config-style values and
//! ensures only references (variable names) are stored, never values.

/// Heuristic secret-value classifiers. `None` = not secret.
// trace:v1 id=impl.scc.index.redact.classify-secret work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub fn classify_secret(key: &str, value: &str) -> bool {
    let k = key.to_ascii_lowercase();
    let key_hint = ["password", "passwd", "secret", "token", "api_key", "apikey", "access_key", "private_key", "client_secret", "auth"]
        .iter()
        .any(|h| k.contains(h));
    if key_hint {
        return true;
    }
    // Generic value patterns for well-known formats even with neutral keys.
    let v = value.trim();
    v.starts_with("sk-") // OpenAI-style
        || v.starts_with("ghp_") // GitHub PAT
        || v.starts_with("gho_")
        || v.starts_with("xoxb-") // Slack
        || v.starts_with("AKIA") // AWS access key
        || v.starts_with("postgres://") || v.starts_with("postgresql://") || v.starts_with("mysql://") || v.starts_with("mongodb://") || v.starts_with("redis://") // DSN with credentials
        || (v.starts_with("-----BEGIN") && v.contains("PRIVATE KEY"))
}

/// Redact a config value for any persisted attribute. Keeps type shape for
/// booleans/numbers, masks strings.
pub fn redact_value(value: &str) -> String {
    if value.is_empty() {
        return String::new();
    }
    let masked = "***REDACTED***";
    if value.len() <= 8 {
        masked.to_string()
    } else {
        let head: String = value.chars().take(2).collect();
        format!("{head}…{masked}")
    }
}

/// Parse the value side of a `.env` assignment: quoted values keep `#`
/// inside quotes, unquoted values drop inline ` #` comments, and a trailing
/// comment after a closing quote is ignored. Unclosed quotes keep the content
/// after the quote so secret classification can still see the value.
// trace:v1 id=impl.scc.index.redact.parse-env-value work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
fn parse_env_value(raw: &str) -> String {
    let v = raw.trim();
    if v.is_empty() {
        return String::new();
    }
    let bytes = v.as_bytes();
    let quote = bytes[0];
    if quote == b'"' || quote == b'\'' {
        let inner = &v[1..];
        let mut escaped = false;
        let mut end = None;
        for (i, b) in inner.bytes().enumerate() {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == quote {
                end = Some(i);
                break;
            }
        }
        return match end {
            Some(i) => inner[..i].to_string(),
            None => inner.to_string(),
        };
    }
    // Unquoted value: inline comment starts at whitespace followed by `#`.
    let mut cut = v.len();
    for i in 1..bytes.len() {
        if bytes[i] == b'#' && (bytes[i - 1] == b' ' || bytes[i - 1] == b'\t') {
            cut = i;
            break;
        }
    }
    v[..cut].trim().to_string()
}

/// Parse a `.env`-style file into `(key, value)` pairs. Handles `export `
/// prefixes, comments, quotes (including `#` inside quotes), and inline
/// comments. Values are returned raw (not redacted) for classification;
/// callers persist only keys.
// trace:v1 id=impl.scc.index.redact.parse-env-file work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
pub fn parse_env_file(content: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = match line.strip_prefix("export") {
            Some(rest) if rest.starts_with([' ', '\t']) => rest.trim_start(),
            _ => line,
        };
        let Some((key, rest)) = line.split_once('=') else { continue };
        let key = key.trim();
        if key.is_empty() {
            continue;
        }
        out.push((key.to_string(), parse_env_value(rest)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_common_secrets() {
        assert!(classify_secret("DATABASE_URL", "postgres://user:pass@host:5432/db"));
        assert!(classify_secret("API_KEY", "sk-abc123"));
        assert!(classify_secret("GITHUB_TOKEN", "ghp_xxxxxxxx"));
        assert!(classify_secret("password", "hunter2"));
        assert!(!classify_secret("PORT", "8080"));
        assert!(!classify_secret("LOG_LEVEL", "info"));
        assert!(!classify_secret("NODE_ENV", "production"));
    }

    #[test]
    fn parses_env_with_quotes_and_comments() {
        let content = r#"
# comment
PORT=8080
DATABASE_URL="postgres://u:p@h/db"  # trailing comment
QUOTED='single'
EMPTY=
"#;
        let pairs = parse_env_file(content);
        assert_eq!(pairs.len(), 4);
        assert_eq!(pairs[0], ("PORT".into(), "8080".into()));
        assert_eq!(pairs[1], ("DATABASE_URL".into(), "postgres://u:p@h/db".into()));
        assert_eq!(pairs[2], ("QUOTED".into(), "single".into()));
        assert_eq!(pairs[3], ("EMPTY".into(), "".into()));
    }

    #[test]
    // trace:v1 id=test.scc.index.redact.security-parse-env-quotes-and-export work=WORK-SI-MMMJA4G6 verifies=REQ-SI-503JSBGP exercises=impl.scc.index.redact.parse-env-file
    fn security_parse_env_quotes_and_export() {
        let content = r#"
export EXPORTED=from-export
API_KEY="sk-12345 #prod"
NEUTRAL="sk-12345 #prod"
QUOTED="a # b" # trailing comment
PLAIN=value # comment
SINGLE='x # y' # trailing
"#;
        let pairs = parse_env_file(content);
        assert_eq!(pairs[0], ("EXPORTED".into(), "from-export".into()));
        assert_eq!(pairs[1], ("API_KEY".into(), "sk-12345 #prod".into()));
        assert_eq!(pairs[2], ("NEUTRAL".into(), "sk-12345 #prod".into()));
        assert!(
            classify_secret("NEUTRAL", &pairs[2].1),
            "quoted secret must still classify"
        );
        assert_eq!(pairs[3], ("QUOTED".into(), "a # b".into()));
        assert_eq!(pairs[4], ("PLAIN".into(), "value".into()));
        assert_eq!(pairs[5], ("SINGLE".into(), "x # y".into()));
    }

    #[test]
    fn redaction_never_leaks_value() {
        let r = redact_value("postgres://user:s3cret@host/db");
        assert!(!r.contains("s3cret"));
        assert!(!r.contains("user"));
        assert!(r.contains("REDACTED"));
    }
}
