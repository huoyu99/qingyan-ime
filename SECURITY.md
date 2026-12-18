# 安全政策 / Security Policy

轻言输入法（qingyan-ime）由 [huoyu99](https://github.com/huoyu99) 维护，基于青简 fork。

## 支持的版本

M1 开发中，只修最新版本（main）。

## 报告漏洞

**不要在公开 issue 里写漏洞细节。** 请用 GitHub 私密漏洞报告：[huoyu99/qingyan-ime](https://github.com/huoyu99/qingyan-ime) 仓库页面「Security」→「Report a vulnerability」。

收到后尽快回复，确认后修复并在更新日志致谢（除非不愿意署名）；不算漏洞的会说明原因。

输入法能看到你敲的每一个键、语音能听到你说的话，特别在意：

- 输入外泄：日志、诊断、云端请求出现不该出现的输入；密码/私密框仍组句、录音或发请求。
- 录音：非用户明确触发就录音；离线模式音频外传；触发状态不可感知。
- 密钥：配置里的云端 API 密钥被写进日志或别的文件。
- 模型/安装包完整性：下载哈希校验被绕过。
- 解析崩溃：恶意词库、配置或云端返回让输入法崩溃或越界。

不在范围内：需本机管理员权限或物理接触才能利用的问题；用户自备 key 的云服务商侧问题。

---

**English.** qingyan-ime is in M1 development; only the latest main receives fixes. Report vulnerabilities privately via GitHub "Report a vulnerability" on huoyu99/qingyan-ime, not public issues. We care most about keystroke/voice leakage, recording without explicit trigger, API key exposure, model download integrity, and crashes from malformed data. Based on Qingjian; thanks to the Qingjian team.
