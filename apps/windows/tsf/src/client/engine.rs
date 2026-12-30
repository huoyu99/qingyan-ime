use std::io::{Read, Write};

use qingjian_platform::protocol::{
    ClientMessage, Frame, IndicatorCommand, InputSettings, KeyEvent, PROTOCOL_VERSION, ScreenRect,
    ServerMessage, SessionId, read_message, write_message,
};

use super::{KeyReply, KeyResponse, ModeSyncReply};
use crate::error::ClientError;

/// 连 Server 的一个会话客户端，开在一条已连好的双工流上（Windows 下是命名管道，测试里是内存流）。
/// 传输是一问一答；开关会话与通知类消息单向发。
pub struct EngineClient<S> {
    stream: S,

    /// 本会话标识，随每条消息带上。
    session: SessionId,

    /// 上次报给 Server 的私密状态；`None` 是还没报过（Server 按不私密起算）。
    private: Option<bool>,
}

impl<S: Read + Write> EngineClient<S> {
    /// 开一个会话；Server 随即回一次按键行为设置（切换键、内置英文模式），带出来交给调用方。
    /// `app` 是宿主应用的 exe 文件名，Server 据此查按应用的设置。
    pub fn open(
        mut stream: S,
        session: SessionId,
        app: Option<String>,
    ) -> Result<(Self, InputSettings), ClientError> {
        write_message(
            &mut stream,
            &ClientMessage::OpenSession {
                session,
                app,
                protocol: PROTOCOL_VERSION,
            },
        )?;
        let input = match read_message(&mut stream)?.ok_or(ClientError::Closed)? {
            ServerMessage::SessionOpened { input, .. } => input,
            _ => InputSettings::default(),
        };
        Ok((
            Self {
                stream,
                session,
                private: None,
            },
            input,
        ))
    }

    pub fn session(&self) -> SessionId {
        self.session
    }

    /// 在一条临时流上通知 Server「本线程切成了别的输入法」（状态条收起）。不开会话、不回话。
    pub fn notify_ime_switched(mut stream: S, session: SessionId) -> Result<(), ClientError> {
        write_message(&mut stream, &ClientMessage::ImeSwitched { session })?;
        Ok(())
    }

    /// 送一个按键等结果。触发「翻译选中文字」快捷键时回 [`KeyReply::NeedSelection`]，
    /// 调用方须读当前选区再用 [`Self::selection`] 回给 Server。
    pub fn key(&mut self, event: KeyEvent) -> Result<KeyReply, ClientError> {
        let message = ClientMessage::Key {
            session: self.session,
            event,
        };
        match self.call(&message)? {
            ServerMessage::KeyResult {
                outcome,
                commit,
                frame,
                caret,
                ..
            } => Ok(KeyReply::Result(Box::new(KeyResponse {
                outcome,
                commit,
                frame,
                caret,
            }))),
            ServerMessage::RequestSelection { request, .. } => {
                Ok(KeyReply::NeedSelection { request })
            }
            _ => Err(ClientError::Unexpected("expected key result")),
        }
    }

    /// 把读到的选区发给 Server，等它回翻译候选帧。空选区时 Server 不进入翻译、回空帧。
    pub fn selection(
        &mut self,
        request: u64,
        text: String,
        rect: ScreenRect,
    ) -> Result<KeyResponse, ClientError> {
        let message = ClientMessage::Selection {
            session: self.session,
            request,
            text,
            rect,
        };
        match self.call(&message)? {
            ServerMessage::KeyResult {
                outcome,
                commit,
                frame,
                caret,
                ..
            } => Ok(KeyResponse {
                outcome,
                commit,
                frame,
                caret,
            }),
            _ => Err(ClientError::Unexpected("expected key result for selection")),
        }
    }

    /// 组句期间定时拉一次云联想的异步结果，回最新一帧，外加鼠标点候选窗口上屏的文本（没点过为 `None`），
    /// 以及语音识别是否还在进行（还在就继续轮询取最终文本；老 Server 不带按结束处理）。
    pub fn poll(
        &mut self,
        grade: qingjian_platform::protocol::FieldGrade,
        generation: u64,
    ) -> Result<(Frame, Option<String>, bool), ClientError> {
        match self.call(&ClientMessage::Poll {
            session: self.session,
            grade,
            generation,
        })? {
            ServerMessage::Update {
                frame,
                commit,
                voice_active,
                ..
            } => Ok((frame, commit, voice_active)),
            _ => Err(ClientError::Unexpected("expected update for poll")),
        }
    }

    /// 语音触发键按下 / 抬起（`[voice] hotkey`）：Server 开录音 / 收尾识别，
    /// 最终文本随之后的 `Poll` 交回。不回话。按下原子携带
    /// 定级这一刻的等级 / 代次（v15），Server 先有序落报
    /// 再判开录，不等下一拍 `SyncMode`（冷点击最新等级 /
    /// 代次落后已存值会被新鲜期 / 代次拒绝，B18）；松开
    /// 不带（`None`），不凭松开改字段状态。
    pub fn voice_key(
        &mut self,
        down: bool,
        rect: Option<ScreenRect>,
        grade: Option<qingjian_platform::protocol::FieldGrade>,
        generation: Option<u64>,
    ) -> Result<(), ClientError> {
        self.send(&ClientMessage::VoiceKey {
            session: self.session,
            down,
            rect,
            anchor_only: false,
            grade,
            generation,
        })
    }

    /// 补发量到的光标矩形只更新浮窗锚点（`anchor_only`）：这一段已结束时
    /// Server 直接丢弃，不会凭补发重开录音。
    pub fn voice_anchor(&mut self, rect: ScreenRect) -> Result<(), ClientError> {
        self.send(&ClientMessage::VoiceKey {
            session: self.session,
            down: true,
            rect: Some(rect),
            anchor_only: true,
            grade: None,
            generation: None,
        })
    }

    /// 让 Server 清空缓冲，拿回要原样上屏的文本（没在组句时为 `None`）。
    pub fn commit(&mut self) -> Result<Option<String>, ClientError> {
        match self.call(&ClientMessage::Commit {
            session: self.session,
        })? {
            ServerMessage::Committed { text, .. } => Ok(text),
            _ => Err(ClientError::Unexpected("expected committed for commit")),
        }
    }

    /// 组句起始时把应用光标前的文字送给 Server（本地整句模型的前文）。不回话。
    pub fn surrounding(&mut self, text: String) -> Result<(), ClientError> {
        self.send(&ClientMessage::Surrounding {
            session: self.session,
            text,
        })
    }

    /// 起组句时报输入框私密与否；与上次报的相同就不发（Server 缺省按不私密）。不回话。
    pub fn set_private(&mut self, private: bool) -> Result<(), ClientError> {
        if self.private == Some(private) || (self.private.is_none() && !private) {
            self.private = Some(private);
            return Ok(());
        }
        self.send(&ClientMessage::Privacy {
            session: self.session,
            private,
        })?;
        self.private = Some(private);
        Ok(())
    }

    /// 报组句范围的屏幕矩形，Server 据此摆候选窗口。不回话。
    pub fn position_candidates(&mut self, rect: ScreenRect) -> Result<(), ClientError> {
        self.send(&ClientMessage::PositionCandidates {
            session: self.session,
            rect,
        })
    }

    /// 系统界面宿主里那扇进程内候选窗被点了：把目标报回 Server，选词 / 翻页仍走它那条链路。不回话。
    pub fn candidate_hit(
        &mut self,
        hit: qingjian_platform::protocol::CandidateHit,
    ) -> Result<(), ClientError> {
        self.send(&ClientMessage::CandidateHit {
            session: self.session,
            hit,
        })
    }

    /// 问 Server 有没有待处理的目标模式，顺路取回最新的按键行为设置（每一拍都带）。
    pub fn sync_mode(
        &mut self,
        editable: bool,
        grade: qingjian_platform::protocol::FieldGrade,
        generation: u64,
    ) -> Result<ModeSyncReply, ClientError> {
        match self.call(&ClientMessage::SyncMode {
            session: self.session,
            editable,
            grade,
            generation,
        })? {
            ServerMessage::ModeSync {
                english,
                vietnamese,
                input,
                indicator,
                ..
            } => Ok(ModeSyncReply {
                english,
                vietnamese,
                input,
                indicator,
            }),
            _ => Err(ClientError::Unexpected("expected mode sync")),
        }
    }

    /// 把当前会话的中英模式推给 Server（悬浮状态条）。不回话。
    pub fn mode_changed(&mut self, english: bool, vietnamese: bool) -> Result<(), ClientError> {
        self.send(&ClientMessage::ModeChanged {
            session: self.session,
            english,
            vietnamese,
        })
    }

    /// 任务栏图标右键菜单里点的项交给 Server。不回话。
    pub fn indicator(&mut self, command: IndicatorCommand) -> Result<(), ClientError> {
        self.send(&ClientMessage::Indicator {
            session: self.session,
            command,
        })
    }

    /// 让 Server 收起候选窗口（组句在 DLL 侧结束、Server 无从知晓时用）。不回话。
    pub fn hide_candidates(&mut self) -> Result<(), ClientError> {
        self.send(&ClientMessage::HideCandidates {
            session: self.session,
        })
    }

    /// 关闭会话，释放 Server 侧状态。不回话。
    pub fn close(mut self) -> Result<(), ClientError> {
        self.send(&ClientMessage::CloseSession {
            session: self.session,
        })
    }

    fn send(&mut self, message: &ClientMessage) -> Result<(), ClientError> {
        write_message(&mut self.stream, message)?;
        Ok(())
    }

    /// 一问一答；对端在帧边界关闭算 [`ClientError::Closed`]。
    fn call(&mut self, message: &ClientMessage) -> Result<ServerMessage, ClientError> {
        self.send(message)?;
        read_message(&mut self.stream)?.ok_or(ClientError::Closed)
    }
}
