//! 会话信息。

/// 一个活跃会话在 Server 侧记下的信息，开会话时由 DLL 报来。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionInfo {
    /// 宿主应用的 exe 文件名（如 `Code.exe`），查 `[apps]` 用；取不到为 `None`。
    pub(crate) app: Option<String>,

    /// 该会话当前落在私密输入框里（DLL 随 `ClientMessage::Privacy` 报来）；焦点切回来时按它重设 Engine。
    pub(crate) private: bool,

    /// 取不到宿主名时，模式仅按会话隔离；不让未知应用共享同一个占位名称。
    pub(crate) english: Option<bool>,

    /// 未知宿主按会话隔离的越南语状态。
    pub(crate) vietnamese: Option<bool>,

    /// DLL 最近一次 `SyncMode` 报的可编辑焦点（光标在输入框里）与上报时刻：
    /// 右键长按门控只认新鲜的真值，焦点切到桌面 / 非输入区后上报变假或停报，
    /// 门控随即关，绝不拿残留会话在无输入框处开录音。
    pub(crate) editable: Option<std::time::Instant>,

    /// 连续收到 `editable=false` 上报的次数：单次假值不关门控
    /// （探针抖动 / 一拍量不到光标都会报假），连续两次才清
    /// `editable`。真值上报清零。显式失焦（Commit / 切输入法 /
    /// 前台丢失）不走迟滞、立刻清。
    pub(crate) editable_false_streak: u8,

    /// DLL 报来的协议版本。比 Server 低的（应用还没重启、加载着旧 DLL）要按老协议发帧，
    /// 见 composed 里的 downgrade_for_old_dll。
    pub(crate) protocol: u32,

    /// DLL 三级上报的字段等级（v14）；老 DLL 未上报为 Unknown，不放行语音。
    pub(crate) grade: qingjian_platform::protocol::FieldGrade,

    /// DLL 字段代次；变化即字段已换，录音作废、迟到文本不交付。
    pub(crate) generation: u64,
}
