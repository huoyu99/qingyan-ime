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

# rust-cache 会恢复上一轮 sherpa-onnx-sys 的 build script 输出：上一轮
# 归档缺失时链接搜索路径是坏的，cargo 又不因 SHERPA_ONNX_ARCHIVE_DIR
# 变化重跑 build.rs，Test 链接继续报找不到 sherpa-onnx-c-api
# （linux-22_04 无 rust-cache 同命令全绿，core/windows 红）。
# 删掉缓存的 build 输出，强制 build.rs 用已备好的归档重跑。
# build.rs 把解压结果放 target/sherpa-onnx-prebuilt/<stem>/lib 且只要目录
# 存在就直接用：rust-cache 恢复的残缺 lib 目录会让链接找不到静态库。
rm -rf target/sherpa-onnx-prebuilt target/*/sherpa-onnx-prebuilt \
  target/debug/build/sherpa-onnx-sys-* target/release/build/sherpa-onnx-sys-* \
  target/*/debug/build/sherpa-onnx-sys-* target/*/release/build/sherpa-onnx-sys-* \
  target/debug/.fingerprint/sherpa-onnx-sys-* target/release/.fingerprint/sherpa-onnx-sys-* \
  target/*/debug/.fingerprint/sherpa-onnx-sys-* target/*/release/.fingerprint/sherpa-onnx-sys-* \
  target/debug/deps/libsherpa_onnx_sys-* target/release/deps/libsherpa_onnx_sys-* \
  target/debug/deps/sherpa_onnx_sys-* target/release/deps/sherpa_onnx_sys-* 2>/dev/null || true
echo "sherpa archive dir: $dir"
ls -la "$dir" || true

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

