#!/usr/bin/env python3
"""Apply dual-SDK (OpenWrt 25.12 APK vs 24.10 IPK) PKG_MIRROR_HASH for git packages.

OpenWrt 25.12 switched git archive packing defaults, producing different deterministic
tarball SHA256 hashes than 24.10 for the same commit. Running this script after
patches and auto-bump in jell.yml avoids fragile patch context failures while only
updating packages whose PKG_SOURCE_VERSION still matches the pinned commit.
"""

import os
import re
import sys

# rel_makefile: (expected_source_version_or_None, hash_2512_apk, hash_2410_ipk)
DUAL_HASHES = {
    "aliyundrive-webdav/Makefile": (
        "00caff62b55ae53327f1c8824b19b1c9532cc174",
        "c5c1895afffc1fd98485f2c05a397add84d71fc21dbcb57f57ccebe8fb13d418",
        "f8bfe9d7b8e003cebf1c6d6b37fe96cfb120f71487c0265cee8857696c4dca9f",
    ),
    "antileech/Makefile": (
        "1f8cd41220523b8858be9dc79571d563a5269df7",
        "97628995551fcb2bb15241ff17061e2a5328ec70ae2d00aaa86fc5148aa91c08",
        "2864c3b05ac74d313914f62540528b8fb2ff99c31943a0cfa1f26e2adc3a88db",
    ),
    "brlaser/Makefile": (
        "2a49e3287c70c254e7e3ac9dabe9d6a07218c3fa",
        "28059a160a1d497b70d67cfd748d11f85b02a925c939bfc8b005b250c209a87e",
        "7b3a39e6fe1a4ed1097007e4c958e3935b531ca4e5f8c2835a4a413859ca75c9",
    ),
    "cloudreve/Makefile": (
        "$(PKG_VERSION)",
        "5fe9b600f2ec67cbb1372f4331f08606d9eca5acdfd2f011dcf587159e086acc",
        "fd137b4c869cb4c6669d31afdd3ac08924a2e5084eda8dd6f5471e4bf053cdcc",
    ),
    "daed-next/Makefile": (
        "102cb562b6962b44c47f38092284d2ab2506a702",
        "6b76b6e49378cb838b870beb4a14209a7c88b354cef90ea203bd98c29769c643",
        "6a764307a04613e2b3da5a196b683d720d32f26dcd3076b1790ac8d0c9fcbe96",
    ),
    "fullconenat/Makefile": (
        "74c5e6f3c7faaf33ece451697537c81781781c20",
        "84b2850894efc8acb846b8074899f3f1a094d744ff2c9420b31518635844e9ea",
        "8bad0cf5d90c52b4cad384e4f1b15ac28312f767fcffe692c606d87d8c3facfc",
    ),
    "ircddb-gateway/Makefile": (
        "$(PKG_REV)",
        "e5f30c6cf166aaafdcfe52417bc1f5349ab6a3724692337ac955d8a08b8cbcc7",
        "4e1d1c900a6a5068fb6841c32c7df67382f824474fd9bb05e437c2d8e6dfe5f0",
    ),
    "lean/mentohust/Makefile": (
        "557cffca8032b6d8ac948be8a79255dc64a1915d",
        "b06091c3abc0c62a8b50d1ab46fb5558a2d075f45e1c7e6b6dc515764b6b40dd",
        "1db6cd4402ea3e1fa2adc3adcc1490fffdac224ae83024d883429b8b67fb9c74",
    ),
    "mhz/Makefile": (
        "512f63021f6f0cec8e5e13be744dba0b4704cfae",
        "86e05738c7ec1f0f5ffef38af6bbce74637cf8592b5aea3056e6c9440cd6e235",
        "1827af2ed7a3c6f4499f6aacafcb668c3efcb1274135dfa50fe5ffa3eca4e140",
    ),
    "msd_lite/Makefile": (
        "4543cb88e138af872b4aa57fcefc218149cde108",
        "70633d7c4f0c8f553087a5922ba77f4f8ee26666fd1c8c112ad938939bc3d36f",
        "89f05ad514db91f6b2145d67ff352afafc6e2de8e4719f8ea16aa0c090e9f50b",
    ),
    "n2n/Makefile": (
        "a6f94564f2d6aaad925254590329c274058a53e5",
        "f7e2b6f8ecb84f8b612870764f67324728825d4c3752a69fa6d66f082135625e",
        "02fbb0f6a0e98239d214449543b8ee40a20d149faaf19bea9c57bd2b5c91b992",
    ),
    "openwrt-caddy/Makefile": (
        "0d98caea58f794f88e709b1bef2880996a471bca",
        "d8fedbd167e9fb42c9eb5230d3b24c33051fd287ba494b4ab4ef5540f672b557",
        "b42f33c7d678de0853534b288c799e6d39d61f30604bba1dcd91ea79f6894fbd",
    ),
    "oscam/Makefile": (
        "6d9801f2c605d7656d7e6b6fde5c8210b28e9d2d",
        "92e6c6b314abfb7c0bd5b6ff7e40f03053cabc704bc2fab923d320a3f9c71584",
        "8886dcc5690772ef22aed8c9474b9456c1e99139060ddc44c9ed8c57ea4a7bf1",
    ),
    "pcat-mgr/Makefile": (
        "754b4f0b783a44d48d91e2dbd6c1dfca667a3049",
        "df95ad7fe420dd8ff8db2aff0847515826cfb36b1fbaf60beeac5d1bbea2e120",
        "04f610b2dd55a7f355752c46c61fe6d8e25c643f146c8cfb503c75d8d2505df7",
    ),
    "quickjspp/Makefile": (
        "0c00c48895919fc02da3f191a2da06addeb07f09",
        "0002aceaa29ee9f150f1950c6f2af04c2c9655c762b647a55370a12b12f2453a",
        "34cb61901a593c2315b542ccbfbb78307136553956e2c35582ac4ad6ac592df4",
    ),
    "rapidjson/Makefile": (
        "297637bc0a0f00dc504dbc1a47ebdaa577f8ae19",
        "80f13ceb5f5f47a0555f83be2e0c64f41293a7789e19470cff2957c0b64393b7",
        "72486c624762384c46e6c87cb32beac04f136419025379cc169f8fe9eda45765",
    ),
    "speedtest-web/Makefile": (
        "d8ccc31d3ae0ed2833691e3b8fc6fd1795d1ec13",
        "aff79406f9050e7ccc04af51458e00e49a90821dd50fb4cc2ab5d7fa7a66f3db",
        "63dad14ce21c78b37f223aacc4fd4611bbe1f9619afff8d52a38186441cb6a86",
    ),
    "switch-lan-play/Makefile": (
        "v$(PKG_VERSION)",
        "0d0d03c0d8edd0c543962f636222054fbaae40c4716af369e448438e02f15db7",
        "skip",
    ),
    "tinyfecvpn/Makefile": (
        "050874ca7c6941c94d6100faf467a88ecd818700",
        "52e8dff0dee8374847721848142c54498e97771690d60a72e4d8899f27f6350d",
        "9e48b5f8c366e064b6f93aa1f67255cc1b55b748193a93cc2c8678bad3c49d60",
    ),
    "tor-fw-helper/Makefile": (
        "481599ee37dd3135c9e17d1df4810f36b4de4e3d",
        "2bc6e318c0a7b8470a4d36decc907bacb033c234edda30d5abe204b090c83fb0",
        "f22d1400bec6b62636bd59cb3a51befc9cddbacccb790a758694c589cb2bc032",
    ),
    "torrserver/Makefile": (
        "cfefc6c99699471d96d781fe3a3e30f300fc56a5",
        "451e1a3d8e28cc855b0a28b4e9a8805c9135a027716f7a0f0482af31c4743a7f",
        "c30e08e439c04b8c8df32765be4eaf0651d4e46923861a24ec9bc8e0fe232aff",
    ),
}

# For packages whose PKG_SOURCE_VERSION is a variable, also verify PKG_VERSION
PINNED_VERSIONS = {
    "cloudreve/Makefile": "4.20.0",
    "switch-lan-play/Makefile": "0.2.3",
}


def main():
    dry_run = "--dry-run" in sys.argv
    root = "."
    for arg in sys.argv[1:]:
        if not arg.startswith("-"):
            root = arg
            break

    updated = 0
    for rel, (expected_sv, h25, h24) in sorted(DUAL_HASHES.items()):
        path = os.path.join(root, rel)
        if not os.path.isfile(path):
            continue
        txt = open(path, "r", encoding="utf-8", errors="replace").read()
        if "CONFIG_USE_APK" in txt:
            continue

        m_sv = re.search(r"^PKG_SOURCE_VERSION\s*[:?]?=\s*(.+)$", txt, re.M)
        if expected_sv and (not m_sv or m_sv.group(1).strip() != expected_sv):
            print(f"SKIP [sv changed] {rel}: found {m_sv.group(1).strip() if m_sv else None}")
            continue

        if rel in PINNED_VERSIONS:
            m_pv = re.search(r"^PKG_VERSION\s*[:?]?=\s*(.+)$", txt, re.M)
            if not m_pv or m_pv.group(1).strip() != PINNED_VERSIONS[rel]:
                print(f"SKIP [ver changed] {rel}: found {m_pv.group(1).strip() if m_pv else None}")
                continue

        block = (
            "ifeq ($(CONFIG_USE_APK),y)\n"
            f"  PKG_MIRROR_HASH:={h25}\n"
            "else\n"
            f"  PKG_MIRROR_HASH:={h24}\n"
            "endif"
        )
        new_txt, n = re.subn(r"^PKG_MIRROR_HASH\s*[:?]?=.*$", block, txt, count=1, flags=re.M)
        if n == 0:
            # Insert right after PKG_SOURCE_VERSION if PKG_MIRROR_HASH was omitted
            new_txt, n = re.subn(
                r"^(PKG_SOURCE_VERSION\s*[:?]?=.*)$",
                r"\1\n" + block,
                txt,
                count=1,
                flags=re.M,
            )
        if n and new_txt != txt:
            if not dry_run:
                open(path, "w", encoding="utf-8").write(new_txt)
            print(f"FIXED [hash] {rel}")
            updated += 1

    print(f"fix_git_hashes: {updated} Makefiles {'would be ' if dry_run else ''}updated")


if __name__ == "__main__":
    main()
