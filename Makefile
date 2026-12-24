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
	cd core_rs && cargo check --locked --target aarch64-linux-android -p flclashm-android
	cd core_rs && cargo check --locked --target armv7-linux-androideabi -p flclashm-android
	cd core_rs && cargo check --locked --target x86_64-linux-android -p flclashm-android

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
