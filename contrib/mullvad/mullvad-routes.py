#!/usr/bin/env python3
"""Generate [[route]] blocks for Tazzyronth across distinct Mullvad SOCKS5 relays.

Needs a live Mullvad connection (the SOCKS5 relays only answer inside the tunnel).
Every candidate is verified live and kept only if:
  1. Both IPv4 and IPv6 exits respond with valid addresses.
  2. Its IPv4 /<v4-prefix> and IPv6 /<v6-prefix> (by default the lengths the daemon
     enforces: those in --config, else /24 and /48) are unused by the host's own
     Mullvad exit, any route already in --config, and every previously selected route.
  3. Its TCP connect RTT inside the tunnel is within --max-ping (default 120 ms).

Candidates are spread across distinct countries first (lowest-ping countries first),
then distinct providers/cities within a country if more routes are needed than
available countries.

Examples:
    contrib/mullvad/mullvad-routes.py --config ~/.local/share/tazzyronth/config.toml 30 >> ~/.local/share/tazzyronth/config.toml
    contrib/mullvad/mullvad-routes.py --v6-prefix 48 --max-ping 80 --one-per-country 20
    contrib/mullvad/mullvad-routes.py --exclude ru,by --exclude de-fra-wg-001 10 at cz sk de nl
"""

from __future__ import annotations

import argparse
from concurrent.futures import ThreadPoolExecutor
import ipaddress
import json
import re
import socket
import subprocess
import sys
import time
import tomllib
import urllib.request

RELAYS_URL = "https://api.mullvad.net/www/relays/wireguard/"
SOCKS_HOST_RE = re.compile(r"^[a-z0-9.-]+$")


def parse_args(argv: list[str]) -> argparse.Namespace:
    p = argparse.ArgumentParser(
        description="Generate Tazzyronth [[route]] blocks on distinct Mullvad IPv4/IPv6 prefixes.",
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    p.add_argument("--config", metavar="PATH", help="Existing Tazzyronth config.toml whose routes count as already taken.")
    p.add_argument("--v6-prefix", type=int, help="IPv6 prefix length that must be unique across routes (default: the --config file's unique_egress_v6_prefix, else 48).")
    p.add_argument("--v4-prefix", type=int, help="IPv4 prefix length that must be unique across routes (default: the --config file's unique_egress_v4_prefix, else 24).")
    p.add_argument("--max-ping", type=float, default=120.0, help="Max TCP connect RTT in ms to the SOCKS5 relay; 0 disables (default: 120).")
    p.add_argument("--no-ping", action="store_true", help="Skip RTT measurement and latency sorting.")
    p.add_argument("--one-per-country", action="store_true", help="Keep at most one route per country.")
    p.add_argument(
        "--exclude",
        action="append",
        default=[],
        metavar="ITEM",
        help="Skip countries (de), cities (de-fra), hostnames (de-fra-wg-001), or route ids (de-fra-001). Repeatable or comma-separated.",
    )
    p.add_argument(
        "--include-host",
        action="store_true",
        help="Do not exclude the host's own current Mullvad exit prefixes (default excludes them so manual takeover does not overlap).",
    )
    p.add_argument("--timeout", type=float, default=8.0, help="Per-check curl timeout in seconds (default: 8).")
    p.add_argument("count", type=int, help="Number of routes to generate.")
    p.add_argument("countries", nargs="*", help="Optional two-letter country codes (e.g. at cz sk de nl). Omit for any country.")
    ns = p.parse_args(argv)
    # The daemon enforces its own prefix lengths: use the same ones unless told otherwise.
    held = {}
    if ns.config:
        with open(ns.config, "rb") as f:
            held = tomllib.load(f)
    for name, key, fallback in (("v4_prefix", "unique_egress_v4_prefix", 24), ("v6_prefix", "unique_egress_v6_prefix", 48)):
        given, daemon = getattr(ns, name), held.get(key, fallback)
        if given is None:
            setattr(ns, name, daemon)
        elif ns.config and given > daemon:
            print(f"warning: --{name.replace('_', '-')} {given} is narrower than the /{daemon} the daemon enforces with {ns.config}; it may refuse some of these routes", file=sys.stderr)
    if ns.count < 1:
        p.error("count must be at least 1")
    if not (1 <= ns.v4_prefix <= 32):
        p.error("--v4-prefix must be between 1 and 32")
    if not (1 <= ns.v6_prefix <= 128):
        p.error("--v6-prefix must be between 1 and 128")
    if ns.max_ping < 0:
        p.error("--max-ping must be >= 0")
    if ns.timeout <= 0:
        p.error("--timeout must be > 0")
    return ns


def parse_exclusions(items: list[str]) -> set[str]:
    out: set[str] = set()
    for raw in items:
        for part in raw.split(","):
            tok = part.strip().lower()
            if tok:
                out.add(tok)
    return out


def is_excluded(relay: dict, exclusions: set[str]) -> bool:
    if not exclusions:
        return False
    cc = (relay.get("country_code") or "").lower()
    city = (relay.get("city_code") or "").lower()
    host = (relay.get("hostname") or "").lower()
    route_id = host.replace("-wg-", "-")
    socks = (relay.get("socks_name") or "").lower()
    return (
        cc in exclusions
        or f"{cc}-{city}" in exclusions
        or host in exclusions
        or route_id in exclusions
        or socks in exclusions
    )


def used_socks_from_config(path: str) -> set[str]:
    """Read active [[route]] SOCKS5 hostnames from TOML (ignores comments)."""
    with open(path, "rb") as f:
        data = tomllib.load(f)
    used: set[str] = set()
    for route in data.get("route", []):
        proxy = route.get("proxy") or ""
        if proxy.startswith("socks5://"):
            host = proxy[len("socks5://") :].rsplit(":", 1)[0].strip().lower()
            if host:
                used.add(host)
    return used


def parse_ip(raw: str, family: int) -> ipaddress.IPv4Address | ipaddress.IPv6Address | None:
    try:
        addr = ipaddress.ip_address(raw.strip())
    except ValueError:
        return None
    if family == 4 and isinstance(addr, ipaddress.IPv4Address):
        return addr
    if family == 6 and isinstance(addr, ipaddress.IPv6Address) and addr.ipv4_mapped is None:
        return addr
    return None


def prefix_nets(
    v4: ipaddress.IPv4Address | None,
    v6: ipaddress.IPv6Address | None,
    v4_prefix: int,
    v6_prefix: int,
) -> set[ipaddress.IPv4Network | ipaddress.IPv6Network]:
    nets: set[ipaddress.IPv4Network | ipaddress.IPv6Network] = set()
    if v4 is not None:
        nets.add(ipaddress.ip_network(f"{v4}/{v4_prefix}", strict=False))
    if v6 is not None:
        nets.add(ipaddress.ip_network(f"{v6}/{v6_prefix}", strict=False))
    return nets


def curl_exit(family: int, proxy: str | None, timeout_s: float) -> ipaddress.IPv4Address | ipaddress.IPv6Address | None:
    cmd = ["curl", "-fsS", "--max-time", str(int(max(1, round(timeout_s))))]
    if proxy:
        cmd += ["--proxy", f"socks5h://{proxy}"]
    cmd.append(f"https://ipv{family}.am.i.mullvad.net/ip")
    try:
        res = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout_s + 3)
    except (OSError, subprocess.TimeoutExpired):
        return None
    if res.returncode != 0:
        return None
    return parse_ip(res.stdout, family)


def probe_exits(
    proxy: str | None,
    v4_prefix: int,
    v6_prefix: int,
    timeout_s: float,
) -> tuple[
    ipaddress.IPv4Address | None,
    ipaddress.IPv6Address | None,
    set[ipaddress.IPv4Network | ipaddress.IPv6Network],
]:
    with ThreadPoolExecutor(max_workers=2) as pool:
        f4 = pool.submit(curl_exit, 4, proxy, timeout_s)
        f6 = pool.submit(curl_exit, 6, proxy, timeout_s)
        v4, v6 = f4.result(), f6.result()
    return v4, v6, prefix_nets(v4, v6, v4_prefix, v6_prefix)


def build_check_cmd(proxy: str, timeout_s: float) -> list[str]:
    t = int(max(1, round(timeout_s)))
    ask4 = f"curl -fsS --max-time {t} --proxy socks5h://{proxy} https://ipv4.am.i.mullvad.net/ip"
    ask6 = f"curl -fsS --max-time {t} --proxy socks5h://{proxy} https://ipv6.am.i.mullvad.net/ip"
    return ["sh", "-c", f'a=$({ask4}) && b=$({ask6}) && [ -n "$a" ] && [ -n "$b" ] && echo "$a $b"']


def measure_rtt_ms(socks_name: str, socks_port: int, timeout_s: float = 2.5) -> float | None:
    try:
        infos = socket.getaddrinfo(socks_name, socks_port, type=socket.SOCK_STREAM)
    except OSError:
        return None
    if not infos:
        return None
    af, socktype, proto, _, sa = infos[0]
    best: float | None = None
    for _ in range(2):
        sock = socket.socket(af, socktype, proto)
        sock.settimeout(timeout_s)
        try:
            t0 = time.monotonic()
            sock.connect(sa)
            ms = (time.monotonic() - t0) * 1000.0
            best = ms if best is None else min(best, ms)
        except OSError:
            return best
        finally:
            sock.close()
    return best


def group_key(relay: dict) -> tuple[str, str, str]:
    return (
        (relay.get("country_code") or "").lower(),
        (relay.get("city_code") or "").lower(),
        (relay.get("provider") or "").lower(),
    )


def order_candidates(
    relays: list[dict],
    group_rtts: dict[tuple[str, str, str], float] | None,
    country_order: list[str] | None = None,
    used_countries: set[str] | None = None,
) -> list[dict]:
    """Order relays country-first, interleaving distinct providers/cities per country.

    When `group_rtts` is given, countries and their (city, provider) groups are ordered
    by lowest RTT first, while spreading across different providers before repeating one.
    """
    groups: dict[tuple[str, str, str], list[dict]] = {}
    for r in sorted(relays, key=lambda x: x["hostname"]):
        k = group_key(r)
        if group_rtts is not None and k not in group_rtts:
            continue
        groups.setdefault(k, []).append(r)

    by_country: dict[str, list[tuple[tuple[str, str, str], list[dict]]]] = {}
    for k, members in groups.items():
        by_country.setdefault(k[0], []).append((k, members))

    # Within each country, order groups by RTT (or city/provider), putting distinct
    # providers ahead of repeating a provider in another city.
    country_queues: dict[str, list[dict]] = {}
    for cc, entries in by_country.items():
        if group_rtts is not None:
            entries.sort(key=lambda item: (group_rtts[item[0]], item[0][1], item[0][2]))
        else:
            entries.sort(key=lambda item: (item[0][1], item[0][2]))

        by_provider: dict[str, list[list[dict]]] = {}
        provider_order: list[str] = []
        for k, members in entries:
            prov = k[2]
            if prov not in by_provider:
                by_provider[prov] = []
                provider_order.append(prov)
            by_provider[prov].append(members)

        # Interleave distinct providers first, then distinct cities under each provider,
        # picking one representative per group before trying backup relays in the same group.
        interleaved_groups: list[list[dict]] = []
        max_cities = max((len(v) for v in by_provider.values()), default=0)
        for rank in range(max_cities):
            for prov in provider_order:
                if rank < len(by_provider[prov]):
                    interleaved_groups.append(by_provider[prov][rank])

        queue: list[dict] = []
        max_members = max((len(g) for g in interleaved_groups), default=0)
        for member_idx in range(max_members):
            for g in interleaved_groups:
                if member_idx < len(g):
                    queue.append(g[member_idx])
        country_queues[cc] = queue

    # Countries the config already has a route in come after all the others.
    later = used_countries or set()
    if group_rtts is not None:
        sorted_countries = sorted(
            country_queues,
            key=lambda cc: (cc in later, min(group_rtts[k] for k, _ in by_country[cc]), cc),
        )
    elif country_order:
        rank_map = {cc: i for i, cc in enumerate(country_order)}
        sorted_countries = sorted(country_queues, key=lambda cc: (cc in later, rank_map.get(cc, len(rank_map)), cc))
    else:
        sorted_countries = sorted(country_queues, key=lambda cc: (cc in later, cc))

    # Country-first round-robin: pass 0 takes 1 relay from every country before pass 1 takes a 2nd.
    ordered: list[dict] = []
    max_per_country = max((len(q) for q in country_queues.values()), default=0)
    for idx in range(max_per_country):
        for cc in sorted_countries:
            q = country_queues[cc]
            if idx < len(q):
                ordered.append(q[idx])
    return ordered


def measure_all_groups(relays: list[dict], max_ping: float) -> dict[tuple[str, str, str], float]:
    groups: dict[tuple[str, str, str], list[dict]] = {}
    for r in sorted(relays, key=lambda x: x["hostname"]):
        groups.setdefault(group_key(r), []).append(r)

    timeout_s = max(0.5, min(3.0, (max_ping / 1000.0) * 1.5)) if max_ping > 0 else 2.5

    def probe_group(item: tuple[tuple[str, str, str], list[dict]]) -> tuple[tuple[str, str, str], float | None]:
        k, members = item
        for r in members[:2]:
            ms = measure_rtt_ms(r["socks_name"], int(r["socks_port"]), timeout_s=timeout_s)
            if ms is not None:
                return k, ms
        return k, None

    rtts: dict[tuple[str, str, str], float] = {}
    with ThreadPoolExecutor(max_workers=32) as pool:
        for k, ms in pool.map(probe_group, groups.items()):
            if ms is None:
                continue
            if max_ping > 0 and ms > max_ping:
                continue
            rtts[k] = ms
    return rtts


def select_routes(
    candidates: list[dict],
    want: int,
    taken: set[ipaddress.IPv4Network | ipaddress.IPv6Network],
    v4_prefix: int,
    v6_prefix: int,
    one_per_country: bool,
    probe_fn,
    group_rtts: dict[tuple[str, str, str], float] | None = None,
    log=None,
    used_countries: set[str] | None = None,
) -> list[tuple[dict, str, ipaddress.IPv4Address, ipaddress.IPv6Address, float | None]]:
    """Probe candidates in order and return up to `want` routes with unique IPv4/IPv6 prefixes."""
    if log is None:
        log = lambda msg: print(msg, file=sys.stderr)
    taken = set(taken)
    used_countries = set(used_countries or ())
    chosen: list[tuple[dict, str, ipaddress.IPv4Address, ipaddress.IPv6Address, float | None]] = []

    for r in candidates:
        if len(chosen) == want:
            break
        cc = (r.get("country_code") or "").lower()
        if one_per_country and cc in used_countries:
            continue
        proxy = f'{r["socks_name"]}:{int(r["socks_port"])}'
        v4, v6, nets = probe_fn(proxy)
        if v4 is None and v6 is None:
            log(f'{r["hostname"]}: no answer, skipped')
            continue
        if v4 is None:
            log(f'{r["hostname"]}: no IPv4 exit, skipped')
            continue
        if v6 is None:
            log(f'{r["hostname"]}: no IPv6 exit, skipped')
            continue
        overlap = nets & taken
        if overlap:
            shared = ", ".join(str(n) for n in sorted(overlap, key=str))
            log(f'{r["hostname"]}: shares {shared}, skipped')
            continue
        taken |= nets
        used_countries.add(cc)
        rtt = group_rtts.get(group_key(r)) if group_rtts is not None else None
        chosen.append((r, proxy, v4, v6, rtt))
        v4_net = ipaddress.ip_network(f"{v4}/{v4_prefix}", strict=False)
        v6_net = ipaddress.ip_network(f"{v6}/{v6_prefix}", strict=False)
        v6_32 = ipaddress.ip_network(f"{v6}/32", strict=False)
        prov = r.get("provider") or "unknown"
        rtt_text = f"; {rtt:.0f}ms" if rtt is not None else ""
        log(f'{r["hostname"]}: ok ({r.get("city_name", "")}, {r.get("country_name", "")}; {prov}{rtt_text}; {v4_net}, {v6_net} [/32: {v6_32}])')
    return chosen


def main(argv: list[str] | None = None) -> None:
    ns = parse_args(sys.argv[1:] if argv is None else argv)
    exclusions = parse_exclusions(ns.exclude)
    used = used_socks_from_config(ns.config) if ns.config else set()
    country_order = [c.lower() for c in ns.countries]
    country_set = set(country_order)

    with urllib.request.urlopen(RELAYS_URL, timeout=20) as resp:
        raw_relays = json.load(resp)

    all_relays = [
        r
        for r in raw_relays
        if r.get("active") and SOCKS_HOST_RE.fullmatch(r.get("socks_name") or "")
    ]

    taken: set[ipaddress.IPv4Network | ipaddress.IPv6Network] = set()

    if not ns.include_host:
        hv4, hv6, hnets = probe_exits(None, ns.v4_prefix, ns.v6_prefix, ns.timeout)
        if hnets:
            taken |= hnets
            print(f'host exit excluded: {", ".join(str(n) for n in sorted(hnets, key=str))}', file=sys.stderr)
        else:
            print("warning: could not detect host Mullvad exit to exclude it", file=sys.stderr)

    existing_relays = [r for r in all_relays if r["socks_name"].lower() in used]
    if existing_relays:
        with ThreadPoolExecutor(max_workers=min(16, len(existing_relays))) as pool:
            futs = [
                (r, pool.submit(probe_exits, f'{r["socks_name"]}:{int(r["socks_port"])}', ns.v4_prefix, ns.v6_prefix, ns.timeout))
                for r in existing_relays
            ]
            for r, fut in futs:
                _, _, nets = fut.result()
                if nets:
                    taken |= nets
                else:
                    print(f'warning: existing config route {r["hostname"]} did not answer', file=sys.stderr)

    pool_relays = [
        r
        for r in all_relays
        if r["socks_name"].lower() not in used
        and (not country_set or (r.get("country_code") or "").lower() in country_set)
        and not is_excluded(r, exclusions)
    ]

    group_rtts: dict[tuple[str, str, str], float] | None = None
    if not ns.no_ping:
        cap = f"<= {ns.max_ping:.0f}ms" if ns.max_ping > 0 else "any ping"
        print(f"probing RTT across {len({group_key(r) for r in pool_relays})} city/provider groups ({cap})...", file=sys.stderr)
        group_rtts = measure_all_groups(pool_relays, ns.max_ping)
        print(f"{len(group_rtts)} groups reachable within ping limit", file=sys.stderr)

    # Relay names start with their country code: the countries the config's routes are in.
    used_countries = {name.split("-")[0] for name in used}
    candidates = order_candidates(pool_relays, group_rtts, country_order=country_order or None, used_countries=used_countries)
    chosen = select_routes(
        candidates,
        ns.count,
        taken,
        ns.v4_prefix,
        ns.v6_prefix,
        ns.one_per_country,
        probe_fn=lambda proxy: probe_exits(proxy, ns.v4_prefix, ns.v6_prefix, ns.timeout),
        group_rtts=group_rtts,
        used_countries=used_countries,
    )

    for r, proxy, _, _, rtt in chosen:
        name = r["hostname"].replace("-wg-", "-")
        check = build_check_cmd(proxy, ns.timeout)
        prov = r.get("provider") or "unknown"
        rtt_note = f", {rtt:.0f}ms" if rtt is not None else ""
        print(f'\n# {r.get("city_name", "")}, {r.get("country_name", "")} ({prov}{rtt_note})')
        print(f'[[route]]\nid = "{name}"\nproxy = "socks5://{proxy}"\ncheck_cmd = {json.dumps(check)}')

    if len(chosen) < ns.count:
        sys.exit(
            f"only {len(chosen)} of {ns.count} routes found with distinct IPv4 /{ns.v4_prefix} and IPv6 /{ns.v6_prefix} prefixes; "
            f"widen --max-ping, relax --v6-prefix, drop --one-per-country, add countries, or check the Mullvad connection"
        )


if __name__ == "__main__":
    main()
