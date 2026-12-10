# 🧩 Profile setup

[← README](../README.md) · [Русский](../../ru/docs/profiles.md) · **English** · [中文](../../zh/docs/profiles.md) · [فارسی](../../fa/docs/profiles.md)

Import a subscription into the app to use an existing configuration. This reference is for editing YAML or preparing a subscription for others.

[Nodes](#nodes) · [Lifecycle](#lifecycle) · [Apps](#apps) · [Subscription headers](#headers)

## Profile builder and editor

Create a profile in the app from nodes, groups and rules without a source YAML file. Shared resources and scripts are available in configuration; local rule lists can be imported, previewed and edited. MRS supports a text preview while preserving its original bytes.

Imported profiles support YAML editing, overrides and a preview of the resulting configuration. Script previews do not change the running connection. The background service saves changes, so closing the interface does not interrupt the connection or subscription updates.

Save a backup before upgrading. After saving new profiles or resources, older app versions may be unable to open the updated storage. Downgrading requires a backup made by the older version; it will not include later changes.

## 🚀 Minimal profile

```yaml
proxies:
  - name: dpi-auto
    type: byedpi
proxy-groups:
  - name: main
    type: select
    proxies: [dpi-auto, DIRECT]
rules:
  - MATCH,main
```

Built-in nodes belong in `proxies` and work with ordinary mihomo groups and rules. The app assigns local addresses, ports and files. Remote `server` and `port` for NaiveProxy and qWDTT belong in the profile.

<a id="nodes"></a>

## 🔌 Built-in nodes

ByeDPI and qWDTT support UDP; it is enabled by default and can be disabled with `udp: false`. NaiveProxy, OlcRTC, StormDNS and Soar do not support UDP.

### NaiveProxy

```yaml
proxies:
  - name: "naive"
    type: naiveproxy
    server: example.com
    port: 443
    username: user
    password: pass
```

Required: `name`, `type`, `server`, `port`, `username`, `password`. `transport`: `https` by default, or `quic`. Optional: `insecure-concurrency` (1–4, default `1`), `post-quantum` (default `true`), `headers`, `host-resolver-rules`. `udp`, legacy `proxy`, local `listen`, diagnostic files, chains and unknown fields are rejected.

### ByeDPI

```yaml
proxies:
  - name: "dpi-auto"
    type: byedpi
    strategies:
      - builtin:byebyeedpi
      - "--disorder 1"
      - "https://example.org/byedpi-strategies.txt"
```

Automatic strategy selection is enabled by default and caches results per physical network (up to 16 networks, without SSID access). The node starts immediately with the cached or fallback strategy while selection continues in the background. To pin a single strategy without auto-selection, set `strategy` (cannot be combined with `strategies`, `test-urls`, `sni`, or `test-dns`):

```yaml
proxies:
  - name: "dpi-fixed"
    type: byedpi
    strategy: "--disorder 1 --auto=torst --tlsrec 1+s"
```

HTTPS lists contain one strategy per line; empty lines and lines starting with `#` are ignored. `{sni}` substitution is supported in `strategies` (forbidden in manual `strategy` — specify the hostname directly). Download limits match the resolver lists below.

<details>
<summary>ByeDPI parameters</summary>

| Parameter | Default | Description |
|-----------|---------|-------------|
| `udp` | `true` | Forward UDP traffic through ByeDPI |
| `strategy` | — | Fixed `ciadpi` CLI arguments (disables auto-selection) |
| `strategies` | `[builtin:byebyeedpi]` | Built-ins, inline strategies, and public HTTPS lists in one order |
| `test-urls` | `[builtin:youtube, builtin:googlevideo]` | Built-in site presets (`youtube`, `googlevideo`, `discord`, `social`, `telegram`, `cloudflare`, `general`) and public HTTP(S) addresses for strategy selection |
| `sni` | `google.com` | Hostname to substitute for `{sni}` |
| `test-dns` | `auto` | One or more DoH resolvers, `auto` (profile `dns:` DoH → Quad9/Cloudflare/Google → `system`), or `system` |

</details>

<a id="olcrtc"></a>

### OlcRTC

```yaml
proxies:
  - name: "rtc"
    type: olcrtc
    provider: jitsi
    room: "https://meet.example.org/room"
    encryption-key: "<64-hex-key>"
proxy-groups:
  - name: "main"
    type: fallback
    url: "https://example.org/generate_204"
    proxies: ["DIRECT", "rtc"]
```

CNC client mode only. Replace `<64-hex-key>` with the server key: exactly 64 hexadecimal characters. `dns-server` defaults to `system` (uses the first DNS server of Android’s physical network: `host:53` for IPv4, `[IPv6]:53` for IPv6; changes restart active dependent nodes). When `transport` is omitted, it is selected automatically from `provider` (and must match the server). Client and server must support OLC2 and OLVC 5.

The bundled runtime is the [Ghostlane fork](https://github.com/ghostlane-project/olcrtc). Supported providers:

| `provider` | `transport` (default) | `room` | Additional requirements |
|---|---|---|---|
| `jitsi` | any (`datachannel`) | Room URL or ID | — |
| `telemost` | any (`datachannel`) | Room URL | — |
| `wbstream` | any (`datachannel`) | Room URL | — |
| `vkcalls` | `vp8channel` or `videochannel` (`vp8channel`) | `https://vk.ru/call/join/<id>` | VK call join link; `provider-token` is forbidden |
| `mtslink` | `vp8channel` only | `https://my.mts-link.ru/j/<owner>/<event>` | Permanent MTS Link meeting |
| `salutejazz` | `datachannel` only | `<code>:<password>` | SaluteJazz room code and password |
| `max` | `datachannel` only | `https://max.ru/joincall/<hash>` | Required `provider-token`: MAX calls session key or calls token |
| `dion` | `vp8channel` only | `https://dion.vc/event/<slug>` | DION event link, `dion://<slug>`, or `<slug>` (guest access required) |
| `ktalk` | `datachannel` only | `https://<space>.ktalk.ru/<room>` | Kontur Talk room link (guest access) |

The token is passed only to the OlcRTC process in its private config; do not publish profiles containing it.
Unsupported provider/transport combinations are rejected before the process starts.

<details>
<summary>OlcRTC fields and transport</summary>

| Parameter | Default | Description |
|-----------|---------|-------------|
| `provider` | required | `jitsi`, `telemost`, `wbstream`, `salutejazz`, `vkcalls`, `mtslink`, `max`, `dion`, `ktalk` |
| `room` | required | Room URL or ID |
| `encryption-key` | required | 256-bit encryption key — **exactly 64 hex characters** |
| `provider-token` | — | Call service auth token (required for `max`, forbidden for `vkcalls`) |
| `room-channel` | — | Optional channel name inside the room |
| `transport` | depends on `provider` | `datachannel`, `vp8channel`, `seichannel`, `videochannel` |
| `dns-server` | `system` | `system`, `IP` (port 53 by default), or `IP:port` |
| `always-on` | `false` | Set `true` to disable automatic sleep and keep the node running continuously |
| `transport-options` | — | Video/SEI transport options; forbidden for `datachannel` |

`vp8channel`: `fps` (30), `batch-size` (64). `seichannel`: `fps` (30), `batch-size` (64), `fragment-size` (900, 1–60000), `ack-timeout` (`2s`). `videochannel`: `codec` (`qrcode`/`tile`), `width`, `height`, `fps`, `fragment-size` (1–2953 for `qrcode`), `qr-recovery`, `tile-module`, `tile-rs` (defaults: `qrcode`, 1920×1080, `qr-recovery: low`; `tile` uses 1080×1080).

```yaml
proxies:
- name: rtc
  type: olcrtc
  provider: jitsi
  room: https://meet.example.org/room
  encryption-key: "<64-hex-key>"
  transport: seichannel
  dns-server: 1.1.1.1:53
  transport-options:
    fps: 30
    batch-size: 64
    fragment-size: 900
    ack-timeout: 2s
proxy-groups:
- name: main
  type: fallback
  url: https://example.org/generate_204
  proxies:
  - DIRECT
  - rtc
```

</details>

### StormDNS

```yaml
proxies:
  - name: "storm"
    type: stormdns
    domains: ["v.example.com"]
    encryption: chacha20
    encryption-key: "<key>"
proxy-groups:
  - name: "main"
    type: fallback
    url: "https://example.org/generate_204"
    proxies: ["DIRECT", "storm"]
```

`domains`, `encryption`, `encryption-key` are required, have no defaults and must match the server. `none` and `xor` do not hide content from the resolver operator. The first startup scans resolvers and can take up to two minutes.

<details>
<summary>StormDNS parameters, resolvers and presets</summary>

| Parameter | Default | Description |
|-----------|---------|-------------|
| `domains` | required | Domains delegated to the StormDNS server |
| `encryption` | required | `none`, `xor`, `chacha20`, `aes-128-gcm`, `aes-192-gcm`, `aes-256-gcm` |
| `encryption-key` | required | Shared key; must match the server (required by StormDNS even with `encryption: none`) |
| `resolvers` | `["system"]` | Resolvers: `system`, `builtin:global`, `builtin:ru`, `builtin:ir`, `builtin:cn`, IP, `IP:port`, CIDR (up to 65536 addresses), or public `https://` list |
| `preset` | `messenger` | Duplication and compression preset: `messenger` (`lz4`), `balanced` (`lz4`), `bulk` (`zstd`) |
| `startup-mode` | `cached` | `cached` (from cache), `verified` (from cache with MTU re-check), `scan` (full scan) |
| `always-on` | `false` | Set `true` to disable automatic sleep and keep the node running continuously |

`resolvers` expand in order; duplicates are removed by IP keeping the first port. At most 32 public HTTPS lists per profile (without credentials/fragment or local download-server addresses; limits: 1 MiB, 15s, no redirects, refreshed every `24h`, stale cache used on failure).

The cache depends on resolvers, `domains`, encryption, and StormDNS version, and is retained for up to 30 days. System DNS changes restart active dependent nodes. `udp`, local DNS/SOCKS, resolver files, and log paths are forbidden.

</details>

### qWDTT

```yaml
proxies:
  - name: "VK TURN"
    type: qwdtt
    server: vpn.example.com
    port: 56003
    password: "password"
proxy-groups:
  - name: "main"
    type: fallback
    url: "https://www.gstatic.com/generate_204"
    proxies: ["DIRECT", "VK TURN"]
```

| Parameter | Default | Allowed values |
|-----------|---------|----------------|
| `server`, `port` | required | IP or domain; port 1…65535 |
| `password` | required | non-empty connection password without `\|` or edge spaces |
| `tunnel` | `wireguard` | `wireguard` (DTLS), `wireguard-direct` (no DTLS), `raw-ip` |
| `workers` | `9` | 9, 18, …, 54: every 9 workers is a separate VK Teams guest and call |
| `obfs` | `audio` | `audio`, `video`, `unified` (voice and video in separate streams) |
| `udp` | `true` | TCP and UDP work in every tunnel mode |
| `turn-transport` | `udp` | `udp`, `tcp` |
| `turn-servers` | VK addresses | list of `host` or `host:port` |
| `turn-port` | VK port | 1…65535 |
| `dns-server` | `system` | `system`, `IP` (port 53 by default), or `IP:port` — the qWDTT resolver itself |
| `always-on` | `false` | Set `true` to disable automatic sleep and keep the node running continuously |

`port` is the port of the server listener that serves the chosen `tunnel`: `wdtt-server` opens separate sockets (`-listen` for `wireguard`, `-listen-direct` for `wireguard-direct`, `-listen-raw` for `raw-ip`). If the port does not match the mode, the server never answers the configuration request and the node stays disconnected.

TURN port priority: the port in `turn-servers`, then `turn-port`, then the port returned by VK.

`dns-server` sets the resolver qWDTT uses to find VK and the server address **before** the tunnel comes up. `system` means the physical network DNS: public resolvers are often blocked on mobile networks, so the carrier DNS becomes primary and Yandex stays as the fallback. An explicit `IP` or `IP:port` replaces it entirely. The profile never configures the DNS inside the tunnel — the server always supplies it.

Call links and VK sign-in are not required: qWDTT registers a VK Teams guest itself and creates the call, and TURN credentials come from the VK response. Captcha is solved natively only, with no WebView and no user interaction; if automatic connection fails, the node becomes unavailable. FlClashM keeps the VK Teams credentials cache (`teams-cache`) next to the node configuration so a process restart does not register new guests. Local ports and SOCKS5 service credentials are owned by FlClashM, not by the profile.

### Soar

```yaml
proxies:
  - name: "soar"
    type: soar
    zone: "t.example.com"
    pubkey: "<base64-ed25519-pubkey>"
    resolvers: ["system", "builtin:global"]
proxy-groups:
  - name: "main"
    type: fallback
    url: "https://example.org/generate_204"
    proxies: ["DIRECT", "soar"]
```

`zone` and `pubkey` are required and must match `soar-server` (`soar-server pubkey <key-file>` prints the base64 public key). Soar is currently pre-release: `soar-server` must be wire-compatible with the Soar version bundled in FlClashM. By default, `soar-server` only dials outbound ports `80` and `443` (`-allow-ports`).

| Parameter | Default | Description |
|-----------|---------|-------------|
| `zone` | required | Domain delegated to `soar-server` (up to 45 characters) |
| `pubkey` | required | 32-byte Ed25519 server public key in base64 |
| `resolvers` | `["system"]` | `system`, `builtin:global`, `builtin:ru`, `builtin:ir`, `builtin:cn`, IP, `IP:port`, CIDR, or public `https://` list |
| `tcp` | `auto` | DNS over TCP/53: `auto`, `on`, `only` (TCP/53 only), `off` |
| `always-on` | `false` | Set `true` to disable automatic sleep and keep the node running continuously |

When `resolvers` contains at most 16 explicit addresses and no `builtin:*` lists, Soar uses only those resolvers directly. Any `builtin:*` entry or pool larger than 16 addresses automatically enables batched candidate discovery (16 at a time) with a local cache keyed by the resolver set; while fewer than 16 resolvers are verified healthy, Soar may also probe its built-in public DNS list concurrently while responses from configured addresses are still pending. Network changes restart nodes that depend on system DNS or use discovery. `udp`, manual `discover*`, local ports, SOCKS5 credentials, cache paths, and log paths are forbidden.

<a id="lifecycle"></a>

## 😴 Automatic node startup and sleep

By default, no lifecycle settings are needed in YAML — FlClashM manages built-in nodes automatically from mihomo’s live routing graph (any heavy node can opt out with `always-on: true`):

- **Light nodes (`naiveproxy`, `byedpi`)** and **heavy nodes with `always-on: true`** start immediately when a profile is prepared, never sleep, and remain ready for UI latency checks.
- **Heavy nodes (`olcrtc`, `stormdns`, `qwdtt`, `soar`)** run only while the VPN is active and only when demanded by active rules or groups:
  - in `select`, only the currently selected member runs;
  - in `fallback`, nodes wake sequentially in order when earlier members are unhealthy (or immediately when pinned); on Android network changes, active `fallback` groups refresh immediately without waiting for their interval;
  - in `url-test` and `load-balance`, members wake whenever the group itself is reachable from active rules or the chosen `select` branch;
  - `dialer-proxy` chains, standalone rules (`MATCH, <node>`), and `Rule` / `Global` / `Direct` modes are respected (all heavy nodes sleep in `Direct` mode).
- Once a heavy node’s listener opens, FlClashM probes it with the requiring group’s `url` so mihomo switches traffic immediately. When a heavy node is no longer demanded and has no active connections for 10 minutes, it stops (`Sleeping`). Failed wakes back off exponentially (`15s` → `5m`) and reset on manual selection or network change.

Public HTTPS lists (`byedpi.strategies`, `stormdns.resolvers`, `soar.resolvers`) and `byedpi.test-urls` allow only public HTTP(S) URLs without credentials or fragments; local and private download-server addresses are rejected.

<a id="apps"></a>

## 🎯 Which apps use the VPN

Profile rules take priority over manual settings. `include-package` sends only listed apps through VPN; `exclude-package` sends all other apps. Choose one mode. An empty source `include-package: []` or `exclude-package: []` without other sources creates no profile rule: general settings apply.

```yaml
tun:
  enable: true
  include-package:
    - org.telegram.messenger
    - com.termux
```

```yaml
tun:
  enable: true
  exclude-package:
    - com.android.chrome
    - org.mozilla.firefox
```

| Format | Example | What it means |
|--------|---------|---------------|
| 🎯 Exact name | `com.termux` | Exact package match |
| ✳️ Wildcard | `*.yandex.*` | All Yandex apps |
| 🔤 Regex | `re:^org\.mozilla\..+$` | All Mozilla apps |
| 🚫 Exclusion | `!ru.yandex.browser` | Remove from the list |

`include-package-url` / `exclude-package-url` accept HTTP(S) lists: one package or selector per line. The previous cache works offline; subscriptions and app lists may use private servers. Local `include-package-file` / `exclude-package-file` are ignored on Android and logged.

```yaml
tun:
  enable: true
  include-package-url: https://example.com/packages.txt
```

While the VPN runs, the UI shows rules from the last successful tunnel creation. Reloading mihomo alone does not change them. If the snapshot is unavailable, the UI explicitly shows the profile declaration instead of confirmed state.

## 🛡️ In-tunnel app isolation

Android's `VpnService` app routing is the first boundary. `tun.app-isolation` adds a second check inside the client by resolving the socket owner's UID and shared packages against the active VPN app access policy.

```yaml
tun:
  app-isolation: balanced
```

| Value | Behavior |
|---|---|
| `off` | Only Android's system VPN app routing applies. |
| `balanced` (default) | Rejects known disallowed apps and allows flows whose owner Android cannot identify (including ICMP, tethering, and work-profile traffic). When no user or profile app access rules are active, the check takes a zero-cost fast path. |
| `strict` | Also rejects TCP, UDP, and ICMP whose owner is unknown. May affect calls, ping, VPN tethering, and work-profile apps. |

Precedence: the profile value applies until you take the setting over in the app or enable network setting overrides. Without a profile value the local setting applies, and without either the default is `balanced`. An invalid active value fails compilation on Android without modifying the source YAML.

The check runs before DNS hijack and routing across `system`, `mixed`, and `gVisor` stacks. Ownership uses Android's connection-owner API on Android 10+ or `/proc/net` on older versions, inspects all packages sharing a UID, caches UDP decisions briefly, and exempts critical OS services.

<a id="headers"></a>

## 🎨 Subscription headers

The subscription HTTP response carries YAML in its body and hints in headers. Both `flclashm-*` and compatible `flclashx-*` are accepted; the first takes priority. Boolean values are `true`/`false`.

```text
flclashm-custom: update
flclashm-hex: 5c6bc0:vibrant:pureblack
flclashm-view: proxies.type:tab;proxies.sort:delay;proxies.card:compact;app.board:extended;app.glass:ultra
flclashm-settings: autostart,autoupdate
```

`flclashm-custom: add` applies `hex`, `widgets` and `settings` on import, `update` on every refresh; other headers do not depend on it. `flclashm-settings` applies when `overrideProviderSettings` is off: listed flags are enabled, absent flags reset to `false`. `androidsecure` only disables mixed-port, preserving the VPN choice. `GLOBAL` supports `flclashm-override` / `flclashx-override`, with the first taking priority.

For the current or explicitly selected profile, the new `view` format with `proxies.*` and `app.*` keys also applies without `custom`; settings taken over by the user keep priority. For that profile, `settings` and `widgets` also apply directly without `custom`. When importing without selecting the profile, `openlogs` and `closeconnections` with `custom: add` are deferred until explicit selection; other `add` settings are not replayed. If both prefixes of a header are supplied, the entire `flclashm-*` value wins; values are not merged.

<details>
<summary>Header and format reference</summary>

| Header | Value | Purpose |
|---|---|---|
| `flclashm-newdomain` / `flclashx-newdomain` | hostname | Saves a new host for the subscription URL; scheme, port and path stay unchanged |
| `flclashm-background` | `URL[,opacity]` | Background; optional image visibility 1–100 |
| `flclashm-hex` | `HEX[:variant][:pureblack]` | Color theme |
| `flclashm-widgets` | `list` | Widget order |
| `flclashm-view` | `key:value;…` | App appearance and node page layout |
| `flclashm-special` | `androidsecure,denywidgets,noglobal` | Comma-separated flags: disable mixed-port on Android, prevent dashboard editing, hide global mode. When present, replaces legacy standalone flags; an empty value clears restrictions |
| `flclashm-newboard` | `true/false` | New dashboard |
| `flclashm-denywidgets` | `true/false` | Disable dashboard editing |
| `flclashm-servicename` | `base64` | Service name |
| `flclashm-servicelogo` | `base64(URL)` | Service logo |
| `flclashm-serverinfo` | `base64` | Server-info group name |
| `flclashm-buyplan` | `URL` | Renew subscription |
| `flclashm-buytraffic` | `URL` | Buy traffic |
| `flclashm-settings` | `autostart,autoupdate,…` | Comma-separated settings |
| `flclashm-globalmode` | `false` | Hide global mode selection |
| `flclashm-androidsecure` | `true` | Disable mixed-port on Android |
| `flclashm-custom` | `add/update` | When to apply appearance |
| `announce` | `text/base64:…` | Announcement |
| `support-url` | `URL` | Support |
| `profile-update-interval` | integer hours | Subscription refresh interval; positive value |
| `x-hwid-max-devices-reached` | `true` | Device limit reached |
| `x-hwid-not-supported` | `true` | HWID unsupported |

`flclashm-hex`: a 6/8-digit hexadecimal color with optional `#`, then a Material 3 variant and `pureblack`. Variants: `tonalSpot`, `fidelity`, `monochrome`, `neutral`, `vibrant`, `expressive`, `content`, `rainbow`, `fruitSalad`.

New `flclashm-view` format (also `flclashx-view`); pairs are separated by `;`, all keys are optional:

| Key | Allowed values |
|-----|----------------|
| `proxies.type` | `list`, `tab` |
| `proxies.sort` | `none`, `delay`, `name` |
| `proxies.layout` | `loose`, `standard`, `tight` |
| `proxies.icon` | `filled`, `plain`, `hidden` |
| `proxies.card` | `loose`, `standard`, `compact` |
| `app.board` | `extended`, `standard` |
| `app.navbar` | `floating`, `docked` |
| `app.tabs` | `slide`, `fade` |
| `app.glass` | `none`, `standard`, `ultra` |
| `app.color` | `RRGGBB`, `AARRGGBB` |
| `app.style` | `vivid`, `tinted`, `soft`, `monochrome` |
| `app.black` | `true`, `false` |

Legacy short keys `type`, `sort`, `layout`, `icon`, `card` are also accepted. For `icon`: `icon`/`standard` → `filled`, `none` → `hidden`; for `card`: `expand` → `loose`, `shrink` → `standard`, `min`/`oneline` → `compact`.

`flclashm-settings` flags:

| Flag | What it enables |
|------|-----------------|
| `autostart` | Auto-connect when the app opens (`ui.attach`) |
| `autoupdate` | Automatic update checking |
| `autorun` | Launch the app on system start *(desktop)* |
| `shadowstart` | Silent (background) launch |
| `minimize` | Minimize to tray on exit *(desktop)* |
| `openlogs` | Log collection |
| `closeconnections` | Close connections when switching nodes |

</details>


Profile QR codes are available in the profile menu. “Send from phone” opens a two-minute local session; confirm the received link on the TV. Leaving the page closes the receiver. IP quality is cached by the backend for three days; Refresh queries the source again.
