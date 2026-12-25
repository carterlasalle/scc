# Changelog

## [0.2.12] — 2026-10-28

Release-only: ships the injective component-ID fix (#19: commits 8f13177,
1301031, a5c381c) that postdates the `v0.2.11` tag. Cold `scc index` on
ordinary repositories failed with `UNIQUE constraint failed:
components.id`; every `install.sh` / `scc update` install resolved to the
broken v0.2.11 binary. No new behavior beyond what is already on `main`.

## [Unreleased]

Benchmark-recovery items from #21. Availability, retrieval placement, and
noise-model fixes — no new features.

- **`scc diagram` is a component graph by default.** The default output
  drops per-symbol flow subgraphs (opt back in with `--flows` /
  `export.diagram {"flows":true}`), edges collapse per
  (from, to, predicate) and carry the composite's `depends_on` call count
  (`depends_on x12`) instead of one unweighted line per duplicate, the
  per-source cap keeps the strongest edges, and the SVG lays boxes out in
  dependency layers with arrowed edges instead of a 4-column strip.
- **Component clustering scaling.** The greedy merge (`scc-graph`) no longer
  recomputes each cluster pair's linkage from the full `n x n` region matrix
  on every iteration (O(n^5)); each cluster pair keeps its `(max, sum, count)`
  aggregate, a merge folds the children's aggregates in O(n), and viable
  candidates live in a deterministic max-heap. Selection, cohesion
  acceptance, and tie-break are unchanged — proven by an equivalence test
  against the predecessor on randomized matrices, plus an n=1200 scaling
  guard.
- **Config ignores inherit builtins.** `index.ignore` now ADDS to the builtin
  ignore set instead of replacing it, so a `.scc/config.yaml` written before
  new builtins existed (`.omp/**`, `.claude/**`, …) no longer freezes the old
  policy. `index.ignore_remove` opts a single builtin back in;
  `index.ignore_builtin: false` restores the legacy exact-list behavior. The
  generated config no longer serializes the builtin list.
- **Atlas export scope.** An `EXPORT` entity carries no `file`, so its
  production role now comes from the exporting symbol: test-owned exports no
  longer leak into production-scoped `CONTRACTS`.
- **README purpose hygiene.** Startup purpose strips badges, images, HTML,
  tables, link-only rows, bare URLs, and install commands, takes the first
  meaningful paragraph only, and caps at 500 chars.
- **Python public API.** Module-level `test_*` functions are no longer
  emitted as `PublicExport` (they are already `TEST` entities).
- **`scc rpc` request envelope documented.** `docs/API_AND_INTEGRATIONS.md`
  §4 now documents the `{"id", "operation", "input"}` newline-delimited
  framing (not JSON-RPC 2.0), and a request without `"operation"` reports
  `request has no "operation" key (got keys: ...)` instead of
  `unknown operation ''`.
- **Impact `--diff` fails on unresolvable refs.** `scc impact --diff <ref>`
  no longer reports `RISK LOW` with exit 0 when the ref does not exist.
  `git diff` failures (bad ref, shallow checkout with no `HEAD~N`, missing
  `origin/main`) now exit non-zero with `unknown revision '<ref>'` on
  stderr, in both text and `--json` modes.
- **Injective entity ids (#26).** `entity_id` appends a 6-hex digest of the
  raw key to the readable slug (the #19 `component_id` approach), so
  `data_utils.py` vs `data-utils.py`, `foo_bar` vs `FOO_BAR`, `ParseUrl`
  vs `parseurl`, and distinct non-ASCII names get distinct FILE/FIELD/EXPORT
  ids instead of colliding (second file's symbols attached to the first
  file's id, `INSERT OR REPLACE` dropping a field/export). Benchmark
  recall scoring strips the digest back to the slug.
- **Secret leaks and adapter injection fixes (#58).** Config-reference
  scanning only accepts read-key positions in executable code (ignoring
  comments, strings, larger identifiers, and assignment targets), `.env`
  parsing honors `export ` and keeps `#` inside quotes, remote identity
  strips userinfo at the last `@` (including scp-like `u:p@host:path`) and
  migrates legacy leaked repository IDs, CBM SQLite snapshots open read-only
  with quoted identifiers, `git check-ignore` receives `--`, and Context7
  commands split into argv without a shell while only explicitly approved
  `SCC_*` variables reach the child. Upgraded stores re-scan unchanged files
  once so stale configuration entities and FTS rows are purged.
- **Context compiler defects (#66).** Startup keeps `SYSTEM-CRITICAL
  SYMBOLS` on the normal under-budget path and refreshes the rendered
  surface on the overflow rebalance; rank stems only doubled consonants
  and filters stale lexical hits; component `OWNS`, flow evidence, and
  state-test matching use structured claims/real symbol-file edges; Atlas
  matches uppercase provenance, treats production paths as production,
  and filters stale flow graphs/invocation surfaces; structural source
  keeps non-logging lookalikes and detects class constructors; stack loci
  strip parenthesized wrappers; responsibility arrays feed embeddings,
  BM25, and relevance.
- **Binding-keyed store entities (#28).** `DATA_STORE` entities are keyed
  by what the receiver binds to — constructor/import plus module/scope/slot,
  or an opaque hash of the connection target / env reference — rather than
  the variable name. Renamed receivers (`api = httpx.Client()`,
  `handle = sqlite3.connect(...)`), aliases, injected/typed params, factory
  arguments, captured locals, and forward definitions are detected;
  matching connection targets still share one store across files, while
  service-local clients, same-scope receivers, and SQLite `:memory:`
  databases stay distinct. Credential-bearing connection strings are hashed
  and never persisted raw. Shared entities merge sources/provenance/labels
  and survive single-path purges, topic ids include the store binding, Go/
  Java/Rust/TS receiver fields share a stable key across methods, and
  upgrading an existing index forces one re-extraction so old label-keyed
  stores do not survive. The call-site variable stays the entity label;
  legacy/plugin extractors fall back to path + enclosing scope + label.
- **Crash and memory hardening (#63).** SCIP ranges parse line/character
  intervals instead of subtracting line from column; diagram/map/pack labels
  truncate at UTF-8 character boundaries; single-file declared component
  paths no longer slice out of bounds; scan checks file metadata size before
  reading; LSP/Context7 cap `Content-Length` bodies; TraceLayer parses
  escaped multibyte chars; and clustering stores sparse active-pair weights
  instead of five dense `n x n` matrices.
- **Impact closure, config authority, boundaries, and flow CFG (#64).**
  `impact_context` now feeds the transitive importer/caller closure into
  affected components, flows, contracts, invariants, tests, and risk; fails
  closed on unknown symbol-only queries; includes deleted files in
  `--diff`; and stops over-matching sibling files in the import-row
  supplement. Config references emit canonical `configuration ->
  caller` `configured_by` edges so state authority sees env reads. Native
  `EXTRACTED` component dependencies produce trust-boundary crossings and
  `RecompileReport.boundaries` counts crossings. FlowGraph matches
  `self`/`this`/qualified callees to CFG branch/async evidence in
  deterministic order, entrypoint store/retry access reaches flows, and
  branch FlowGraph edges project the `branches` attribute workflows use.
- **`init`/`index` leave the worktree clean.** The `.scc/` ignore rules
  (`.scc/*` plus the `!` re-includes) now go to the untracked
  `<git-dir>/info/exclude` — the shared git dir for linked worktrees —
  instead of rewriting the tracked `.gitignore`, so a fresh checkout stays
  clean and the first recorded revision is a bare `<sha>`, not
  `<sha>-dirty` (#33).

## [0.2.11] — 2026-10-06

Hook-path latency fixes (the 53.8% post-edit timeout rate).

- **C1a true no-op fast path.** `index --paths` with identical hashes and
  no deletions skips the derived recompile + revision snapshot entirely
  (5–11s → 0.12s). `IndexReport` gains `mutated`/`affected_files`.
- **C1b affected closure.** Pre-purge component ownership snapshot +
  `affected_closure`/`recompile_scoped` contract; 1-file refresh derives a
  bounded 1-component closure (logged per refresh). Per-stage merge writes
  remain follow-up.
- **C2 scan 90s → 3–5s.** Hoisted per-file glob recompilation (parity
  tested) + `git check-ignore` batches 500 → 4000.
- **C3 freelist reclaim.** `prune_revisions` releases pages incrementally
  when the freelist exceeds 25% (bounded 10k pages per prune).
- **C6 verify single-pass.** One collected relationship vector feeds all
  four checks; store-free boundary rendering.
- **Hook retry envelope.** Retry skipped when the handler lacks a full
  attempt's budget remaining; first failure reported immediately.

## [0.2.10] — 2026-10-05

- **`scc update` self-update command.** Updates the binary through the same
  checksum-verified installer `docs/INSTALL.md` documents: `scc update`
  resolves the latest release (or `--version V` to pin), fetches
  `install.sh` from the release assets, and installs in place (default:
  the running binary's directory, `--dir` overrides). `--dry-run` prints
  the installer plan without downloading. Honored test hooks
  (`SCC_DOWNLOAD_BASE`, `SCC_API_BASE`) so the fixture contract test
  exercises the same path offline.
- **SDK `rankGraph(goal)`.** Both SDKs thread an optional goal into the
  `ranking.universe` invoke so goal-conditioned rank-node providers show
  in the stage views; default calls unchanged.
- **`ranking.edge_weight` factor decomposition.** The introspection op
  takes an optional provenance and returns per-factor math
  (`predicate × provenance × confidence × rarity`); both SDKs pass
  provenance through with factor tests.

## [0.2.7] — 2026-09-23

Engine facade, plugin architecture, and two measured bug fixes. First release
to ship every distribution channel (npm CLI + OMP extension + crates.io join
the installer, Homebrew, GHCR, and SDKs).

- **Engine facade (`scc-engine` + `scc-api`).** All transports (CLI, RPC,
  HTTP daemon, MCP, SDKs, C ABI) route through one operation registry
  (`scc operations`); a transports-implement-nothing gate enforces it.
  `export.diagram` renders in the engine; task structural goes through the
  registry; one inference ranker implementation.
- **Plugin architecture.** Process plugins (`scc-plugin.toml` + JSON over
  stdio, crash-isolated, grant-checked before spawn, WIT contract,
  wasm refused loudly): custom operations, namespaced state ops, lockfile
  (`plugin lock`/`check`), rank hooks (candidate providers, similarity,
  edge-weight contributors, blend profiles, legacy-alias parity), sessions
  profiles/model schemas, plugin-keyed caches. Install guide in
  `docs/INSTALL.md#plugins-extend-scc-without-forking-it`.
- **Query answers "where is X defined" (#12).** Symbols carry `start_line`
  end to end; `scc query` prints `file:line`. TypeScript `var x =
  require("m")` imports are extracted (express: 2 import edges → 348) and
  prototype-assigned functions (`res.json = function …`) surface as method
  symbols — `query "res json"` lands on `lib/response.js:234`.
- **Impact pulls same-package callers (#11).** Go `func(c *Context)`
  literals bind params so `c.JSON` resolves (calls edges 2419 → 2599), and
  a second impact wave adds files whose symbols call affected files'
  symbols (depth-graded, transitive): gin `context.go` reports 13 depth-1
  files instead of just the test.
- **Install docs.** One install path (one-liner + Homebrew); npm-CLI /
  OMP / crates.io marked ships-on-next-tag until this release publishes
  them; PUBLISHING.md gains a live/blocked status column.

Full suite green, clippy zero warnings, `trace verify --changed` pass.

## [0.2.6] — 2026-09-21

Samply/flamegraph + temporary spans, all semantics preserved.

- **`SurfaceRenderResult.rendered_entries`.** The render pipeline already
  held the rendered entries; callers recompiled the whole surface map to
  resolve them (the startup path already avoided this). Both recompile
  sites now use the attached entries. `ledger_record` 65ms → 1ms.
  Wire-compatible (`default` + `skip_serializing_if empty`).
- **Gated derived recompute on no-change index.** Mentions, RPC bridges,
  and BM25 stats are pure functions of hash-identical inputs — skipped
  when nothing was processed and nothing removed (removals included: a
  purge changes what other files' mentions resolve to).
  `indexer.index` 1070ms → ~220ms; no-change index ~1.1s → ~0.2s warm.
- **Raw-column incremental content hash.** `graph_content_hash` parsed
  every row's JSON and re-serialized 26k structs just to hash bytes; now
  feeds raw columns into incremental FNV in query order. Same dedup
  contract (opaque equality vs head) — one digest discontinuity, one
  extra revision on first record after upgrade, then dedup resumes.

Receipts (release, M1 Pro, self repo, 5-run medians): index 0.22s,
surface --task 0.52s, context task 0.54s, startup 0.48s, surface 0.44s,
important 0.27s, status 0.06s, atlas 0.17s. Full suite 980/980.
Stop: remainder is SQLite row fetch + filesystem walk/hash (real work).
Parked: `stale_paths` daemon dirty-set; cold-query page warmth.
## [0.2.5] — 2026-09-21

Speed release: every read path profiled with Samply/flamegraph, all
features and output preserved (byte-identical modulo artifact hashes).

Measured on system_ir (649 files, 8k entities, 18k rels), release binary:

- **No-change `scc index`: 6.5s → 1.1s.** Skips the derived recompile
  when zero files changed and the extractor is current (the revision
  record still runs, preserving the epoch/ledger contract). Glob
  matchers compile once per scan instead of per file+dir; doc-mention
  matching precomputes span suffixes and entity keys once per run
  instead of per (entity x span) pair.
- **`scc context startup`: 7.0s → 0.4s.** Flow matching replaced a
  ~10M-substring-search scan per map with a per-map actor→flows index
  plus a per-file fallback cache (parity-proven over 4236 symbols).
- **`scc surface --task`: 5.3s → 0.5s.** Same flow index; the surface
  pipeline was the dominant cost.
- **`scc context task`: 4.0s → 0.5s.** Same flow index via the
  task-delta path.
- **`scc important`: 1.7s → 0.2s.** Deleted a full `build_surface_staged`
  whose result was discarded (a second SystemRanker build).
- **`scc query`: unchanged at 0.8s cold.** Measured as cold page-cache
  fetch on the 70MB FTS index (30ms warm), not a code hotspot — no code
  change beats that physics for a one-shot CLI; the daemon never pays
  it after warmup.

Deliberately not taken: skipping the snapshot+record on no-change
index (would keep epoch caches warm but breaks the reindex-resets-
ledger contract the task cache pins — a product semantic change, not
a perf fix).

## [0.2.4] — 2026-09-17

Web viewer, SCC-native diagram, and Snapcompact bitmap export.

- **scc diagram.** Architecture diagram from the L1 layer (components,
  services, stores, deployment units) with capped architectural edges
  and flow subgraphs — as Mermaid (default) or dependency-free SVG.
  Deterministic: same index, same bytes.
- **scc view.** Local web viewer over the live index: overview,
  components, flows, diagram, search. Loopback only; the daemon serves
  the same pages as text/html alongside untouched /v1/* JSON.
- **scc snap.** Snapcompact-style bitmap export of the repo map
  (1568px canvas, 8x16 cells, 28px patch alignment, pinned Pillow
  recipe). Default OFF via context.snap_enabled — text packs remain
  the verified ceiling; the bitmap is an experiment hatch with a
  token-honesty line, not a migration.

## [0.2.3] — 2026-09-16

Root fixes for the bake-off gaps — no bandaids, no weakened contracts.

- **Impact answers file truth first.** Per-file importer BFS (depth-graded,
  provenance-tagged) over stored `imports` edges is the primary signal,
  rendered as AFFECTED FILES; components/flows interpret the closure.
- **Flow matching by exact step identity.** The quadratic substring matrix
  (and its 20s time budget) is gone — linear, terminates by construction.
- **One commit per index phase under FULL fsync.** Speed from batching
  commits, not from weakening durability; per-file atomicity via savepoints.
- **Generic mega-component cap.** Undeclared clusters over 64 files split
  recursively by directory; intent/service/package evidence always protects.
- **Lexical fallback on empty FTS search.** Same tables, no new index.

## [0.2.2] — 2026-09-16

Bake-off gap closure: index throughput, impact trust, and self-hosting hygiene.

- **Index writes 20x faster.** One transaction per file (savepoint-nested
  store internals) plus `synchronous=NORMAL` under WAL; scanner prunes
  config-ignored descents. Cold full-repo index: 609 files in ~12s.
- **Mid-flight corruption self-heals.** Quarantine-and-rebuild now triggers
  on any write failure, not just open; mid-flight retry added.
- **Ghost impact targets refuse.** `scc impact` on unknown files errors
  instead of fabricating RISK:MEDIUM; cochange-backed queries on unindexed
  repos still answer forgotten partners.
- **Impact budget.** 20s hard deadline with scored partial answers and
  truncation notes; flow dedup fixed (quadratic `contains`).
- **Self-ignore keeps intent committable.** `.scc/*` plus
  `!.scc/intent.yaml`, migrating bare `.scc/` lines that silently hid
  declared components and flows from the walker.

## [0.1.0] — 2026-08-31

First public release of the System Context Compiler (SCC).

### What it does

SCC compiles a repository into a structured System Atlas — a layered knowledge
graph of components, flows, contracts, and entrypoints — so coding agents start
with real architectural context instead of guessing.

### Highlights

- **Full extraction pipeline.** Tree-sitter parsing for Rust, Go, Java,
  TypeScript, Python, and Kotlin; Rust and Go AST extractors produce entities,
  relationships, imports, and symbols in a single pass.

- **Canonical causal flow graphs.** `FlowGraph` preserves branches, retries,
  joins, and fan-out — the behavioral truth from which surface projections are
  derived.

- **Four-level context stack.** Startup context (architectural overview),
  task context (relevant slices), surface context (API signatures and
  contracts), and runtime context (latency/error aggregates) — each with
  its own budget and ranker.

- **Semantic resolution.** Heuristics nominate candidate symbols, then LSP-backed
  engines resolve cross-file references, conflicts, and ambiguous callsites.

- **External benchmark suite.** 20-repo corpus with independently authored ground
  truth, pinned aider/repomix adapters, A–H harness variants, and automated
  recall/precision measurement against a 0.9 recall gate.

- **Context benchmark gate.** `scc bench context --min-recall 0.9` runs in CI —
  context packs must surface ≥ 90% of ground-truth keys to merge.

- **Model epoch invalidation.** Any change to source, semantic, evidence, intent,
  or runtime generations recomputes the cache epoch, so stale context packs are
  never served.

### SDKs

- **Python SDK** (`scc_sdk.py`). Token-optimized CLI proxy that strips up to 90%
  of bash noise. Supports `pip install` and direct script inclusion.

- **TypeScript SDK** (`scc-sdk`). Pack builder for `scc context --format json`
  output, with typed interfaces and unit tests.

### Tooling

- **CLI.** `scc` binary with subcommands: `context`, `atlas`, `bench` (atlas +
  context + agent), `index`, `info`, `doctor`.

- **MCP server.** Model Context Protocol adapter exposing SCC context as a
  tool for Claude, Codex, and other agents.

- **Hermes plugin.** Native tool registration for the Hermes agent framework,
  with auto-installer and contract test.

### Infrastructure

- **TraceLayer integration.** Mandatory `trace:v1` markers on all behavioral
  boundaries; `trace verify --changed` gates every merge.

- **CI.** GitHub Actions workflow with Build, Clippy (deny warnings), Python SDK
  tests, TypeScript build, benchmark harness, cargo tests, trace policy gate,
  context benchmark gate, Hermes contract test, and SBOM generation.

- **Docker support.** `SCC_STATE_DIR` for writable state outside read-only
  repos; SBOM artifact uploaded per run.

- **OMP integration.** Native extension registers SCC lifecycle with Oh My Pi
  harness; idle YAML hook marked inert.

### Fixes in this release

- `chunks_exact` → `as_chunks` for Rust 1.98 clippy compliance (`lib.rs`,
  `benchatlas.rs`).
- Python SDK: `from __future__ import annotations` for py3.9-safe PEP 604
  unions; typing modernization (`Dict` → `dict`, `Optional[X]` → `X | None`).
- Fixture repairs: `large-ts` test stub (private `db` prop), `go-facts-service`
  `go.sum` regeneration, `java-service` local `@Retryable`/`@Backoff`
  annotations.
- Benchmark scripts: shellcheck warnings resolved (`verify_gt.sh` SC2034/SC2155,
  `run_agent_bench.sh` scoped SC2016 disable).
- Trace obligations: all 102 `lib.rs` symbols and 106 `benchatlas.rs` symbols
  accounted; `get_embedding` exempt marker added.
- CI: `tracelayer` pip install step added to workflow (was missing from runner).
