# 贡献指南

轻言输入法（qingyan-ime）由 [huoyu99](https://github.com/huoyu99) 维护，基于青简 fork，感谢青简团队的整句拼音引擎与主题系统。

## 反馈与讨论

- Bug / 功能建议：[GitHub Issues](https://github.com/huoyu99/qingyan-ime/issues)
- 安全漏洞：不要公开 issue，见 [SECURITY.md](SECURITY.md) 私密报告

## 开发约定

架构约束、代码组织、提交信息格式见 [docs/contributing.md](docs/contributing.md)（沿用上游约定）。

轻言特有：

- Windows 优先；语音触发改动鼠标/键盘两路同步查（门控/浮窗/失焦/私密）。
- 离线语音默认，云端可选默认关、用户自备 key；模型不随包分发，用户确认后下载。
- 无账号、无广告、无资讯、无弹窗推广——不接受这类功能 PR。

## 提交前

跑相关测试与 fmt/clippy；真机路径（右键长按、说话上屏、密码框）在 PR 里说明测了什么。
