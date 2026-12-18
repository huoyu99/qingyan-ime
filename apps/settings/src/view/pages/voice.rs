//! 「语音」页：触发（总开关、鼠标右键长按、键盘触发键），离线模型（状态、下载），
//! 云端（火山引擎开关与密钥，M2 接入）。配置都在 `[voice]` 一节。
//!
//! 双触发连带：总开关关着时触发行仍可编辑配置（先配好再开），云端行禁用；改热键不影响鼠标行、
//! 改鼠标开关不影响热键行，两条触发路各自独立。

use bamboo_slip::taffy::{FlexDirection, NodeId, Style};
use bamboo_slip::{
    Button, KeyRecorder, ProgressBar, RenderError, SettingRow, TextField, Ui, Visual, group,
    paragraph, section_title,
};
use qingjian_platform::VoiceProvider;

use crate::i18n::{tr, tr_args};
use crate::jobs::voice_model::{
    FailReason, MODEL_BYTES, ModelInstall, VoiceModelState, install_state, model_dir,
};
use crate::message::{FieldId, Message};
use crate::shortcut::Shortcut;
use crate::view::Page;
use crate::view::parts::actions::with_notice;
use crate::view::parts::controls::{switch, toggle_info};
use crate::view::parts::download::megabytes;

/// 输入框的宽度（点），与云服务页一致。
const FIELD_WIDTH: f32 = 260.0;

pub fn voice(ui: &mut Ui<Message>, page: &Page) -> Result<Vec<NodeId>, RenderError> {
    let theme = &page.theme;
    let config = &page.settings.config.voice;
    let off = !config.enabled;
    let mut out = Vec::new();

    // 触发：总开关关着也允许改鼠标/热键配置，否则用户看不到为何点不动（2026-12-18 真机）。
    // 热键点一下按键盘录入（Esc 取消、Delete 清空禁用），不再手写文本
    let hotkey_current = Shortcut::Voice.current(&page.settings.config);
    let recorder = KeyRecorder::new(&hotkey_current)
        .prompt(Shortcut::Voice.prompt())
        .width(FIELD_WIDTH)
        .recording(page.settings.recording == Some(Shortcut::Voice))
        .build(
            ui,
            theme,
            ("recorder", Shortcut::Voice),
            Message::Record(Shortcut::Voice),
            |press| Message::Recorded(Shortcut::Voice, press.clone()),
            Message::StopRecording,
        )?;
    let clear = Button::new(tr("voice.hotkey_clear"))
        .disabled(config.hotkey.is_none())
        .build(
            ui,
            theme,
            "voice-hotkey-clear",
            Message::set("voice", "hotkey", ""),
        )?;
    let hotkey_controls = button_row(ui, page, &[recorder, clear])?;
    // 先把行建好再套 with_notice：两个调用都要 &mut ui，嵌套写会双借用；
    // notice 槽与 Shortcut::title 一致，录制报错才显示在这行下
    let hotkey_row = SettingRow::new(tr("voice.hotkey"))
        .info(tr("voice.hotkey_info"))
        .control(hotkey_controls);
    let rows = vec![
        toggle_info(
            ui,
            page,
            tr("voice.enabled"),
            Some(tr("voice.enabled_info")),
            ("voice", "enabled"),
            config.enabled,
            false,
        )?,
        toggle_info(
            ui,
            page,
            tr("voice.mouse_trigger"),
            Some(tr("voice.mouse_trigger_info")),
            ("voice", "mouse_trigger"),
            config.mouse_trigger,
            false,
        )?,
        with_notice(ui, page, hotkey_row, Shortcut::Voice.title())?,
    ];
    out.push(section_title(ui, theme, tr("voice.section_trigger"))?);
    out.push(group(ui, theme, &rows)?);

    // 离线模型：状态现查文件，下载走确认态
    let dir = model_dir(config, crate::system::paths::user_dirs().as_ref());
    let install = dir.as_deref().map(install_state);
    let rows = vec![
        model_status_row(ui, page, dir.as_deref(), install.as_ref())?,
        model_download_row(ui, page, install.as_ref())?,
    ];
    out.push(section_title(ui, theme, tr("voice.section_model"))?);
    out.push(group(ui, theme, &rows)?);

    // 云端：provider 是字符串开关，toggle_info 只写布尔，这里自己拼一行
    let cloud_on = config.provider == VoiceProvider::Volcengine;
    let provider_switch = switch(page, cloud_on).disabled(off).build(
        ui,
        theme,
        ("voice", "provider"),
        Message::set(
            "voice",
            "provider",
            if cloud_on { "offline" } else { "volcengine" },
        ),
    )?;
    let api_key_row = field_row(
        ui,
        page,
        FieldRowSpec {
            id: FieldId::VoiceApiKey,
            title: tr("voice.api_key"),
            info: Some(tr("voice.api_key_info")),
            placeholder: tr("voice.api_key_unset"),
            secret: true,
            disabled: off || !cloud_on,
        },
    )?;
    let rows = vec![
        SettingRow::new(tr("voice.cloud"))
            .info(tr("voice.cloud_info"))
            .control(provider_switch)
            .build(ui, theme)?,
        with_notice(ui, page, api_key_row, "voice-cloud")?,
    ];
    out.push(section_title(ui, theme, tr("voice.section_cloud"))?);
    out.push(group(ui, theme, &rows)?);
    Ok(out)
}

/// 一行输入框（同云服务页的 `field`，多了禁用与密钥两个开关）。
struct FieldRowSpec<'a> {
    id: FieldId,
    title: &'a str,
    info: Option<&'a str>,
    placeholder: &'a str,
    secret: bool,
    disabled: bool,
}

fn field_row<'a>(
    ui: &mut Ui<Message>,
    page: &Page,
    spec: FieldRowSpec<'a>,
) -> Result<SettingRow<'a>, RenderError> {
    let FieldRowSpec {
        id,
        title,
        info,
        placeholder,
        secret,
        disabled,
    } = spec;
    let Some(edit) = page.settings.fields.get(&id) else {
        return Ok(SettingRow::new(title));
    };
    let input = TextField::new(edit)
        .placeholder(placeholder)
        .secret(secret)
        .disabled(disabled)
        .width(FIELD_WIDTH)
        .build(
            ui,
            &page.theme,
            ("field", id),
            move |edit| Message::Edit(id, edit),
            Some(Message::Commit(id)),
            Some(Message::Cancel(id)),
        )?;
    let mut row = SettingRow::new(title).control(input);
    if let Some(info) = info {
        row = row.info(info);
    }
    Ok(row)
}

/// 模型状态行：装没装、装的哪一版、目录在哪。
fn model_status_row(
    ui: &mut Ui<Message>,
    page: &Page,
    dir: Option<&std::path::Path>,
    install: Option<&ModelInstall>,
) -> Result<NodeId, RenderError> {
    let detail = match install {
        Some(ModelInstall::Installed { model_bytes, .. }) if *model_bytes == MODEL_BYTES => {
            tr_args(
                "voice.model_installed",
                &[("size", &megabytes(*model_bytes))],
            )
        }
        Some(ModelInstall::Installed { model_bytes, .. }) => tr_args(
            "voice.model_size_differs",
            &[
                ("size", &megabytes(*model_bytes)),
                ("expected", &megabytes(MODEL_BYTES)),
            ],
        ),
        Some(ModelInstall::Incomplete { .. }) => tr("voice.model_incomplete").to_owned(),
        Some(ModelInstall::Missing) => tr("voice.model_missing").to_owned(),
        None => tr("common.no_data_dir").to_owned(),
    };
    let mut row = SettingRow::new(tr("voice.model"))
        .info(tr("voice.model_info"))
        .detail(&detail);
    if let Some(dir) = dir {
        let path = dir.display().to_string();
        row = row.below(paragraph(ui, &page.theme, &path, None)?);
    }
    row.build(ui, &page.theme)
}

/// 下载行：按钮与说明随下载状态变（待机 / 确认 / 下载中 / 校验 / 失败 / 取消）。
fn model_download_row(
    ui: &mut Ui<Message>,
    page: &Page,
    install: Option<&ModelInstall>,
) -> Result<NodeId, RenderError> {
    let theme = &page.theme;
    let state = page.settings.voice_model.state();
    let installed = matches!(install, Some(ModelInstall::Installed { .. }));
    let mut row = SettingRow::new(tr("voice.model_download"));
    // Button::primary() 无参（置位式），primary 为假时不能调
    let button = |ui: &mut Ui<Message>, label: &str, primary: bool, message: Message| {
        let mut button = Button::new(label);
        if primary {
            button = button.primary();
        }
        button.build(ui, theme, ("voice-model", label), message)
    };
    match &state {
        VoiceModelState::Idle | VoiceModelState::Done if installed => {
            row = row.detail(tr("voice.model_ready"));
        }
        VoiceModelState::Idle => {
            let node = button(ui, tr("voice.download"), false, Message::VoiceModelAsk)?;
            row = row.control(node);
        }
        VoiceModelState::Confirming => {
            let nodes = vec![
                button(ui, tr("voice.download"), true, Message::VoiceModelConfirm)?,
                button(ui, tr("voice.not_now"), false, Message::VoiceModelCancel)?,
            ];
            row = row.control(button_row(ui, page, &nodes)?).below(paragraph(
                ui,
                theme,
                tr("voice.download_confirm"),
                None,
            )?);
        }
        VoiceModelState::Downloading { done, total } => {
            let node = button(ui, tr("voice.cancel"), false, Message::VoiceModelCancel)?;
            let text = if *total > 0 {
                tr_args(
                    "voice.downloading",
                    &[("done", &megabytes(*done)), ("total", &megabytes(*total))],
                )
            } else {
                tr("voice.connecting").to_owned()
            };
            let fraction = if *total > 0 {
                *done as f32 / *total as f32
            } else {
                0.0
            };
            row = row
                .control(node)
                .below(paragraph(ui, theme, &text, None)?)
                .footer(ProgressBar::new(fraction).build(ui, theme)?);
        }
        VoiceModelState::Verifying => {
            let node = button(ui, tr("voice.cancel"), false, Message::VoiceModelCancel)?;
            row = row
                .control(node)
                .below(paragraph(ui, theme, tr("voice.verifying"), None)?);
        }
        VoiceModelState::Done => {
            // 装好了但状态行还没查到（目录被改过之类）：给个重新下载的入口
            let node = button(ui, tr("voice.download"), false, Message::VoiceModelAsk)?;
            row = row
                .control(node)
                .below(paragraph(ui, theme, tr("voice.download_done"), None)?);
        }
        VoiceModelState::Failed(reason) => {
            let node = button(ui, tr("voice.retry"), false, Message::VoiceModelAsk)?;
            let text = describe(reason);
            row = row.control(node).below(paragraph(ui, theme, &text, None)?);
        }
        VoiceModelState::Cancelled => {
            let node = button(ui, tr("voice.download"), false, Message::VoiceModelAsk)?;
            row = row
                .control(node)
                .below(paragraph(ui, theme, tr("voice.cancelled"), None)?);
        }
    }
    row.build(ui, theme)
}

/// 一排按钮（确认态的「下载 / 暂不下载」）。
fn button_row(ui: &mut Ui<Message>, page: &Page, nodes: &[NodeId]) -> Result<NodeId, RenderError> {
    ui.scene().node(
        Style {
            flex_direction: FlexDirection::Row,
            gap: page.gap(8.0),
            ..Style::default()
        },
        Visual::Group,
        nodes,
    )
}

/// 下载失败的原因说成人话。
fn describe(reason: &FailReason) -> String {
    match reason {
        FailReason::NotConfigured => tr("voice.download_not_configured").to_owned(),
        FailReason::NoDataDir => tr("common.no_data_dir").to_owned(),
        FailReason::Checksum => tr("voice.download_bad_checksum").to_owned(),
        FailReason::Network(detail) | FailReason::Io(detail) => {
            tr_args("voice.download_failed", &[("error", detail)])
        }
    }
}
