//! 键盘快捷键配置与匹配（参照 RustDesk 的 keyboard-shortcuts 行为）。
//!
//! 仅 Windows 桌面端使用：本地配置保存启用开关、透传开关和按键绑定列表；
//! 远程会话激活时匹配已绑定的修饰键组合，命中后由本机执行对应动作，
//! 不再把该组合转发到被控端。

use eframe::egui::{Key, Modifiers};
use serde::{Deserialize, Serialize};

/// 快捷键修饰键；Windows/Linux 上 Ctrl 归一化为 `Primary`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShortcutModifier {
    /// Ctrl 键（Windows 上唯一的控制修饰键）
    Primary,
    /// Alt 键
    Alt,
    /// Shift 键
    Shift,
    /// 其他平台或未来版本可能出现的修饰键，加载时忽略，不参与匹配
    #[serde(other)]
    Other,
}

/// 一条快捷键绑定：动作 id + 修饰键集合 + 物理键名。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShortcutBinding {
    /// 动作 id（与 RustDesk 动作 id 保持一致）
    pub action: String,
    /// 修饰键（保存时按 `Primary, Alt, Shift` 规范化顺序）
    #[serde(default)]
    pub mods: Vec<ShortcutModifier>,
    /// 物理键名（如 `p`、`delete`、`arrow_left`、`digit1`）
    pub key: String,
}

/// 持久化的快捷键配置；`bindings` 缺失表示首次启用时需要播种默认绑定。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ShortcutConfig {
    /// 是否在远程会话中启用键盘快捷键
    pub enabled: bool,
    /// 是否透传：开启后暂停全部快捷键，所有按键直接发送到被控端
    pub pass_through: bool,
    /// 已绑定列表；`None` 表示从未配置过，`Some(vec![])` 表示用户已手动清空
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bindings: Option<Vec<ShortcutBinding>>,
}

/// 远程会话可由快捷键触发的动作（仅包含本项目实际具备的功能）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShortcutAction {
    SendCtrlAltDel,
    ToggleFullscreen,
    SwitchDisplayNext,
    SwitchDisplayPrev,
    SwitchDisplayAll,
    Screenshot,
    InsertLock,
    ToggleRecording,
    SwitchSides,
    RestartRemote,
    ToggleShowRemoteCursor,
    ToggleZoomCursor,
    ToggleFollowRemoteCursor,
    ToggleFollowRemoteWindow,
    ToggleQualityMonitor,
    ToggleShowMyCursor,
    ToggleReverseMouseWheel,
    ToggleSwapLeftRightMouse,
    ToggleEnableFileCopyPaste,
    ToggleMute,
    ToggleBlockInput,
    ToggleLockAfterSessionEnd,
    ImageQualityBest,
    ImageQualityBalanced,
    ImageQualityLow,
    KeyboardModeLegacy,
    KeyboardModeMap,
    KeyboardModeTranslate,
    ToggleViewOnly,
    ToggleChat,
    ToggleVoiceCall,
    /// 显示/隐藏整个远程工具栏（对应 RustDesk `toggle_toolbar`）
    ToggleToolbar,
    /// 固定/取消固定远程工具栏（对应 RustDesk `pin_toolbar`）
    PinToolbar,
    /// 切换为原始比例显示（对应 RustDesk `view_mode_original`）
    ViewModeOriginal,
    /// 切换为自适应显示（对应 RustDesk `view_mode_adaptive`）
    ViewModeAdaptive,
    /// 切换为自定义比例显示（对应 RustDesk `view_mode_custom`）
    ViewModeCustom,
    /// 禁用/启用剪贴板同步（对应 RustDesk `toggle_disable_clipboard`）
    ToggleDisableClipboard,
    /// 切换 4:4:4 真彩色（对应 RustDesk `toggle_true_color`）
    ToggleTrueColor,
    /// 拔出全部虚拟显示器（对应 RustDesk `plug_out_all_virtual_displays`）
    PlugOutAllVirtualDisplays,
    CodecAuto,
    CodecVp8,
    CodecVp9,
    CodecAv1,
    CodecH264,
    CodecH265,
    /// 关闭当前会话标签页（对应 RustDesk `close_tab`）
    CloseTab,
    /// 切换到下一个会话标签页（对应 RustDesk `switch_tab_next`）
    SwitchTabNext,
    /// 切换到上一个会话标签页（对应 RustDesk `switch_tab_prev`）
    SwitchTabPrev,
}

impl ShortcutAction {
    /// 与 RustDesk 一致的动作 id（用于持久化、冲突判断与默认绑定）。
    pub fn id(self) -> &'static str {
        match self {
            Self::SendCtrlAltDel => "send_ctrl_alt_del",
            Self::ToggleFullscreen => "toggle_fullscreen",
            Self::SwitchDisplayNext => "switch_display_next",
            Self::SwitchDisplayPrev => "switch_display_prev",
            Self::SwitchDisplayAll => "switch_display_all",
            Self::Screenshot => "screenshot",
            Self::InsertLock => "insert_lock",
            Self::ToggleRecording => "toggle_recording",
            Self::SwitchSides => "switch_sides",
            Self::RestartRemote => "restart_remote",
            Self::ToggleShowRemoteCursor => "toggle_show_remote_cursor",
            Self::ToggleZoomCursor => "toggle_zoom_cursor",
            Self::ToggleFollowRemoteCursor => "toggle_follow_remote_cursor",
            Self::ToggleFollowRemoteWindow => "toggle_follow_remote_window",
            Self::ToggleQualityMonitor => "toggle_quality_monitor",
            Self::ToggleShowMyCursor => "toggle_show_my_cursor",
            Self::ToggleReverseMouseWheel => "toggle_reverse_mouse_wheel",
            Self::ToggleSwapLeftRightMouse => "toggle_swap_left_right_mouse",
            Self::ToggleEnableFileCopyPaste => "toggle_enable_file_copy_paste",
            Self::ToggleMute => "toggle_mute",
            Self::ToggleBlockInput => "toggle_block_input",
            Self::ToggleLockAfterSessionEnd => "toggle_lock_after_session_end",
            Self::ImageQualityBest => "image_quality_best",
            Self::ImageQualityBalanced => "image_quality_balanced",
            Self::ImageQualityLow => "image_quality_low",
            Self::KeyboardModeLegacy => "keyboard_mode_legacy",
            Self::KeyboardModeMap => "keyboard_mode_map",
            Self::KeyboardModeTranslate => "keyboard_mode_translate",
            Self::ToggleViewOnly => "toggle_view_only",
            Self::ToggleChat => "toggle_chat",
            Self::ToggleVoiceCall => "toggle_voice_call",
            Self::ToggleToolbar => "toggle_toolbar",
            Self::PinToolbar => "pin_toolbar",
            Self::ViewModeOriginal => "view_mode_original",
            Self::ViewModeAdaptive => "view_mode_adaptive",
            Self::ViewModeCustom => "view_mode_custom",
            Self::ToggleDisableClipboard => "toggle_disable_clipboard",
            Self::ToggleTrueColor => "toggle_true_color",
            Self::PlugOutAllVirtualDisplays => "plug_out_all_virtual_displays",
            Self::CodecAuto => "codec_auto",
            Self::CodecVp8 => "codec_vp8",
            Self::CodecVp9 => "codec_vp9",
            Self::CodecAv1 => "codec_av1",
            Self::CodecH264 => "codec_h264",
            Self::CodecH265 => "codec_h265",
            Self::CloseTab => "close_tab",
            Self::SwitchTabNext => "switch_tab_next",
            Self::SwitchTabPrev => "switch_tab_prev",
        }
    }

    /// 设置页显示名称。
    pub fn label(self) -> &'static str {
        match self {
            Self::SendCtrlAltDel => "发送 Ctrl + Alt + Del",
            Self::ToggleFullscreen => "切换全屏",
            Self::SwitchDisplayNext => "切换到下一个显示器",
            Self::SwitchDisplayPrev => "切换到上一个显示器",
            Self::SwitchDisplayAll => "全部显示器",
            Self::Screenshot => "截图",
            Self::InsertLock => "锁定远端",
            Self::ToggleRecording => "开始/停止会话录制",
            Self::SwitchSides => "切换控制端",
            Self::RestartRemote => "重启远端设备",
            Self::ToggleShowRemoteCursor => "显示远端光标",
            Self::ToggleZoomCursor => "缩放光标",
            Self::ToggleFollowRemoteCursor => "跟随远端光标",
            Self::ToggleFollowRemoteWindow => "跟随远端窗口焦点",
            Self::ToggleQualityMonitor => "显示质量监测",
            Self::ToggleShowMyCursor => "显示我的光标",
            Self::ToggleReverseMouseWheel => "鼠标滚轮反向",
            Self::ToggleSwapLeftRightMouse => "交换鼠标左右键",
            Self::ToggleEnableFileCopyPaste => "允许复制粘贴文件",
            Self::ToggleMute => "静音/取消静音",
            Self::ToggleBlockInput => "阻止/解除阻止用户输入",
            Self::ToggleLockAfterSessionEnd => "会话结束后锁定",
            Self::ImageQualityBest => "高清",
            Self::ImageQualityBalanced => "均衡",
            Self::ImageQualityLow => "流畅（省带宽）",
            Self::KeyboardModeLegacy => "传统模式",
            Self::KeyboardModeMap => "1:1 传输",
            Self::KeyboardModeTranslate => "翻译模式",
            Self::ToggleViewOnly => "只读模式",
            Self::ToggleChat => "文字聊天",
            Self::ToggleVoiceCall => "语音通话",
            Self::ToggleToolbar => "显示/隐藏工具栏",
            Self::PinToolbar => "固定/取消固定工具栏",
            Self::ViewModeOriginal => "原始比例显示",
            Self::ViewModeAdaptive => "自适应显示",
            Self::ViewModeCustom => "自定义比例显示",
            Self::ToggleDisableClipboard => "禁用剪贴板",
            Self::ToggleTrueColor => "真彩色 (4:4:4)",
            Self::PlugOutAllVirtualDisplays => "拔出全部虚拟显示器",
            Self::CodecAuto => "自动（编解码）",
            Self::CodecVp8 => "VP8",
            Self::CodecVp9 => "VP9",
            Self::CodecAv1 => "AV1",
            Self::CodecH264 => "H.264",
            Self::CodecH265 => "H.265",
            Self::CloseTab => "关闭标签页",
            Self::SwitchTabNext => "切换到下一个标签页",
            Self::SwitchTabPrev => "切换到上一个标签页",
        }
    }

    /// 由持久化的动作 id 还原动作；未知 id 返回 `None`。
    pub fn from_id(id: &str) -> Option<Self> {
        Some(match id {
            "send_ctrl_alt_del" => Self::SendCtrlAltDel,
            "toggle_fullscreen" => Self::ToggleFullscreen,
            "switch_display_next" => Self::SwitchDisplayNext,
            "switch_display_prev" => Self::SwitchDisplayPrev,
            "switch_display_all" => Self::SwitchDisplayAll,
            "screenshot" => Self::Screenshot,
            "insert_lock" => Self::InsertLock,
            "toggle_recording" => Self::ToggleRecording,
            "switch_sides" => Self::SwitchSides,
            "restart_remote" => Self::RestartRemote,
            "toggle_show_remote_cursor" => Self::ToggleShowRemoteCursor,
            "toggle_zoom_cursor" => Self::ToggleZoomCursor,
            "toggle_follow_remote_cursor" => Self::ToggleFollowRemoteCursor,
            "toggle_follow_remote_window" => Self::ToggleFollowRemoteWindow,
            "toggle_quality_monitor" => Self::ToggleQualityMonitor,
            "toggle_show_my_cursor" => Self::ToggleShowMyCursor,
            "toggle_reverse_mouse_wheel" => Self::ToggleReverseMouseWheel,
            "toggle_swap_left_right_mouse" => Self::ToggleSwapLeftRightMouse,
            "toggle_enable_file_copy_paste" => Self::ToggleEnableFileCopyPaste,
            "toggle_mute" => Self::ToggleMute,
            "toggle_block_input" => Self::ToggleBlockInput,
            "toggle_lock_after_session_end" => Self::ToggleLockAfterSessionEnd,
            "image_quality_best" => Self::ImageQualityBest,
            "image_quality_balanced" => Self::ImageQualityBalanced,
            "image_quality_low" => Self::ImageQualityLow,
            "keyboard_mode_legacy" => Self::KeyboardModeLegacy,
            "keyboard_mode_map" => Self::KeyboardModeMap,
            "keyboard_mode_translate" => Self::KeyboardModeTranslate,
            "toggle_view_only" => Self::ToggleViewOnly,
            "toggle_chat" => Self::ToggleChat,
            "toggle_voice_call" => Self::ToggleVoiceCall,
            "toggle_toolbar" => Self::ToggleToolbar,
            "pin_toolbar" => Self::PinToolbar,
            "view_mode_original" => Self::ViewModeOriginal,
            "view_mode_adaptive" => Self::ViewModeAdaptive,
            "view_mode_custom" => Self::ViewModeCustom,
            "toggle_disable_clipboard" => Self::ToggleDisableClipboard,
            "toggle_true_color" => Self::ToggleTrueColor,
            "plug_out_all_virtual_displays" => Self::PlugOutAllVirtualDisplays,
            "codec_auto" => Self::CodecAuto,
            "codec_vp8" => Self::CodecVp8,
            "codec_vp9" => Self::CodecVp9,
            "codec_av1" => Self::CodecAv1,
            "codec_h264" => Self::CodecH264,
            "codec_h265" => Self::CodecH265,
            "close_tab" => Self::CloseTab,
            "switch_tab_next" => Self::SwitchTabNext,
            "switch_tab_prev" => Self::SwitchTabPrev,
            _ => return None,
        })
    }
}

/// 动作分组定义，按 RustDesk 快捷键页的分组顺序与入口顺序排列。
pub const ACTION_GROUPS: &[(&str, &[ShortcutAction])] = &[
    (
        "显示器",
        &[
            ShortcutAction::SwitchDisplayNext,
            ShortcutAction::SwitchDisplayPrev,
            ShortcutAction::SwitchDisplayAll,
        ],
    ),
    (
        "控制操作",
        &[
            ShortcutAction::SendCtrlAltDel,
            ShortcutAction::RestartRemote,
            ShortcutAction::InsertLock,
            ShortcutAction::SwitchSides,
            ShortcutAction::ToggleBlockInput,
            ShortcutAction::ToggleRecording,
            ShortcutAction::Screenshot,
        ],
    ),
    (
        "显示",
        &[
            ShortcutAction::ViewModeOriginal,
            ShortcutAction::ViewModeAdaptive,
            ShortcutAction::ViewModeCustom,
            ShortcutAction::PlugOutAllVirtualDisplays,
            ShortcutAction::ToggleShowRemoteCursor,
            ShortcutAction::ToggleZoomCursor,
            ShortcutAction::ToggleFollowRemoteCursor,
            ShortcutAction::ToggleFollowRemoteWindow,
            ShortcutAction::ToggleQualityMonitor,
            ShortcutAction::ToggleMute,
            ShortcutAction::ToggleEnableFileCopyPaste,
            ShortcutAction::ToggleDisableClipboard,
            ShortcutAction::ToggleLockAfterSessionEnd,
            ShortcutAction::ToggleTrueColor,
        ],
    ),
    (
        "图像质量",
        &[
            ShortcutAction::ImageQualityBest,
            ShortcutAction::ImageQualityBalanced,
            ShortcutAction::ImageQualityLow,
        ],
    ),
    (
        "编解码",
        &[
            ShortcutAction::CodecAuto,
            ShortcutAction::CodecVp8,
            ShortcutAction::CodecVp9,
            ShortcutAction::CodecAv1,
            ShortcutAction::CodecH264,
            ShortcutAction::CodecH265,
        ],
    ),
    (
        "键盘",
        &[
            ShortcutAction::KeyboardModeMap,
            ShortcutAction::KeyboardModeTranslate,
            ShortcutAction::KeyboardModeLegacy,
            ShortcutAction::ToggleViewOnly,
            ShortcutAction::ToggleShowMyCursor,
            ShortcutAction::ToggleReverseMouseWheel,
            ShortcutAction::ToggleSwapLeftRightMouse,
        ],
    ),
    (
        "聊天",
        &[ShortcutAction::ToggleChat, ShortcutAction::ToggleVoiceCall],
    ),
    (
        "其他",
        &[
            ShortcutAction::ToggleFullscreen,
            ShortcutAction::ToggleToolbar,
            ShortcutAction::PinToolbar,
            ShortcutAction::CloseTab,
            ShortcutAction::SwitchTabNext,
            ShortcutAction::SwitchTabPrev,
        ],
    ),
];

/// 查找动作 id 对应的中文名称，用于冲突提示；未知 id 回退为 id 本身。
pub fn action_label(id: &str) -> String {
    ShortcutAction::from_id(id)
        .map(|a| a.label().to_string())
        .unwrap_or_else(|| id.to_string())
}

/// 规整修饰键顺序并去重，同时丢弃未知修饰键。
pub fn canonical_modifiers(mods: &[ShortcutModifier]) -> Vec<ShortcutModifier> {
    let mut out = Vec::with_capacity(3);
    for m in [
        ShortcutModifier::Primary,
        ShortcutModifier::Alt,
        ShortcutModifier::Shift,
    ] {
        if mods.contains(&m) {
            out.push(m);
        }
    }
    out
}

fn modifiers_equal(a: &[ShortcutModifier], b: &[ShortcutModifier]) -> bool {
    canonical_modifiers(a) == canonical_modifiers(b)
}

/// 把 egui 修饰键状态转换为规范顺序的快捷键修饰键（Windows：Ctrl → Primary）。
pub fn mods_from_egui(modifiers: &Modifiers) -> Vec<ShortcutModifier> {
    let mut mods = Vec::new();
    if modifiers.ctrl {
        mods.push(ShortcutModifier::Primary);
    }
    if modifiers.alt {
        mods.push(ShortcutModifier::Alt);
    }
    if modifiers.shift {
        mods.push(ShortcutModifier::Shift);
    }
    mods
}

/// 将 egui 按键映射为 RustDesk 风格物理键名；不可绑定的键（如 F13、符号键、Esc）返回 `None`。
pub fn key_name(key: Key) -> Option<&'static str> {
    use Key as K;
    Some(match key {
        K::A => "a",
        K::B => "b",
        K::C => "c",
        K::D => "d",
        K::E => "e",
        K::F => "f",
        K::G => "g",
        K::H => "h",
        K::I => "i",
        K::J => "j",
        K::K => "k",
        K::L => "l",
        K::M => "m",
        K::N => "n",
        K::O => "o",
        K::P => "p",
        K::Q => "q",
        K::R => "r",
        K::S => "s",
        K::T => "t",
        K::U => "u",
        K::V => "v",
        K::W => "w",
        K::X => "x",
        K::Y => "y",
        K::Z => "z",
        K::Num0 => "digit0",
        K::Num1 => "digit1",
        K::Num2 => "digit2",
        K::Num3 => "digit3",
        K::Num4 => "digit4",
        K::Num5 => "digit5",
        K::Num6 => "digit6",
        K::Num7 => "digit7",
        K::Num8 => "digit8",
        K::Num9 => "digit9",
        K::F1 => "f1",
        K::F2 => "f2",
        K::F3 => "f3",
        K::F4 => "f4",
        K::F5 => "f5",
        K::F6 => "f6",
        K::F7 => "f7",
        K::F8 => "f8",
        K::F9 => "f9",
        K::F10 => "f10",
        K::F11 => "f11",
        K::F12 => "f12",
        K::Delete => "delete",
        K::Backspace => "backspace",
        K::Tab => "tab",
        K::Space => "space",
        K::Home => "home",
        K::End => "end",
        K::PageUp => "page_up",
        K::PageDown => "page_down",
        K::Insert => "insert",
        K::Enter => "enter",
        K::ArrowLeft => "arrow_left",
        K::ArrowRight => "arrow_right",
        K::ArrowUp => "arrow_up",
        K::ArrowDown => "arrow_down",
        _ => return None,
    })
}

/// 从按键事件取物理键名，缺少物理键时回退逻辑键。
pub fn key_name_for_event(key: Key, physical_key: Option<Key>) -> Option<&'static str> {
    key_name(physical_key.unwrap_or(key))
}

/// 纯修饰键与锁定键在录制时静默忽略，不提示“不支持”。
pub fn is_modifier_key(key: Key) -> bool {
    matches!(
        key,
        Key::ShiftLeft
            | Key::ShiftRight
            | Key::ControlLeft
            | Key::ControlRight
            | Key::AltLeft
            | Key::AltRight
            | Key::SuperLeft
            | Key::SuperRight
            | Key::CapsLock
            | Key::NumLock
            | Key::ScrollLock
            | Key::Fn
    )
}

/// 键名的界面显示文案（如 delete → Del、arrow_left → Left、digit1 → 1）。
pub fn key_display(key: &str) -> String {
    match key {
        "delete" => "Del".to_string(),
        "backspace" => "Backspace".to_string(),
        "enter" => "Enter".to_string(),
        "tab" => "Tab".to_string(),
        "space" => "Space".to_string(),
        "arrow_left" => "Left".to_string(),
        "arrow_right" => "Right".to_string(),
        "arrow_up" => "Up".to_string(),
        "arrow_down" => "Down".to_string(),
        "home" => "Home".to_string(),
        "end" => "End".to_string(),
        "page_up" => "PgUp".to_string(),
        "page_down" => "PgDn".to_string(),
        "insert" => "Ins".to_string(),
        other => match other.strip_prefix("digit") {
            Some(n) => n.to_string(),
            None => other.to_uppercase(),
        },
    }
}

/// 把绑定格式化为界面可读组合键（如 `Ctrl+Alt+Shift+P`）。
pub fn format_binding(key: &str, mods: &[ShortcutModifier]) -> String {
    let mut parts: Vec<String> = Vec::new();
    for m in canonical_modifiers(mods) {
        parts.push(
            match m {
                ShortcutModifier::Primary => "Ctrl",
                ShortcutModifier::Alt => "Alt",
                ShortcutModifier::Shift => "Shift",
                ShortcutModifier::Other => continue,
            }
            .to_string(),
        );
    }
    parts.push(key_display(key));
    parts.join("+")
}

/// RustDesk 一致的默认绑定（仅保留本项目已实现的动作）。
pub fn default_bindings() -> Vec<ShortcutBinding> {
    let prefix = || {
        vec![
            ShortcutModifier::Primary,
            ShortcutModifier::Alt,
            ShortcutModifier::Shift,
        ]
    };
    let bind = |action: ShortcutAction, key: &str| ShortcutBinding {
        action: action.id().to_string(),
        mods: prefix(),
        key: key.to_string(),
    };
    vec![
        bind(ShortcutAction::SendCtrlAltDel, "delete"),
        bind(ShortcutAction::ToggleFullscreen, "enter"),
        bind(ShortcutAction::SwitchDisplayNext, "arrow_right"),
        bind(ShortcutAction::SwitchDisplayPrev, "arrow_left"),
        bind(ShortcutAction::Screenshot, "p"),
        bind(ShortcutAction::ToggleShowRemoteCursor, "m"),
        bind(ShortcutAction::ToggleMute, "s"),
        bind(ShortcutAction::ToggleBlockInput, "i"),
        bind(ShortcutAction::ToggleChat, "c"),
    ]
}

impl ShortcutConfig {
    /// 当前绑定列表（未配置过时为空）。
    pub fn bindings(&self) -> &[ShortcutBinding] {
        self.bindings.as_deref().unwrap_or(&[])
    }

    /// 设置启用开关；首次启用且配置中从未出现 `bindings` 时播种默认绑定。
    pub fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
        if enabled && self.bindings.is_none() {
            self.bindings = Some(default_bindings());
        }
    }

    /// 设置是否透传（暂停全部快捷键）。
    pub fn set_pass_through(&mut self, pass_through: bool) {
        self.pass_through = pass_through;
    }

    /// 查询某个动作当前绑定。
    pub fn binding_for(&self, action: ShortcutAction) -> Option<&ShortcutBinding> {
        self.bindings().iter().find(|b| b.action == action.id())
    }

    /// 查询与 `(key, mods)` 冲突的其他动作 id（排除正在编辑的动作自身）。
    pub fn conflict_with(
        &self,
        action_id: &str,
        key: &str,
        mods: &[ShortcutModifier],
    ) -> Option<&str> {
        self.bindings().iter().find_map(|b| {
            if b.action == action_id || b.key != key {
                return None;
            }
            modifiers_equal(&b.mods, mods).then_some(b.action.as_str())
        })
    }

    /// 写入或清除某动作的绑定；替换冲突时同时清除 `clear_action_id` 的旧绑定。
    pub fn set_binding(
        &mut self,
        action_id: &str,
        binding: Option<ShortcutBinding>,
        clear_action_id: Option<&str>,
    ) {
        let mut list = self.bindings.take().unwrap_or_default();
        list.retain(|b| b.action != action_id && Some(b.action.as_str()) != clear_action_id);
        if let Some(binding) = binding {
            list.push(binding);
        }
        self.bindings = Some(list);
    }

    /// 清除某动作的绑定。
    pub fn clear_binding(&mut self, action: ShortcutAction) {
        self.set_binding(action.id(), None, None);
    }

    /// 恢复默认绑定（不改变启用与透传开关）。
    pub fn reset_to_defaults(&mut self) {
        self.bindings = Some(default_bindings());
    }

    /// 匹配按键事件；返回命中的动作 id（未知动作 id 也会被吞掉，交由上层做无操作处理）。
    ///
    /// 关闭、透传、空修饰键绑定以及不完整修饰键组合都不会命中。
    pub fn match_event(&self, key: &str, mods: &[ShortcutModifier]) -> Option<&str> {
        if !self.enabled || self.pass_through {
            return None;
        }
        let mods = canonical_modifiers(mods);
        if mods.is_empty() {
            return None;
        }
        self.bindings().iter().find_map(|b| {
            if b.mods.is_empty() || b.key != key {
                return None;
            }
            modifiers_equal(&b.mods, &mods).then_some(b.action.as_str())
        })
    }
}

/// 容错反序列化 `keyboard_shortcuts`：该字段损坏时只回退默认快捷键配置，
/// 不影响其余应用配置加载。
pub fn deserialize_shortcut_config<'de, D>(deserializer: D) -> Result<ShortcutConfig, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value::<ShortcutConfig>(value).unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctrl_alt_shift() -> Vec<ShortcutModifier> {
        vec![
            ShortcutModifier::Shift,
            ShortcutModifier::Alt,
            ShortcutModifier::Primary,
        ]
    }

    #[test]
    fn 默认配置与默认绑定对齐_rustdesk_子集() {
        let mut cfg = ShortcutConfig::default();
        assert!(!cfg.enabled);
        assert!(!cfg.pass_through);
        assert!(cfg.bindings.is_none());
        assert!(cfg.bindings().is_empty());
        assert!(cfg.match_event("p", &ctrl_alt_shift()).is_none());

        cfg.set_enabled(true);
        assert_eq!(cfg.bindings(), default_bindings().as_slice());
        let actions: Vec<&str> = default_bindings()
            .iter()
            .map(|b| ShortcutAction::from_id(&b.action).unwrap().id())
            .collect();
        assert_eq!(
            actions,
            vec![
                "send_ctrl_alt_del",
                "toggle_fullscreen",
                "switch_display_next",
                "switch_display_prev",
                "screenshot",
                "toggle_show_remote_cursor",
                "toggle_mute",
                "toggle_block_input",
                "toggle_chat",
            ]
        );
        assert_eq!(cfg.match_event("p", &ctrl_alt_shift()), Some("screenshot"));
        assert_eq!(
            cfg.match_event("i", &ctrl_alt_shift()),
            Some("toggle_block_input")
        );
        assert_eq!(cfg.match_event("c", &ctrl_alt_shift()), Some("toggle_chat"));
        assert_eq!(
            cfg.match_event("delete", &ctrl_alt_shift()),
            Some("send_ctrl_alt_del")
        );
    }

    #[test]
    fn 启用时保留已清空的绑定列表() {
        let mut cfg = ShortcutConfig {
            enabled: false,
            pass_through: false,
            bindings: Some(Vec::new()),
        };
        cfg.set_enabled(true);
        assert!(cfg.bindings.is_some() && cfg.bindings().is_empty());
        cfg.set_enabled(false);
        cfg.set_enabled(true);
        assert!(cfg.bindings.is_some() && cfg.bindings().is_empty());
    }

    #[test]
    fn 匹配要求启用未透传且修饰键完全一致() {
        let mut cfg = ShortcutConfig::default();
        cfg.set_enabled(true);
        assert!(cfg.match_event("p", &ctrl_alt_shift()).is_some());

        // 缺少任一修饰键都不命中
        assert!(cfg.match_event("p", &[ShortcutModifier::Primary]).is_none());
        assert!(
            cfg.match_event("p", &[ShortcutModifier::Primary, ShortcutModifier::Alt])
                .is_none()
        );
        // 重复修饰键按集合处理
        let dup = [
            ShortcutModifier::Primary,
            ShortcutModifier::Primary,
            ShortcutModifier::Alt,
            ShortcutModifier::Shift,
        ];
        assert_eq!(cfg.match_event("p", &dup), Some("screenshot"));

        cfg.set_pass_through(true);
        assert!(cfg.match_event("p", &ctrl_alt_shift()).is_none());
        cfg.set_pass_through(false);
        cfg.set_enabled(false);
        assert!(cfg.match_event("p", &ctrl_alt_shift()).is_none());
    }

    #[test]
    fn 空修饰键与未知动作处理() {
        let cfg = ShortcutConfig {
            enabled: true,
            pass_through: false,
            bindings: Some(vec![
                ShortcutBinding {
                    action: "screenshot".into(),
                    mods: Vec::new(),
                    key: "p".into(),
                },
                ShortcutBinding {
                    action: "future_action".into(),
                    mods: vec![ShortcutModifier::Alt],
                    key: "q".into(),
                },
            ]),
        };
        assert!(cfg.match_event("p", &[]).is_none());
        assert!(cfg.match_event("p", &[ShortcutModifier::Alt]).is_none());
        assert_eq!(
            cfg.match_event("q", &[ShortcutModifier::Alt]),
            Some("future_action")
        );
        assert!(ShortcutAction::from_id("future_action").is_none());
    }

    #[test]
    fn 修饰键规范化与显示顺序() {
        assert_eq!(
            canonical_modifiers(&ctrl_alt_shift()),
            vec![
                ShortcutModifier::Primary,
                ShortcutModifier::Alt,
                ShortcutModifier::Shift
            ]
        );
        assert_eq!(
            canonical_modifiers(&[
                ShortcutModifier::Other,
                ShortcutModifier::Shift,
                ShortcutModifier::Primary
            ]),
            vec![ShortcutModifier::Primary, ShortcutModifier::Shift]
        );
        assert_eq!(format_binding("p", &ctrl_alt_shift()), "Ctrl+Alt+Shift+P");
        assert_eq!(
            format_binding("delete", &[ShortcutModifier::Primary]),
            "Ctrl+Del"
        );
        assert_eq!(format_binding("digit1", &[ShortcutModifier::Alt]), "Alt+1");
        assert_eq!(
            format_binding("arrow_left", &ctrl_alt_shift()),
            "Ctrl+Alt+Shift+Left"
        );
        assert_eq!(key_display("page_up"), "PgUp");
        assert_eq!(key_display("f12"), "F12");
    }

    #[test]
    fn 绑定写入清除与冲突替换() {
        let mut cfg = ShortcutConfig::default();
        cfg.set_enabled(true);
        assert!(cfg.binding_for(ShortcutAction::Screenshot).is_some());

        // 截图改绑到 Q：旧绑定移除，新绑定添加
        let new_binding = ShortcutBinding {
            action: ShortcutAction::Screenshot.id().into(),
            mods: vec![ShortcutModifier::Primary],
            key: "q".into(),
        };
        assert_eq!(
            cfg.conflict_with("screenshot", "q", &[ShortcutModifier::Primary]),
            None
        );
        cfg.set_binding(ShortcutAction::Screenshot.id(), Some(new_binding), None);
        let shots: Vec<_> = cfg
            .bindings()
            .iter()
            .filter(|b| b.action == "screenshot")
            .collect();
        assert_eq!(shots.len(), 1);
        assert_eq!(shots[0].key, "q");

        // 将聊天改绑到同一组合并替换截图
        let conflict = cfg
            .conflict_with("toggle_chat", "q", &[ShortcutModifier::Primary])
            .map(str::to_string);
        assert_eq!(conflict.as_deref(), Some("screenshot"));
        // 编辑自身不算冲突
        assert_eq!(
            cfg.conflict_with("screenshot", "q", &[ShortcutModifier::Primary]),
            None
        );
        let chat_binding = ShortcutBinding {
            action: ShortcutAction::ToggleChat.id().into(),
            mods: vec![ShortcutModifier::Primary],
            key: "q".into(),
        };
        cfg.set_binding(
            ShortcutAction::ToggleChat.id(),
            Some(chat_binding),
            conflict.as_deref(),
        );
        assert!(cfg.binding_for(ShortcutAction::Screenshot).is_none());
        assert_eq!(
            cfg.binding_for(ShortcutAction::ToggleChat).unwrap().key,
            "q"
        );

        // 清除单个绑定
        cfg.clear_binding(ShortcutAction::ToggleChat);
        assert!(cfg.binding_for(ShortcutAction::ToggleChat).is_none());

        // 恢复默认
        cfg.reset_to_defaults();
        assert_eq!(cfg.bindings(), default_bindings().as_slice());
    }

    #[test]
    fn 按键名映射与不支持按键判定() {
        assert_eq!(key_name(Key::A), Some("a"));
        assert_eq!(key_name(Key::Num0), Some("digit0"));
        assert_eq!(key_name(Key::F12), Some("f12"));
        assert_eq!(key_name(Key::Enter), Some("enter"));
        assert_eq!(key_name(Key::Delete), Some("delete"));
        assert_eq!(key_name(Key::ArrowRight), Some("arrow_right"));
        assert_eq!(key_name(Key::PageUp), Some("page_up"));
        assert_eq!(key_name(Key::Escape), None);
        assert_eq!(key_name(Key::F13), None);
        assert_eq!(key_name(Key::Comma), None);
        assert_eq!(key_name_for_event(Key::A, Some(Key::B)), Some("b"));
        assert_eq!(key_name_for_event(Key::A, None), Some("a"));
        assert!(is_modifier_key(Key::ControlLeft));
        assert!(is_modifier_key(Key::ShiftRight));
        assert!(is_modifier_key(Key::CapsLock));
        assert!(!is_modifier_key(Key::A));
        assert!(!is_modifier_key(Key::F13));
    }

    #[test]
    fn 配置_json_往返与损坏回退() {
        let mut cfg = ShortcutConfig::default();
        cfg.set_enabled(true);
        cfg.set_pass_through(true);
        let json = serde_json::to_string(&cfg).unwrap();
        assert!(json.contains("\"bindings\""));
        let parsed: ShortcutConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, cfg);

        // 字段缺失时按默认处理
        let minimal: ShortcutConfig = serde_json::from_str(r#"{"enabled":true}"#).unwrap();
        assert!(minimal.enabled);
        assert!(minimal.bindings.is_none());
        assert!(!minimal.pass_through);

        // 已显式写入空列表表示用户清空，不再播种默认
        let cleared: ShortcutConfig =
            serde_json::from_str(r#"{"enabled":true,"bindings":[]}"#).unwrap();
        assert!(cleared.bindings.is_some_and(|b| b.is_empty()));

        // 未知修饰键被忽略而不是让整段配置解析失败
        let unknown_mod: ShortcutConfig = serde_json::from_str(
            r#"{"enabled":true,"bindings":[{"action":"screenshot","mods":["ctrl","primary"],"key":"p"}]}"#,
        )
        .unwrap();
        assert_eq!(unknown_mod.bindings().len(), 1);
        assert_eq!(
            unknown_mod.match_event("p", &[ShortcutModifier::Primary]),
            Some("screenshot")
        );

        // 损坏的 JSON 结构经容错反序列化回退默认
        let bad: Result<ShortcutConfig, _> = serde_json::from_str(r#"{"bindings":"oops"}"#);
        assert!(bad.is_err());
        #[derive(Deserialize)]
        struct Wrapper {
            #[serde(deserialize_with = "deserialize_shortcut_config")]
            keyboard_shortcuts: ShortcutConfig,
        }
        let wrapper: Wrapper =
            serde_json::from_str(r#"{"keyboard_shortcuts":{"bindings":"oops"}}"#).unwrap();
        assert_eq!(wrapper.keyboard_shortcuts, ShortcutConfig::default());
    }

    #[test]
    fn 动作分组完整且无重复与遗漏() {
        let mut seen = std::collections::HashSet::new();
        for (_, actions) in ACTION_GROUPS {
            for action in *actions {
                assert!(seen.insert(action.id()), "重复动作 {}", action.id());
                assert_eq!(ShortcutAction::from_id(action.id()), Some(*action));
                assert!(!action.label().is_empty());
            }
        }
        // 全部动作枚举值都能在分组中找到
        for action in [
            ShortcutAction::SendCtrlAltDel,
            ShortcutAction::ToggleFullscreen,
            ShortcutAction::SwitchDisplayNext,
            ShortcutAction::SwitchDisplayPrev,
            ShortcutAction::SwitchDisplayAll,
            ShortcutAction::Screenshot,
            ShortcutAction::InsertLock,
            ShortcutAction::ToggleRecording,
            ShortcutAction::SwitchSides,
            ShortcutAction::RestartRemote,
            ShortcutAction::ToggleShowRemoteCursor,
            ShortcutAction::ToggleZoomCursor,
            ShortcutAction::ToggleFollowRemoteCursor,
            ShortcutAction::ToggleFollowRemoteWindow,
            ShortcutAction::ToggleQualityMonitor,
            ShortcutAction::ToggleShowMyCursor,
            ShortcutAction::ToggleReverseMouseWheel,
            ShortcutAction::ToggleSwapLeftRightMouse,
            ShortcutAction::ToggleEnableFileCopyPaste,
            ShortcutAction::ToggleMute,
            ShortcutAction::ToggleBlockInput,
            ShortcutAction::ToggleLockAfterSessionEnd,
            ShortcutAction::ImageQualityBest,
            ShortcutAction::ImageQualityBalanced,
            ShortcutAction::ImageQualityLow,
            ShortcutAction::KeyboardModeLegacy,
            ShortcutAction::KeyboardModeMap,
            ShortcutAction::KeyboardModeTranslate,
            ShortcutAction::ToggleViewOnly,
            ShortcutAction::ToggleChat,
            ShortcutAction::ToggleVoiceCall,
            ShortcutAction::ToggleToolbar,
            ShortcutAction::PinToolbar,
            ShortcutAction::ViewModeOriginal,
            ShortcutAction::ViewModeAdaptive,
            ShortcutAction::ViewModeCustom,
            ShortcutAction::ToggleDisableClipboard,
            ShortcutAction::ToggleTrueColor,
            ShortcutAction::PlugOutAllVirtualDisplays,
            ShortcutAction::CodecAuto,
            ShortcutAction::CodecVp8,
            ShortcutAction::CodecVp9,
            ShortcutAction::CodecAv1,
            ShortcutAction::CodecH264,
            ShortcutAction::CodecH265,
            ShortcutAction::CloseTab,
            ShortcutAction::SwitchTabNext,
            ShortcutAction::SwitchTabPrev,
        ] {
            assert!(seen.contains(action.id()), "分组缺少动作 {}", action.id());
        }
        assert_eq!(action_label("screenshot"), "截图");
        assert_eq!(action_label("unknown_action"), "unknown_action");
    }
}
