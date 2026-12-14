# M1 链接 spike

验证 sherpa-onnx 2.0.4（静态 MT）+ wasapi 0.28 + windows 0.62.2 + crt-static
能链接进同一二进制。只枚举默认录音设备，不录音、不加载模型。

云端验证：GitHub Actions 手动触发 `m1-link-spike` 工作流。
本地验证（需能访问 GitHub 下载 sherpa 预编译包，或用
SHERPA_ONNX_ARCHIVE_DIR 指向预下载目录）：

```powershell
cargo run --release
cargo tree -d
```

验收：输出 `M1 LINK SPIKE OK`，且 cargo tree -d 中 windows 只有一个版本。
