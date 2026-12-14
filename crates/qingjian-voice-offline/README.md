# qingjian-voice-offline

离线语音识别：实现 Core 的 `Transcriber`，用 sherpa-onnx + SenseVoice（int8）
在本机把录音转成文字，音频不出机器。云端线在 `qingjian-voice`，两条线由壳按设置二选一，
离线是默认线。

## 用法

```rust
use qingjian_core::Transcriber;
use qingjian_voice_offline::OfflineTranscriber;

// 模型目录由壳传入（桌面端惯例：<本机数据>/downloads/models/sensevoice/）
let mut transcriber = OfflineTranscriber::new(model_dir);
if transcriber.available() {
    transcriber.preload(); // 冷加载数秒，入口亮起时先加载
    transcriber.start(16_000);
    // 壳把麦克风的单声道 16 位 PCM 一截截喂进来
    transcriber.feed(&samples);
    transcriber.finish();
    // 壳定时 poll，Partial 是整段中间结果，Final/Error 后本段结束
    while let Some(event) = transcriber.poll() { /* … */ }
}
```

- 接口不阻塞：识别跑在专用后台线程，识别器懒加载、保活复用、空闲 5 分钟释放
  （`OfflineVoiceConfig::idle_release` 可改，`release()` 立刻释放）。
- 中间结果靠每 300 ms 对已收缓冲重解码模拟流式；录音超过 30 秒只出最终结果，
  超过 90 秒的音频直接丢弃。
- 模型缺失/加载失败经 `TranscriptEvent::Error` 交回，不 panic。
- 本 crate 只允许 Server 依赖，绝不能进 TSF DLL（DLL 会被加载进每个应用进程）。

## 模型放置

本 crate 不下载模型。模型由用户在设置里确认后下载（不静默下载），装入模型目录，
目录里须有且只有这两个必需文件：

| 文件 | 说明 |
|---|---|
| `model.int8.onnx` | SenseVoice int8 权重，约 239 MB |
| `tokens.txt` | 词表 |

`available()` 查这两个文件存在且非空；下载的完整性（分块 SHA-256、原子安装）
由下载模块负责，本 crate 不重复校验。

## 许可与署名

- 本 crate 代码遵循仓库的 GPL-3.0-or-later。
- sherpa-onnx 绑定为 Apache-2.0，静态链接其预编译库。
- **SenseVoice 模型权重不是 Apache/MIT**：它是 FunASR Model Open Source License v1.1，
  允许使用与分发（含商用），但必须署名来源作者、保留模型名「SenseVoice」。
  因此模型不随安装包打包，由用户确认后下载；下载页与关于页须展示该署名与许可证。
