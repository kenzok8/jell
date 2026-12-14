#!/usr/bin/env python3
"""Normalize OpenWrt Makefile PKG_VERSION/PKG_RELEASE for apk (OpenWrt 25.12+).

OpenWrt 25.12 apk mkpkg strictly validates package versions against:
  ^[0-9]+(\\.[0-9]+)*([a-z])?(_(alpha|beta|pre|rc|cvs|svn|git|hg|p)[0-9]*)*(~[0-9a-f]+)?(-r[0-9]+)?$

This script runs after patches and auto-bump in jell.yml. It rewrites only
Makefiles whose effective version fails apk validation, preserving download
URLs, source filenames, git subdirs, and build directories via
PKG_UPSTREAM_VERSION / explicit PKG_SOURCE_SUBDIR / PKG_BUILD_DIR.
"""

import os
import re
import sys

APK_VER_RE = re.compile(
    r"^[0-9]+(\.[0-9]+)*([a-z])?"
    r"(_(alpha|beta|pre|rc|cvs|svn|git|hg|p)[0-9]*)*"
    r"(~[0-9a-f]+)?(-r[0-9]+)?$"
)


def is_valid_apk(ver: str, rel: str) -> bool:
    if not ver:
        return True
    full = f"{ver}-r{rel}" if rel else ver
    return bool(APK_VER_RE.match(full))


def sanitize_version_release(ver: str, rel: str):
    v = ver.strip()
    r = rel.strip()

    # 1. Strip -r<digits> embedded at end of PKG_VERSION (e.g. 1.0.0-r20260824, 0.18.0-r1)
    m = re.match(r"^(.+)-r([0-9]+)$", v)
    if m:
        base_v, emb_r = m.group(1), m.group(2)
        if not r or r == "1":
            v, r = base_v, emb_r
        else:
            v = f"{base_v}.{emb_r}"

    # 2. Handle non-numeric PKG_RELEASE
    if r and not re.match(r"^[0-9]+$", r):
        m_pre = re.match(r"^(alpha|beta|pre|rc)([0-9]*)$", r, re.I)
        m_num_date = re.match(r"^([0-9]+)-([0-9]+)$", r)
        m_dotted = re.match(r"^[0-9]+(\.[0-9]+)+$", r)
        if m_pre:
            v = f"{v}_{m_pre.group(1).lower()}{m_pre.group(2)}"
            r = "1"
        elif m_num_date:
            v = f"{v}.{m_num_date.group(2)}"
            r = m_num_date.group(1)
        elif m_dotted:
            v = f"{v}.{r}"
            r = "1"
        else:
            digits = re.sub(r"[^0-9]", "", r)
            r = digits if digits else "1"

    # 3. Strip leading non-digit prefix (e.g. v1.8.0, MatriX.152, zzz-99.999.99999-1.0.2)
    v = re.sub(r"^[a-zA-Z]+[-._]?", "", v)

    # 4. Special upstream patterns -> apk-valid equivalents
    # 2.3.3op2 -> 2.3.3_p2 ; 0.4.8p3 -> 0.4.8_p3
    v = re.sub(r"([0-9])op([0-9]+)", r"\1_p\2", v)
    v = re.sub(r"([0-9])p([0-9]+)", r"\1_p\2", v)
    # 4.5.2_v2.0.8 -> 4.5.2.2.0.8
    v = re.sub(r"_v([0-9])", r".\1", v)
    # -dev.2024101306 -> _pre2024101306
    v = re.sub(r"-dev\.?([0-9]*)", r"_pre\1", v, flags=re.I)
    # -(alpha|beta|pre|rc)[.]?[0-9]* -> _\1\2
    v = re.sub(r"-(alpha|beta|pre|rc)\.?([0-9]*)", lambda m: f"_{m.group(1).lower()}{m.group(2)}", v, flags=re.I)
    # -R1 -> .1 (e.g. kismet 2016-07-R1)
    v = re.sub(r"-R([0-9]+)", r".\1", v)
    # Trailing git short commit hash -96f3ca1 (must contain a-f or be 7+ hex chars after date/ver)
    m_hash = re.match(r"^(.+)-([0-9a-f]{7,40})$", v)
    if m_hash and re.search(r"[a-f]", m_hash.group(2)):
        v = f"{m_hash.group(1)}~{m_hash.group(2)}"
    # Remaining hyphens -> dots (dates 2023-05-31, 1.0.0-20230829, 0.10-2)
    v = v.replace("-", ".")
    # Collapse duplicate dots
    v = re.sub(r"\.\.+", ".", v).strip(".")

    return v, r


def process_makefile(path: str, dry_run: bool = False) -> bool:
    try:
        txt = open(path, "r", encoding="utf-8", errors="replace").read()
    except OSError:
        return False

    if "package.mk" not in txt and "luci.mk" not in txt:
        return False

    lines = txt.splitlines(keepends=True)

    ver_idx = None
    ver_op = ":="
    ver_val = ""
    rel_idx = None
    rel_op = ":="
    rel_val = ""
    date_idx = None
    date_val = ""

    for i, line in enumerate(lines):
        m = re.match(r"^PKG_VERSION\s*([:?]?=)\s*(.*)$", line)
        if m and ver_idx is None:
            ver_idx, ver_op, ver_val = i, m.group(1), m.group(2).strip()
            continue
        m = re.match(r"^PKG_RELEASE\s*([:?]?=)\s*(.*)$", line)
        if m and rel_idx is None:
            rel_idx, rel_op, rel_val = i, m.group(1), m.group(2).strip()
            continue
        m = re.match(r"^PKG_SOURCE_DATE\s*[:?]?=\s*(.*)$", line)
        if m and date_idx is None:
            date_idx, date_val = i, m.group(1).strip()
            continue

    # Fix common typo $(AUTORELESE) -> $(AUTORELEASE)
    typo_fixed = False
    if rel_val == "$(AUTORELESE)":
        lines[rel_idx] = f"PKG_RELEASE{rel_op}$(AUTORELEASE)\n"
        rel_val = "$(AUTORELEASE)"
        typo_fixed = True

    # Case 1: Only PKG_SOURCE_DATE is set (no PKG_VERSION)
    if ver_idx is None and date_idx is not None and date_val:
        if "$(" in date_val or "${" in date_val:
            return typo_fixed
        if "$(" in rel_val or "${" in rel_val:
            chk_rel = "1"
        else:
            chk_rel = rel_val
        if is_valid_apk(date_val, chk_rel):
            return typo_fixed

        new_ver = "$(subst -,.,$(PKG_SOURCE_DATE))"
        sanitized_date = date_val.replace("-", ".")
        new_rel = rel_val
        if rel_val and "$(" not in rel_val and "${" not in rel_val and not re.match(r"^[0-9]+$", rel_val):
            _, new_rel = sanitize_version_release(sanitized_date, rel_val)
            # If non-numeric rel folded into version (e.g. lean/pcat-manager 2023-03-17 + 1.0.16)
            folded_v, new_rel = sanitize_version_release(sanitized_date, rel_val)
            new_ver = folded_v
        else:
            folded_v = sanitized_date

        if not is_valid_apk(folded_v, new_rel if "$(" not in new_rel else "1"):
            return typo_fixed

        extra = [f"PKG_VERSION:={new_ver}\n"]
        # Preserve PKG_SOURCE_SUBDIR and PKG_BUILD_DIR so git tarballs / hashes stay identical
        has_git = bool(re.search(r"^PKG_SOURCE_PROTO\s*[:?]?=\s*git\b", txt, re.M))
        has_subdir = bool(re.search(r"^PKG_SOURCE_SUBDIR\s*[:?]?=", txt, re.M))
        has_bdir = bool(re.search(r"^PKG_BUILD_DIR\s*[:?]?=", txt, re.M))
        if has_git and not has_subdir:
            extra.append("PKG_SOURCE_SUBDIR:=$(PKG_NAME)-$(PKG_SOURCE_DATE)\n")
        if not has_bdir:
            extra.append("PKG_BUILD_DIR:=$(BUILD_DIR)/$(PKG_NAME)-$(PKG_SOURCE_DATE)\n")

        if rel_idx is not None and new_rel != rel_val:
            lines[rel_idx] = f"PKG_RELEASE{rel_op}{new_rel}\n"
        lines.insert(date_idx + 1, "".join(extra))
        if not dry_run:
            open(path, "w", encoding="utf-8").write("".join(lines))
        print(f"FIXED [date] {path}: {date_val} -> {new_ver} (rel={new_rel})")
        return True

    # Case 2: Literal PKG_VERSION is set
    if ver_idx is None or not ver_val or "$(" in ver_val or "${" in ver_val:
        return typo_fixed
    if "$(" in rel_val or "${" in rel_val:
        return typo_fixed
    if is_valid_apk(ver_val, rel_val):
        return typo_fixed

    new_ver, new_rel = sanitize_version_release(ver_val, rel_val)
    if not is_valid_apk(new_ver, new_rel):
        print(f"WARN  [skip] {path}: could not sanitize ver={ver_val!r} rel={rel_val!r} -> {new_ver!r}-r{new_rel!r}", file=sys.stderr)
        return typo_fixed

    # Check if $(PKG_VERSION) is referenced elsewhere in the Makefile
    ver_refs = False
    for i, line in enumerate(lines):
        if i == ver_idx:
            continue
        if "$(PKG_VERSION)" in line or "${PKG_VERSION}" in line:
            # Ignore self-sanitizing lines like PKG_VERSION:=$(subst ...)
            if re.match(r"^PKG_VERSION\s*[:?]?=", line):
                continue
            ver_refs = True
            break

    has_src = bool(re.search(r"^PKG_SOURCE(_URL|_PROTO)?\s*[:?]?=", txt, re.M))
    has_bdir = bool(re.search(r"^PKG_BUILD_DIR\s*[:?]?=", txt, re.M))
    has_git = bool(re.search(r"^PKG_SOURCE_PROTO\s*[:?]?=\s*git\b", txt, re.M))
    has_subdir = bool(re.search(r"^PKG_SOURCE_SUBDIR\s*[:?]?=", txt, re.M))

    if new_ver != ver_val and (ver_refs or has_src):
        # Preserve original version for download/build paths via PKG_UPSTREAM_VERSION
        for i, line in enumerate(lines):
            if i == ver_idx or re.match(r"^PKG_VERSION\s*[:?]?=", line):
                continue
            if "$(PKG_VERSION)" in line or "${PKG_VERSION}" in line:
                lines[i] = line.replace("$(PKG_VERSION)", "$(PKG_UPSTREAM_VERSION)").replace("${PKG_VERSION}", "$(PKG_UPSTREAM_VERSION)")
        extra = [f"PKG_UPSTREAM_VERSION:={ver_val}\n", f"PKG_VERSION{ver_op}{new_ver}\n"]
        if has_git and not has_subdir:
            extra.append("PKG_SOURCE_SUBDIR:=$(PKG_NAME)-$(PKG_UPSTREAM_VERSION)\n")
        if has_src and not has_bdir:
            extra.append("PKG_BUILD_DIR:=$(BUILD_DIR)/$(PKG_NAME)-$(PKG_UPSTREAM_VERSION)\n")
        lines[ver_idx] = "".join(extra)
    else:
        lines[ver_idx] = f"PKG_VERSION{ver_op}{new_ver}\n"

    if rel_idx is not None and new_rel != rel_val:
        lines[rel_idx] = f"PKG_RELEASE{rel_op}{new_rel}\n"
        # Clean up any duplicate PKG_RELEASE lines (e.g. qBittorrent-static)
    elif rel_idx is None and new_rel:
        lines.insert(ver_idx + 1, f"PKG_RELEASE:={new_rel}\n")

    if not dry_run:
        open(path, "w", encoding="utf-8").write("".join(lines))
    print(f"FIXED [ver]  {path}: {ver_val}-r{rel_val} -> {new_ver}-r{new_rel}")
    return True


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
            mk = os.path.join(dp, "Makefile")
            if process_makefile(mk, dry_run=dry_run):
                changed += 1
    print(f"fix_apk_versions: {changed} Makefiles {'would be ' if dry_run else ''}updated")


if __name__ == "__main__":
    main()
