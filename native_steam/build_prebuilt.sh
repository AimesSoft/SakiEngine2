#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")"

install_prebuilt() {
  local source_path="$1"
  local destination_path="$2"
  local temporary_path

  # Never overwrite a previously loaded Mach-O in place. macOS can retain the
  # vnode's old code-signing cache and kill the next process with
  # CODESIGNING/Invalid Page even though codesign verifies the new bytes.
  temporary_path="$(mktemp "${destination_path}.tmp.XXXXXX")"
  cp "$source_path" "$temporary_path"
  chmod 755 "$temporary_path"
  mv -f "$temporary_path" "$destination_path"
}

# The Steam API matching the crate's bindings, copied by steamworks-sys.
install_steam_api() {
  local target_dir="$1"
  local library="$2"
  local destination_dir="$3"
  local source_path

  source_path="$(ls -t "$target_dir"/build/steamworks-sys-*/out/"$library" | head -n 1)"
  install_prebuilt "$source_path" "$destination_dir/$library"
}

# Steam starts games as x86_64 under Rosetta even on Apple silicon, so a library
# built only for the host's architecture fails to load there.
build_macos_universal() {
  local library="$1"
  cargo build --release --locked --target aarch64-apple-darwin
  cargo build --release --locked --target x86_64-apple-darwin
  mkdir -p prebuilt/macos target/universal
  lipo -create "target/aarch64-apple-darwin/release/$library" "target/x86_64-apple-darwin/release/$library" -output "target/universal/$library"
  install_name_tool -id "@rpath/$library" "target/universal/$library"
  codesign --force --sign - "target/universal/$library"
  install_prebuilt "target/universal/$library" "prebuilt/macos/$library"
}

build_windows() {
  cargo build --release --locked --target x86_64-pc-windows-gnu
  mkdir -p prebuilt/windows
  install_prebuilt target/x86_64-pc-windows-gnu/release/saki_native_steam.dll prebuilt/windows/saki_native_steam.dll
  install_steam_api target/x86_64-pc-windows-gnu/release steam_api64.dll prebuilt/windows
}

case "$(uname -s)" in
  Darwin)
    build_macos_universal libsaki_native_steam.dylib
    install_steam_api target/aarch64-apple-darwin/release libsteam_api.dylib prebuilt/macos
    if [[ "${SAKI_BUILD_WINDOWS:-1}" == 1 ]] && rustup target list --installed | grep -q '^x86_64-pc-windows-gnu$'; then
      build_windows
    fi
    ;;
  Linux)
    cargo build --release --locked
    mkdir -p prebuilt/linux
    install_prebuilt target/release/libsaki_native_steam.so prebuilt/linux/libsaki_native_steam.so
    install_steam_api target/release libsteam_api.so prebuilt/linux
    ;;
  MINGW*|MSYS*|CYGWIN*)
    build_windows
    ;;
  *)
    echo "Unsupported host OS: $(uname -s)" >&2
    exit 1
    ;;
esac

find prebuilt -maxdepth 2 -type f -print
