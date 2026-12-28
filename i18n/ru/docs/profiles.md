# 🧩 Настройка профиля

[← README](../../../README.md) · **Русский** · [English](../../en/docs/profiles.md) · [中文](../../zh/docs/profiles.md) · [فارسی](../../fa/docs/profiles.md)

Готовую подписку достаточно импортировать в приложение. Этот справочник нужен, если вы редактируете YAML или готовите подписку для других.

[Узлы](#nodes) · [Жизненный цикл](#lifecycle) · [Приложения](#apps) · [Заголовки подписки](#headers)

## Конструктор и редактор

Профиль можно создать в приложении из узлов, групп и правил без исходного YAML. Общие ресурсы и скрипты доступны в разделе конфигурации; локальные списки правил можно импортировать, просматривать и редактировать. Для MRS доступен текстовый просмотр без изменения исходного файла.

У импортированного профиля можно редактировать YAML, добавить переопределения и посмотреть итоговую конфигурацию. Предварительный просмотр скрипта не меняет работающее подключение. Изменения сохраняются службой, поэтому закрытие интерфейса не прерывает подключение или обновление подписок.

Перед обновлением сохраните резервную копию. После сохранения новых профилей или ресурсов прежняя версия приложения может не открыть обновлённое хранилище. Для отката нужна копия, сделанная прежней версией; новые изменения в неё не входят.

## 🚀 Минимальный профиль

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

Встроенные узлы задаются в `proxies` и участвуют в обычных группах и правилах mihomo. Локальные адреса, порты и файлы назначает приложение. Удалённые `server` и `port` NaiveProxy и qWDTT задаются в профиле.

<a id="nodes"></a>

## 🔌 Встроенные узлы

UDP поддерживают ByeDPI и qWDTT; у обоих UDP включён по умолчанию и отключается через `udp: false`. NaiveProxy, OlcRTC, StormDNS и Soar работают без UDP.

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

Обязательны `name`, `type`, `server`, `port`, `username`, `password`. `transport`: `https` по умолчанию или `quic`. Дополнительно: `insecure-concurrency` (1–4, по умолчанию `1`), `post-quantum` (по умолчанию `true`), `headers`, `host-resolver-rules`. Поля `udp`, старое `proxy`, локальный `listen`, диагностические файлы, цепочки и неизвестные поля отклоняются.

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

По умолчанию включён автоподбор стратегий с кэшированием по физической сети (до 16 сетей в памяти на время действия плана, без доступа к SSID). Узел стартует с резервной стратегией и продолжает подбор в фоне. При возврате в знакомую сеть первой проверяется ранее успешная стратегия. Чтобы задать одну фиксированную стратегию без автоподбора, укажите `strategy` (нельзя сочетать со `strategies`, `test-urls`, `sni` и `test-dns`):

```yaml
proxies:
  - name: "dpi-fixed"
    type: byedpi
    strategy: "--disorder 1 --auto=torst --tlsrec 1+s"
```

HTTPS-список содержит одну стратегию на строку; пустые строки и строки с `#` пропускаются. В `strategies` поддерживается подстановка `{sni}` (в ручной `strategy` она запрещена — указывайте домен напрямую). Ограничения загрузки такие же, как у списков резольверов ниже.

<details>
<summary>Параметры ByeDPI</summary>

| Параметр | По умолчанию | Описание |
|----------|--------------|----------|
| `udp` | `true` | Пропускать ли UDP-трафик через ByeDPI |
| `strategy` | — | Фиксированная строка аргументов `ciadpi` (отключает автоподбор) |
| `strategies` | `[builtin:byebyeedpi]` | Встроенный набор, inline-стратегии и публичные HTTPS-списки в общем порядке |
| `test-urls` | `[builtin:youtube, builtin:googlevideo]` | Встроенные пресеты (`youtube`, `googlevideo`, `discord`, `social`, `telegram`, `cloudflare`, `general`) и публичные HTTP(S)-адреса для проверки стратегий |
| `sni` | `google.com` | Имя хоста для подстановки `{sni}` |
| `test-dns` | `auto` | Один или список DoH-резолверов, `auto` (DoH из `dns:` профиля → Quad9/Cloudflare/Google → `system`) или `system` |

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

Работает только как CNC-клиент. Замените `<64-hex-key>` ключом сервера из 64 hex-символов. По умолчанию `dns-server: system` (использует первый DNS физической сети Android: `host:53` для IPv4, `[IPv6]:53` для IPv6; при его смене активный зависимый узел перезапускается). Если `transport` не указан, он подбирается автоматически по `provider` (и должен совпадать с сервером). Клиент и сервер должны поддерживать OLC2 и OLVC 5.

Встроен [форк Ghostlane](https://github.com/ghostlane-project/olcrtc). Поддерживаемые провайдеры:

| `provider` | `transport` (по умолчанию) | `room` | Дополнительно |
|---|---|---|---|
| `jitsi` | любой (`datachannel`) | URL или ID комнаты | — |
| `telemost` | любой (`datachannel`) | URL комнаты | — |
| `wbstream` | любой (`datachannel`) | URL комнаты | — |
| `vkcalls` | `vp8channel` или `videochannel` (`vp8channel`) | `https://vk.ru/call/join/<id>` | Ссылка входа в звонок VK; `provider-token` запрещён |
| `mtslink` | только `vp8channel` | `https://my.mts-link.ru/j/<owner>/<event>` | Постоянная встреча МТС Линк |
| `salutejazz` | только `datachannel` | `<code>:<password>` | Код и пароль комнаты SaluteJazz |
| `max` | только `datachannel` | `https://max.ru/joincall/<hash>` | Обязателен `provider-token`: calls session key или calls token MAX |
| `dion` | только `vp8channel` | `https://dion.vc/event/<slug>` | Ссылка на встречу DION, `dion://<slug>` или `<slug>` (требуется гостевой доступ) |
| `ktalk` | только `datachannel` | `https://<space>.ktalk.ru/<room>` | Ссылка на комнату Контур.Толк (гостевой вход) |

Токен передаётся только процессу OlcRTC в приватном конфиге; не публикуйте профиль с ним.
Неподдерживаемое сочетание провайдера и транспорта отклоняется до запуска процесса.

<details>
<summary>Поля и транспорт OlcRTC</summary>

| Параметр | По умолчанию | Описание |
|----------|--------------|----------|
| `provider` | обязателен | `jitsi`, `telemost`, `wbstream`, `salutejazz`, `vkcalls`, `mtslink`, `max`, `dion`, `ktalk` |
| `room` | обязателен | URL или ID комнаты |
| `encryption-key` | обязателен | 256-битный ключ — **ровно 64 hex-символа** |
| `provider-token` | — | Токен сервиса звонков (обязателен для `max`, запрещён для `vkcalls`) |
| `room-channel` | — | Необязательное имя канала внутри комнаты |
| `transport` | зависит от `provider` | `datachannel`, `vp8channel`, `seichannel`, `videochannel` |
| `dns-server` | `system` | `system`, `IP` (порт 53 по умолчанию) или `IP:port` |
| `always-on` | `false` | Если `true` — отключить автосон и держать узел запущенным всегда |
| `transport-options` | — | Параметры видео/SEI-транспорта; для `datachannel` секция запрещена |

Для `vp8channel`: `fps` (30), `batch-size` (64). Для `seichannel`: `fps` (30), `batch-size` (64), `fragment-size` (900, 1–60000), `ack-timeout` (`2s`). Для `videochannel`: `codec` (`qrcode`/`tile`), `width`, `height`, `fps`, `fragment-size` (1–2953 для `qrcode`), `qr-recovery`, `tile-module`, `tile-rs` (по умолчанию `qrcode`, 1920×1080, `qr-recovery: low`; для `tile` — 1080×1080).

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

`domains`, `encryption`, `encryption-key` обязательны, без значений по умолчанию, и должны совпадать с сервером. `none` и `xor` не скрывают содержимое от оператора резольвера. Первый запуск сканирует резольверы и может занять до двух минут.

<details>
<summary>Параметры StormDNS, резольверы и пресеты</summary>

| Параметр | По умолчанию | Описание |
|----------|--------------|----------|
| `domains` | обязателен | Домены, делегированные на сервер StormDNS |
| `encryption` | обязателен | `none`, `xor`, `chacha20`, `aes-128-gcm`, `aes-192-gcm`, `aes-256-gcm` |
| `encryption-key` | обязателен | Общий ключ; должен совпадать с серверным (требуется StormDNS даже при `encryption: none`) |
| `resolvers` | `["system"]` | Резольверы: `system`, `builtin:global`, `builtin:ru`, `builtin:ir`, `builtin:cn`, IP, `IP:port`, CIDR (до 65536 адресов) или публичный `https://` список |
| `preset` | `messenger` | Режим дублирования и сжатия: `messenger` (`lz4`), `balanced` (`lz4`), `bulk` (`zstd`) |
| `startup-mode` | `cached` | `cached` (из кэша), `verified` (из кэша с перепроверкой MTU), `scan` (полное сканирование) |
| `always-on` | `false` | Если `true` — отключить автосон и держать узел запущенным всегда |

Источники `resolvers` раскрываются по порядку; дубликаты удаляются по IP с сохранением первого порта. Допускается не более 32 публичных HTTPS-списков на профиль (без credentials/fragment и локальных адресов сервера загрузки; лимиты: 1 МиБ, 15 с, без редиректов, обновление раз в `24h`, при сбое берётся прежний кэш).

Кэш зависит от резольверов, `domains`, шифрования и версии StormDNS; хранится до 30 дней. Смена системного DNS перезапускает активные зависимые узлы. Поле `udp`, локальные DNS/SOCKS, resolver-файлы и пути логов запрещены.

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

| Параметр | По умолчанию | Допустимые значения |
|----------|--------------|---------------------|
| `server`, `port` | обязательны | IP или домен; порт 1…65535 |
| `password` | обязателен | непустая строка без `\|` и пробелов по краям |
| `tunnel` | `wireguard` | `wireguard` (DTLS), `wireguard-direct` (без DTLS), `raw-ip` |
| `workers` | `9` | 9, 18, …, 54: каждые 9 потоков — отдельный гость VK Teams и звонок |
| `obfs` | `audio` | `audio`, `video`, `unified` (голос и видео отдельными потоками) |
| `udp` | `true` | TCP и UDP работают во всех режимах туннеля |
| `turn-transport` | `udp` | `udp`, `tcp` |
| `turn-servers` | адреса VK | список `host` или `host:port` |
| `turn-port` | порт VK | 1…65535 |
| `dns-server` | `system` | `system`, `IP` (порт 53 по умолчанию) или `IP:port` — резолвер самого qWDTT |
| `always-on` | `false` | Если `true` — отключить автосон и держать узел запущенным всегда |

`port` — порт того листенера сервера, который обслуживает выбранный `tunnel`: `wdtt-server` открывает отдельные сокеты (`-listen` для `wireguard`, `-listen-direct` для `wireguard-direct`, `-listen-raw` для `raw-ip`). Если порт не совпадает с режимом, сервер не отвечает на запрос конфигурации и узел остаётся неподключённым.

Порт TURN выбирается так: порт из `turn-servers` → `turn-port` → порт из ответа VK.

`dns-server` задаёт резолвер, которым qWDTT находит VK и адрес сервера **до** подъёма туннеля. `system` означает DNS физической сети: публичные резолверы на мобильных сетях часто заблокированы, поэтому основным становится DNS оператора, а Яндекс остаётся запасным. Явный `IP` или `IP:port` заменяет его целиком. DNS внутри туннеля профиль не настраивает — его всегда выдаёт сервер.

Ссылки на звонки и вход в аккаунт VK не нужны: qWDTT сам регистрирует гостя VK Teams и создаёт звонок, а креды TURN приходят из ответа VK. Капча решается только нативно, без WebView и без действий пользователя; если подключиться нельзя, узел переходит в недоступность. Кэш кредов VK Teams (`teams-cache`) FlClashM держит рядом с конфигурацией узла, чтобы перезапуск процесса не регистрировал новых гостей. Локальные порты и служебные учётные данные SOCKS5 задаются FlClashM, а не профилем.

### Soar

```yaml
proxies:
  - name: "soar"
    type: soar
    zone: "t.example.com"
    pubkey: "<base64-ed25519-pubkey>"
    resolvers: ["system", "builtin:ru"]
proxy-groups:
  - name: "main"
    type: fallback
    url: "https://example.org/generate_204"
    proxies: ["DIRECT", "soar"]
```

`zone` и `pubkey` обязательны и должны совпадать с `soar-server` (публичный ключ в base64 выводит `soar-server pubkey <key-file>`). Протокол Soar находится в статусе pre-release: версия `soar-server` должна быть совместима с версией Soar в FlClashM. По умолчанию `soar-server` открывает исходящие подключения только на порты `80` и `443` (`-allow-ports`).

| Параметр | По умолчанию | Описание |
|----------|--------------|----------|
| `zone` | обязателен | Домен, делегированный на `soar-server` (до 45 символов) |
| `pubkey` | обязателен | 32-байтный Ed25519 публичный ключ сервера в base64 |
| `resolvers` | `["system"]` | `system`, `builtin:global`, `builtin:ru`, `builtin:ir`, `builtin:cn`, IP, `IP:port`, CIDR или публичный `https://` список |
| `tcp` | `auto` | DNS поверх TCP/53: `auto`, `on`, `only` (только TCP/53), `off` |
| `always-on` | `false` | Если `true` — отключить автосон и держать узел запущенным всегда |

Если в `resolvers` не более 16 явных адресов без `builtin:*`, Soar работает строго через них. При использовании любого `builtin:*` или списков/CIDR на более чем 16 адресов автоматически включается отбор рабочих резолверов (пачками по 16) с локальным кэшем по набору резолверов; пока подтверждено меньше 16 рабочих адресов, клиент может обращаться и ко встроенному публичному списку DNS Soar — эти проверки могут выполняться параллельно с ожиданием ответов от заданных адресов. Смена сети перезапускает зависимые от системного DNS узлы и узлы с автоподбором. Поле `udp`, ручные `discover*`, локальные порты, SOCKS5-реквизиты, пути кэша и логов запрещены.

<a id="lifecycle"></a>

## 😴 Автоматический запуск и сон узлов

По умолчанию дополнительных настроек жизненного цикла в профиле не требуется — FlClashM управляет встроенными узлами автоматически по живому графу маршрутизации mihomo (для любого тяжёлого узла механизм можно отключить полем `always-on: true`):

- **Лёгкие узлы (`naiveproxy`, `byedpi`)** и **тяжёлые узлы с `always-on: true`** запускаются сразу после применения профиля, не уходят в сон и доступны для проверки задержки в интерфейсе.
- **Тяжёлые узлы (`olcrtc`, `stormdns`, `qwdtt`, `soar`)** запускаются только при включённом VPN и только тогда, когда они реально востребованы активными правилами или группами:
  - в `select` запускается только выбранный элемент;
  - в `fallback` узлы пробуждаются последовательно по порядку списка, когда предыдущие участники недоступны (и немедленно при ручном закреплении); при смене сети Android активные `fallback`-группы перепроверяются без ожидания интервала;
  - в `url-test` и `load-balance` узлы запускаются, когда сама группа достижима из активных правил или выбранной ветки `select`;
  - учитываются цепочки `dialer-proxy`, одиночные правила (`MATCH, <узел>`) и режимы `Rule` / `Global` / `Direct` (в `Direct` все тяжёлые узлы засыпают).
- После пробуждения тяжёлого узла FlClashM проверяет его через `url` требующей группы, чтобы mihomo сразу перевёл на него трафик. Если узел перестал быть востребован и на нём нет активных соединений в течение 10 минут, процесс останавливается (`Спит`). При сбое запуска действует нарастающая пауза (`15s` → `5m`), которая сбрасывается при ручном выборе или смене сети.

Публичные HTTPS-списки (`byedpi.strategies`, `stormdns.resolvers`, `soar.resolvers`) и адреса `byedpi.test-urls` допускают только публичные HTTP(S)-адреса без учётных данных и фрагментов; локальные и приватные адреса серверов загрузки отклоняются.

<a id="apps"></a>

## 🎯 Какие приложения идут через VPN

Правила профиля приоритетнее ручных настроек. `include-package` направляет через VPN только указанные приложения, `exclude-package` — все остальные. Выберите один режим. Пустой исходный `include-package: []` или `exclude-package: []` без других источников не создаёт профильного правила: действуют общие настройки.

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

| Формат | Пример | Что означает |
|--------|--------|--------------|
| 🎯 Точное имя | `com.termux` | Точное совпадение пакета |
| ✳️ Маска | `*.yandex.*` | Все приложения Яндекса |
| 🔤 Регулярка | `re:^org\.mozilla\..+$` | Все приложения Mozilla |
| 🚫 Исключение | `!ru.yandex.browser` | Убрать из списка |

`include-package-url` / `exclude-package-url` принимают HTTP(S)-списки: один пакет или селектор на строку. Прежний кэш используется без сети; подписки и списки приложений могут размещаться на приватных серверах. Локальные `include-package-file` / `exclude-package-file` на Android игнорируются с записью в журнал.

```yaml
tun:
  enable: true
  include-package-url: https://example.com/packages.txt
```

При работающем VPN интерфейс показывает правила последнего успешного создания туннеля. Перезагрузка mihomo сама по себе их не меняет. Если снимок недоступен, UI явно показывает декларацию профиля вместо подтверждённого состояния.

## 🛡️ Изоляция приложений внутри туннеля

Системное разграничение доступа Android — первый рубеж. `tun.app-isolation` добавляет вторую проверку внутри клиента: клиент определяет UID и пакеты владельца соединения и сверяет их с политикой доступа VPN.

```yaml
tun:
  app-isolation: balanced
```

| Значение | Поведение |
|---|---|
| `off` | Действует только системное разграничение доступа Android. |
| `balanced` (по умолчанию) | Отклоняет известные запрещённые приложения; пропускает трафик с неизвестным владельцем (включая ICMP, раздачу и рабочий профиль). Если пользовательские и профильные правила доступа приложений не заданы, проверка пропускается без нагрузки. |
| `strict` | Дополнительно отклоняет TCP, UDP и ICMP с неизвестным владельцем. Может нарушить звонки, ping, раздачу VPN и приложения рабочего профиля. |

Приоритет: значение профиля действует, пока вы не заберёте настройку в приложении или не включите переопределение сетевых настроек. Без значения в профиле используется локальная настройка, без неё — `balanced`. Некорректное значение отклоняет компиляцию на Android, когда это значение применяется; исходный YAML профиля не изменяется.

Проверка выполняется до перехвата DNS и маршрутизации и работает со стеками `system`, `mixed` и `gVisor`. Владелец определяется через Android API (Android 10+) или `/proc/net` на старых версиях; для общих UID учитываются все пакеты, решения для UDP кэшируются на короткое время. Несколько критических системных служб ОС исключены.

<a id="headers"></a>

## 🎨 Заголовки подписки

HTTP-ответ подписки содержит YAML в теле и подсказки в заголовках. Поддерживаются `flclashm-*` и совместимые `flclashx-*`; первый префикс приоритетнее. Булевы значения — `true`/`false`.

```text
flclashm-custom: update
flclashm-hex: 5c6bc0:vibrant:pureblack
flclashm-view: proxies.type:tab;proxies.sort:delay;proxies.card:compact;app.board:extended;app.glass:ultra
flclashm-settings: autostart,autoupdate
```

`flclashm-custom: add` применяет `hex`, `widgets` и `settings` при добавлении, `update` — при каждом обновлении; остальные заголовки от него не зависят. `flclashm-settings` применяется, если выключен `overrideProviderSettings`; перечисленные флаги включаются, отсутствующие сбрасываются в `false`. `androidsecure` отключает только mixed-port, не меняя выбор VPN. Поля `flclashm-override` / `flclashx-override` поддерживаются в группе `GLOBAL`, приоритет у первого.

Для текущего или явно выбранного профиля новый формат `view` с ключами `proxies.*` и `app.*` применяется и без `custom`; выбранные пользователем собственные настройки сохраняют приоритет. Для такого профиля заголовки `settings` и `widgets` также применяются напрямую без `custom`. При импорте без выбора профиля флаги `openlogs` и `closeconnections` с `custom: add` откладываются до явного выбора; остальные настройки `add` повторно не применяются. Если переданы оба префикса одного заголовка, целиком выбирается `flclashm-*`, без объединения значений.

<details>
<summary>Справочник заголовков и форматов</summary>

| Заголовок | Значение | Назначение |
|---|---|---|
| `flclashm-newdomain` / `flclashx-newdomain` | имя хоста | Сохраняет новый хост без изменения схемы, порта и пути. При смене хоста автообновление отключается. Проверьте адрес и включите его снова в настройках профиля |
| `flclashm-background` | `URL[,opacity]` | Фон; необязательная видимость изображения 1–100 |
| `flclashm-hex` | `HEX[:variant][:pureblack]` | Цветовая тема |
| `flclashm-widgets` | `list` | Порядок виджетов |
| `flclashm-view` | `key:value;…` | Оформление приложения и страницы узлов |
| `flclashm-special` | `androidsecure,denywidgets,noglobal` | Флаги через запятую: отключить mixed-port на Android, запретить редактирование панели, скрыть global. При наличии заменяет отдельные старые флаги; пустое значение снимает ограничения |
| `flclashm-newboard` | `true/false` | Новая панель |
| `flclashm-denywidgets` | `true/false` | Запрет редактирования дашборда |
| `flclashm-servicename` | `base64` | Название сервиса |
| `flclashm-servicelogo` | `base64(URL)` | Логотип сервиса |
| `flclashm-serverinfo` | `base64` | Имя группы информации о сервере |
| `flclashm-buyplan` | `URL` | Продление подписки |
| `flclashm-buytraffic` | `URL` | Покупка трафика |
| `flclashm-settings` | `autostart,autoupdate,…` | Настройки, разделённые запятой |
| `flclashm-globalmode` | `false` | Скрыть выбор global |
| `flclashm-androidsecure` | `true` | Отключить mixed-port на Android |
| `flclashm-custom` | `add/update` | Когда применять оформление |
| `announce` | `text/base64:…` | Объявление |
| `support-url` | `URL` | Поддержка |
| `profile-update-interval` | целое число часов | Интервал автообновления подписки; положительное значение |
| `x-hwid-max-devices-reached` | `true` | Достигнут лимит устройств |
| `x-hwid-not-supported` | `true` | HWID не поддерживается |

`flclashm-hex`: цвет из 6/8 hex-символов с необязательным `#`, затем вариант Material 3 и `pureblack`. Варианты: `tonalSpot`, `fidelity`, `monochrome`, `neutral`, `vibrant`, `expressive`, `content`, `rainbow`, `fruitSalad`.

Новый формат `flclashm-view` (также `flclashx-view`); пары разделяются `;`, все ключи необязательны:

| Ключ | Допустимые значения |
|------|---------------------|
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

Прежние короткие ключи `type`, `sort`, `layout`, `icon`, `card` также поддерживаются. Для `icon`: `icon`/`standard` → `filled`, `none` → `hidden`; для `card`: `expand` → `loose`, `shrink` → `standard`, `min`/`oneline` → `compact`.

Флаги `flclashm-settings`:

| Флаг | Что включает |
|------|--------------|
| `autostart` | Автоподключение при открытии приложения (`ui.attach`) |
| `autoupdate` | Автоматическую проверку обновлений |
| `autorun` | Запуск приложения при старте системы *(desktop)* |
| `shadowstart` | Тихий (фоновый) запуск |
| `minimize` | Сворачивание в трей при выходе *(desktop)* |
| `openlogs` | Сбор логов |
| `closeconnections` | Закрытие соединений при смене узла |

</details>


QR-код подписки доступен в меню профиля. «Отправить с телефона» открывает
временный приём на две минуты: отсканируйте код браузером телефона в той же
локальной сети и подтвердите полученную ссылку на TV. Уход со страницы закрывает
приём. Кнопка обновления качества IP запрашивает источник заново, обходя кэш.
