use super::*;

impl SessionView {
    /// 本机剪贴板发生变化：优先按文件列表处理（复制文件/目录 → 远程粘贴），其次图片，最后文本。
    pub(super) fn sync_local_clipboard(&mut self) {
        let files = self.local_clipboard.get_files();
        if !files.is_empty() {
            let sig = files_signature(&files);
            if self.last_synced_files.as_deref() == Some(sig.as_str()) {
                return;
            }
            match self.session.send_files(&files, true) {
                Ok(ids) => {
                    log::info!(
                        "检测到本机复制了 {} 个文件/目录，发送到被控端剪贴板（传输编号 {:?}）",
                        files.len(),
                        ids
                    );
                    self.last_synced_files = Some(sig);
                    self.last_synced_clip = None;
                    self.last_synced_image = None;
                    self.last_synced_rich = None;
                    self.set_notice(format!(
                        "检测到复制的 {} 个文件，正在发送到被控端剪贴板（Ctrl+V 可粘贴）…",
                        files.len()
                    ));
                }
                Err(e) => {
                    log::warn!("发送剪贴板文件失败: {e}");
                    self.set_notice(format!("发送剪贴板文件失败：{e}"));
                }
            }
            return;
        }
        if let Some(png) = self.local_clipboard.get_image_png() {
            let sig = image_signature(&png);
            if self.last_synced_image == Some(sig) {
                return;
            }
            match image::load_from_memory(&png) {
                Ok(img) => {
                    let (w, h) = (img.width(), img.height());
                    match self.session.send_clipboard_image(w, h, &png) {
                        Ok(()) => {
                            self.last_synced_image = Some(sig);
                            self.last_synced_clip = None;
                            self.last_synced_files = None;
                            self.last_synced_rich = None;
                            self.set_notice(format!("已同步本机剪贴板图片（{w}×{h}）"));
                        }
                        Err(e) => {
                            log::warn!("发送剪贴板图片失败: {e}");
                            self.set_notice(format!("发送剪贴板图片失败：{e}"));
                        }
                    }
                }
                Err(e) => log::debug!("本机剪贴板图片无法解码，跳过同步: {e}"),
            }
            return;
        }
        // 富文本（HTML / RTF / SVG / Excel XML）优先于纯文本，保留字体、颜色、链接、矢量图与表格格式
        let html = self.local_clipboard.get_html();
        let rtf = self.local_clipboard.get_rtf();
        let svg = self.local_clipboard.get_svg();
        let excel_xml = self.local_clipboard.get_excel_xml();
        let fallback_text = self.local_clipboard.get_text();
        if html.is_some() || rtf.is_some() || svg.is_some() || excel_xml.is_some() {
            let sig = rich_signature(
                html.as_deref(),
                rtf.as_deref(),
                fallback_text.as_deref(),
                svg.as_deref(),
                excel_xml.as_deref(),
            );
            if self.last_synced_rich == Some(sig) {
                return;
            }
            match self.session.send_clipboard_rich(
                html.as_deref(),
                rtf.as_deref(),
                fallback_text.as_deref(),
                svg.as_deref(),
                excel_xml.as_deref(),
            ) {
                Ok(()) => {
                    self.last_synced_rich = Some(sig);
                    self.last_synced_clip = fallback_text;
                    self.last_synced_files = None;
                    self.last_synced_image = None;
                    self.clipboard_flash = Some(Instant::now());
                    self.set_notice(if svg.is_some() {
                        "已同步本机剪贴板矢量图（SVG）"
                    } else if excel_xml.is_some() {
                        "已同步本机剪贴板表格（Excel XML）"
                    } else if html.is_some() {
                        "已同步本机剪贴板富文本（HTML）"
                    } else {
                        "已同步本机剪贴板富文本（RTF）"
                    });
                }
                Err(e) => log::debug!("发送富文本剪贴板失败: {e}"),
            }
            return;
        }
        if let Some(text) = fallback_text {
            let is_echo = self.last_synced_clip.as_deref() == Some(text.as_str());
            if !text.is_empty() && !is_echo {
                if let Err(e) = self.session.send_clipboard(&text) {
                    log::debug!("发送剪贴板失败: {e}");
                } else {
                    self.last_synced_clip = Some(text);
                    self.last_synced_files = None;
                    self.last_synced_image = None;
                    self.last_synced_rich = None;
                    self.clipboard_flash = Some(Instant::now());
                }
            }
        }
    }

    /// 记录当前本机剪贴板序列号（刚由本端写入远端内容后调用，避免回传回声）。
    pub(super) fn record_clipboard_seq(&mut self) {
        self.last_clip_seq = self.local_clipboard.sequence_number();
    }
}
