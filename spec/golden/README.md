# FlClashM Golden Contract Suite (`spec/golden/`)

Язык-независимый набор эталонных контрактов и сценариев для дифференциальной проверки паритета между эталонным Go-бекендом (`core/backend/**`) и новой Rust-реализацией (`core_rs/**`).

Все фикстуры в этом каталоге проверяются автоматически:
- **Go-эталон:** `core/backend/compile/golden_compile_test.go`, `core/backend/service/golden_service_test.go`, `core/backend/golden_coordinator_test.go` (`nix develop -c make go-check`)
- **Rust-раннер:** `core_rs/crates/flclashm-golden` и `core_rs/crates/flclashm-api/tests/golden_api_v1.rs` (`nix develop -c make rust-check`)

## Структура каталогов

```text
spec/golden/
├── README.md
├── api_v1/           # Проволочные контракты API v1 (63 метода, конверты, ошибки, payload-ы, квитанции)
├── compile/          # Входные профили + настройки + политики -> скомпилированный RuntimePlan и ошибки
│   └── profiles/     # Многострочные YAML-профили (подключаются через profile.textFile)
├── service/          # Сценарии BackendService и совместимость StorageVersion = 1
└── coordinator/      # Сценарии state machine RuntimeCoordinator, demand-политики узлов и событий ОС
```

Все JSON-фикстуры имеют верхнеуровневое поле `"schemaVersion": 1`, уникальный `"id"` и человекочитаемое `"description"`.

## Формат категорий

### 1. `spec/golden/api_v1/`

- **`methods_catalog.json`** — канонический реестр API v1:
  - `apiVersion`, `storageVersion`, `planVersion`, `maxRequestBytes`, `maxOperationIdBytes`
  - `builtinTransports` (6 внешних транспортов)
  - `queries` (25), `runtimeCommands` (6), `applicationCommands` (32) — итого 63 метода
  - `transportErrorCodes` (6), `errorCodes` (11), `receiptStatuses` (5), `platformEventKinds` (4), `backendEventKinds` (2)
- **`envelopes_and_errors.json`** — таблица негативных и граничных запросов уровня JSON-конверта (`raw` / `oversizedBytes`, `closeBefore`, ожидаемые `apiVersion`, `operationId`, `error.code`, `error.errorCode`, `error.message`).
- **`payloads_roundtrip.json`** — эталонные JSON-объекты всех wire-структур (`capabilities`, `snapshot`, `presentation`, `receipts` всех 5 статусов, `backendEvents`, `platformEvents`, `goNullCompat`, `profileGet`, `providerInspect`, `linkSession`, `ipQuality`, `engineCommand`).
- **`receipt_lifecycle_and_conflicts.json`** — пошаговый сценарий диспетчера API v1 (`capabilities`, `snapshot`, `runtime.view`, `settings.get`, `operation.get`, идемпотентный повтор `operationId`, конфликт `operationId` в одном и разных пространствах имён, `operation.cancel`).

### 2. `spec/golden/compile/`

Каждый файл описывает набор кейсов (`cases[]`) компиляции `compile.Input` → `RuntimePlan`:

- `capabilities`: `{ platform, homeDir, profilesDir, selfPackages, installedPackages?, portOffset?, serviceKeyHex? }`
- `generation`: положительный номер поколения плана
- `input`: сериализованный `compile.Input` (`version`, `catalogRevision`, `profile` с `text` или `textFile`, `profiles`, `settings`, `authoring`)
- `expect`:
  - `ok`: проверка полей `RuntimePlan` (`planVersion`, `generation`, `securityVersion`, `profileId`, `testUrl`, `closeConnectionsOnSelect`, `excludeSsids`, `suspendRules`, `diagnostics`, `selectedMap`, `configChecks`, `patchChecks`, `coreStateChecks`, `proxyChecks`, `groupChecks`, `nodeChecks[]` с проверкой `type`, `name`, `host`, `portRange`, `udp`, `alwaysOn`, `requireAuthMetadata`, `metadataEquals`, `fileChecks[]` — `suffix`, `contains`, `notContains`) + проверка `RestorePlan` round-trip, детерминированной повторной компиляции и отсутствия мутации входа.
  - `error`: проверка негативного кейса (`errorCode`, `messageContains`).

Пути внутри `config` / `patch` / `coreState` задаются JSON Pointer-подобным массивом сегментов `path: ["dns", "nameserver"]` с операторами `equals`, `contains`, `absent`, `keyOrder`, `len`.

### 3. `spec/golden/service/`

Сценарии `BackendService` и формата хранения `StorageVersion = 1`:

- `seed`: опциональные предзагруженные документы `profiles.json`, `application-v1.json`, `backend-v1.json`, исходники профилей, фейковый HTTP-ответ и фиксированное время `nowRfc3339`.
- `steps`: упорядоченные действия (`request`, `await`, `awaitRuntime`, `reopen`, `advanceSeconds`, `checkNotices`, `uploadZipBlob`, `inspectBlobZip`, `assertSnapshot`, `assertPresentation`, `assertNotices`, `assertHttpCalls`).

### 4. `spec/golden/coordinator/`

Сценарии конечного автомата `RuntimeCoordinator`:

- `kind: "state_machine"`: последовательные и конкурентные шаги (`submit`, `await`, `cancel`, `blockStep`, `releaseBlock`, `failNextStep`, `reopen`, `notifyPlatform`, `platformTick`, `platformLost`, `advanceSeconds`, `setPlatformState`, `assertSnapshot`, `assertReceipt`, `assertAppliedPayload`, `assertCalls`).
- `kind: "node_demand"`: чистые вектора для `ComputeNodeDemand` (граф маршрутизации `RoutingGraph`, `selectedMap`, `heavy` состояния узлов → ожидаемый map `NodeDemand` с `needed`, `explicit`, `probes`, `pins`) + интеграционный сценарий `ReconcileNodes` (каскад fallback и backoff).

## Инструкция для агентов Волны 2

1. Все фикстуры уже загружаются и валидируются крейтом `core_rs/crates/flclashm-golden`.
2. Для запуска актуальных (неигнорируемых) golden-тестов Rust:
   ```bash
   nix develop -c bash -c 'cd core_rs && cargo test --locked -p flclashm-api -p flclashm-golden'
   ```
3. Тесты паритета модулей Волны 2 в `core_rs/crates/flclashm-golden/tests/suite.rs` помечены явными атрибутами:
   - `#[ignore = "Wave 2: flclashm-compiler full parity (YAML, chains, JS, 6 transports)"]`
   - `#[ignore = "Wave 2: flclashm-service full parity (CRUD, authoring, backup, ipQuality, notices)"]`
   - `#[ignore = "Wave 2: flclashm-coordinator full parity (rollback, node-demand, platform-policy)"]`
4. При реализации соответствующего крейта в Волне 2 подключите его в `flclashm-golden/tests/suite.rs`, снимите соответствующий `#[ignore]` и проверьте 100% совпадение:
   ```bash
   nix develop -c bash -c 'cd core_rs && cargo test --locked -p flclashm-golden'
   ```
5. Не изменяйте существующие golden-фикстуры для «подгонки» под Rust-реализацию: расхождение с фикстурой означает расхождение с Go-эталоном и должно устраняться в Rust (либо осознанно согласовываться и обновляться одновременно в Go и `spec/golden/`).
