# 🧩 配置指南

[← README](../README.md) · [Русский](../../ru/docs/profiles.md) · [English](../../en/docs/profiles.md) · **中文** · [فارسی](../../fa/docs/profiles.md)

已有订阅只需导入应用。本指南供编辑 YAML 或为他人提供订阅时查阅。

[节点](#nodes) · [生命周期](#lifecycle) · [应用分流](#apps) · [订阅响应头](#headers)

## 配置构建器与编辑器

可以直接在应用中使用节点、策略组和规则创建配置，无需提供 YAML 文件。配置页面提供共享资源和脚本；本地规则列表可导入、预览和编辑。MRS 支持文本预览，并保留原始数据。

导入的配置支持 YAML 编辑、覆写和最终配置预览。脚本预览不会改变正在运行的连接。后台服务负责保存更改，关闭界面不会中断连接或订阅更新。

升级前请保存备份。保存新的配置或资源后，旧版本应用可能无法打开更新后的存储。降级需要使用旧版本创建的备份，其中不包含之后的更改。

## 🚀 最小配置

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

内置节点放在 `proxies` 中，与普通 mihomo 分组和规则一起使用。本地地址、端口和文件由应用分配；NaiveProxy 和 qWDTT 的远端 `server` 和 `port` 由配置指定。

<a id="nodes"></a>

## 🔌 内置节点

ByeDPI 和 qWDTT 支持 UDP，默认开启，可用 `udp: false` 关闭。NaiveProxy、OlcRTC、StormDNS 和 Soar 不支持 UDP。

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

必填：`name`、`type`、`server`、`port`、`username`、`password`。`transport` 默认为 `https`，也可用 `quic`。可选：`insecure-concurrency`（1–4，默认 `1`）、`post-quantum`（默认 `true`）、`headers`、`host-resolver-rules`。`udp`、旧字段 `proxy`、本地 `listen`、诊断文件、代理链和未知字段均被拒绝。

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

默认开启自动策略选择并按物理网络缓存结果（最多 16 个网络，无需访问 SSID）。节点立即以缓存或备用策略启动，并在后台继续选择。如需指定固定策略而不启用自动选择，请设置 `strategy`（不能与 `strategies`、`test-urls`、`sni`、`test-dns` 同时使用）：

```yaml
proxies:
  - name: "dpi-fixed"
    type: byedpi
    strategy: "--disorder 1 --auto=torst --tlsrec 1+s"
```

HTTPS 列表每行一个策略；空行和以 `#` 开头的行被忽略。`strategies` 中支持 `{sni}` 占位符（手动 `strategy` 中禁止使用，请直接填写主机名）。下载限制与下文的解析器列表相同。

<details>
<summary>ByeDPI 参数</summary>

| 参数 | 默认值 | 说明 |
|------|--------|------|
| `udp` | `true` | 是否通过 ByeDPI 转发 UDP 流量 |
| `strategy` | — | 固定的 `ciadpi` 命令行参数（关闭自动选择） |
| `strategies` | `[builtin:byebyeedpi]` | 按顺序组合内置集、内联策略和公开 HTTPS 列表 |
| `test-urls` | `[builtin:youtube, builtin:googlevideo]` | 内置站点预设（`youtube`、`googlevideo`、`discord`、`social`、`telegram`、`cloudflare`、`general`）和公开 HTTP(S) 地址 |
| `sni` | `google.com` | 替换 `{sni}` 的主机名 |
| `test-dns` | `auto` | 单个或列表 DoH 解析器、`auto`（配置 `dns:` 中的 DoH → Quad9/Cloudflare/Google → `system`）或 `system` |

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

仅支持 CNC 客户端模式。请将 `<64-hex-key>` 替换为服务器密钥，必须是 64 个十六进制字符。`dns-server` 默认为 `system`（使用 Android 物理网络的第一个 DNS：IPv4 为 `host:53`，IPv6 为 `[IPv6]:53`；变化时重启依赖它的活动节点）。省略 `transport` 时按 `provider` 自动选择（必须与服务端一致）。客户端和服务器必须支持 OLC2 和 OLVC 5。

内置运行时来自 [Ghostlane 分支](https://github.com/ghostlane-project/olcrtc)。支持的提供者：

| `provider` | `transport`（默认） | `room` | 其他要求 |
|---|---|---|---|
| `jitsi` | 任意（`datachannel`） | 房间 URL 或 ID | — |
| `telemost` | 任意（`datachannel`） | 房间 URL | — |
| `wbstream` | 任意（`datachannel`） | 房间 URL | — |
| `vkcalls` | `vp8channel` 或 `videochannel`（`vp8channel`） | `https://vk.ru/call/join/<id>` | VK 通话加入链接；禁止 `provider-token` |
| `mtslink` | 仅 `vp8channel` | `https://my.mts-link.ru/j/<owner>/<event>` | MTS Link 永久会议 |
| `salutejazz` | 仅 `datachannel` | `<code>:<password>` | SaluteJazz 房间代码和密码 |
| `max` | 仅 `datachannel` | `https://max.ru/joincall/<hash>` | 必须提供 `provider-token`：MAX calls session key 或 calls token |
| `dion` | 仅 `vp8channel` | `https://dion.vc/event/<slug>` | DION 会议链接、`dion://<slug>` 或 `<slug>`（需开启访客加入） |
| `ktalk` | 仅 `datachannel` | `https://<space>.ktalk.ru/<room>` | Kontur Talk 房间链接（访客加入） |

令牌只通过私有配置传给 OlcRTC 进程；请勿公开包含令牌的配置。
不支持的提供者与传输组合会在进程启动前被拒绝。

<details>
<summary>OlcRTC 字段与传输</summary>

| 参数 | 默认值 | 说明 |
|------|--------|------|
| `provider` | 必填 | `jitsi`、`telemost`、`wbstream`、`salutejazz`、`vkcalls`、`mtslink`、`max`、`dion`、`ktalk` |
| `room` | 必填 | 房间 URL 或 ID |
| `encryption-key` | 必填 | 256 位加密密钥 —— **恰好 64 个十六进制字符** |
| `provider-token` | — | 通话服务认证令牌（`max` 必填，`vkcalls` 禁止） |
| `room-channel` | — | 房间内可选通道名 |
| `transport` | 取决于 `provider` | `datachannel`、`vp8channel`、`seichannel`、`videochannel` |
| `dns-server` | `system` | `system`、`IP`（默认端口 53）或 `IP:port` |
| `always-on` | `false` | 设为 `true` 时关闭自动休眠，保持节点始终运行 |
| `transport-options` | — | 视频/SEI 传输参数；`datachannel` 禁止此段 |

`vp8channel`：`fps`（30）、`batch-size`（64）。`seichannel`：`fps`（30）、`batch-size`（64）、`fragment-size`（900，1–60000）、`ack-timeout`（`2s`）。`videochannel`：`codec`（`qrcode`/`tile`）、`width`、`height`、`fps`、`fragment-size`（`qrcode` 为 1–2953）、`qr-recovery`、`tile-module`、`tile-rs`（默认 `qrcode`、1920×1080、`qr-recovery: low`；`tile` 为 1080×1080）。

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

`domains`、`encryption`、`encryption-key` 必填，无默认值，必须与服务器一致。`none` 和 `xor` 无法向解析器运营者隐藏内容。首次启动会扫描解析器，最长可达两分钟。

<details>
<summary>StormDNS 参数、解析器与预设</summary>

| 参数 | 默认值 | 说明 |
|------|--------|------|
| `domains` | 必填 | 委派给 StormDNS 服务端的域名 |
| `encryption` | 必填 | `none`、`xor`、`chacha20`、`aes-128-gcm`、`aes-192-gcm`、`aes-256-gcm` |
| `encryption-key` | 必填 | 共享密钥；必须与服务端一致（即使 `encryption: none`，StormDNS 也要求填写） |
| `resolvers` | `["system"]` | 解析器：`system`、`builtin:global`、`builtin:ru`、`builtin:ir`、`builtin:cn`、IP、`IP:port`、CIDR（最多 65536 个地址）或公开 `https://` 列表 |
| `preset` | `messenger` | 复制与压缩预设：`messenger`（`lz4`）、`balanced`（`lz4`）、`bulk`（`zstd`） |
| `startup-mode` | `cached` | `cached`（从缓存启动）、`verified`（从缓存启动并重测 MTU）、`scan`（完整扫描） |
| `always-on` | `false` | 设为 `true` 时关闭自动休眠，保持节点始终运行 |

`resolvers` 按顺序展开；按 IP 去重并保留首次出现的端口。每个配置最多 32 个公开 HTTPS 列表（下载 URL 不得含凭据、片段或本地地址；限制：1 MiB、15 秒、禁止重定向、每 `24h` 刷新，失败时使用旧缓存）。

缓存关联解析器、`domains`、加密方式和 StormDNS 版本，最长保留 30 天。系统 DNS 变化会重启依赖它的活动节点。禁止 `udp`、本地 DNS/SOCKS、解析器文件和日志路径。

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

| 参数 | 默认值 | 允许值 |
|------|--------|--------|
| `server`、`port` | 必填 | IP 或域名；端口 1…65535 |
| `password` | 必填 | 非空连接密码，不含 `\|` 或首尾空格 |
| `tunnel` | `wireguard` | `wireguard`（DTLS）、`wireguard-direct`（无 DTLS）、`raw-ip` |
| `workers` | `9` | 9、18、…、54：每 9 个流对应一个独立的 VK Teams 访客与通话 |
| `obfs` | `audio` | `audio`、`video`、`unified`（语音与视频分为独立流） |
| `udp` | `true` | 所有隧道模式均支持 TCP 和 UDP |
| `turn-transport` | `udp` | `udp`、`tcp` |
| `turn-servers` | VK 地址 | `host` 或 `host:port` 列表 |
| `turn-port` | VK 端口 | 1…65535 |
| `dns-server` | `system` | `system`、`IP`（默认端口 53）或 `IP:port` — qWDTT 自身的解析器 |
| `always-on` | `false` | 设为 `true` 时关闭自动休眠，保持节点始终运行 |

`port` 是服务于所选 `tunnel` 的服务器监听端口：`wdtt-server` 使用独立套接字（`wireguard` 用 `-listen`，`wireguard-direct` 用 `-listen-direct`，`raw-ip` 用 `-listen-raw`）。端口与模式不匹配时，服务器不会响应配置请求，节点将保持未连接状态。

TURN 端口优先级：`turn-servers` 中的端口 → `turn-port` → VK 返回的端口。

`dns-server` 设置 qWDTT 在隧道建立**之前**用于查找 VK 和服务器地址的解析器。`system` 表示物理网络 DNS：移动网络常封锁公共解析器，因此运营商 DNS 成为主用，Yandex 作为备用。显式 `IP` 或 `IP:port` 会完全替换它。配置文件从不设置隧道内的 DNS——它始终由服务器提供。

无需通话链接，也无需登录 VK 账号：qWDTT 自行注册 VK Teams 访客并创建通话，TURN 凭据来自 VK 响应。验证码仅通过原生方式处理，不使用 WebView，也不需要用户操作；无法自动连接时，节点进入不可用状态。FlClashM 将 VK Teams 凭据缓存（`teams-cache`）保存在节点配置旁，避免进程重启时注册新的访客。本地端口和 SOCKS5 服务凭据由 FlClashM 管理，而不是由配置提供。

### Soar

```yaml
proxies:
  - name: "soar"
    type: soar
    zone: "t.example.com"
    pubkey: "<base64-ed25519-pubkey>"
    resolvers: ["system", "builtin:cn"]
proxy-groups:
  - name: "main"
    type: fallback
    url: "https://example.org/generate_204"
    proxies: ["DIRECT", "soar"]
```

`zone` 和 `pubkey` 必填，且必须与 `soar-server` 一致（可通过 `soar-server pubkey <key-file>` 获取 base64 公钥）。Soar 目前处于 pre-release 阶段：`soar-server` 版本需与 FlClashM 内置版本兼容。默认情况下 `soar-server` 仅允许出站端口 `80` 和 `443`（`-allow-ports`）。

| 参数 | 默认值 | 说明 |
|------|--------|------|
| `zone` | 必填 | 委派给 `soar-server` 的域名（最长 45 个字符） |
| `pubkey` | 必填 | base64 编码的 32 字节 Ed25519 服务器公钥 |
| `resolvers` | `["system"]` | `system`、`builtin:global`、`builtin:ru`、`builtin:ir`、`builtin:cn`、IP、`IP:port`、CIDR 或公开 `https://` 列表 |
| `tcp` | `auto` | DNS over TCP/53：`auto`、`on`、`only`（仅 TCP/53）、`off` |
| `always-on` | `false` | 设为 `true` 时关闭自动休眠，保持节点始终运行 |

当 `resolvers` 仅包含不超过 16 个显式地址且未使用 `builtin:*` 时，Soar 仅直接使用这些解析器；使用 `builtin:*` 或地址数超过 16 时会自动启用分批探测（每批 16 个）和按解析器集合区分的本地缓存，在已确认可用的解析器不足 16 个期间，客户端也可能向 Soar 内置公共 DNS 列表发送探测请求，且这些探测可能与等待已配置地址响应的过程并行重叠。网络变化会重启依赖系统 DNS 或启用自动探测的活动节点。禁止 `udp`、手动 `discover*`、本地端口、SOCKS5 凭据、缓存路径和日志路径。

<a id="lifecycle"></a>

## 😴 自动启动与休眠

默认无需在 YAML 中编写生命周期配置——FlClashM 根据 mihomo 实时路由图自动管理内置节点（如需让某个重量节点保持常驻，可设置 `always-on: true`）：

- **轻量节点（`naiveproxy`、`byedpi`）** 以及设置了 **`always-on: true` 的重量节点** 在准备配置时立即启动、不会休眠，并随时可用于界面延迟测试。
- **重量节点（`olcrtc`、`stormdns`、`qwdtt`、`soar`）** 仅在 VPN 运行期间且被活动规则或分组需要时启动：
  - 在 `select` 中仅运行当前选中的成员；
  - 在 `fallback` 中当前序成员不可用时按顺序依次唤醒（手动固定时立即唤醒）；Android 网络切换时会立即刷新活动的 `fallback` 分组，无需等待探测间隔；
  - 在 `url-test` 和 `load-balance` 中，当分组本身从活动规则或所选 `select` 分支可达时唤醒成员；
  - 支持 `dialer-proxy` 链、单节点规则（`MATCH, <节点>`）及 `Rule` / `Global` / `Direct` 模式（`Direct` 模式下所有重量节点休眠）。
- 重量节点监听端口就绪后，FlClashM 使用对应分组的 `url` 进行探测，使 mihomo 立即切换流量。当节点不再被需要且 10 分钟内无活动连接时，进程自动停止（`休眠`）。唤醒失败采用指数退避（`15s` → `5m`），手动选择或网络切换时重置。

公开 HTTPS 列表（`byedpi.strategies`、`stormdns.resolvers`、`soar.resolvers`）和 `byedpi.test-urls` 仅允许不含凭据和片段的公网 HTTP(S) 地址；本地及私有下载服务器地址会被拒绝。

<a id="apps"></a>

## 🎯 哪些应用走 VPN

配置规则优先于手动设置。`include-package` 仅让列出的应用走 VPN，`exclude-package` 让其余应用走 VPN。请选择一种模式。若原始 `include-package: []` 或 `exclude-package: []` 为空且无其他来源，不创建配置规则，使用通用设置。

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

| 格式 | 示例 | 含义 |
|------|------|------|
| 🎯 精确名 | `com.termux` | 精确匹配包名 |
| ✳️ 通配符 | `*.yandex.*` | 所有 Yandex 应用 |
| 🔤 正则 | `re:^org\.mozilla\..+$` | 所有 Mozilla 应用 |
| 🚫 排除 | `!ru.yandex.browser` | 从列表中移除 |

`include-package-url` / `exclude-package-url` 接受 HTTP(S) 列表，每行一个包名或选择器。离线时使用旧缓存；订阅和应用列表可以使用私有服务器。Android 忽略本地 `include-package-file` / `exclude-package-file` 并记录日志。

```yaml
tun:
  enable: true
  include-package-url: https://example.com/packages.txt
```

VPN 运行时，界面显示最近一次成功建立隧道时的规则。仅重新加载 mihomo 不会改变它们。若快照不可用，界面会明确显示配置声明，而非已确认状态。

## 🛡️ 隧道内应用隔离

Android `VpnService` 的分应用路由是第一道防线。`tun.app-isolation` 在客户端内部增加第二道校验，通过识别连接所属的 UID 及共享包名，对照当前 VPN 应用访问策略放行或拦截。

```yaml
tun:
  app-isolation: balanced
```

| 取值 | 行为 |
|---|---|
| `off` | 仅启用 Android 系统分应用 VPN 路由。 |
| `balanced`（默认） | 拦截已识别的禁止应用；放行 Android 无法识别归属的流量（包括 ICMP、热点共享与工作资料应用）。未启用应用访问规则时走零开销快速路径。 |
| `strict` | 额外拦截归属未知的 TCP、UDP 与 ICMP 流量。可能影响通话、ping、VPN 共享与工作资料应用。 |

优先级：在用户接管设置或开启覆盖网络设置前，优先采用配置中的值；配置未声明时采用本地设置，均未设置时默认为 `balanced`。生效值无效时会在 Android 编译阶段报错，不会修改原始 YAML。

该校验在 DNS 劫持与规则路由之前执行，兼容 `system`、`mixed` 与 `gVisor` 协议栈；Android 10+ 使用系统连接归属 API，旧版本使用 `/proc/net`，对 UDP 判定进行短时缓存并豁免关键系统服务。

<a id="headers"></a>

## 🎨 订阅响应头

订阅 HTTP 响应正文包含 YAML，响应头提供提示。支持 `flclashm-*` 和兼容的 `flclashx-*`，前者优先。布尔值为 `true`/`false`。

```text
flclashm-custom: update
flclashm-hex: 5c6bc0:vibrant:pureblack
flclashm-view: proxies.type:tab;proxies.sort:delay;proxies.card:compact;app.board:extended;app.glass:ultra
flclashm-settings: autostart,autoupdate
```

`flclashm-custom: add` 在添加时应用 `hex`、`widgets` 和 `settings`，`update` 在每次更新时应用；其他响应头不受它控制。关闭 `overrideProviderSettings` 时才应用 `flclashm-settings`：列出的标志开启，未列出的重置为 `false`。`androidsecure` 仅关闭 mixed-port，不改变 VPN 选择。`GLOBAL` 支持 `flclashm-override` / `flclashx-override`，前者优先。

对于当前或明确选中的配置，带 `proxies.*` 和 `app.*` 键的新 `view` 格式无需 `custom` 即可应用；用户接管的设置优先。对于该配置，`settings` 和 `widgets` 也会在未提供 `custom` 时直接应用。如果导入时未选中配置，`custom: add` 中的 `openlogs` 和 `closeconnections` 会延迟到明确选择该配置时应用；其他 `add` 设置不会重复应用。同一响应头同时提供两个前缀时，完整采用 `flclashm-*` 的值，不合并。

<details>
<summary>响应头与格式参考</summary>

| 响应头 | 值 | 用途 |
|---|---|---|
| `flclashm-newdomain` / `flclashx-newdomain` | 主机名 | 保存订阅 URL 的新主机；协议、端口和路径保持不变 |
| `flclashm-background` | `URL[,opacity]` | 背景；可选图片可见度 1–100 |
| `flclashm-hex` | `HEX[:variant][:pureblack]` | 配色主题 |
| `flclashm-widgets` | `list` | 小组件顺序 |
| `flclashm-view` | `key:value;…` | 应用外观和节点页面布局 |
| `flclashm-special` | `androidsecure,denywidgets,noglobal` | 逗号分隔：在 Android 关闭 mixed-port、禁止编辑仪表盘、隐藏全局模式。提供此头时替代旧的独立标志；空值清除限制 |
| `flclashm-newboard` | `true/false` | 新仪表盘 |
| `flclashm-denywidgets` | `true/false` | 禁止编辑仪表盘 |
| `flclashm-servicename` | `base64` | 服务名称 |
| `flclashm-servicelogo` | `base64(URL)` | 服务图标 |
| `flclashm-serverinfo` | `base64` | 服务器信息分组名 |
| `flclashm-buyplan` | `URL` | 续订 |
| `flclashm-buytraffic` | `URL` | 购买流量 |
| `flclashm-settings` | `autostart,autoupdate,…` | 逗号分隔的设置 |
| `flclashm-globalmode` | `false` | 隐藏全局模式选择 |
| `flclashm-androidsecure` | `true` | 在 Android 关闭 mixed-port |
| `flclashm-custom` | `add/update` | 何时应用外观 |
| `announce` | `text/base64:…` | 公告 |
| `support-url` | `URL` | 支持 |
| `profile-update-interval` | 整数小时 | 订阅自动更新间隔，须为正数 |
| `x-hwid-max-devices-reached` | `true` | 已达设备上限 |
| `x-hwid-not-supported` | `true` | 不支持 HWID |

`flclashm-hex`：6/8 位十六进制颜色，可带 `#`，后接 Material 3 方案和 `pureblack`。方案：`tonalSpot`、`fidelity`、`monochrome`、`neutral`、`vibrant`、`expressive`、`content`、`rainbow`、`fruitSalad`。

新 `flclashm-view` 格式（也支持 `flclashx-view`）；键值对以 `;` 分隔，所有键可选：

| 键 | 允许的值 |
|----|----------|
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

仍支持旧短键 `type`、`sort`、`layout`、`icon`、`card`。`icon`：`icon`/`standard` → `filled`，`none` → `hidden`；`card`：`expand` → `loose`，`shrink` → `standard`，`min`/`oneline` → `compact`。

`flclashm-settings` 标志：

| 标志 | 启用内容 |
|------|----------|
| `autostart` | 打开应用时自动连接（`ui.attach`） |
| `autoupdate` | 自动检查更新 |
| `autorun` | 系统启动时启动应用 *(桌面)* |
| `shadowstart` | 静默（后台）启动 |
| `minimize` | 退出时最小化到托盘 *(桌面)* |
| `openlogs` | 收集日志 |
| `closeconnections` | 切换节点时关闭连接 |

</details>


配置菜单支持二维码。“从手机发送”开启两分钟的本地接收会话；收到链接后需在电视上确认导入。离开页面即关闭接收。后端缓存 IP 质量三天；手动刷新会重新查询。
