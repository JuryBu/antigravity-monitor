//! Native opaque borderless Conversation Slots & Subagent Cleanup Modal.
//! Uses a borderless themed Win32 `EDIT` control for live search + DIBSection software rendering
//! for KPI cards, filter/sort tabs, scrollable conversation table with themed scrollbar, and
//! two-step armed safe cleanup.
//! 1:1 port of `ui/slots_window.py`.

use crate::app_state::{SharedUiState, UiAction};
use crate::canvas::{DibCanvas, DpiScale, FontCache, HitRect};
use crate::themed_edit::{ThemedEditControl, WindowEditBrush};
use crate::topmost::get_monitor_work_area_for_point;
use monitor_core::formatting::{format_bytes_human, format_relative_age};
use monitor_core::models::{SlotConversationItem, SlotInventorySnapshot};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::{HWND, LRESULT, RECT};
use windows_sys::Win32::Graphics::Gdi::HDC;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER,
};

pub const ID_SLOTS_SEARCH_EDIT: isize = 3101;
const CLEAN_CONFIRM_WINDOW: Duration = Duration::from_secs(4);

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
    pub search_edit: ThemedEditControl,
    pub edit_brush: WindowEditBrush,
    pub visible: bool,
    pub active_tab: &'static str, // "cleanable_sub" | "protected_sub" | "main" | "unknown"
    pub sort_mode: &'static str,  // "time" | "size" | "steps"
    pub search_query: String,
    pub scroll_offset: usize,
    pub last_max_scroll: usize,
    pub wheel_accum: i32,
    pub canvas: DibCanvas,
    pub fonts: FontCache,
    pub hit_zones: Vec<SlotsHitZone>,
    pub hover_hit: SlotsHit,
    pub pressed_hit: SlotsHit,
    pub list_rect: HitRect,
    pub last_width: i32,
    pub last_height: i32,
    pub dragging: bool,
    pub drag_start_screen: (i32, i32),
    pub drag_win_start: (i32, i32),
    pub cleaning_busy: bool,
    pub confirm_clean_until: Option<Instant>,
    pub status_banner: String,
}

impl Default for SlotsWindowView {
    fn default() -> Self {
        Self {
            hwnd: std::ptr::null_mut(),
            search_edit: ThemedEditControl::default(),
            edit_brush: WindowEditBrush::default(),
            visible: false,
            active_tab: "cleanable_sub",
            sort_mode: "time",
            search_query: String::new(),
            scroll_offset: 0,
            last_max_scroll: 0,
            wheel_accum: 0,
            canvas: DibCanvas::default(),
            fonts: FontCache::default(),
            hit_zones: Vec::new(),
            hover_hit: SlotsHit::None,
            pressed_hit: SlotsHit::None,
            list_rect: HitRect::new(0, 0, 0, 0),
            last_width: 0,
            last_height: 0,
            dragging: false,
            drag_start_screen: (0, 0),
            drag_win_start: (0, 0),
            cleaning_busy: false,
            confirm_clean_until: None,
            status_banner: String::new(),
        }
    }
}

impl SlotsWindowView {
    pub fn ensure_controls(&mut self, parent: HWND, dpi: DpiScale) {
        if self.search_edit.is_created() || parent.is_null() {
            return;
        }
        let hf = self.fonts.get(dpi, false, 84, false);
        self.search_edit = ThemedEditControl::create(parent, ID_SLOTS_SEARCH_EDIT, hf, Some(120));
    }

    pub fn sync_search_text(&mut self) -> bool {
        if !self.search_edit.is_created() {
            return false;
        }
        let trimmed = self.search_edit.text().trim().to_lowercase();
        if trimmed != self.search_query {
            self.search_query = trimmed;
            self.scroll_offset = 0;
            self.confirm_clean_until = None;
            return true;
        }
        false
    }

    pub fn has_active_capture(&self) -> bool {
        self.dragging || self.pressed_hit != SlotsHit::None
    }

    pub fn cancel_interaction(&mut self) {
        self.dragging = false;
        self.pressed_hit = SlotsHit::None;
    }

    pub fn handle_ctlcolor_edit(&self, hdc: HDC) -> LRESULT {
        self.edit_brush.handle_ctlcolor(hdc)
    }

    pub fn is_clean_armed(&self) -> bool {
        self.confirm_clean_until
            .is_some_and(|until| Instant::now() < until)
    }

    pub fn release_resources(&mut self) {
        self.canvas.release();
        self.fonts.clear();
        self.hit_zones.clear();
        self.edit_brush.release();
        self.visible = false;
        self.dragging = false;
        self.pressed_hit = SlotsHit::None;
        self.hover_hit = SlotsHit::None;
        self.search_query.clear();
        self.scroll_offset = 0;
        self.last_max_scroll = 0;
        self.wheel_accum = 0;
        self.confirm_clean_until = None;
        self.status_banner.clear();
        self.search_edit.destroy();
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
                    it.title.to_lowercase().contains(&self.search_query)
                        || it.short_id.to_lowercase().contains(&self.search_query)
                        || it.conversation_id.to_lowercase().contains(&self.search_query)
                        || it.agent_name.to_lowercase().contains(&self.search_query)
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
        if delta == 0 || self.last_max_scroll == 0 {
            return false;
        }
        if (self.wheel_accum > 0 && delta < 0) || (self.wheel_accum < 0 && delta > 0) {
            self.wheel_accum = 0;
        }
        self.wheel_accum = self.wheel_accum.saturating_add(delta);
        let steps = self.wheel_accum / 120;
        if steps == 0 {
            return false;
        }
        self.wheel_accum %= 120;

        let old = self.scroll_offset;
        let step_rows = (steps.unsigned_abs() as usize).saturating_mul(2);
        if steps < 0 {
            self.scroll_offset = self
                .scroll_offset
                .saturating_add(step_rows)
                .min(self.last_max_scroll);
        } else {
            self.scroll_offset = self.scroll_offset.saturating_sub(step_rows);
        }
        self.scroll_offset != old
    }

    pub fn on_mouse_move(&mut self, x: i32, y: i32, screen_x: i32, screen_y: i32) -> bool {
        if self.dragging && !self.hwnd.is_null() {
            let dx = screen_x - self.drag_start_screen.0;
            let dy = screen_y - self.drag_start_screen.1;
            let dpi = DpiScale::for_hwnd(self.hwnd);
            let keep_x = dpi.px(140).min(self.last_width.max(80));
            let keep_y = dpi.px(60).min(self.last_height.max(40));
            let (vx0, vy0, vx1, vy1) = get_monitor_work_area_for_point(screen_x, screen_y);
            let min_x = vx0 - self.last_width + keep_x;
            let max_x = (vx1 - keep_x).max(min_x);
            let max_y = (vy1 - keep_y).max(vy0);
            let nx = (self.drag_win_start.0 + dx).clamp(min_x, max_x);
            let ny = (self.drag_win_start.1 + dy).clamp(vy0, max_y);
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
        let hit = self.hit_test(x, y);
        self.pressed_hit = hit.clone();
        if hit == SlotsHit::HeaderDrag && !self.hwnd.is_null() {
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
        let pressed = std::mem::replace(&mut self.pressed_hit, SlotsHit::None);
        if self.dragging {
            self.dragging = false;
            return (None, false);
        }
        let hit = self.hit_test(x, y);
        if pressed != SlotsHit::None && hit != pressed {
            return (None, false);
        }
        if hit != SlotsHit::BtnCleanNow && self.confirm_clean_until.is_some() {
            self.confirm_clean_until = None;
        }
        match hit {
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
                let inv = state
                    .full_slot_inventory
                    .as_ref()
                    .or_else(|| state.snapshot.as_ref().and_then(|s| s.slot_inventory.as_ref()));
                let cleanable = inv.map(|i| i.cleanable_sub_count).unwrap_or(0);
                if cleanable == 0 {
                    return (None, false);
                }
                let cfg = &state.config;
                if !self.is_clean_armed() {
                    self.confirm_clean_until = Some(Instant::now() + CLEAN_CONFIRM_WINDOW);
                    let mode_warn = match cfg.slot_clean_mode.as_str() {
                        "delete" => "【永久直接删除】",
                        "archive" => "先归档校验再删",
                        _ => "移入回收站",
                    };
                    let scope_note = if self.search_query.is_empty() {
                        format!("全部 {cleanable} 条可回收子代理")
                    } else {
                        format!("按全局策略清理全部 {cleanable} 条可回收子代理（不受当前搜索筛选影响）")
                    };
                    self.status_banner = format!("⚠ 请 4 秒内再次点击确认：{mode_warn} {scope_note}");
                    return (None, true);
                }
                self.confirm_clean_until = None;
                self.cleaning_busy = true;
                self.status_banner = "正在执行安全清理，请稍候...".to_string();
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
        self.edit_brush.sync(t);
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
        let cap_val = inv.map(|i| i.cap).unwrap_or(0);
        let badge = if cap_val > 0 {
            format!("{cap_val} 槽位守护")
        } else {
            "本地会话清理".to_string()
        };
        let bw = if cap_val >= 1000 { dpi.px(104) } else { dpi.px(90) };
        self.canvas.fill_round_rect(pad, y + dpi.px(3), bw, dpi.px(22), dpi.px(5), t.card_alt_bg, Some(t.cyan));
        self.canvas.draw_text_centered(pad, y + dpi.px(3), bw, dpi.px(22), &badge, f_small, t.cyan);
        self.canvas.draw_text_single(pad + bw + dpi.px(10), y, dpi.px(260), hdr_h, "本机对话分布与子代理清理", f_title, t.text_primary, false);

        // Close & Auto-clean buttons
        let close_w = dpi.px(26);
        let close_r = HitRect::new(w - pad - close_w, y + dpi.px(2), close_w, dpi.px(24));
        let close_bg = if self.hover_hit == SlotsHit::CloseBtn { t.red_bg } else { t.btn_bg };
        let close_fg = if self.hover_hit == SlotsHit::CloseBtn { t.red } else { t.text_secondary };
        self.canvas.fill_round_rect(close_r.x, close_r.y, close_r.w, close_r.h, dpi.px(5), close_bg, Some(t.border_soft));
        self.canvas.draw_text_centered(close_r.x, close_r.y, close_r.w, close_r.h, "✕", f_bold, close_fg);
        self.hit_zones.push(SlotsHitZone { hit: SlotsHit::CloseBtn, rect: close_r });

        let auto_on = state.config.slot_auto_clean_enabled;
        let auto_w = dpi.px(96);
        let auto_r = HitRect::new(close_r.x - dpi.px(8) - auto_w, y + dpi.px(2), auto_w, dpi.px(24));
        let auto_bg = if auto_on {
            t.green_bg
        } else if self.hover_hit == SlotsHit::ToggleAutoClean {
            t.btn_hover
        } else {
            t.btn_bg
        };
        self.canvas.fill_round_rect(
            auto_r.x,
            auto_r.y,
            auto_r.w,
            auto_r.h,
            dpi.px(5),
            auto_bg,
            Some(if auto_on { t.green } else { t.border_soft }),
        );
        self.canvas.draw_text_centered(
            auto_r.x,
            auto_r.y,
            auto_r.w,
            auto_r.h,
            if auto_on { "自动清理:开" } else { "自动清理:关" },
            f_small,
            if auto_on { t.green } else { t.text_secondary },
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
            let hov = self.hover_hit == SlotsHit::Tab(k);
            let bg = if act { t.btn_active } else if hov { t.btn_hover } else { t.btn_bg };
            self.canvas.fill_round_rect(
                tr.x,
                tr.y,
                tr.w,
                tr.h,
                dpi.px(5),
                bg,
                Some(if act || hov { t.cyan } else { t.border_soft }),
            );
            self.canvas.draw_text_centered(tr.x, tr.y, tr.w, tr.h, lbl, f_small, if act { t.cyan } else { t.text_secondary });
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
            let hov = self.hover_hit == SlotsHit::Sort(k);
            let bg = if act { t.btn_active } else if hov { t.btn_hover } else { t.card_bg };
            self.canvas.fill_round_rect(
                sr.x,
                sr.y,
                sr.w,
                sr.h,
                dpi.px(5),
                bg,
                Some(if act || hov { t.cyan } else { t.border_soft }),
            );
            self.canvas.draw_text_centered(sr.x, sr.y, sr.w, sr.h, lbl, f_small, if act { t.cyan } else { t.text_muted });
            self.hit_zones.push(SlotsHitZone { hit: SlotsHit::Sort(k), rect: sr });
            tx += sw + dpi.px(4);
        }

        // Position borderless themed search EDIT control on the right
        let search_w = (w - pad - tx - dpi.px(48)).max(dpi.px(120));
        self.canvas.draw_text_single(w - pad - search_w - dpi.px(40), y, dpi.px(36), bar_h, "搜索:", f_small, t.text_muted, true);
        let f_search = self.fonts.get(dpi, false, 84, false);
        self.search_edit.layout(
            &mut self.canvas,
            dpi,
            HitRect::new(w - pad - search_w, y + dpi.px(1), search_w, bar_h - dpi.px(2)),
            f_search,
            t,
        );
        y += bar_h + dpi.px(8);

        // Scrollable Table Container
        let foot_h = dpi.px(58);
        let list_h = (h - y - foot_h - dpi.px(10)).max(dpi.px(120));
        self.list_rect = HitRect::new(pad, y, w - pad * 2, list_h);
        self.canvas.fill_round_rect(pad, y, w - pad * 2, list_h, dpi.px(6), t.card_bg, Some(t.border_soft));

        let hdr_row_h = dpi.px(24);
        self.canvas.fill_rect(pad + 1, y + 1, w - pad * 2 - 2, hdr_row_h, t.card_alt_bg);
        self.canvas.draw_text_single(pad + dpi.px(10), y, dpi.px(68), hdr_row_h, "ID", f_small, t.text_muted, false);
        self.canvas.draw_text_single(pad + dpi.px(82), y, dpi.px(326), hdr_row_h, "标题 / 子代理角色", f_small, t.text_muted, false);
        self.canvas.draw_text_single(pad + dpi.px(416), y, dpi.px(64), hdr_row_h, "步数", f_small, t.text_muted, true);
        self.canvas.draw_text_single(pad + dpi.px(488), y, dpi.px(80), hdr_row_h, "距今", f_small, t.text_muted, true);
        self.canvas.draw_text_single(pad + dpi.px(576), y, dpi.px(80), hdr_row_h, "磁盘占用", f_small, t.text_muted, true);
        self.canvas.draw_text_single(pad + dpi.px(668), y, w - pad * 2 - dpi.px(688), hdr_row_h, "状态 / 护栏原因", f_small, t.text_muted, false);

        let row_h = dpi.px(26);
        let body_top = y + hdr_row_h;
        let body_h = (list_h - hdr_row_h - dpi.px(4)).max(row_h);
        let visible_rows = (body_h / row_h).max(1) as usize;
        self.last_max_scroll = 0;
        if let Some(i) = inv {
            let items = self.filter_items(i);
            let total_items = items.len();
            let max_off = total_items.saturating_sub(visible_rows);
            self.last_max_scroll = max_off;
            if self.scroll_offset > max_off {
                self.scroll_offset = max_off;
            }
            if items.is_empty() {
                self.canvas.draw_text_single(
                    pad + dpi.px(16),
                    body_top + dpi.px(18),
                    w - pad * 2 - dpi.px(32),
                    dpi.px(22),
                    "当前分类下没有匹配的对话记录",
                    f_reg,
                    t.text_muted,
                    false,
                );
            } else {
                let sb_reserve = if max_off > 0 { dpi.px(10) } else { 0 };
                for (ri, item) in items.iter().skip(self.scroll_offset).take(visible_rows).enumerate() {
                    let ry = body_top + (ri as i32) * row_h;
                    if ri % 2 == 1 {
                        self.canvas.fill_rect(pad + 1, ry, w - pad * 2 - 2 - sb_reserve, row_h, t.card_alt_bg);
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
                    self.canvas.draw_text_single(pad + dpi.px(82), ry, dpi.px(326), row_h, &name, f_reg, t.text_primary, false);
                    self.canvas.draw_text_single(pad + dpi.px(416), ry, dpi.px(64), row_h, &format!("{}", item.step_count), f_mono, t.text_secondary, true);
                    self.canvas.draw_text_single(pad + dpi.px(488), ry, dpi.px(80), row_h, &format_relative_age(item.age_min * 60.0), f_small, t.text_secondary, true);
                    self.canvas.draw_text_single(pad + dpi.px(576), ry, dpi.px(80), row_h, &format_bytes_human(item.disk_bytes), f_mono, t.text_secondary, true);
                    self.canvas.draw_text_single(pad + dpi.px(668), ry, (w - pad * 2 - dpi.px(678) - sb_reserve).max(dpi.px(40)), row_h, status_lbl, f_small, status_col, false);
                }

                // Custom themed vertical scrollbar when overflowed
                if max_off > 0 {
                    let sb_w = dpi.px(5).max(3);
                    let sb_x = pad + w - pad * 2 - sb_w - dpi.px(4);
                    let sb_y = body_top + dpi.px(3);
                    let sb_h = (body_h - dpi.px(6)).max(dpi.px(24));
                    self.canvas.fill_round_rect(sb_x, sb_y, sb_w, sb_h, sb_w / 2, t.bar_track, None);
                    let thumb_h = (((visible_rows as f64) / (total_items.max(1) as f64)) * sb_h as f64)
                        .round()
                        .clamp(dpi.px(18) as f64, sb_h as f64) as i32;
                    let thumb_y = sb_y
                        + (((self.scroll_offset as f64) / (max_off as f64)) * ((sb_h - thumb_h).max(0) as f64))
                            .round() as i32;
                    self.canvas.fill_round_rect(sb_x, thumb_y, sb_w, thumb_h, sb_w / 2, t.border, None);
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
        let armed = self.is_clean_armed();
        if !armed && self.confirm_clean_until.is_some() {
            self.confirm_clean_until = None;
            if self.status_banner.starts_with("⚠ 请") {
                self.status_banner.clear();
            }
        }
        let info = if !self.status_banner.is_empty() {
            self.status_banner.clone()
        } else if state.read_only {
            "当前为只读模式（--readonly）：仅查看本地会话分布，清理写入已禁用".to_string()
        } else {
            format!(
                "当前策略: {} · 保护最近 {} 分钟 · 仅清理已确认子代理（主对话与未知类型绝对不删）",
                clean_mode_cn,
                state.config.slot_protect_age_min.max(30)
            )
        };
        let info_col = if armed {
            if state.config.slot_clean_mode == "delete" { t.red } else { t.orange }
        } else {
            t.text_secondary
        };
        self.canvas.draw_text_single(pad, y, w - pad * 2, dpi.px(18), &info, f_small, info_col, false);
        y += dpi.px(22);

        let btn_h = dpi.px(28);
        let btn_w = dpi.px(160);
        let clean_r = HitRect::new(pad, y, dpi.px(230), btn_h);
        let can_clean = !state.read_only && inv.is_some_and(|i| i.cleanable_sub_count > 0) && !self.cleaning_busy;
        let is_del = state.config.slot_clean_mode == "delete";
        let (clean_bg, clean_bdr, clean_fg, clean_lbl) = if self.cleaning_busy {
            (t.btn_bg, t.border_soft, t.text_muted, "正在安全清理...")
        } else if state.read_only {
            (t.btn_bg, t.border_soft, t.text_muted, "只读模式（已禁用清理）")
        } else if armed {
            if is_del {
                (t.red_bg, t.red, t.red, "⚠ 再次点击确认永久删除")
            } else {
                (t.orange_bg, t.orange, t.orange, "⚠ 再次点击确认清理")
            }
        } else if can_clean {
            let bg = if self.hover_hit == SlotsHit::BtnCleanNow {
                t.btn_hover
            } else if is_del {
                t.red_bg
            } else {
                t.orange_bg
            };
            let accent = if is_del { t.red } else { t.orange };
            (bg, accent, accent, "一键清理可回收子代理")
        } else {
            (t.btn_bg, t.border_soft, t.text_muted, "暂无可回收子代理")
        };
        self.canvas.fill_round_rect(clean_r.x, clean_r.y, clean_r.w, clean_r.h, dpi.px(6), clean_bg, Some(clean_bdr));
        self.canvas.draw_text_centered(clean_r.x, clean_r.y, clean_r.w, clean_r.h, clean_lbl, f_bold, clean_fg);
        self.hit_zones.push(SlotsHitZone { hit: SlotsHit::BtnCleanNow, rect: clean_r });

        let close_b = HitRect::new(w - pad - dpi.px(104), y, dpi.px(104), btn_h);
        let close_b_bg = if self.hover_hit == SlotsHit::BtnCloseBottom { t.btn_hover } else { t.btn_bg };
        self.canvas.fill_round_rect(close_b.x, close_b.y, close_b.w, close_b.h, dpi.px(6), close_b_bg, Some(t.border_soft));
        self.canvas.draw_text_centered(close_b.x, close_b.y, close_b.w, close_b.h, "关闭窗口", f_bold, t.btn_text);
        self.hit_zones.push(SlotsHitZone { hit: SlotsHit::BtnCloseBottom, rect: close_b });

        let ref_b = HitRect::new(close_b.x - dpi.px(10) - btn_w, y, btn_w, btn_h);
        let ref_bg = if self.hover_hit == SlotsHit::BtnRefresh { t.btn_hover } else { t.btn_bg };
        self.canvas.fill_round_rect(ref_b.x, ref_b.y, ref_b.w, ref_b.h, dpi.px(6), ref_bg, Some(t.border_soft));
        self.canvas.draw_text_centered(ref_b.x, ref_b.y, ref_b.w, ref_b.h, "重新扫描本地会话", f_bold, t.btn_text);
        self.hit_zones.push(SlotsHitZone { hit: SlotsHit::BtnRefresh, rect: ref_b });

        (w, h)
    }

    pub fn invalidate_child_edits(&self) {
        self.search_edit.invalidate();
    }
}
