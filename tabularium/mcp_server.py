"""Stdio MCP server exposing Tabularium hybrid search, distilled memory, error-fixes, analytics, and audits."""

import json
import os
import sys

from tabularium import __version__, cloud
from tabularium.config import DEFAULT_MEMORY_URL

SERVER_INFO = {"name": "tabularium", "version": __version__}
DEFAULT_PROTOCOL_VERSION = "2024-11-05"

TOOLS = [
    {
        "name": "memory_search",
        "description": (
            "Hybrid semantic vector + FTS5 search over the Tabularium session archive "
            "(chats, decisions, commands, file edits, subagent results). "
            "Set messages_only=true to search only messages and summaries. Use mode='fts' for exact symbols or flags."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Natural language query or exact symbol/error snippet"},
                "limit": {"type": "integer", "default": 8, "minimum": 1, "maximum": 30},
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
                "max_chars": {"type": "integer", "default": 900, "minimum": 120, "maximum": 4000},
                "verbose": {"type": "boolean", "default": False},
            },
            "required": ["query"],
        },
    },
    {
        "name": "memory_thread",
        "description": (
            "Fetch chronological memory chunks for a thread_id or prefix. "
            "Defaults to messages_only=true; set messages_only=false to include tool logs."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "thread_id": {"type": "string"},
                "limit": {"type": "integer", "default": 40, "minimum": 1, "maximum": 200},
                "messages_only": {"type": "boolean", "default": True},
                "max_chars": {"type": "integer", "default": 1200, "minimum": 200, "maximum": 4000},
                "verbose": {"type": "boolean", "default": False},
            },
            "required": ["thread_id"],
        },
    },
    {
        "name": "memory_status",
        "description": "Check health, indexing progress, and vector count of the Tabularium memory service.",
        "inputSchema": {"type": "object", "properties": {}},
    },
    {
        "name": "memory_distilled",
        "description": (
            "Search distilled thread summary cards (goal, decisions, outcomes, files) with recency boost, "
            "or omit query to list project passports across all projects."
        ),
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {"type": "string", "default": ""},
                "project": {"type": "string"},
                "since": {"type": "string"},
                "limit": {"type": "integer", "default": 6, "minimum": 1, "maximum": 20},
            },
        },
    },
    {
        "name": "memory_error_fix",
        "description": "Search extracted (error symptom -> candidate fix) pairs observed in past sessions.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "Error message, HTTP code, exception, or symptom"},
                "project": {"type": "string"},
                "limit": {"type": "integer", "default": 5, "minimum": 1, "maximum": 15},
            },
            "required": ["query"],
        },
    },
    {
        "name": "memory_analytics",
        "description": "Return model benchmark and routing telemetry (runs, tool failures, pushbacks) across projects.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "days": {"type": "integer", "default": 30, "minimum": 1, "maximum": 365},
            },
        },
    },
    {
        "name": "memory_audit",
        "description": "Return automated compliance and recurring-failure audit for the last N days.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "days": {"type": "integer", "default": 7, "minimum": 1, "maximum": 90},
            },
        },
    },
]


def server_url() -> str:
    return os.environ.get("TABULARIUM_SERVER_URL", DEFAULT_MEMORY_URL)


def _trim(text: str, limit: int) -> str:
    text = (text or "").strip()
    if len(text) <= limit:
        return text
    return text[:limit].rstrip() + " ...[truncated]"


def _compact_hit(item: dict, max_chars: int) -> dict:
    out = {
        "score": item.get("score"),
        "date": (item.get("created_at") or "")[:16],
        "project": item.get("project_title") or "",
        "kind": item.get("kind") or "",
        "model": item.get("model") or "",
        "thread_id": item.get("thread_id") or "",
        "text": _trim(item.get("text") or "", max_chars),
    }
    if item.get("tool_name"):
        out["tool"] = item["tool_name"]
    if item.get("status"):
        out["status"] = item["status"]
    if item.get("file_paths"):
        out["files"] = item["file_paths"][:5]
    return out


def _compact_thread_chunk(item: dict, max_chars: int) -> dict:
    out = {
        "date": (item.get("created_at") or "")[:16],
        "kind": item.get("kind") or "",
        "model": item.get("model") or "",
        "text": _trim(item.get("text") or "", max_chars),
    }
    if item.get("tool_name"):
        out["tool"] = item["tool_name"]
    if item.get("status"):
        out["status"] = item["status"]
    return out


def call_tool(name: str, arguments: dict) -> dict:
    url = server_url()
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
            limit=int(arguments.get("limit", 8)),
            mode=arguments.get("mode", "hybrid"),
            filters=filters,
        )
        if not arguments.get("verbose"):
            max_chars = max(120, min(int(arguments.get("max_chars", 900)), 4000))
            data = {
                "query": data.get("query"),
                "mode": data.get("mode"),
                "count": data.get("count"),
                "elapsed_ms": data.get("elapsed_ms"),
                "results": [_compact_hit(r, max_chars) for r in data.get("results", [])],
            }
        return {"content": [{"type": "text", "text": json.dumps(data, ensure_ascii=False, indent=2)}]}
    if name == "memory_thread":
        data = cloud.memory_thread(
            arguments["thread_id"],
            base_url=url,
            limit=int(arguments.get("limit", 40)),
            messages_only=bool(arguments.get("messages_only", True)),
        )
        if not arguments.get("verbose"):
            max_chars = max(200, min(int(arguments.get("max_chars", 1200)), 4000))
            data = {
                "thread_id": data.get("thread_id"),
                "count": data.get("count"),
                "chunks": [_compact_thread_chunk(c, max_chars) for c in data.get("chunks", [])],
            }
        return {"content": [{"type": "text", "text": json.dumps(data, ensure_ascii=False, indent=2)}]}
    if name == "memory_status":
        data = cloud.memory_health(base_url=url)
        return {"content": [{"type": "text", "text": json.dumps(data, ensure_ascii=False, indent=2)}]}
    if name == "memory_distilled":
        q = str(arguments.get("query") or "").strip()
        proj = str(arguments.get("project") or "").strip()
        since = str(arguments.get("since") or "").strip()
        if not q and not proj and not since:
            data = cloud.memory_projects(base_url=url)
        else:
            data = cloud.memory_distilled(
                q,
                base_url=url,
                limit=int(arguments.get("limit", 6)),
                project=proj,
                since=since,
            )
        return {"content": [{"type": "text", "text": json.dumps(data, ensure_ascii=False, indent=2)}]}
    if name == "memory_error_fix":
        data = cloud.memory_error_fix(
            str(arguments.get("query") or "").strip(),
            base_url=url,
            limit=int(arguments.get("limit", 5)),
            project=str(arguments.get("project") or "").strip(),
        )
        return {"content": [{"type": "text", "text": json.dumps(data, ensure_ascii=False, indent=2)}]}
    if name == "memory_analytics":
        data = cloud.memory_analytics(base_url=url, days=int(arguments.get("days", 30)))
        return {"content": [{"type": "text", "text": json.dumps(data, ensure_ascii=False, indent=2)}]}
    if name == "memory_audit":
        data = cloud.memory_audit(base_url=url, days=int(arguments.get("days", 7)))
        return {"content": [{"type": "text", "text": json.dumps(data, ensure_ascii=False, indent=2)}]}
    raise ValueError(f"unknown tool: {name}")


def handle_request(msg: dict) -> dict | None:
    method = msg.get("method")
    msg_id = msg.get("id")
    if method == "notifications/initialized":
        return None
    if method == "ping":
        return {"jsonrpc": "2.0", "id": msg_id, "result": {}}
    if method == "initialize":
        req_ver = (msg.get("params") or {}).get("protocolVersion") or DEFAULT_PROTOCOL_VERSION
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
        params = msg.get("params") or {}
        try:
            result = call_tool(params.get("name", ""), params.get("arguments") or {})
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
