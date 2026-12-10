<div dir="rtl">

# 🧩 تنظیم پروفایل

[← README](../README.md) · [Русский](../../ru/docs/profiles.md) · [English](../../en/docs/profiles.md) · [中文](../../zh/docs/profiles.md) · **فارسی**

برای استفاده از تنظیمات آماده، اشتراک را در برنامه وارد کنید. این راهنما برای ویرایش YAML یا آماده‌کردن اشتراک برای دیگران است.

[نودها](#nodes) · [چرخهٔ حیات](#lifecycle) · [برنامه‌ها](#apps) · [هدرهای اشتراک](#headers)

## سازنده و ویرایشگر پروفایل

می‌توانید بدون فایل YAML، با گره‌ها، گروه‌ها و قوانین در برنامه پروفایل بسازید. منابع مشترک و اسکریپت‌ها در بخش پیکربندی قرار دارند. فهرست قوانین محلی قابل وارد کردن، پیش‌نمایش و ویرایش است. برای MRS پیش‌نمایش متنی فراهم است و دادهٔ اصلی تغییر نمی‌کند.

پروفایل واردشده از ویرایش YAML، بازنویسی تنظیمات و پیش‌نمایش پیکربندی نهایی پشتیبانی می‌کند. پیش‌نمایش اسکریپت اتصال فعال را تغییر نمی‌دهد. سرویس پس‌زمینه تغییرات را ذخیره می‌کند؛ بستن رابط، اتصال یا به‌روزرسانی اشتراک‌ها را قطع نمی‌کند.

پیش از ارتقا نسخهٔ پشتیبان بگیرید. پس از ذخیرهٔ پروفایل‌ها یا منابع جدید، نسخه‌های قدیمی برنامه ممکن است نتوانند داده‌های به‌روز را باز کنند. بازگشت به نسخهٔ قدیمی به پشتیبانی نیاز دارد که با همان نسخه ساخته شده باشد؛ تغییرات بعدی در آن نیست.

## 🚀 پروفایل ساده

<div dir="ltr">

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

</div>

نودهای داخلی در `proxies` قرار می‌گیرند و با گروه‌ها و قوانین معمول mihomo کار می‌کنند. برنامه آدرس‌ها، پورت‌ها و فایل‌های محلی را تعیین می‌کند. `server` و `port` راه دور NaiveProxy و qWDTT در پروفایل مشخص می‌شوند.

<a id="nodes"></a>

## 🔌 نودهای داخلی

ByeDPI و qWDTT از UDP پشتیبانی می‌کنند؛ به‌طور پیش‌فرض فعال است و با `udp: false` خاموش می‌شود. NaiveProxy، OlcRTC، StormDNS و Soar از UDP پشتیبانی نمی‌کنند.

### NaiveProxy

<div dir="ltr">

```yaml
proxies:
  - name: "naive"
    type: naiveproxy
    server: example.com
    port: 443
    username: user
    password: pass
```

</div>

فیلدهای الزامی: `name`، `type`، `server`، `port`، `username`، `password`. مقدار پیش‌فرض `transport` برابر `https` است؛ `quic` هم مجاز است. اختیاری: `insecure-concurrency` (1–4، پیش‌فرض `1`)، `post-quantum` (پیش‌فرض `true`)، `headers`، `host-resolver-rules`. فیلد `udp`، فیلد قدیمی `proxy`، مقدار محلی `listen`، فایل‌های تشخیصی، زنجیره‌ها و فیلدهای ناشناخته رد می‌شوند.

### ByeDPI

<div dir="ltr">

```yaml
proxies:
  - name: "dpi-auto"
    type: byedpi
    strategies:
      - builtin:byebyeedpi
      - "--disorder 1"
      - "https://example.org/byedpi-strategies.txt"
```

</div>

انتخاب خودکار راهبرد به‌طور پیش‌فرض فعال است و نتیجه برای هر شبکهٔ فیزیکی کش می‌شود (تا 16 شبکه، بدون دسترسی به SSID). نود بلافاصله با راهبرد ذخیره‌شده یا جایگزین اجرا می‌شود و انتخاب در پس‌زمینه ادامه می‌یابد. برای تعیین یک راهبرد ثابت بدون انتخاب خودکار، `strategy` را تنظیم کنید (قابل ترکیب با `strategies`، `test-urls`، `sni` یا `test-dns` نیست):

<div dir="ltr">

```yaml
proxies:
  - name: "dpi-fixed"
    type: byedpi
    strategy: "--disorder 1 --auto=torst --tlsrec 1+s"
```

</div>

فهرست HTTPS در هر خط یک راهبرد دارد؛ خطوط خالی و خطوط شروع‌شده با `#` نادیده گرفته می‌شوند. جای‌گذاری `{sni}` در `strategies` پشتیبانی می‌شود (در `strategy` دستی ممنوع است — نام میزبان را مستقیم بنویسید). محدودیت دانلود مانند فهرست حل‌کننده‌های پایین است.

<details>
<summary>پارامترهای ByeDPI</summary>

| پارامتر | پیش‌فرض | توضیح |
|---------|---------|-------|
| `udp` | `true` | عبور ترافیک UDP از ByeDPI |
| `strategy` | — | آرگومان‌های ثابت `ciadpi` (انتخاب خودکار را خاموش می‌کند) |
| `strategies` | `[builtin:byebyeedpi]` | ترکیب مرتب فهرست داخلی، راهبردهای inline و فهرست عمومی HTTPS |
| `test-urls` | `[builtin:youtube, builtin:googlevideo]` | پیش‌تنظیم‌های داخلی سایت‌ها (`youtube`، `googlevideo`، `discord`، `social`، `telegram`، `cloudflare`، `general`) و آدرس‌های HTTP(S) عمومی |
| `sni` | `google.com` | نام میزبان برای جای‌گذاری `{sni}` |
| `test-dns` | `auto` | یک یا چند حل‌کنندهٔ DoH، `auto` (DoH بخش `dns:` پروفایل ← Quad9/Cloudflare/Google ← `system`) یا `system` |

</details>

<a id="olcrtc"></a>

### OlcRTC

<div dir="ltr">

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

</div>

فقط حالت کلاینت CNC مجاز است. به‌جای `<64-hex-key>` کلید سرور را قرار دهید: دقیقاً 64 نویسهٔ hexadecimal. پیش‌فرض `dns-server` برابر `system` است (نخستین DNS شبکهٔ فیزیکی Android: `host:53` برای IPv4 و `[IPv6]:53` برای IPv6؛ تغییر آن نود فعال وابسته را دوباره اجرا می‌کند). اگر `transport` مشخص نشود، بر اساس `provider` به‌طور خودکار انتخاب می‌شود (باید با سرور هم‌خوان باشد). کلاینت و سرور باید از OLC2 و OLVC 5 پشتیبانی کنند.

نسخهٔ داخلی از [فورک Ghostlane](https://github.com/ghostlane-project/olcrtc) است. ارائه‌دهندگان پشتیبانی‌شده:

| `provider` | `transport` (پیش‌فرض) | `room` | نیاز اضافی |
|---|---|---|---|
| `jitsi` | هرکدام (`datachannel`) | URL یا شناسهٔ اتاق | — |
| `telemost` | هرکدام (`datachannel`) | URL اتاق | — |
| `wbstream` | هرکدام (`datachannel`) | URL اتاق | — |
| `vkcalls` | `vp8channel` یا `videochannel` (`vp8channel`) | `https://vk.ru/call/join/<id>` | لینک ورود تماس VK؛ `provider-token` ممنوع است |
| `mtslink` | فقط `vp8channel` | `https://my.mts-link.ru/j/<owner>/<event>` | جلسهٔ دائمی MTS Link |
| `salutejazz` | فقط `datachannel` | `<code>:<password>` | کد و رمز اتاق SaluteJazz |
| `max` | فقط `datachannel` | `https://max.ru/joincall/<hash>` | `provider-token` الزامی: calls session key یا calls token در MAX |
| `dion` | فقط `vp8channel` | `https://dion.vc/event/<slug>` | لینک جلسهٔ DION، `dion://<slug>` یا `<slug>` (نیازمند دسترسی مهمان) |
| `ktalk` | فقط `datachannel` | `https://<space>.ktalk.ru/<room>` | لینک اتاق Kontur Talk (ورود مهمان) |

توکن فقط در پیکربندی خصوصی به فرایند OlcRTC داده می‌شود؛ پروفایل حاوی آن را منتشر نکنید.
ترکیب پشتیبانی‌نشدهٔ ارائه‌دهنده و transport پیش از اجرای فرایند رد می‌شود.

<details>
<summary>فیلدها و انتقال OlcRTC</summary>

| پارامتر | پیش‌فرض | توضیح |
|---------|---------|-------|
| `provider` | الزامی | `jitsi`، `telemost`، `wbstream`، `salutejazz`، `vkcalls`، `mtslink`، `max`، `dion`، `ktalk` |
| `room` | الزامی | URL یا شناسهٔ اتاق |
| `encryption-key` | الزامی | کلید رمزنگاری 256بیتی — **دقیقاً 64 کاراکتر هگز** |
| `provider-token` | — | توکن احراز هویت سرویس تماس (برای `max` الزامی، برای `vkcalls` ممنوع) |
| `room-channel` | — | نام اختیاری کانال داخل اتاق |
| `transport` | وابسته به `provider` | `datachannel`، `vp8channel`، `seichannel`، `videochannel` |
| `dns-server` | `system` | `system`، `IP` (پورت 53 به‌طور پیش‌فرض) یا `IP:port` |
| `always-on` | `false` | اگر `true` باشد، خواب خودکار غیرفعال شده و نود همیشه فعال می‌ماند |
| `transport-options` | — | گزینه‌های ویدیو/SEI؛ برای `datachannel` ممنوع است |

برای `vp8channel`: مقدار `fps` (30)، `batch-size` (64). برای `seichannel`: `fps` (30)، `batch-size` (64)، `fragment-size` (900، بازهٔ 1–60000)، `ack-timeout` (`2s`). در `videochannel`: `codec` (`qrcode`/`tile`)، `width`، `height`، `fps`، `fragment-size` (1–2953 برای `qrcode`)، `qr-recovery`، `tile-module`، `tile-rs` (پیش‌فرض: `qrcode`، 1920×1080، `qr-recovery: low`؛ برای `tile` اندازهٔ 1080×1080).

<div dir="ltr">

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

</div>

</details>

### StormDNS

<div dir="ltr">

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

</div>

`domains`، `encryption`، `encryption-key` الزامی‌اند، پیش‌فرض ندارند و باید با سرور یکسان باشند. `none` و `xor` محتوا را از گردانندهٔ حل‌کننده پنهان نمی‌کنند. نخستین راه‌اندازی حل‌کننده‌ها را اسکن می‌کند و ممکن است تا دو دقیقه طول بکشد.

<details>
<summary>پارامترهای StormDNS، حل‌کننده‌ها و پیش‌تنظیم‌ها</summary>

| پارامتر | پیش‌فرض | توضیح |
|---------|---------|-------|
| `domains` | الزامی | دامنه‌های واگذارشده به سرور StormDNS |
| `encryption` | الزامی | `none`، `xor`، `chacha20`، `aes-128-gcm`، `aes-192-gcm`، `aes-256-gcm` |
| `encryption-key` | الزامی | کلید مشترک؛ باید با سرور یکی باشد (حتی با `encryption: none` توسط StormDNS الزامی است) |
| `resolvers` | `["system"]` | حل‌کننده‌ها: `system`، `builtin:global`، `builtin:ru`، `builtin:ir`، `builtin:cn`، IP، `IP:port`، CIDR (تا 65536 نشانی) یا فهرست عمومی `https://` |
| `preset` | `messenger` | پیش‌تنظیم تکرار و فشرده‌سازی: `messenger` (`lz4`)، `balanced` (`lz4`)، `bulk` (`zstd`) |
| `startup-mode` | `cached` | `cached` (از کش)، `verified` (از کش با بررسی دوبارهٔ MTU)، `scan` (پویش کامل) |
| `always-on` | `false` | اگر `true` باشد، خواب خودکار غیرفعال شده و نود همیشه فعال می‌ماند |

منابع `resolvers` به‌ترتیب باز می‌شوند؛ موارد تکراری بر اساس IP حذف و اولین پورت نگه داشته می‌شود. هر پروفایل حداکثر 32 فهرست عمومی HTTPS دارد (بدون اعتبارنامه، fragment یا آدرس سرور محلی؛ محدودیت: 1 MiB، 15 ثانیه، بدون تغییرمسیر، تازه‌سازی هر `24h`، استفاده از کش قبلی در خطا).

کش به حل‌کننده‌ها، `domains`، رمزنگاری و نسخهٔ StormDNS وابسته است و تا 30 روز نگهداری می‌شود. تغییر DNS سیستم نودهای فعال وابسته را دوباره اجرا می‌کند. `udp`، DNS/SOCKS محلی، فایل حل‌کننده و مسیر لاگ ممنوع‌اند.

</details>

### qWDTT

<div dir="ltr">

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

</div>

| پارامتر | پیش‌فرض | مقادیر مجاز |
|---------|---------|-------------|
| `server`، `port` | الزامی | IP یا دامنه؛ پورت 1…65535 |
| `password` | الزامی | رمز اتصال غیرخالی، بدون `\|` یا فاصله در ابتدا و انتها |
| `tunnel` | `wireguard` | `wireguard` (DTLS)، `wireguard-direct` (بدون DTLS)، `raw-ip` |
| `workers` | `9` | 9، 18، …، 54: هر 9 رشته یک مهمان و تماس جداگانهٔ VK Teams است |
| `obfs` | `audio` | `audio`، `video`، `unified` (صدا و ویدیو در جریان‌های جدا) |
| `udp` | `true` | TCP و UDP در همهٔ حالت‌های تونل کار می‌کنند |
| `turn-transport` | `udp` | `udp`، `tcp` |
| `turn-servers` | آدرس‌های VK | فهرست `host` یا `host:port` |
| `turn-port` | پورت VK | 1…65535 |
| `dns-server` | `system` | `system`، `IP` (پورت 53 به‌طور پیش‌فرض) یا `IP:port` — خودِ resolver در qWDTT |
| `always-on` | `false` | اگر `true` باشد، خواب خودکار غیرفعال شده و نود همیشه فعال می‌ماند |

`port` پورت همان listener سروری است که `tunnel` انتخاب‌شده را سرویس می‌دهد: `wdtt-server` سوکت‌های جداگانه باز می‌کند (`-listen` برای `wireguard`، `-listen-direct` برای `wireguard-direct`، `-listen-raw` برای `raw-ip`). اگر پورت با حالت هم‌خوانی نداشته باشد، سرور به درخواست پیکربندی پاسخ نمی‌دهد و نود متصل نمی‌شود.

اولویت پورت TURN: پورت موجود در `turn-servers`، سپس `turn-port`، سپس پورتی که VK برمی‌گرداند.

`dns-server` همان resolverی را تعیین می‌کند که qWDTT با آن VK و آدرس سرور را **پیش از** برپا شدن تونل پیدا می‌کند. `system` یعنی DNS شبکه فیزیکی: resolverهای عمومی روی شبکه‌های موبایل اغلب مسدودند، بنابراین DNS اپراتور اصلی می‌شود و Yandex به‌عنوان پشتیبان می‌ماند. `IP` یا `IP:port` صریح کاملاً جای آن را می‌گیرد. پروفایل هرگز DNS داخل تونل را تنظیم نمی‌کند — آن را همیشه سرور می‌دهد.

لینک تماس و ورود به حساب VK لازم نیست: qWDTT خودش مهمان VK Teams را ثبت می‌کند و تماس را می‌سازد، و کِردهای TURN از پاسخ VK می‌آیند. کپچا فقط به‌صورت بومی حل می‌شود، بدون WebView و بدون دخالت کاربر؛ اگر اتصال خودکار ممکن نباشد، نود در وضعیت در دسترس نبودن قرار می‌گیرد. FlClashM کش کِردهای VK Teams (`teams-cache`) را کنار پیکربندی نود نگه می‌دارد تا راه‌اندازی مجدد فرایند مهمان جدید ثبت نکند. پورت‌های محلی و اعتبارنامه‌های سرویس SOCKS5 توسط FlClashM تعیین می‌شوند، نه پروفایل.

### Soar

<div dir="ltr">

```yaml
proxies:
  - name: "soar"
    type: soar
    zone: "t.example.com"
    pubkey: "<base64-ed25519-pubkey>"
    resolvers: ["system", "builtin:ir"]
proxy-groups:
  - name: "main"
    type: fallback
    url: "https://example.org/generate_204"
    proxies: ["DIRECT", "soar"]
```

</div>

`zone` و `pubkey` الزامی‌اند و باید با `soar-server` هم‌خوانی داشته باشند (کلید عمومی base64 را `soar-server pubkey <key-file>` چاپ می‌کند). Soar در مرحلهٔ pre-release است و نسخهٔ `soar-server` باید با نسخهٔ داخل FlClashM سازگار باشد. به‌طور پیش‌فرض `soar-server` فقط پورت‌های خروجی `80` و `443` را مجاز می‌کند (`-allow-ports`).

| پارامتر | پیش‌فرض | توضیح |
|---------|---------|-------|
| `zone` | الزامی | دامنهٔ واگذارشده به `soar-server` (حداکثر 45 نویسه) |
| `pubkey` | الزامی | کلید عمومی 32 بایتی Ed25519 سرور در قالب base64 |
| `resolvers` | `["system"]` | `system`، `builtin:global`، `builtin:ru`، `builtin:ir`، `builtin:cn`، IP، `IP:port`، CIDR یا فهرست عمومی `https://` |
| `tcp` | `auto` | DNS روی TCP/53: `auto`، `on`، `only` (فقط TCP/53)، `off` |
| `always-on` | `false` | اگر `true` باشد، خواب خودکار غیرفعال شده و نود همیشه فعال می‌ماند |

اگر `resolvers` حداکثر 16 نشانی صریح و بدون `builtin:*` داشته باشد، Soar مستقیماً فقط از همان‌ها استفاده می‌کند. با وجود هر `builtin:*` یا بیش از 16 نشانی، کشف دسته‌ای کاندیداها (16تایی) همراه با کش محلی بر اساس مجموعهٔ رزولورها به‌طور خودکار فعال می‌شود؛ تا زمانی که کمتر از 16 رزولور سالم تأیید شده باشد، کلاینت ممکن است هم‌زمان با انتظار برای پاسخ نشانی‌های تنظیم‌شده، درخواست‌هایی نیز به فهرست DNS عمومی داخلی Soar بفرستد. تغییر شبکه نودهای وابسته به DNS سیستم یا دارای کشف خودکار را دوباره اجرا می‌کند. `udp`، `discover*` دستی، پورت محلی، اعتبارنامهٔ SOCKS5 و مسیر کش/لاگ ممنوع‌اند.

<a id="lifecycle"></a>

## 😴 راه‌اندازی خودکار و خواب نودها

به‌طور پیش‌فرض نیازی به تنظیم چرخهٔ حیات در YAML نیست — FlClashM نودهای داخلی را بر اساس گراف مسیریابی زندهٔ mihomo مدیریت می‌کند (برای غیرفعال کردن خواب خودکار هر نود سنگین می‌توانید `always-on: true` بگذارید):

- **نودهای سبک (`naiveproxy`، `byedpi`)** و **نودهای سنگین با `always-on: true`** بلافاصله پس از آماده‌سازی پروفایل آماده می‌شوند، نمی‌خوابند و برای آزمایش تأخیر در رابط کاربری در دسترس‌اند.
- **نودهای سنگین (`olcrtc`، `stormdns`، `qwdtt`، `soar`)** فقط هنگام روشن بودن VPN و زمانی که قوانین یا گروه‌های فعال به آن‌ها نیاز دارند اجرا می‌شوند:
  - در `select` فقط عضو انتخاب‌شده اجرا می‌شود؛
  - در `fallback` نودها هنگام خرابی اعضای قبلی به‌ترتیب یکی‌یکی بیدار می‌شوند (یا در صورت پین دستی فوراً بیدار می‌شوند)؛ در تغییر شبکهٔ Android گروه‌های `fallback` فعال بلافاصله بازبررسی می‌شوند؛
  - در `url-test` و `load-balance` اعضا زمانی بیدار می‌شوند که خود گروه از قوانین فعال یا شاخهٔ انتخاب‌شدهٔ `select` قابل دسترس باشد؛
  - زنجیره‌های `dialer-proxy`، قوانین تک‌نودی (`MATCH, <node>`) و حالت‌های `Rule` / `Global` / `Direct` رعایت می‌شوند (در `Direct` همهٔ نودهای سنگین می‌خوابند).
- پس از باز شدن سوکت نود سنگین، FlClashM آن را با `url` گروه درخواست‌کننده آزمایش می‌کند تا mihomo فوراً ترافیک را منتقل کند. اگر نود دیگر مورد نیاز نباشد و به مدت 10 دقیقه هیچ اتصال فعالی نداشته باشد، فرایند متوقف می‌شود (`خوابیده`). بیدارسازی ناموفق با تأخیر نمایی (`15s` → `5m`) تکرار و با انتخاب دستی یا تغییر شبکه بازنشانی می‌شود.

فهرست‌های عمومی HTTPS (`byedpi.strategies`، `stormdns.resolvers`، `soar.resolvers`) و `byedpi.test-urls` فقط URLهای عمومی HTTP(S) بدون اعتبارنامه و fragment را می‌پذیرند؛ آدرس‌های محلی و خصوصی سرور دانلود رد می‌شوند.

<a id="apps"></a>

## 🎯 کدام برنامه‌ها از VPN استفاده می‌کنند

قوانین پروفایل بر تنظیم دستی اولویت دارند. `include-package` فقط برنامه‌های فهرست‌شده و `exclude-package` سایر برنامه‌ها را از VPN عبور می‌دهد. یک حالت را انتخاب کنید. `include-package: []` یا `exclude-package: []` خالی در منبع، بدون منابع دیگر، قانون پروفایل ایجاد نمی‌کند؛ تنظیم عمومی اعمال می‌شود.

<div dir="ltr">

```yaml
tun:
  enable: true
  include-package:
    - org.telegram.messenger
    - com.termux
```

</div>

<div dir="ltr">

```yaml
tun:
  enable: true
  exclude-package:
    - com.android.chrome
    - org.mozilla.firefox
```

</div>

| قالب | نمونه | معنی |
|------|-------|------|
| 🎯 نام دقیق | `com.termux` | تطبیق دقیق بسته |
| ✳️ wildcard | `*.yandex.*` | همهٔ برنامه‌های Yandex |
| 🔤 regex | `re:^org\.mozilla\..+$` | همهٔ برنامه‌های Mozilla |
| 🚫 استثنا | `!ru.yandex.browser` | حذف از فهرست |

`include-package-url` / `exclude-package-url` فهرست HTTP(S) می‌پذیرند: هر خط یک بسته یا انتخابگر. کش قبلی بدون شبکه کار می‌کند؛ اشتراک‌ها و فهرست برنامه‌ها می‌توانند روی سرور خصوصی باشند. فایل‌های محلی `include-package-file` / `exclude-package-file` در Android نادیده گرفته و ثبت می‌شوند.

<div dir="ltr">

```yaml
tun:
  enable: true
  include-package-url: https://example.com/packages.txt
```

</div>

هنگام اجرای VPN، رابط قوانین آخرین ایجاد موفق تونل را نشان می‌دهد. بارگذاری مجدد mihomo به‌تنهایی آن‌ها را تغییر نمی‌دهد. اگر عکس فوری در دسترس نباشد، رابط صریحاً تعریف پروفایل را به‌جای وضعیت تأییدشده نشان می‌دهد.

## 🛡️ جداسازی برنامه‌ها داخل تونل

مسیریابی برنامه‌ها در `VpnService` اندروید لایه اول است. گزینه `tun.app-isolation` بررسی دومی را داخل کلاینت اضافه می‌کند و UID و بسته‌های مالک اتصال را با سیاست دسترسی VPN تطبیق می‌دهد.

```yaml
tun:
  app-isolation: balanced
```

| مقدار | رفتار |
|---|---|
| `off` | فقط جداسازی سیستمی VPN اندروید اعمال می‌شود. |
| `balanced` (پیش‌فرض) | برنامه‌های غیرمجاز شناسایی‌شده را مسدود می‌کند و ترافیک با مالک ناشناخته (از جمله ICMP، اشتراک‌گذاری اینترنت و پروفایل کاری) را عبور می‌دهد. اگر قانون دسترسی برنامه‌ای فعال نباشد، بدون سربار رد می‌شود. |
| `strict` | علاوه بر آن، TCP، UDP و ICMP با مالک ناشناخته را نیز مسدود می‌کند. ممکن است تماس‌ها، ping، اشتراک‌گذاری VPN و برنامه‌های پروفایل کاری را مختل کند. |

اولویت: مقدار پروفایل تا زمانی اعمال می‌شود که کنترل تنظیم را در برنامه نگیرید یا بازنویسی تنظیمات شبکه را فعال نکنید. بدون مقدار پروفایل از تنظیم محلی و در نبود آن از `balanced` استفاده می‌شود. مقدار نامعتبر فعال در اندروید باعث خطای کامپایل می‌شود بدون آنکه YAML اصلی تغییر کند.

بررسی پیش از رهگیری DNS و مسیریابی روی پشته‌های `system`، `mixed` و `gVisor` انجام می‌شود و از API اندروید ۱۰+ یا `/proc/net` در نسخه‌های قدیمی‌تر استفاده می‌کند.

<a id="headers"></a>

## 🎨 هدرهای اشتراک

پاسخ HTTP اشتراک شامل YAML در بدنه و راهنماها در هدر است. `flclashm-*` و `flclashx-*` سازگار پذیرفته می‌شوند؛ اولی اولویت دارد. مقادیر بولی `true`/`false` هستند.

<div dir="ltr">

```text
flclashm-custom: update
flclashm-hex: 5c6bc0:vibrant:pureblack
flclashm-view: proxies.type:tab;proxies.sort:delay;proxies.card:compact;app.board:extended;app.glass:ultra
flclashm-settings: autostart,autoupdate
```

</div>

`flclashm-custom: add` هنگام افزودن و `update` در هر به‌روزرسانی فقط `hex`، `widgets` و `settings` را اعمال می‌کند؛ سایر هدرها به آن وابسته نیستند. `flclashm-settings` وقتی `overrideProviderSettings` خاموش باشد اعمال می‌شود: پرچم‌های موجود فعال و پرچم‌های غایب به `false` بازنشانی می‌شوند. `androidsecure` فقط mixed-port را می‌بندد و انتخاب VPN را حفظ می‌کند. گروه `GLOBAL` از `flclashm-override` / `flclashx-override` پشتیبانی می‌کند و اولی اولویت دارد.

برای پروفایل جاری یا پروفایلی که صریحاً انتخاب شده است، قالب جدید `view` با کلیدهای `proxies.*` و `app.*` بدون `custom` هم اعمال می‌شود؛ تنظیمات تحت کنترل کاربر اولویت دارند. برای همین پروفایل، هدرهای `settings` و `widgets` بدون `custom` هم مستقیم اعمال می‌شوند. اگر پروفایل هنگام وارد کردن انتخاب نشود، پرچم‌های `openlogs` و `closeconnections` با `custom: add` تا انتخاب صریح آن به تعویق می‌افتند؛ سایر تنظیمات `add` دوباره اعمال نمی‌شوند. اگر هر دو پیشوند یک هدر ارسال شوند، کل مقدار `flclashm-*` انتخاب می‌شود و مقادیر ادغام نمی‌شوند.

<details>
<summary>مرجع هدرها و قالب‌ها</summary>

| هدر | مقدار | کاربرد |
|---|---|---|
| `flclashm-newdomain` / `flclashx-newdomain` | نام میزبان | میزبان تازهٔ URL اشتراک را ذخیره می‌کند؛ طرح، پورت و مسیر تغییر نمی‌کنند |
| `flclashm-background` | `URL[,opacity]` | پس‌زمینه؛ نمایانی اختیاری تصویر 1–100 |
| `flclashm-hex` | `HEX[:variant][:pureblack]` | رنگ‌بندی |
| `flclashm-widgets` | `list` | ترتیب ابزارک‌ها |
| `flclashm-view` | `key:value;…` | ظاهر برنامه و چیدمان صفحهٔ نودها |
| `flclashm-special` | `androidsecure,denywidgets,noglobal` | پرچم‌های جداشده با ویرگول: بستن mixed-port در Android، منع ویرایش داشبورد، پنهان‌کردن حالت global. این هدر جایگزین پرچم‌های قدیمی مستقل می‌شود؛ مقدار خالی محدودیت‌ها را پاک می‌کند |
| `flclashm-newboard` | `true/false` | داشبورد جدید |
| `flclashm-denywidgets` | `true/false` | منع ویرایش داشبورد |
| `flclashm-servicename` | `base64` | نام سرویس |
| `flclashm-servicelogo` | `base64(URL)` | نشان سرویس |
| `flclashm-serverinfo` | `base64` | نام گروه اطلاعات سرور |
| `flclashm-buyplan` | `URL` | تمدید اشتراک |
| `flclashm-buytraffic` | `URL` | خرید ترافیک |
| `flclashm-settings` | `autostart,autoupdate,…` | تنظیمات جداشده با ویرگول |
| `flclashm-globalmode` | `false` | پنهان‌کردن انتخاب حالت global |
| `flclashm-androidsecure` | `true` | بستن mixed-port در Android |
| `flclashm-custom` | `add/update` | زمان اعمال ظاهر |
| `announce` | `text/base64:…` | اعلان |
| `support-url` | `URL` | پشتیبانی |
| `profile-update-interval` | تعداد صحیح ساعت | فاصلهٔ به‌روزرسانی اشتراک؛ مقدار مثبت |
| `x-hwid-max-devices-reached` | `true` | رسیدن به محدودیت دستگاه |
| `x-hwid-not-supported` | `true` | عدم پشتیبانی HWID |

`flclashm-hex`: رنگ hexadecimal 6/8 رقمی با `#` اختیاری، سپس نوع Material 3 و `pureblack`. انواع: `tonalSpot`، `fidelity`، `monochrome`، `neutral`، `vibrant`، `expressive`، `content`، `rainbow`، `fruitSalad`.

قالب جدید `flclashm-view` (همچنین `flclashx-view`)؛ جفت‌ها با `;` جدا می‌شوند و همهٔ کلیدها اختیاری‌اند:

| کلید | مقادیر مجاز |
|------|-------------|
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

کلیدهای کوتاه قدیمی `type`، `sort`، `layout`، `icon` و `card` نیز پشتیبانی می‌شوند. برای `icon`: `icon`/`standard` → `filled` و `none` → `hidden`؛ برای `card`: `expand` → `loose`، `shrink` → `standard` و `min`/`oneline` → `compact`.

پرچم‌های `flclashm-settings`:

| پرچم | چه فعال می‌کند |
|------|----------------|
| `autostart` | اتصال خودکار هنگام بازکردن برنامه (`ui.attach`) |
| `autoupdate` | بررسی خودکار به‌روزرسانی |
| `autorun` | اجرای برنامه هنگام شروع سیستم *(دسکتاپ)* |
| `shadowstart` | اجرای خاموش (پس‌زمینه) |
| `minimize` | کوچک‌سازی به سینی هنگام خروج *(دسکتاپ)* |
| `openlogs` | جمع‌آوری گزارش‌ها |
| `closeconnections` | بستن اتصال‌ها هنگام تغییر نود |

</details>

</div>


کد QR نمایه در منوی آن در دسترس است. دریافت پیوند از تلفن یک نشست محلی دو دقیقه‌ای باز می‌کند و وارد کردن پیوند نیازمند تأیید در تلویزیون است. خروج از صفحه گیرنده را می‌بندد. کیفیت IP سه روز در بخش پشتیبان ذخیره می‌شود؛ تازه‌سازی دستی دوباره منبع را بررسی می‌کند.
