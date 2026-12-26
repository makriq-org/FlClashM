# byedpi Android assets

`ciadpi` is built from `hufrea/byedpi`.

The built-in strategy list lives only in
`core_rs/crates/flclashm-compiler/data/byebyeedpi-strategies.list`, and the built-in test-url
domain presets live in `core_rs/crates/flclashm-compiler/data/byebyeedpi-sites/*.sites`; both are
embedded in Rust. Flutter does not bundle or download another copy.

The strategy list and site presets were copied from `romanvht/ByeByeDPI` under
GPL-3.0, from `app/src/main/assets/proxytest_strategies.list` and
`app/src/main/assets/proxytest_{youtube,googlevideo,discord,social,telegram,cloudflare,general}.sites`.

Strategy source commit: `e0061427e7d1fea14b4178c908c5f8c2d60d8b3f`

Renovate tracks the source repository's `master` branch through this commit.
Its PR updates the reference only: before merging, copy the strategy file and
updated `proxytest_*.sites` files from that exact commit into
`core_rs/crates/flclashm-compiler/data/byebyeedpi-strategies.list` and
`core_rs/crates/flclashm-compiler/data/byebyeedpi-sites/` (stripping the `proxytest_` prefix from
each `.sites` filename) and run `nix develop -c make go-check rust-check`
from the repository root. Keep the source reference and embedded lists together in the same
update; do not restore a Flutter asset copy.

The Android build applies both `tool/patches/byedpi-android-ifaddrs.patch` and
`tool/patches/byedpi-socks-auth.patch` before compilation and links libdl. The
SOCKS5 listener can require RFC 1929 username/password authentication from a
private credentials file. The authenticated UDP relay uses
a per-session token to verify each packet. The client receives
the token over the authenticated SOCKS5 connection.
On API 21–23, interface-name lookup fails explicitly;
literal IP addresses keep working. On API 24+, getifaddrs/freeifaddrs are resolved
from libc at runtime. Neither symbol is a load-time requirement. The patches and
resulting ABI hashes participate in the asset cache stamp. Updating or reverting
the source pin requires reviewing the patches and
`core_rs/crates/flclashm-compiler/data/cli_schema.json` together.

Run `bash tool/check_byedpi.sh` in the development shell to compare the policy
with the pinned upstream option table and launch all bundled and fallback
strategies, verifying their local SOCKS handshake. This checks CLI compatibility,
not circumvention effectiveness on a particular provider. Android ABI builds and
real-device network checks remain required before release.
