"""Weekly automated compliance and recurring-error audit CLI."""

import argparse
import json
import os
import sqlite3
import threading
from pathlib import Path

from tabularium.server import intelligence
from tabularium.server.config import Settings


def main() -> None:
    parser = argparse.ArgumentParser(prog="tabularium-audit")
    parser.add_argument("--days", type=int, default=7)
    parser.add_argument("--db", default="")
    parser.add_argument("--out-dir", default="")
    args = parser.parse_args()

    cfg = Settings()
    db_path = Path(args.db) if args.db else cfg.db_path
    out_dir = Path(args.out_dir) if args.out_dir else cfg.data_dir
    out_dir.mkdir(parents=True, exist_ok=True)

    con = sqlite3.connect(f"{db_path.resolve().as_uri()}?mode=ro", uri=True, timeout=30)
    con.create_function("py_lower", 1, lambda val: (val or "").lower())
    lock = threading.RLock()
    try:
        audit = intelligence.compute_weekly_audit(con, lock, days=args.days)
    finally:
        con.close()

    json_path = out_dir / "audit-latest.json"
    md_path = out_dir / "audit-latest.md"
    tmp_json = out_dir / ".audit-latest.json.tmp"
    tmp_md = out_dir / ".audit-latest.md.tmp"
    tmp_json.write_text(json.dumps(audit, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")
    tmp_md.write_text(intelligence.format_audit_markdown(audit), encoding="utf-8")
    os.replace(tmp_json, json_path)
    os.replace(tmp_md, md_path)
    print(f"wrote {json_path} and {md_path} (alerts={len(audit['alerts'])})")


if __name__ == "__main__":
    main()
