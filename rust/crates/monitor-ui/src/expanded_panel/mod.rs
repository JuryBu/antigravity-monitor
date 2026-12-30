//! Single-HWND expanded 5-card diagnostics dashboard window state, hit testing,
//! scrolling, bottom resize grip (3..12 rows), and deterministic buffer release on collapse.

pub mod layout;

use crate::app_state::{SharedUiState, UiAction};
use crate::canvas::{DibCanvas, DpiScale, FontCache, HitRect};
use crate::tooltip_text::{
    build_account_tooltip, build_conversation_tooltip, build_freshness_tooltip,
    build_log_cell_tooltip, build_slots_tooltip, build_speed_tooltip, build_status_tooltip,
    build_steps_tooltip, TipLines,
};
use crate::wallpaper::WallpaperManager;
use crate::popup_menu::{show_themed_popup_menu, PopupMenuItem};
use crate::themes::ThemePalette;
use windows_sys::Win32::Foundation::HWND;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PanelHit {
    None,
    HeaderStatus,
    AccountDropdown,
    BackToLive,
    RangeTab(String),
    PoolSwitch(String),
    StepsBar,
    SlotsBar,
    UpdateBanner,
    SpeedCard,
    FreshnessCard,
    ConvFilter(String),
    ConvRow(String),
    ResizeGrip,
    LogCell(String),
    BtnTopmost,
    BtnNotify,
    BtnAppearance,
    BtnSettings,
    BtnCopySummary,
    BtnOpenLogs,
    BtnQuit,
}

#[derive(Debug, Clone)]
pub struct PanelHitZone {
    pub hit: PanelHit,
    pub rect: HitRect,
}

pub struct ExpandedPanelView {
    pub canvas: DibCanvas,
    pub fonts: FontCache,
    pub hit_zones: Vec<PanelHitZone>,
    pub hover: PanelHit,
    pub last_width: i32,
    pub last_height: i32,
    pub conv_list_rect: HitRect,
    pub wheel_accum: i32,
    pub resize_dragging: bool,
    pub resize_start_y: i32,
    pub resize_start_rows: i32,
}

impl Default for ExpandedPanelView {
    fn default() -> Self {
        Self {
            canvas: DibCanvas::default(),
            fonts: FontCache::default(),
            hit_zones: Vec::new(),
            hover: PanelHit::None,
            last_width: 0,
            last_height: 0,
            conv_list_rect: HitRect::new(0, 0, 0, 0),
            wheel_accum: 0,
            resize_dragging: false,
            resize_start_y: 0,
            resize_start_rows: 5,
        }
    }
}

impl ExpandedPanelView {
    /// Immediately reclaim 4-5 MB expanded DIBSection + wallpaper buffers on collapse/hide.
    pub fn release_resources(&mut self, wp_mgr: &mut WallpaperManager) {
        self.canvas.release();
        self.fonts.clear();
        self.hit_zones.clear();
        self.hover = PanelHit::None;
        self.wheel_accum = 0;
        wp_mgr.release_pixel_buffers();
    }

    pub fn hit_test(&self, x: i32, y: i32) -> PanelHit {
        for z in self.hit_zones.iter().rev() {
            if z.rect.contains(x, y) {
                return z.hit.clone();
            }
        }
        PanelHit::None
    }

    pub fn render(&mut self, dpi: DpiScale, state: &mut SharedUiState, min_width: i32) -> (i32, i32) {
        layout::render_expanded_panel(self, dpi, state, min_width)
    }

    pub fn build_tooltip_for(&self, hit: &PanelHit, state: &SharedUiState) -> Option<TipLines> {
        let snap = state.snapshot.as_ref()?;
        let t = &state.theme;
        match hit {
            PanelHit::HeaderStatus => Some(build_status_tooltip(snap, t)),
            PanelHit::AccountDropdown | PanelHit::PoolSwitch(_) => Some(build_account_tooltip(snap, t)),
            PanelHit::StepsBar => Some(build_steps_tooltip(snap, t)),
            PanelHit::SlotsBar => Some(build_slots_tooltip(snap, t)),
            PanelHit::SpeedCard => Some(build_speed_tooltip(snap, state.pinned_conv_id.as_deref(), t)),
            PanelHit::FreshnessCard => Some(build_freshness_tooltip(snap, state.pinned_conv_id.as_deref(), t)),
            PanelHit::LogCell(cat) => Some(build_log_cell_tooltip(snap, cat, t)),
            PanelHit::ConvRow(cid) => {
                let conv = snap
                    .active_conversations
                    .iter()
                    .chain(snap.carryover_conversations.iter())
                    .find(|c| c.conversation_id == *cid)?;
                Some(build_conversation_tooltip(conv, t))
            }
            _ => None,
        }
    }

    pub fn on_click(&mut self, _hwnd: HWND, x: i32, y: i32, _state: &SharedUiState) -> Option<UiAction> {
        match self.hit_test(x, y) {
            PanelHit::AccountDropdown => Some(UiAction::OpenAccountMenu),
            PanelHit::BackToLive => Some(UiAction::SetViewAccount(String::new())),
            PanelHit::RangeTab(r) => Some(UiAction::SetHistoryRange(r)),
            PanelHit::PoolSwitch(fam) => Some(UiAction::SetQuotaFamily(fam)),
            PanelHit::SlotsBar => Some(UiAction::OpenSlots),
            PanelHit::UpdateBanner => Some(UiAction::OpenUpdatePage),
            PanelHit::ConvFilter(f) => Some(UiAction::SetConvFilter(f)),
            PanelHit::ConvRow(cid) => Some(UiAction::OpenDetail(cid)),
            PanelHit::LogCell(cat) => Some(UiAction::CopyLogCategory(cat)),
            PanelHit::BtnTopmost => Some(UiAction::ToggleTopmost),
            PanelHit::BtnNotify => Some(UiAction::ToggleNotifications),
            PanelHit::BtnAppearance => Some(UiAction::OpenAppearance),
            PanelHit::BtnSettings => Some(UiAction::OpenSettings),
            PanelHit::BtnCopySummary => Some(UiAction::CopySummary),
            PanelHit::BtnOpenLogs => Some(UiAction::OpenLogDir),
            PanelHit::BtnQuit => Some(UiAction::QuitApp),
            _ => None,
        }
    }

    pub fn on_right_click(&self, _hwnd: HWND, x: i32, y: i32, _state: &SharedUiState) -> Option<UiAction> {
        if let PanelHit::ConvRow(cid) = self.hit_test(x, y) {
            return Some(UiAction::OpenConvRowMenu(cid));
        }
        None
    }

    pub fn on_wheel(&mut self, x: i32, y: i32, delta: i32, state: &mut SharedUiState) -> bool {
        if delta == 0 || !self.conv_list_rect.contains(x, y) {
            return false;
        }
        let Some(ref snap) = state.snapshot else {
            return false;
        };
        if (self.wheel_accum > 0 && delta < 0) || (self.wheel_accum < 0 && delta > 0) {
            self.wheel_accum = 0;
        }
        self.wheel_accum = self.wheel_accum.saturating_add(delta);
        let steps = self.wheel_accum / 120;
        if steps == 0 {
            return false;
        }
        self.wheel_accum %= 120;

        let active_cfg = state.active_config();
        let filtered_len = filtered_conversations(snap, &active_cfg.conv_filter).len();
        let rows = active_cfg.conv_list_rows.clamp(3, 12) as usize;
        let max_off = filtered_len.saturating_sub(rows);
        let old = state.conv_scroll_offset;
        if steps < 0 {
            state.conv_scroll_offset = state
                .conv_scroll_offset
                .saturating_add(steps.unsigned_abs() as usize)
                .min(max_off);
        } else {
            state.conv_scroll_offset = state
                .conv_scroll_offset
                .saturating_sub(steps as usize)
                .min(max_off);
        }
        state.conv_scroll_offset != old
    }
}

pub fn filtered_conversations<'a>(
    snap: &'a monitor_core::models::MonitorSnapshot,
    filter: &str,
) -> Vec<&'a monitor_core::models::ConversationSummary> {
    snap.active_conversations
        .iter()
        .filter(|c| match filter {
            "main" => !c.is_subagent,
            "subagent" => c.is_subagent,
            _ => true,
        })
        .collect()
}

pub fn show_account_menu_detached(
    hwnd: HWND,
    view_account: &str,
    available_accounts: &[String],
    theme: &ThemePalette,
) -> Option<UiAction> {
    let mut items = Vec::with_capacity(available_accounts.len() + 3);
    items.push(PopupMenuItem::Action {
        id: 1,
        label: "自动跟随当前在线账号".to_string(),
        checked: view_account.is_empty(),
    });
    items.push(PopupMenuItem::Action {
        id: 2,
        label: "全机全部账号汇总".to_string(),
        checked: view_account == "__all__",
    });
    if !available_accounts.is_empty() {
        items.push(PopupMenuItem::Separator);
        for (idx, acct) in available_accounts.iter().enumerate() {
            items.push(PopupMenuItem::Action {
                id: 10 + idx as u32,
                label: acct.clone(),
                checked: view_account.eq_ignore_ascii_case(acct),
            });
        }
    }
    let cmd = show_themed_popup_menu(hwnd, None, false, items, theme)?;
    match cmd {
        1 => Some(UiAction::SetViewAccount(String::new())),
        2 => Some(UiAction::SetViewAccount("__all__".to_string())),
        n if n >= 10 => available_accounts
            .get((n - 10) as usize)
            .map(|a| UiAction::SetViewAccount(a.clone())),
        _ => None,
    }
}

pub fn show_conv_row_menu_detached(
    hwnd: HWND,
    cid: &str,
    is_pinned: bool,
    theme: &ThemePalette,
) -> Option<UiAction> {
    let items = vec![
        PopupMenuItem::Action {
            id: 1,
            label: "打开长线 3 图体检窗".to_string(),
            checked: false,
        },
        PopupMenuItem::Action {
            id: 2,
            label: if is_pinned { "取消顶栏聚焦" } else { "固定聚焦到顶栏" }.to_string(),
            checked: is_pinned,
        },
        PopupMenuItem::Separator,
        PopupMenuItem::Action {
            id: 3,
            label: "复制该对话诊断摘要".to_string(),
            checked: false,
        },
    ];
    let cmd = show_themed_popup_menu(hwnd, None, false, items, theme)?;
    match cmd {
        1 => Some(UiAction::OpenDetail(cid.to_string())),
        2 => Some(UiAction::PinConversation(if is_pinned {
            None
        } else {
            Some(cid.to_string())
        })),
        3 => Some(UiAction::CopyConvSummary(cid.to_string())),
        _ => None,
    }
}
