use serde::{Deserialize, Serialize};

use super::indicator::IndicatorCommand;
use super::key::KeyEvent;
use super::screen_rect::ScreenRect;
use super::session::SessionId;

/// DLL（客户端，每个应用进程里一个）发给 Server 的消息。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClientMessage {
    /// 进入一个 TSF 文档，开一个会话。
    OpenSession {
        /// 会话标识。
        session: SessionId,

        /// 宿主应用的 exe 文件名（`Code.exe`），DLL 加载在应用进程里直接取；取不到为 `None`。
        /// Server 据此查 `[apps]` 分节的按应用设置（对应 macOS 的 bundle identifier）。
        #[serde(default)]
        app: Option<String>,

        /// DLL 编译时的 [`super::PROTOCOL_VERSION`]。升级安装后旧 DLL 仍留在没重启的应用里，
        /// Server 对不上只记警告照常服务；老 DLL 不带此字段，读成 0。
        #[serde(default)]
        protocol: u32,
    },

    /// 一次按键，等 Server 回 [`super::ServerMessage::KeyResult`]。
    Key {
        /// 会话标识。
        session: SessionId,

        /// 按键内容。
        event: KeyEvent,
    },

    /// 焦点离开 / 文档要求结束组句：Server 把缓冲区里的内容原样交出并清空，回 [`super::ServerMessage::Committed`]。
    Commit {
        /// 会话标识。
        session: SessionId,
    },

    /// 组句期间 DLL 定时轮询：取云联想的异步结果（云端候选 / 整句补全）。Server 拉一次
    /// `poll_prediction`，把最新组句状态经 [`super::ServerMessage::Update`] 回给 DLL。传输仍是一问一答，
    /// 云结果靠 DLL 侧定时器拉取，不需要 Server 主动推。
    Poll {
        /// 会话标识。
        session: SessionId,

        /// 当前字段等级（同 [`Self::SyncMode`] 的三级上报）：录音中 DLL
        /// 只走 `Poll` 不发 `SyncMode`，字段切到私密框靠这一拍送达，
        /// Server 立即作废这一段。老 DLL 不带读成 `Unknown`。
        #[serde(default)]
        grade: FieldGrade,

        /// 字段代次（同 [`Self::SyncMode`]）：录音中切到另一个普通
        /// 字段时代次变化，Server 立即作废，迟到文本不落进新字段。
        /// 老 DLL 不带读成 0。
        #[serde(default)]
        generation: u64,
    },

    /// 组句起始时 DLL 主动送来的应用光标前文，给本地整句模型当前文（对应 macOS 壳在组句第一键读 `surrounding_text`）。
    /// 在起组句的那次编辑会话里顺手读，不另开会话、不回话；密码框 / 读不到时不发，Server 退回本会话历史。
    Surrounding {
        /// 会话标识。
        session: SessionId,

        /// 光标前最多 64 字。
        text: String,
    },

    /// 输入框私密与否变了（DLL 起组句时按输入范围判：`IS_PRIVATE` / 密码 / PIN 类算私密，浏览器无痕窗口就是它）。
    /// Server 让 Engine 进 / 出私密：不学习、不记输入日志、不发云端；前文 DLL 侧就不读。只在与上次报的不同时发，不回话。
    /// 真正的密码框（`KEYBOARD_DISABLED` compartment）DLL 直接放行所有键、不组句，到不了这里。
    Privacy {
        /// 会话标识。
        session: SessionId,

        /// 现在是私密输入。
        private: bool,
    },

    /// 回应 [`super::ServerMessage::RequestSelection`]：应用当前选中的文字（供「翻译选中文字」）。
    /// DLL 在读编辑会话里用 `GetSelection` + `GetText` 取；没有选区 / 读不到时 `text` 为空串。
    Selection {
        /// 会话标识。
        session: SessionId,

        /// 请求标识，对上是哪一次 [`super::ServerMessage::RequestSelection`]。
        request: u64,

        /// 选中的文字；没有选区时为空串。
        text: String,

        /// 选区的屏幕矩形（拿翻译候选窗口摆在它下方，与组句候选窗一致）；取不到是鼠标处近似。
        rect: ScreenRect,
    },

    /// 组句更新后，DLL 在编辑会话里量到组句范围的屏幕矩形，发来让 Server 把候选窗口摆到光标下方。
    /// 不等回话：候选窗口由 Server 进程自绘（搬出应用进程，才能盖过微软商店 / 任务栏搜索这些高 z-band 宿主）。
    /// 组句结束 / 失焦时 Server 按空帧与 [`Commit`](Self::Commit) 自行收窗口，不必 DLL 再发。
    PositionCandidates {
        /// 会话标识。
        session: SessionId,

        /// 组句范围的屏幕矩形（拿不到时是鼠标处的一个近似矩形）。
        rect: ScreenRect,
    },

    /// 组句在 DLL 侧结束、而 Server 无从知晓时（应用强行终止组句 `OnCompositionTerminated`、断连兜底），
    /// 让 Server 收起候选窗口。Server 按空帧 / [`Commit`](Self::Commit) 能自行收窗口的场合不需要这条。
    /// 不等回话。
    HideCandidates {
        /// 会话标识。
        session: SessionId,
    },

    /// 点中了 TSF 进程内候选窗（系统界面宿主里那扇，由 DLL 画）：选词 / 译词 / 翻页。
    ///
    /// 这扇窗在 DLL 进程里，Server 的候选窗口根本看不见那些点击，只能由 DLL 报回来；
    /// 走的路与 Server 自绘窗的鼠标点击完全一样（同一个 `handle_click`）。不等回话：
    /// 选中的字随下一次 `Poll` 的 `Update.commit` 交回。
    CandidateHit {
        /// 会话标识。
        session: SessionId,

        /// 点中的是哪一块。
        hit: CandidateHit,
    },

    /// 用户在这个应用里切了中英模式：DLL 报给 Server，成为全局模式（其余应用下次取模式时跟上，悬浮状态条同步）。
    /// 不等回话。双拼方案 Server 从自己的配置里知道，不必带。
    ModeChanged {
        /// 会话标识。
        session: SessionId,

        /// `true` 英文模式，`false` 中文模式。
        english: bool,

        /// 越南语第三输入法；旧 DLL 不带时为 `false`。
        #[serde(default)]
        vietnamese: bool,
    },

    /// 取全局中英模式：激活、得到焦点时各一次，前台、没在组句时再定时问（别的应用或悬浮状态条可能切过）。
    /// 回 [`super::ServerMessage::ModeSync`]；有 DLL 来取也说明青简是当前输入法。
    SyncMode {
        /// 会话标识。
        session: SessionId,

        /// 这一刻光标在可编辑输入框里（DLL 按前台 + 焦点文档上下文判，
        /// 空上下文 / 密码框 / 无文档为假）：右键长按门控只认它，
        /// 桌面空白、网页非输入区长按不触发录音。纯加 `#[serde(default)]`
        /// 字段不 bump 协议版本，老 DLL 不带读成 `false`（右键长按不接管，
        /// 键盘触发不受影响）。
        #[serde(default)]
        editable: bool,

        /// 字段等级三级上报（v14）：明确普通可编辑 / 私密 / 未知。
        /// 老 DLL 不带读成 `Unknown`，服务端不放行语音（fail-closed，
        /// 混版期间旧应用里语音不可用，重启应用加载新 DLL 恢复）。
        #[serde(default)]
        grade: FieldGrade,

        /// 字段代次：DLL 在上下文身份或等级变化时递增。服务端录音中
        /// 见代次变化即作废，迟到文本不落进下一个字段。老 DLL 为 0。
        #[serde(default)]
        generation: u64,
    },

    /// 宿主线程把输入法切成了别的（微软拼音等）：Server 收起悬浮状态条。应用退出时不发（那时状态条该留着），
    /// 所以状态条的显隐不跟会话开关走。DLL 在被停用后才收到这个通知，用一条临时连接发；不等回话。
    ImeSwitched {
        /// 会话标识。
        session: SessionId,
    },

    /// 任务栏「中 / 英」图标右键菜单里点了一项（v7 起）。不等回话。
    Indicator {
        /// 会话标识。
        session: SessionId,

        /// 点的是哪一项。
        command: IndicatorCommand,
    },

    /// 语音触发键按下 / 抬起（v12 起）：DLL 在击键 sink 里认 `[voice] hotkey`，
    /// 按下发 `down = true`、松开（主键或任一修饰键先抬起）发 `down = false`，不等回话。
    /// 识别结果随之后的 `Poll` 经 [`super::ServerMessage::Update`] 的 `commit` 交回；
    /// 私密 / 密码框里 DLL 不发，Server 也会再判一次。老 Server 解不出这条，
    /// 新 DLL 只与同版 Server 配对（安装包一起换）。
    VoiceKey {
        /// 会话标识。
        session: SessionId,

        /// `true` 按下开始说话，`false` 松开收尾。
        down: bool,

        /// 按下时光标 / 组句范围的屏幕矩形，Server 把语音提示浮窗摆在它下方；
        /// 抬起时不带。纯加 `#[serde(default)]` 字段不 bump 协议版本
        /// （同 [`super::Frame::notice`] 先例：老 DLL 不带读成 `None`，
        /// Server 退回上次候选矩形 / 不摆浮窗，语音本身照常）。
        #[serde(default)]
        rect: Option<ScreenRect>,

        /// 只更新浮窗锚点、不开录音：DLL 量到光标矩形后补发的那一记
        /// （键盘触发的补发、右键长按触发后 Server 经 `voice_active`
        /// 通知 DLL 量光标的补发都走这条）。补发到达时这一段可能已经
        /// 结束，Server 只在仍在语音中时换锚点，绝不凭补发重开录音。
        /// v13 起混版拦截：新 DLL 只在 Server 自报 `server_protocol >= 13`
        /// 时才发补发，老 Server（忽略未知字段、误读成普通按下）收不到；
        /// Server 只认协议 >= 13 的会话发的补发。老 DLL 不带读成 `false`
        /// （普通按下），照常服务。
        #[serde(default)]
        anchor_only: bool,

        /// 按下这一刻 DLL 定级的字段等级（v15 原子触发）：
        /// 与 `down = true` 同一条消息送达，Server 先按
        /// 同会话 / 同字段有序落报再判开录，不等下一拍
        /// `SyncMode` / `Poll`（冷点击最新等级落后已存值
        /// 会被拒，B18）。`Option` 区分新旧 DLL：老 DLL
        /// 不带读成 `None`，走原已存值门控，缺字段绝不
        /// 当普通放行；锚点补发 / 松开不带。
        #[serde(default)]
        grade: Option<FieldGrade>,

        /// 按下这一刻的字段代次（v15，与 `grade` 成对）：
        /// Server 落报后开录绑定这一代次，交付复核同
        /// `SyncMode` 上报。老 DLL 不带读成 `None`。
        #[serde(default)]
        generation: Option<u64>,
    },

    /// 关闭会话，释放 Server 侧状态。
    CloseSession {
        /// 会话标识。
        session: SessionId,
    },
}

impl ClientMessage {
    /// 消息所属的会话号；每种消息都带。
    pub fn session_mut(&mut self) -> &mut SessionId {
        match self {
            Self::OpenSession { session, .. }
            | Self::Key { session, .. }
            | Self::Commit { session }
            | Self::Poll { session, .. }
            | Self::Surrounding { session, .. }
            | Self::Privacy { session, .. }
            | Self::Selection { session, .. }
            | Self::PositionCandidates { session, .. }
            | Self::HideCandidates { session }
            | Self::CandidateHit { session, .. }
            | Self::ModeChanged { session, .. }
            | Self::SyncMode { session, .. }
            | Self::ImeSwitched { session }
            | Self::Indicator { session, .. }
            | Self::VoiceKey { session, .. }
            | Self::CloseSession { session } => session,
        }
    }
}

/// 当前字段等级（DLL 按输入作用域探针分级上报，服务端只有
/// `Ordinary` 放行语音采集与交付）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum FieldGrade {
    /// 无法确认：没上下文 / 探针未回 / 查不到作用域 / 老 DLL 未上报。不放行。
    #[default]
    Unknown,
    /// 确知普通可编辑：上下文在、键盘未禁、探针查明作用域非私密。
    /// 查不到作用域、组句中都不算确知，报 `Unknown`。
    Ordinary,
    /// 私密：密码 / PIN / 无痕作用域或键盘被禁。禁止采集与交付。
    Private,
}

/// TSF 进程内候选窗上报的点击目标（[`ClientMessage::CandidateHit`]）。
///
/// 是 `qingjian_render::HitTarget` 的可序列化镜像：协议层不能依赖渲染器，但两边的值一一对应，
/// Server 收到后原样换成 `HitTarget` 走它自绘窗那条点击链路。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CandidateHit {
    /// 这一页第 `n` 个候选（从 0 起）。
    Candidate(usize),

    /// 第 `candidate` 个候选右侧的第 `sense` 条译词。
    Translation { candidate: usize, sense: usize },

    /// 翻页箭头：-1 上一页、1 下一页。
    Page(isize),
}
