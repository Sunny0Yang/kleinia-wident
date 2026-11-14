# SPDX-License-Identifier: Apache-2.0
"""wident CLI: `inspect` runs identification over a snapshot source; `watch` is a stub."""
from __future__ import annotations

import argparse
import sys


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="wident", description="application workload identification (trial)")
    sub = parser.add_subparsers(dest="cmd", required=True)
    insp = sub.add_parser("inspect", help="run identification over a snapshot source")
    insp.add_argument("--source", choices=["live", "fixture"], default="fixture",
                      help="snapshot source: live (read-only) or fixture (JSON scenario)")
    insp.add_argument("--path", help="fixture scenario directory (frames.json) or file")
    insp.add_argument("--json", action="store_true", help="JSON output")
    sub.add_parser("watch", help="continuous mode (stub)")
    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)

    if args.cmd == "watch":
        print("watch: not implemented yet", file=sys.stderr)
        return 2
    if args.cmd == "inspect":
        try:
            from .engine import run_inspect
        except ImportError as exc:
            print(f"inspect: engine unavailable: {exc}", file=sys.stderr)
            return 2
        return run_inspect(args)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
