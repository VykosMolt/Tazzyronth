# Optional Mullvad WireGuard/SOCKS5 Helpers

These scripts are **strictly optional** community helpers for operators who happen to use Mullvad VPN with SOCKS5 relays.

Tazzyronth does **not** require Mullvad (or any VPN). Out of the box, Tazzyronth works with:
- Direct connections (`direct`)
- Any standard `socks5://[user:pass@]host:port` proxy
- Any standard `http://[user:pass@]host:port` proxy
- Optional per-route exit-IP pinning (`expect` / `expect_fallback`)

## Included Helpers
- `mullvad-routes.py`: Generates `[[route]]` blocks pointing at distinct Mullvad SOCKS5 relays across unique IPv4 `/24` and IPv6 `/48` prefixes.
- `mullvad-preflight.sh`: Optional `preflight` script that checks Mullvad tunnel connectivity before connecting workers.
- `wait-boot.sh`: Optional systemd `ExecStartPre` helper for waiting on Mullvad early during boot.
