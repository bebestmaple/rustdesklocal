//! 远程会话内快捷键动作执行与显示器循环切换（纯索引逻辑便于单测）。

use super::*;

impl SessionView {
    /// 触发快捷键：吞掉该物理键直到抬起，释放远端已按下的键与修饰键，再执行本机动作。
    pub(super) fn fire_shortcut(
        &mut self,
        key: egui::Key,
        action: Option<ShortcutAction>,
        ctx: &egui::Context,
        detached_display: Option<u32>,
    ) {
        self.fired_shortcut_keys.insert(key);
        self.release_all();
        self.suppress_shortcut_modifiers = true;
        self.apply_shortcut_action(action, ctx, detached_display);
    }

    /// 执行一个已匹配的快捷键动作；未知动作 id（来自其他版本的配置）仅吞掉组合键。
    pub(super) fn apply_shortcut_action(
        &mut self,
        action: Option<ShortcutAction>,
        ctx: &egui::Context,
        detached_display: Option<u32>,
    ) {
        let Some(action) = action else {
            return;
        };
        match action {
            ShortcutAction::SendCtrlAltDel => {
                self.send_system_action(SystemActionKind::CtrlAltDel);
            }
            ShortcutAction::RestartRemote => {
                self.system_action_confirm = Some(SystemActionKind::Restart);
            }
            ShortcutAction::InsertLock => {
                self.send_system_action(SystemActionKind::Lock);
            }
            ShortcutAction::SwitchSides => {
                if !self.hide_toolbar.switch_sides {
                    self.switch_confirm = true;
                }
            }
            ShortcutAction::ToggleRecording => self.toggle_recording(),
            ShortcutAction::Screenshot => {
                if !self.hide_toolbar.screenshot {
                    self.save_screenshot();
                }
            }
            ShortcutAction::SwitchDisplayNext => self.cycle_display(ctx, true),
            ShortcutAction::SwitchDisplayPrev => self.cycle_display(ctx, false),
            ShortcutAction::SwitchDisplayAll => {
                if self
                    .displays
                    .iter()
                    .any(|d| d.index == restdesk_protocol::ALL_DISPLAYS_INDEX)
                {
                    self.select_display(ctx, restdesk_protocol::ALL_DISPLAYS_INDEX);
                }
            }
            ShortcutAction::ToggleShowRemoteCursor => {
                if self.follow_remote_cursor {
                    self.set_notice("跟随远端光标时需要显示远端光标");
                } else {
                    self.show_remote_cursor = !self.show_remote_cursor;
                    self.set_notice(if self.show_remote_cursor {
                        "已显示远端光标"
                    } else {
                        "已隐藏远端光标"
                    });
                }
            }
            ShortcutAction::ToggleZoomCursor => {
                self.set_zoom_cursor(!self.zoom_cursor);
            }
            ShortcutAction::ToggleFollowRemoteCursor => {
                self.set_follow_remote_cursor(!self.follow_remote_cursor);
            }
            ShortcutAction::ToggleFollowRemoteWindow => {
                self.set_follow_remote_window(!self.follow_remote_window);
            }
            ShortcutAction::ToggleQualityMonitor => {
                self.show_quality_monitor = !self.show_quality_monitor;
                self.set_notice(if self.show_quality_monitor {
                    "已显示质量监测"
                } else {
                    "已关闭质量监测"
                });
            }
            ShortcutAction::ToggleShowMyCursor => {
                self.set_show_my_cursor(!self.show_my_cursor);
            }
            ShortcutAction::ToggleReverseMouseWheel => {
                if !self.read_only {
                    self.set_reverse_mouse_wheel(!self.reverse_mouse_wheel);
                }
            }
            ShortcutAction::ToggleSwapLeftRightMouse => {
                if !self.read_only {
                    self.set_swap_left_right_mouse(!self.swap_left_right_mouse);
                }
            }
            ShortcutAction::ToggleEnableFileCopyPaste => {
                if self.read_only {
                    self.set_notice("只读模式下不可用");
                } else if !self.file_transfer_allowed {
                    self.set_notice("被控端未授予文件传输权限");
                } else {
                    self.set_file_copy_paste(!self.file_copy_paste);
                }
            }
            ShortcutAction::ToggleBlockInput => self.toggle_block_input(),
            ShortcutAction::ToggleMute => self.toggle_audio(),
            ShortcutAction::ToggleLockAfterSessionEnd => {
                self.toggle_lock_after_session_end();
            }
            ShortcutAction::ToggleDisableClipboard => {
                self.set_clipboard_sync(!self.clipboard_sync);
            }
            ShortcutAction::ToggleTrueColor if !self.hide_toolbar.display_settings => {
                let next = self.set_i444_enabled(!self.prefer_i444);
                if next != SessionAction::None {
                    self.pending_persist_action = Some(next);
                }
            }
            ShortcutAction::PlugOutAllVirtualDisplays => {
                // 参照 RustDesk：仅桌面会话、被控端支持虚拟显示器、当前存在虚拟显示器且未开启隐私屏时动作
                if self.can_manage_virtual_display()
                    && self.virtual_display_count > 0
                    && !self.privacy_requested
                    && !self.privacy_input_locked
                {
                    self.toggle_virtual_display(-1, false);
                }
            }
            ShortcutAction::CodecAuto if !self.hide_toolbar.display_settings => {
                self.apply_codec_shortcut(VideoCodecPreference::Auto)
            }
            ShortcutAction::CodecVp8 if !self.hide_toolbar.display_settings => {
                self.apply_codec_shortcut(VideoCodecPreference::Vp8)
            }
            ShortcutAction::CodecVp9 if !self.hide_toolbar.display_settings => {
                self.apply_codec_shortcut(VideoCodecPreference::Vp9)
            }
            ShortcutAction::CodecAv1 if !self.hide_toolbar.display_settings => {
                self.apply_codec_shortcut(VideoCodecPreference::Av1)
            }
            ShortcutAction::CodecH264 if !self.hide_toolbar.display_settings => {
                self.apply_codec_shortcut(VideoCodecPreference::H264)
            }
            ShortcutAction::CodecH265 if !self.hide_toolbar.display_settings => {
                self.apply_codec_shortcut(VideoCodecPreference::Hevc)
            }
            ShortcutAction::CloseTab => {
                self.pending_persist_action = Some(SessionAction::CloseTab);
            }
            ShortcutAction::SwitchTabNext => {
                self.pending_persist_action = Some(SessionAction::SwitchTabNext);
            }
            ShortcutAction::SwitchTabPrev => {
                self.pending_persist_action = Some(SessionAction::SwitchTabPrev);
            }
            ShortcutAction::ImageQualityBest if !self.hide_toolbar.display_settings => {
                self.set_quality_preset(2)
            }
            ShortcutAction::ImageQualityBalanced if !self.hide_toolbar.display_settings => {
                self.set_quality_preset(1)
            }
            ShortcutAction::ImageQualityLow if !self.hide_toolbar.display_settings => {
                self.set_quality_preset(0)
            }
            ShortcutAction::KeyboardModeMap if !self.hide_toolbar.keyboard_settings => {
                self.apply_keyboard_mode(KeyboardMode::Map);
            }
            ShortcutAction::KeyboardModeTranslate if !self.hide_toolbar.keyboard_settings => {
                self.apply_keyboard_mode(KeyboardMode::Translate);
            }
            ShortcutAction::KeyboardModeLegacy if !self.hide_toolbar.keyboard_settings => {
                self.apply_keyboard_mode(KeyboardMode::Legacy);
            }
            ShortcutAction::ImageQualityBest
            | ShortcutAction::ImageQualityBalanced
            | ShortcutAction::ImageQualityLow
            | ShortcutAction::KeyboardModeMap
            | ShortcutAction::KeyboardModeTranslate
            | ShortcutAction::KeyboardModeLegacy
            | ShortcutAction::ToggleTrueColor
            | ShortcutAction::CodecAuto
            | ShortcutAction::CodecVp8
            | ShortcutAction::CodecVp9
            | ShortcutAction::CodecAv1
            | ShortcutAction::CodecH264
            | ShortcutAction::CodecH265 => {}
            ShortcutAction::ToggleViewOnly => {
                self.set_read_only(!self.read_only);
            }
            ShortcutAction::ToggleChat => self.toggle_chat(),
            ShortcutAction::ToggleToolbar => {
                let visible = self.toggle_toolbar_visible();
                self.pending_persist_action = Some(SessionAction::ToolbarVisible(visible));
                self.set_notice(if visible {
                    "已显示工具栏"
                } else {
                    "已隐藏工具栏，可通过标签页右键菜单或快捷键恢复"
                });
            }
            ShortcutAction::PinToolbar => {
                // 参照 RustDesk `pin_toolbar`：切换 pin 并立即保存到本地选项
                let next = self.toggle_toolbar_pinned();
                if let SessionAction::ToolbarPinned(pinned) = next {
                    self.pending_persist_action = Some(next);
                    self.set_notice(if pinned {
                        "已固定工具栏"
                    } else {
                        "已取消固定工具栏"
                    });
                }
            }
            ShortcutAction::ToggleVoiceCall => {
                if !self.hide_toolbar.voice_call {
                    self.toggle_voice_call();
                }
            }
            ShortcutAction::ToggleFullscreen => {
                if let Some(display_index) = detached_display {
                    self.toggle_detached_fullscreen(ctx, display_index);
                } else {
                    self.toggle_fullscreen(ctx);
                }
            }
            ShortcutAction::ViewModeOriginal if !self.hide_toolbar.display_settings => {
                if let SessionAction::ViewStyle(style) =
                    self.set_view_style(RemoteViewStyle::Original)
                {
                    self.pending_persist_action = Some(SessionAction::ViewStyle(style));
                    self.set_notice("已切换为原始比例显示");
                }
            }
            ShortcutAction::ViewModeAdaptive if !self.hide_toolbar.display_settings => {
                if let SessionAction::ViewStyle(style) =
                    self.set_view_style(RemoteViewStyle::Adaptive)
                {
                    self.pending_persist_action = Some(SessionAction::ViewStyle(style));
                    self.set_notice("已切换为自适应显示");
                }
            }
            ShortcutAction::ViewModeCustom if !self.hide_toolbar.display_settings => {
                if let SessionAction::ViewStyle(style) =
                    self.set_view_style(RemoteViewStyle::Custom)
                {
                    self.pending_persist_action = Some(SessionAction::ViewStyle(style));
                    self.set_notice(format!(
                        "已切换为自定义比例显示（{}%）",
                        self.custom_scale_percent
                    ));
                }
            }
            ShortcutAction::ViewModeOriginal
            | ShortcutAction::ViewModeAdaptive
            | ShortcutAction::ViewModeCustom => {}
        }
    }

    /// 快捷键切换视频编码器；成功后沿 `pending_persist_action` 交由主应用持久化。
    fn apply_codec_shortcut(&mut self, preference: VideoCodecPreference) {
        let next = self.set_video_codec_preference(preference);
        if next != SessionAction::None {
            self.pending_persist_action = Some(next);
        }
    }

    /// 在真实显示器之间循环切换（“全部显示器”不算单独一项）。
    pub(super) fn cycle_display(&mut self, ctx: &egui::Context, forward: bool) {
        let indices: Vec<u32> = self
            .displays
            .iter()
            .filter(|d| d.index != restdesk_protocol::ALL_DISPLAYS_INDEX)
            .map(|d| d.index)
            .collect();
        let current = if self.current_display == restdesk_protocol::ALL_DISPLAYS_INDEX {
            self.main_display
        } else {
            self.current_display
        };
        if let Some(next) = next_display_index(&indices, current, forward) {
            self.select_display(ctx, next);
        }
    }
}

/// 计算循环切换后的显示器序号；仅一个显示器时返回自身，空列表返回 `None`。
pub(super) fn next_display_index(indices: &[u32], current: u32, forward: bool) -> Option<u32> {
    if indices.is_empty() {
        return None;
    }
    let len = indices.len();
    let pos = indices.iter().position(|&d| d == current);
    let next = match (pos, forward) {
        (Some(p), true) => (p + 1) % len,
        (Some(p), false) => (p + len - 1) % len,
        (None, true) => 0,
        (None, false) => len - 1,
    };
    Some(indices[next])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn 显示器切换按列表循环且跳过全部显示器项() {
        let indices = [0, 1, 2];
        assert_eq!(next_display_index(&indices, 0, true), Some(1));
        assert_eq!(next_display_index(&indices, 1, true), Some(2));
        assert_eq!(next_display_index(&indices, 2, true), Some(0));
        assert_eq!(next_display_index(&indices, 0, false), Some(2));
        assert_eq!(next_display_index(&indices, 2, false), Some(1));
        // 当前不在真实显示器列表中（例如合并视图）时退到首尾
        assert_eq!(next_display_index(&indices, 99, true), Some(0));
        assert_eq!(next_display_index(&indices, 99, false), Some(2));
        // 单显示器保持自身，空列表不动作
        assert_eq!(next_display_index(&[3], 3, true), Some(3));
        assert_eq!(next_display_index(&[3], 3, false), Some(3));
        assert_eq!(next_display_index(&[], 0, true), None);
    }
}
