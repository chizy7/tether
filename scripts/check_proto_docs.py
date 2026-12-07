#!/usr/bin/env python3
"""Check that proto/remote.proto and proto/relay.proto are, byte for byte,
the `protobuf` blocks in docs/REMOTE.md. The page is the design and the
files are what gets compiled; a difference is a bug in one of them.

    python3 scripts/check_proto_docs.py           check, exit 1 on a difference
    python3 scripts/check_proto_docs.py --write   write the files from the page
"""

import difflib
import re
import sys
from pathlib import Path

root = Path(__file__).resolve().parent.parent
page = root / "docs" / "REMOTE.md"

# The package line of a block says which file it is.
files = {
    "tether.remote.v1": root / "proto" / "remote.proto",
    "tether.relay.v1": root / "proto" / "relay.proto",
}


def blocks(text):
    """Each ```protobuf block of the page, by its package."""
    found = {}
    for body in re.findall(r"^```protobuf\n(.*?)^```$", text, re.S | re.M):
        package = re.search(r"^package ([\w.]+);$", body, re.M)
        if package is None:
            sys.exit(f"{page.name}: a protobuf block has no package line")
        if package.group(1) in found:
            sys.exit(f"{page.name}: two protobuf blocks for package {package.group(1)}")
        found[package.group(1)] = body
    return found


found = blocks(page.read_text())
if set(found) != set(files):
    sys.exit(f"{page.name}: expected blocks for {sorted(files)}, found {sorted(found)}")

if "--write" in sys.argv[1:]:
    for package, path in files.items():
        path.write_text(found[package])
        print(f"wrote {path.relative_to(root)}")
    sys.exit(0)

different = False
for package, path in files.items():
    name = str(path.relative_to(root))
    on_disk = path.read_text() if path.exists() else ""
    if on_disk == found[package]:
        print(f"{name}: the same as its block in docs/{page.name}")
        continue
    different = True
    sys.stdout.writelines(
        difflib.unified_diff(
            found[package].splitlines(keepends=True),
            on_disk.splitlines(keepends=True),
            f"docs/{page.name} ({package})",
            name,
        )
    )
if different:
    sys.exit(
        "\nA .proto file differs from docs/REMOTE.md. Change both in the same "
        "pull request; `--write` copies the page into the files."
    )
