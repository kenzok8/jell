#!/usr/bin/env python3
"""Ensure Go packages disable MIPS16 so CGO runtime assembly compiles on mips/mipsel.

OpenWrt 24.10/25.12 builds mips_24kc/mipsel_24kc with -mips16 by default unless
PKG_BUILD_FLAGS includes no-mips16 (legacy PKG_USE_MIPS16:=0 is ignored).
Go's runtime/cgo/gcc_mipsx.S fails to assemble under -mips16.
"""

import os
import re
import sys


def process_makefile(path: str, dry_run: bool = False) -> bool:
    try:
        txt = open(path, "r", encoding="utf-8", errors="replace").read()
    except OSError:
        return False

    if "golang-package.mk" not in txt:
        return False
    if re.search(r"^\s*PKG_BUILD_FLAGS\s*[:+?]?=.*\bno-mips16\b", txt, re.M):
        return False

    if re.search(r"^PKG_BUILD_FLAGS\s*[:+?]?=", txt, re.M):
        new_txt, n = re.subn(
            r"^(PKG_BUILD_FLAGS\s*[:+?]?=.*)$",
            r"\1 no-mips16",
            txt,
            count=1,
            flags=re.M,
        )
    else:
        new_txt, n = re.subn(
            r"^(include\s+\$\(INCLUDE_DIR\)/package\.mk)",
            "PKG_BUILD_FLAGS:=no-mips16\n\n\\1",
            txt,
            count=1,
            flags=re.M,
        )
        if n == 0:
            new_txt, n = re.subn(
                r"^(include\s+.*golang-package\.mk)",
                "PKG_BUILD_FLAGS:=no-mips16\n\\1",
                txt,
                count=1,
                flags=re.M,
            )

    if n and new_txt != txt:
        if not dry_run:
            open(path, "w", encoding="utf-8").write(new_txt)
        print(f"FIXED [no-mips16] {path}")
        return True
    return False


def main():
    dry_run = "--dry-run" in sys.argv
    root = "."
    for arg in sys.argv[1:]:
        if not arg.startswith("-"):
            root = arg
            break

    changed = 0
    for dp, dirs, files in os.walk(root):
        dirs[:] = sorted(d for d in dirs if d not in (".git", ".github"))
        if "Makefile" in files:
            if process_makefile(os.path.join(dp, "Makefile"), dry_run=dry_run):
                changed += 1
    print(f"fix_mips16: {changed} Makefiles {'would be ' if dry_run else ''}updated")


if __name__ == "__main__":
    main()
