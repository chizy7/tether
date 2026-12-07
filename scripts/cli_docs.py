#!/usr/bin/env python3
"""Write docs/cli.md from the binaries' own --help, so the command reference
cannot drift from the code. Run from the repo root:

    python3 scripts/cli_docs.py [path/to/tether [path/to/tether-link]]

`tether-link` is a separate binary; it is looked for beside `tether` when its
path is not given.
"""

import subprocess
import sys
from pathlib import Path

tether = sys.argv[1] if len(sys.argv) > 1 else "tether"
if len(sys.argv) > 2:
    link = sys.argv[2]
elif "/" in tether:
    link = str(Path(tether).parent / "tether-link")
else:
    link = "tether-link"
out = Path(__file__).resolve().parent.parent / "docs" / "cli.md"


def help_text(binary, *args):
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


def section(name, path, text, depth):
    title = " ".join([name, *path])
    return f"{'#' * depth} `{title}`\n\n```text\n{text}\n```\n"


def reference(name, binary):
    """One section per command of `binary`, and one per subcommand under it."""
    top = help_text(binary)
    parts = [section(name, [], top, 2)]
    for command in subcommands(top):
        text = help_text(binary, command)
        parts.append(section(name, [command], text, 2))
        for sub in subcommands(text):
            parts.append(section(name, [command, sub], help_text(binary, command, sub), 3))
    return parts


# No version in the page: a release would then make it stale without any
# command having changed.
parts = [
    "# Command reference\n",
    "Generated from the `tether` and `tether-link` binaries by `scripts/cli_docs.py`. "
    "Do not edit by hand; the text is each command's own `--help`.\n",
    *reference("tether", tether),
    "`tether-link` is a separate binary, for "
    "[watching a run from your phone](remote-phone.md).\n",
    *reference("tether-link", link),
]

out.write_text("\n".join(parts))
print(f"wrote {out}")
