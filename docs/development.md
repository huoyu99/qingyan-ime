# 轻言开发文档

## 架构
- 青简 fork，Windows 优先。TSF DLL（apps/windows/tsf）只做击键/组句/锚点；Server（apps/windows/server）做引擎、候选、语音；识别在 Server，不进 DLL。
- 语音：crates/qingjian-voice-offline（sherpa-onnx SenseVoice，离线默认）；wasapi 录音；右键长按 WH_MOUSE_LL 钩子在 Server 线程；键盘 Ctrl+Shift+空格经 TSF key sink。
- 设置：apps/settings 新版（含语音页）；旧版设置待删。
- 协议 v13，写死处：fcitx5/fcitx4 C++ 5 处 + 测试，bump 时 grep 全仓。

## 构建
- Rust 1.100.0 + VS Build Tools 2022，edition 2024。
- 本地：build.ps1（停 Server、改名 DLL、编译、注册）。新 PowerShell 窗口先设 $env:SHERPA_ONNX_ARCHIVE_DIR="E:\dev\sherpa-arch"。
- GitHub 网络不通时靠累积包覆盖，不叠包。

## 测试
- 自动：cargo test -p qingjian-windows-server voice（门控/排除宿主/静音/锚点/双触发）。
- 真机：右键长按、说话上屏、桌面/终端/密码框不触发、失焦丢弃、长按10秒、连续两句、短右键菜单。

## CI jobs
- core：格式/clippy/测试/文档/依赖许可。
- release：release profile 编译。
- shellcheck：脚本检查。
- macos/linux-22_04/android/windows：各平台编译测试。
- -D warnings：dead_code/clippy 升 error，预留代码加 allow 注明。

## 检查清单（每批）
1. 基线 diff 无过期回退。
2. 枚举/协议新增：grep 全仓 match、构造点、按序数组、写死协议号、文档链接。
3. API 签名核定义（参数类型/引用/返回值），不猜。
4. rustfmt 解析每文件 + 格式 check。
5. 双触发连带：改鼠标查键盘，反之同理。
6. 禁用状态有可见原因；配置项不随总开关禁用。
7. 测试与行为不一致当场裁决，不留红。

## 本地先验
累积包覆盖 → yu 本地编译+测试+真机 → 通过再推 GitHub。未编译验证明说。推送需批准卡，可能刷新页面。

## 修问题汇报
原因；之前出现过没；出现过：如何出现/为何复发；没出现过：以后如何避免。
