#!/usr/bin/env python3
"""Sanity probe for the DNS upstreams pinned in forwarder.toml.

hickory-dns has no bootstrap: every upstream is a literal IP plus a TLS
server name, so nothing re-resolves when a provider moves its A record.
This checks the four things that can rot:

  * the pinned IP is no longer advertised by the server name   (drift)
  * the certificate is about to expire                        (cert)
  * the endpoint stopped answering                            (transport)
  * the provider rewrites answers                             (NXDOMAIN)

Transport checks use the hickory-util "dns" client when it is built, because
that is the same hickory-net stack the router runs: same rustls config, same
h2 / quinn / h3 clients, same ALPN handling. It can therefore probe DoQ and
DoH3, which curl and openssl cannot. It also reproduces resolver-visible
behaviour that other clients hide. Build it with:

  cd /workspace/hickory-dns
  CARGO_PROFILE_DEV_DEBUG=0 cargo build -j2 -p hickory-util --bin dns \
      --features tls-ring,https-ring,quic-ring,h3-ring,rustls-platform-verifier

The client is looked up in this order: HICKORY_DNS_BIN, then the copy
installed by scripts/build-probe-client.sh in /workspace/.tools/hickory-dns-client,
then /workspace/hickory-dns/target/debug/dns. The installed copy survives a
cargo clean and carries a BUILD-INFO stamp; a stamp that no longer matches the
source HEAD is reported as stale. Without any client the script falls back to
curl (DoH) and python ssl (DoT) and skips QUIC.

DNSPod closes new connections when they arrive in bursts (observed: 2 of 6
rapid connections fail, recovered 5 s later), so probes are spaced out and each
check is retried with 5 s / 15 s backoff. A burst test against it looks like an
outage when it is only connection-rate limiting.

Set ROUTER_METRICS_URL=http://[addr]:9000/metrics to have it summarise the
router's per-upstream error counters as well.

Usage: scripts/probe-upstreams.py [forwarder.toml]
Exit: 0 all good, 1 warnings, 2 failures.
"""

import base64
import errno
import os
import random
import re
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import time
import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_CONF = ROOT / "hickory-dns" / "files" / "etc" / "hickory-dns" / "forwarder.toml"
INSTALLED_BIN = Path("/workspace/.tools/hickory-dns-client/dns")
FALLBACK_BIN = ROOT.parent / "hickory-dns" / "target" / "debug" / "dns"

DEFAULT_PORTS = {"udp": 53, "tcp": 53, "tls": 853, "https": 443, "quic": 853, "h3": 443}
NO_EGRESS = {errno.ENETUNREACH, errno.EHOSTUNREACH, errno.EADDRNOTAVAIL, errno.EAFNOSUPPORT}


def has_ipv6_egress():
    try:
        with open("/proc/net/if_inet6") as handle:
            for line in handle:
                parts = line.split()
                if len(parts) >= 6 and parts[5] != "lo" and int(parts[3], 16) == 0:
                    return True
    except OSError:
        pass
    return False

failures = 0
warnings = 0
backend = "fallback (curl/python)"


def ok(msg):
    print("PASS  " + msg)


def note(msg):
    print("INFO  " + msg)


def warn(msg):
    global warnings
    warnings += 1
    print("WARN  " + msg)


def fail(msg):
    global failures
    failures += 1
    print("FAIL  " + msg)


def is_v6(ip):
    return ":" in ip


def endpoint(entry):
    host = "[" + entry["ip"] + "]" if is_v6(entry["ip"]) else entry["ip"]
    return host + ":" + str(entry["port"])


def wire_query(label, qtype=1):
    name = label.rstrip(".")
    encoded = b"".join(bytes([len(part)]) + part.encode() for part in name.split(".")) + b"\x00"
    header = struct.pack("!HHHHHH", random.randrange(0x10000), 0x0100, 1, 0, 0, 0)
    return header + encoded + struct.pack("!HH", qtype, 1)


def parse_response(msg):
    if len(msg) < 12:
        raise ValueError("short response: " + str(len(msg)) + " bytes")
    _ident, flags, qdcount, ancount, _ns, _ar = struct.unpack("!HHHHHH", msg[:12])
    pos = 12

    def skip_name(pos):
        while True:
            length = msg[pos]
            if length == 0:
                return pos + 1
            if length & 0xC0 == 0xC0:
                return pos + 2
            pos += 1 + length

    for _ in range(qdcount):
        pos = skip_name(pos) + 4
    answers = []
    for _ in range(ancount):
        pos = skip_name(pos)
        rtype, _rclass, _ttl, rdlength = struct.unpack("!HHIH", msg[pos:pos + 10])
        pos += 10
        rdata = msg[pos:pos + rdlength]
        pos += rdlength
        if rtype == 1 and rdlength == 4:
            answers.append(".".join(str(byte) for byte in rdata))
    return flags & 0xF, answers


def recv_exact(sock, count):
    buf = b""
    while len(buf) < count:
        chunk = sock.recv(count - len(buf))
        if not chunk:
            raise ConnectionError("connection closed mid-message")
        buf += chunk
    return buf


def dot_query(ip, name, label="example.com", timeout=10.0):
    context = ssl.create_default_context()
    query = wire_query(label)
    with socket.create_connection((ip, 853), timeout=timeout) as sock:
        with context.wrap_socket(sock, server_hostname=name) as tls:
            tls.sendall(struct.pack("!H", len(query)) + query)
            length = struct.unpack("!H", recv_exact(tls, 2))[0]
            body = recv_exact(tls, length)
    return parse_response(body)


def doh_query(ip, name, path, label="example.com", timeout=12):
    token = base64.urlsafe_b64encode(wire_query(label)).decode().rstrip("=")
    url = "https://" + name + path + "?dns=" + token
    target = "[" + ip + "]" if is_v6(ip) else ip
    with tempfile.NamedTemporaryFile() as out:
        proc = subprocess.run(
            [
                "curl", "-sS", "--max-time", str(timeout), "--http2",
                "--resolve", name + ":443:" + target,
                "-H", "accept: application/dns-message",
                "-o", out.name, "-w", "%{http_code}", url,
            ],
            capture_output=True,
            text=True,
        )
        code = (proc.stdout or "").strip()
        body = Path(out.name).read_bytes()
    if code != "200":
        raise RuntimeError("http " + (code or "error") + ": " + proc.stderr.strip())
    return parse_response(body)


def hickory_run(bin_path, entry, label):
    args = [str(bin_path), "-n", endpoint(entry), "-p", entry["kind"], "-t", entry["name"]]
    if entry["kind"] in ("https", "h3"):
        args += ["-e", entry["path"]]
    args += ["query", label, "A"]
    proc = subprocess.run(args, capture_output=True, text=True, timeout=30)
    return proc.returncode, proc.stdout + proc.stderr


def probe(bin_path, entry, label):
    """Return (rcode_text, answer_count_or_note) for one entry."""
    if bin_path:
        code, out = hickory_run(bin_path, entry, label)
        if code != 0:
            raise RuntimeError(out.strip().splitlines()[-1] if out.strip() else "exit " + str(code))
        if "received response" not in out:
            raise RuntimeError("no response line in client output")
        header = re.search(r"; header \d+:[A-Z]+[^\n]*:(\w+):", out)
        rcode = header.group(1) if header else "?"
        answers = len(re.findall(r"^\S+\. \d+ IN (?:A|AAAA) ", out, re.M))
        return rcode, answers

    if entry["kind"] == "https":
        rcode, answers = doh_query(entry["ip"], entry["name"], entry["path"], label=label)
        return {0: "NoError", 3: "NXDomain"}.get(rcode, str(rcode)), len(answers)
    if entry["kind"] == "tls":
        rcode, answers = dot_query(entry["ip"], entry["name"], label=label)
        return {0: "NoError", 3: "NXDomain"}.get(rcode, str(rcode)), len(answers)
    raise RuntimeError("no hickory client and no fallback for " + entry["kind"])


def attempt(fn, tries=3, delay=5.0):
    last = None
    for index in range(tries):
        if index:
            time.sleep(delay * index)
        try:
            return fn()
        except Exception as exc:
            last = exc
    raise last


def cert_expiry(name, ip):
    target = "[" + ip + "]" if is_v6(ip) else ip
    first = subprocess.Popen(
        ["openssl", "s_client", "-connect", target + ":443", "-servername", name, "-showcerts"],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
    )
    second = subprocess.run(
        ["openssl", "x509", "-noout", "-enddate"],
        stdin=first.stdout, capture_output=True, text=True,
    )
    first.stdout.close()
    first.wait()
    match = re.search(r"notAfter=(.+)", second.stdout)
    if not match:
        raise RuntimeError("could not read certificate")
    return (ssl.cert_time_to_seconds(match.group(1).strip()) - time.time()) / 86400.0


def resolve(name):
    found = set()
    for family in (socket.AF_INET, socket.AF_INET6):
        try:
            for info in socket.getaddrinfo(name, None, family, socket.SOCK_STREAM):
                found.add(info[4][0])
        except socket.gaierror:
            pass
    return found


def load_entries(path):
    data = tomllib.loads(path.read_text(encoding="utf-8"))
    zone = next(z for z in data["zones"] if z.get("zone") == ".")
    store = next(s for s in zone["stores"] if s.get("type") == "forward")
    entries = []
    for ns in store["name_servers"]:
        conn = ns["connections"][0]
        proto = conn["protocol"]
        kind = proto["type"]
        entries.append(
            {
                "ip": ns["ip"],
                "kind": kind,
                "name": proto.get("server_name", ""),
                "path": proto.get("path", "/dns-query"),
                "port": conn.get("port") or DEFAULT_PORTS.get(kind, 53),
                "kinds": [c["protocol"]["type"] for c in ns["connections"]],
            }
        )
    return entries


def check_metrics(url):
    try:
        text = subprocess.run(
            ["curl", "-sS", "--max-time", "10", url],
            capture_output=True, text=True, check=True,
        ).stdout
    except Exception as exc:
        warn("router metrics " + url + ": " + str(exc))
        return
    series = re.findall(r'addr="([^"]+)".*?status="([^"]+)"', text)
    if not series:
        warn("router metrics " + url + ": no per-name-server series found")
        return
    errors = {}
    for addr, status in series:
        if status != "success":
            errors[addr] = errors.get(addr, 0) + 1
    if errors:
        warn("router metrics: non-success series for " + ", ".join(sorted(errors)))
    else:
        ok("router metrics: every upstream has only success statuses")


def main():
    global backend
    conf = Path(sys.argv[1]) if len(sys.argv) > 1 else DEFAULT_CONF
    if not conf.is_file():
        fail("config not readable: " + str(conf))
        return 2
    entries = load_entries(conf)
    v6_ok = has_ipv6_egress()

    bin_path = None
    for candidate in (os.environ.get("HICKORY_DNS_BIN"), str(INSTALLED_BIN), str(FALLBACK_BIN)):
        if candidate and Path(candidate).is_file() and os.access(candidate, os.X_OK):
            bin_path = Path(candidate)
            break
    build_info = {}
    stale = None
    if bin_path:
        stamp = bin_path.parent / "BUILD-INFO"
        if stamp.is_file():
            for line in stamp.read_text().splitlines():
                if "=" in line:
                    key, value = line.split("=", 1)
                    build_info[key] = value
        built = build_info.get("built") or time.strftime(
            "%Y-%m-%d %H:%M", time.localtime(bin_path.stat().st_mtime))
        backend = "hickory dns client (" + str(bin_path) + ", commit " \
                  + build_info.get("commit", "?") + ", built " + built + ")"
        source = Path(build_info["source"]) if build_info.get("source") else None
        if source and (source / ".git").exists():
            head = subprocess.run(["git", "-C", str(source), "rev-parse", "--short", "HEAD"],
                                  capture_output=True, text=True)
            if head.returncode == 0 and build_info.get("commit") not in ("", "unknown") \
                    and head.stdout.strip() != build_info["commit"]:
                stale = "probe client is stale: built at " + build_info["commit"] \
                        + ", source HEAD is " + head.stdout.strip() \
                        + " (rerun scripts/build-probe-client.sh)"
    print("config    " + str(conf))
    print("backend   " + backend)
    if stale:
        warn(stale)
    print("upstreams " + str(len(entries)) + (" (no global IPv6 on this box: v6 upstreams are skipped)" if not v6_ok else ""))
    for index, entry in enumerate(entries, 1):
        print("  %d. %-22s %-6s %s" % (index, endpoint(entry), entry["kind"], entry["name"]))
    print()

    pinned = {}
    for entry in entries:
        pinned.setdefault(entry["name"], []).append(entry["ip"])
    for name, ips in pinned.items():
        try:
            advertised = resolve(name)
        except Exception as exc:
            fail(name + ": resolve failed: " + str(exc))
            continue
        if not advertised:
            fail(name + ": resolves to nothing")
            continue
        missing = [ip for ip in ips if ip not in advertised]
        if missing:
            warn(name + ": pinned " + ", ".join(missing) + " no longer advertised (now "
                 + ", ".join(sorted(advertised)) + ")")
        else:
            ok(name + ": all " + str(len(ips)) + " pinned IP(s) still advertised")

    controls = {}
    for entry in entries:
        name = entry["name"]
        if name not in controls or (not is_v6(entry["ip"]) and is_v6(controls[name]["ip"])):
            controls[name] = entry

    for index, entry in enumerate(entries):
        if index:
            time.sleep(3)
        ip, kind = entry["ip"], entry["kind"]
        if is_v6(ip) and not v6_ok:
            continue
        if kind in ("quic", "h3") and not bin_path:
            note(endpoint(entry) + " " + kind + ": no hickory client, not probed")
            continue
        if kind in ("udp", "tcp"):
            continue
        try:
            rcode, answers = attempt(lambda: probe(bin_path, entry, "example.com"))
        except OSError as exc:
            if is_v6(ip) and exc.errno in NO_EGRESS:
                note(endpoint(entry) + ": no IPv6 egress from this box, not probed")
            else:
                fail(endpoint(entry) + " " + kind + ": " + str(exc))
            continue
        except Exception as exc:
            message = str(exc)
            if "UnexpectedEof" in message:
                message += " (EOF after handshake: usually provider-side connection-rate limiting, already retried with backoff)"
            fail(endpoint(entry) + " " + kind + ": " + message)
            continue
        ok(endpoint(entry) + " " + kind + ": rcode=" + rcode + " answers=" + str(answers))

    time.sleep(3)
    for name, entry in controls.items():
        try:
            days = cert_expiry(name, entry["ip"])
        except Exception as exc:
            warn(name + ": certificate check failed: " + str(exc))
            continue
        if days < 14:
            warn(name + ": certificate expires in " + ("%.0f" % days) + " days")
        else:
            ok(name + ": certificate has " + ("%.0f" % days) + " days left")

    time.sleep(3)
    missing_label = "nx-" + "".join(random.choice("abcdefghijklmnopqrstuvwxyz0123456789") for _ in range(8)) + ".com"
    for entry in controls.values():
        if entry["kind"] in ("udp", "tcp") or (entry["kind"] in ("quic", "h3") and not bin_path):
            continue
        if is_v6(entry["ip"]) and not v6_ok:
            continue
        time.sleep(3)
        try:
            rcode, answers = attempt(lambda: probe(bin_path, entry, missing_label))
        except Exception as exc:
            message = str(exc)
            if "UnexpectedEof" in message:
                message += " (connection-rate limiting, already retried with backoff)"
            fail(endpoint(entry) + " NXDOMAIN check: " + message)
            continue
        if rcode == "NXDomain" and not answers:
            ok(endpoint(entry) + ": NXDOMAIN preserved")
        else:
            fail(endpoint(entry) + ": " + missing_label + " -> rcode=" + rcode + " answers="
                 + str(answers) + " (answer rewriting?)")

    metrics_url = os.environ.get("ROUTER_METRICS_URL")
    if metrics_url:
        check_metrics(metrics_url)
    else:
        note("ROUTER_METRICS_URL not set; per-upstream health on the router was not checked")

    print()
    print("summary: %d failure(s), %d warning(s)" % (failures, warnings))
    if failures:
        return 2
    return 1 if warnings else 0


if __name__ == "__main__":
    sys.exit(main())
