#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

// src/bin/*.rs 都会被 Cargo 当成独立 bin，托盘模块只能放在子目录里。
#[path = "desktop/tray.rs"]
mod tray;

#[path = "desktop/instance.rs"]
mod instance;

#[path = "desktop/order.rs"]
mod order;
use coding_quota::model::{ProviderId, ProviderReport, QuotaWindow, Snapshot};
use coding_quota::render::{
    ago_cn, compact_until_cn, credit_balance_cn, label_cn, resets_line_cn, title_cn, usage_blocks,
    usage_lines_cn,
};
use coding_quota::usage;
use coding_quota::{alerts, cache, credentials, fetch};
use eframe::egui;
#[cfg(windows)]
use raw_window_handle::{HasWindowHandle, RawWindowHandle};
use std::sync::mpsc;
use std::time::Duration;

const QUOTA_VALUE_WIDTH: f32 = 86.0;
/// 额度标签行（左侧标签 + 右侧重置时间）统一字号，与「剩余 xx%」一致。
/// 注意不能用 `.small().monospace()`：两者都是设置 text_style，后者会覆盖前者。
const LABEL_ROW_SIZE: f32 = 11.0;
/// 窗口宽度跟随内容（与高度自适应同一思路）。下限沿用原本写死的 340：内容装得下时
/// 保持原有宽度不变，只有内容变宽才跟着长；上限兜底，避免极端内容把挂件撑爆。
const MIN_WINDOW_WIDTH: f32 = 340.0;
const MAX_WINDOW_WIDTH: f32 = 560.0;
/// 额度条至少要留这么宽，避免窗口被压窄时进度条退化成一小截。
const MIN_BAR_WIDTH: f32 = 120.0;

enum Cmd {
    Refresh,
    /// 设置变了（如刷新频率），打断等待重读配置，本身不触发抓取。
    Wake,
}

fn main() -> eframe::Result<()> {
    // 重复启动会多出一个托盘图标和一路 worker（还会重复拉起 Devin CLI），
    // 已经有一个在跑就提示完退出，不去动先起来那个的窗口和托盘。
    if !instance::acquire() {
        return Ok(());
    }
    // exe 被挪过位置时，注册表里的自启路径还指着旧位置，会在开机时静默失败。
    tray::heal_autostart_path();

    let mut viewport = egui::ViewportBuilder::default()
        .with_decorations(false)
        .with_transparent(true)
        .with_taskbar(false)
        .with_resizable(true)
        .with_inner_size([340.0, 740.0])
        .with_min_inner_size([MIN_WINDOW_WIDTH, 140.0])
        .with_window_level(egui::WindowLevel::AlwaysOnBottom);
    // 恢复上次关闭时的窗口位置
    if let Some((x, y)) = load_window_pos() {
        viewport = viewport.with_position([x, y]);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    eframe::run_native(
        "编程额度",
        options,
        Box::new(|cc| {
            load_chinese_font(&cc.egui_ctx);
            let mut visuals = egui::Visuals::light();
            visuals.panel_fill = egui::Color32::TRANSPARENT;
            visuals.window_fill = egui::Color32::TRANSPARENT;
            visuals.extreme_bg_color = egui::Color32::TRANSPARENT;
            visuals.faint_bg_color = egui::Color32::TRANSPARENT;
            visuals.code_bg_color = egui::Color32::TRANSPARENT;
            visuals.widgets.noninteractive.bg_fill = egui::Color32::TRANSPARENT;
            visuals.widgets.inactive.bg_fill = egui::Color32::from_white_alpha(18);
            visuals.widgets.hovered.bg_fill = egui::Color32::from_white_alpha(36);
            visuals.widgets.active.bg_fill = egui::Color32::from_white_alpha(48);
            visuals.widgets.noninteractive.bg_stroke = egui::Stroke::NONE;
            visuals.widgets.inactive.bg_stroke = egui::Stroke::NONE;
            visuals.override_text_color = Some(egui::Color32::from_rgb(242, 242, 242));
            let radius = egui::CornerRadius::same(6);
            visuals.widgets.noninteractive.corner_radius = radius;
            visuals.widgets.inactive.corner_radius = radius;
            visuals.widgets.hovered.corner_radius = radius;
            visuals.widgets.active.corner_radius = radius;
            visuals.widgets.open.corner_radius = radius;
            cc.egui_ctx.set_visuals(visuals);
            configure_scrollbars(&cc.egui_ctx);
            Ok(Box::new(DesktopApp::new(cc.egui_ctx.clone())))
        }),
    )
}

fn configure_scrollbars(ctx: &egui::Context) {
    // 浮动滚动条悬停、拖动时也保持细窄，不挤占卡片内容。
    ctx.all_styles_mut(|style| {
        style.spacing.scroll.bar_width = 4.0;
        style.spacing.scroll.floating_width = 2.0;
        // 沿用挂件控件的浅灰底色，让细滑块在透明背景上仍清楚可见。
        style.spacing.scroll.foreground_color = false;
    });
}

/// egui 自带字体不含中文，从系统目录加载微软雅黑（失败则尝试等线、黑体）。
fn load_chinese_font(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    for path in [
        r"C:\Windows\Fonts\msyh.ttc",
        r"C:\Windows\Fonts\Deng.ttf",
        r"C:\Windows\Fonts\simhei.ttf",
    ] {
        if let Ok(bytes) = std::fs::read(path) {
            fonts
                .font_data
                .insert("zh".into(), egui::FontData::from_owned(bytes).into());
            fonts
                .families
                .entry(egui::FontFamily::Proportional)
                .or_default()
                .insert(0, "zh".into());
            fonts
                .families
                .entry(egui::FontFamily::Monospace)
                .or_default()
                .insert(0, "zh".into());
            ctx.set_fonts(fonts);
            return;
        }
    }
}

/// 窗口位置持久化：%APPDATA%\coding-quota\window_pos.txt，纯文本 "x y"。
fn pos_file_path() -> Option<std::path::PathBuf> {
    let appdata = std::env::var_os("APPDATA")?;
    Some(
        std::path::PathBuf::from(appdata)
            .join("coding-quota")
            .join("window_pos.txt"),
    )
}

fn load_window_pos() -> Option<(f32, f32)> {
    let text = std::fs::read_to_string(pos_file_path()?).ok()?;
    let mut parts = text.split_whitespace();
    let x: f32 = parts.next()?.parse().ok()?;
    let y: f32 = parts.next()?.parse().ok()?;
    // 粗略过滤明显非法的坐标（屏外保护由 update 里的相交检查兜底）
    if x.abs() > 10_000.0 || y.abs() > 10_000.0 {
        return None;
    }
    Some((x, y))
}

fn save_window_pos(x: i32, y: i32) {
    let Some(path) = pos_file_path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, format!("{x} {y}"));
}

/// Windows 窗口特效：真透明 + 浅白染色 + DWM 圆角。
/// 不再叠加 SetWindowRgn：GDI 区域和 DWM 圆角叠在一起会在边缘留下白边。
#[cfg(windows)]
mod win32 {
    use core::ffi::c_void;

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    pub struct Rect {
        pub left: i32,
        pub top: i32,
        pub right: i32,
        pub bottom: i32,
    }

    #[repr(C)]
    #[derive(Default)]
    pub struct Point {
        pub x: i32,
        pub y: i32,
    }

    #[link(name = "user32")]
    extern "system" {
        fn GetSystemMetrics(index: i32) -> i32;
        fn LoadImageW(
            instance: *mut c_void,
            name: *const u16,
            kind: u32,
            width: i32,
            height: i32,
            flags: u32,
        ) -> *mut c_void;
        fn PostMessageW(hwnd: *mut c_void, message: u32, wparam: usize, lparam: isize) -> i32;
        pub fn GetWindowLongPtrW(hwnd: *mut c_void, index: i32) -> isize;
        pub fn SetWindowLongPtrW(hwnd: *mut c_void, index: i32, new_value: isize) -> isize;
        pub fn GetCursorPos(point: *mut Point) -> i32;
        pub fn GetWindowRect(hwnd: *mut c_void, rect: *mut Rect) -> i32;
        pub fn SetWindowPos(
            hwnd: *mut c_void,
            after: isize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetModuleHandleW(name: *const u16) -> *mut c_void;
    }

    #[link(name = "dwmapi")]
    extern "system" {
        pub fn DwmSetWindowAttribute(
            hwnd: *mut c_void,
            attr: u32,
            value: *const u32,
            size: u32,
        ) -> i32;
    }

    pub unsafe fn apply_noactivate(hwnd: *mut c_void) {
        const GWL_EXSTYLE: i32 = -20;
        const WS_EX_NOACTIVATE: isize = 0x0800_0000;
        let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        if style & WS_EX_NOACTIVATE == 0 {
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, style | WS_EX_NOACTIVATE);
        }
    }

    pub unsafe fn apply_glass(hwnd: *mut c_void) {
        const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
        const DWMWCP_ROUND: u32 = 2;
        let corner = DWMWCP_ROUND;
        DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &corner, 4);
    }

    /// 使用 exe 自身的大小图标资源，避免窗口沿用 eframe 的默认“e”图标。
    /// 排入消息队列，在首帧的框架图标初始化之后应用；只执行一次，不逐帧覆盖。
    /// LR_SHARED 图标由系统管理，句柄在进程生命周期内有效。
    pub unsafe fn apply_app_icon(hwnd: *mut c_void) {
        const WM_SETICON: u32 = 0x0080;
        const IMAGE_ICON: u32 = 1;
        const LR_SHARED: u32 = 0x8000;
        let instance = GetModuleHandleW(std::ptr::null());
        for (kind, width_metric, height_metric) in [(0, 49, 50), (1, 11, 12)] {
            let icon = LoadImageW(
                instance,
                std::ptr::without_provenance::<u16>(1),
                IMAGE_ICON,
                GetSystemMetrics(width_metric),
                GetSystemMetrics(height_metric),
                LR_SHARED,
            );
            if !icon.is_null() {
                PostMessageW(hwnd, WM_SETICON, kind, icon as isize);
            }
        }
    }
}

#[cfg(windows)]
fn apply_window_chrome(frame: &eframe::Frame, glass_applied: &mut bool) {
    let Ok(handle) = frame.window_handle() else {
        return;
    };
    let RawWindowHandle::Win32(win) = handle.as_raw() else {
        return;
    };
    let hwnd = win.hwnd.get() as *mut core::ffi::c_void;
    unsafe {
        win32::apply_noactivate(hwnd);
        if !*glass_applied {
            win32::apply_glass(hwnd);
            win32::apply_app_icon(hwnd);
            *glass_applied = true;
        }
    }
}

#[cfg(not(windows))]
fn apply_window_chrome(_frame: &eframe::Frame, _glass_applied: &mut bool) {}

#[cfg(windows)]
fn hwnd_of(frame: &eframe::Frame) -> Option<*mut core::ffi::c_void> {
    let handle = frame.window_handle().ok()?;
    let RawWindowHandle::Win32(win) = handle.as_raw() else {
        return None;
    };
    Some(win.hwnd.get() as *mut core::ffi::c_void)
}

#[cfg(windows)]
fn drag_offset_begin(frame: &eframe::Frame) -> Option<(i32, i32)> {
    let hwnd = hwnd_of(frame)?;
    unsafe {
        let mut cursor = win32::Point::default();
        let mut rect = win32::Rect::default();
        if win32::GetCursorPos(&mut cursor) == 0 || win32::GetWindowRect(hwnd, &mut rect) == 0 {
            return None;
        }
        Some((cursor.x - rect.left, cursor.y - rect.top))
    }
}

#[cfg(windows)]
fn drag_window_to_cursor(frame: &eframe::Frame, offset: (i32, i32)) {
    let Some(hwnd) = hwnd_of(frame) else {
        return;
    };
    unsafe {
        let mut cursor = win32::Point::default();
        if win32::GetCursorPos(&mut cursor) == 0 {
            return;
        }
        const SWP_NOSIZE: u32 = 0x0001;
        const SWP_NOZORDER: u32 = 0x0004;
        const SWP_NOACTIVATE: u32 = 0x0010;
        win32::SetWindowPos(
            hwnd,
            0,
            cursor.x - offset.0,
            cursor.y - offset.1,
            0,
            0,
            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
        );
    }
}

enum IconKind {
    Refresh,
    Close,
}

fn icon_button(ui: &mut egui::Ui, kind: IconKind, tip: &str, spin: f32) -> egui::Response {
    let size = egui::vec2(22.0, 22.0);
    let (rect, response) = ui.allocate_exact_size(size, egui::Sense::click());
    let painter = ui.painter();
    if response.is_pointer_button_down_on() {
        painter.circle_filled(rect.center(), 10.0, egui::Color32::from_white_alpha(30));
    } else if response.hovered() {
        painter.circle_filled(rect.center(), 10.0, egui::Color32::from_white_alpha(18));
    }
    let color = egui::Color32::from_rgba_unmultiplied(242, 242, 242, 230);
    let stroke = egui::Stroke::new(1.5_f32, color);
    let c = rect.center();
    match kind {
        IconKind::Close => {
            let r = 4.4;
            painter.line_segment([c + egui::vec2(-r, -r), c + egui::vec2(r, r)], stroke);
            painter.line_segment([c + egui::vec2(r, -r), c + egui::vec2(-r, r)], stroke);
        }
        IconKind::Refresh => {
            let r = 5.0;
            let start = -std::f32::consts::FRAC_PI_2 + 0.45 + spin;
            let sweep = std::f32::consts::TAU * 0.78;
            let mut points = Vec::with_capacity(22);
            for i in 0..=20 {
                let a = start + sweep * (i as f32 / 20.0);
                points.push(c + egui::vec2(a.cos() * r, a.sin() * r));
            }
            painter.add(egui::Shape::line(points, stroke));
            let end = start + sweep;
            let tip_pos = c + egui::vec2(end.cos() * r, end.sin() * r);
            let tangent = egui::vec2(-end.sin(), end.cos());
            let normal = egui::vec2(end.cos(), end.sin());
            painter.line_segment([tip_pos - tangent * 4.0 + normal * 2.1, tip_pos], stroke);
            painter.line_segment([tip_pos - tangent * 4.0 - normal * 2.1, tip_pos], stroke);
        }
    }
    response.on_hover_text(tip)
}

/// 把逐条到达的报表拼成一份完整快照：挂件每收到一份就整份重画，先到的平台先显示，
/// 还没到的平台沿用上一轮的值。
fn merged(latest: &[ProviderReport]) -> Snapshot {
    Snapshot {
        fetched_at: latest
            .iter()
            .map(|report| report.fetched_at)
            .max()
            .unwrap_or_else(chrono::Utc::now),
        reports: latest.to_vec(),
    }
}

struct DesktopApp {
    snapshot: Option<Snapshot>,
    /// 逐平台增量到达的快照，附带「本轮是否已全部取完」；刷新图标据此停转。
    snap_rx: mpsc::Receiver<(Snapshot, bool)>,
    cmd_tx: mpsc::Sender<Cmd>,
    tray_rx: mpsc::Receiver<tray::TrayCommand>,
    hidden_providers: Vec<String>,
    was_focused: bool,
    glass_applied: bool,
    drag_offset: Option<(i32, i32)>,
    last_seen_pos: Option<(i32, i32)>,
    saved_pos: Option<(i32, i32)>,
    last_pos_save: std::time::Instant,
    pos_guard_done: bool,
    last_content_size: Option<(f32, f32)>,
    /// 正在刷新（点刷新按钮/托盘刷新后到新数据到达前），刷新图标自身旋转。
    refreshing: bool,
    /// 完整的平台排序，隐藏/未登录的平台仍保留位置。
    card_order: Vec<ProviderId>,
    dragging_card: Option<ProviderId>,
    order_save_error: Option<String>,
}

impl DesktopApp {
    fn new(ctx: egui::Context) -> Self {
        let (snap_tx, snap_rx) = mpsc::channel::<(Snapshot, bool)>();
        let (cmd_tx, cmd_rx) = mpsc::channel::<Cmd>();
        std::thread::spawn(move || {
            let rt = match tokio::runtime::Runtime::new() {
                Ok(rt) => rt,
                Err(_) => return,
            };
            // 上次进程被强杀可能留下临时凭据副本；放在后台线程扫，不挡首帧。
            let _ = credentials::sweep_stale_db_copies();
            // 常驻内存的上一轮数据：按平台增量回填/落盘，不必每条报表都重读缓存文件
            let mut cache = cache::Cache::load();
            // 告警状态用缓存播种：重启后已在低位的窗口不会回放历史告警，
            // 只有运行期间真实发生的跨越（跌破/耗尽/重置回满）才弹通知。
            let mut alerts = alerts::Tracker::new();
            alerts.seed(&cache.snapshot());
            // 已显示的平台保留到新一轮结果到达为止（隐藏、退避期间卡片不会忽隐忽现）
            let mut latest: Vec<ProviderReport> = Vec::new();
            let mut round_alerts: Vec<alerts::Alert> = Vec::new();
            let mut alive = true;
            loop {
                // 托盘里隐藏（退订）的平台：完全不取数，也不会失效凭据 401
                let skip = tray::hidden_provider_ids();
                // 隐藏期间不留旧卡片：重新勾选时等本轮真数据，而不是显示几天前的额度
                latest.retain(|report| !skip.contains(&report.provider));
                let mut publish = |mut report: ProviderReport| {
                    // 失败/退避：额度照常显示旧值并附上错误；成功则落盘
                    // 本机 OMP token 用量挂在 worker 线程上：阻塞扫描不碰 UI 循环。
                    usage::attach(&mut report);
                    cache.backfill(&mut report);
                    cache.save_report(&report);
                    round_alerts.extend(alerts.update(&report));
                    match latest
                        .iter_mut()
                        .find(|shown| shown.provider == report.provider)
                    {
                        Some(shown) => *shown = report,
                        None => latest.push(report),
                    }
                    latest.sort_by_key(|report| report.provider.ordinal());
                    alive = snap_tx.send((merged(&latest), false)).is_ok();
                };
                // Reload the database for every refresh. A transient UNC/SQLite
                // failure must not leave the widget permanently credential-less.
                match credentials::load() {
                    Ok(creds) => {
                        rt.block_on(fetch::fetch_all_streaming(
                            &creds,
                            None,
                            &skip,
                            &mut publish,
                        ));
                    }
                    Err(err) => {
                        let message = format!("凭据读取失败：{err}");
                        // Devin 取的是 CLI 横幅，不依赖凭据库：SQLite/UNC 瞬时抖动时
                        // 不该把它的好数据抹成一行「凭据读取失败」。
                        for provider in ProviderId::ALL
                            .iter()
                            .copied()
                            .filter(|provider| *provider != ProviderId::Devin)
                        {
                            publish(ProviderReport::err(provider, None, message.clone()));
                        }
                    }
                }
                if !alive {
                    rt.block_on(fetch::stop_background());
                    return;
                }
                // 本轮取完：全部平台都退避/隐藏时不会有增量回调，界面靠这条停转刷新图标
                if snap_tx.send((merged(&latest), true)).is_err() {
                    rt.block_on(fetch::stop_background());
                    return;
                }
                // 跨阈值告警合并成一条气泡（Shell_NotifyIcon 同图标连发只显示最后一条）
                if !round_alerts.is_empty() && tray::alerts_enabled() {
                    let body = round_alerts
                        .iter()
                        .map(|alert| alert.body_cn())
                        .collect::<Vec<_>>()
                        .join("\n");
                    tray::notify("编程额度", &body);
                }
                round_alerts.clear();
                // 每轮重读刷新间隔：托盘里改了「刷新频率」后由 Cmd::Wake 立刻生效
                match cmd_rx.recv_timeout(tray::load_interval()) {
                    Ok(Cmd::Refresh) | Ok(Cmd::Wake) | Err(mpsc::RecvTimeoutError::Timeout) => {
                        continue
                    }
                    Err(mpsc::RecvTimeoutError::Disconnected) => {
                        rt.block_on(fetch::stop_background());
                        return;
                    }
                }
            }
        });
        // 托盘菜单在独立线程里跑自己的消息循环，靠 request_repaint 唤醒界面
        let (tray_tx, tray_rx) = mpsc::channel::<tray::TrayCommand>();
        tray::spawn(tray_tx, move || ctx.request_repaint());
        Self {
            snapshot: None,
            snap_rx,
            cmd_tx,
            tray_rx,
            hidden_providers: tray::load_hidden(),
            was_focused: false,
            glass_applied: false,
            drag_offset: None,
            last_seen_pos: None,
            saved_pos: None,
            last_pos_save: std::time::Instant::now() - Duration::from_secs(1),
            pos_guard_done: false,
            last_content_size: None,
            refreshing: false,
            card_order: order::load(),
            dragging_card: None,
            order_save_error: None,
        }
    }
}

impl eframe::App for DesktopApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        // 关闭时把最后位置落盘，供下次启动恢复；托盘图标同步删除，避免残留
        tray::shutdown();
        if let Some((x, y)) = self.last_seen_pos {
            save_window_pos(x, y);
        }
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        // 逐平台增量到达：先到的平台先显示，最慢的一方（Devin 横幅最长 25s）不再拖住整屏
        while let Ok((mut snapshot, round_done)) = self.snap_rx.try_recv() {
            order::apply(&mut snapshot.reports, &self.card_order);
            self.snapshot = Some(snapshot);
            if round_done {
                self.refreshing = false;
            }
        }
        #[cfg(windows)]
        if let Some(hwnd) = hwnd_of(frame) {
            tray::set_widget_hwnd(hwnd as isize);
        }
        while let Ok(command) = self.tray_rx.try_recv() {
            match command {
                tray::TrayCommand::Refresh => {
                    let _ = self.cmd_tx.send(Cmd::Refresh);
                    self.refreshing = true;
                }
                tray::TrayCommand::ProvidersChanged => {
                    self.hidden_providers = tray::load_hidden();
                    self.last_content_size = None;
                }
                tray::TrayCommand::IntervalChanged => {
                    // 不打断进行中的抓取；本轮结束后按新间隔等待
                    let _ = self.cmd_tx.send(Cmd::Wake);
                }
                tray::TrayCommand::Quit => {
                    ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                }
            }
        }
        apply_window_chrome(frame, &mut self.glass_applied);
        if ctx.input(|input| input.viewport().minimized == Some(true)) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                egui::WindowLevel::AlwaysOnBottom,
            ));
        }
        // 记录窗口位置：拖动中限频落盘，关闭时由 on_exit 兜底
        if let Some(outer) = ctx.input(|input| {
            let v = input.viewport();
            (v.minimized != Some(true))
                .then_some(v.outer_rect)
                .flatten()
        }) {
            if !self.pos_guard_done {
                self.pos_guard_done = true;
                // 上次保存的位置可能因显示器变化落在屏外，拉回主屏左上角
                if let Some(monitor) = ctx.input(|input| input.viewport().monitor_size) {
                    let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, monitor);
                    if !screen.intersects(outer) {
                        ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(egui::pos2(
                            100.0, 100.0,
                        )));
                    }
                }
            }
            let pos = (outer.min.x.round() as i32, outer.min.y.round() as i32);
            self.last_seen_pos = Some(pos);
            if self.saved_pos != Some(pos) {
                if self.last_pos_save.elapsed() >= Duration::from_millis(500) {
                    save_window_pos(pos.0, pos.1);
                    self.saved_pos = Some(pos);
                    self.last_pos_save = std::time::Instant::now();
                } else {
                    ctx.request_repaint_after(Duration::from_millis(300));
                }
            }
        }
        let focused = ctx.input(|input| input.viewport().focused).unwrap_or(false);
        if focused && !self.was_focused {
            ctx.send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                egui::WindowLevel::AlwaysOnBottom,
            ));
        }
        self.was_focused = focused;
        // 刷新中（含首屏加载）：每帧重绘，刷新图标才能转起来
        let refreshing = self.refreshing || self.snapshot.is_none();
        if self.drag_offset.is_some() || self.dragging_card.is_some() || refreshing {
            ctx.request_repaint();
        } else {
            ctx.request_repaint_after(Duration::from_secs(30));
        }

        let mut card_drop = None;

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(egui::Color32::TRANSPARENT)
                    .inner_margin(egui::Margin::same(10)),
            )
            .show(ctx, |ui| {
                // 接近「我的文件夹」的高透明度，再叠一层中性灰，压低壁纸干扰。
                ui.painter().rect_filled(
                    ctx.screen_rect(),
                    0.0,
                    egui::Color32::from_black_alpha(72),
                );
                let mut over_icon = false;
                let title_bar = ui
                    .horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("编程额度")
                                .strong()
                                .color(egui::Color32::from_rgb(242, 242, 242)),
                        );
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 2.0;
                            let close = icon_button(ui, IconKind::Close, "关闭", 0.0);
                            if close.hovered() {
                                over_icon = true;
                            }
                            if close.clicked() {
                                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                            }
                            let spin = if refreshing {
                                ui.input(|input| input.time as f32) * std::f32::consts::TAU
                            } else {
                                0.0
                            };
                            let refresh = icon_button(
                                ui,
                                IconKind::Refresh,
                                if refreshing { "正在刷新" } else { "刷新" },
                                spin,
                            );
                            if refresh.hovered() {
                                over_icon = true;
                            }
                            if refresh.clicked() && !refreshing {
                                let _ = self.cmd_tx.send(Cmd::Refresh);
                                self.refreshing = true;
                            }
                            if let Some(snapshot) = &self.snapshot {
                                ui.add_space(4.0);
                                ui.label(
                                    egui::RichText::new(ago_cn(snapshot.fetched_at))
                                        .color(egui::Color32::from_rgb(218, 218, 218))
                                        .small(),
                                );
                            }
                        });
                    })
                    .response
                    .interact(egui::Sense::drag());
                if title_bar.drag_started() && !over_icon {
                    #[cfg(windows)]
                    {
                        self.drag_offset = drag_offset_begin(frame);
                    }
                    #[cfg(not(windows))]
                    ctx.send_viewport_cmd(egui::ViewportCommand::StartDrag);
                }
                #[cfg(windows)]
                {
                    if title_bar.dragged() {
                        if let Some(offset) = self.drag_offset {
                            drag_window_to_cursor(frame, offset);
                        }
                    } else {
                        self.drag_offset = None;
                    }
                }
                let sep_y = ui.cursor().top();
                ui.painter().hline(
                    ui.max_rect().x_range(),
                    sep_y,
                    egui::Stroke::new(1.0_f32, egui::Color32::from_white_alpha(44)),
                );
                ui.add_space(8.0);

                // 测量内容实际宽高，供窗口尺寸自适应
                let content_height: f32;
                let content_width: f32;
                match &self.snapshot {
                    None => {
                        let rect = ui
                            .label(
                                egui::RichText::new("加载中…")
                                    .color(egui::Color32::from_rgb(242, 242, 242)),
                            )
                            .rect;
                        content_height = rect.height();
                        content_width = rect.width();
                    }
                    Some(snapshot) => {
                        // 卡片区放在纵向 ScrollArea 里：窗口高度仍按内容自适应
                        //（target_h 超过 max_h 时被压到 max_h），短屏幕、卡片多时
                        // 内容超出视口可以滚动，最后一张卡不会被裁到够不着。
                        // 拖卡片用于排序；滚轮/滚动条与拖拽到边缘自动滚动仍可用。
                        let scroll = egui::ScrollArea::vertical()
                            .id_salt("provider-cards")
                            .drag_to_scroll(false)
                            .auto_shrink([false, false])
                            .show(ui, |ui| {
                                let (width, drop) = draw_card_list(
                                    ui,
                                    &snapshot.reports,
                                    &self.hidden_providers,
                                    &mut self.dragging_card,
                                );
                                (width, drop)
                            });
                        // 高度用 ScrollArea 量到的完整内容高度（不是被视口截短后的）。
                        content_height = scroll.content_size.y;
                        content_width = scroll.inner.0;
                        card_drop = scroll.inner.1;
                    }
                }
                // 只在内容尺寸变化时调整窗口，不覆盖用户手动拖拽的尺寸
                let max_h = ctx
                    .input(|input| input.viewport().monitor_size)
                    .map(|size| size.y - 60.0)
                    .unwrap_or(900.0)
                    .max(240.0);
                // 标题行 + 分隔间距 8 + 内容 + 上下边距 20 + 4 余量（像素取整）
                let target_h =
                    (title_bar.rect.height() + 8.0 + content_height + 24.0).clamp(140.0, max_h);
                // 内容宽度 + 面板左右各 10 的边距
                let target_w = (content_width + 20.0).clamp(MIN_WINDOW_WIDTH, MAX_WINDOW_WIDTH);
                if self.last_content_size != Some((content_width, content_height)) {
                    self.last_content_size = Some((content_width, content_height));
                    if let Some(inner) = ctx.input(|input| input.viewport().inner_rect) {
                        if (inner.height() - target_h).abs() > 2.0
                            || (inner.width() - target_w).abs() > 2.0
                        {
                            ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(egui::vec2(
                                target_w, target_h,
                            )));
                        }
                    }
                }
            });
        if let Some(drop) = card_drop {
            if order::move_relative(&mut self.card_order, drop.source, drop.target, drop.before) {
                self.order_save_error = order::save(&self.card_order)
                    .err()
                    .map(|err| err.to_string());
                if let Some(snapshot) = &mut self.snapshot {
                    order::apply(&mut snapshot.reports, &self.card_order);
                }
                ctx.request_repaint();
            }
        }
    }
}

/// 卡片标题行文案（目前是产品名 + 套餐名）。
/// 宽度测量与绘制必须走同一份拼接逻辑，否则量出来的宽度对不上实际内容。
fn report_title(report: &ProviderReport) -> String {
    let mut title = title_cn(&report.title).to_string();
    if let Some(plan) = &report.plan {
        title.push_str(" · ");
        title.push_str(plan);
    }
    title
}

/// 额度条右侧的剩余量文案。
fn remaining_text(report: &ProviderReport, window: &QuotaWindow) -> String {
    let remaining = (1.0 - window.used_fraction).clamp(0.0, 1.0) as f32;
    if report.provider == ProviderId::Kimi {
        format!("剩余 {:.0}%", remaining * 100.0)
    } else {
        match (window.used, window.limit) {
            (Some(used), Some(limit)) => format!("剩余 {:.0}/{limit:.0}", (limit - used).max(0.0)),
            _ => format!("剩余 {:.0}%", remaining * 100.0),
        }
    }
}

/// 将底层错误收敛为简短中文短语，剥离任何残留 JSON/多行堆栈，防止把挂件窗口撑宽。
fn short_error_cn(error: &str) -> String {
    match error {
        "no credential found" => "未找到凭据".into(),
        "invalid quota payload" => "额度响应格式无效".into(),
        "no endpoint responded" => "额度接口无响应".into(),
        other if other.starts_with("missing token") => "缺少访问令牌".into(),
        other
            if other.contains("401")
                || other.contains("expired")
                || other.contains("authentication_error")
                || other.contains("过期") =>
        {
            "登录令牌已过期".into()
        }
        other if other.contains("403") => "访问被拒绝".into(),
        other if other.contains("429") || other.contains("频繁") => "请求过于频繁".into(),
        other if other.contains("not US") || other.contains("egress") => "非美国出口已拦截".into(),
        other => {
            let head = other
                .split(['{', '\n', '\r'])
                .next()
                .unwrap_or(other)
                .trim();
            let trimmed = head.trim_end_matches([':', '：', ' ']);
            trimmed.chars().take(28).collect()
        }
    }
}

/// 失败提示文案。带回填数据时标明显示的是上一轮的数据（时间取旧报表的
/// fetched_at，「x分钟前」如实反映数据年龄）。
fn error_text(report: &ProviderReport) -> String {
    let Some(error) = &report.error else {
        return String::new();
    };
    let brief = short_error_cn(error);
    if !report.has_data() {
        brief
    } else {
        format!("{}数据 · {brief}", ago_cn(report.fetched_at))
    }
}

fn text_width(ui: &egui::Ui, text: &str, font_id: egui::FontId) -> f32 {
    ui.fonts(|fonts| fonts.layout_no_wrap(text.to_string(), font_id, egui::Color32::WHITE))
        .size()
        .x
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct CardDrop {
    source: ProviderId,
    target: ProviderId,
    before: bool,
}

/// 卡片列表：内容绘制与拖放排序共用同一矩形。只在松开鼠标后换序，
/// 避免高矮不同的卡片在拖动途中跳动；目标卡片整圈亮蓝框标示落点。
fn draw_card_list(
    ui: &mut egui::Ui,
    reports: &[ProviderReport],
    hidden: &[String],
    dragging: &mut Option<ProviderId>,
) -> (f32, Option<CardDrop>) {
    ui.style_mut().interaction.selectable_labels = false;
    if let Some(source) = *dragging {
        if !reports.iter().any(|report| {
            report.provider == source && !report.is_missing() && !tray::is_hidden(hidden, source)
        }) {
            *dragging = None;
        }
    }
    if ui.input(|input| input.key_pressed(egui::Key::Escape)) {
        *dragging = None;
    }
    let (pointer, down, released) = ui.input(|input| {
        (
            input.pointer.interact_pos(),
            input.pointer.primary_down(),
            input.pointer.primary_released(),
        )
    });
    let clip = ui.clip_rect();
    let pointer = pointer.filter(|position| clip.contains(*position));
    let mut shown = 0;
    let mut widest: f32 = 0.0;
    let mut target = None;
    let mut last_target = None;
    let mut over_source = false;
    for report in reports {
        if report.is_missing() || tray::is_hidden(hidden, report.provider) {
            continue;
        }
        // 先量宽度再绘制：内容超出可用宽度时 egui 会直接裁掉右侧。
        widest = widest.max(measure_report_width(ui, report));
        let rect = draw_report(ui, report);
        let hit = ui.interact(
            rect,
            egui::Id::new(("card-order", report.provider)),
            egui::Sense::click_and_drag(),
        );
        if hit.drag_started_by(egui::PointerButton::Primary) {
            *dragging = Some(report.provider);
        }
        if let Some(source) = *dragging {
            if source == report.provider {
                // 拖动的卡片本身：浅色描边提示正在拖动
                ui.painter().rect_stroke(
                    rect,
                    egui::CornerRadius::same(8),
                    egui::Stroke::new(1.5_f32, egui::Color32::from_white_alpha(90)),
                    egui::StrokeKind::Inside,
                );
                over_source |= pointer.is_some_and(|position| rect.contains(position));
            } else if let Some(position) = pointer {
                if target.is_none() && position.y <= rect.bottom() {
                    target = Some((report.provider, position.y < rect.center().y, rect));
                }
                last_target = Some((report.provider, false, rect));
            }
        } else {
            hit.on_hover_cursor(egui::CursorIcon::Grab);
        }
        ui.add_space(6.0);
        shown += 1;
    }
    if shown == 0 {
        ui.label(egui::RichText::new("无可显示平台").color(egui::Color32::from_rgb(218, 218, 218)));
    }
    let target = if over_source {
        None
    } else {
        target.or(last_target)
    };
    if let Some(_source) = *dragging {
        ui.ctx().set_cursor_icon(egui::CursorIcon::Grabbing);
        if let Some((_provider, _before, rect)) = target {
            // 目标卡片整圈亮蓝框标示落点
            ui.painter().rect_stroke(
                rect,
                egui::CornerRadius::same(8),
                egui::Stroke::new(2.0_f32, egui::Color32::from_rgb(130, 205, 250)),
                egui::StrokeKind::Inside,
            );
        }
        if down {
            // 在视口边缘持续拖动时滚动，才能跨越屏幕外的卡片。
            if let Some(position) = pointer {
                let direction = if position.y < clip.top() + 28.0 {
                    1.0
                } else if position.y > clip.bottom() - 28.0 {
                    -1.0
                } else {
                    0.0
                };
                if direction != 0.0 {
                    let dt = ui.input(|input| input.stable_dt.min(0.05));
                    ui.scroll_with_delta_animation(
                        egui::vec2(0.0, direction * 300.0 * dt),
                        egui::style::ScrollAnimation::none(),
                    );
                    ui.ctx().request_repaint();
                }
            }
        } else {
            // 松开鼠标：落在目标卡片上（含其上下延伸区）就把换序请求交给 update()
            if released {
                if let Some((provider, before, _)) = target {
                    if let Some(source) = dragging.take() {
                        return (
                            widest,
                            Some(CardDrop {
                                source,
                                target: provider,
                                before,
                            }),
                        );
                    }
                }
            }
            *dragging = None;
        }
    }
    (widest, None)
}

/// 量出这张卡片完整显示所需的最小宽度（含卡片左右各 8 的内边距）。
/// 必须画之前量：内容超出可用宽度时 egui 会直接裁掉右侧，画完再量只能量到被裁后的尺寸。
fn measure_report_width(ui: &egui::Ui, report: &ProviderReport) -> f32 {
    let body = egui::TextStyle::Body.resolve(ui.style());
    let small = egui::TextStyle::Small.resolve(ui.style());
    let label = egui::FontId::new(LABEL_ROW_SIZE, egui::FontFamily::Proportional);
    let label_mono = egui::FontId::new(LABEL_ROW_SIZE, egui::FontFamily::Monospace);
    let value = egui::FontId::new(11.0, egui::FontFamily::Proportional);
    let gap = ui.spacing().item_spacing.x;

    let mut width = text_width(ui, &report_title(report), body.clone());
    if let Some(identity) = &report.identity {
        width += gap + text_width(ui, identity, small.clone());
    }
    if report.windows.iter().all(|w| w.resets_left.is_none()) {
        if let Some(resets) = report.resets_left {
            width = width.max(text_width(ui, &resets_line_cn(resets, None), small.clone()));
        }
    }
    if report.windows.is_empty() {
        if let Some(credits) = &report.credit_balance {
            width = width.max(text_width(ui, &credit_balance_cn(credits), body));
        }
    }
    if report.error.is_some() {
        width = width.max(text_width(ui, &error_text(report), small.clone()));
    }
    for (idx, window) in report.windows.iter().enumerate() {
        let mut row = text_width(ui, &label_cn(&window.label), label.clone());
        if let Some(reset) = window.reset_at {
            row += gap + text_width(ui, &compact_until_cn(reset), label_mono.clone());
        }
        width = width.max(row);
        if let Some(resets) = window.resets_left {
            width = width.max(text_width(
                ui,
                &resets_line_cn(resets, window.resets_expire),
                small.clone(),
            ));
        }
        if idx == 0 {
            if let Some(credits) = &report.credit_balance {
                width = width.max(text_width(ui, &credit_balance_cn(credits), small.clone()));
            }
        }
        // 额度条至少 MIN_BAR_WIDTH；剩余文字和间距按实际宽度计入。
        width = width.max(
            MIN_BAR_WIDTH + gap + text_width(ui, &remaining_text(report, window), value.clone()),
        );
    }
    for text in usage_lines_cn(report) {
        width = width.max(text_width(ui, &text, small.clone()));
    }
    width + 16.0
}

fn draw_report(ui: &mut egui::Ui, report: &ProviderReport) -> egui::Rect {
    let title = report_title(report);
    let stale = report.error.is_some() && report.has_data();
    egui::Frame::new()
        .fill(egui::Color32::from_black_alpha(18))
        .corner_radius(egui::CornerRadius::same(8))
        .inner_margin(egui::Margin::same(8))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    egui::RichText::new(title)
                        .strong()
                        .color(egui::Color32::from_rgb(242, 242, 242)),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if let Some(identity) = &report.identity {
                        ui.label(
                            egui::RichText::new(identity)
                                .color(egui::Color32::from_rgb(218, 218, 218))
                                .small(),
                        );
                    }
                });
            });
            if report.windows.iter().all(|w| w.resets_left.is_none()) {
                if let Some(resets) = report.resets_left {
                    ui.label(
                        egui::RichText::new(resets_line_cn(resets, None))
                            .small()
                            .color(egui::Color32::from_rgb(160, 160, 160)),
                    );
                }
            }
            if report.windows.is_empty() {
                if let Some(credits) = &report.credit_balance {
                    ui.label(
                        egui::RichText::new(credit_balance_cn(credits)).color(if stale {
                            egui::Color32::from_rgb(178, 178, 178)
                        } else {
                            egui::Color32::from_rgb(242, 242, 242)
                        }),
                    );
                }
            }
            // 有回填额度或余额时，保留旧值并附上错误与数据年龄。
            if report.error.is_some() {
                let err_color = if stale {
                    egui::Color32::from_rgb(205, 175, 130)
                } else {
                    egui::Color32::from_rgb(215, 105, 95)
                };
                ui.label(
                    egui::RichText::new(error_text(report))
                        .color(err_color)
                        .small(),
                );
                if !stale {
                    return;
                }
            }
            let main = if stale {
                egui::Color32::from_rgb(196, 196, 196)
            } else {
                egui::Color32::from_rgb(242, 242, 242)
            };
            let dim = if stale {
                egui::Color32::from_rgb(178, 178, 178)
            } else {
                egui::Color32::from_rgb(218, 218, 218)
            };
            for (idx, window) in report.windows.iter().enumerate() {
                let remaining = (1.0 - window.used_fraction).clamp(0.0, 1.0) as f32;
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new(label_cn(&window.label))
                            .size(LABEL_ROW_SIZE)
                            .color(main),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if let Some(reset) = window.reset_at {
                            ui.label(
                                egui::RichText::new(compact_until_cn(reset))
                                    .size(LABEL_ROW_SIZE)
                                    .monospace()
                                    .color(dim),
                            );
                        }
                    });
                });
                let extra = remaining_text(report, window);
                let remaining_galley = ui.painter().layout_no_wrap(
                    extra,
                    egui::FontId::new(11.0, egui::FontFamily::Proportional),
                    main,
                );
                // 普通百分比保留原宽度，较长的次数文案额外留足文字宽度与间距。
                let value_width =
                    QUOTA_VALUE_WIDTH.max(remaining_galley.size().x + ui.spacing().item_spacing.x);
                ui.horizontal(|ui| {
                    let bar_width = (ui.available_width() - value_width).max(80.0);
                    let bar = egui::ProgressBar::new(remaining)
                        .desired_width(bar_width)
                        .desired_height(13.0)
                        .fill(if stale {
                            egui::Color32::from_rgb(150, 150, 150)
                        } else {
                            remaining_color(remaining)
                        });
                    ui.add(bar);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(remaining_galley);
                    });
                });
                if let Some(resets) = window.resets_left {
                    ui.label(
                        egui::RichText::new(resets_line_cn(resets, window.resets_expire))
                            .small()
                            .color(dim),
                    );
                }
                if idx == 0 {
                    if let Some(credits) = &report.credit_balance {
                        ui.label(
                            egui::RichText::new(credit_balance_cn(credits))
                                .small()
                                .color(dim),
                        );
                    }
                }
                ui.add_space(2.0);
            }
            let blocks = usage_blocks(report);
            if !blocks.is_empty() {
                ui.add_space(2.0);
                let text_color = if stale {
                    dim
                } else {
                    egui::Color32::from_rgb(242, 242, 242)
                };
                let dot_color = if stale {
                    dim
                } else {
                    egui::Color32::from_rgb(180, 180, 180)
                };
                for block in blocks {
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.label(
                            egui::RichText::new(format!("{}：", block.tag))
                                .small()
                                .color(text_color),
                        );
                        for (i, (period, val)) in block.items.iter().enumerate() {
                            if i > 0 {
                                ui.label(egui::RichText::new("  ·  ").small().color(dot_color));
                            }
                            ui.label(
                                egui::RichText::new(format!("{period} {val}"))
                                    .small()
                                    .color(text_color),
                            );
                        }
                    });
                }
            }
        })
        .response
        .rect
}

fn remaining_color(remaining: f32) -> egui::Color32 {
    if remaining <= 0.10 {
        egui::Color32::from_rgb(220, 70, 60)
    } else if remaining <= 0.30 {
        egui::Color32::from_rgb(220, 180, 60)
    } else {
        egui::Color32::from_rgb(90, 180, 90)
    }
}

#[cfg(test)]
mod card_drag_tests {
    use super::*;

    fn reports() -> Vec<ProviderReport> {
        [ProviderId::Codex, ProviderId::Glm, ProviderId::Kimi]
            .into_iter()
            .map(|provider| {
                let mut windows = vec![QuotaWindow::from_used_percent("5h", "Window", 25.0, None)];
                if provider == ProviderId::Glm {
                    windows.push(QuotaWindow::from_used_percent("7d", "Weekly", 50.0, None));
                }
                ProviderReport::ok(provider, provider.title(), None, None, windows)
            })
            .collect()
    }

    fn frame(
        ctx: &egui::Context,
        reports: &[ProviderReport],
        dragging: &mut Option<ProviderId>,
        events: Vec<egui::Event>,
    ) -> (Option<CardDrop>, egui::FullOutput) {
        let mut drop = None;
        let output = ctx.run(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(400.0, 600.0),
                )),
                events,
                ..Default::default()
            },
            |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    let (width, drop_result) = egui::ScrollArea::vertical()
                        .id_salt("provider-cards")
                        .drag_to_scroll(false)
                        .auto_shrink([false, false])
                        .show(ui, |ui| draw_card_list(ui, reports, &[], dragging))
                        .inner;
                    let _ = width;
                    drop = drop_result;
                });
            },
        );
        (drop, output)
    }

    fn rect(ctx: &egui::Context, provider: ProviderId) -> egui::Rect {
        ctx.read_response(egui::Id::new(("card-order", provider)))
            .unwrap()
            .rect
    }

    fn button(position: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos: position,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn card_drag_commits_on_release_and_supports_both_directions() {
        let ctx = egui::Context::default();
        let mut reports = reports();
        let mut dragging = None;
        frame(&ctx, &reports, &mut dragging, vec![]);
        let start = rect(&ctx, ProviderId::Codex).center();
        let glm_rect = rect(&ctx, ProviderId::Glm);
        let end = glm_rect.center() + egui::vec2(0.0, glm_rect.height() * 0.25);
        frame(
            &ctx,
            &reports,
            &mut dragging,
            vec![egui::Event::PointerMoved(start)],
        );
        frame(&ctx, &reports, &mut dragging, vec![button(start, true)]);
        let (held, motion_output) = frame(
            &ctx,
            &reports,
            &mut dragging,
            vec![egui::Event::PointerMoved(end)],
        );
        assert_eq!(dragging, Some(ProviderId::Codex));
        assert_eq!(held, None);
        // 原卡片不在拖动途中移位，指针静止时不能来回交换。
        assert_eq!(rect(&ctx, ProviderId::Glm), glm_rect);
        // 拖动中卡片：1.5px 白描边画在自己身上；目标卡片：2px 蓝亮框精确等于目标 rect。
        let codex_rect = rect(&ctx, ProviderId::Codex);
        let rect_shapes: Vec<_> = motion_output
            .shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(rect) => Some(rect),
                _ => None,
            })
            .collect();
        assert!(rect_shapes
            .iter()
            .any(|rect| { rect.stroke.width == 1.5 && rect.rect == codex_rect }));
        assert!(rect_shapes
            .iter()
            .any(|rect| { rect.stroke.width == 2.0 && rect.rect == glm_rect }));
        let (dropped, _) = frame(&ctx, &reports, &mut dragging, vec![button(end, false)]);
        assert_eq!(
            dropped,
            Some(CardDrop {
                source: ProviderId::Codex,
                target: ProviderId::Glm,
                before: false
            })
        );
        assert_eq!(dragging, None);
        let mut order = ProviderId::ALL.to_vec();
        let drop = dropped.unwrap();
        assert!(order::move_relative(
            &mut order,
            drop.source,
            drop.target,
            drop.before
        ));
        order::apply(&mut reports, &order);
        assert_eq!(reports[0].provider, ProviderId::Glm);
        assert_eq!(reports[1].provider, ProviderId::Codex);

        // 反向：Kimi 拖到 GLM 上半部，插到 GLM 前。
        frame(&ctx, &reports, &mut dragging, vec![]);
        frame(&ctx, &reports, &mut dragging, vec![]);
        let start = rect(&ctx, ProviderId::Kimi).center();
        let target = rect(&ctx, ProviderId::Glm);
        let end = target.center() - egui::vec2(0.0, target.height() * 0.25);
        frame(
            &ctx,
            &reports,
            &mut dragging,
            vec![egui::Event::PointerMoved(start)],
        );
        frame(&ctx, &reports, &mut dragging, vec![button(start, true)]);
        // egui 的交互矩形来自上一 pass；换序后先让新布局完成再取拖拽坐标。
        frame(
            &ctx,
            &reports,
            &mut dragging,
            vec![egui::Event::PointerMoved(end)],
        );
        let (dropped, _) = frame(&ctx, &reports, &mut dragging, vec![button(end, false)]);
        assert_eq!(
            dropped,
            Some(CardDrop {
                source: ProviderId::Kimi,
                target: ProviderId::Glm,
                before: true
            })
        );
    }

    #[test]
    fn release_outside_cards_or_removed_source_cancels_without_reordering() {
        let ctx = egui::Context::default();
        let mut reports = reports();
        let mut dragging = None;
        frame(&ctx, &reports, &mut dragging, vec![]);
        let start = rect(&ctx, ProviderId::Codex).center();
        frame(
            &ctx,
            &reports,
            &mut dragging,
            vec![egui::Event::PointerMoved(start), button(start, true)],
        );
        frame(
            &ctx,
            &reports,
            &mut dragging,
            vec![egui::Event::PointerMoved(start + egui::vec2(0.0, 10.0))],
        );
        assert_eq!(dragging, Some(ProviderId::Codex));
        let outside = egui::pos2(-10.0, -10.0);
        let (result, _) = frame(
            &ctx,
            &reports,
            &mut dragging,
            vec![egui::Event::PointerMoved(outside), button(outside, false)],
        );
        assert_eq!(result, None);
        assert_eq!(dragging, None);

        let start = rect(&ctx, ProviderId::Codex).center();
        frame(
            &ctx,
            &reports,
            &mut dragging,
            vec![egui::Event::PointerMoved(start), button(start, true)],
        );
        frame(
            &ctx,
            &reports,
            &mut dragging,
            vec![egui::Event::PointerMoved(start + egui::vec2(0.0, 10.0))],
        );
        reports[0] = ProviderReport::missing(ProviderId::Codex);
        let (result, _) = frame(&ctx, &reports, &mut dragging, vec![]);
        assert_eq!(result, None);
        assert_eq!(dragging, None);
    }

    #[test]
    fn dragging_at_viewport_edge_reaches_the_last_card() {
        let ctx = egui::Context::default();
        let reports: Vec<_> = ProviderId::ALL
            .iter()
            .copied()
            .map(|provider| {
                ProviderReport::ok(
                    provider,
                    provider.title(),
                    None,
                    None,
                    vec![
                        QuotaWindow::from_used_percent("5h", "Window", 25.0, None),
                        QuotaWindow::from_used_percent("7d", "Weekly", 50.0, None),
                    ],
                )
            })
            .collect();
        let mut dragging = None;
        frame(&ctx, &reports, &mut dragging, vec![]);
        let start = rect(&ctx, ProviderId::Codex).center();
        frame(
            &ctx,
            &reports,
            &mut dragging,
            vec![egui::Event::PointerMoved(start), button(start, true)],
        );
        let bottom_edge = egui::pos2(200.0, 586.0);
        frame(
            &ctx,
            &reports,
            &mut dragging,
            vec![egui::Event::PointerMoved(bottom_edge)],
        );
        for _ in 0..160 {
            frame(&ctx, &reports, &mut dragging, vec![]);
        }
        let last_provider = *ProviderId::ALL.last().unwrap();
        let last = rect(&ctx, last_provider);
        assert!(
            last.top() < 590.0 && last.bottom() <= 600.0,
            "last card must be reachable while holding the drag: {last:?}, dragging={dragging:?}"
        );
        let (drop, _) = frame(
            &ctx,
            &reports,
            &mut dragging,
            vec![button(bottom_edge, false)],
        );
        let drop = drop.unwrap();
        assert_eq!(drop.source, ProviderId::Codex);
        assert_eq!(drop.target, last_provider);
    }

    #[test]
    fn thin_scrollbar_keeps_dragging_without_reordering_cards() {
        let ctx = egui::Context::default();
        configure_scrollbars(&ctx);
        let reports: Vec<_> = ProviderId::ALL
            .iter()
            .copied()
            .map(|provider| {
                ProviderReport::ok(
                    provider,
                    provider.title(),
                    None,
                    None,
                    vec![
                        QuotaWindow::from_used_percent("5h", "Window", 25.0, None),
                        QuotaWindow::from_used_percent("7d", "Weekly", 50.0, None),
                    ],
                )
            })
            .collect();
        let handle_rect = |output: &egui::FullOutput| {
            output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::epaint::Shape::Rect(rect)
                        if rect.rect.left() > 350.0
                            && rect.rect.width() < 16.0
                            && rect.rect.height() > 30.0 =>
                    {
                        Some(rect.rect)
                    }
                    _ => None,
                })
                .min_by(|a, b| a.height().total_cmp(&b.height()))
                .expect("overflowing card list must paint a scrollbar handle")
        };
        let mut dragging = None;
        frame(&ctx, &reports, &mut dragging, vec![]);
        let (_, mut output) = frame(
            &ctx,
            &reports,
            &mut dragging,
            vec![egui::Event::PointerMoved(egui::pos2(200.0, 60.0))],
        );
        for _ in 0..16 {
            output = frame(&ctx, &reports, &mut dragging, vec![]).1;
        }
        let normal = handle_rect(&output);
        assert!((normal.width() - 2.0).abs() < 0.05);
        let start = normal.center();
        frame(
            &ctx,
            &reports,
            &mut dragging,
            vec![egui::Event::PointerMoved(start)],
        );
        for _ in 0..16 {
            output = frame(&ctx, &reports, &mut dragging, vec![]).1;
        }
        let hovered = handle_rect(&output);
        assert!((hovered.width() - 4.0).abs() < 0.05);
        let before_top = rect(&ctx, ProviderId::Codex).top();
        frame(&ctx, &reports, &mut dragging, vec![button(start, true)]);
        let end = start + egui::vec2(0.0, 80.0);
        frame(
            &ctx,
            &reports,
            &mut dragging,
            vec![egui::Event::PointerMoved(end)],
        );
        for _ in 0..16 {
            output = frame(&ctx, &reports, &mut dragging, vec![]).1;
        }
        let held = handle_rect(&output);
        let after_top = rect(&ctx, ProviderId::Codex).top();
        assert!((held.width() - 4.0).abs() < 0.05);
        assert!(
            after_top < before_top - 1.0,
            "dragging the handle must scroll"
        );
        assert_eq!(dragging, None, "handle drag must not start a card reorder");
        let (drop, _) = frame(&ctx, &reports, &mut dragging, vec![button(end, false)]);
        assert_eq!(drop, None, "handle release must not reorder cards");
        eprintln!(
            "rendered scrollbar widths: normal={}, hover={}, drag={}; first card top {} -> {}",
            normal.width(),
            hovered.width(),
            held.width(),
            before_top,
            after_top
        );
    }
}
