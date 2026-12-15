#!/bin/sh
# qt6base 版本自动识别：jell 同步到的 qt6base/Makefile 缺 PKG_BASE/PKG_BUGFIX
# 定义（PKG_VERSION 为空，下载 qtbase-..tar.gz 404）。同步时从上游
# immortalwrt/packages openwrt-25.12 分支读当前版本与 hash，写回本地
# Makefile，上游升版本自动跟随，不写死。
set -e
MK="qt6base/Makefile"
[ -f "$MK" ] || exit 0
UP="$(curl -fsSL https://raw.githubusercontent.com/immortalwrt/packages/openwrt-25.12/libs/qt6base/Makefile)" || exit 0
BASE="$(printf '%s\n' "$UP" | sed -n 's/^PKG_BASE:=//p' | head -1)"
BUGFIX="$(printf '%s\n' "$UP" | sed -n 's/^PKG_BUGFIX:=//p' | head -1)"
HASH="$(printf '%s\n' "$UP" | sed -n 's/^PKG_HASH:=//p' | head -1)"
[ -n "$BASE" ] && [ -n "$BUGFIX" ] && [ -n "$HASH" ] || exit 0
# 版本定义：已有则改值，没有则插到 PKG_VERSION 前
if grep -q '^PKG_BASE' "$MK"; then
  sed -i "s/^PKG_BASE[?:]*=.*/PKG_BASE:=$BASE/" "$MK"
else
  sed -i "/^PKG_VERSION/i PKG_BASE:=$BASE" "$MK"
fi
if grep -q '^PKG_BUGFIX' "$MK"; then
  sed -i "s/^PKG_BUGFIX[?:]*=.*/PKG_BUGFIX:=$BUGFIX/" "$MK"
else
  sed -i "/^PKG_VERSION/i PKG_BUGFIX:=$BUGFIX" "$MK"
fi
sed -i "s/^PKG_HASH:=.*/PKG_HASH:=$HASH/" "$MK"
sed -i 's/^PKG_VERSION:=.*/PKG_VERSION:=$(PKG_BASE).$(PKG_BUGFIX)/' "$MK"
# 源码地址与 hash 对应的 tar.xz 镜像（codeload tar.gz 与 hash 不匹配）
sed -i 's|^PKG_SOURCE:=.*|PKG_SOURCE:=qtbase-everywhere-src-$(PKG_VERSION).tar.xz|' "$MK"
sed -i 's|^HOST_BUILD_DIR:=.*|HOST_BUILD_DIR:=$(BUILD_DIR_HOST)/qtbase-everywhere-src-$(PKG_VERSION)|' "$MK"
sed -i 's|^PKG_BUILD_DIR:=.*|PKG_BUILD_DIR:=$(BUILD_DIR)/qtbase-everywhere-src-$(PKG_VERSION)|' "$MK"
rm -f qt6base/patches/010-fix-gcc14-stylesheet.patch
python3 - "$MK" <<'PYEOF'
import re, sys
p = sys.argv[1]
t = open(p).read()
url = ("PKG_SOURCE_URL:=https://mirrors.tencent.com/qt/archive/qt/$(PKG_BASE)/$(PKG_VERSION)/submodules/ \\\n"
       "\t\t  https://mirrors.aliyun.com/qt/archive/qt/$(PKG_BASE)/$(PKG_VERSION)/submodules/ \\\n"
       "\t\t  https://download.qt.io/archive/qt/$(PKG_BASE)/$(PKG_VERSION)/submodules/")
t = re.sub(r'^PKG_SOURCE_URL:=.*(?:\\\n.*)*', url, t, count=1, flags=re.M)
open(p, 'w').write(t)
PYEOF
echo "qt6base version synced from upstream: $BASE.$BUGFIX"
grep -E '^PKG_(BASE|BUGFIX|VERSION|SOURCE|HASH)' "$MK"
