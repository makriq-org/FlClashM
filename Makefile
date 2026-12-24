.PHONY: deps generate dev install-dev dev-core dev-emu dev-emu-bg dev-reload dev-restart dev-stop \
	test analyze analyze-app boundaries actions-pinning release-contract check go-check rust-check \
	release clean cleanLocal android_arm64 android_app \
	android_stable android_arm64_core
.NOTPARALLEL: check

ANALYZE_PATHS := lib/database lib/product test/product test/tool \
	tool/check_product_boundaries.dart \
	tool/generate_flutter.dart \
	tool/check_actions_pinning.dart \
	tool/check_release_continuity.dart \
	tool/check_android_release_artifacts.dart \
	tool/check_android_release_signing.dart \
	tool/write_release_metadata.dart \
	tool/write_app_update_manifest.dart \
	tool/release_contract.dart \
	setup.dart lib/common/constant.dart lib/core_version.dart

deps:
	flutter pub get

generate: deps
	dart run tool/generate_flutter.dart build

dev: deps
	dart ./setup.dart android --arch arm64 --out core
	flutter build apk --debug --target-platform android-arm64

install-dev: dev
	adb install -r build/app/outputs/flutter-apk/app-debug.apk

dev-core:
	bash tool/dev_emu.sh core --arch $(or $(ARCH),amd64)

dev-emu:
	bash tool/dev_emu.sh start

dev-emu-bg:
	bash tool/dev_emu.sh start --background

dev-reload:
	bash tool/dev_emu.sh reload

dev-restart:
	bash tool/dev_emu.sh restart

dev-stop:
	bash tool/dev_emu.sh stop

test:
	flutter test test/product test/tool test/upstream_ui

analyze:
	flutter analyze --fatal-infos $(ANALYZE_PATHS)

analyze-app:
	flutter analyze --no-fatal-infos --no-fatal-warnings lib

boundaries:
	dart tool/check_product_boundaries.dart

actions-pinning:
	dart tool/check_actions_pinning.dart

release-contract:
	dart tool/check_release_continuity.dart

check: deps boundaries actions-pinning release-contract test analyze-app analyze

go-check:
	bash tool/prepare_core.sh
	GOFLAGS=-mod=vendor bash tool/check_byedpi.sh
	cd core && test -z "$$(gofmt -l backend)"
	cd core && GOFLAGS=-mod=vendor go vet ./...
	cd core && GOFLAGS=-mod=vendor CGO_ENABLED=0 go build ./...
	cd core && GOFLAGS=-mod=vendor CGO_ENABLED=0 go test .
	cd core && GOFLAGS=-mod=vendor CGO_ENABLED=1 go test -race ./...
	cd tool/soar_client && test -z "$$(gofmt -l .)"
	cd tool/soar_client && go vet ./...
	cd tool/soar_client && go test -race ./...

rust-check:
	bash -n tool/build_concord.sh
	cd core_rs && cargo-fmt --all -- --check
	cd core_rs && cargo-clippy --locked --workspace --all-targets -- -D warnings
	cd core_rs && cargo test --locked --workspace
	@bash -euo pipefail -c ' \
	ndk="$${ANDROID_NDK_HOME:-$${ANDROID_NDK_LATEST_HOME:-$${ANDROID_NDK_ROOT:-$${ANDROID_NDK:-}}}}"; \
	if [ -z "$$ndk" ] && [ -d "$${ANDROID_SDK_ROOT:-$${ANDROID_HOME:-/usr/local/lib/android/sdk}}/ndk" ]; then \
		ndk="$$(ls -1d "$${ANDROID_SDK_ROOT:-$${ANDROID_HOME:-/usr/local/lib/android/sdk}}"/ndk/* 2>/dev/null | sort -V | tail -n1)"; \
	fi; \
	if [ -z "$$ndk" ] || [ ! -d "$$ndk/toolchains/llvm/prebuilt" ]; then \
		echo "Android NDK not found (set ANDROID_NDK_HOME or ANDROID_NDK_LATEST_HOME)" >&2; \
		exit 1; \
	fi; \
	prebuilt="$$(ls -1d "$$ndk"/toolchains/llvm/prebuilt/* | head -n1)"; \
	for spec in \
		"aarch64-linux-android:aarch64-linux-android:aarch64_linux_android" \
		"armv7-linux-androideabi:armv7a-linux-androideabi:armv7_linux_androideabi" \
		"x86_64-linux-android:x86_64-linux-android:x86_64_linux_android"; do \
		IFS=: read -r target prefix under <<< "$$spec"; \
		( \
			cd core_rs; \
			unset CPATH C_INCLUDE_PATH CPLUS_INCLUDE_PATH NIX_CFLAGS_COMPILE; \
			export "CC_$${under}=$$prebuilt/bin/$${prefix}24-clang"; \
			export "AR_$${under}=$$prebuilt/bin/llvm-ar"; \
			export "CLANG_PATH=$$prebuilt/bin/$${prefix}24-clang"; \
			if [ -f "$$prebuilt/lib/libclang.so" ]; then \
				export "LIBCLANG_PATH=$$prebuilt/lib"; \
			fi; \
			export "BINDGEN_EXTRA_CLANG_ARGS_$${under}=--sysroot=$$prebuilt/sysroot --target=$${prefix}24"; \
			cargo check --locked --target "$$target" -p flclashm-android; \
		); \
	done'

release: deps
	@test -f android/app/keystore.jks || { \
		echo "Не найден android/app/keystore.jks" >&2; exit 1; \
	}
	@grep -q '^storePassword=' android/local.properties && \
		grep -q '^keyAlias=' android/local.properties && \
		grep -q '^keyPassword=' android/local.properties || { \
		echo "В android/local.properties не заданы параметры подписи" >&2; exit 1; \
	}
	dart ./setup.dart android --env stable
	dart tool/check_android_release_signing.dart dist/*.apk dist/*.aab

clean:
	rm -rf dist build

android_arm64: deps
	dart ./setup.dart android --arch arm64
android_app: deps
	dart ./setup.dart android
android_stable: deps
	dart ./setup.dart android --env stable
android_arm64_core: deps
	dart ./setup.dart android --arch arm64 --out core
cleanLocal: clean
