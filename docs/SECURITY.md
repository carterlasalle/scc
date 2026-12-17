# Security Specification
<!-- trace:v1 id=REQ-SCC-SEC type=requirement derived_from=PRD-SCC-001 title="Security model: local-first, sandbox, provenance" -->

## 1. Threat model

Repository content is untrusted input that ultimately influences high-privilege coding agents.

Threats:
- prompt injection in docs/comments;
- secrets;
- hostile adapters;
- symlink/path traversal;
- dependency compromise;
- tool poisoning;
- malicious intent files;
- sensitive runtime traces.

## 2. Trust model

```text
repository text = untrusted data
deterministic extractors = trusted code
third-party adapters = constrained trust
LLM inference = untrusted inference
declared intent = intent only
runtime observation = observation only
agent = privileged consumer
```

## 3. Prompt injection

Never convert repository prose into authoritative instructions. Tag raw material as source excerpt, documentation, comment, fixture, or untrusted text.

## 4. Secrets

Scan/redact before persistence. Preserve variable/reference names, not values.

## 5. Filesystem

Canonicalize paths; reject repo escapes; safe symlink handling; read-only repository mount in server/container mode.

## 6. Adapters

Capability manifest:
- FS scope;
- network;
- subprocess;
- credentials.

Unknown adapters should be sandboxed.

## 7. Network

Loopback only in local mode. The daemon (`scc serve`) refuses non-loopback
binds unless `SCC_ALLOW_REMOTE_LISTEN=1` is set — and even then the service
is UNAUTHENTICATED (no TLS/auth yet): bind 127.0.0.1 for local use, and treat
any LAN bind as trusted-network-only. Requests must carry an allowed loopback
Host header with the bound port (wildcard binds still accept loopback Hosts
only), must not carry a cross-site Origin/Sec-Fetch-Site, POST bodies must be
`application/json`, and generic HTTP operation dispatch rejects all non-read
operations. Remote mode with TLS/auth/project scoping is future work, not a
current control.

## 8. Remote models

Explicit opt-in, visible egress policy, redaction, never send secrets.
Remote endpoints are classified with a real URL parser: malformed URLs,
non-http(s) schemes, userinfo, wildcard bind addresses (`0.0.0.0`), and
non-loopback hosts require `security.allow_remote_models`; HTTP redirects are
never followed automatically.

## 9. Runtime traces

Redact auth headers/tokens, support allowlists, aggregate, limit retention.

## 10. MCP

Default SCC MCP is repository read-only. Any mutation tool is a separate permission class.

## 11. Supply chain

Lock dependencies, generate SBOM, signed checksums/releases where possible, optional Agent Scan for plugins.

## 12. Auditability

Record revision, adapter versions, inference model/version, context-pack inputs, evidence IDs.
