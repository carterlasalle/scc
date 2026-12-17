"""Structured Python SDK for the SCC engine (``scc rpc --stdio``).

One persistent ``scc rpc`` child per :class:`SCC` instance; every method
speaks the operation registry (no CLI-text scraping). The binary is resolved
from the ``bin`` constructor argument, then the ``SCC_BIN`` environment
variable, then ``scc`` on PATH. Transport errors raise :class:`SCCError`.

``invoke(operation, input)`` reaches every registered operation — including
plugin operations — without a typed wrapper.
"""

from __future__ import annotations

import itertools
import json
import os
import queue
import subprocess
import threading
from typing import Any

# trace:v1 id=impl.scc.sdk.python work=WORK-SCC-014 satisfies=REQ-SCC-IR


class SCCError(Exception):
    """Raised when the ``scc`` CLI exits with a non-zero status."""


# trace:exempt reason=internal-detail
_MAX_STDERR_CHARS = 64 * 1024
# trace:exempt reason=internal-detail
_DEFAULT_MAX_RESPONSE_BYTES = 16 * 1024 * 1024


# trace:exempt reason=internal-detail
class _FrameError:
    def __init__(self, message: str) -> None:
        self.message = message


# trace:exempt reason=internal-detail
class _ProcState:
    __slots__ = (
        "proc",
        "frames",
        "stdout_thread",
        "stderr_thread",
        "stderr_lock",
        "stderr_parts",
        "stderr_size",
    )

    def __init__(self, proc: subprocess.Popen) -> None:
        self.proc = proc
        self.frames: queue.Queue[Any] = queue.Queue()
        self.stdout_thread: threading.Thread | None = None
        self.stderr_thread: threading.Thread | None = None
        self.stderr_lock = threading.Lock()
        self.stderr_parts: list[str] = []
        self.stderr_size = 0


# trace:v1 id=impl.sdk-python-scc-sdk.scc work=WORK-task-context-transport-parity satisfies=REQ-SCC-IR
class SCC:
    """Client for the ``scc`` CLI (thin subprocess wrapper)."""

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.init work=WORK-task-context-transport-parity satisfies=REQ-SCC-IR
    def __init__(
        self,
        bin: str | None = None,
        cwd: str | None = None,
        *,
        timeout: float | None = 60.0,
        max_response_bytes: int = _DEFAULT_MAX_RESPONSE_BYTES,
    ) -> None:
        self._bin = bin or os.environ.get("SCC_BIN") or "scc"
        self._cwd = os.path.abspath(cwd or os.getcwd())
        self._timeout = timeout
        self._max_response_bytes = max(1, int(max_response_bytes))
        self._ids = itertools.count(1)
        self._lock = threading.RLock()
        self._state_lock = threading.Lock()
        self._proc: subprocess.Popen | None = None
        self._states: dict[int, _ProcState] = {}

    # trace:exempt reason=internal-detail
    def _pump_stderr(self, state: _ProcState) -> None:
        try:
            while True:
                chunk = state.proc.stderr.read(4096)
                if not chunk:
                    break
                if isinstance(chunk, str):
                    text = chunk
                else:
                    text = chunk.decode("utf-8", "replace")
                with state.stderr_lock:
                    state.stderr_parts.append(text)
                    state.stderr_size += len(text)
                    while (
                        state.stderr_size > _MAX_STDERR_CHARS
                        and len(state.stderr_parts) > 1
                    ):
                        dropped = state.stderr_parts.pop(0)
                        state.stderr_size -= len(dropped)
                    if state.stderr_size > _MAX_STDERR_CHARS:
                        state.stderr_parts[0] = state.stderr_parts[0][
                            -_MAX_STDERR_CHARS:
                        ]
                        state.stderr_size = _MAX_STDERR_CHARS
        except (OSError, ValueError):
            pass

    # trace:exempt reason=internal-detail
    def _pump_stdout(self, state: _ProcState) -> None:
        buffer = bytearray()
        try:
            while True:
                chunk = state.proc.stdout.read(4096)
                if not chunk:
                    break
                if isinstance(chunk, str):
                    chunk = chunk.encode("utf-8", "replace")
                buffer.extend(chunk)
                while True:
                    nl = buffer.find(b"\n")
                    if nl < 0:
                        break
                    line = bytes(buffer[:nl])
                    del buffer[: nl + 1]
                    if len(line) > self._max_response_bytes:
                        state.frames.put(
                            _FrameError(
                                f"{self._bin} rpc response exceeds "
                                f"{self._max_response_bytes} bytes"
                            )
                        )
                        return
                    state.frames.put(line)
                if len(buffer) > self._max_response_bytes:
                    state.frames.put(
                        _FrameError(
                            f"{self._bin} rpc response exceeds "
                            f"{self._max_response_bytes} bytes"
                        )
                    )
                    return
        except (OSError, ValueError):
            pass
        finally:
            state.frames.put(None)

    # trace:exempt reason=internal-detail
    def _stderr_text(self, state: _ProcState) -> str:
        with state.stderr_lock:
            return "".join(state.stderr_parts)

    # trace:exempt reason=internal-detail
    def _retire(self, proc: subprocess.Popen, *, terminate: bool) -> None:
        with self._state_lock:
            if self._proc is proc:
                self._proc = None
            state = self._states.pop(id(proc), None)
        if state is None:
            return
        if terminate:
            try:
                proc.terminate()
            except OSError:
                pass
        try:
            proc.wait(timeout=2.0)
        except subprocess.TimeoutExpired:
            try:
                proc.kill()
            except OSError:
                pass
            try:
                proc.wait(timeout=2.0)
            except (subprocess.TimeoutExpired, OSError):
                pass
        except OSError:
            pass
        for thread in (state.stdout_thread, state.stderr_thread):
            if thread is not None and thread is not threading.current_thread():
                thread.join(timeout=1.0)
        for stream in (proc.stdin, proc.stdout, proc.stderr):
            if stream is not None:
                try:
                    stream.close()
                except (OSError, ValueError):
                    pass

    # trace:exempt reason=internal-detail
    def _rpc(self) -> tuple[subprocess.Popen, _ProcState]:
        """Lazily spawn the persistent ``scc rpc --stdio`` child."""
        with self._lock:
            with self._state_lock:
                proc = self._proc
            if proc is not None and proc.poll() is not None:
                self._retire(proc, terminate=False)
                proc = None
            if proc is None:
                try:
                    proc = subprocess.Popen(
                        [self._bin, "--root", self._cwd, "rpc", "--stdio"],
                        cwd=self._cwd,
                        stdin=subprocess.PIPE,
                        stdout=subprocess.PIPE,
                        stderr=subprocess.PIPE,
                        bufsize=0,
                    )
                except OSError as e:
                    raise SCCError(f"failed to spawn {self._bin}: {e}")
                state = _ProcState(proc)
                with self._state_lock:
                    self._proc = proc
                    self._states[id(proc)] = state
                if proc.stderr is not None:
                    state.stderr_thread = threading.Thread(
                        target=self._pump_stderr, args=(state,), daemon=True
                    )
                    state.stderr_thread.start()
                if proc.stdout is not None:
                    state.stdout_thread = threading.Thread(
                        target=self._pump_stdout, args=(state,), daemon=True
                    )
                    state.stdout_thread.start()
                return proc, state
            with self._state_lock:
                state = self._states.get(id(proc))
            if state is None:
                raise SCCError(f"{self._bin} rpc state missing")
            return proc, state

    # trace:exempt reason=internal-detail
    def close(self) -> None:
        """Terminate the RPC child (also runs via :meth:`__del__`).

        Does not take the request lock, so it can interrupt a hung invoke.
        """
        with self._state_lock:
            proc = self._proc
        if proc is not None:
            self._retire(proc, terminate=True)

    # trace:exempt reason=internal-detail
    def __del__(self) -> None:  # pragma: no cover - GC timing
        try:
            self.close()
        except Exception:
            pass

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.invoke work=WORK-task-context-transport-parity satisfies=REQ-SCC-IR
    def invoke(
        self,
        operation: str,
        input: dict[str, Any] | None = None,
        *,
        timeout: float | None = None,
    ) -> Any:
        """Call any registered engine operation (including plugin ops).

        Returns the operation's structured ``output`` verbatim — real token
        counts, real ids, never synthesized placeholders.
        """
        wait_timeout = self._timeout if timeout is None else timeout
        with self._lock:
            proc, state = self._rpc()
            assert proc.stdin is not None
            rid = next(self._ids)
            frame = json.dumps({"id": rid, "operation": operation, "input": input or {}})
            try:
                proc.stdin.write((frame + "\n").encode("utf-8"))
                proc.stdin.flush()
            except (OSError, ValueError) as e:
                err = self._stderr_text(state).strip()
                self._retire(proc, terminate=True)
                detail = f"{self._bin} rpc write failed: {e}"
                raise SCCError(f"{detail}: {err}" if err else detail)
            try:
                if wait_timeout is None:
                    item = state.frames.get()
                elif wait_timeout <= 0:
                    item = state.frames.get_nowait()
                else:
                    item = state.frames.get(timeout=wait_timeout)
            except queue.Empty:
                self._retire(proc, terminate=True)
                raise SCCError(f"{self._bin} rpc timed out after {wait_timeout:g}s")
            if item is None:
                err = self._stderr_text(state).strip() or f"{self._bin} rpc exited"
                self._retire(proc, terminate=True)
                raise SCCError(err)
            if isinstance(item, _FrameError):
                self._retire(proc, terminate=True)
                raise SCCError(item.message)
            line = item
            try:
                msg = json.loads(line.decode("utf-8"))
            except (UnicodeDecodeError, json.JSONDecodeError) as e:
                self._retire(proc, terminate=True)
                raise SCCError(f"{self._bin} rpc invalid JSON: {e}")
            if msg.get("id") != rid:
                self._retire(proc, terminate=True)
                raise SCCError(f"{self._bin} rpc id mismatch: {line[:200]!r}")
            if "error" in msg:
                raise SCCError(str(msg["error"]))
            return msg.get("output")

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.system-overview work=WORK-task-context-transport-parity satisfies=REQ-SCC-IR
    def systemOverview(self) -> dict[str, Any]:
        """Compile the system overview capsule."""
        return self.invoke("context.overview", {})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.task-context work=WORK-task-context-transport-parity satisfies=REQ-SCC-IR
    def taskContext(
        self,
        goal: str,
        files: list[str] | None = None,
        symbols: list[str] | None = None,
        tokenBudget: int | None = None,
        recordVisibility: bool | None = None,
    ) -> dict[str, Any]:
        """Compile the complete task context artifact for a goal: the enriched
        task pack plus its task-personalized Surface delta.

        Returns the CLI's `scc context task --json` output verbatim:
        ``{"pack": {...}, "delta": "...", "delta_ids": [...],
        "token_count": N}`` — ``pack`` is the flat task pack (keys
        ``kind``, ``content``, ``entity_ids``, ...); ``delta`` is the
        task-personalized Surface delta; ``delta_ids`` are the delta's
        rendered entry ids. Never flattened: consumers read
        ``result["pack"]["content"]``, not ``result["content"]``.
        """
        req: dict[str, Any] = {
            "goal": goal,
            "files": files or [],
            "symbols": symbols or [],
            "budget": tokenBudget,
            "hook": False,
        }
        # Omit when unset: the engine field is non-nullable bool with a
        # server-side default; an explicit null fails deserialization.
        if recordVisibility is not None:
            req["record_visibility"] = recordVisibility
        return self.invoke("context.task", req)

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.component-context work=WORK-task-context-transport-parity satisfies=REQ-SCC-IR
    def componentContext(self, id: str) -> dict[str, Any]:
        """Compile the context pack for one component (by id or name)."""
        return self.invoke("context.component", {"id": id})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.flow-context work=WORK-task-context-transport-parity satisfies=REQ-SCC-IR
    def flowContext(self, id: str) -> dict[str, Any]:
        """Compile the context pack for one flow (by id or name)."""
        return self.invoke("context.flow", {"id": id})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.impact-context work=WORK-task-context-transport-parity satisfies=REQ-SCC-IR
    def impactContext(
        self, files: list[str] | None = None, symbols: list[str] | None = None
    ) -> dict[str, Any]:
        """Compile an impact analysis pack for a set of files/symbols."""
        return self.invoke("context.impact", {
            "files": files or [],
            "symbols": symbols or [],
        })

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.runtime-status work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def runtimeStatus(self) -> dict[str, Any]:
        """Observed runtime edges (runtime.status): reconciled trace
        facts. Empty when no traces ingested — the OBSERVED
        counterpart to static EXTRACTED facts."""
        return {"edges": self.invoke("runtime.status", {})}

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.graph-flows work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def graphFlows(self) -> dict[str, Any]:
        """Causal FlowGraph list (graph.flows): sequence, architecture,
        data, lifecycle flows with steps. Causality over the graph —
        nodes in graphEntities, edges in graphRelationships."""
        return {"flows": self.invoke("graph.flows", {})}

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.graph-entities work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def graphEntities(self) -> dict[str, Any]:
        """Component/entity inventory (graph.entities): the node list
        behind relationships and traversal. Edges live in
        graphRelationships; paths in traverse()."""
        return {"entities": self.invoke("graph.entities", {})}

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.evidence-get work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def evidenceGet(self, id: str) -> dict[str, Any]:
        """One evidence record by id (evidence.get): the single
        source/config/runtime/test record behind a provenance
        pointer. List path: evidenceSearch."""
        return self.invoke("evidence.get", {"id": id})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.evidence-search work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def evidenceSearch(self, path: str | None = None, limit: int = 200) -> dict[str, Any]:
        """Path-filtered evidence facts (evidence.search): the source,
        config, runtime, test records behind provenance claims. Omit
        ``path`` to list all evidence (capped at ``limit``)."""
        return {"evidence": self.invoke("evidence.search", {"path": path, "limit": limit})}

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.history-list work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def historyList(self) -> dict[str, Any]:
        """Index revision ledger (history.list): rev, created_at,
        file/entity/relationship counts per revision. Read-only
        provenance for what changed when."""
        return {"revisions": self.invoke("history.list", {})}

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.graph-search-symbols work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def graphSearchSymbols(self, query: str, limit: int = 100) -> dict[str, Any]:
        """FTS symbol search with LIKE fallback (graph.search_symbols):
        ``[{name, signature, kind, file, line}]`` — the defining sites
        behind the query where-first header. Entities live in
        graphSearch; paths in traverse()."""
        return {"symbols": self.invoke("graph.search_symbols", {"query": query, "limit": limit})["symbols"]}

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.graph-search work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def graphSearch(self, query: str, limit: int = 100) -> dict[str, Any]:
        """FTS entity search with LIKE fallback (graph.search): raw
        Reality Graph entities matching ``query``. Lexical lookup —
        use traverse()/query() for structured multi-step traversal."""
        return {"entities": self.invoke("graph.search", {"query": query, "limit": limit})}

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.graph-relationships work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def graphRelationships(self) -> dict[str, Any]:
        """Raw relationship facts (§15): ``[{subject, predicate, object,
        provenance, confidence}]``. The verbatim edge list behind
        traverse(); use graphEntity/explain for trust verdicts."""
        return {"relationships": self.invoke("graph.relationships", {})}

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.graph-entity work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def graphEntity(self, id: str) -> dict[str, Any]:
        """One canonical entity by id (§15) plus its trust verdict:
        ``{entity, trusted, reason}``. ``entity`` is the raw Reality
        Graph node; ``trusted`` reports the TrustedGraphView decision."""
        return self.invoke("graph.entity.get", {"id": id})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.workspace-status work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def workspaceStatus(self) -> dict[str, Any]:
        """Index status, stats, and freshness (workspace.status): repo,
        revision, freshness, stale files, entity/relationship counts.
        The live counterpart to the pinned workspaceSession identity."""
        return self.invoke("workspace.status", {})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.workspace-session work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def workspaceSession(self) -> dict[str, Any]:
        """Pinned model-session identity (§6): repo, revision, epoch,
        config hash, plugin set, ranking pipeline. The anchor every
        result's model identity refers to."""
        return self.invoke("workspace.session", {})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.model-get work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def modelGet(self) -> dict[str, Any]:
        """Full model access (§14): everything SCC knows as structured
        state — repository, entities, relationships, evidence,
        components, flows, invariants. Not a rendered Atlas."""
        return self.invoke("model.get", {})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.context-atlas work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def contextAtlas(
        self,
        budget: int | None = None,
        full: bool = False,
        unbounded: bool = False,
    ) -> dict[str, Any]:
        """System Atlas as its structured type (§74): components,
        hierarchy, ownership, flows, invariants, boundaries, drift.
        Distinct from contextStartup (fused session artifact)."""
        return self.invoke("context.atlas", {
            "budget": budget,
            "full": full,
            "unbounded": unbounded,
        })

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.verify-context work=WORK-task-context-transport-parity satisfies=REQ-SCC-IR
    def verifyContext(self) -> dict[str, Any]:
        """Run the freshness/evidence verification (structured pack)."""
        return self.invoke("context.verify", {})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.context-startup work=WORK-task-context-transport-parity satisfies=REQ-SCC-IR
    def contextStartup(self, budget: int | None = None) -> dict[str, Any]:
        """Compile the fused session-startup artifact (verbatim ``{text, budget, artifact}``)."""
        return self.invoke("context.startup", {"budget": budget})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.surface-map work=WORK-task-context-transport-parity satisfies=REQ-SCC-IR
    def surfaceMap(
        self, goal: str | None = None, budget: int | None = None
    ) -> dict[str, Any]:
        """Compile the System Surface Map (structured result + text, verbatim)."""
        return self.invoke("surface.build", {
            "task": goal,
            "budget": budget,
            "explain": False,
        })

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.surface-important work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def surfaceImportant(
        self,
        goal: str | None = None,
        limit: int = 10,
        component: str | None = None,
    ) -> dict[str, Any]:
        """Fast where-to-pay-attention answer (§18/§96): top ``limit``
        Surface entries, optionally scoped to ``component`` and
        personalized to a task ``goal``. ``tasked`` reports whether the
        call was task-personalized."""
        return self.invoke("surface.important", {
            "task": goal,
            "limit": limit,
            "component": component,
        })

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.ranking-symbols work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def ranking(
        self,
        goal: str | None = None,
        limit: int = 50,
        explain: bool = False,
        profile: str | None = None,
    ) -> dict[str, Any]:
        """Rank symbols for a goal through the full blend (task/global PPR,
        lexical/semantic, confidence, criticality, change risk, novelty,
        plus any active plugin features). Returns the RankResult envelope
        verbatim: ``{"items": [{"id", "rank", "position", "features",
        "specificity", "reasons", "plugin_features"}], "omitted_ids",
        "warnings"}``."""
        return self.invoke("ranking.symbols", {
            "goal": goal,
            "limit": limit,
            "explain": explain,
            "profile": profile,
        })

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.ranking-explain work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def explainRanking(
        self,
        id: str,
        goal: str | None = None,
    ) -> dict[str, Any]:
        """Explain one ranked symbol (§19/§96): the RankItem audit —
        blended score, position, 8-feature decomposition, specificity,
        reasons, and plugin_features. Same item shape as ranking() items."""
        return self.invoke("ranking.explain", {"id": id, "goal": goal})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.ranking-seeds work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def rankingSeeds(
        self,
        goal: str | None = None,
    ) -> dict[str, Any]:
        """Task-seed introspection (§123.11): lexical seeds merged with
        plugin seed providers (weight sums by id) — the same merge
        ranking.symbols consumes. Read-only stage view."""
        return self.invoke("ranking.seeds", {"goal": goal})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.ranking-graph work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def rankGraph(self, goal: str | None = None) -> dict[str, Any]:
        """Rank-universe stage views (§123.8/12): universe nodes, rank
        edges (pre-aggregation weights), and the reference graph — the
        structure the PPR vectors diffuse over. Three read-only invokes.
        `goal` threads into the universe call so plugin rank-node
        providers (goal-conditioned) show in the returned table."""
        return {
            "universe": self.invoke("ranking.universe", {"goal": goal or ""}),
            "edges": self.invoke("ranking.edges", {}),
            "reference_graph": self.invoke("ranking.reference_graph", {}),
        }

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.ranking-features work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def rankingFeatures(
        self,
        goal: str | None = None,
        limit: int = 50,
        explain: bool = False,
        profile: str | None = None,
    ) -> dict[str, Any]:
        """Feature-score introspection (§123.13): per-symbol core + plugin
        feature decomposition before the blend — the same computation as
        ranking.symbols, projected to feature rows."""
        return self.invoke("ranking.features", {
            "goal": goal,
            "limit": limit,
            "explain": explain,
            "profile": profile,
        })

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.ranking-trace work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def rankingTrace(
        self,
        goal: str | None = None,
        limit: int = 50,
        explain: bool = False,
        profile: str | None = None,
    ) -> dict[str, Any]:
        """Full ranking trace (§19): RankResult items plus the seed and
        required inputs the blend consumed. Same computation as
        ranking.symbols; the envelope is the audit path."""
        return self.invoke("ranking.trace", {
            "goal": goal,
            "limit": limit,
            "explain": explain,
            "profile": profile,
        })

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.pagerank-vectors work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def pagerankVectors(
        self,
        goal: str | None = None,
    ) -> dict[str, Any]:
        """Raw PPR stage vectors (§123.10): the global vector and the
        task vector for a goal. No plugin hooks by contract — the
        structure the symbol projection blends from."""
        return {
            "global": self.invoke("ranking.pagerank.global", {}),
            "task": self.invoke("ranking.pagerank.task", {"goal": goal}),
        }

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.ranking-candidates work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def rankingCandidates(
        self,
        goal: str | None = None,
        limit: int = 50,
    ) -> dict[str, Any]:
        """Candidate-stage introspection: scored entities (id/kind/name/
        score/reason) merged from the core Surface compiler plus plugin
        candidate providers — the same merge ranking.symbols consumes."""
        return self.invoke("ranking.candidates", {"goal": goal, "limit": limit})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.selection-preview work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def selectionPreview(
        self,
        ranked: list[dict[str, Any]],
        budget: int | None = None,
        quotas: list[dict[str, Any]] | None = None,
        lam: float | None = None,
    ) -> dict[str, Any]:
        """Selection-effects introspection (§123.14): per-stage survivors
        (after_mmr, after_quotas, after_budget) over caller-supplied rows
        ``[{id, value, token_cost, kind, group}]``. Default math only;
        omitting ``budget`` admits every row."""
        if budget is None:
            budget = sum(int(row.get("token_cost") or 0) for row in ranked)
        req: dict[str, Any] = {"ranked": ranked, "budget": budget}
        if quotas is not None:
            req["quotas"] = quotas
        if lam is not None:
            req["lambda"] = lam
        return self.invoke("selection.preview", req)

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.selection-mmr work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def selectionMmr(
        self,
        ranked: list[dict[str, Any]],
        lam: float | None = None,
    ) -> dict[str, Any]:
        """MMR/diversity stage (§124 item 24) over caller rows
        ``[{id, value, group}]``. Same math the Surface pipeline blends
        through; a plugin diversity declarer replaces it wholesale."""
        req: dict[str, Any] = {"ranked": ranked, "budget": 0}
        if lam is not None:
            req["lambda"] = lam
        return self.invoke("selection.mmr", req)

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.selection-quotas work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def selectionQuotas(
        self,
        ranked: list[dict[str, Any]],
        quotas: list[dict[str, Any]] | None = None,
    ) -> dict[str, Any]:
        """Quota stage (§124 item 25) over caller rows
        ``[{id, value, token_cost, kind}]`` with per-kind fraction caps
        ``[{kind, fraction}]``. Rank order preserved, unknown kinds
        uncapped; plugin quota overrides merged first (one math path)."""
        return self.invoke("selection.quotas", {
            "ranked": ranked,
            "budget": sum(int(row.get("token_cost") or 0) for row in ranked),
            "quotas": quotas,
        })

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.ranking-entry work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def rankingEntry(self, id: str) -> dict[str, Any]:
        """One authoritative SurfaceEntry by id (§1.6/§18): identity,
        signatures, flows, contracts, rank decomposition. The full
        programmatic Surface object (§123.7 needs entry-level access)."""
        return self.invoke("ranking.entry", {"id": id})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.arch-specificity work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def architecturalSpecificity(
        self,
        id: str = "",
        exported: bool = False,
    ) -> dict[str, Any]:
        """Architectural specificity multiplier (§1.4/§45): exported or
        public symbols score 1.15, others 1.0. Pure probe of the
        projection-stage multiplier ranking.symbols applies."""
        return self.invoke("ranking.architectural_specificity", {
            "id": id,
            "exported": exported,
        })

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.edge-weight work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def edgeWeight(
        self,
        predicate: str = "calls",
        confidence: float = 1.0,
        total_symbols: int = 1,
        target_in_degree: int = 0,
        provenance: str = "EXTRACTED",
    ) -> dict[str, Any]:
        """Full edge weight (§45/§49): predicate × provenance ×
        confidence × rarity, plus the per-factor decomposition.
        Plugin edge-weight hooks alter live ranking, not this probe."""
        return self.invoke("ranking.edge_weight", {
            "predicate": predicate,
            "confidence": confidence,
            "total_symbols": total_symbols,
            "target_in_degree": target_in_degree,
            "provenance": provenance,
        })

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.final-importance work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def finalImportance(
        self,
        features: dict[str, float],
        has_task: bool = True,
    ) -> dict[str, Any]:
        """Default blend (§51) over explicit feature values
        ``{task_ppr, global_ppr, lexical, semantic, confidence,
        criticality, change_risk, novelty, has_task}``. Pure math, no
        store, no hooks — the weights ranking.symbols blends from."""
        return self.invoke("ranking.final_importance", {
            **features, "has_task": has_task,
        })

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.score-entries work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def scoreEntries(
        self,
        entries: list[dict[str, Any]],
    ) -> dict[str, Any]:
        """Pure per-entry blend (§123 intermediate) over explicit rows
        ``[{id, task_ppr, global_ppr, lexical, semantic, confidence,
        criticality, change_risk, novelty, has_task}]``. No store, no
        hooks — the same math ranking.symbols blends from."""
        return self.invoke("ranking.score_entries", {"entries": entries})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.selection-optimize work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def selectionOptimize(
        self,
        ranked: list[dict[str, Any]],
    ) -> dict[str, Any]:
        """Budget-optimizer stage (§124 item 27) over caller rows
        ``[{id, value, token_cost, group}]``: value-density knapsack
        (value/token_cost desc), unrestricted over the supplied rows. At
        most one plugin declarer replaces it with the full selected id list."""
        budget = sum(int(row.get("token_cost") or 0) for row in ranked)
        return self.invoke("selection.optimize", {"ranked": ranked, "budget": budget})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.selection-required work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def selectionRequired(
        self,
        goal: str | None = None,
    ) -> dict[str, Any]:
        """Required-coverage set (§123 never-omit): engine required_ids
        plus plugin coverage providers, unioned. Same inputs
        ranking.symbols blends criticality from."""
        return self.invoke("selection.required", {"goal": goal})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.project-symbols work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def projectSymbols(
        self,
        vector: list[dict[str, Any]] | None = None,
        source: str | None = None,
        goal: str | None = None,
    ) -> dict[str, Any]:
        """Projection introspection (§123 intermediate): map a universe
        vector to per-symbol scores. Pass explicit ``vector`` rows
        ``[{id, score}]``, or ``source="global"``, or a task ``goal``
        (task vector). Same projection ranking.symbols blends from."""
        return self.invoke("ranking.project_symbols", {
            "vector": vector,
            "source": source,
            "goal": goal,
        })

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.structural-source work=WORK-task-context-transport-parity satisfies=REQ-SCC-IR
    def structuralSource(
        self,
        files: list[str] | None = None,
        goal: str | None = None,
        budget: int | None = None,
    ) -> str:
        """Compile the Structural Source representation (rendered text, verbatim)."""
        out = self.invoke("context.structural", {
            "files": files or [],
            "task": goal,
            "budget": budget,
        })
        # Engine returns {"text": ...}; unwrap to the rendered string.
        if isinstance(out, dict):
            return out.get("text", "")
        return out

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.index work=WORK-task-context-transport-parity satisfies=REQ-SCC-IR
    def index(self) -> dict[str, bool]:
        """Index the repository (idempotent; incremental after the first run)."""
        self.invoke("index.full", {})
        return {"ok": True}

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.operations work=WORK-task-context-transport-parity satisfies=REQ-SCC-IR
    def operations(self) -> Any:
        """List registered engine operations (introspection, via RPC)."""
        return self.invoke("operations.list", {})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.traverse work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def traverse(self, kind=None, name=None, from_ids=None, steps=None, limit=100, trusted_only=True):
        """Multi-step graph traversal (§16). Steps: dicts with
        dir (out|in|both), optional predicate, optional where_kind."""
        return self.invoke("graph.traverse", {
            "kind": kind, "name": name, "from_ids": from_ids or [],
            "steps": steps or [], "limit": limit, "trusted_only": trusted_only,
        })

    def query(self, kind=None, name=None):
        """Start a fluent traversal: SCC(store).query(kind, name).out(...)."""
        return _Query(self, kind=kind, name=name)

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.explain work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def explain(self, subject, predicate, object):
        """Overlay diagnostics: every assertion behind one edge plus verdict."""
        return self.invoke("graph.explain", {"subject": subject, "predicate": predicate, "object": object})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.schema work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def operation_schema(self, op_id):
        """JSON Schema for one operation's input (from request types)."""
        return self.invoke("operations.schema", {"id": op_id})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.capabilities work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def capabilities(self):
        """Capability vocabulary: permissions, extension points, versions."""
        return self.invoke("operations.capabilities", {})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.plugin-graph work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def plugin_graph(self):
        """Deterministic extension order per type."""
        return self.invoke("plugins.graph", {})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.sidecar-put work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def sidecar_put(self, plugin, graph, key, value):
        """Write one raw sidecar fact (never authoritative; promote explicitly)."""
        return self.invoke("sidecar.put", {"plugin": plugin, "graph": graph, "key": key, "value": value})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.sidecar-get work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def sidecar_get(self, plugin, graph, key):
        """Read one raw sidecar fact."""
        return self.invoke("sidecar.get", {"plugin": plugin, "graph": graph, "key": key})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.sidecar-scan work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def sidecar_scan(self, plugin, graph, prefix="", limit=100):
        """Scan raw sidecar facts by prefix within one plugin graph."""
        return self.invoke("sidecar.scan", {"plugin": plugin, "graph": graph, "prefix": prefix, "limit": limit})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.promote work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def promote(self, plugin, assertions):
        """Promote selected sidecar findings to canonical relationships."""
        return self.invoke("plugins.promote", {"plugin": plugin, "assertions": assertions})

    # trace:v1 id=impl.sdk-python-scc-sdk-scc.viewer-panels work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
    def viewer_panels(self):
        """Plugin viewer data panels (structured title/html + provenance)."""
        return self.invoke("viewer.panels", {})


# trace:v1 id=impl.sdk-python-scc-sdk.query-builder work=WORK-SI-MMMJA4G6 satisfies=REQ-SI-503JSBGP
class _Query:
    """Fluent builder for graph.traverse: collects steps, executes on demand."""

    def __init__(self, scc, kind=None, name=None):
        self._scc = scc
        self._kind = kind
        self._name = name
        self._steps = []

    def out(self, predicate=None, where_kind=None, limit=0):
        self._steps.append({"dir": "out", "predicate": predicate, "where_kind": where_kind, "limit": limit})
        return self

    def in_(self, predicate=None, where_kind=None, limit=0):
        self._steps.append({"dir": "in", "predicate": predicate, "where_kind": where_kind, "limit": limit})
        return self

    def both(self, predicate=None, where_kind=None, limit=0):
        self._steps.append({"dir": "both", "predicate": predicate, "where_kind": where_kind, "limit": limit})
        return self

    def execute(self, limit=100):
        return self._scc.traverse(kind=self._kind, name=self._name, steps=self._steps, limit=limit)
