"""Stdio MCP server exposing Tabularium hybrid search, distilled memory, error-fixes, analytics, and audits."""

import json
import os
import sys

from tabularium import __version__

SERVER_INFO = {"name": "tabularium", "version": __version__}
DEFAULT_PROTOCOL_VERSION = "2024-11-05"

TOOLS = [
    {
        "name": "memory_search",
        "description": "Hybrid vector+FTS5 search over archived sessions. Use messages_only=true for conclusions; mode='fts' for exact symbols.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "limit": {"type": "integer", "default": 6, "minimum": 1, "maximum": 30},
                "mode": {"type": "string", "enum": ["hybrid", "vector", "fts"], "default": "hybrid"},
                "messages_only": {"type": "boolean", "default": False},
                "project": {"type": "string"},
                "model": {"type": "string"},
                "provider": {"type": "string"},
                "kind": {"type": "string"},
                "tool_name": {"type": "string"},
                "thread_id": {"type": "string"},
                "since": {"type": "string"},
                "until": {"type": "string"},
                "max_chars": {"type": "integer", "default": 600, "minimum": 120, "maximum": 4000},
                "verbose": {"type": "boolean", "default": False},
            },
            "required": ["query"],
        },
    },
    {
        "name": "memory_thread",
        "description": "Chronological chunks for a thread_id or prefix (default messages_only=true).",
        "inputSchema": {
            "type": "object",
            "properties": {
                "thread_id": {"type": "string"},
                "limit": {"type": "integer", "default": 30, "minimum": 1, "maximum": 200},
                "messages_only": {"type": "boolean", "default": True},
                "max_chars": {"type": "integer", "default": 900, "minimum": 200, "maximum": 4000},
                "verbose": {"type": "boolean", "default": False},
            },
            "required": ["thread_id"],
        },
    },
    {
        "name": "memory_status",
        "description": "Health, index progress, and vector count of Tabularium.",
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "memory_distilled",
        "description": "Search distilled thread cards (goal, decisions, outcomes, files), or omit query for compact project passports.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {"type": "string", "default": ""},
                "project": {"type": "string"},
                "since": {"type": "string"},
                "limit": {"type": "integer", "default": 5, "minimum": 1, "maximum": 20},
                "verbose": {"type": "boolean", "default": False},
            },
        },
    },
    {
        "name": "memory_error_fix",
        "description": "Search past (error -> candidate fix) pairs.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {"type": "string"},
                "project": {"type": "string"},
                "limit": {"type": "integer", "default": 5, "minimum": 1, "maximum": 15},
                "max_chars": {"type": "integer", "default": 450, "minimum": 120, "maximum": 3000},
                "verbose": {"type": "boolean", "default": False},
            },
            "required": ["query"],
        },
    },
    {
        "name": "memory_analytics",
        "description": "Model benchmark and routing telemetry across projects.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "days": {"type": "integer", "default": 30, "minimum": 1, "maximum": 365},
                "verbose": {"type": "boolean", "default": False},
            },
        },
    },
    {
        "name": "memory_audit",
        "description": "Automated compliance and recurring-failure audit for the last N days.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "days": {"type": "integer", "default": 7, "minimum": 1, "maximum": 90},
                "verbose": {"type": "boolean", "default": False},
            },
        },
    },
]


def server_url() -> str:
    env_url = os.environ.get("TABULARIUM_SERVER_URL", "").strip()
    if env_url:
        return env_url
    from tabularium.config import DEFAULT_MEMORY_URL

    return DEFAULT_MEMORY_URL


def _dump_compact(payload: object) -> str:
    return json.dumps(payload, ensure_ascii=False, separators=(",", ":"))


def _trim(text: str, limit: int) -> str:
    text = (text or "").strip()
    if len(text) <= limit:
        return text
    return text[:limit].rstrip() + "…"


def _compact_hit(item: dict, max_chars: int) -> dict:
    out: dict = {
        "score": item.get("score"),
        "date": (item.get("created_at") or "")[:16],
        "thread_id": item.get("thread_id") or "",
        "text": _trim(item.get("text") or "", max_chars),
    }
    if item.get("project_title"):
        out["project"] = item["project_title"]
    if item.get("kind"):
        out["kind"] = item["kind"]
    if item.get("model"):
        out["model"] = item["model"]
    if item.get("tool_name"):
        out["tool"] = item["tool_name"]
    if item.get("status"):
        out["status"] = item["status"]
    if item.get("file_paths"):
        out["files"] = item["file_paths"][:5]
    return out


def _compact_thread_chunk(item: dict, max_chars: int) -> dict:
    out: dict = {
        "date": (item.get("created_at") or "")[:16],
        "kind": item.get("kind") or "",
        "text": _trim(item.get("text") or "", max_chars),
    }
    if item.get("model"):
        out["model"] = item["model"]
    if item.get("tool_name"):
        out["tool"] = item["tool_name"]
    if item.get("status"):
        out["status"] = item["status"]
    return out


def _compact_projects(data: dict) -> dict:
    out_projects = []
    for proj in data.get("projects") or []:
        recent = []
        for t in (proj.get("recent_threads") or [])[:2]:
            if not isinstance(t, dict):
                continue
            item = {
                "id": str(t.get("thread_id") or "")[:18],
                "date": str(t.get("updated_at") or t.get("date") or "")[:10],
                "goal": _trim(str(t.get("goal") or t.get("title") or ""), 110),
            }
            recent.append(item)
        entry = {
            "project": proj.get("project"),
            "threads": proj.get("threads"),
            "active_7d": proj.get("active_7d"),
            "last": str(proj.get("last_activity") or "")[:10],
            "top_models": (proj.get("top_models") or [])[:3],
            "top_files": (proj.get("top_files") or [])[:5],
            "recent": recent,
        }
        out_projects.append({k: v for k, v in entry.items() if v is not None and v != "" and v != []})
    return {"count": len(out_projects), "projects": out_projects}


def _compact_text_or_list(value: object, *, max_items: int = 4, max_chars: int = 240):
    if isinstance(value, str):
        return _trim(value, max_chars)
    if isinstance(value, list):
        return [_trim(str(x), 180) for x in value[:max_items] if x is not None and str(x).strip()]
    return None


def _compact_distilled_cards(data: dict) -> dict:
    cards = []
    for item in data.get("results") or []:
        card = {
            "score": item.get("score"),
            "date": str(item.get("updated_at") or "")[:10],
            "project": item.get("project") or "",
            "thread_id": item.get("thread_id") or "",
            "goal": _trim(str(item.get("goal") or ""), 240),
            "decisions": _compact_text_or_list(item.get("decisions"), max_items=4, max_chars=240),
            "outcomes": _compact_text_or_list(item.get("outcomes"), max_items=4, max_chars=240),
            "files": (item.get("files") or [])[:6],
        }
        cards.append({k: v for k, v in card.items() if v is not None and v != "" and v != []})
    return {"query": data.get("query"), "count": len(cards), "results": cards}


def _compact_error_fixes(data: dict, max_chars: int) -> dict:
    items = []
    for r in data.get("results") or []:
        entry = {
            "date": str(r.get("date") or "")[:10],
            "project": r.get("project") or "",
            "thread_id": r.get("thread_id") or "",
            "tool": r.get("tool") or "",
            "error": _trim(str(r.get("error") or ""), max_chars),
            "fix": _trim(str(r.get("fix") or ""), max_chars),
            "files": (r.get("files") or [])[:5],
        }
        items.append({k: v for k, v in entry.items() if v is not None and v != "" and v != []})
    return {"query": data.get("query"), "count": len(items), "results": items}


def _compact_analytics(data: dict) -> dict:
    all_models = sorted(data.get("models") or [], key=lambda m: int(m.get("runs") or 0), reverse=True)
    all_by_proj = sorted(data.get("by_project") or [], key=lambda m: int(m.get("runs") or 0), reverse=True)
    out = {
        "window_days": data.get("window_days"),
        "since": str(data.get("since") or "")[:10],
        "models": all_models[:10],
        "by_project": all_by_proj[:10],
    }
    if len(all_models) > 10 or len(all_by_proj) > 10:
        out["truncated"] = True
        out["total_models"] = len(all_models)
        out["total_by_project"] = len(all_by_proj)
    return out


def _compact_audit(data: dict) -> dict:
    return {
        "window_days": data.get("window_days"),
        "chunks_in_window": data.get("chunks_in_window"),
        "compliance": data.get("compliance"),
        "alerts": data.get("alerts") or [],
        "top_failing_tools": (data.get("top_failing_tools") or [])[:8],
        "top_error_signatures": (data.get("top_error_signatures") or [])[:8],
        "models": (data.get("models") or [])[:8],
    }


def call_tool(name: str, arguments: dict) -> dict:
    from tabularium import cloud

    url = server_url()
    verbose = bool(arguments.get("verbose"))
    if name == "memory_search":
        filters = {
            k: arguments[k]
            for k in ("project", "model", "provider", "kind", "tool_name", "thread_id", "since", "until")
            if arguments.get(k)
        }
        if arguments.get("messages_only"):
            filters["messages_only"] = True
        data = cloud.memory_search(
            arguments["query"],
            base_url=url,
            limit=int(arguments.get("limit", 6)),
            mode=arguments.get("mode", "hybrid"),
            filters=filters,
        )
        if not verbose:
            max_chars = max(120, min(int(arguments.get("max_chars", 600)), 4000))
            seen: set[tuple[str, str]] = set()
            results = []
            for r in data.get("results", []):
                hit = _compact_hit(r, max_chars)
                key = (hit["thread_id"], hit["text"])
                if key in seen:
                    continue
                seen.add(key)
                results.append(hit)
            compact = {
                "query": data.get("query"),
                "mode": data.get("mode"),
                "count": len(results),
                "elapsed_ms": data.get("elapsed_ms"),
                "results": results,
            }
            if not results:
                compact["hint"] = "No hits; try mode='fts' for exact symbols or remove narrow filters."
            data = compact
        return {"content": [{"type": "text", "text": _dump_compact(data)}]}
    if name == "memory_thread":
        data = cloud.memory_thread(
            arguments["thread_id"],
            base_url=url,
            limit=int(arguments.get("limit", 30)),
            messages_only=bool(arguments.get("messages_only", True)),
        )
        if not verbose:
            max_chars = max(200, min(int(arguments.get("max_chars", 900)), 4000))
            data = {
                "thread_id": data.get("thread_id"),
                "count": data.get("count"),
                "chunks": [_compact_thread_chunk(c, max_chars) for c in data.get("chunks", [])],
            }
        return {"content": [{"type": "text", "text": _dump_compact(data)}]}
    if name == "memory_status":
        data = cloud.memory_health(base_url=url)
        return {"content": [{"type": "text", "text": _dump_compact(data)}]}
    if name == "memory_distilled":
        q = str(arguments.get("query") or "").strip()
        proj = str(arguments.get("project") or "").strip()
        since = str(arguments.get("since") or "").strip()
        if not q and not proj and not since:
            raw = cloud.memory_projects(base_url=url)
            data = raw if verbose else _compact_projects(raw)
        else:
            raw = cloud.memory_distilled(
                q,
                base_url=url,
                limit=int(arguments.get("limit", 5)),
                project=proj,
                since=since,
            )
            data = raw if verbose else _compact_distilled_cards(raw)
        return {"content": [{"type": "text", "text": _dump_compact(data)}]}
    if name == "memory_error_fix":
        raw = cloud.memory_error_fix(
            str(arguments.get("query") or "").strip(),
            base_url=url,
            limit=int(arguments.get("limit", 5)),
            project=str(arguments.get("project") or "").strip(),
        )
        max_chars = max(120, min(int(arguments.get("max_chars", 450)), 3000))
        data = raw if verbose else _compact_error_fixes(raw, max_chars)
        return {"content": [{"type": "text", "text": _dump_compact(data)}]}
    if name == "memory_analytics":
        raw = cloud.memory_analytics(base_url=url, days=int(arguments.get("days", 30)))
        data = raw if verbose else _compact_analytics(raw)
        return {"content": [{"type": "text", "text": _dump_compact(data)}]}
    if name == "memory_audit":
        raw = cloud.memory_audit(base_url=url, days=int(arguments.get("days", 7)))
        data = raw if verbose else _compact_audit(raw)
        return {"content": [{"type": "text", "text": _dump_compact(data)}]}
    raise ValueError(f"unknown tool: {name}")


def handle_request(msg: dict) -> dict | None:
    if not isinstance(msg, dict):
        return {"jsonrpc": "2.0", "id": None, "error": {"code": -32600, "message": "Invalid Request"}}
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "notifications/initialized":
        return None
    if method == "ping":
        return {"jsonrpc": "2.0", "id": msg_id, "result": {}}
    if method == "initialize":
        raw_params = msg.get("params")
        if raw_params is not None and not isinstance(raw_params, dict):
            return {"jsonrpc": "2.0", "id": msg_id, "error": {"code": -32602, "message": "Invalid params"}}
        req_ver = (raw_params or {}).get("protocolVersion") or DEFAULT_PROTOCOL_VERSION
        return {
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": req_ver,
                "capabilities": {"tools": {}},
                "serverInfo": SERVER_INFO,
            },
        }
    if method == "tools/list":
        return {"jsonrpc": "2.0", "id": msg_id, "result": {"tools": TOOLS}}
    if method == "tools/call":
        raw_params = msg.get("params")
        if raw_params is not None and not isinstance(raw_params, dict):
            return {"jsonrpc": "2.0", "id": msg_id, "error": {"code": -32602, "message": "Invalid params"}}
        params = raw_params or {}
        try:
            raw_args = params.get("arguments")
            if raw_args is not None and not isinstance(raw_args, dict):
                raise ValueError("arguments must be a JSON object")
            result = call_tool(params.get("name", ""), raw_args or {})
            return {"jsonrpc": "2.0", "id": msg_id, "result": result}
        except Exception as exc:
            return {
                "jsonrpc": "2.0",
                "id": msg_id,
                "result": {
                    "content": [{"type": "text", "text": f"Error: {type(exc).__name__}: {exc}"}],
                    "isError": True,
                },
            }
    if msg_id is None:
        return None
    return {
        "jsonrpc": "2.0",
        "id": msg_id,
        "error": {"code": -32601, "message": f"Method not found: {method}"},
    }


def main() -> None:
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        response = handle_request(msg)
        if response is not None:
            sys.stdout.write(json.dumps(response, ensure_ascii=False) + "\n")
            sys.stdout.flush()


if __name__ == "__main__":
    main()
