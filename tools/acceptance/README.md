# 轻言自动化验收（第一阶段脚手架）

2026-12-25 新流程：自动化回归是日常验收，只在阶段发布候选包做一次集中
物理设备 / 宿主兼容验收。不再逐批要求人工本地编译真机。

## 怎么跑

- 日常：推独立测试分支、开 PR 到 `main`（不合并），GitHub CI 自动跑。
  `ci.yml` 只在 push `main` / PR 时触发，功能分支单独 push 不触发。
- 本地 Windows 一键：`tools/acceptance/run-windows-acceptance.ps1`
  输出机器可读 JSON 报告（格式见 `report-schema.json`），含版本、git SHA、
  环境、每项 PASS/FAIL/SKIP、错误与耗时。没有 Windows GUI 环境时 GUI 项
  必须标 SKIP / 未运行，不能假报通过。

## Windows 必需验收（单独看，不被其它平台掩盖）

CI 的 `windows` job（windows-latest）是必需项：Server / TSF DLL / Settings /
platform 的 clippy、rustdoc、test，外加 32 位 TSF clippy。macOS job 取消
或排队不影响 Windows 结论，反之 Windows 红不能用其它 job 绿抵消。

## 用例表（第一阶段）

| 编号 | 层级 | 内容 | 状态 |
| --- | --- | --- | --- |
| IPC-1 | 真 IPC 单测 | 假 Named Pipe server 回声，客户端（CLIENT_ACCESS 权限）切 PIPE_NOWAIT 后读写往返 | 已落地 `pipe.rs` tests |
| IPC-2 | 真 IPC 单测 | server 无回应，读在约 2s 截止超时（TimedOut），不无限挂 | 已落地 |
| IPC-3 | 真 IPC 单测 | server 不读、客户端写满缓冲，写在截止内报错不挂死 | 已落地 |
| IPC-4 | 真 IPC 单测 | 半帧后断开，读满帧长报错而不是当干净 EOF | 已落地 |
| GATE-1 | Rust 单测 | 鼠标门控：单记 editable=false 迟滞内仍接管，连续两记关门控 | 已落地（batch51） |
| GATE-2 | Rust 单测 | 双触发：连续两记假值后键盘与右键都不开录音 | 已落地 |
| IPC-5 | 真 IPC | 延迟回应、超长帧、拒绝权限、Server restart 后重连、重复/并发请求不重复提交 | 未落地 |
| IPC-6 | 真 IPC | 读写共用单一请求总 deadline（现各 2s、累计可达约 4s+） | 未落地，batch50 已知缺口 |
| HOST-1 | TSF 宿主级 | 专用测试宿主：普通文本框、同进程密码框、不可编辑区、焦点切换；UI Automation 断言 | 未落地，需交互会话 |
| HOST-2 | TSF 宿主级 | 宿主 responsiveness：Server 卡住时宿主 UI 线程阻塞时长（超时防挂 ≠ 无卡顿） | 未落地 |
| PRIV-1 | Rust 单测 | 录音中切密码框/同进程跨字段/未知私密探针 fail-closed | 未落地，第二阶段优先 |
| PRIV-2 | 配置 | `input_log` 默认不留原文（现模板默认 true，与隐私承诺冲突，P0） | 未落地，第二阶段优先 |
| HOTKEY-1 | Rust 单测 | Ctrl+Home/End 与数字键物理身份/扩展标志 | 部分（batch49），待补齐 |
| QUEUE-1 | Rust 单测 | worker 队列满时 Cancel/Start 不丢、迟到结果丢弃、长句挂起恢复 | 未落地 |
| INST-1 | E2E | 安装/模型缺失与校验失败/升级卸载/coexist | 等独立安装身份，第三阶段 |

模拟与真实的边界：假音频、fake transcriber、mock 焦点/键事件只证明逻辑；
SendInput 合成输入可能被过滤，不能等同物理按键；真 IPC 单测证明管道层，
不证明真实 TSF 宿主里的卡顿与上屏。发布候选集中验收仍需真机：Win10/11
代表设备、真实麦克风/鼠标/键盘、微信/Muse/Office/Electron 等实际宿主，
只测人工无法模拟项。

## 红线

- 测试只用受控 fixture、空白配置、测试专用目录；禁止采集真实输入、
  密钥、录音。失败日志先脱敏再外发。
- GUI E2E 必须有交互会话，隔离 VM 优先；不要把公开仓库的自托管
  runner 配到日常电脑上。
- 测试分支不合并 `main`、不发安装包，直到复核决定。
