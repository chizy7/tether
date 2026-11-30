#!/usr/bin/env python3
"""Write docs/cli.md from the `tether` binary's own --help, so the command
reference cannot drift from the code. Run from the repo root:

    python3 scripts/cli_docs.py [path/to/tether]
"""

import subprocess
import sys
from pathlib import Path

binary = sys.argv[1] if len(sys.argv) > 1 else "tether"
out = Path(__file__).resolve().parent.parent / "docs" / "cli.md"


def help_text(*args):
    return subprocess.run(
        [binary, *args, "--help"], capture_output=True, text=True, check=True
    ).stdout.rstrip()


def subcommands(text):
    """Names listed under `Commands:` in a --help, minus `help`."""
    names = []
    in_block = False
    for line in text.splitlines():
        if line.startswith("Commands:"):
            in_block = True
            continue
        if in_block:
            if not line.startswith("  "):
                break
            name = line.split()[0]
            if name != "help":
                names.append(name)
    return names


def section(path, text, depth):
    title = " ".join(["tether", *path])
    return f"{'#' * depth} `{title}`\n\n```text\n{text}\n```\n"


# No version in the page: a release would then make it stale without any
# command having changed.
top = help_text()
parts = [
    "# Command reference\n",
    "Generated from the `tether` binary by `scripts/cli_docs.py`. Do not edit by "
    "hand; the text is each command's own `--help`.\n",
    section([], top, 2),
]
for name in subcommands(top):
    text = help_text(name)
    parts.append(section([name], text, 2))
    for sub in subcommands(text):
        parts.append(section([name, sub], help_text(name, sub), 3))

out.write_text("\n".join(parts))
print(f"wrote {out}")
