#!/usr/bin/env python3
"""Write errors.txt from a checkout of https://github.com/vitasdk/vita-headers: errors.py VITA_HEADERS > errors.txt"""

import pathlib
import re
import sys

LINE = re.compile(
	r"^\s*(?:#define\s+)?(\w+)\s*=?\s*\(?(0x8[0-9A-Fa-f]{7})\)?\s*,?\s*(?://!<|/\*\*<|//)?\s*(.*?)\s*(?:\*/)?$"
)

root = pathlib.Path(sys.argv[1]) / "include"
licence = (root.parent / "LICENSE.md").read_text(encoding="utf-8")
names = {}
for header in sorted(root.rglob("*.h")):
	for line in header.read_text(encoding="utf-8", errors="replace").splitlines():
		found = LINE.match(line)
		# Flags and formats use the same number range.
		if not found or not re.search(r"_ERR|_LOCATION_INFO_", found[1]):
			continue
		meaning = re.sub(r"::|`|\\\w+ ", "", found[3]).strip()
		# Two modules share a few codes: the first name stays, and so does the first explanation.
		old = names.get(int(found[2], 16), (found[1], ""))
		names[int(found[2], 16)] = (old[0], old[1] or meaning)

print("# Error codes of the PlayStation Vita, made by errors.py from https://github.com/vitasdk/vita-headers (MIT).")
print("#")
for line in licence.strip().splitlines():
	print(f"# {line}".rstrip())
for code, (name, meaning) in sorted(names.items()):
	print(f"{code:08X} {name} {meaning}".rstrip())
