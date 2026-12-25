#!/usr/bin/env bash
# sherpa-onnx-sys 的 build.rs 默认在构建时现下载预编译静态库归档，
# runner 上下载失败就报「could not find native static library
# sherpa-onnx-c-api」（PR #2 core/windows 双红）。这里提前把与
# Cargo.lock 里 sherpa-onnx-sys 版本匹配的归档下好、校验 SHA256，
# 再用 SHERPA_ONNX_ARCHIVE_DIR 指给 build.rs（它按原文件名从该目录取，
# 见 sherpa-onnx rust-api-examples/for-advanced-users.md）。
# 升级 sherpa-onnx 时：版本、资产名、SHA256 三处一起改 ci.yml 调用处。
set -euo pipefail

asset="${1:?usage: sherpa-archive.sh <asset> <sha256>}"
sha256="${2:?usage: sherpa-archive.sh <asset> <sha256>}"
version="2.0.4"
dir="${SHERPA_ONNX_ARCHIVE_DIR:?SHERPA_ONNX_ARCHIVE_DIR not set}"
mkdir -p "$dir"
file="$dir/$asset"

check() {
  [ -f "$file" ] || return 1
  if command -v sha256sum >/dev/null 2>&1; then
    echo "$sha256  $file" | sha256sum -c - >/dev/null 2>&1
  else
    [ "$(shasum -a 256 "$file" | cut -d' ' -f1)" = "$sha256" ]
  fi
}

if check; then
  echo "sherpa archive cached: $asset"
  exit 0
fi

url="https://github.com/k2-fsa/sherpa-onnx/releases/download/v${version}/${asset}"
echo "downloading $url"
curl -fsSL --retry 5 --retry-all-errors --retry-delay 5 -o "$file.tmp" "$url"
mv "$file.tmp" "$file"
if ! check; then
  echo "sherpa archive SHA256 mismatch: $asset (expected $sha256)" >&2
  rm -f "$file"
  exit 1
fi
echo "sherpa archive ready: $asset"
