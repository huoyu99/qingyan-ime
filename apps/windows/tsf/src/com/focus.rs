//! 线程焦点通知：本线程得到键盘焦点时 service 向 Server 取一次全局中英模式（别的应用里可能刚切过）。
//! 切窗口时 `ITfKeyEventSink::OnSetFocus` 不触发，跟着窗口焦点走的是这条。
//!
//! 字段身份失效通知（[`ITfThreadMgrEventSink`]）：焦点文档切换、
//! 上下文 push/pop 是字段可能已换的确定信号，当场让字段代次与
//! 在途私密探针失效，不等下一拍轮询才发现——录音中点进另一个
//! 字段，Server 下一拍 Poll 见代次变化立即作废，迟到探针与
//! Final 不能落进新字段。

use windows::Win32::UI::TextServices::{
    ITfContext, ITfDocumentMgr, ITfSource, ITfThreadFocusSink, ITfThreadFocusSink_Impl,
    ITfThreadMgr, ITfThreadMgrEventSink, ITfThreadMgrEventSink_Impl,
};
use windows::core::{Interface, Ref, Result, implement};

#[implement(ITfThreadFocusSink)]
struct ThreadFocusSink;

impl ITfThreadFocusSink_Impl for ThreadFocusSink_Impl {
    fn OnSetThreadFocus(&self) -> Result<()> {
        super::service::on_thread_focus(true);
        Ok(())
    }

    fn OnKillThreadFocus(&self) -> Result<()> {
        super::service::on_thread_focus(false);
        Ok(())
    }
}

/// 挂上通知，返回 `(source, cookie)` 供 [`unadvise`]。
pub(super) fn advise(thread_mgr: &ITfThreadMgr) -> Result<(ITfSource, u32)> {
    let source: ITfSource = thread_mgr.cast()?;
    let sink: ITfThreadFocusSink = ThreadFocusSink.into();
    let cookie = unsafe { source.AdviseSink(&ITfThreadFocusSink::IID, &sink)? };
    Ok((source, cookie))
}

pub(super) fn unadvise(source: &ITfSource, cookie: u32) {
    let _ = unsafe { source.UnadviseSink(cookie) };
}

#[implement(ITfThreadMgrEventSink)]
struct FieldEventSink;

fn invalidate_field() {
    super::field::invalidate();
    super::edit::clear_privacy_probe();
}

impl ITfThreadMgrEventSink_Impl for FieldEventSink_Impl {
    fn OnInitDocumentMgr(&self, _pdim: Ref<ITfDocumentMgr>) -> Result<()> {
        Ok(())
    }

    fn OnUninitDocumentMgr(&self, _pdim: Ref<ITfDocumentMgr>) -> Result<()> {
        invalidate_field();
        Ok(())
    }

    fn OnSetFocus(
        &self,
        pdimfocus: Ref<ITfDocumentMgr>,
        pdimprevfocus: Ref<ITfDocumentMgr>,
    ) -> Result<()> {
        // 焦点文档真换了才失效；同文档重报焦点不打断正在录的一段。
        let focus = pdimfocus.ok().ok().map(|manager| manager.as_raw() as isize);
        let previous = pdimprevfocus
            .ok()
            .ok()
            .map(|manager| manager.as_raw() as isize);
        if focus != previous {
            invalidate_field();
        }
        Ok(())
    }

    fn OnPushContext(&self, _pic: Ref<ITfContext>) -> Result<()> {
        invalidate_field();
        Ok(())
    }

    fn OnPopContext(&self, _pic: Ref<ITfContext>) -> Result<()> {
        invalidate_field();
        Ok(())
    }
}

/// 挂上字段身份失效通知，返回 `(source, cookie)` 供 [`unadvise`]。
pub(super) fn advise_field_events(thread_mgr: &ITfThreadMgr) -> Result<(ITfSource, u32)> {
    let source: ITfSource = thread_mgr.cast()?;
    let sink: ITfThreadMgrEventSink = FieldEventSink.into();
    let cookie = unsafe { source.AdviseSink(&ITfThreadMgrEventSink::IID, &sink)? };
    Ok((source, cookie))
}
