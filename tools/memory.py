#!/usr/bin/env python3
"""Fails when the agent documents outgrow their size limits. Remove entries; do not raise a limit."""

import glob
import os
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
LIMITS = {
    "AGENTS.md": 7_168,
    ".agents/orchestrator.md": 6_000,
    ".agents/memory/MEMORY.md": 5_000,
    ".agents/memory/backlog.md": 25_000,
    ".agents/memory/decisions/*.md": 60_000,
    "crates/interp/AGENTS.md": 3_000,
    "crates/*/AGENTS.md": 34_000,
}

failed = False
for pattern, limit in LIMITS.items():
    size = sum(os.path.getsize(path) for path in glob.glob(os.path.join(ROOT, pattern)))
    if size == 0 or size > limit:
        print(f"{pattern}: {size:,} bytes, and the limit is {limit:,}")
        failed = True
sys.exit(failed)
