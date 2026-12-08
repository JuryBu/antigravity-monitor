//! Native opaque borderless Conversation Slots & Subagent Cleanup Modal.
//! Uses a native Win32 `EDIT` control for live search + DIBSection software rendering
//! for KPI cards, filter/sort tabs, scrollable conversation table, and safe one-click cleanup.
//! 1:1 port of `ui/slots_window.py`.

use crate::app_state::{SharedUiState, UiAction};
use crate::canvas::{to_wide, DibCanvas, DpiScale, FontCache, HitRect};
use crate::topmost::get_virtual_screen_bounds;
use monitor_core::formatting::{format_bytes_human, format_relative_age};
use monitor_core::models::{SlotConversationItem, SlotInventorySnapshot};
use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Gdi::InvalidateRect;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
    MoveWindow, SendMessageW, SetWindowPos, ES_AUTOHSCROLL, SWP_NOACTIVATE, SWP_NOOWNERZORDER,
    SWP_NOSIZE, SWP_NOZORDER, WM_SETFONT, WS_BORDER, WS_CHILD, WS_TABSTOP, WS_VISIBLE,
};

pub const ID_SLOTS_SEARCH_EDIT: isize = 3101;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SlotsHit {
    None,
    HeaderDrag,
    CloseBtn,
    ToggleAutoClean,
    Tab(&'static str),
    Sort(&'static str),
    BtnCleanNow,
    BtnRefresh,
    BtnCloseBottom,
}

#[derive(Debug, Clone)]
pub struct SlotsHitZone {
    pub hit: SlotsHit,
    pub rect: HitRect,
}

pub struct SlotsWindowView {
    pub hwnd: HWND,
    pub search_edit_hwnd: HWND,
    pub visible: bool,
    pub active_tab: &'static str, // "cleanable_sub" | "protected_sub" | "main" | "unknown"
    pub sort_mode: &'static str,  // "time" | "size" | "steps"
    pub search_query: String,
    pub scroll_offset: usize,
    pub canvas: DibCanvas,
    pub fonts: FontCache,
    pub hit_zones: Vec<SlotsHitZone>,
    pub hover_hit: SlotsHit,
    pub list_rect: HitRect,
    pub last_width: i32,
    pub last_height: i32,
    pub dragging: bool,
    pub drag_start_screen: (i32, i32),
    pub drag_win_start: (i32, i32),
    pub cleaning_busy: bool,
    pub status_banner: String,
}

impl Default for SlotsWindowView {
    fn default() -> Self {
        Self {
            hwnd: std::ptr::null_mut(),
            search_edit_hwnd: std::ptr::null_mut(),
            visible: false,
            active_tab: "cleanable_sub",
            sort_mode: "time",
            search_query: String::new(),
            scroll_offset: 0,
            canvas: DibCanvas::default(),
            fonts: FontCache::default(),
            hit_zones: Vec::new(),
            hover_hit: SlotsHit::None,
            list_rect: HitRect::new(0, 0, 0, 0),
            last_width: 0,
            last_height: 0,
            dragging: false,
            drag_start_screen: (0, 0),
            drag_win_start: (0, 0),
            cleaning_busy: false,
            status_banner: String::new(),
        }
    }
}

impl SlotsWindowView {
    pub fn ensure_controls(&mut self, parent: HWND, dpi: DpiScale) {
        if !self.search_edit_hwnd.is_null() || parent.is_null() {
            return;
        }
        let cls = to_wide("EDIT");
        let empty = to_wide("");
        unsafe {
            let h = CreateWindowExW(
                0,
                cls.as_ptr(),
                empty.as_ptr(),
                WS_CHILD | WS_VISIBLE | WS_BORDER | WS_TABSTOP | ES_AUTOHSCROLL as u32,
                0,
                0,
                160,
                22,
                parent,
                ID_SLOTS_SEARCH_EDIT as _,
                std::ptr::null_mut(),
                std::ptr::null(),
            );
            if !h.is_null() {
                let hf = self.fonts.get(dpi, false, 84, false);
                SendMessageW(h, WM_SETFONT, hf as usize, 1);
                self.search_edit_hwnd = h;
            }
        }
    }

    pub fn sync_search_text(&mut self) -> bool {
        if self.search_edit_hwnd.is_null() {
            return false;
        }
        let text = unsafe {
            let len = GetWindowTextLengthW(self.search_edit_hwnd);
            if len <= 0 {
                String::new()
            } else {
                let mut buf = vec![0u16; (len as usize) + 1];
                let n = GetWindowTextW(self.search_edit_hwnd, buf.as_mut_ptr(), buf.len() as i32);
                String::from_utf16_lossy(&buf[..n.max(0) as usize])
            }
        };
        let trimmed = text.trim().to_ascii_lowercase();
        if trimmed != self.search_query {
            self.search_query = trimmed;
            self.scroll_offset = 0;
            return true;
        }
        false
    }

    pub fn release_resources(&mut self) {
        self.canvas.release();
        self.hit_zones.clear();
        self.visible = false;
        self.dragging = false;
        if !self.search_edit_hwnd.is_null() {
            unsafe {
                DestroyWindow(self.search_edit_hwnd);
            }
            self.search_edit_hwnd = std::ptr::null_mut();
        }
    }

    fn filter_items<'a>(&self, inv: &'a SlotInventorySnapshot) -> Vec<&'a SlotConversationItem> {
        let mut out: Vec<&SlotConversationItem> = inv
            .items
            .iter()
            .filter(|it| match self.active_tab {
                "cleanable_sub" => it.category == "cleanable_sub",
                "protected_sub" => it.category == "protected_sub",
                "main" => it.category == "main",
                _ => it.category == "unknown",
            })
            .filter(|it| {
                if self.search_query.is_empty() {
                    true
                } else {
                    it.title.to_ascii_lowercase().contains(&self.search_query)
                        || it.short_id.to_ascii_lowercase().contains(&self.search_query)
                        || it.conversation_id.to_ascii_lowercase().contains(&self.search_query)
                        || it.agent_name.to_ascii_lowercase().contains(&self.search_query)
                }
            })
            .collect();

        match self.sort_mode {
            "size" => out.sort_by(|a, b| b.disk_bytes.cmp(&a.disk_bytes)),
            "steps" => out.sort_by(|a, b| b.step_count.cmp(&a.step_count)),
            _ => out.sort_by(|a, b| b.last_active_ts.total_cmp(&a.last_active_ts)),
        }
        out
    }

    pub fn hit_test(&self, x: i32, y: i32) -> SlotsHit {
        for z in self.hit_zones.iter().rev() {
            if z.rect.contains(x, y) {
                return z.hit.clone();
            }
        }
        SlotsHit::None
    }

    pub fn on_wheel(&mut self, delta: i32) -> bool {
        if delta < 0 {
            self.scroll_offset = self.scroll_offset.saturating_add(2);
            true
        } else if self.scroll_offset > 0 {
            self.scroll_offset = self.scroll_offset.saturating_sub(2);
            true
        } else {
            false
        }
    }

    pub fn on_mouse_move(&mut self, x: i32, y: i32, screen_x: i32, screen_y: i32) -> bool {
        if self.dragging && !self.hwnd.is_null() {
            let dx = screen_x - self.drag_start_screen.0;
            let dy = screen_y - self.drag_start_screen.1;
            let (vx0, vy0, vx1, vy1) = get_virtual_screen_bounds();
            let nx = (self.drag_win_start.0 + dx).clamp(vx0 - self.last_width + 80, vx1 - 80);
            let ny = (self.drag_win_start.1 + dy).clamp(vy0, vy1 - 60);
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    std::ptr::null_mut(),
                    nx,
                    ny,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                );
            }
            return false;
        }
        let hit = self.hit_test(x, y);
        if hit != self.hover_hit {
            self.hover_hit = hit;
            return true;
        }
        false
    }

    pub fn on_mouse_down(&mut self, x: i32, y: i32, screen_x: i32, screen_y: i32) -> bool {
        if self.hit_test(x, y) == SlotsHit::HeaderDrag && !self.hwnd.is_null() {
            let mut rc: RECT = unsafe { std::mem::zeroed() };
            unsafe {
                GetWindowRect(self.hwnd, &mut rc);
            }
            self.dragging = true;
            self.drag_start_screen = (screen_x, screen_y);
            self.drag_win_start = (rc.left, rc.top);
            return true;
        }
        false
    }

    pub fn on_mouse_up(&mut self, x: i32, y: i32, state: &SharedUiState) -> (Option<UiAction>, bool) {
        if self.dragging {
            self.dragging = false;
            return (None, false);
        }
        match self.hit_test(x, y) {
            SlotsHit::CloseBtn | SlotsHit::BtnCloseBottom => {
                self.visible = false;
                (None, true)
            }
            SlotsHit::ToggleAutoClean => (Some(UiAction::ToggleAutoClean), true),
            SlotsHit::Tab(k) => {
                self.active_tab = k;
                self.scroll_offset = 0;
                (None, true)
            }
            SlotsHit::Sort(k) => {
                self.sort_mode = k;
                self.scroll_offset = 0;
                (None, true)
            }
            SlotsHit::BtnRefresh => (Some(UiAction::RefreshSlots), false),
            SlotsHit::BtnCleanNow => {
                if self.cleaning_busy || state.read_only {
                    return (None, false);
                }
                let cleanable = state
                    .full_slot_inventory
                    .as_ref()
                    .or_else(|| state.snapshot.as_ref().and_then(|s| s.slot_inventory.as_ref()))
                    .map(|i| i.cleanable_sub_count)
                    .unwrap_or(0);
                if cleanable == 0 {
                    return (None, false);
                }
                self.cleaning_busy = true;
                self.status_banner = "正在执行安全清理，请稍候...".to_string();
                let cfg = &state.config;
                (
                    Some(UiAction::RunSlotCleanup {
                        protect_min: cfg.slot_protect_age_min.max(30),
                        mode: cfg.slot_clean_mode.clone(),
                        archive_dir: cfg.slot_archive_dir.clone(),
                        dry_run: false,
                    }),
                    true,
                )
            }
            _ => (None, false),
        }
    }

    pub fn render(&mut self, dpi: DpiScale, state: &SharedUiState) -> (i32, i32) {
        let w = dpi.px(860);
        let h = dpi.px(560);
        self.last_width = w;
        self.last_height = h;
        self.canvas.ensure_size(w, h);
        self.hit_zones.clear();

        let t = &state.theme;
        self.canvas.clear(t.window_bg);
        self.canvas.stroke_rect(0, 0, w, h, t.border);

        let pad = dpi.px(14);
        let f_title = self.fonts.get(dpi, false, 102, true);
        let f_bold = self.fonts.get(dpi, false, 86, true);
        let f_reg = self.fonts.get(dpi, false, 84, false);
        let f_small = self.fonts.get(dpi, false, 78, false);
        let f_mono = self.fonts.get(dpi, true, 80, false);
        let f_kpi = self.fonts.get(dpi, true, 124, true);

        let inv = state
            .full_slot_inventory
            .as_ref()
            .or_else(|| state.snapshot.as_ref().and_then(|s| s.slot_inventory.as_ref()));
        let mut y = dpi.px(10);

        // Header
        let hdr_h = dpi.px(28);
        self.hit_zones.push(SlotsHitZone {
            hit: SlotsHit::HeaderDrag,
            rect: HitRect::new(pad, y, w - pad * 2, hdr_h),
        });
        let badge = if inv.is_some_and(|i| i.cap > 0) {
            format!("{} 槽位守护", inv.map(|i| i.cap).unwrap_or(0))
        } else {
            "本地会话清理".to_string()
        };
        let bw = dpi.px(88);
        self.canvas.fill_round_rect(pad, y + dpi.px(3), bw, dpi.px(22), dpi.px(5), t.card_alt_bg, Some(t.cyan));
        self.canvas.draw_text_single(pad + dpi.px(8), y + dpi.px(3), bw - dpi.px(12), dpi.px(22), &badge, f_small, t.cyan, false);
        self.canvas.draw_text_single(pad + bw + dpi.px(10), y, dpi.px(240), hdr_h, "本机对话分布与子代理清理", f_title, t.text_primary, false);

        // Close & Auto-clean buttons
        let close_w = dpi.px(26);
        let close_r = HitRect::new(w - pad - close_w, y + dpi.px(2), close_w, dpi.px(24));
        self.canvas.fill_round_rect(close_r.x, close_r.y, close_r.w, close_r.h, dpi.px(5), t.btn_bg, Some(t.border_soft));
        self.canvas.draw_text_single(close_r.x + dpi.px(7), close_r.y, close_r.w - dpi.px(8), close_r.h, "✕", f_bold, t.text_secondary, false);
        self.hit_zones.push(SlotsHitZone { hit: SlotsHit::CloseBtn, rect: close_r });

        let auto_on = state.config.slot_auto_clean_enabled;
        let auto_w = dpi.px(96);
        let auto_r = HitRect::new(close_r.x - dpi.px(8) - auto_w, y + dpi.px(2), auto_w, dpi.px(24));
        self.canvas.fill_round_rect(
            auto_r.x,
            auto_r.y,
            auto_r.w,
            auto_r.h,
            dpi.px(5),
            if auto_on { t.green_bg } else { t.btn_bg },
            Some(if auto_on { t.green } else { t.border_soft }),
        );
        self.canvas.draw_text_single(
            auto_r.x + dpi.px(8),
            auto_r.y,
            auto_r.w - dpi.px(10),
            auto_r.h,
            if auto_on { "自动清理:开" } else { "自动清理:关" },
            f_small,
            if auto_on { t.green } else { t.text_secondary },
            false,
        );
        self.hit_zones.push(SlotsHitZone { hit: SlotsHit::ToggleAutoClean, rect: auto_r });
        y += hdr_h + dpi.px(8);

        // Optional risk banner
        if let Some(i) = inv {
            if i.main_at_risk || i.status == "danger" || i.status == "warn" {
                let bh = dpi.px(32);
                let is_red = i.main_at_risk || i.status == "danger";
                self.canvas.fill_round_rect(
                    pad,
                    y,
                    w - pad * 2,
                    bh,
                    dpi.px(6),
                    if is_red { t.red_bg } else { t.orange_bg },
                    Some(if is_red { t.red } else { t.orange }),
                );
                self.canvas.draw_text_single(
                    pad + dpi.px(10),
                    y,
                    w - pad * 2 - dpi.px(20),
                    bh,
                    &i.risk_message,
                    f_bold,
                    if is_red { t.red } else { t.orange },
                    false,
                );
                y += bh + dpi.px(8);
            }
        }

        // 4 KPI Cards
        let kpi_h = dpi.px(66);
        let kpi_gap = dpi.px(8);
        let kpi_w = (w - pad * 2 - kpi_gap * 3) / 4;
        let (tot_s, tot_sub, main_s, clean_s, clean_sub, prot_s) = match inv {
            Some(i) => (
                if i.cap > 0 {
                    format!("{}/{}", i.total_db, i.cap)
                } else {
                    format!("{} 个", i.total_db)
                },
                format!("总占用 {}", format_bytes_human(i.total_bytes)),
                format!("{} 个", i.main_count),
                format!("{} 个", i.cleanable_sub_count),
                format!("可释放 {}", format_bytes_human(i.cleanable_bytes)),
                format!("保护 {} · 未知 {}", i.protected_sub_count, i.unknown_count),
            ),
            None => ("—".into(), "正在扫描...".into(), "—".into(), "—".into(), "—".into(), "—".into()),
        };
        let cards = [
            ("本机总对话", tot_s.as_str(), t.cyan, tot_sub.as_str()),
            ("主对话（永不清理）", main_s.as_str(), t.green, "严格 6 层护栏保护"),
            ("可清理子代理", clean_s.as_str(), t.orange, clean_sub.as_str()),
            ("受保护 / 未知", prot_s.as_str(), t.text_primary, "30 分钟硬保护底线"),
        ];
        for (idx, (lbl, big, col, sub)) in cards.into_iter().enumerate() {
            let kx = pad + (kpi_w + kpi_gap) * idx as i32;
            self.canvas.fill_round_rect(kx, y, kpi_w, kpi_h, dpi.px(6), t.card_bg, Some(t.border_soft));
            self.canvas.draw_text_single(kx + dpi.px(10), y + dpi.px(5), kpi_w - dpi.px(16), dpi.px(15), lbl, f_small, t.text_muted, false);
            self.canvas.draw_text_single(kx + dpi.px(10), y + dpi.px(21), kpi_w - dpi.px(16), dpi.px(24), big, f_kpi, col, false);
            self.canvas.draw_text_single(kx + dpi.px(10), y + dpi.px(46), kpi_w - dpi.px(16), dpi.px(15), sub, f_small, t.text_secondary, false);
        }
        y += kpi_h + dpi.px(10);

        // Tabs + Sort + Search Edit Row
        let bar_h = dpi.px(26);
        let mut tx = pad;
        let tabs: &[(&'static str, &str, i32)] = &[
            ("cleanable_sub", "可清理子代理", 92),
            ("protected_sub", "受保护子代理", 92),
            ("main", "主对话", 56),
            ("unknown", "未知类型", 66),
        ];
        for &(k, lbl, lw) in tabs {
            let tw = dpi.px(lw);
            let tr = HitRect::new(tx, y, tw, bar_h);
            let act = self.active_tab == k;
            self.canvas.fill_round_rect(
                tr.x,
                tr.y,
                tr.w,
                tr.h,
                dpi.px(5),
                if act { t.btn_active } else { t.btn_bg },
                Some(if act { t.cyan } else { t.border_soft }),
            );
            self.canvas.draw_text_single(tr.x + dpi.px(6), tr.y, tr.w - dpi.px(8), tr.h, lbl, f_small, if act { t.cyan } else { t.text_secondary }, false);
            self.hit_zones.push(SlotsHitZone { hit: SlotsHit::Tab(k), rect: tr });
            tx += tw + dpi.px(5);
        }

        // Sort toggles
        let sorts: &[(&'static str, &str, i32)] = &[
            ("time", "按时间", 52),
            ("size", "按大小", 52),
            ("steps", "按步数", 52),
        ];
        tx += dpi.px(8);
        for &(k, lbl, lw) in sorts {
            let sw = dpi.px(lw);
            let sr = HitRect::new(tx, y, sw, bar_h);
            let act = self.sort_mode == k;
            self.canvas.fill_round_rect(
                sr.x,
                sr.y,
                sr.w,
                sr.h,
                dpi.px(5),
                if act { t.btn_active } else { t.card_bg },
                Some(if act { t.cyan } else { t.border_soft }),
            );
            self.canvas.draw_text_single(sr.x + dpi.px(6), sr.y, sr.w - dpi.px(8), sr.h, lbl, f_small, if act { t.cyan } else { t.text_muted }, false);
            self.hit_zones.push(SlotsHitZone { hit: SlotsHit::Sort(k), rect: sr });
            tx += sw + dpi.px(4);
        }

        // Position native search EDIT control on the right
        let search_w = (w - pad - tx - dpi.px(48)).max(dpi.px(120));
        self.canvas.draw_text_single(w - pad - search_w - dpi.px(40), y, dpi.px(36), bar_h, "搜索:", f_small, t.text_muted, true);
        if !self.search_edit_hwnd.is_null() {
            let hf = self.fonts.get(dpi, false, 84, false);
            unsafe {
                SendMessageW(self.search_edit_hwnd, WM_SETFONT, hf as usize, 0);
                MoveWindow(self.search_edit_hwnd, w - pad - search_w, y + dpi.px(1), search_w, bar_h - dpi.px(2), 1);
            }
        }
        y += bar_h + dpi.px(8);

        // Scrollable Table Container
        let foot_h = dpi.px(58);
        let list_h = (h - y - foot_h - dpi.px(10)).max(dpi.px(120));
        self.list_rect = HitRect::new(pad, y, w - pad * 2, list_h);
        self.canvas.fill_round_rect(pad, y, w - pad * 2, list_h, dpi.px(6), t.card_bg, Some(t.border_soft));

        let hdr_row_h = dpi.px(24);
        self.canvas.fill_rect(pad + 1, y + 1, w - pad * 2 - 2, hdr_row_h, t.card_alt_bg);
        self.canvas.draw_text_single(pad + dpi.px(10), y, dpi.px(68), hdr_row_h, "ID", f_small, t.text_muted, false);
        self.canvas.draw_text_single(pad + dpi.px(82), y, dpi.px(330), hdr_row_h, "标题 / 子代理角色", f_small, t.text_muted, false);
        self.canvas.draw_text_single(pad + dpi.px(420), y, dpi.px(64), hdr_row_h, "步数", f_small, t.text_muted, true);
        self.canvas.draw_text_single(pad + dpi.px(492), y, dpi.px(80), hdr_row_h, "距今", f_small, t.text_muted, true);
        self.canvas.draw_text_single(pad + dpi.px(580), y, dpi.px(80), hdr_row_h, "磁盘占用", f_small, t.text_muted, true);
        self.canvas.draw_text_single(pad + dpi.px(672), y, w - pad * 2 - dpi.px(682), hdr_row_h, "状态 / 护栏原因", f_small, t.text_muted, false);

        let row_h = dpi.px(26);
        let visible_rows = ((list_h - hdr_row_h - dpi.px(4)) / row_h).max(1) as usize;
        if let Some(i) = inv {
            let items = self.filter_items(i);
            let max_off = items.len().saturating_sub(visible_rows);
            if self.scroll_offset > max_off {
                self.scroll_offset = max_off;
            }
            if items.is_empty() {
                self.canvas.draw_text_single(
                    pad + dpi.px(16),
                    y + hdr_row_h + dpi.px(18),
                    w - pad * 2 - dpi.px(32),
                    dpi.px(22),
                    "当前分类下没有匹配的对话记录",
                    f_reg,
                    t.text_muted,
                    false,
                );
            } else {
                for (ri, item) in items.iter().skip(self.scroll_offset).take(visible_rows).enumerate() {
                    let ry = y + hdr_row_h + (ri as i32) * row_h;
                    if ri % 2 == 1 {
                        self.canvas.fill_rect(pad + 1, ry, w - pad * 2 - 2, row_h, t.card_alt_bg);
                    }
                    let name = if !item.agent_name.is_empty() && !item.title.trim().is_empty() {
                        format!("{} · {}", item.agent_name, item.title)
                    } else if !item.agent_name.is_empty() {
                        item.agent_name.clone()
                    } else {
                        item.title.clone()
                    };
                    let is_cleanable = item.category == "cleanable_sub";
                    let status_col = if is_cleanable { t.orange } else if item.category == "main" { t.green } else { t.text_muted };
                    let status_lbl = if is_cleanable { "可安全清理" } else if item.protect_reason.is_empty() { "受保护" } else { item.protect_reason.as_str() };
                    self.canvas.draw_text_single(pad + dpi.px(10), ry, dpi.px(68), row_h, &item.short_id, f_mono, t.cyan, false);
                    self.canvas.draw_text_single(pad + dpi.px(82), ry, dpi.px(330), row_h, &name, f_reg, t.text_primary, false);
                    self.canvas.draw_text_single(pad + dpi.px(420), ry, dpi.px(64), row_h, &format!("{}", item.step_count), f_mono, t.text_secondary, true);
                    self.canvas.draw_text_single(pad + dpi.px(492), ry, dpi.px(80), row_h, &format_relative_age(item.age_min * 60.0), f_small, t.text_secondary, true);
                    self.canvas.draw_text_single(pad + dpi.px(580), ry, dpi.px(80), row_h, &format_bytes_human(item.disk_bytes), f_mono, t.text_secondary, true);
                    self.canvas.draw_text_single(pad + dpi.px(672), ry, w - pad * 2 - dpi.px(682), row_h, status_lbl, f_small, status_col, false);
                }
            }
        }

        y += list_h + dpi.px(8);

        // Status line + Footer action buttons
        let clean_mode_cn = match state.config.slot_clean_mode.as_str() {
            "archive" => "先归档校验再删",
            "delete" => "直接删除",
            _ => "移入回收站",
        };
        let info = if !self.status_banner.is_empty() {
            self.status_banner.clone()
        } else {
            format!(
                "当前策略: {} · 保护最近 {} 分钟 · 仅清理已确认子代理（主对话与未知类型绝对不删）",
                clean_mode_cn,
                state.config.slot_protect_age_min.max(30)
            )
        };
        self.canvas.draw_text_single(pad, y, w - pad * 2, dpi.px(18), &info, f_small, t.text_secondary, false);
        y += dpi.px(22);

        let btn_h = dpi.px(28);
        let btn_w = dpi.px(160);
        let clean_r = HitRect::new(pad, y, dpi.px(210), btn_h);
        let can_clean = inv.is_some_and(|i| i.cleanable_sub_count > 0) && !self.cleaning_busy;
        self.canvas.fill_round_rect(
            clean_r.x,
            clean_r.y,
            clean_r.w,
            clean_r.h,
            dpi.px(6),
            if can_clean { t.orange_bg } else { t.btn_bg },
            Some(if can_clean { t.orange } else { t.border_soft }),
        );
        self.canvas.draw_text_single(
            clean_r.x + dpi.px(12),
            clean_r.y,
            clean_r.w - dpi.px(24),
            clean_r.h,
            if self.cleaning_busy { "正在安全清理..." } else { "一键清理可回收子代理" },
            f_bold,
            if can_clean { t.orange } else { t.text_muted },
            false,
        );
        self.hit_zones.push(SlotsHitZone { hit: SlotsHit::BtnCleanNow, rect: clean_r });

        let close_b = HitRect::new(w - pad - dpi.px(104), y, dpi.px(104), btn_h);
        self.canvas.fill_round_rect(close_b.x, close_b.y, close_b.w, close_b.h, dpi.px(6), t.btn_bg, Some(t.border_soft));
        self.canvas.draw_text_single(close_b.x + dpi.px(12), close_b.y, close_b.w - dpi.px(24), close_b.h, "关闭窗口", f_bold, t.btn_text, false);
        self.hit_zones.push(SlotsHitZone { hit: SlotsHit::BtnCloseBottom, rect: close_b });

        let ref_b = HitRect::new(close_b.x - dpi.px(10) - btn_w, y, btn_w, btn_h);
        self.canvas.fill_round_rect(ref_b.x, ref_b.y, ref_b.w, ref_b.h, dpi.px(6), t.btn_bg, Some(t.border_soft));
        self.canvas.draw_text_single(ref_b.x + dpi.px(12), ref_b.y, ref_b.w - dpi.px(24), ref_b.h, "重新扫描本地会话", f_bold, t.btn_text, false);
        self.hit_zones.push(SlotsHitZone { hit: SlotsHit::BtnRefresh, rect: ref_b });

        (w, h)
    }

    pub fn invalidate_child_edits(&self) {
        if !self.search_edit_hwnd.is_null() {
            unsafe {
                InvalidateRect(self.search_edit_hwnd, std::ptr::null(), 1);
            }
        }
    }
}
