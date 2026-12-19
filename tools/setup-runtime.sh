#!/bin/bash
set -euo pipefail
project=$(cd -- "$(dirname -- "$0")/.." && pwd)
runtime=$project/.runtime
mkdir -p "$runtime"

if ! command -v ffmpeg >/dev/null; then
  printf '%s\n' '请安装 ffmpeg，以播放固件内的开机动画。' >&2
  exit 1
fi

if [[ ! -d "$runtime/debian" ]]; then
  stage=$(mktemp -d "$runtime/setup.XXXXXX")
  trap 'rm -rf -- "$stage"' EXIT
  mkdir "$stage/debian"
  cd "$stage"
  # The guest uses Debian 12's dynamically linked qemu-arm and GCC 12.
  # Keep this package index private to the build on newer Debian hosts.
  apt_options=()
  if ! grep -qx 'VERSION_CODENAME=bookworm' /etc/os-release; then
    mkdir -p "$stage/lists/partial"
    echo 'deb [signed-by=/usr/share/keyrings/debian-archive-keyring.gpg] https://deb.debian.org/debian bookworm main' > "$stage/bookworm.list"
    apt_options=(-o "Dir::Etc::sourcelist=$stage/bookworm.list" -o Dir::Etc::sourceparts=-
                 -o "Dir::State::lists=$stage/lists" -o Dir::State::status=/dev/null
                 -o Dir::Cache::pkgcache= -o Dir::Cache::srcpkgcache=)
    apt-get "${apt_options[@]}" update
  fi
  apt-get "${apt_options[@]}" download qemu-user libcapstone4 liburing2 squashfs-tools \
    binutils-arm-linux-gnueabihf cpp-12-arm-linux-gnueabihf \
    gcc-12-arm-linux-gnueabihf gcc-12-arm-linux-gnueabihf-base \
    libc6-armhf-cross libc6-dev-armhf-cross libgcc-12-dev-armhf-cross \
    linux-libc-dev-armhf-cross
  for deb in ./*.deb; do
    dpkg-deb -x "$deb" "$stage/debian"
  done
  mv -T -- "$stage/debian" "$runtime/debian"
  cd "$project"
fi

if ! PYTHONPATH="$runtime/python" python3 -c 'import dissect.squashfs, unicorn' 2>/dev/null; then
  python3 -m pip install --target "$runtime/python" \
    dissect.squashfs==1.12 dissect.util==3.24 dissect.cstruct==4.7 unicorn==2.1.4
fi

CARGO_TARGET_DIR="$runtime/rust-target" cargo build --locked --manifest-path "$project/simulator/Cargo.toml" --jobs 2
