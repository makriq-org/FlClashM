#!/usr/bin/env bash
set -euo pipefail

# Быстрый цикл разработки FlClashM на Android-эмуляторе или устройстве:
# - кэшированная сборка Go-ядра только под один ABI (по умолчанию x86_64/amd64);
# - живая сессия `flutter run` с мгновенным Hot Reload (USR1) и Hot Restart (USR2).

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"
STATE_DIR="$PROJECT_ROOT/.build/dev-emu"
PID_FILE="$STATE_DIR/flutter.pid"
PID_META_FILE="$STATE_DIR/flutter.meta"
LOG_FILE="$STATE_DIR/flutter.log"
DEVICE_FILE="$STATE_DIR/device"
VENDOR_STAMP="$STATE_DIR/vendor.sha256"
REQUIRED_RUNTIME_LIBS=(
  libflclashm_byedpi.so
  libflclashm_naiveproxy.so
  libflclashm_olcrtc.so
  libflclashm_qwdtt.so
  libflclashm_soar.so
  libflclashm_stormdns.so
)

usage() {
  cat <<'EOF'
Использование:
  bash tool/dev_emu.sh core [--arch amd64|arm64|arm] [--force-vendor]
  bash tool/dev_emu.sh start [--device <id>] [--background] [--rebuild-core] [-- <flutter args>]
  bash tool/dev_emu.sh reload
  bash tool/dev_emu.sh restart
  bash tool/dev_emu.sh status
  bash tool/dev_emu.sh logs [lines]
  bash tool/dev_emu.sh stop
EOF
}

die() {
  echo "dev_emu: $*" >&2
  exit 1
}

read_core_version() {
  local version
  version="$(sed -n "s/^const String kCoreVersionFromSource = '\(.*\)';$/\1/p" "$PROJECT_ROOT/lib/core_version.dart")"
  [[ -n "$version" ]] || die "Не удалось прочитать kCoreVersionFromSource из lib/core_version.dart"
  printf '%s\n' "$version"
}

read_stormdns_sha256() {
  local abi="$1"
  local sha
  sha="$(awk -v abi="$abi" '
    $0 ~ "'"'"'" abi "'"'"':" { in_block = 1 }
    in_block && /sha256:/ {
      if (match($0, /'\''([0-9a-f]{64})'\''/, m)) {
        print m[1]
        exit
      }
    }
  ' "$PROJECT_ROOT/lib/product/runtime/stormdns_release.dart")"
  [[ -n "$sha" ]] || die "Не найден stormDNS SHA-256 для ABI $abi"
  printf '%s\n' "$sha"
}

resolve_ndk_root() {
  local ndk_root="${ANDROID_NDK:-${ANDROID_NDK_HOME:-}}"
  if [[ -z "$ndk_root" ]]; then
    local sdk_root="${ANDROID_SDK_ROOT:-${ANDROID_HOME:-}}"
    [[ -n "$sdk_root" ]] || die "Не заданы ANDROID_NDK / ANDROID_SDK_ROOT"
    ndk_root="$(find "$sdk_root/ndk" -maxdepth 1 -mindepth 1 -type d 2>/dev/null | sort -V | tail -n 1)"
  fi
  [[ -d "$ndk_root" ]] || die "Каталог NDK не найден: $ndk_root"
  printf '%s\n' "$ndk_root"
}

resolve_ndk_bin() {
  local ndk_root
  ndk_root="$(resolve_ndk_root)"
  local bin_dir
  bin_dir="$(find "$ndk_root/toolchains/llvm/prebuilt" -maxdepth 2 -mindepth 2 -type d -name bin 2>/dev/null | head -n 1)"
  [[ -d "$bin_dir" ]] || die "Не найден LLVM prebuilt/bin внутри NDK: $ndk_root"
  printf '%s\n' "$bin_dir"
}

vendor_fingerprint() {
  (
    cd "$PROJECT_ROOT"
    {
      sha256sum core/go.mod core/go.sum tool/prepare_core.sh
      find tool/patches -maxdepth 1 -type f | LC_ALL=C sort | xargs -r sha256sum
    } | sha256sum | awk '{print $1}'
  )
}

ensure_vendor_ready() {
  local force="${1:-0}"
  mkdir -p "$STATE_DIR"
  local current_hash
  current_hash="$(vendor_fingerprint)"
  if [[ "$force" != "1" && -d "$PROJECT_ROOT/core/vendor" && -f "$VENDOR_STAMP" ]]; then
    if [[ "$(cat "$VENDOR_STAMP")" == "$current_hash" ]]; then
      echo "dev_emu: core/vendor актуален (пропускаем prepare_core.sh)"
      return 0
    fi
  fi
  echo "dev_emu: обновляем core/vendor и патчи..."
  bash "$PROJECT_ROOT/tool/prepare_core.sh"
  printf '%s\n' "$current_hash" > "$VENDOR_STAMP"
}

ensure_runtime_assets_for_abi() {
  local abi="$1"
  local jni_dir="$PROJECT_ROOT/android/app/src/main/jniLibs/$abi"
  local missing=0
  local lib
  for lib in "${REQUIRED_RUNTIME_LIBS[@]}"; do
    if [[ ! -f "$jni_dir/$lib" ]]; then
      missing=1
      break
    fi
  done
  if [[ "$missing" == "0" ]]; then
    return 0
  fi
  echo "dev_emu: синхронизируем внешние транспорты (runtime-assets)..."
  (cd "$PROJECT_ROOT" && dart setup.dart android --out runtime-assets)
}

arch_to_meta() {
  # Возвращает: ABI GOARCH GOARM TOOLCHAIN TARGET_PLATFORM
  case "$1" in
    amd64|x86_64|android-x64)
      echo "x86_64 amd64 - x86_64-linux-android21-clang android-x64"
      ;;
    arm64|arm64-v8a|android-arm64)
      echo "arm64-v8a arm64 - aarch64-linux-android21-clang android-arm64"
      ;;
    arm|armeabi-v7a|android-arm)
      echo "armeabi-v7a arm 7 armv7a-linux-androideabi21-clang android-arm"
      ;;
    *)
      die "Неизвестная архитектура: $1 (ожидается amd64, arm64 или arm)"
      ;;
  esac
}

cmd_core() {
  local arch="amd64"
  local force_vendor="0"
  while [[ $# -gt 0 ]]; do
    case "$1" in
      --arch)
        [[ $# -ge 2 ]] || die "Отсутствует значение для --arch"
        arch="$2"
        shift 2
        ;;
      --force-vendor)
        force_vendor="1"
        shift
        ;;
      *)
        die "Неизвестный аргумент core: $1"
        ;;
    esac
  done

  local abi goarch goarm toolchain _platform
  read -r abi goarch goarm toolchain _platform <<<"$(arch_to_meta "$arch")"

  ensure_runtime_assets_for_abi "$abi"
  ensure_vendor_ready "$force_vendor"

  local ndk_root ndk_bin core_version stormdns_sha goroot gomodcache pidfd_src overlay_dir
  ndk_root="$(resolve_ndk_root)"
  ndk_bin="$(resolve_ndk_bin)"
  core_version="$(read_core_version)"
  stormdns_sha="$(read_stormdns_sha256 "$abi")"

  local go_toolchain_env=""
  goroot="$(cd "$PROJECT_ROOT/core" && go env GOROOT)"
  gomodcache="$(cd "$PROJECT_ROOT/core" && go env GOMODCACHE)"
  # go build -overlay запрещает подмену файлов внутри GOMODCACHE (авто-скачанный toolchain).
  if [[ -n "$gomodcache" && "$goroot" == "$gomodcache"* ]]; then
    go_toolchain_env="local"
    goroot="$(cd "$PROJECT_ROOT/core" && GOTOOLCHAIN=local go env GOROOT)"
  fi
  pidfd_src="$goroot/src/os/pidfd_linux.go"
  [[ -f "$pidfd_src" ]] || die "Не найден $pidfd_src"

  overlay_dir="$(mktemp -d "${TMPDIR:-/tmp}/flclashm-go-overlay-XXXXXX")"
  # shellcheck disable=SC2064
  trap "rm -rf '$overlay_dir'" RETURN

  # Тот же обход pidfd для Android, что в setup.dart.
  awk '
    /func checkPidfd\(\) error \{/ && !done {
      print $0
      print "\tif runtime.GOOS == \"android\" { return syscall.ENOSYS }"
      done = 1
      next
    }
    { print }
    END { if (!done) exit 1 }
  ' "$pidfd_src" > "$overlay_dir/pidfd_linux.go" || die "Не удалось пропатчить pidfd_linux.go"

  cat > "$overlay_dir/overlay.json" <<EOF
{"Replace":{"$pidfd_src":"$overlay_dir/pidfd_linux.go"}}
EOF

  local out_dir="$PROJECT_ROOT/libclash/android/$abi"
  local inc_dir="$PROJECT_ROOT/libclash/android/includes/$abi"
  mkdir -p "$out_dir" "$inc_dir"

  echo "dev_emu: собираем libconcord.so для $abi..."
  bash "$PROJECT_ROOT/tool/build_concord.sh" \
    --arch "$abi" \
    --ndk "$ndk_root" \
    --release \
    --out "$out_dir/libconcord.so"

  local tmp_so="$overlay_dir/libclash.so"
  local tmp_h="$overlay_dir/libclash.h"
  local ldflags="-w -s -X main.coreVersion=$core_version -X core/backend/compile.stormDNSBinarySHA256=$stormdns_sha"

  echo "dev_emu: собираем libclash.so для $abi..."
  (
    cd "$PROJECT_ROOT/core"
    export GOOS=android
    export GOARCH="$goarch"
    export CGO_ENABLED=1
    export CC="$ndk_bin/$toolchain"
    export CFLAGS="-O2 -Werror"
    if [[ -n "$go_toolchain_env" ]]; then
      export GOTOOLCHAIN="$go_toolchain_env"
    fi
    if [[ "$goarm" != "-" ]]; then
      export GOARM="$goarm"
    else
      unset GOARM || true
    fi
    go build \
      "-overlay=$overlay_dir/overlay.json" \
      -mod=vendor \
      "-ldflags=$ldflags" \
      -buildmode=c-shared \
      -o "$tmp_so"
  )

  # Обновляем .so атомарно и не трогаем .h, если он не изменился (экономим пересборку CMake).
  mv "$tmp_so" "$out_dir/libclash.so"
  if [[ -f "$tmp_h" ]]; then
    if [[ ! -f "$inc_dir/libclash.h" ]] || ! cmp -s "$tmp_h" "$inc_dir/libclash.h"; then
      mv "$tmp_h" "$inc_dir/libclash.h"
      echo "dev_emu: обновлён заголовок $inc_dir/libclash.h"
    fi
  fi
  echo "dev_emu: готово -> libclash/android/$abi/{libclash.so,libconcord.so}"
  rm -rf "$overlay_dir"
  trap - RETURN
}

resolve_device() {
  local explicit="${1:-${FLCLASHM_EMU_DEVICE:-}}"
  if [[ -n "$explicit" ]]; then
    printf '%s\n' "$explicit"
    return 0
  fi

  local devices=()
  while IFS= read -r serial; do
    [[ -n "$serial" ]] && devices+=("$serial")
  done < <(adb devices | awk 'NR>1 && $2=="device" {print $1}')

  if [[ ${#devices[@]} -eq 0 ]]; then
    die "Не найдено подключённых Android-устройств или эмуляторов (adb devices пуст)."
  fi
  if [[ ${#devices[@]} -eq 1 ]]; then
    printf '%s\n' "${devices[0]}"
    return 0
  fi

  local emulators=()
  for serial in "${devices[@]}"; do
    [[ "$serial" == emulator-* ]] && emulators+=("$serial")
  done
  if [[ ${#emulators[@]} -eq 1 ]]; then
    printf '%s\n' "${emulators[0]}"
    return 0
  fi

  die "Найдено несколько устройств (${devices[*]}). Укажите --device <id> или FLCLASHM_EMU_DEVICE."
}

process_start_id() {
  local pid="$1"
  if [[ -r "/proc/$pid/stat" ]]; then
    # Поле 22 (starttime) в /proc/<pid>/stat — 20-е поле после закрывающей ')'.
    awk '{
      idx = match($0, /\)[^)]*$/)
      if (idx == 0) exit 1
      rest = substr($0, idx + 2)
      split(rest, f, /[[:space:]]+/)
      if (f[20] == "") exit 1
      print f[20]
    }' "/proc/$pid/stat" 2>/dev/null && return 0
  fi
  ps -o lstart= -p "$pid" 2>/dev/null | sed 's/^[[:space:]]*//;s/[[:space:]]*$//'
}

process_matches_identity() {
  local pid="$1"
  local expected_start="$2"
  [[ "$pid" =~ ^[0-9]+$ && -n "$expected_start" ]] || return 1
  kill -0 "$pid" 2>/dev/null || return 1
  local current_start
  current_start="$(process_start_id "$pid" || true)"
  [[ -n "$current_start" && "$current_start" == "$expected_start" ]]
}

record_process_identity() {
  local pid="$1"
  local start_id="${2:-$(process_start_id "$pid" || true)}"
  if [[ -n "$start_id" ]]; then
    printf '%s\t%s\n' "$pid" "$start_id" > "$PID_META_FILE"
  fi
}

clear_session_files() {
  rm -f "$PID_FILE" "$PID_META_FILE"
}

terminate_pid() {
  local pid="$1"
  local expected_start="$2"
  process_matches_identity "$pid" "$expected_start" || return 0
  kill -TERM "$pid" 2>/dev/null || true
  for _ in $(seq 1 20); do
    if ! process_matches_identity "$pid" "$expected_start"; then
      return 0
    fi
    sleep 0.25
  done
  if process_matches_identity "$pid" "$expected_start"; then
    kill -KILL "$pid" 2>/dev/null || true
  fi
}

is_running() {
  [[ -f "$PID_FILE" ]] || return 1
  local pid
  pid="$(cat "$PID_FILE" 2>/dev/null || true)"
  if [[ ! "$pid" =~ ^[0-9]+$ ]] || [[ ! -f "$PID_META_FILE" ]]; then
    clear_session_files
    return 1
  fi
  local saved_pid saved_start
  IFS=$'\t' read -r saved_pid saved_start < "$PID_META_FILE" || true
  if [[ -z "$saved_pid" || "$saved_pid" != "$pid" ]] || ! process_matches_identity "$pid" "$saved_start"; then
    clear_session_files
    return 1
  fi
  return 0
}

cmd_stop() {
  if ! is_running; then
    clear_session_files
    echo "dev_emu: активная сессия flutter run не найдена"
    return 0
  fi
  local saved_pid saved_start
  IFS=$'\t' read -r saved_pid saved_start < "$PID_META_FILE"
  echo "dev_emu: останавливаем flutter run (PID $saved_pid)..."
  terminate_pid "$saved_pid" "$saved_start"
  clear_session_files
  echo "dev_emu: остановлено"
}

cmd_start() {
  local device=""
  local background="0"
  local rebuild_core="0"
  local extra_args=()

  while [[ $# -gt 0 ]]; do
    case "$1" in
      --device)
        [[ $# -ge 2 ]] || die "Отсутствует значение для --device"
        device="$2"
        shift 2
        ;;
      --background)
        background="1"
        shift
        ;;
      --rebuild-core)
        rebuild_core="1"
        shift
        ;;
      --)
        shift
        extra_args+=("$@")
        break
        ;;
      *)
        die "Неизвестный аргумент start: $1"
        ;;
    esac
  done

  device="$(resolve_device "$device")"
  local device_abi abi _goarch _goarm _toolchain _target_platform
  device_abi="$(adb -s "$device" shell getprop ro.product.cpu.abi | tr -d '\r\n')"
  [[ -n "$device_abi" ]] || die "Не удалось определить ABI устройства $device"
  read -r abi _goarch _goarm _toolchain _target_platform <<<"$(arch_to_meta "$device_abi")"

  if [[ "$rebuild_core" == "1" || ! -f "$PROJECT_ROOT/libclash/android/$abi/libclash.so" || ! -f "$PROJECT_ROOT/libclash/android/$abi/libconcord.so" ]]; then
    cmd_core --arch "$abi"
  else
    ensure_runtime_assets_for_abi "$abi"
  fi

  mkdir -p "$STATE_DIR"
  if is_running; then
    cmd_stop
  fi
  clear_session_files

  local core_version
  core_version="$(read_core_version)"
  printf '%s\n' "$device" > "$DEVICE_FILE"

  local cmd=(
    flutter run
    -d "$device"
    --pid-file "$PID_FILE"
    "--dart-define=APP_ENV=pre"
    "--dart-define=CORE_VERSION=$core_version"
  )
  if [[ ${#extra_args[@]} -gt 0 ]]; then
    cmd+=("${extra_args[@]}")
  fi

  if [[ "$background" == "0" ]]; then
    # Убираем старый лог от прошлых фоновых запусков, чтобы reload не читал его.
    rm -f "$LOG_FILE"
    record_process_identity "$$"
    echo "dev_emu: запускаем flutter run на $device ($abi)"
    cd "$PROJECT_ROOT"
    exec "${cmd[@]}"
  fi

  echo "dev_emu: запускаем flutter run в фоне на $device ($abi)..."
  : > "$LOG_FILE"
  cd "$PROJECT_ROOT"
  nohup "${cmd[@]}" > "$LOG_FILE" 2>&1 < /dev/null &
  local bg_pid=$!
  local bg_start_id
  bg_start_id="$(process_start_id "$bg_pid" || true)"
  record_process_identity "$bg_pid" "$bg_start_id"
  local recorded_pid=""
  local recorded_start_id=""

  cleanup_failed_start() {
    terminate_pid "$bg_pid" "$bg_start_id"
    if [[ -n "$recorded_pid" && "$recorded_pid" != "$bg_pid" && -n "$recorded_start_id" ]]; then
      terminate_pid "$recorded_pid" "$recorded_start_id"
    fi
    clear_session_files
  }

  trap 'cleanup_failed_start; exit 130' INT TERM

  # Ждём, пока flutter run запишет PID и сообщит о готовности (или упадёт).
  local waited=0
  while [[ $waited -lt 360 ]]; do
    local pid=""
    if [[ -f "$PID_FILE" ]]; then
      pid="$(cat "$PID_FILE" 2>/dev/null || true)"
      if [[ "$pid" =~ ^[0-9]+$ ]]; then
        if [[ "$pid" != "$recorded_pid" ]]; then
          recorded_pid="$pid"
          if [[ "$pid" == "$bg_pid" ]]; then
            recorded_start_id="$bg_start_id"
          else
            recorded_start_id="$(process_start_id "$pid" || true)"
          fi
          record_process_identity "$recorded_pid" "$recorded_start_id"
        fi
        if process_matches_identity "$recorded_pid" "$recorded_start_id"; then
          if grep -qE 'Flutter run key commands\.|A Dart VM Service|An Observatory debugger' "$LOG_FILE" 2>/dev/null; then
            trap - INT TERM
            echo "dev_emu: готово (PID $recorded_pid, устройство $device, лог $LOG_FILE)"
            return 0
          fi
        else
          trap - INT TERM
          cleanup_failed_start
          echo "dev_emu: flutter run завершился с ошибкой. Последние строки лога:" >&2
          tail -n 60 "$LOG_FILE" >&2
          exit 1
        fi
      elif [[ -n "$pid" ]]; then
        trap - INT TERM
        cleanup_failed_start
        echo "dev_emu: flutter run записал некорректный PID ($pid). Последние строки лога:" >&2
        tail -n 60 "$LOG_FILE" >&2
        exit 1
      fi
    elif ! process_matches_identity "$bg_pid" "$bg_start_id"; then
      trap - INT TERM
      cleanup_failed_start
      echo "dev_emu: flutter run завершился до создания PID-файла. Последние строки лога:" >&2
      tail -n 60 "$LOG_FILE" >&2
      exit 1
    fi
    sleep 0.5
    waited=$((waited + 1))
  done

  trap - INT TERM
  cleanup_failed_start
  echo "dev_emu: таймаут ожидания старта flutter run. Последние строки лога:" >&2
  tail -n 60 "$LOG_FILE" >&2
  exit 1
}

send_reload_signal() {
  local sig="$1"
  local label="$2"
  local pattern="$3"

  is_running || die "flutter run не запущен. Сначала выполните: bash tool/dev_emu.sh start --background"
  local pid saved_start
  IFS=$'\t' read -r pid saved_start < "$PID_META_FILE"

  local start_line=0
  if [[ -f "$LOG_FILE" ]]; then
    start_line="$(wc -l < "$LOG_FILE")"
  fi

  process_matches_identity "$pid" "$saved_start" || {
    clear_session_files
    die "Процесс flutter run (PID $pid) уже завершился или сменился."
  }
  kill "-$sig" "$pid"

  if [[ ! -f "$LOG_FILE" ]]; then
    echo "dev_emu: сигнал $sig ($label) отправлен процессу $pid, подтверждение не получено (лога нет). Проверьте вывод flutter run." >&2
    return 1
  fi

  local error_pattern='Hot reload was rejected:|Reload rejected|Hot restart failed|Try again after fixing|Error:'
  local waited=0
  while [[ $waited -lt 60 ]]; do
    local delta
    delta="$(tail -n +"$((start_line + 1))" "$LOG_FILE" 2>/dev/null || true)"
    if printf '%s\n' "$delta" | grep -qE "$error_pattern"; then
      printf '%s\n' "$delta" >&2
      return 1
    fi
    if printf '%s\n' "$delta" | grep -qE "$pattern"; then
      printf '%s\n' "$delta"
      return 0
    fi
    sleep 0.25
    waited=$((waited + 1))
  done

  echo "dev_emu: подтверждение $label не получено (PID $pid), последние строки лога:" >&2
  tail -n +"$((start_line + 1))" "$LOG_FILE" 2>/dev/null || true
  return 1
}

cmd_status() {
  if is_running; then
    local pid device
    pid="$(cat "$PID_FILE")"
    device="$(cat "$DEVICE_FILE" 2>/dev/null || echo unknown)"
    echo "dev_emu: работает (PID $pid, устройство $device, лог $LOG_FILE)"
  else
    echo "dev_emu: не запущен"
    return 1
  fi
}

cmd_logs() {
  local lines="${1:-60}"
  [[ -f "$LOG_FILE" ]] || die "Лог не найден: $LOG_FILE"
  tail -n "$lines" "$LOG_FILE"
}

main() {
  local subcmd="${1:-}"
  if [[ -z "$subcmd" ]]; then
    usage
    exit 64
  fi
  shift
  case "$subcmd" in
    core) cmd_core "$@" ;;
    start) cmd_start "$@" ;;
    reload) send_reload_signal USR1 "Hot Reload" 'Reloaded [0-9]+ of [0-9]+ libraries' ;;
    restart) send_reload_signal USR2 "Hot Restart" 'Restarted application' ;;
    status) cmd_status ;;
    logs) cmd_logs "$@" ;;
    stop) cmd_stop ;;
    -h|--help|help) usage ;;
    *)
      usage >&2
      die "Неизвестная команда: $subcmd"
      ;;
  esac
}

main "$@"
