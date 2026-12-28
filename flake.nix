{
  description = "FlClashM Android development environment";

  inputs.nixpkgs.url =
    "github:NixOS/nixpkgs/6510408d147d8c5e6d76043e899e9251756f6a75";
  inputs.nixpkgsGo.url =
    "github:NixOS/nixpkgs/6510408d147d8c5e6d76043e899e9251756f6a75";
  inputs.rust-overlay = {
    url = "github:oxalica/rust-overlay";
    inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs = { nixpkgs, nixpkgsGo, rust-overlay, ... }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs {
        inherit system;
        overlays = [ rust-overlay.overlays.default ];
        config = {
          allowUnfree = true;
          android_sdk.accept_license = true;
        };
      };
      goPkgs = import nixpkgsGo { inherit system; };
      rustToolchain = pkgs.rust-bin.stable."1.100.0".default.override {
        extensions = [
          "clippy"
          "rustfmt"
          "rust-src"
        ];
        targets = [
          "x86_64-unknown-linux-gnu"
          "aarch64-linux-android"
          "armv7-linux-androideabi"
          "x86_64-linux-android"
        ];
      };
      # Keep the release toolchain pristine: nixpkgs Go patches net/mime with
      # store paths, changing the Android binaries and their pinned digests.
      olcrtcGo = pkgs.stdenvNoCC.mkDerivation {
        pname = "olcrtc-go-official";
        version = "1.27.3";
        src = pkgs.fetchurl {
          url = "https://dl.google.com/go/go1.27.3.linux-amd64.tar.gz";
          hash = "sha256-Ze+8gP3B+izSYxytW0gXd6aOhyXzTon1D8ascU43m0A=";
        };
        dontConfigure = true;
        dontBuild = true;
        dontFixup = true;
        installPhase = ''
          mkdir -p "$out/share/go" "$out/bin"
          cp -r . "$out/share/go/"
          ln -s "$out/share/go/bin/go" "$out/bin/go"
        '';
      };
      android = pkgs.androidenv.composeAndroidPackages {
        platformVersions = [ "34" "35" "36" "37.0" ];
        buildToolsVersions = [ "35.0.0" "36.0.0" "37.0.0" ];
        cmakeVersions = [ "3.22.1" ];
        includeNDK = true;
        # Runtime binaries keep their reproducible NDK pin; Flutter JNI uses 28.2.
        ndkVersions = [ "28.0.13004108" "28.2.13676358" ];
      };
      androidSdk = android.androidsdk;
      sdkRoot = "${androidSdk}/libexec/android-sdk";
    in
    {
      devShells.${system}.default = pkgs.mkShell {
        packages = with pkgs; [
          flutter
          jdk17
          goPkgs.go_1_27
          rustToolchain
          bash
          git
          patch
          android-tools
          gnumake
          cmake
          ninja
          pkg-config
          clang
          llvmPackages.libclang
          perl
          nasm
          curl
          cacert
          unzip
          zip
          xz
          gnused
          gnugrep
          findutils
          coreutils
          which
        ];

        ANDROID_HOME = sdkRoot;
        ANDROID_SDK_ROOT = sdkRoot;
        ANDROID_NDK = "${sdkRoot}/ndk/28.0.13004108";
        ANDROID_NDK_HOME = "${sdkRoot}/ndk/28.0.13004108";
        # Concord's tsnet build script also checks the exact Go toolchain on Linux.
        GO = "${olcrtcGo}/bin/go";
        FLCLASHM_OLCRTC_GO = "${olcrtcGo}/bin/go";
        JAVA_HOME = "${pkgs.jdk17.home}";
        LIBCLANG_PATH = "${pkgs.llvmPackages.libclang.lib}/lib";
        AWS_LC_SYS_NO_JITTER_ENTROPY = "1";
        SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
        GRADLE_OPTS =
          "-Dorg.gradle.project.android.aapt2FromMavenOverride=${sdkRoot}/build-tools/37.0.0/aapt2";

        shellHook = ''
          if [[ -d android ]]; then
            local_properties=android/local.properties
            touch "$local_properties"

            set_local_property() {
              local key="$1"
              local value="$2"
              if grep -q "^''${key}=" "$local_properties"; then
                sed -i "s|^''${key}=.*|''${key}=''${value}|" "$local_properties"
              else
                printf '%s=%s\n' "$key" "$value" >> "$local_properties"
              fi
            }

            set_local_property sdk.dir "$ANDROID_SDK_ROOT"
            set_local_property flutter.sdk "${pkgs.flutter}"
            unset -f set_local_property
            unset local_properties
          fi
        '';
      };
    };
}
