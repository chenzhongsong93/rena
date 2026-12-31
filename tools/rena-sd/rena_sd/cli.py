"""Offline machine-readable CLI entry point for scalar-1 validation and XMILE 1.0 export."""

from __future__ import annotations

import argparse
import json
from collections.abc import Sequence
from pathlib import Path
from typing import Any

from .model import RunSettings, load_model
from .xmile import to_xmile

MAX_BINDINGS_BYTES = 16 * 1024 * 1024


def read_json(path: Path) -> Any:
    raw = path.read_bytes()
    if len(raw) > MAX_BINDINGS_BYTES:
        raise ValueError(f"bindings file exceeds {MAX_BINDINGS_BYTES} bytes")
    return json.loads(raw.decode("utf-8"))


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="rena-sd")
    commands = parser.add_subparsers(dest="command", required=True)
    for name in ("validate", "export"):
        sub = commands.add_parser(name)
        sub.add_argument("--model", required=True)
        sub.add_argument("--bindings", type=Path, required=True)
        if name == "export":
            sub.add_argument("--output", type=Path, required=True)
            for setting, default in (
                ("start", 0.0),
                ("stop", 24.0),
                ("dt", 0.25),
                ("saveper", 1.0),
            ):
                sub.add_argument("--" + setting, type=float, default=default)
    args = parser.parse_args(argv)
    try:
        model = load_model(read_json(args.bindings), args.model)
        result: dict[str, Any] = {
            "status": "Valid",
            "model": model.iri,
            "variables": len(model.variables),
        }
        if args.command == "export":
            args.output.write_bytes(
                to_xmile(
                    model, RunSettings(args.start, args.stop, args.dt, args.saveper)
                )
            )
            result["output"] = str(args.output)
        # ASCII escapes preserve Unicode values and form valid UTF-8 JSON even
        # when a Windows caller has configured a legacy pipe encoding.
        print(json.dumps(result, ensure_ascii=True, allow_nan=False))
        return 0
    except (ValueError, TypeError, RuntimeError, OSError, KeyError) as exc:
        error: dict[str, Any] = {
            "status": getattr(exc, "status", "Failed"),
            "error": type(exc).__name__,
            "message": str(exc),
        }
        for name in ("code", "resource", "field"):
            if hasattr(exc, name):
                error[name] = getattr(exc, name)
        print(json.dumps(error, ensure_ascii=True, allow_nan=False))
        return 1
