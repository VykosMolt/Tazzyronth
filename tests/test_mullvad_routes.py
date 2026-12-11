#!/usr/bin/env python3
"""Offline unit tests for contrib/mullvad/mullvad-routes.py."""

import importlib.util
import ipaddress
import pathlib
import tempfile
import unittest

MOD_PATH = pathlib.Path(__file__).resolve().parent.parent / "contrib" / "mullvad" / "mullvad-routes.py"
spec = importlib.util.spec_from_file_location("mullvad_routes", MOD_PATH)
mr = importlib.util.module_from_spec(spec)
assert spec.loader is not None
spec.loader.exec_module(mr)


def relay(hostname: str, cc: str, city: str, provider: str = "M247", country_name: str = "", city_name: str = "") -> dict:
    socks = hostname.replace("-wg-", "-wg-socks5-") + ".relays.mullvad.net"
    return {
        "hostname": hostname,
        "country_code": cc,
        "country_name": country_name or cc.upper(),
        "city_code": city,
        "city_name": city_name or city.upper(),
        "provider": provider,
        "socks_name": socks,
        "socks_port": 1080,
        "active": True,
    }


class TestMullvadRoutes(unittest.TestCase):
    def test_config_parser_ignores_commented_routes(self):
        cfg = """
        server = "play.example.net"
        # [[route]]
        # id = "at-vie-001"
        # proxy = "socks5://at-vie-wg-socks5-001.relays.mullvad.net:1080"

        [[route]]
        id = "cz-prg-001"
        proxy = "socks5://cz-prg-wg-socks5-001.relays.mullvad.net:1080"
        """
        with tempfile.NamedTemporaryFile("w", suffix=".toml", delete=True) as f:
            f.write(cfg)
            f.flush()
            used = mr.used_socks_from_config(f.name)
        self.assertEqual(used, {"cz-prg-wg-socks5-001.relays.mullvad.net"})

    def test_exclusions_match_country_city_host_and_route_id(self):
        ex = mr.parse_exclusions(["gb,fr", "de-fra", "at-vie-002", "nl-ams-wg-001"])
        self.assertTrue(mr.is_excluded(relay("gb-lon-wg-001", "gb", "lon"), ex))
        self.assertTrue(mr.is_excluded(relay("fr-par-wg-001", "fr", "par"), ex))
        self.assertTrue(mr.is_excluded(relay("de-fra-wg-005", "de", "fra"), ex))
        self.assertFalse(mr.is_excluded(relay("de-ber-wg-001", "de", "ber"), ex))
        self.assertTrue(mr.is_excluded(relay("at-vie-wg-002", "at", "vie"), ex))
        self.assertFalse(mr.is_excluded(relay("at-vie-wg-001", "at", "vie"), ex))
        self.assertTrue(mr.is_excluded(relay("nl-ams-wg-001", "nl", "ams"), ex))

    def test_country_first_and_lowest_ping_ordering(self):
        relays = [
            relay("de-fra-wg-001", "de", "fra", "M247"),
            relay("de-ber-wg-001", "de", "ber", "31173"),
            relay("at-vie-wg-001", "at", "vie", "M247"),
            relay("cz-prg-wg-001", "cz", "prg", "DataPacket"),
            relay("se-sto-wg-001", "se", "sto", "31173"),
        ]
        rtts = {
            ("at", "vie", "m247"): 12.0,
            ("cz", "prg", "datapacket"): 18.0,
            ("de", "fra", "m247"): 25.0,
            ("de", "ber", "31173"): 30.0,
            # se-sto omitted (e.g. exceeded --max-ping)
        }
        ordered = mr.order_candidates(relays, rtts)
        names = [r["hostname"] for r in ordered]
        # Pass 0: one per country in ascending RTT order (at, cz, de), then Pass 1: second de relay
        self.assertEqual(names, ["at-vie-wg-001", "cz-prg-wg-001", "de-fra-wg-001", "de-ber-wg-001"])

    def test_select_requires_ipv6_and_distinct_prefixes(self):
        relays = [
            relay("at-vie-wg-001", "at", "vie", "M247"),
            relay("at-vie-wg-002", "at", "vie", "M247"),  # shares /48 with at-vie-001
            relay("cz-prg-wg-001", "cz", "prg", "M247"),  # no IPv6
            relay("sk-bts-wg-001", "sk", "bts", "DataPacket"),  # shares /48 with host exit
            relay("hu-bud-wg-001", "hu", "bud", "DataPacket"),  # distinct /24 and /48
            relay("de-fra-wg-001", "de", "fra", "31173"),  # same /24 as hu-bud, different /48 -> rejected
            relay("de-ber-wg-001", "de", "ber", "31173"),  # distinct /24 and /48
        ]
        exits = {
            "at-vie-wg-socks5-001.relays.mullvad.net:1080": ("185.10.1.1", "2a03:1b20:1:a::1"),
            "at-vie-wg-socks5-002.relays.mullvad.net:1080": ("185.10.2.1", "2a03:1b20:1:b::2"),  # same /48!
            "cz-prg-wg-socks5-001.relays.mullvad.net:1080": ("185.10.3.1", None),  # IPv4-only -> rejected!
            "sk-bts-wg-socks5-001.relays.mullvad.net:1080": ("185.10.4.1", "2a02:9999:ffff:1::1"),  # host /48!
            "hu-bud-wg-socks5-001.relays.mullvad.net:1080": ("185.10.5.1", "2a03:1b20:2:a::1"),
            "de-fra-wg-socks5-001.relays.mullvad.net:1080": ("185.10.5.99", "2a03:1b20:3:a::1"),  # same /24!
            "de-ber-wg-socks5-001.relays.mullvad.net:1080": ("185.10.6.1", "2a03:1b20:4:a::1"),
        }

        def fake_probe(proxy):
            s4, s6 = exits[proxy]
            v4 = mr.parse_ip(s4, 4) if s4 else None
            v6 = mr.parse_ip(s6, 6) if s6 else None
            return v4, v6, mr.prefix_nets(v4, v6, 24, 48)

        host_taken = {
            ipaddress.ip_network("198.51.100.0/24"),
            ipaddress.ip_network("2a02:9999:ffff::/48"),
        }
        logs = []
        chosen = mr.select_routes(relays, 3, host_taken, 24, 48, False, fake_probe, log=logs.append)
        self.assertEqual([r["hostname"] for r, *_ in chosen], ["at-vie-wg-001", "hu-bud-wg-001", "de-ber-wg-001"])
        self.assertTrue(any("no IPv6 exit" in line for line in logs))

    def test_one_per_country_allows_fallback_within_country_if_first_skipped(self):
        relays = [
            relay("at-vie-wg-001", "at", "vie", "M247"),  # no IPv6
            relay("at-vie-wg-002", "at", "vie", "31173"),  # works -> accepted for AT
            relay("at-vie-wg-003", "at", "vie", "Blix"),  # distinct prefix, but AT already used -> skipped
            relay("cz-prg-wg-001", "cz", "prg", "M247"),  # works -> accepted for CZ
        ]
        exits = {
            "at-vie-wg-socks5-001.relays.mullvad.net:1080": ("185.10.1.1", None),
            "at-vie-wg-socks5-002.relays.mullvad.net:1080": ("185.10.2.1", "2a03:1b20:10::1"),
            "at-vie-wg-socks5-003.relays.mullvad.net:1080": ("185.10.3.1", "2a03:1b20:11::1"),
            "cz-prg-wg-socks5-001.relays.mullvad.net:1080": ("185.10.4.1", "2a03:1b20:12::1"),
        }

        def fake_probe(proxy):
            s4, s6 = exits[proxy]
            v4 = mr.parse_ip(s4, 4) if s4 else None
            v6 = mr.parse_ip(s6, 6) if s6 else None
            return v4, v6, mr.prefix_nets(v4, v6, 24, 48)

        chosen = mr.select_routes(relays, 3, set(), 24, 48, True, fake_probe, log=lambda _: None)
        self.assertEqual([r["hostname"] for r, *_ in chosen], ["at-vie-wg-002", "cz-prg-wg-001"])

    def test_countries_already_in_the_config_come_last_and_count_for_one_per_country(self):
        relays = [
            relay("at-vie-wg-001", "at", "vie", "M247"),
            relay("cz-prg-wg-001", "cz", "prg", "M247"),
            relay("de-fra-wg-001", "de", "fra", "M247"),
        ]
        rtts = {("at", "vie", "m247"): 10.0, ("cz", "prg", "m247"): 20.0, ("de", "fra", "m247"): 30.0}
        ordered = mr.order_candidates(relays, rtts, used_countries={"at"})
        self.assertEqual([r["hostname"] for r in ordered], ["cz-prg-wg-001", "de-fra-wg-001", "at-vie-wg-001"])

        def fake_probe(proxy):
            n = {"at": 1, "cz": 2, "de": 3}[proxy[:2]]
            v4, v6 = mr.parse_ip(f"185.10.{n}.1", 4), mr.parse_ip(f"2a03:1b20:{n}::1", 6)
            return v4, v6, mr.prefix_nets(v4, v6, 24, 48)

        chosen = mr.select_routes(relays, 3, set(), 24, 48, True, fake_probe, log=lambda _: None, used_countries={"at"})
        self.assertEqual([r["hostname"] for r, *_ in chosen], ["cz-prg-wg-001", "de-fra-wg-001"])

    def test_prefix_lengths_come_from_the_config_unless_given(self):
        with tempfile.NamedTemporaryFile("w", suffix=".toml") as f:
            f.write('server = "s"\nunique_egress_v6_prefix = 32\n')
            f.flush()
            ns = mr.parse_args(["--config", f.name, "3"])
            self.assertEqual((ns.v4_prefix, ns.v6_prefix), (24, 32))
            self.assertEqual(mr.parse_args(["--config", f.name, "--v6-prefix", "40", "3"]).v6_prefix, 40)
        ns = mr.parse_args(["3"])
        self.assertEqual((ns.v4_prefix, ns.v6_prefix), (24, 48))

    def test_ipv4_mapped_ipv6_is_rejected_as_ipv6(self):
        self.assertIsNone(mr.parse_ip("::ffff:198.51.100.1", 6))
        self.assertIsNotNone(mr.parse_ip("2a03:1b20:0:f011::a01f", 6))


if __name__ == "__main__":
    unittest.main()
