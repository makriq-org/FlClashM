#!/usr/bin/env bash
set -euo pipefail

usage() {
  cat <<'EOF'
Usage: tool/build_concord.sh [options] [-- <extra cargo args>]

Cross-compile Concord's Android cdylib (libconcord.so) using the Android NDK.

Options:
  --arch <abi|target>   Target ABI or Rust triple (default: aarch64-linux-android)
                        Supported: arm64 | arm64-v8a | aarch64-linux-android
                                   arm   | armeabi-v7a | armv7-linux-androideabi
                                   amd64 | x86_64 | x86_64-linux-android
  --release             Build with --release and -DNDEBUG for C/C++ dependencies
  --api <level>         Android API level (default: 24)
  --package <name>      Cargo package to build (default: concord-android)
  --out <path>          Copy resulting libconcord.so to <path> (file or directory)
  --ndk <path>          Override Android NDK directory
  -h, --help            Show this help message
EOF
}

repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
concord_dir="${CONCORD_DIR:-$repo_root/third_party/concord}"

arch="aarch64-linux-android"
profile="debug"
api="24"
package="concord-android"
out_path=""
ndk_override=""
extra_args=()

while (($# > 0)); do
  case "$1" in
    --arch)
      arch="${2:?missing value for --arch}"
      shift 2
      ;;
    --release)
      profile="release"
      shift
      ;;
    --api)
      api="${2:?missing value for --api}"
      shift 2
      ;;
    --package)
      package="${2:?missing value for --package}"
      shift 2
      ;;
    --out)
      out_path="${2:?missing value for --out}"
      shift 2
      ;;
    --ndk)
      ndk_override="${2:?missing value for --ndk}"
      shift 2
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    --)
      shift
      extra_args=("$@")
      break
      ;;
    *)
      echo "Unknown argument: $1" >&2
      usage >&2
      exit 2
      ;;
  esac
done

case "$arch" in
  arm64|arm64-v8a|aarch64-linux-android)
    target="aarch64-linux-android"
    clang_prefix="aarch64-linux-android"
    android_abi="arm64-v8a"
    ;;
  arm|armeabi-v7a|armv7-linux-androideabi)
    target="armv7-linux-androideabi"
    clang_prefix="armv7a-linux-androideabi"
    android_abi="armeabi-v7a"
    ;;
  amd64|x86_64|x86_64-linux-android)
    target="x86_64-linux-android"
    clang_prefix="x86_64-linux-android"
    android_abi="x86_64"
    ;;
  *)
    echo "Unsupported Android arch/target: $arch" >&2
    exit 2
    ;;
esac

if [[ ! "$api" =~ ^[1-9][0-9]*$ ]]; then
  echo "Invalid Android API level: $api" >&2
  exit 2
fi

if [[ ! -d "$concord_dir" || ! -f "$concord_dir/Cargo.toml" ]]; then
  echo "Concord submodule not found at $concord_dir. Run: git submodule update --init third_party/concord" >&2
  exit 1
fi
concord_dir="$(cd -- "$concord_dir" && pwd)"

if [[ -n "$ndk_override" ]]; then
  ndk="$ndk_override"
elif [[ -n "${CONCORD_ANDROID_NDK:-}" ]]; then
  ndk="$CONCORD_ANDROID_NDK"
elif [[ -n "${ANDROID_SDK_ROOT:-}" && -d "$ANDROID_SDK_ROOT/ndk/28.2.13676358" ]]; then
  ndk="$ANDROID_SDK_ROOT/ndk/28.2.13676358"
elif [[ -n "${ANDROID_NDK_HOME:-}" ]]; then
  ndk="$ANDROID_NDK_HOME"
elif [[ -n "${ANDROID_NDK:-}" ]]; then
  ndk="$ANDROID_NDK"
else
  echo "Android NDK not found. Enter nix develop or set CONCORD_ANDROID_NDK / ANDROID_NDK_HOME." >&2
  exit 1
fi

if [[ ! -d "$ndk" ]]; then
  echo "Android NDK directory not found: $ndk" >&2
  exit 1
fi
ndk="$(cd -- "$ndk" && pwd)"
if [[ ! -f "$ndk/build/cmake/android.toolchain.cmake" ]]; then
  echo "Android NDK CMake toolchain not found: $ndk/build/cmake/android.toolchain.cmake" >&2
  exit 1
fi

prebuilt_dirs=("$ndk"/toolchains/llvm/prebuilt/*)
if ((${#prebuilt_dirs[@]} == 0)) || [[ ! -d "${prebuilt_dirs[0]}" ]]; then
  echo "NDK LLVM prebuilt toolchain not found under $ndk/toolchains/llvm/prebuilt" >&2
  exit 1
fi
prebuilt="${prebuilt_dirs[0]}"

clang_bin="$prebuilt/bin/${clang_prefix}${api}-clang"
clangxx_bin="$prebuilt/bin/${clang_prefix}${api}-clang++"
ar_bin="$prebuilt/bin/llvm-ar"
ranlib_bin="$prebuilt/bin/llvm-ranlib"

for tool in "$clang_bin" "$clangxx_bin" "$ar_bin" "$ranlib_bin"; do
  if [[ ! -x "$tool" ]]; then
    echo "Required NDK tool not found or not executable: $tool" >&2
    exit 1
  fi
done

if [[ -n "${CARGO_TARGET_DIR:-}" ]]; then
  if [[ "$CARGO_TARGET_DIR" = /* ]]; then
    target_dir="$CARGO_TARGET_DIR"
  else
    target_dir="$PWD/$CARGO_TARGET_DIR"
  fi
  export CARGO_TARGET_DIR="$target_dir"
else
  target_dir="$concord_dir/target"
fi
cmake_dir="$target_dir/cmake"
mkdir -p "$cmake_dir"
toolchain_file="$cmake_dir/${target}-api${api}.toolchain.cmake"
toolchain_content="$(printf 'set(ANDROID_ABI "%s")\nset(ANDROID_PLATFORM "android-%s")\ninclude("%s")\n' \
  "$android_abi" "$api" "$ndk/build/cmake/android.toolchain.cmake")"
if [[ ! -f "$toolchain_file" ]] || [[ "$(cat "$toolchain_file")" != "$toolchain_content" ]]; then
  printf '%s\n' "$toolchain_content" >"$toolchain_file"
fi

target_under="${target//-/_}"
target_upper="${target_under^^}"

export ANDROID_NDK_HOME="$ndk"
export ANDROID_NDK_ROOT="$ndk"
export "CC_${target_under}=$clang_bin"
export "CXX_${target_under}=$clangxx_bin"
export "AR_${target_under}=$ar_bin"
export "RANLIB_${target_under}=$ranlib_bin"
export "CARGO_TARGET_${target_upper}_LINKER=$clang_bin"
rustflags_var="CARGO_TARGET_${target_upper}_RUSTFLAGS"
extra_rustflags="-C link-arg=-Wl,-soname,libconcord.so"
if [[ "$android_abi" == "arm64-v8a" || "$android_abi" == "x86_64" ]]; then
  extra_rustflags="$extra_rustflags -C link-arg=-Wl,-z,max-page-size=16384"
fi
export "${rustflags_var}=${!rustflags_var:+${!rustflags_var} }${extra_rustflags}"
export "CMAKE_TOOLCHAIN_FILE_${target_under}=$toolchain_file"
export "BINDGEN_EXTRA_CLANG_ARGS_${target_under}=--sysroot=${prebuilt}/sysroot --target=${clang_prefix}${api}"
export CLANG_PATH="$clang_bin"
if [[ -f "$prebuilt/lib/libclang.so" ]]; then
  export LIBCLANG_PATH="$prebuilt/lib"
fi
export BORING_BSSL_RUST_CPPLIB="${BORING_BSSL_RUST_CPPLIB:-c++_static}"
export AWS_LC_SYS_NO_JITTER_ENTROPY="${AWS_LC_SYS_NO_JITTER_ENTROPY:-1}"

if [[ -z "${GO:-}" && -n "${FLCLASHM_OLCRTC_GO:-}" && -x "${FLCLASHM_OLCRTC_GO}" ]]; then
  export GO="$FLCLASHM_OLCRTC_GO"
fi

cargo_args=(build --locked --target "$target" -p "$package")
if [[ "$profile" == "release" ]]; then
  cflags_var="CFLAGS_${target_under}"
  cxxflags_var="CXXFLAGS_${target_under}"
  export "${cflags_var}=${!cflags_var:+${!cflags_var} }-DNDEBUG"
  export "${cxxflags_var}=${!cxxflags_var:+${!cxxflags_var} }-DNDEBUG"
  cargo_args+=(--release)
fi
if ((${#extra_args[@]} > 0)); then
  cargo_args+=("${extra_args[@]}")
fi

(
  cd "$concord_dir"
  cargo "${cargo_args[@]}"
)

built_lib="$target_dir/$target/$profile/libconcord.so"
if [[ ! -f "$built_lib" ]]; then
  echo "Expected library was not produced: $built_lib" >&2
  exit 1
fi

if [[ -n "$out_path" ]]; then
  if [[ -d "$out_path" || "$out_path" == */ ]]; then
    mkdir -p "$out_path"
    cp -f "$built_lib" "${out_path%/}/libconcord.so"
    echo "Built ${out_path%/}/libconcord.so"
  else
    mkdir -p "$(dirname -- "$out_path")"
    cp -f "$built_lib" "$out_path"
    echo "Built $out_path"
  fi
else
  echo "Built $built_lib"
fi
