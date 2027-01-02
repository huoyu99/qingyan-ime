# 轻言独立语音原型（spike/standalone-voice-20270102）

yu 2027-01-02 裁决：先把语音独立出来，测试稳定之后再考虑其他。
本原型不安装/注册 TSF、不启动或依赖原 Server IPC、不改现有输入法配置；
旧 PR #15 与现有用户包保留，B18 不关闭。

## 运行（Windows）

```powershell
cargo run -p qingjian-windows-server --bin qingjian-voice-standalone --locked
# 模型不在默认目录时：
cargo run -p qingjian-windows-server --bin qingjian-voice-standalone --locked -- --model-dir D:\models\sensevoice
```

模型只读不下载：默认读用户数据目录 `downloads/models/sensevoice/`
（与现有语音同一目录），缺模型时窗口状态栏明说，不录音。

## 用法与门控

- 自有受控测试窗是当前唯一可证明的普通目标：前台窗口与键盘焦点
  必须同时是测试窗编辑框，否则按 Unknown 拒绝录音（状态栏明说）。
- 按住 F9 说话、松开收尾上屏；或在编辑框内长按右键（350ms，
  短按菜单原样，复用 Server 鼠标钩子状态机）。Esc 取消当前段。
- 每段绑定代次与目标；录音/收尾中焦点切走立即取消，晚到的识别
  结果按代次/目标校验丢弃，绝不提交到新字段。
- 收尾中快速再按下且仍按住：当前段交付后立即开新段。
- 日志只记代次/触发源/结果类别与字数，不记普通键与输入内容。
- 合成（注入）键不触发 F9，避免夹具把合成键当物理键证据。

## 未验证 / 后续

- 外部应用（Notepad/Edge/Electron）普通字段：需可证明的字段证据
  接入后才放行；Private/Unknown/InPrivate/Guest 保持保守拒绝。
- 真实设备 20 轮跨宿主、连续触发、隐私、收尾、焦点切换、晚结果
  验收（issue #7 评论 8308346356）未过前不称稳定、不交正式包。
