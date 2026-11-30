#!/bin/sh
# Build the hickory dns client that scripts/probe-upstreams.py prefers, and
# install it outside the cargo target directory so that a "cargo clean" in
# the source tree does not take the probe's backend away.
#
# The installed copy is stamped with the source commit; the probe compares
# that stamp with the current HEAD and warns when the client is stale.
#
# Usage: scripts/build-probe-client.sh
# Vars:  HICKORY_SRC (default /workspace/hickory-dns)
#        HICKORY_DNS_INSTALL (default /workspace/.tools/hickory-dns-client)
set -e

SRC=$HICKORY_SRC
[ -n "$SRC" ] || SRC=/workspace/hickory-dns
DEST=$HICKORY_DNS_INSTALL
[ -n "$DEST" ] || DEST=/workspace/.tools/hickory-dns-client
FEATURES=tls-ring,https-ring,quic-ring,h3-ring,rustls-platform-verifier

[ -d "$SRC" ] || { echo "source tree not found: $SRC" >&2; exit 1; }
cd "$SRC"

commit=$(git rev-parse --short HEAD 2>/dev/null || echo unknown)

echo "building hickory-util dns in $SRC (commit $commit)"
if ! CARGO_PROFILE_DEV_DEBUG=0 cargo build --offline -j2 -p hickory-util --bin dns --features "$FEATURES"; then
    echo "offline build failed, retrying with network" >&2
    CARGO_PROFILE_DEV_DEBUG=0 cargo build -j2 -p hickory-util --bin dns --features "$FEATURES"
fi

mkdir -p "$DEST"
install -m 755 target/debug/dns "$DEST/dns"
{
    echo "commit=$commit"
    echo "built=$(date -Iseconds)"
    echo "features=$FEATURES"
    echo "source=$SRC"
} > "$DEST/BUILD-INFO"

echo "installed $DEST/dns"
echo "stamped  $(tr '\n' ' ' < "$DEST/BUILD-INFO")"
