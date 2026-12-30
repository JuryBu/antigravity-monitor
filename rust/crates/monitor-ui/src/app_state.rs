//! Shared UI application state, command actions, native Win32 dialogs & clipboard helpers,
//! and Win32 memory / GDI handle introspection.

use crate::themes::{resolve_effective_theme, ThemePalette};
use crate::wallpaper::WallpaperManager;
use monitor_core::config::MonitorConfig;
use monitor_core::models::{
    ConversationDetailReport, MonitorSnapshot, SlotCleanupResult, SlotInventorySnapshot,
    UpdateCheckResult,
};
use std::collections::{HashMap, VecDeque};
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::time::Instant;
use windows_sys::Win32::Foundation::{GlobalFree, HANDLE, HWND};
use windows_sys::Win32::System::DataExchange::{
    CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
};
use windows_sys::Win32::System::Memory::{
    GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE,
};
use windows_sys::Win32::System::ProcessStatus::{
    K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;
use windows_sys::Win32::UI::Controls::Dialogs::{
    GetOpenFileNameW, GetSaveFileNameW, OFN_EXPLORER, OFN_FILEMUSTEXIST, OFN_HIDEREADONLY,
    OFN_NOCHANGEDIR, OFN_OVERWRITEPROMPT, OPENFILENAMEW,
};
use windows_sys::Win32::UI::Shell::{
    SHBrowseForFolderW, SHGetPathFromIDListW, BIF_NEWDIALOGSTYLE, BIF_RETURNONLYFSDIRS,
    BROWSEINFOW,
};
#[link(name = "user32")]
extern "system" {
    fn GetGuiResources(h_process: HANDLE, ui_flags: u32) -> u32;
}
const GR_GDIOBJECTS: u32 = 0;
const GR_USEROBJECTS: u32 = 1;

pub const WM_APP_SNAPSHOT: u32 = 0x8001;
pub const WM_APP_WAKEUP: u32 = 0x8002;
pub const WM_APP_UPDATE_RESULT: u32 = 0x8003;
pub const WM_APP_CLEANUP_DONE: u32 = 0x8004;
pub const WM_APP_TRAY: u32 = 0x8005;
pub const WM_APP_DETAIL_READY: u32 = 0x8006;
pub const WM_APP_SLOTS_READY: u32 = 0x8007;

/// Detail reports kept in memory at most (each can pin thousands of `DetailPoint`s).
pub const DETAIL_REPORTS_CAP: usize = 2;

#[derive(Debug, Clone, Default)]
pub struct ProcessResourceStats {
    pub private_bytes: usize,
    pub working_set_bytes: usize,
    pub gdi_objects: u32,
    pub user_objects: u32,
}

pub fn query_process_resources() -> ProcessResourceStats {
    let mut stats = ProcessResourceStats::default();
    unsafe {
        let hproc = GetCurrentProcess();
        let mut pmc: PROCESS_MEMORY_COUNTERS_EX = std::mem::zeroed();
        pmc.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
        if K32GetProcessMemoryInfo(
            hproc,
            &mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX as *mut _,
            pmc.cb,
        ) != 0
        {
            stats.private_bytes = pmc.PrivateUsage;
            stats.working_set_bytes = pmc.WorkingSetSize;
        }
        stats.gdi_objects = GetGuiResources(hproc, GR_GDIOBJECTS);
        stats.user_objects = GetGuiResources(hproc, GR_USEROBJECTS);
    }
    stats
}

pub fn copy_text_to_clipboard(hwnd: HWND, text: &str) -> bool {
    let wide: Vec<u16> = OsStr::new(text).encode_wide().chain(Some(0)).collect();
    let bytes = wide.len() * 2;
    unsafe {
        if OpenClipboard(hwnd) == 0 {
            return false;
        }
        EmptyClipboard();
        let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes);
        if hmem.is_null() {
            CloseClipboard();
            return false;
        }
        let ptr = GlobalLock(hmem) as *mut u16;
        if !ptr.is_null() {
            std::ptr::copy_nonoverlapping(wide.as_ptr(), ptr, wide.len());
            GlobalUnlock(hmem);
            const CF_UNICODETEXT: u32 = 13;
            if SetClipboardData(CF_UNICODETEXT, hmem).is_null() {
                GlobalFree(hmem);
            }
        } else {
            GlobalFree(hmem);
        }
        CloseClipboard();
    }
    true
}

/// Open native file picker with `OFN_NOCHANGEDIR` so working directory is never mutated.
pub fn open_file_dialog(
    owner: HWND,
    title: &str,
    filter_pairs: &[(&str, &str)],
    dark: bool,
) -> Option<PathBuf> {
    crate::topmost::apply_preferred_app_dark_mode(dark);
    let mut filter_w: Vec<u16> = Vec::new();
    for &(label, pat) in filter_pairs {
        filter_w.extend(OsStr::new(label).encode_wide());
        filter_w.push(0);
        filter_w.extend(OsStr::new(pat).encode_wide());
        filter_w.push(0);
    }
    filter_w.push(0);
    let title_w: Vec<u16> = OsStr::new(title).encode_wide().chain(Some(0)).collect();
    let mut buf = vec![0u16; 4096];
    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = owner;
    ofn.lpstrFilter = filter_w.as_ptr();
    ofn.lpstrFile = buf.as_mut_ptr();
    ofn.nMaxFile = buf.len() as u32;
    ofn.lpstrTitle = title_w.as_ptr();
    ofn.Flags = OFN_EXPLORER | OFN_FILEMUSTEXIST | OFN_HIDEREADONLY | OFN_NOCHANGEDIR;
    let ok = unsafe { GetOpenFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(0);
    if end == 0 {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..end])))
}

/// Save native file dialog with `OFN_NOCHANGEDIR`.
pub fn save_file_dialog(
    owner: HWND,
    title: &str,
    default_name: &str,
    filter_pairs: &[(&str, &str)],
    default_ext: &str,
    dark: bool,
) -> Option<PathBuf> {
    crate::topmost::apply_preferred_app_dark_mode(dark);
    let mut filter_w: Vec<u16> = Vec::new();
    for &(label, pat) in filter_pairs {
        filter_w.extend(OsStr::new(label).encode_wide());
        filter_w.push(0);
        filter_w.extend(OsStr::new(pat).encode_wide());
        filter_w.push(0);
    }
    filter_w.push(0);
    let title_w: Vec<u16> = OsStr::new(title).encode_wide().chain(Some(0)).collect();
    let ext_w: Vec<u16> = OsStr::new(default_ext).encode_wide().chain(Some(0)).collect();
    let mut buf = vec![0u16; 4096];
    let def_w: Vec<u16> = OsStr::new(default_name).encode_wide().collect();
    let copy_n = def_w.len().min(buf.len() - 1);
    buf[..copy_n].copy_from_slice(&def_w[..copy_n]);

    let mut ofn: OPENFILENAMEW = unsafe { std::mem::zeroed() };
    ofn.lStructSize = std::mem::size_of::<OPENFILENAMEW>() as u32;
    ofn.hwndOwner = owner;
    ofn.lpstrFilter = filter_w.as_ptr();
    ofn.lpstrFile = buf.as_mut_ptr();
    ofn.nMaxFile = buf.len() as u32;
    ofn.lpstrTitle = title_w.as_ptr();
    ofn.lpstrDefExt = ext_w.as_ptr();
    ofn.Flags = OFN_EXPLORER | OFN_OVERWRITEPROMPT | OFN_HIDEREADONLY | OFN_NOCHANGEDIR;
    let ok = unsafe { GetSaveFileNameW(&mut ofn) };
    if ok == 0 {
        return None;
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(0);
    if end == 0 {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(&buf[..end])))
}

/// Native folder picker via `SHBrowseForFolderW` (zero raw COM vtable risk).
pub fn browse_folder_dialog(owner: HWND, title: &str, dark: bool) -> Option<PathBuf> {
    crate::topmost::apply_preferred_app_dark_mode(dark);
    let title_w: Vec<u16> = OsStr::new(title).encode_wide().chain(Some(0)).collect();
    let mut bi: BROWSEINFOW = unsafe { std::mem::zeroed() };
    bi.hwndOwner = owner;
    bi.lpszTitle = title_w.as_ptr();
    bi.ulFlags = BIF_NEWDIALOGSTYLE | BIF_RETURNONLYFSDIRS;
    let pidl = unsafe { SHBrowseForFolderW(&mut bi) };
    if pidl.is_null() {
        return None;
    }
    let mut path_buf = vec![0u16; 4096];
    let ok = unsafe { SHGetPathFromIDListW(pidl, path_buf.as_mut_ptr()) };
    unsafe {
        windows_sys::Win32::System::Com::CoTaskMemFree(pidl as *const _);
    }
    if ok == 0 {
        return None;
    }
    let end = path_buf.iter().position(|&c| c == 0).unwrap_or(0);
    if end == 0 {
        return None;
    }
    Some(PathBuf::from(String::from_utf16_lossy(&path_buf[..end])))
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub enum UiAction {
    ToggleExpand,
    SetExpanded(bool),
    HideToTray,
    ShowMain,
    CycleTheme,
    SelectTheme(String),
    ToggleTopmost,
    ToggleNotifications,
    ToggleStartMinimized,
    ToggleAutoClean,
    ToggleStartup,
    SetWindowAlpha(f64),
    SetViewAccount(String),
    SetHistoryRange(String),
    SetConvFilter(String),
    SetConvListRows(i32),
    SetQuotaFamily(String),
    PinConversation(Option<String>),
    OpenDetail(String),
    RefreshDetail(String),
    OpenSlots,
    RefreshSlots,
    OpenSettings,
    OpenAppearance,
    OpenAccountMenu,
    OpenConvRowMenu(String),
    BrowseSettingsArchive,
    PickAppearanceWallpaper,
    ExportAppearancePreset,
    ImportAppearancePreset,
    CopySummary,
    CopyConvSummary(String),
    CopyLogCategory(String),
    OpenLogDir,
    CheckUpdateNow,
    OpenUpdatePage,
    TriggerRefresh,
    RunSlotCleanup { protect_min: i32, mode: String, archive_dir: String, dry_run: bool },
    SaveConfigPatch(serde_json::Map<String, serde_json::Value>),
    PreviewAppearance(Option<MonitorConfig>),
    PreviewAlpha(Option<f64>),
    SaveWindowPosition(i32, i32),
    RestartApp,
    QuitApp,
}

pub struct SharedUiState {
    #[allow(dead_code)]
    pub app_root: PathBuf,
    pub read_only: bool,
    pub config: MonitorConfig,
    pub appearance_preview: Option<MonitorConfig>,
    pub alpha_preview: Option<f64>,
    pub theme: ThemePalette,
    pub wallpaper_mgr: WallpaperManager,
    pub snapshot: Option<MonitorSnapshot>,
    pub full_slot_inventory: Option<SlotInventorySnapshot>,
    pub expanded: bool,
    pub visible: bool,
    pub view_account: String,
    pub history_range: String,
    pub pinned_conv_id: Option<String>,
    pub conv_scroll_offset: usize,
    pub latest_update: Option<UpdateCheckResult>,
    pub last_cleanup: Option<SlotCleanupResult>,
    pub detail_reports: HashMap<String, ConversationDetailReport>,
    /// Insertion order for `detail_reports` LRU eviction (oldest first).
    pub detail_report_order: VecDeque<String>,
    pub toast_banner: Option<(String, bool, Instant)>,
    pub dragging_any: bool,
    /// A snapshot arrived while dragging; repaint once after the drag ends.
    pub pending_snapshot_redraw: bool,
    /// Last user interaction (hover / click / toast / copy feedback) for idle timer slow-down.
    pub last_interaction_at: Option<Instant>,
}

impl SharedUiState {
    pub fn new(app_root: PathBuf, config: MonitorConfig, read_only: bool) -> Self {
        let mut wp_mgr = WallpaperManager::default();
        let theme = Self::compute_theme(&config, &mut wp_mgr);
        // Collapsed startup: accent_cache keeps the 7-byte #RRGGBB tint; release decoded pixels immediately!
        wp_mgr.release_pixel_buffers();
        Self {
            app_root,
            read_only,
            config,
            appearance_preview: None,
            alpha_preview: None,
            theme,
            wallpaper_mgr: wp_mgr,
            snapshot: None,
            full_slot_inventory: None,
            expanded: false,
            visible: true,
            view_account: String::new(),
            history_range: "30m".to_string(),
            pinned_conv_id: None,
            conv_scroll_offset: 0,
            latest_update: None,
            last_cleanup: None,
            detail_reports: HashMap::new(),
            detail_report_order: VecDeque::new(),
            toast_banner: None,
            dragging_any: false,
            pending_snapshot_redraw: false,
            last_interaction_at: None,
        }
    }

    /// Store a detail report, evicting the oldest beyond `DETAIL_REPORTS_CAP`.
    pub fn insert_detail_report(&mut self, cid: String, report: ConversationDetailReport) {
        self.detail_report_order.retain(|c| c != &cid);
        self.detail_report_order.push_back(cid.clone());
        self.detail_reports.insert(cid, report);
        while self.detail_report_order.len() > DETAIL_REPORTS_CAP {
            if let Some(old) = self.detail_report_order.pop_front() {
                self.detail_reports.remove(&old);
            }
        }
        if self.detail_reports.len() > self.detail_report_order.len() {
            let order = &self.detail_report_order;
            self.detail_reports.retain(|k, _| order.iter().any(|c| c == k));
        }
    }

    /// Drop one detail report (detail window closed) and return its memory to the allocator.
    pub fn release_detail_report(&mut self, cid: &str) {
        self.detail_reports.remove(cid);
        self.detail_report_order.retain(|c| c != cid);
        if self.detail_reports.is_empty() {
            self.detail_reports.shrink_to_fit();
            self.detail_report_order.shrink_to_fit();
        }
    }

    /// Drop every detail report.
    pub fn clear_detail_reports(&mut self) {
        self.detail_reports.clear();
        self.detail_report_order.clear();
        self.detail_reports.shrink_to_fit();
        self.detail_report_order.shrink_to_fit();
    }

    pub fn note_interaction(&mut self) {
        self.last_interaction_at = Some(Instant::now());
    }

    /// True when no interaction happened within `idle_ms` (never interacted counts as idle).
    pub fn is_interaction_idle(&self, idle_ms: u64) -> bool {
        match self.last_interaction_at {
            Some(at) => at.elapsed().as_millis() >= u128::from(idle_ms),
            None => true,
        }
    }

    pub fn active_config(&self) -> &MonitorConfig {
        self.appearance_preview.as_ref().unwrap_or(&self.config)
    }

    pub fn effective_alpha(&self) -> f64 {
        self.alpha_preview
            .unwrap_or_else(|| self.active_config().window_alpha)
            .clamp(0.72, 1.0)
    }

    pub fn compute_theme(cfg: &MonitorConfig, wp_mgr: &mut WallpaperManager) -> ThemePalette {
        let base = crate::themes::get_base_theme(&cfg.theme);
        let wp_tint = if cfg.wallpaper_source != "none" && cfg.wallpaper_tint_cards {
            wp_mgr.extract_accent(
                &cfg.wallpaper_source,
                &cfg.wallpaper_preset,
                &cfg.wallpaper_path,
                base.is_light,
            )
        } else {
            String::new()
        };
        resolve_effective_theme(&cfg.theme, &cfg.accent_color, &wp_tint, &cfg.border_style)
    }

    pub fn recompute_theme(&mut self) {
        let cfg = self.active_config().clone();
        self.theme = Self::compute_theme(&cfg, &mut self.wallpaper_mgr);
        if !self.expanded {
            self.wallpaper_mgr.release_pixel_buffers();
        }
    }
}
