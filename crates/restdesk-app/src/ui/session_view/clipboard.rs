use super::*;

/// 活动标签是否需要轮询本机剪贴板：文本同步与剪贴板文件复制粘贴任一可用即可。
pub(super) fn should_poll_local_clipboard(
    active: bool,
    view_camera: bool,
    clipboard_sync: bool,
    file_copy_paste_active: bool,
) -> bool {
    active && !view_camera && (clipboard_sync || file_copy_paste_active)
}

impl SessionView {
    /// 剪贴板文件复制粘贴当前是否可用（参照 RustDesk `is_file_clipboard_required`：
    /// 需主控端开启该选项、被控端允许文件传输且不处于只读模式）。
    pub(super) fn file_copy_paste_active(&self) -> bool {
        self.file_copy_paste && self.file_transfer_allowed && !self.read_only
    }

    /// 切换文本/图片剪贴板双向同步（对应 RustDesk `disable-clipboard` 开关）。
    ///
    /// 被控端未授予剪贴板权限或非桌面会话时静默忽略，与 RustDesk 工具条隐藏该项一致。
    pub(super) fn set_clipboard_sync(&mut self, enabled: bool) {
        if !self.clipboard_allowed || self.clipboard_sync == enabled {
            return;
        }
        self.clipboard_sync = enabled;
        if !enabled {
            // 关闭后丢弃待转发内容并记录当前序列号，避免重新开启时补发旧剪贴板
            self.pending_clipboard_broadcasts.clear();
            self.last_clip_seq = self.local_clipboard.sequence_number();
            self.set_notice("已禁用剪贴板同步");
        } else {
            self.set_notice("已开启剪贴板同步");
        }
    }

    /// 切换剪贴板文件复制粘贴（参照 RustDesk `enable-file-copy-paste` 工具条开关）。
    pub(super) fn set_file_copy_paste(&mut self, enabled: bool) {
        if self.file_copy_paste == enabled {
            return;
        }
        self.file_copy_paste = enabled;
        self.last_synced_files = None;
        if enabled {
            self.set_notice("已允许复制粘贴文件");
            if self.file_copy_paste_active() {
                // 重新开启时立即同步当前剪贴板里的文件列表，与 RustDesk 启用文件剪贴板上下文一致
                self.sync_local_clipboard();
            }
        } else {
            self.remote_clipboard = None;
            self.set_notice("已关闭剪贴板文件复制粘贴");
        }
    }

    /// 本机剪贴板发生变化：把当前剪贴板中同时存在的文本、HTML、RTF、SVG、Excel XML 与图片
    /// 打包为一条 MultiClipboards 同时发往被控端；文件列表优先单独走远程文件剪贴板通道，
    /// 受会话内“文件复制粘贴”开关与文件传输权限约束。
    pub(super) fn sync_local_clipboard(&mut self) {
        let files = self.local_clipboard.get_files();
        if !files.is_empty() {
            if !self.file_copy_paste_active() {
                return;
            }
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
                    self.last_synced_multi = None;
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

        if !self.clipboard_sync {
            return;
        }

        // 一次读取当前剪贴板的全部可用格式，避免只同步优先级最高的一种。
        let text = self.local_clipboard.get_text().filter(|s| !s.is_empty());
        let html = self.local_clipboard.get_html().filter(|s| !s.is_empty());
        let rtf = self.local_clipboard.get_rtf().filter(|s| !s.is_empty());
        let svg = self.local_clipboard.get_svg().filter(|s| !s.is_empty());
        let excel_xml = self
            .local_clipboard
            .get_excel_xml()
            .filter(|s| !s.is_empty());
        let mut png = self
            .local_clipboard
            .get_image_png()
            .filter(|p| !p.is_empty());
        let mut image_dims = png
            .as_deref()
            .and_then(|p| image::load_from_memory(p).ok())
            .map(|img| (img.width(), img.height()));
        // 无法解码的图片不阻塞其他文本/富文本格式同步。
        if png.is_some() && image_dims.is_none() {
            log::debug!("本机剪贴板图片无法解码，本次仅同步其他格式");
            png = None;
            image_dims = None;
        }
        let has_content = text.is_some()
            || html.is_some()
            || rtf.is_some()
            || svg.is_some()
            || excel_xml.is_some()
            || png.is_some();
        if !has_content {
            return;
        }

        let sig = multi_clipboard_signature(
            text.as_deref(),
            html.as_deref(),
            rtf.as_deref(),
            svg.as_deref(),
            excel_xml.as_deref(),
            png.as_deref(),
        );
        if self.last_synced_multi == Some(sig) {
            return;
        }

        // 条目顺序与协议/被控端保持一致：文本、RTF、HTML、图片、SVG、Excel XML。
        let mut entries = Vec::new();
        if let Some(text) = text.as_deref() {
            entries.push(ClipboardEntry::text(ClipboardFormat::Text, text));
        }
        if let Some(rtf) = rtf.as_deref() {
            entries.push(ClipboardEntry::text(ClipboardFormat::Rtf, rtf));
        }
        if let Some(html) = html.as_deref() {
            entries.push(ClipboardEntry::text(ClipboardFormat::Html, html));
        }
        if let (Some(png), Some((w, h))) = (png.as_deref(), image_dims) {
            entries.push(ClipboardEntry::png(png.to_vec(), w, h));
        }
        if let Some(svg) = svg.as_deref() {
            entries.push(ClipboardEntry::text(ClipboardFormat::ImageSvg, svg));
        }
        if let Some(xml) = excel_xml.as_deref() {
            entries.push(ClipboardEntry::bytes(
                ClipboardFormat::Special,
                xml.as_bytes().to_vec(),
                restdesk_protocol::CLIPBOARD_FORMAT_EXCEL_XML,
            ));
        }
        match self.session.send_multi_clipboards(entries) {
            Ok(()) => {
                let content = MultiClipboardsContent {
                    text: text.clone(),
                    html: html.clone(),
                    rtf: rtf.clone(),
                    svg: svg.clone(),
                    excel_xml: excel_xml.clone(),
                    image_png: png.clone(),
                    image_width: image_dims.map(|(w, _)| w).unwrap_or(0),
                    image_height: image_dims.map(|(_, h)| h).unwrap_or(0),
                };
                self.last_synced_multi = Some(sig);
                self.last_synced_files = None;
                self.clipboard_flash = Some(Instant::now());
                self.set_notice(clipboard_sync_notice("本机", &content));
            }
            Err(e) => {
                log::debug!("发送多格式剪贴板失败: {e}");
            }
        }
    }

    /// 记录当前本机剪贴板序列号（刚由本端写入远端内容后调用，避免回传回声）。
    pub(super) fn record_clipboard_seq(&mut self) {
        self.last_clip_seq = self.local_clipboard.sequence_number();
    }

    /// 把一个远程会话收到的剪贴板内容转发到本会话的被控端（会话间同步剪贴板）。
    pub fn forward_clipboard_from_peer(&mut self, content: &MultiClipboardsContent) -> bool {
        if !self.clipboard_sync || content.is_empty() {
            return false;
        }
        let sig = multi_clipboard_signature(
            content.text.as_deref(),
            content.html.as_deref(),
            content.rtf.as_deref(),
            content.svg.as_deref(),
            content.excel_xml.as_deref(),
            content.image_png.as_deref(),
        );
        if self.last_synced_multi == Some(sig) {
            return false;
        }
        let entries = clipboard_entries_from_content(content);
        if entries.is_empty() {
            return false;
        }
        match self.session.send_multi_clipboards(entries) {
            Ok(()) => {
                self.last_synced_multi = Some(sig);
                self.last_synced_files = None;
                log::debug!(
                    "已将会话剪贴板同步到其他远程会话（{} 种格式）",
                    content.format_count()
                );
                true
            }
            Err(e) => {
                log::debug!("转发会话剪贴板失败: {e}");
                false
            }
        }
    }
}

/// 将解码后的多格式剪贴板内容重新打包为发送条目（格式顺序与本机/被控端一致）。
pub(super) fn clipboard_entries_from_content(
    content: &MultiClipboardsContent,
) -> Vec<ClipboardEntry> {
    let mut entries = Vec::new();
    if let Some(text) = content.text.as_deref().filter(|s| !s.is_empty()) {
        entries.push(ClipboardEntry::text(ClipboardFormat::Text, text));
    }
    if let Some(rtf) = content.rtf.as_deref().filter(|s| !s.is_empty()) {
        entries.push(ClipboardEntry::text(ClipboardFormat::Rtf, rtf));
    }
    if let Some(html) = content.html.as_deref().filter(|s| !s.is_empty()) {
        entries.push(ClipboardEntry::text(ClipboardFormat::Html, html));
    }
    if let Some(png) = content.image_png.as_deref().filter(|p| !p.is_empty()) {
        let (w, h) = if content.image_width > 0 && content.image_height > 0 {
            (content.image_width, content.image_height)
        } else {
            image::load_from_memory(png)
                .map(|img| (img.width(), img.height()))
                .unwrap_or((0, 0))
        };
        entries.push(ClipboardEntry::png(png.to_vec(), w, h));
    }
    if let Some(svg) = content.svg.as_deref().filter(|s| !s.is_empty()) {
        entries.push(ClipboardEntry::text(ClipboardFormat::ImageSvg, svg));
    }
    if let Some(xml) = content.excel_xml.as_deref().filter(|s| !s.is_empty()) {
        entries.push(ClipboardEntry::bytes(
            ClipboardFormat::Special,
            xml.as_bytes().to_vec(),
            restdesk_protocol::CLIPBOARD_FORMAT_EXCEL_XML,
        ));
    }
    entries
}
