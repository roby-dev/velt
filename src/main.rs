#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use my_warp::acp::{Agent, Chat, DEFAULT_CONTEXT_LINES};
use my_warp::clipboard::{copy_text, has_only_image, image_thumbnail, paste_text};
use my_warp::complete::{
    complete_from_listing, completion_dir, is_completing_path, list_dir, longest_common_prefix,
    strip_verbatim_prefix, CompletionItem, CompletionKind, DirEntryName, PathCommandIndex,
};
use my_warp::config::{
    parse_hex_color, UserConfig, DEFAULT_FONT_SIZE, EDITOR_PRESETS, MAX_FONT_SIZE, MIN_FONT_SIZE,
    PRESET_ACCENTS, THEME_PRESETS,
};
use my_warp::disk_cache::{DiskCache, LOOKUP_WAIT};
use my_warp::git_diff::{load_file_diff, load_git_status, GitDiffResult, GitStatusResult};
use my_warp::history::HistoryStore;
use my_warp::input::InputBar;
use my_warp::notify::send_desktop_notification;
use my_warp::plugins::{collect_today_usage, AgentUsage};
use my_warp::ports::{kill_process, list_listening_ports, ListeningPort};
use my_warp::session::{Session, SessionManager};
use my_warp::shell::{default_shell, discover_shells, ShellKind, ShellProfile};
use my_warp::snippets::SnippetStore;
use my_warp::terminal::{
    detect_link_at_col, open_link_with_editor, open_url_in_browser, path_kind_on_disk,
    DetectedLink, LinkTarget, PathKind, TerminalGrid,
};
use my_warp::theme::{Theme, UserIdentity};
use my_warp::ui::{
    acp_caret_at, acp_selected_text, agent_pulse_on, build_app_icon_rgba, discover_system_mono_fonts, render_app,
    scroll_to_bottom_pill_rect, scrollbar_y_to_offset, terminal_scrollbar_rects, FontRenderer,
    HitTarget, ImagePreview, Layout, Rect, ResizeHandle, SettingsField, SystemFont, UiState,
    DIFF_FILE_ROW_HEIGHT, DIFF_LINE_HEIGHT, IMAGE_PREVIEW_MAX_H, IMAGE_PREVIEW_MAX_W,
};
use my_warp::updater::{
    check_latest_release, cleanup_old_binary, download_and_install_update, relaunch_exe,
    ReleaseInfo, UpdateStatus, CURRENT_VERSION, RELEASES_PAGE_URL,
};
use my_warp::workspace::{default_workspace_dir, requested_slot, WorkspaceStore};
use softbuffer::{Context, Surface};
use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{
    ElementState, KeyEvent, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, ModifiersState, NamedKey};
#[cfg(windows)]
use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
use winit::window::{CursorIcon, Icon, Window, WindowId};

const MAX_VISIBLE_SUGGESTIONS: usize = 8;

/// How long `Tab` waits for a folder that is still being read before giving up.
const TAB_LOOKUP_WAIT: Duration = Duration::from_millis(150);

const CACHED_LISTINGS: usize = 4;
const CACHED_PATH_KINDS: usize = 64;

/// Starts an ACP agent in `cwd` and wakes the event loop when it has news.
fn acp_launcher(
    proxy: EventLoopProxy<()>,
    cwd: std::path::PathBuf,
) -> impl FnOnce(&mut Chat, Agent) -> std::io::Result<()> {
    move |chat, agent| {
        chat.start(agent, &cwd, move || {
            let _ = proxy.send_event(());
        })
    }
}

struct App {
    proxy: EventLoopProxy<()>,
    window: Option<Rc<Window>>,
    _context: Option<Context<Rc<Window>>>,
    surface: Option<Surface<Rc<Window>, Rc<Window>>>,
    available_fonts: Vec<SystemFont>,
    font: FontRenderer,
    base_user: UserIdentity,
    user: UserIdentity,
    config: UserConfig,
    theme: Theme,
    shells: Vec<ShellProfile>,
    sessions: SessionManager,
    history: HistoryStore,
    snippets: SnippetStore,
    cmd_index: PathCommandIndex,
    /// Folder contents for completions, read off the UI thread.
    listings: DiskCache<Vec<DirEntryName>>,
    /// What the paths under the mouse point at, read off the UI thread.
    path_kinds: DiskCache<Option<PathKind>>,
    workspace: Option<WorkspaceStore>,
    /// A failed save was already reported, so its retries stay quiet until one works.
    save_error_shown: bool,
    agent_usage: AgentUsage,
    usage_rx: Option<Receiver<AgentUsage>>,
    ports_rx: Option<Receiver<Vec<ListeningPort>>>,
    diff_status_rx: Option<Receiver<(std::path::PathBuf, GitStatusResult)>>,
    diff_refresh_queued: bool,
    diff_file_rx: Option<Receiver<GitDiffResult>>,
    update_check_rx: Option<Receiver<Result<Option<ReleaseInfo>, String>>>,
    update_check_manual: bool,
    update_install_rx: Option<Receiver<Result<(String, std::path::PathBuf), String>>>,
    last_usage_refresh: Instant,
    ui: UiState,
    layout: Layout,
    scale_factor: f64,
    phys_width: u32,
    phys_height: u32,
    modifiers: ModifiersState,
    cursor_pos: (u32, u32),
    last_session_click: Option<(usize, Instant)>,
    last_term_click: Option<((usize, usize), Instant, u8)>,
    mouse_grab: Option<MouseGrab>,
    wheel_scroll: WheelScrollAccumulator,
    sync_output_since: Option<Instant>,
    window_focused: bool,
    /// Last drawn phase of the working-agent pulse.
    agent_pulse: bool,
}

#[derive(Default)]
struct WheelScrollAccumulator {
    accum_lines: f64,
}

impl WheelScrollAccumulator {
    fn push(
        &mut self,
        delta: MouseScrollDelta,
        phase: TouchPhase,
        scale_factor: f64,
        cell_h: u32,
    ) -> i32 {
        if matches!(phase, TouchPhase::Started) {
            self.accum_lines = 0.0;
        }
        let delta_lines = match delta {
            MouseScrollDelta::LineDelta(_, y) => (y as f64) * 3.0,
            MouseScrollDelta::PixelDelta(pos) => {
                let logical_y = pos.y / scale_factor.max(1.0);
                let row_px = cell_h.max(12) as f64;
                logical_y / row_px
            }
        };
        if delta_lines != 0.0
            && self.accum_lines != 0.0
            && delta_lines.signum() != self.accum_lines.signum()
        {
            self.accum_lines = 0.0;
        }
        self.accum_lines += delta_lines;
        const EPS: f64 = 1e-9;
        let whole = if self.accum_lines.abs() + EPS >= 1.0 {
            (self.accum_lines + self.accum_lines.signum() * EPS).trunc() as i32
        } else {
            0
        };
        self.accum_lines -= whole as f64;
        if self.accum_lines.abs() < EPS {
            self.accum_lines = 0.0;
        }
        if matches!(phase, TouchPhase::Ended | TouchPhase::Cancelled) {
            self.accum_lines = 0.0;
        }
        whole
    }
}

impl App {
    fn new(proxy: EventLoopProxy<()>, workspace_slot: Option<usize>) -> Result<Self, String> {
        cleanup_old_binary();
        let mut config = UserConfig::load_default();
        let available_fonts = discover_system_mono_fonts();
        let font = FontRenderer::load_with_config(
            config.font_name.as_deref(),
            config.font_size,
            &available_fonts,
        )?;
        let base_user = UserIdentity::detect();
        let user = base_user.with_accent_override(config.accent);
        let theme = Theme::for_user_with_config(&user, &config);
        let shells = discover_shells();
        let history = HistoryStore::load_default();
        let snippets = SnippetStore::load_default();
        let cmd_index = PathCommandIndex::scan_system_path();
        let layout = Layout::compute(1120, 720);
        let (cols, rows) = layout.terminal_grid_size(font.cell_w, font.cell_h);

        let wake_proxy = proxy.clone();
        let wakeup: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
            let _ = wake_proxy.send_event(());
        });
        let listings = DiskCache::new(CACHED_LISTINGS, list_dir, wakeup.clone());
        let path_kinds = DiskCache::new(CACHED_PATH_KINDS, path_kind_on_disk, wakeup.clone());
        let mut workspace = default_workspace_dir()
            .map(|dir| WorkspaceStore::open(dir, workspace_slot, wakeup.clone()));

        let mut sessions =
            SessionManager::new(cols, rows, theme.fg_primary, theme.bg_terminal, Some(wakeup));

        let recent_history = history.recent_commands(200);
        let restored = workspace
            .as_mut()
            .and_then(WorkspaceStore::take_restored)
            .map(|snap| sessions.restore_snapshot(&snap, &shells, &recent_history))
            .unwrap_or(0);

        if restored == 0 {
            let initial_shell = default_shell(&shells);
            if sessions.spawn_session(initial_shell).is_ok() {
                if let Some(sess) = sessions.active_mut() {
                    sess.input.seed_history(recent_history);
                }
            }
        }

        let mut ui = UiState::new(&config, user.accent);
        if let Some(e) = config.take_unreadable() {
            ui.toast = Some(format!(
                "Could not read your settings: {e}. Using the defaults until the next launch."
            ));
        }
        if let Some(e) = workspace.as_mut().and_then(WorkspaceStore::take_unreadable) {
            ui.toast = Some(format!(
                "Could not read your saved sessions: {e}. They are kept for the next launch."
            ));
        }

        let mut app = Self {
            proxy,
            window: None,
            _context: None,
            surface: None,
            available_fonts,
            font,
            base_user,
            user,
            config,
            theme,
            shells,
            sessions,
            history,
            snippets,
            cmd_index,
            listings,
            path_kinds,
            workspace,
            save_error_shown: false,
            agent_usage: AgentUsage::default(),
            usage_rx: None,
            ports_rx: None,
            diff_status_rx: None,
            diff_refresh_queued: false,
            diff_file_rx: None,
            update_check_rx: None,
            update_check_manual: false,
            update_install_rx: None,
            last_usage_refresh: Instant::now(),
            ui,
            layout,
            scale_factor: 1.0,
            phys_width: 1120,
            phys_height: 720,
            modifiers: ModifiersState::empty(),
            cursor_pos: (0, 0),
            last_session_click: None,
            last_term_click: None,
            mouse_grab: None,
            wheel_scroll: WheelScrollAccumulator::default(),
            sync_output_since: None,
            window_focused: true,
            agent_pulse: false,
        };
        app.refresh_plugins_async();
        app.check_updates_async(false);
        Ok(app)
    }

    fn enabled_plugin_count(&self) -> usize {
        (self.config.plugin_agy as usize)
            + (self.config.plugin_claude as usize)
            + (self.config.plugin_codex as usize)
    }

    fn refresh_plugins_async(&mut self) {
        let (a, c, x) = (
            self.config.plugin_agy,
            self.config.plugin_claude,
            self.config.plugin_codex,
        );
        self.last_usage_refresh = Instant::now();
        if !a && !c && !x {
            self.agent_usage = AgentUsage::default();
            self.usage_rx = None;
            return;
        }
        let (tx, rx) = mpsc::channel();
        let wake = self.proxy.clone();
        self.usage_rx = Some(rx);
        if thread::Builder::new()
            .name("plugin-usage".into())
            .spawn(move || {
                let usage = collect_today_usage(a, c, x);
                let _ = tx.send(usage);
                let _ = wake.send_event(());
            })
            .is_err()
        {
            self.usage_rx = None;
        }
    }

    fn poll_plugin_usage(&mut self) -> bool {
        if let Some(ref rx) = self.usage_rx {
            match rx.try_recv() {
                Ok(usage) => {
                    self.agent_usage = usage;
                    self.usage_rx = None;
                    return true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.usage_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if self.enabled_plugin_count() > 0
            && self.usage_rx.is_none()
            && self.last_usage_refresh.elapsed() >= Duration::from_secs(30)
        {
            self.refresh_plugins_async();
        }
        false
    }

    fn refresh_ports_async(&mut self) {
        self.ui.ports.loading = true;
        let (tx, rx) = mpsc::channel();
        let wake = self.proxy.clone();
        self.ports_rx = Some(rx);
        if thread::Builder::new()
            .name("ports-scan".into())
            .spawn(move || {
                let list = list_listening_ports();
                let _ = tx.send(list);
                let _ = wake.send_event(());
            })
            .is_err()
        {
            self.ports_rx = None;
            self.ui.ports.loading = false;
        }
    }

    fn poll_ports(&mut self) -> bool {
        if let Some(ref rx) = self.ports_rx {
            match rx.try_recv() {
                Ok(list) => {
                    self.ui.ports.ports = list;
                    self.ui.ports.loading = false;
                    self.ports_rx = None;
                    return true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.ui.ports.loading = false;
                    self.ports_rx = None;
                    return true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        false
    }

    fn check_updates_async(&mut self, manual: bool) {
        if self.update_install_rx.is_some() {
            return;
        }
        if self.update_check_rx.is_some() {
            if manual {
                self.update_check_manual = true;
                self.ui.update_status = UpdateStatus::Checking;
            }
            return;
        }
        self.update_check_manual = manual;
        if manual {
            self.ui.update_status = UpdateStatus::Checking;
        }
        let (tx, rx) = mpsc::channel();
        let wake = self.proxy.clone();
        match thread::Builder::new()
            .name("update-check".into())
            .spawn(move || {
                let res = check_latest_release();
                let _ = tx.send(res);
                let _ = wake.send_event(());
            }) {
            Ok(_) => self.update_check_rx = Some(rx),
            Err(e) => {
                if manual {
                    self.ui.update_status = UpdateStatus::Error {
                        message: format!("failed to start update check: {e}"),
                        from_install: false,
                    };
                    self.ui.toast = Some(format!("Update check failed: {e}"));
                } else {
                    self.ui.update_status = UpdateStatus::Idle;
                }
            }
        }
    }

    fn install_update_async(&mut self, info: ReleaseInfo) {
        if self.update_install_rx.is_some() {
            return;
        }
        self.ui.update_status = UpdateStatus::Downloading(info.version.clone());
        self.ui.toast = Some(format!("Downloading Velt v{}...", info.version));
        let (tx, rx) = mpsc::channel();
        let wake = self.proxy.clone();
        match thread::Builder::new()
            .name("update-install".into())
            .spawn(move || {
                let res = download_and_install_update(&info);
                let _ = tx.send(res);
                let _ = wake.send_event(());
            }) {
            Ok(_) => self.update_install_rx = Some(rx),
            Err(e) => {
                self.ui.update_status = UpdateStatus::Error {
                    message: format!("failed to start updater: {e}"),
                    from_install: true,
                };
                self.ui.toast = Some(format!(
                    "Auto-update failed ({e}). Click to open Releases."
                ));
            }
        }
    }

    fn handle_update_click(&mut self) {
        match self.ui.update_status.clone() {
            UpdateStatus::Available(info) => {
                self.install_update_async(info);
            }
            UpdateStatus::ReadyToRestart { version, exe_path } => {
                if let Err(e) = self.save_workspace_now() {
                    self.ui.toast = Some(format!("Restart cancelled, sessions not saved: {e}"));
                    return;
                }
                let relaunched = match self.workspace.as_mut() {
                    Some(store) => store.hand_over(|args| relaunch_exe(&exe_path, args)),
                    None => relaunch_exe(&exe_path, &[]),
                };
                if relaunched.is_ok() {
                    self.sessions.close_all();
                    std::process::exit(0);
                } else {
                    self.ui.toast = Some(format!(
                        "Updated to v{version} — please close and reopen Velt."
                    ));
                }
            }
            UpdateStatus::Checking | UpdateStatus::Downloading(_) => {}
            UpdateStatus::Error { from_install, .. } => {
                if from_install {
                    open_url_in_browser(RELEASES_PAGE_URL);
                    self.ui.update_status = UpdateStatus::Idle;
                } else {
                    self.check_updates_async(true);
                }
            }
            UpdateStatus::Idle | UpdateStatus::UpToDate => {
                self.check_updates_async(true);
            }
        }
    }

    fn poll_updates(&mut self) -> bool {
        let mut changed = false;
        if let Some(ref rx) = self.update_check_rx {
            match rx.try_recv() {
                Ok(res) => {
                    let manual = self.update_check_manual;
                    self.update_check_rx = None;
                    self.update_check_manual = false;
                    changed = true;
                    match res {
                        Ok(Some(info)) => {
                            let ver = info.version.clone();
                            self.ui.update_status = UpdateStatus::Available(info);
                            if manual {
                                self.ui.toast = Some(format!("New version v{ver} available!"));
                            }
                        }
                        Ok(None) => {
                            self.ui.update_status = UpdateStatus::UpToDate;
                            if manual {
                                self.ui.toast =
                                    Some(format!("You are up to date (v{CURRENT_VERSION})!"));
                            }
                        }
                        Err(e) => {
                            if manual {
                                self.ui.update_status = UpdateStatus::Error {
                                    message: e.clone(),
                                    from_install: false,
                                };
                                self.ui.toast = Some(format!("Update check failed: {e}"));
                            } else {
                                self.ui.update_status = UpdateStatus::Idle;
                            }
                        }
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    let manual = self.update_check_manual;
                    self.update_check_rx = None;
                    self.update_check_manual = false;
                    changed = true;
                    if manual {
                        self.ui.update_status = UpdateStatus::Error {
                            message: "update check interrupted".to_string(),
                            from_install: false,
                        };
                        self.ui.toast = Some("Update check failed: interrupted".to_string());
                    } else {
                        self.ui.update_status = UpdateStatus::Idle;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if let Some(ref rx) = self.update_install_rx {
            match rx.try_recv() {
                Ok(res) => {
                    self.update_install_rx = None;
                    changed = true;
                    match res {
                        Ok((ver, exe_path)) => {
                            self.ui.update_status = UpdateStatus::ReadyToRestart {
                                version: ver.clone(),
                                exe_path,
                            };
                            self.ui.toast = Some(format!(
                                "Updated to v{ver}! Click 'Restart v{ver}' to apply."
                            ));
                        }
                        Err(e) => {
                            self.ui.update_status = UpdateStatus::Error {
                                message: e.clone(),
                                from_install: true,
                            };
                            self.ui.toast = Some(format!(
                                "Auto-update failed ({e}). Click to open Releases."
                            ));
                        }
                    }
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.update_install_rx = None;
                    changed = true;
                    self.ui.update_status = UpdateStatus::Error {
                        message: "update worker exited unexpectedly".to_string(),
                        from_install: true,
                    };
                    self.ui.toast =
                        Some("Auto-update failed. Click to open Releases.".to_string());
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        changed
    }

    fn handle_dropped_file(&mut self, raw_path: std::path::PathBuf) {
        let path = strip_verbatim_prefix(raw_path);
        let raw_str = path.to_string_lossy().to_string();
        let formatted = if raw_str.contains(' ') {
            format!("\"{raw_str}\"")
        } else {
            raw_str
        };
        if let Some(sess) = self.sessions.active_mut() {
            if sess.effective_passthrough() {
                sess.write_bytes(formatted.as_bytes());
            } else if sess.input.text().trim().is_empty() && path.is_dir() {
                sess.input.set_text(format!("cd {formatted}"));
                self.ui.toast = Some("Dropped folder — press Enter to cd!".to_string());
            } else {
                sess.input.insert_str(&format!("{formatted} "));
                self.ui.toast = Some("Inserted dropped path!".to_string());
            }
            self.ui.suggestion_selected = 0;
            self.ui.suggestion_navigated = false;
        }
        self.request_redraw();
    }

    /// Asks the agent in the active session to attach the clipboard image. Agents read the
    /// OS clipboard themselves, so only the key and Velt's own preview are needed.
    fn paste_image(&mut self) {
        let Some(sess) = self.sessions.active_mut() else {
            return;
        };
        if sess.effective_passthrough() {
            let session_id = sess.id;
            let to_px = |v: u32| (v as f64 * self.scale_factor).round() as u32;
            self.ui.image_preview =
                image_thumbnail(to_px(IMAGE_PREVIEW_MAX_W), to_px(IMAGE_PREVIEW_MAX_H)).map(
                    |thumbnail| ImagePreview {
                        session_id,
                        thumbnail,
                    },
                );
            // Sent last: Windows lets one process open the clipboard at a time, so reading the
            // thumbnail after the key could make the agent's own read fail.
            let windows_agent = cfg!(target_os = "windows") && sess.shell.kind != ShellKind::Wsl;
            let alt_v = windows_agent && image_paste_uses_alt_v(&sess.descendant_programs());
            let key = encode_image_paste_key(alt_v, sess.grid.kitty_keyboard_enabled());
            sess.write_bytes(&key);
        } else {
            self.ui.toast = Some("Images can only be pasted into a running agent".to_string());
        }
        self.request_redraw();
    }

    fn active_pane_rect(&self) -> Rect {
        if let Some((left_idx, right_idx)) = self.sessions.split_panes() {
            let (left_vp, right_vp) = self.layout.split_viewports();
            if self.sessions.active_index() == right_idx {
                return right_vp;
            }
            if self.sessions.active_index() == left_idx {
                return left_vp;
            }
        }
        self.layout.viewport
    }

    fn resize_sessions_for_current_layout(&mut self) {
        let vp = if self.sessions.is_split() {
            self.layout.split_viewports().0
        } else {
            self.layout.viewport
        };
        let (cols, rows) = Layout::viewport_grid_size(vp, self.font.cell_w, self.font.cell_h);
        self.sessions.resize_all(cols, rows);
    }

    /// Saves the workspace in the background, right after the current event.
    fn save_workspace_state(&mut self) {
        if let Some(store) = self.workspace.as_mut() {
            store.save_soon(Instant::now());
        }
    }

    /// Notes new session output, which the next autosave will write.
    fn mark_workspace_changed(&mut self) {
        if let Some(store) = self.workspace.as_mut() {
            store.changed(Instant::now());
        }
    }

    fn save_workspace_now(&mut self) -> std::io::Result<()> {
        self.sessions.poll_all();
        let snapshot = self.sessions.to_snapshot();
        match self.workspace.as_mut() {
            Some(store) => store.save_now(&snapshot),
            None => Ok(()),
        }
    }

    /// Closes Velt once its sessions are saved. If they cannot be, the first attempt keeps the
    /// window open to say so.
    fn close_window(&mut self, event_loop: &ActiveEventLoop) {
        self.sessions.poll_all();
        let snapshot = self.sessions.to_snapshot();
        let saved = match self.workspace.as_mut() {
            Some(store) => store.save_before_close(&snapshot),
            None => Ok(()),
        };
        match saved {
            Ok(()) => event_loop.exit(),
            Err(e) => {
                self.ui.toast = Some(format!(
                    "Sessions not saved: {e}. Close again to quit anyway."
                ));
                self.request_redraw();
            }
        }
    }

    /// Reports a background save that failed, once until one works again.
    fn poll_workspace_save(&mut self) -> bool {
        let Some(result) = self.workspace.as_mut().and_then(|s| s.poll(Instant::now())) else {
            return false;
        };
        match result {
            Ok(()) => {
                self.save_error_shown = false;
                false
            }
            Err(e) => {
                if std::mem::replace(&mut self.save_error_shown, true) {
                    return false;
                }
                self.ui.toast = Some(format!("Could not save your sessions: {e}"));
                true
            }
        }
    }

    /// Collects finished disk lookups and shows what they change on screen.
    fn poll_disk_lookups(&mut self) -> bool {
        let mut arrived = false;
        self.keep_selected_suggestion(|app| arrived = app.listings.poll());
        if self.path_kinds.poll() {
            self.update_hovered_link(self.ui.hovered);
            arrived = true;
        }
        arrived
    }

    /// Something may have changed files on disk: look them up again when next needed.
    fn invalidate_disk_lookups(&mut self) {
        self.listings.invalidate();
        self.path_kinds.invalidate();
    }

    fn is_acp_open(&self) -> bool {
        self.sessions.active().is_some_and(|s| s.acp.open)
    }

    fn compute_layout(&self, width: u32, height: u32) -> Layout {
        Layout::compute_with_sizes(
            width,
            height,
            self.ui.sidebar_visible,
            self.ui.sidebar_width,
            self.is_acp_open(),
            self.ui.acp_width,
            self.ui.diff.open,
            self.ui.diff.width,
        )
        .with_diff_button(self.ui.diff.button_label().as_deref())
    }

    fn recompute_layout(&mut self) {
        if !self.is_acp_open() {
            self.ui.acp_focused = false;
            self.ui.acp_dropdown_open = false;
            if self.ui.resizing == Some(ResizeHandle::AcpPanel) {
                self.ui.resizing = None;
            }
        }
        if !self.ui.diff.open && self.ui.resizing == Some(ResizeHandle::DiffPanel) {
            self.ui.resizing = None;
        }
        self.layout = self.compute_layout(self.layout.width, self.layout.height);
        self.resize_sessions_for_current_layout();
        self.sync_diff_cwd();
    }

    fn toggle_diff_panel(&mut self) {
        self.ui.picker_open = false;
        self.ui.settings.open = false;
        self.ui.palette.open = false;
        self.ui.history_modal.open = false;
        self.ui.ports.open = false;
        self.ui.search.open = false;
        self.ui.acp_dropdown_open = false;

        let opening = !self.ui.diff.open;
        if opening {
            if let Some(sess) = self.sessions.active_mut() {
                if sess.acp.open {
                    sess.acp.open = false;
                }
            }
            self.ui.acp_focused = false;
        }
        self.ui.diff.open = opening;
        self.recompute_layout();
        if opening {
            // The file list is already known from the header button: load its diff right away
            self.ui.diff.diff_lines.clear();
            self.load_selected_diff_async();
            self.refresh_diff_status_async();
        }
    }

    /// Reloads git status when the active folder changed, even with the panel closed,
    /// because the header button depends on it.
    fn sync_diff_cwd(&mut self) {
        let Some(cwd) = self.sessions.active().map(|s| s.cwd.clone()) else {
            return;
        };
        if self.ui.diff.last_cwd.as_ref() != Some(&cwd) {
            self.refresh_diff_status_async();
        }
    }

    fn refresh_diff_status_async(&mut self) {
        let Some(cwd) = self.sessions.active().map(|s| s.cwd.clone()) else {
            return;
        };
        self.ui.diff.last_cwd = Some(cwd.clone());
        if self.diff_status_rx.is_some() {
            // One `git status` at a time: run again once the current one returns
            self.diff_refresh_queued = true;
            return;
        }
        self.ui.diff.loading_status = true;
        self.ui.diff.error = None;
        let (tx, rx) = mpsc::channel();
        let wake = self.proxy.clone();
        self.diff_status_rx = Some(rx);
        if thread::Builder::new()
            .name("velt-git-status".into())
            .spawn(move || {
                let res = load_git_status(&cwd);
                let _ = tx.send((cwd, res));
                let _ = wake.send_event(());
            })
            .is_err()
        {
            self.diff_status_rx = None;
            self.ui.diff.loading_status = false;
        }
    }

    fn load_selected_diff_async(&mut self) {
        let Some(repo_root) = self.ui.diff.repo_root.clone() else {
            self.ui.diff.diff_lines.clear();
            self.ui.diff.additions = 0;
            self.ui.diff.deletions = 0;
            self.ui.diff.truncated = false;
            self.ui.diff.loading_diff = false;
            return;
        };
        let Some(file) = self
            .ui
            .diff
            .selected_index
            .and_then(|idx| self.ui.diff.files.get(idx))
            .cloned()
        else {
            self.ui.diff.diff_lines.clear();
            self.ui.diff.additions = 0;
            self.ui.diff.deletions = 0;
            self.ui.diff.truncated = false;
            self.ui.diff.loading_diff = false;
            return;
        };
        self.ui.diff.loading_diff = true;
        let (tx, rx) = mpsc::channel();
        let wake = self.proxy.clone();
        self.diff_file_rx = Some(rx);
        if thread::Builder::new()
            .name("velt-git-diff".into())
            .spawn(move || {
                let res = load_file_diff(&repo_root, &file);
                let _ = tx.send(res);
                let _ = wake.send_event(());
            })
            .is_err()
        {
            self.diff_file_rx = None;
            self.ui.diff.loading_diff = false;
        }
    }

    fn poll_diff(&mut self) -> bool {
        let mut changed = false;

        if let Some(ref rx) = self.diff_status_rx {
            match rx.try_recv() {
                Ok((cwd, status)) => {
                    self.diff_status_rx = None;
                    self.ui.diff.loading_status = false;
                    let rerun = std::mem::take(&mut self.diff_refresh_queued);
                    if self.ui.diff.last_cwd.as_ref() != Some(&cwd) {
                        // The active folder changed while this ran: drop the stale result
                        self.refresh_diff_status_async();
                        return true;
                    }
                    let same_repo = self.ui.diff.repo_root == status.repo_root;
                    let prev_path = self
                        .ui
                        .diff
                        .selected_index
                        .and_then(|i| self.ui.diff.files.get(i))
                        .map(|f| f.path.clone());
                    self.ui.diff.repo_root = status.repo_root;
                    self.ui.diff.branch = status.branch;
                    self.ui.diff.files = status.files;
                    self.ui.diff.error = status.error;
                    let visible_files = self.layout.diff_file_list_rect().map_or(0, |r| {
                        (r.h.saturating_sub(4) / DIFF_FILE_ROW_HEIGHT) as usize
                    });
                    self.ui.diff.file_list_scroll = if same_repo {
                        let max_scroll =
                            self.ui.diff.files.len().saturating_sub(visible_files.max(1));
                        self.ui.diff.file_list_scroll.min(max_scroll)
                    } else {
                        0
                    };

                    if self.ui.diff.files.is_empty() {
                        self.ui.diff.selected_index = None;
                        self.ui.diff.diff_scroll = 0;
                        self.ui.diff.diff_lines.clear();
                        self.ui.diff.additions = 0;
                        self.ui.diff.deletions = 0;
                        self.ui.diff.truncated = false;
                        self.ui.diff.loading_diff = false;
                    } else {
                        let new_idx = prev_path
                            .as_deref()
                            .and_then(|p| self.ui.diff.files.iter().position(|f| f.path == p))
                            .unwrap_or(0);
                        self.ui.diff.selected_index = Some(new_idx);
                        // Background refreshes keep the reader's place in the same file
                        let same_file = same_repo
                            && prev_path.as_deref()
                                == Some(self.ui.diff.files[new_idx].path.as_str());
                        if !same_file || !self.ui.diff.open {
                            self.ui.diff.diff_scroll = 0;
                            self.ui.diff.diff_lines.clear();
                        }
                        if self.ui.diff.open {
                            self.load_selected_diff_async();
                        }
                    }
                    self.layout = self.compute_layout(self.layout.width, self.layout.height);
                    if rerun {
                        self.refresh_diff_status_async();
                    }
                    changed = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.diff_status_rx = None;
                    self.ui.diff.loading_status = false;
                    if std::mem::take(&mut self.diff_refresh_queued) {
                        self.refresh_diff_status_async();
                    }
                    changed = true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        if let Some(ref rx) = self.diff_file_rx {
            match rx.try_recv() {
                Ok(res) => {
                    self.diff_file_rx = None;
                    self.ui.diff.loading_diff = false;
                    let matches_selected = self
                        .ui
                        .diff
                        .selected_index
                        .and_then(|i| self.ui.diff.files.get(i))
                        .is_some_and(|f| f.path == res.path);
                    if matches_selected {
                        self.ui.diff.diff_lines = res.lines;
                        // The diff may have shrunk while its scroll position was kept
                        let visible = self
                            .layout
                            .diff_content_rect()
                            .map_or(0, |r| (r.h / DIFF_LINE_HEIGHT) as usize);
                        let max_scroll =
                            self.ui.diff.diff_lines.len().saturating_sub(visible.max(1));
                        self.ui.diff.diff_scroll = self.ui.diff.diff_scroll.min(max_scroll);
                        self.ui.diff.additions = res.additions;
                        self.ui.diff.deletions = res.deletions;
                        self.ui.diff.truncated = res.truncated;
                        if let Some(err) = res.error {
                            self.ui.diff.error = Some(err);
                        }
                    }
                    changed = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.diff_file_rx = None;
                    self.ui.diff.loading_diff = false;
                    changed = true;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }

        changed
    }

    fn toggle_acp(&mut self) {
        self.ui.picker_open = false;
        self.ui.settings.open = false;
        self.ui.palette.open = false;
        self.ui.history_modal.open = false;
        self.ui.ports.open = false;
        self.ui.search.open = false;
        self.ui.acp_dropdown_open = false;
        let Some(sess) = self.sessions.active_mut() else {
            return;
        };
        if sess.acp.open {
            sess.acp.deactivate();
            self.ui.acp_focused = false;
        } else {
            self.ui.diff.open = false;
            sess.acp.open = true;
            let launch = acp_launcher(self.proxy.clone(), sess.cwd.clone());
            if let Err(err) = sess.acp.ensure_started(launch) {
                self.ui.toast = Some(format!("ACP launch failed: {err}"));
            }
            self.ui.acp_focused = true;
        }
        self.recompute_layout();
    }

    fn select_acp_agent(&mut self, idx: usize) {
        let Some(&agent) = Agent::ALL.get(idx) else {
            return;
        };
        self.ui.acp_dropdown_open = false;
        let Some(sess) = self.sessions.active_mut() else {
            return;
        };
        sess.acp.switch_agent(agent);
        if sess.acp.open {
            let launch = acp_launcher(self.proxy.clone(), sess.cwd.clone());
            if let Err(err) = sess.acp.ensure_started(launch) {
                self.ui.toast = Some(format!("ACP launch failed: {err}"));
            }
        }
    }

    fn submit_acp_prompt(&mut self) {
        let Some(sess) = self.sessions.active_mut() else {
            return;
        };
        let lines = if sess.acp.include_context {
            sess.grid.last_clean_lines(DEFAULT_CONTEXT_LINES)
        } else {
            Vec::new()
        };
        let cwd = sess.cwd.clone();
        let context = sess.acp.include_context.then_some((cwd.as_path(), lines.as_slice()));
        let launch = acp_launcher(self.proxy.clone(), cwd.clone());
        if let Err(err) = sess.acp.submit_routed(context, launch) {
            self.ui.toast = Some(err);
        }
    }

    fn poll_acp_sessions(&mut self) -> (bool, bool) {
        let active_idx = self.sessions.active_index();
        let mut any_changed = false;
        let mut any_more = false;
        let mut turn_finished = false;
        for (idx, sess) in self.sessions.sessions_mut().iter_mut().enumerate() {
            let was_pending = sess.acp.chat.is_prompt_pending();
            let (changed, more) = sess.acp.poll();
            turn_finished |= was_pending && !sess.acp.chat.is_prompt_pending();
            if changed && idx == active_idx {
                any_changed = true;
            }
            any_more |= more;
        }
        if turn_finished {
            // The agent may have edited files
            self.refresh_diff_status_async();
        }
        (any_changed, any_more)
    }

    fn handle_acp_key(&mut self, event: &KeyEvent) -> bool {
        if !self.is_acp_open() || (!self.ui.acp_focused && !self.ui.acp_dropdown_open) {
            return false;
        }
        let primary = self.primary_modifier();
        let shift = self.modifiers.shift_key();

        if matches!(event.logical_key, Key::Named(NamedKey::Escape)) {
            if self.ui.acp_dropdown_open {
                self.ui.acp_dropdown_open = false;
            } else {
                self.ui.acp_focused = false;
            }
            self.request_redraw();
            return true;
        }

        if primary {
            if let Key::Character(s) = &event.logical_key {
                if s.eq_ignore_ascii_case("a") {
                    if let Some(sess) = self.sessions.active_mut() {
                        sess.acp.input.select_all();
                        self.request_redraw();
                    }
                    return true;
                }
                if s.eq_ignore_ascii_case("c") {
                    if let Some(sess) = self.sessions.active() {
                        if let Some(sel) = sess.acp.input.selected_text() {
                            if copy_text(sel) {
                                self.ui.toast = Some("Copied ACP input selection!".to_string());
                            }
                        }
                    }
                    self.request_redraw();
                    return true;
                }
                if s.eq_ignore_ascii_case("v") {
                    if let Some(clip) = paste_text() {
                        if let Some(sess) = self.sessions.active_mut() {
                            let single_line =
                                clip.replace("\r\n", " ").replace(['\r', '\n'], " ");
                            sess.acp.input.insert_str(&single_line);
                        }
                    }
                    self.request_redraw();
                    return true;
                }
                if s.eq_ignore_ascii_case("u") {
                    if let Some(sess) = self.sessions.active_mut() {
                        sess.acp.input.clear();
                    }
                    self.request_redraw();
                    return true;
                }
            }
            return false;
        }

        match &event.logical_key {
            Key::Named(NamedKey::Enter) if !shift => {
                self.ui.acp_dropdown_open = false;
                self.submit_acp_prompt();
            }
            Key::Named(NamedKey::PageUp) => {
                if let Some(sess) = self.sessions.active_mut() {
                    sess.acp.scroll = sess.acp.scroll.saturating_add(6);
                }
            }
            Key::Named(NamedKey::PageDown) => {
                if let Some(sess) = self.sessions.active_mut() {
                    sess.acp.scroll = sess.acp.scroll.saturating_sub(6);
                }
            }
            Key::Named(NamedKey::Backspace) => {
                if let Some(sess) = self.sessions.active_mut() {
                    sess.acp.input.backspace();
                }
            }
            Key::Named(NamedKey::Delete) => {
                if let Some(sess) = self.sessions.active_mut() {
                    sess.acp.input.delete();
                }
            }
            Key::Named(NamedKey::ArrowLeft) => {
                if let Some(sess) = self.sessions.active_mut() {
                    sess.acp.input.move_left_with_select(shift);
                }
            }
            Key::Named(NamedKey::ArrowRight) => {
                if let Some(sess) = self.sessions.active_mut() {
                    sess.acp.input.move_right_with_select(shift);
                }
            }
            Key::Named(NamedKey::Home) => {
                if let Some(sess) = self.sessions.active_mut() {
                    sess.acp.input.move_home_with_select(shift);
                }
            }
            Key::Named(NamedKey::End) => {
                if let Some(sess) = self.sessions.active_mut() {
                    sess.acp.input.move_end_with_select(shift);
                }
            }
            Key::Named(NamedKey::Space) => {
                if let Some(sess) = self.sessions.active_mut() {
                    sess.acp.input.insert_char(' ');
                }
            }
            _ => {
                if self.allows_text_input() {
                    if let Some(text) = &event.text {
                        if let Some(sess) = self.sessions.active_mut() {
                            for ch in text.chars() {
                                if !ch.is_control() {
                                    sess.acp.input.insert_char(ch);
                                }
                            }
                        }
                    }
                }
            }
        }
        self.request_redraw();
        true
    }

    fn toggle_split(&mut self) {
        let shell = self
            .sessions
            .active()
            .map(|s| s.shell.clone())
            .unwrap_or_else(|| default_shell(&self.shells));
        if let Ok(opened) = self.sessions.toggle_split(shell) {
            if opened {
                if let Some(sess) = self.sessions.active_mut() {
                    sess.input.seed_history(self.history.recent_commands(200));
                }
            }
            self.ui.clear_selection();
            self.resize_sessions_for_current_layout();
            self.save_workspace_state();
        }
    }

    fn hit_test_all(&self, px: u32, py: u32, suggestion_count: usize) -> HitTarget {
        if self.ui.header_menu_open {
            if let Some(hit) = self.layout.header_menu_hit(px, py) {
                return hit;
            }
        }

        if self.ui.history_modal.open && !self.ui.settings.open {
            let p = self.layout.palette_panel();
            if p.contains(px, py) {
                if self.layout.palette_close_rect().contains(px, py) {
                    return HitTarget::HistoryClose;
                }
                let count = self.history.search_fuzzy(&self.ui.history_modal.query, 7).len();
                for i in 0..count {
                    if self.layout.palette_row_rect(i).contains(px, py) {
                        return HitTarget::HistoryRow(i);
                    }
                }
                return HitTarget::None;
            }
        }

        if self.ui.ports.open && !self.ui.settings.open && !self.ui.palette.open {
            let p = self.layout.ports_panel();
            if p.contains(px, py) {
                if self.layout.ports_close_rect().contains(px, py) {
                    return HitTarget::PortsClose;
                }
                if self.layout.ports_refresh_rect().contains(px, py) {
                    return HitTarget::PortsRefresh;
                }
                let count = self.ui.ports.ports.len().min(8);
                for i in 0..count {
                    let (open_r, kill_r) = self.layout.ports_action_rects(i);
                    if open_r.contains(px, py) {
                        return HitTarget::PortOpen(i);
                    }
                    if kill_r.contains(px, py) {
                        return HitTarget::PortKill(i);
                    }
                }
                return HitTarget::None;
            }
        }

        if self.ui.palette.open && !self.ui.settings.open {
            let p = self.layout.palette_panel();
            if p.contains(px, py) {
                if self.layout.palette_close_rect().contains(px, py) {
                    return HitTarget::PaletteClose;
                }
                if self.layout.palette_add_rect().contains(px, py) {
                    return HitTarget::PaletteAddToggle;
                }
                if !self.ui.palette.adding {
                    let count = self.snippets.filter(&self.ui.palette.query).len().min(7);
                    for i in 0..count {
                        if self.layout.palette_delete_rect(i).contains(px, py) {
                            return HitTarget::PaletteDelete(i);
                        }
                        if self.layout.palette_row_rect(i).contains(px, py) {
                            return HitTarget::PaletteRow(i);
                        }
                    }
                }
                return HitTarget::None;
            }
        }

        if self.ui.search.open && !self.ui.settings.open && !self.ui.palette.open {
            if self.layout.search_close_rect().contains(px, py) {
                return HitTarget::SearchClose;
            }
            if self.layout.search_bar_rect().contains(px, py) {
                return HitTarget::None;
            }
        }

        if !self.ui.settings.open
            && !self.ui.palette.open
            && !self.ui.history_modal.open
            && !self.ui.ports.open
        {
            if self.is_acp_open()
                && self
                    .layout
                    .acp_divider_rect()
                    .is_some_and(|r| r.contains(px, py))
            {
                return HitTarget::ResizeAcp;
            }
            if self.ui.diff.open
                && !self.is_acp_open()
                && self
                    .layout
                    .diff_divider_rect()
                    .is_some_and(|r| r.contains(px, py))
            {
                return HitTarget::ResizeDiffPanel;
            }
            if !self.ui.picker_open
                && self
                    .layout
                    .sidebar_divider_rect()
                    .is_some_and(|r| r.contains(px, py))
            {
                return HitTarget::ResizeSidebar;
            }
        }

        if !self.ui.settings.open
            && !self.ui.palette.open
            && !self.ui.history_modal.open
            && !self.ui.ports.open
            && self.ui.diff.open
            && !self.is_acp_open()
            && self.layout.diff_panel.is_some_and(|p| p.contains(px, py))
        {
            if self
                .layout
                .diff_close_rect()
                .is_some_and(|r| r.contains(px, py))
            {
                return HitTarget::DiffClose;
            }
            if self
                .layout
                .diff_refresh_rect()
                .is_some_and(|r| r.contains(px, py))
            {
                return HitTarget::DiffRefresh;
            }
            if let Some(list_r) = self.layout.diff_file_list_rect() {
                if list_r.contains(px, py) {
                    let visible_rows =
                        (list_r.h.saturating_sub(4) / DIFF_FILE_ROW_HEIGHT) as usize;
                    let max_scroll = self.ui.diff.files.len().saturating_sub(visible_rows.max(1));
                    let start = self.ui.diff.file_list_scroll.min(max_scroll);
                    for vis_i in 0..visible_rows {
                        let abs_i = start + vis_i;
                        if abs_i >= self.ui.diff.files.len() {
                            break;
                        }
                        if self
                            .layout
                            .diff_file_row_rect(vis_i)
                            .is_some_and(|r| r.contains(px, py))
                        {
                            return HitTarget::DiffFileRow(abs_i);
                        }
                    }
                    return HitTarget::DiffFileList;
                }
            }
            return HitTarget::DiffContent;
        }

        if !self.ui.settings.open
            && !self.ui.palette.open
            && !self.ui.history_modal.open
            && !self.ui.ports.open
            && self.is_acp_open()
        {
            if self.ui.acp_dropdown_open {
                if let Some(drop_r) = self.layout.acp_dropdown_panel(Agent::ALL.len()) {
                    if drop_r.contains(px, py) {
                        for i in 0..Agent::ALL.len() {
                            if self
                                .layout
                                .acp_agent_option_rect(i)
                                .is_some_and(|r| r.contains(px, py))
                            {
                                return HitTarget::AcpAgentOption(i);
                            }
                        }
                        return HitTarget::AcpPanel;
                    }
                }
            }
            if self.layout.acp_panel.is_some_and(|p| p.contains(px, py)) {
                if self
                    .layout
                    .acp_close_rect()
                    .is_some_and(|r| r.contains(px, py))
                {
                    return HitTarget::AcpClose;
                }
                if self
                    .layout
                    .acp_agent_selector_rect()
                    .is_some_and(|r| r.contains(px, py))
                {
                    return HitTarget::AcpAgentSelector;
                }
                if self
                    .sessions
                    .active()
                    .is_some_and(|s| s.acp.chat.pending_permission().is_some())
                {
                    if self
                        .layout
                        .acp_permission_approve_rect()
                        .is_some_and(|r| r.contains(px, py))
                    {
                        return HitTarget::AcpPermissionApprove;
                    }
                    if self
                        .layout
                        .acp_permission_reject_rect()
                        .is_some_and(|r| r.contains(px, py))
                    {
                        return HitTarget::AcpPermissionReject;
                    }
                }
                if self
                    .layout
                    .acp_context_bar_rect()
                    .is_some_and(|r| r.contains(px, py))
                {
                    return HitTarget::AcpContextToggle;
                }
                if self
                    .layout
                    .acp_auto_toggle_rect()
                    .is_some_and(|r| r.contains(px, py))
                {
                    return HitTarget::AcpAutoToggle;
                }
                if self
                    .layout
                    .acp_send_rect()
                    .is_some_and(|r| r.contains(px, py))
                {
                    return HitTarget::AcpSend;
                }
                if self
                    .layout
                    .acp_input_rect()
                    .is_some_and(|r| r.contains(px, py))
                {
                    return HitTarget::AcpInput;
                }
                return HitTarget::AcpPanel;
            }
        }

        // Check Warp command block [Copy] / [Re-run] buttons on the focused pane
        let active_vp = self.active_pane_rect();
        if !self.ui.settings.open
            && !self.ui.search.open
            && !self.ui.palette.open
            && !self.ui.history_modal.open
            && !self.ui.ports.open
            && active_vp.contains(px, py)
        {
            if let Some(sess) = self.sessions.active() {
                if !sess.grid.is_alt_screen() {
                    if sess.scroll_offset > 0
                        && scroll_to_bottom_pill_rect(active_vp).contains(px, py)
                    {
                        return HitTarget::ScrollToBottom;
                    }
                    if let Some((track, _)) = terminal_scrollbar_rects(
                        active_vp,
                        sess.grid.scrollback_len(),
                        sess.grid.rows(),
                        sess.scroll_offset,
                    ) {
                        let hit_track =
                            Rect::new(track.x.saturating_sub(3), track.y, track.w + 6, track.h);
                        if hit_track.contains(px, py) {
                            return HitTarget::TerminalScrollbar;
                        }
                    }
                    let ch = self.font.cell_h;
                    for row_idx in 0..sess.grid.rows() {
                        let abs_line = sess
                            .grid
                            .screen_row_to_abs_line(row_idx, sess.scroll_offset);
                        if let Some((b_idx, _)) = sess
                            .blocks
                            .iter()
                            .enumerate()
                            .find(|(_, b)| b.start_abs_line == abs_line)
                        {
                            let (copy_r, rerun_r) =
                                self.layout.block_action_rects_in(active_vp, row_idx, ch);
                            if copy_r.contains(px, py) {
                                return HitTarget::BlockCopy(b_idx);
                            }
                            if rerun_r.contains(px, py) {
                                return HitTarget::BlockRerun(b_idx);
                            }
                        }
                    }
                }
            }
        }

        if !self.ui.settings.open
            && !self.ui.picker_open
            && !self.ui.palette.open
            && !self.ui.history_modal.open
            && !self.ui.ports.open
            && self.ui.update_status.shows_header_pill()
            && self.layout.update_pill_rect().contains(px, py)
        {
            return HitTarget::UpdateAction;
        }

        if !self.ui.settings.open && !self.ui.picker_open && self.layout.sidebar.w > 0 {
            if let Some(card) = self.layout.usage_card_rect(self.enabled_plugin_count()) {
                if card.contains(px, py) {
                    return HitTarget::UsageCardRefresh;
                }
            }
        }

        self.layout.hit_test(
            px,
            py,
            self.sessions.sessions().len(),
            self.shells.len(),
            self.ui.picker_open,
            suggestion_count,
            self.ui.settings.open,
        )
    }

    fn terminal_link_at_cursor(&mut self) -> Option<(usize, (usize, usize), DetectedLink)> {
        let (row, col) = Layout::pixel_to_cell_in(
            self.active_pane_rect(),
            self.cursor_pos.0,
            self.cursor_pos.1,
            self.font.cell_w,
            self.font.cell_h,
        )?;
        let sess = self.sessions.active()?;
        let path_kinds = &mut self.path_kinds;
        let mut path_kind = |path: &std::path::Path| {
            path_kinds.refresh(path, LOOKUP_WAIT);
            path_kinds.get(path).copied().flatten()
        };
        let link = sess
            .grid
            .hyperlink_at(row, col, sess.scroll_offset, &mut path_kind)
            .or_else(|| {
                let cells = sess.grid.visible_row(row, sess.scroll_offset)?;
                detect_link_at_col(cells, col, &sess.cwd, &mut path_kind)
            })?;
        let abs_line = sess.grid.screen_row_to_abs_line(row, sess.scroll_offset);
        Some((row, (abs_line, col), link))
    }

    fn update_hovered_link(&mut self, hit: HitTarget) -> bool {
        let mut next_span = None;
        let mut next_label = None;
        if hit == HitTarget::TerminalViewport {
            if let Some((row, _, link)) = self.terminal_link_at_cursor() {
                next_span = Some((row, link.col_start, link.col_end));
                next_label = match link.target {
                    LinkTarget::Url(url) => Some(format!("Click to open URL: {url}")),
                    LinkTarget::Path {
                        ref resolved,
                        is_file: true,
                        line,
                        ..
                    } if self.config.editor.is_some() => {
                        let ed = self.config.editor.as_deref().unwrap_or("");
                        let loc = match line {
                            Some(l) => format!("{}:{l}", resolved.display()),
                            None => resolved.display().to_string(),
                        };
                        Some(format!("Click to open in {ed}: {loc}"))
                    }
                    path => path
                        .directory_to_open()
                        .map(|folder| format!("Click to open folder: {}", folder.display())),
                };
            }
        }

        let changed = self.ui.hovered_path != next_span || self.ui.hovered_path_label != next_label;
        self.ui.hovered_path = next_span;
        self.ui.hovered_path_label = next_label;
        changed
    }

    fn refresh_search(&mut self) {
        if let Some(sess) = self.sessions.active_mut() {
            self.ui.search.matches = sess.grid.search_matches(&self.ui.search.query);
            if self.ui.search.matches.is_empty() {
                self.ui.search.active_idx = 0;
            } else {
                self.ui.search.active_idx = self
                    .ui
                    .search
                    .active_idx
                    .min(self.ui.search.matches.len() - 1);
                let abs = self.ui.search.matches[self.ui.search.active_idx].abs_line;
                sess.scroll_offset = sess.grid.scroll_offset_for_abs_line(abs);
            }
        }
    }

    fn step_search(&mut self, delta: isize) {
        let len = self.ui.search.matches.len();
        if len == 0 {
            return;
        }
        let next = (self.ui.search.active_idx as isize + delta).rem_euclid(len as isize) as usize;
        self.ui.search.active_idx = next;
        if let Some(sess) = self.sessions.active_mut() {
            let abs = self.ui.search.matches[next].abs_line;
            sess.scroll_offset = sess.grid.scroll_offset_for_abs_line(abs);
        }
    }

    fn apply_config_live(&mut self, reload_font: bool) {
        self.user = self.base_user.with_accent_override(self.config.accent);
        self.theme = Theme::for_user_with_config(&self.user, &self.config);
        self.sessions
            .update_colors(self.theme.fg_primary, self.theme.bg_terminal);

        if let Some(ref w) = self.window {
            if let Ok(icon) = Icon::from_rgba(build_app_icon_rgba(self.user.accent), 32, 32) {
                w.set_window_icon(Some(icon));
            }
        }

        if reload_font {
            if let Ok(mut new_font) = FontRenderer::load_with_config(
                self.config.font_name.as_deref(),
                self.config.font_size,
                &self.available_fonts,
            ) {
                new_font.set_scale_factor(self.scale_factor as f32);
                self.font = new_font;
                self.resize_sessions_for_current_layout();
            }
        }
        self.save_config();
    }

    fn save_config(&mut self) {
        if let Err(e) = self.config.save() {
            self.ui.toast = Some(format!("Could not save your settings: {e}"));
        }
    }

    fn cycle_font(&mut self, delta: isize) {
        if self.available_fonts.is_empty() {
            return;
        }
        let cur_idx = self
            .available_fonts
            .iter()
            .position(|f| f.name.eq_ignore_ascii_case(&self.font.font_name))
            .unwrap_or(0) as isize;
        let len = self.available_fonts.len() as isize;
        let next_idx = (cur_idx + delta).rem_euclid(len) as usize;
        self.config.font_name = Some(self.available_fonts[next_idx].name.clone());
        self.apply_config_live(true);
    }

    fn adjust_font_size(&mut self, delta: f32) {
        let next = (self.config.font_size + delta).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
        if (next - self.config.font_size).abs() > f32::EPSILON {
            self.config.font_size = next;
            self.font.set_term_size(next);
            self.resize_sessions_for_current_layout();
            self.ui.toast = Some(format!("Font size: {:.0} px", next));
            self.save_config();
        }
    }

    fn reset_font_size(&mut self) {
        self.ui.toast = Some(format!("Font size: {:.0} px (default)", DEFAULT_FONT_SIZE));
        if (self.config.font_size - DEFAULT_FONT_SIZE).abs() > f32::EPSILON {
            self.config.font_size = DEFAULT_FONT_SIZE;
            self.font.set_term_size(DEFAULT_FONT_SIZE);
            self.resize_sessions_for_current_layout();
            self.save_config();
        }
    }

    fn apply_hex_field_if_valid(&mut self, field: SettingsField) {
        let text = self.ui.settings.field_buf(field).to_string();
        let Some(color) = parse_hex_color(&text) else {
            return;
        };
        match field {
            SettingsField::AccentHex => self.config.accent = Some(color),
            SettingsField::BgHex => self.config.bg_terminal = color,
            SettingsField::CmdHex => self.config.syntax_command = color,
            SettingsField::FlagHex => self.config.syntax_flag = color,
        }
        self.apply_config_live(false);
    }

    /// The session whose input is being completed, if suggestions apply right now.
    fn completing_session(&self) -> Option<&Session> {
        let sess = self.sessions.active()?;
        let hidden = sess.effective_passthrough()
            || self.ui.settings.open
            || self.ui.search.open
            || self.ui.palette.open
            || self.ui.history_modal.open
            || self.ui.ports.open;
        (!hidden && !sess.input.text().is_empty()).then_some(sess)
    }

    /// The folder whose contents the suggestions need, if any.
    fn suggestion_dir(&self) -> Option<std::path::PathBuf> {
        let sess = self.completing_session()?;
        Some(completion_dir(sess.input.text(), &sess.cwd))
    }

    /// Runs `update`, which may change the suggestions, and keeps the one the user moved to
    /// selected. Without this, `Enter` could run a different command than the highlighted one.
    fn keep_selected_suggestion(&mut self, update: impl FnOnce(&mut Self)) {
        if !self.ui.suggestion_navigated {
            update(self);
            return;
        }
        let selected = self
            .current_suggestions()
            .0
            .into_iter()
            .nth(self.ui.suggestion_selected);
        update(self);
        match reselect_suggestion(selected.as_ref(), &self.current_suggestions().0) {
            Some(idx) => self.ui.suggestion_selected = idx,
            None => {
                self.ui.suggestion_selected = 0;
                self.ui.suggestion_navigated = false;
            }
        }
    }

    /// Builds the suggestions from what is already in memory. Never touches the disk, so it is
    /// safe on every mouse move.
    fn current_suggestions(&self) -> (Vec<CompletionItem>, Option<String>) {
        let Some(sess) = self.completing_session() else {
            return (Vec::new(), None);
        };
        let text = sess.input.text();

        let path_mode = is_completing_path(text);
        let dir_only_mode = my_warp::complete::is_dir_only_command(text);
        let listing = self
            .listings
            .get(&completion_dir(text, &sess.cwd))
            .map_or(&[][..], Vec::as_slice);
        let fs_or_cmd =
            complete_from_listing(text, listing, &self.cmd_index, MAX_VISIBLE_SUGGESTIONS);
        let hist_items: Vec<CompletionItem> = if dir_only_mode {
            Vec::new()
        } else {
            self.history
                .suggest(text, &sess.shell.badge, MAX_VISIBLE_SUGGESTIONS)
                .into_iter()
                .map(|s| CompletionItem {
                    display: s.command.clone(),
                    replacement: s.command,
                    meta: format!("{} {}x", s.shell_badge, s.count),
                    kind: CompletionKind::History,
                })
                .collect()
        };

        let mut merged = Vec::with_capacity(MAX_VISIBLE_SUGGESTIONS);
        if path_mode {
            for item in fs_or_cmd {
                if merged.len() < MAX_VISIBLE_SUGGESTIONS {
                    merged.push(item);
                }
            }
            for item in hist_items {
                if merged.len() < MAX_VISIBLE_SUGGESTIONS
                    && !merged.iter().any(|m| m.replacement == item.replacement)
                {
                    merged.push(item);
                }
            }
        } else {
            for item in hist_items {
                if merged.len() < MAX_VISIBLE_SUGGESTIONS {
                    merged.push(item);
                }
            }
            for item in fs_or_cmd {
                if merged.len() < MAX_VISIBLE_SUGGESTIONS
                    && !merged.iter().any(|m| m.replacement == item.replacement)
                {
                    merged.push(item);
                }
            }
        }

        let ghost = self.history.ghost_suffix(text, &sess.shell.badge).or_else(|| {
            let top = merged.first()?;
            if top
                .replacement
                .to_lowercase()
                .starts_with(&text.to_lowercase())
                && top.replacement.len() > text.len()
            {
                let suffix: String = top.replacement.chars().skip(text.chars().count()).collect();
                if suffix.is_empty() { None } else { Some(suffix) }
            } else {
                None
            }
        });

        (merged, ghost)
    }

    fn request_redraw(&self) {
        if let Some(ref w) = self.window {
            w.request_redraw();
        }
    }

    fn logical_size_from_physical(phys_w: u32, phys_h: u32, scale: f64) -> (u32, u32) {
        let s = scale.max(1.0);
        let lw = ((phys_w as f64) / s).round().max(1.0) as u32;
        let lh = ((phys_h as f64) / s).round().max(1.0) as u32;
        (lw, lh)
    }

    fn handle_resize(&mut self, width: u32, height: u32) {
        if width == 0 || height == 0 {
            return;
        }
        self.phys_width = width;
        self.phys_height = height;
        let (lw, lh) = Self::logical_size_from_physical(width, height, self.scale_factor);
        self.layout = self.compute_layout(lw, lh);
        if let Some(ref mut surface) = self.surface {
            if let (Some(w), Some(h)) = (NonZeroU32::new(width), NonZeroU32::new(height)) {
                let _ = surface.resize(w, h);
            }
        }
        self.resize_sessions_for_current_layout();
        self.ui.clear_selection();
        self.request_redraw();
    }

    fn handle_scale_factor_changed(&mut self, scale_factor: f64) {
        self.scale_factor = scale_factor.max(1.0);
        self.font.set_scale_factor(self.scale_factor as f32);
        if self.phys_width > 0 && self.phys_height > 0 {
            let (lw, lh) =
                Self::logical_size_from_physical(self.phys_width, self.phys_height, self.scale_factor);
            self.layout = self.compute_layout(lw, lh);
            self.resize_sessions_for_current_layout();
        }
        self.ui.clear_selection();
        self.request_redraw();
    }

    fn apply_palette_selection(&mut self, row_idx: usize, run_immediately: bool) {
        let cmd_opt = self
            .snippets
            .filter(&self.ui.palette.query)
            .get(row_idx)
            .map(|(_, s)| s.command.clone());
        let Some(cmd) = cmd_opt else {
            return;
        };
        self.ui.palette.open = false;
        self.ui.palette.query.clear();
        self.ui.palette.selected = 0;
        if let Some(sess) = self.sessions.active_mut() {
            if run_immediately {
                let badge = sess.shell.badge.clone();
                sess.submit_command(&cmd, self.user.accent);
                self.history.record(&cmd, &badge);
            } else {
                sess.input.set_text(cmd);
            }
        }
    }

    fn apply_history_selection(&mut self, row_idx: usize, run_immediately: bool) {
        let cmd_opt = self
            .history
            .search_fuzzy(&self.ui.history_modal.query, 7)
            .get(row_idx)
            .map(|s| s.command.clone());
        let Some(cmd) = cmd_opt else {
            return;
        };
        self.ui.history_modal.open = false;
        self.ui.history_modal.query.clear();
        self.ui.history_modal.selected = 0;
        if let Some(sess) = self.sessions.active_mut() {
            if run_immediately {
                let badge = sess.shell.badge.clone();
                sess.submit_command(&cmd, self.user.accent);
                self.history.record(&cmd, &badge);
            } else {
                sess.input.set_text(cmd);
            }
        }
    }

    fn toggle_palette(&mut self) {
        self.ui.palette.open = !self.ui.palette.open;
        self.ui.palette.adding = false;
        self.ui.palette.query.clear();
        self.ui.palette.selected = 0;
        if self.ui.palette.open {
            if let Err(e) = self.snippets.refresh() {
                self.ui.toast = Some(format!("Could not read your snippets: {e}"));
            }
        }
    }

    fn toggle_sidebar(&mut self) {
        self.ui.sidebar_visible = !self.ui.sidebar_visible;
        if !self.ui.sidebar_visible {
            self.ui.picker_open = false;
            self.ui.renaming_session = None;
        }
        self.recompute_layout();
    }

    fn handle_mouse_down(&mut self) {
        self.ui.toast = None;
        self.ui.image_preview = None;
        let (px, py) = self.cursor_pos;
        let (suggestions, _) = self.current_suggestions();
        let hit = self.hit_test_all(px, py, suggestions.len());
        // Any click dismisses the header menu, whether or not it picked an item
        let menu_was_open = std::mem::take(&mut self.ui.header_menu_open);
        match hit {
            HitTarget::HeaderMenuToggle => {
                self.ui.picker_open = false;
                self.ui.acp_dropdown_open = false;
                self.ui.header_menu_open = !menu_was_open;
            }
            HitTarget::HistoryClose => {
                self.ui.history_modal.open = false;
            }
            HitTarget::HistoryRow(i) => {
                self.apply_history_selection(i, false);
            }
            HitTarget::PortsToggle => {
                self.ui.picker_open = false;
                self.ui.settings.open = false;
                self.ui.palette.open = false;
                self.ui.search.open = false;
                self.ui.history_modal.open = false;
                self.ui.ports.open = !self.ui.ports.open;
                if self.ui.ports.open {
                    self.refresh_ports_async();
                }
            }
            HitTarget::PortsClose => {
                self.ui.ports.open = false;
            }
            HitTarget::PortsRefresh => {
                self.refresh_ports_async();
            }
            HitTarget::PortOpen(i) => {
                if let Some(lp) = self.ui.ports.ports.get(i) {
                    let url = format!("http://localhost:{}", lp.port);
                    open_url_in_browser(&url);
                    self.ui.toast = Some(format!("Opened {url}"));
                }
            }
            HitTarget::PortKill(i) => {
                if let Some(lp) = self.ui.ports.ports.get(i).cloned() {
                    if kill_process(lp.pid) {
                        self.ui.toast = Some(format!("Killed {} (PID {})", lp.process, lp.pid));
                    } else {
                        self.ui.toast = Some(format!("Failed to kill PID {}", lp.pid));
                    }
                    self.refresh_ports_async();
                }
            }
            HitTarget::DuplicateSession => {
                self.ui.picker_open = false;
                let recent = self.history.recent_commands(200);
                if self.sessions.duplicate_active(&recent).is_ok() {
                    self.recompute_layout();
                    self.ui.toast = Some("Duplicated session in same folder!".to_string());
                    self.save_workspace_state();
                }
            }
            HitTarget::CycleSessionColor(idx) => {
                if self.sessions.cycle_session_color(idx) {
                    self.save_workspace_state();
                }
            }
            HitTarget::SettingsThemePreset(idx) => {
                if let Some(preset) = THEME_PRESETS.get(idx) {
                    self.config.apply_preset(preset);
                    self.ui.toast = Some(format!("Applied theme: {}", preset.name));
                    self.apply_config_live(false);
                    self.ui
                        .settings
                        .sync_from_config(&self.config, self.user.accent);
                }
            }
            HitTarget::SplitToggle => {
                self.ui.picker_open = false;
                self.toggle_split();
            }
            HitTarget::SnippetsToggle => {
                self.ui.picker_open = false;
                self.ui.settings.open = false;
                self.ui.search.open = false;
                self.ui.history_modal.open = false;
                self.ui.ports.open = false;
                self.toggle_palette();
            }
            HitTarget::PaletteClose => {
                self.ui.palette.open = false;
                self.ui.palette.adding = false;
            }
            HitTarget::PaletteAddToggle => {
                self.ui.palette.adding = !self.ui.palette.adding;
                self.ui.palette.query.clear();
            }
            HitTarget::PaletteRow(i) => {
                self.apply_palette_selection(i, false);
            }
            HitTarget::PaletteDelete(i) => {
                let real_idx = self
                    .snippets
                    .filter(&self.ui.palette.query)
                    .get(i)
                    .map(|(idx, _)| *idx);
                if let Some(idx) = real_idx {
                    if let Err(e) = self.snippets.remove(idx) {
                        self.ui.toast = Some(format!("Could not delete the snippet: {e}"));
                    }
                    self.ui.palette.selected = 0;
                }
            }
            HitTarget::SearchClose => {
                self.ui.search.open = false;
                self.ui.search.matches.clear();
            }
            HitTarget::BlockCopy(b_idx) => {
                if let Some(sess) = self.sessions.active() {
                    if let Some(text) = sess.block_output_text(b_idx) {
                        if copy_text(&text) {
                            self.ui.toast = Some("Copied block output to clipboard!".to_string());
                        }
                    }
                }
            }
            HitTarget::BlockRerun(b_idx) => {
                if let Some(sess) = self.sessions.active_mut() {
                    if let Some(cmd) = sess.blocks.get(b_idx).map(|b| b.command.clone()) {
                        let badge = sess.shell.badge.clone();
                        sess.submit_command(&cmd, self.user.accent);
                        self.history.record(&cmd, &badge);
                    }
                }
            }
            HitTarget::SettingsToggle => {
                self.ui.picker_open = false;
                self.ui.search.open = false;
                self.ui.palette.open = false;
                self.ui.history_modal.open = false;
                self.ui.ports.open = false;
                self.ui.settings.open = !self.ui.settings.open;
                self.ui.settings.focused_field = None;
                if self.ui.settings.open {
                    self.ui
                        .settings
                        .sync_from_config(&self.config, self.user.accent);
                }
            }
            HitTarget::SettingsClose => {
                self.ui.settings.open = false;
                self.ui.settings.focused_field = None;
            }
            HitTarget::SettingsSwatch(idx) => {
                if let Some((_, color)) = PRESET_ACCENTS.get(idx) {
                    self.config.accent = Some(*color);
                    self.apply_config_live(false);
                    self.ui
                        .settings
                        .sync_from_config(&self.config, self.user.accent);
                }
            }
            HitTarget::SettingsField(field) => {
                self.ui.settings.focused_field = Some(field);
            }
            HitTarget::SettingsFontPrev => self.cycle_font(-1),
            HitTarget::SettingsFontNext => self.cycle_font(1),
            HitTarget::SettingsSizeDown => self.adjust_font_size(-1.0),
            HitTarget::SettingsSizeUp => self.adjust_font_size(1.0),
            HitTarget::SettingsEditorCycle => {
                let current = self.config.editor.as_deref();
                let next_idx = EDITOR_PRESETS
                    .iter()
                    .position(|(_, cmd)| *cmd == current)
                    .map(|i| (i + 1) % EDITOR_PRESETS.len())
                    .unwrap_or(0);
                let (label, cmd) = EDITOR_PRESETS[next_idx];
                self.config.editor = cmd.map(str::to_string);
                self.ui.toast = Some(format!("Click-to-open editor: {label}"));
                self.save_config();
            }
            HitTarget::SettingsPluginAgy => {
                self.config.plugin_agy = !self.config.plugin_agy;
                self.save_config();
                self.refresh_plugins_async();
            }
            HitTarget::SettingsPluginClaude => {
                self.config.plugin_claude = !self.config.plugin_claude;
                self.save_config();
                self.refresh_plugins_async();
            }
            HitTarget::SettingsPluginCodex => {
                self.config.plugin_codex = !self.config.plugin_codex;
                self.save_config();
                self.refresh_plugins_async();
            }
            HitTarget::UsageCardRefresh => {
                self.refresh_plugins_async();
                self.ui.toast = Some("Refreshing 24h agent token usage...".to_string());
            }
            HitTarget::SettingsReset => {
                self.config.reset_to_defaults();
                self.apply_config_live(true);
                self.refresh_plugins_async();
                self.ui
                    .settings
                    .sync_from_config(&self.config, self.user.accent);
                self.ui.settings.focused_field = None;
            }
            HitTarget::SuggestionRow(idx) => {
                if let Some(sug) = suggestions.get(idx) {
                    if let Some(sess) = self.sessions.active_mut() {
                        sess.input.set_text(sug.replacement.clone());
                    }
                    self.ui.suggestion_selected = 0;
                }
            }
            HitTarget::NewSessionToggle => {
                self.ui.settings.open = false;
                self.ui.palette.open = false;
                self.ui.history_modal.open = false;
                self.ui.ports.open = false;
                self.ui.search.open = false;
                self.ui.picker_open = !self.ui.picker_open;
            }
            HitTarget::PickShell(idx) => {
                self.ui.picker_open = false;
                if let Some(sh) = self.shells.get(idx).cloned() {
                    if self.sessions.spawn_session(sh).is_ok() {
                        if let Some(sess) = self.sessions.active_mut() {
                            sess.input.seed_history(self.history.recent_commands(200));
                        }
                        self.recompute_layout();
                    }
                }
            }
            HitTarget::SessionRow(idx) => {
                self.ui.picker_open = false;
                self.ui.suggestion_selected = 0;
                self.ui.clear_selection();
                let now = Instant::now();
                let is_double_click = matches!(
                    self.last_session_click,
                    Some((prev_idx, prev_t))
                        if prev_idx == idx && now.duration_since(prev_t) < Duration::from_millis(400)
                );
                self.last_session_click = Some((idx, now));
                self.sessions.select(idx);
                self.recompute_layout();
                if is_double_click {
                    if let Some(title) = self.sessions.get(idx).map(|s| s.title.clone()) {
                        let mut edit = InputBar::new();
                        edit.set_text(title);
                        self.ui.renaming_session = Some((idx, edit));
                    }
                } else {
                    self.ui.renaming_session = None;
                }
                if self.ui.search.open {
                    self.refresh_search();
                }
            }
            HitTarget::CloseSession(idx) => {
                self.ui.picker_open = false;
                self.ui.renaming_session = None;
                self.ui.suggestion_selected = 0;
                self.ui.clear_selection();
                self.sessions.close(idx);
                self.save_workspace_state();
                self.recompute_layout();
                if self.ui.search.open {
                    self.refresh_search();
                }
            }
            HitTarget::UpdateAction | HitTarget::SettingsCheckUpdate => {
                self.handle_update_click();
            }
            HitTarget::TogglePassthrough => {
                self.ui.picker_open = false;
                if let Some(sess) = self.sessions.active_mut() {
                    sess.input.passthrough = !sess.input.passthrough;
                }
            }
            HitTarget::AcpToggle => {
                self.toggle_acp();
            }
            HitTarget::DiffToggle => {
                self.toggle_diff_panel();
            }
            HitTarget::DiffClose => {
                if self.ui.diff.open {
                    self.toggle_diff_panel();
                }
            }
            HitTarget::DiffRefresh => {
                self.refresh_diff_status_async();
            }
            HitTarget::DiffFileRow(idx) => {
                if idx < self.ui.diff.files.len() {
                    self.ui.diff.selected_index = Some(idx);
                    self.ui.diff.diff_scroll = 0;
                    self.ui.diff.diff_lines.clear();
                    self.load_selected_diff_async();
                }
            }
            HitTarget::DiffFileList | HitTarget::DiffContent => {}
            HitTarget::AcpClose => {
                if self.is_acp_open() {
                    self.toggle_acp();
                }
            }
            HitTarget::AcpAgentSelector => {
                self.ui.acp_dropdown_open = !self.ui.acp_dropdown_open;
                self.ui.acp_focused = true;
            }
            HitTarget::AcpAgentOption(idx) => {
                self.select_acp_agent(idx);
                self.ui.acp_focused = true;
            }
            HitTarget::AcpSend => {
                self.ui.acp_dropdown_open = false;
                self.ui.acp_focused = true;
                self.submit_acp_prompt();
            }
            HitTarget::AcpContextToggle => {
                if let Some(sess) = self.sessions.active_mut() {
                    sess.acp.include_context = !sess.acp.include_context;
                }
                self.ui.acp_dropdown_open = false;
                self.ui.acp_focused = true;
            }
            HitTarget::AcpAutoToggle => {
                if let Some(sess) = self.sessions.active_mut() {
                    sess.acp.auto_approve = !sess.acp.auto_approve;
                    if sess.acp.auto_approve {
                        sess.acp.drain_auto_permissions();
                    }
                }
                self.ui.acp_dropdown_open = false;
                self.ui.acp_focused = true;
            }
            HitTarget::ResizeSidebar => {
                self.ui.resizing = Some(ResizeHandle::Sidebar);
            }
            HitTarget::ResizeAcp => {
                self.ui.resizing = Some(ResizeHandle::AcpPanel);
            }
            HitTarget::ResizeDiffPanel => {
                self.ui.resizing = Some(ResizeHandle::DiffPanel);
            }
            HitTarget::AcpPermissionApprove => {
                if let Some(sess) = self.sessions.active_mut() {
                    if let Err(err) = sess.acp.approve_permission() {
                        self.ui.toast = Some(err);
                    }
                }
                self.ui.acp_dropdown_open = false;
                self.ui.acp_focused = true;
            }
            HitTarget::AcpPermissionReject => {
                if let Some(sess) = self.sessions.active_mut() {
                    if let Err(err) = sess.acp.reject_permission() {
                        self.ui.toast = Some(err);
                    }
                }
                self.ui.acp_dropdown_open = false;
                self.ui.acp_focused = true;
            }
            HitTarget::AcpInput | HitTarget::AcpPanel => {
                self.ui.acp_dropdown_open = false;
                self.ui.acp_focused = true;
                self.ui.clear_selection();
                if let Some(sess) = self.sessions.active() {
                    if let Some(caret) =
                        acp_caret_at(&self.layout, &sess.acp, &mut self.font, px, py, false)
                    {
                        self.ui.acp_selection = Some((caret, caret));
                        self.ui.acp_selecting = true;
                    }
                }
            }
            HitTarget::ScrollToBottom => {
                self.ui.picker_open = false;
                self.ui.palette.open = false;
                self.ui.acp_focused = false;
                self.ui.acp_dropdown_open = false;
                if let Some(sess) = self.sessions.active_mut() {
                    sess.scroll_to_bottom();
                }
            }
            HitTarget::TerminalScrollbar => {
                self.ui.picker_open = false;
                self.ui.palette.open = false;
                self.ui.acp_focused = false;
                self.ui.acp_dropdown_open = false;
                let active_vp = self.active_pane_rect();
                if let Some(sess) = self.sessions.active_mut() {
                    if let Some((track, _)) = terminal_scrollbar_rects(
                        active_vp,
                        sess.grid.scrollback_len(),
                        sess.grid.rows(),
                        sess.scroll_offset,
                    ) {
                        sess.scroll_offset =
                            scrollbar_y_to_offset(track, py, sess.grid.scrollback_len());
                    }
                }
            }
            HitTarget::TerminalViewport => {
                self.ui.picker_open = false;
                self.ui.palette.open = false;
                self.ui.acp_focused = false;
                self.ui.acp_dropdown_open = false;
                // In split mode, clicking either pane focuses it first
                if let Some((left_idx, right_idx)) = self.sessions.split_panes() {
                    let (left_vp, right_vp) = self.layout.split_viewports();
                    if left_vp.contains(px, py) && self.sessions.active_index() != left_idx {
                        self.sessions.select(left_idx);
                        self.ui.clear_selection();
                        self.last_term_click = None;
                        self.sync_diff_cwd();
                    } else if right_vp.contains(px, py) && self.sessions.active_index() != right_idx
                    {
                        self.sessions.select(right_idx);
                        self.ui.clear_selection();
                        self.last_term_click = None;
                        self.sync_diff_cwd();
                    }
                }
                // Shift keeps the click in Velt for text selection and links
                if !self.modifiers.shift_key() && self.begin_mouse_grab() {
                    self.ui.clear_selection();
                    self.last_term_click = None;
                    self.request_redraw();
                    return;
                }
                let active_vp = self.active_pane_rect();
                if let (Some(sess), Some((row, col))) = (
                    self.sessions.active(),
                    Layout::pixel_to_cell_in(active_vp, px, py, self.font.cell_w, self.font.cell_h),
                ) {
                    let abs_line = sess.grid.screen_row_to_abs_line(row, sess.scroll_offset);
                    let anchor = (abs_line, col);
                    let now = Instant::now();
                    let click_count = match self.last_term_click {
                        Some(((prev_line, prev_col), prev_t, prev_n))
                            if now.duration_since(prev_t) <= Duration::from_millis(400)
                                && prev_line == abs_line
                                && prev_col.abs_diff(col) <= 1 =>
                        {
                            if prev_n >= 3 {
                                1
                            } else {
                                prev_n + 1
                            }
                        }
                        _ => 1,
                    };
                    self.last_term_click = Some((anchor, now, click_count));
                    self.ui.acp_selection = None;

                    match click_count {
                        2 => {
                            if let Some((c0, c1)) =
                                sess.grid.word_bounds_at(row, col, sess.scroll_offset)
                            {
                                let a = (abs_line, c0);
                                let b = (abs_line, c1);
                                self.ui.selection_start = Some(a);
                                self.ui.selection_end = Some(b);
                                self.ui.selecting = false;
                                let text = sess.grid.extract_abs_selection(a, b);
                                if !text.is_empty() && copy_text(&text) {
                                    self.ui.toast =
                                        Some("Copied word to clipboard!".to_string());
                                }
                            }
                        }
                        3 => {
                            if let Some((a, b)) =
                                sess.grid.line_abs_bounds_at(row, sess.scroll_offset)
                            {
                                self.ui.selection_start = Some(a);
                                self.ui.selection_end = Some(b);
                                self.ui.selecting = false;
                                let text = sess.grid.extract_abs_selection(a, b);
                                if !text.is_empty() && copy_text(&text) {
                                    self.ui.toast =
                                        Some("Copied line to clipboard!".to_string());
                                }
                            }
                        }
                        _ => {
                            self.ui.selection_start = Some(anchor);
                            self.ui.selection_end = Some(anchor);
                            self.ui.selecting = true;
                        }
                    }
                }
            }
            _ => {
                self.ui.picker_open = false;
                self.ui.acp_focused = false;
                self.ui.acp_dropdown_open = false;
                self.ui.clear_selection();
                if self.ui.settings.open {
                    self.ui.settings.focused_field = None;
                }
            }
        }
        self.request_redraw();
    }

    fn handle_mouse_up(&mut self) {
        if self.ui.resizing.take().is_some() {
            self.resize_sessions_for_current_layout();
            let (suggestions, _) = self.current_suggestions();
            let hit = self.hit_test_all(self.cursor_pos.0, self.cursor_pos.1, suggestions.len());
            self.ui.hovered = hit;
            if let Some(ref w) = self.window {
                let icon = match hit {
                    HitTarget::ResizeSidebar
                    | HitTarget::ResizeAcp
                    | HitTarget::ResizeDiffPanel => CursorIcon::EwResize,
                    HitTarget::DiffToggle
                    | HitTarget::DiffClose
                    | HitTarget::DiffRefresh
                    | HitTarget::DiffFileRow(_) => CursorIcon::Pointer,
                    _ => CursorIcon::Default,
                };
                w.set_cursor(icon);
            }
            self.request_redraw();
            return;
        }
        if let Some(grab) = self.mouse_grab.take() {
            self.send_mouse(&grab, MouseAction::Release);
            return;
        }
        if self.ui.acp_selecting {
            self.finish_acp_selection();
            return;
        }
        if !self.ui.selecting {
            return;
        }
        self.ui.selecting = false;
        if let (Some(a), Some(b)) = (self.ui.selection_start, self.ui.selection_end) {
            if a != b {
                // Auto-copy drag selection to clipboard so copying inside Claude Code / agy
                // never risks sending Ctrl+C (SIGINT) to the running agent.
                if let Some(sess) = self.sessions.active() {
                    let text = sess.grid.extract_abs_selection(a, b);
                    if copy_text(&text) {
                        self.ui.toast = Some("Copied selection to clipboard!".to_string());
                    }
                }
            } else {
                self.ui.clear_selection();
                let (px, py) = self.cursor_pos;
                let (suggestions, _) = self.current_suggestions();
                if self.hit_test_all(px, py, suggestions.len()) == HitTarget::TerminalViewport {
                    if let Some((_, cell, link)) = self.terminal_link_at_cursor() {
                        if cell == a {
                            if let Err(err) = open_link_with_editor(
                                &link.target,
                                self.config.editor.as_deref(),
                            ) {
                                self.ui.toast = Some(format!("Could not open link: {err}"));
                            }
                        }
                    }
                }
            }
        }
        self.request_redraw();
    }

    fn pointer_cell_for(&self, grid: &TerminalGrid) -> (usize, usize) {
        clamped_pointer_cell(
            self.active_pane_rect(),
            self.cursor_pos.0,
            self.cursor_pos.1,
            self.font.cell_w,
            self.font.cell_h,
            grid.cols(),
            grid.rows(),
        )
    }

    /// Hands the left button to the running app when it handles the mouse itself.
    fn begin_mouse_grab(&mut self) -> bool {
        let Some(sess) = self.sessions.active() else {
            return false;
        };
        if resolve_click_forward_mode(&sess.grid, sess.scroll_offset).is_none() {
            return false;
        }
        let grab = MouseGrab {
            session_id: sess.id,
            cell: self.pointer_cell_for(&sess.grid),
        };
        self.send_mouse(&grab, MouseAction::Press);
        self.mouse_grab = Some(grab);
        true
    }

    fn drag_mouse_grab(&mut self) {
        let Some(mut grab) = self.mouse_grab.take() else {
            return;
        };
        if let Some(sess) = self.sessions.active().filter(|s| s.id == grab.session_id) {
            let cell = self.pointer_cell_for(&sess.grid);
            let report = cell != grab.cell && sess.grid.mouse_drag_enabled();
            grab.cell = cell;
            if report {
                self.send_mouse(&grab, MouseAction::Drag);
            }
        }
        self.mouse_grab = Some(grab);
    }

    /// Re-checks the mode on every event: the app may have exited since the press, and the
    /// shell underneath must never receive mouse sequences as typed text.
    fn send_mouse(&mut self, grab: &MouseGrab, action: MouseAction) {
        let sess = self
            .sessions
            .sessions_mut()
            .iter_mut()
            .find(|s| s.id == grab.session_id);
        if let Some(sess) = sess {
            if let Some(mode) = resolve_click_forward_mode(&sess.grid, sess.scroll_offset) {
                sess.write_bytes(&encode_left_button(action, mode, grab.cell));
            }
        }
    }

    fn drag_acp_selection(&mut self) {
        let (px, py) = self.cursor_pos;
        let Some(area) = self.layout.acp_messages_rect() else {
            return;
        };
        let Some(sess) = self.sessions.active_mut() else {
            return;
        };
        if py < area.y {
            sess.acp.scroll = sess.acp.scroll.saturating_add(1);
        } else if py >= area.y + area.h {
            sess.acp.scroll = sess.acp.scroll.saturating_sub(1);
        }
        let caret = acp_caret_at(&self.layout, &sess.acp, &mut self.font, px, py, true);
        if let (Some(caret), Some((_, end))) = (caret, self.ui.acp_selection.as_mut()) {
            *end = caret;
        }
        self.request_redraw();
    }

    /// Copies on release, like the terminal selection.
    fn finish_acp_selection(&mut self) {
        self.ui.acp_selecting = false;
        match (self.ui.acp_selection, self.sessions.active()) {
            (Some((a, b)), Some(sess)) if a != b => {
                let text = acp_selected_text(&self.layout, &sess.acp, &mut self.font, a, b);
                if !text.is_empty() && copy_text(&text) {
                    self.ui.toast = Some("Copied selection to clipboard!".to_string());
                }
            }
            _ => self.ui.acp_selection = None,
        }
        self.request_redraw();
    }

    fn primary_modifier(&self) -> bool {
        primary_modifier_for_state(self.modifiers)
    }

    fn allows_text_input(&self) -> bool {
        allows_text_input_for_modifiers(self.modifiers)
    }

    fn handle_history_modal_key(&mut self, event: KeyEvent) {
        let primary = self.primary_modifier();
        if primary {
            if let Key::Character(s) = &event.logical_key {
                if s.eq_ignore_ascii_case("v") {
                    if let Some(clip) = paste_text() {
                        self.ui
                            .history_modal
                            .query
                            .push_str(&clip.replace(['\r', '\n'], " "));
                        self.ui.history_modal.selected = 0;
                        self.request_redraw();
                    }
                    return;
                }
            }
        }

        match &event.logical_key {
            Key::Named(NamedKey::Escape) => {
                self.ui.history_modal.open = false;
            }
            Key::Named(NamedKey::Enter) => {
                let run = !self.modifiers.shift_key();
                self.apply_history_selection(self.ui.history_modal.selected, run);
            }
            Key::Named(NamedKey::Tab) => {
                self.apply_history_selection(self.ui.history_modal.selected, false);
            }
            Key::Named(NamedKey::ArrowDown) => {
                let count = self.history.search_fuzzy(&self.ui.history_modal.query, 7).len();
                if count > 0 {
                    self.ui.history_modal.selected = (self.ui.history_modal.selected + 1) % count;
                }
            }
            Key::Named(NamedKey::ArrowUp) => {
                let count = self.history.search_fuzzy(&self.ui.history_modal.query, 7).len();
                if count > 0 {
                    self.ui.history_modal.selected = if self.ui.history_modal.selected == 0 {
                        count - 1
                    } else {
                        self.ui.history_modal.selected - 1
                    };
                }
            }
            Key::Named(NamedKey::Backspace) => {
                self.ui.history_modal.query.pop();
                self.ui.history_modal.selected = 0;
            }
            Key::Named(NamedKey::Space) => {
                self.ui.history_modal.query.push(' ');
                self.ui.history_modal.selected = 0;
            }
            _ => {
                if self.allows_text_input() {
                    if let Some(text) = &event.text {
                        for ch in text.chars() {
                            if !ch.is_control() {
                                self.ui.history_modal.query.push(ch);
                                self.ui.history_modal.selected = 0;
                            }
                        }
                    }
                }
            }
        }
        self.request_redraw();
    }

    fn handle_palette_key(&mut self, event: KeyEvent) {
        let shift = self.modifiers.shift_key();
        let primary = self.primary_modifier();
        if primary {
            if let Key::Character(s) = &event.logical_key {
                if s.eq_ignore_ascii_case("v") {
                    if let Some(clip) = paste_text() {
                        self.ui.palette.query.push_str(&clip.replace(['\r', '\n'], " "));
                        self.ui.palette.selected = 0;
                        self.request_redraw();
                    }
                    return;
                }
            }
        }

        match &event.logical_key {
            Key::Named(NamedKey::Escape) => {
                if self.ui.palette.adding {
                    self.ui.palette.adding = false;
                    self.ui.palette.query.clear();
                } else {
                    self.ui.palette.open = false;
                }
            }
            Key::Named(NamedKey::Enter) => {
                if self.ui.palette.adding {
                    if let Some((name, cmd)) = self.ui.palette.query.split_once('=') {
                        match self.snippets.upsert(name, cmd) {
                            Ok(true) => {
                                self.ui.palette.adding = false;
                                self.ui.palette.query.clear();
                                self.ui.palette.selected = 0;
                                self.ui.toast = Some("Saved local snippet!".to_string());
                            }
                            Ok(false) => {}
                            Err(e) => {
                                self.ui.toast = Some(format!("Could not save the snippet: {e}"));
                            }
                        }
                    }
                } else {
                    self.apply_palette_selection(self.ui.palette.selected, shift);
                }
            }
            Key::Named(NamedKey::ArrowDown) if !self.ui.palette.adding => {
                let count = self.snippets.filter(&self.ui.palette.query).len().min(7);
                if count > 0 {
                    self.ui.palette.selected = (self.ui.palette.selected + 1) % count;
                }
            }
            Key::Named(NamedKey::ArrowUp) if !self.ui.palette.adding => {
                let count = self.snippets.filter(&self.ui.palette.query).len().min(7);
                if count > 0 {
                    self.ui.palette.selected = if self.ui.palette.selected == 0 {
                        count - 1
                    } else {
                        self.ui.palette.selected - 1
                    };
                }
            }
            Key::Named(NamedKey::Backspace) => {
                self.ui.palette.query.pop();
                self.ui.palette.selected = 0;
            }
            Key::Named(NamedKey::Space) => {
                self.ui.palette.query.push(' ');
                self.ui.palette.selected = 0;
            }
            _ => {
                if self.allows_text_input() {
                    if let Some(text) = &event.text {
                        for ch in text.chars() {
                            if !ch.is_control() {
                                self.ui.palette.query.push(ch);
                                self.ui.palette.selected = 0;
                            }
                        }
                    }
                }
            }
        }
        self.request_redraw();
    }

    fn handle_settings_key(&mut self, event: KeyEvent) {
        let primary = self.primary_modifier();
        if primary {
            if let Key::Character(s) = &event.logical_key {
                if s.eq_ignore_ascii_case("v") {
                    if let (Some(field), Some(clip)) =
                        (self.ui.settings.focused_field, paste_text())
                    {
                        let cleaned: String = clip
                            .chars()
                            .filter(|c| *c == '#' || c.is_ascii_hexdigit())
                            .take(7)
                            .map(|c| c.to_ascii_uppercase())
                            .collect();
                        if !cleaned.is_empty() {
                            *self.ui.settings.field_buf_mut(field) = cleaned;
                            self.apply_hex_field_if_valid(field);
                            self.request_redraw();
                        }
                    }
                    return;
                }
            }
        }

        match &event.logical_key {
            Key::Named(NamedKey::Escape) => {
                self.ui.settings.open = false;
                self.ui.settings.focused_field = None;
                self.request_redraw();
                return;
            }
            Key::Named(NamedKey::Enter) => {
                if let Some(field) = self.ui.settings.focused_field {
                    self.apply_hex_field_if_valid(field);
                }
                self.ui.settings.focused_field = None;
                self.request_redraw();
                return;
            }
            Key::Named(NamedKey::Backspace) => {
                if let Some(field) = self.ui.settings.focused_field {
                    self.ui.settings.field_buf_mut(field).pop();
                    self.apply_hex_field_if_valid(field);
                    self.request_redraw();
                }
                return;
            }
            _ => {}
        }

        if let Some(field) = self.ui.settings.focused_field {
            if let Some(text) = &event.text {
                let mut changed = false;
                for ch in text.chars() {
                    if ch == '#' || ch.is_ascii_hexdigit() {
                        let buf = self.ui.settings.field_buf_mut(field);
                        if buf.len() < 7 {
                            buf.push(ch.to_ascii_uppercase());
                            changed = true;
                        }
                    }
                }
                if changed {
                    self.apply_hex_field_if_valid(field);
                    self.request_redraw();
                }
            }
        }
    }

    fn handle_search_key(&mut self, event: KeyEvent) {
        let shift = self.modifiers.shift_key();
        let primary = self.primary_modifier();

        if primary {
            if let Key::Character(s) = &event.logical_key {
                if s.eq_ignore_ascii_case("v") {
                    if let Some(clip) = paste_text() {
                        let clean = clip.replace(['\r', '\n'], " ");
                        self.ui.search.query.push_str(&clean);
                        self.ui.search.active_idx = 0;
                        self.refresh_search();
                        self.request_redraw();
                    }
                    return;
                }
            }
        }

        match &event.logical_key {
            Key::Named(NamedKey::Escape) => {
                self.ui.search.open = false;
                self.ui.search.matches.clear();
            }
            Key::Named(NamedKey::Enter) => {
                self.step_search(if shift { -1 } else { 1 });
            }
            Key::Named(NamedKey::ArrowDown) => self.step_search(1),
            Key::Named(NamedKey::ArrowUp) => self.step_search(-1),
            Key::Named(NamedKey::Backspace) => {
                self.ui.search.query.pop();
                self.ui.search.active_idx = 0;
                self.refresh_search();
            }
            Key::Named(NamedKey::Space) => {
                self.ui.search.query.push(' ');
                self.ui.search.active_idx = 0;
                self.refresh_search();
            }
            _ => {
                if self.allows_text_input() {
                    if let Some(text) = &event.text {
                        let mut changed = false;
                        for ch in text.chars() {
                            if !ch.is_control() {
                                self.ui.search.query.push(ch);
                                changed = true;
                            }
                        }
                        if changed {
                            self.ui.search.active_idx = 0;
                            self.refresh_search();
                        }
                    }
                }
            }
        }
        self.request_redraw();
    }

    fn handle_key(&mut self, event: KeyEvent) {
        if event.state != ElementState::Pressed {
            return;
        }
        self.ui.toast = None;
        // Sending, cancelling or clearing the prompt ends the pasted image preview
        let ends_prompt = match &event.logical_key {
            Key::Named(NamedKey::Enter) => !self.modifiers.shift_key(),
            Key::Named(NamedKey::Escape) => true,
            Key::Character(s) => self.modifiers.control_key() && s.eq_ignore_ascii_case("c"),
            _ => false,
        };
        if ends_prompt && self.ui.image_preview.take().is_some() {
            self.request_redraw();
        }
        // Typing dismisses the header menu; Escape does only that
        if std::mem::take(&mut self.ui.header_menu_open) {
            self.request_redraw();
            if matches!(event.logical_key, Key::Named(NamedKey::Escape)) {
                return;
            }
        }

        let ctrl = self.modifiers.control_key();
        let shift = self.modifiers.shift_key();
        let primary = self.primary_modifier();
        let is_passthrough = self
            .sessions
            .active()
            .is_some_and(|s| s.effective_passthrough());
        let allow_unshifted_shortcut =
            allows_unshifted_primary_shortcut(is_passthrough, cfg!(target_os = "macos"), shift);

        // Global overlay toggles: Ctrl+, (Settings), Ctrl+K (Snippets), Ctrl+F (Search), Ctrl+Shift+D (Split)
        if primary {
            if let Key::Character(s) = &event.logical_key {
                if s == "," {
                    self.ui.picker_open = false;
                    self.ui.search.open = false;
                    self.ui.palette.open = false;
                    self.ui.history_modal.open = false;
                    self.ui.ports.open = false;
                    self.ui.settings.open = !self.ui.settings.open;
                    self.ui.settings.focused_field = None;
                    if self.ui.settings.open {
                        self.ui
                            .settings
                            .sync_from_config(&self.config, self.user.accent);
                    }
                    self.request_redraw();
                    return;
                }
                if allow_unshifted_shortcut
                    && s.eq_ignore_ascii_case("b")
                    && !self.ui.settings.open
                {
                    self.toggle_sidebar();
                    self.request_redraw();
                    return;
                }
                if allow_unshifted_shortcut
                    && s.eq_ignore_ascii_case("r")
                    && !self.ui.settings.open
                {
                    self.ui.picker_open = false;
                    self.ui.palette.open = false;
                    self.ui.ports.open = false;
                    self.ui.search.open = false;
                    self.ui.history_modal.open = !self.ui.history_modal.open;
                    self.ui.history_modal.query.clear();
                    self.ui.history_modal.selected = 0;
                    self.request_redraw();
                    return;
                }
                if allow_unshifted_shortcut && s.eq_ignore_ascii_case("k") && !self.ui.settings.open
                {
                    self.ui.picker_open = false;
                    self.ui.search.open = false;
                    self.ui.history_modal.open = false;
                    self.ui.ports.open = false;
                    self.toggle_palette();
                    self.request_redraw();
                    return;
                }
                if allow_unshifted_shortcut
                    && s.eq_ignore_ascii_case("f")
                    && !self.ui.settings.open
                    && !self.ui.palette.open
                {
                    self.ui.picker_open = false;
                    self.ui.history_modal.open = false;
                    self.ui.ports.open = false;
                    self.ui.search.open = !self.ui.search.open;
                    if self.ui.search.open {
                        self.refresh_search();
                    } else {
                        self.ui.search.matches.clear();
                    }
                    self.request_redraw();
                    return;
                }
                if shift && s.eq_ignore_ascii_case("o") && !self.ui.settings.open {
                    self.ui.picker_open = false;
                    self.ui.palette.open = false;
                    self.ui.search.open = false;
                    self.ui.history_modal.open = false;
                    self.ui.ports.open = !self.ui.ports.open;
                    if self.ui.ports.open {
                        self.refresh_ports_async();
                    }
                    self.request_redraw();
                    return;
                }
                if shift && s.eq_ignore_ascii_case("d") && !self.ui.settings.open {
                    self.toggle_split();
                    self.request_redraw();
                    return;
                }
                if shift && s.eq_ignore_ascii_case("g") && !self.ui.settings.open {
                    self.toggle_diff_panel();
                    self.request_redraw();
                    return;
                }
            }
        }

        if self.ui.settings.open {
            self.handle_settings_key(event);
            return;
        }
        if self.ui.history_modal.open {
            self.handle_history_modal_key(event);
            return;
        }
        if self.ui.ports.open {
            if matches!(event.logical_key, Key::Named(NamedKey::Escape)) {
                self.ui.ports.open = false;
                self.request_redraw();
            }
            return;
        }
        if self.ui.palette.open {
            self.handle_palette_key(event);
            return;
        }
        if self.ui.search.open {
            self.handle_search_key(event);
            return;
        }
        if self.ui.picker_open {
            let count = self.shells.len();
            match &event.logical_key {
                Key::Named(NamedKey::Escape) => {
                    self.ui.picker_open = false;
                }
                Key::Named(NamedKey::ArrowDown) if count > 0 => {
                    self.ui.picker_selected = (self.ui.picker_selected + 1) % count;
                }
                Key::Named(NamedKey::ArrowUp) if count > 0 => {
                    self.ui.picker_selected = if self.ui.picker_selected == 0 {
                        count - 1
                    } else {
                        self.ui.picker_selected - 1
                    };
                }
                Key::Named(NamedKey::Enter) if count > 0 => {
                    let idx = self.ui.picker_selected.min(count - 1);
                    self.ui.picker_open = false;
                    if let Some(sh) = self.shells.get(idx).cloned() {
                        if self.sessions.spawn_session(sh).is_ok() {
                            if let Some(sess) = self.sessions.active_mut() {
                                sess.input.seed_history(self.history.recent_commands(200));
                            }
                            self.recompute_layout();
                            self.save_workspace_state();
                        }
                    }
                }
                _ => {}
            }
            self.request_redraw();
            return;
        }

        // Inline session rename mode (double-click or F2) with full Shift+Home/End/Arrows & Ctrl+A
        if let Some((idx, mut draft)) = self.ui.renaming_session.take() {
            if primary {
                match &event.logical_key {
                    Key::Character(s) if s.eq_ignore_ascii_case("a") => {
                        draft.select_all();
                        self.ui.renaming_session = Some((idx, draft));
                        self.request_redraw();
                        return;
                    }
                    Key::Character(s) if s.eq_ignore_ascii_case("c") => {
                        if let Some(sel) = draft.selected_text() {
                            copy_text(sel);
                        }
                        self.ui.renaming_session = Some((idx, draft));
                        self.request_redraw();
                        return;
                    }
                    Key::Character(s) if s.eq_ignore_ascii_case("v") => {
                        if let Some(clip) = paste_text() {
                            let clean = sanitize_rename_paste(&clip, &draft);
                            draft.insert_str(&clean);
                        }
                        self.ui.renaming_session = Some((idx, draft));
                        self.request_redraw();
                        return;
                    }
                    _ => {}
                }
            }
            match &event.logical_key {
                Key::Named(NamedKey::Escape) => {
                    self.request_redraw();
                    return;
                }
                Key::Named(NamedKey::Enter) => {
                    self.sessions.rename(idx, draft.text());
                    self.save_workspace_state();
                    self.request_redraw();
                    return;
                }
                Key::Named(NamedKey::Backspace) => {
                    draft.backspace();
                    self.ui.renaming_session = Some((idx, draft));
                    self.request_redraw();
                    return;
                }
                Key::Named(NamedKey::Delete) => {
                    draft.delete();
                    self.ui.renaming_session = Some((idx, draft));
                    self.request_redraw();
                    return;
                }
                Key::Named(NamedKey::ArrowLeft) => {
                    draft.move_left_with_select(shift);
                    self.ui.renaming_session = Some((idx, draft));
                    self.request_redraw();
                    return;
                }
                Key::Named(NamedKey::ArrowRight) => {
                    draft.move_right_with_select(shift);
                    self.ui.renaming_session = Some((idx, draft));
                    self.request_redraw();
                    return;
                }
                Key::Named(NamedKey::Home) => {
                    draft.move_home_with_select(shift);
                    self.ui.renaming_session = Some((idx, draft));
                    self.request_redraw();
                    return;
                }
                Key::Named(NamedKey::End) => {
                    draft.move_end_with_select(shift);
                    self.ui.renaming_session = Some((idx, draft));
                    self.request_redraw();
                    return;
                }
                Key::Named(NamedKey::Space) => {
                    if draft.text().chars().count() < 32 || draft.selected_range().is_some() {
                        draft.insert_char(' ');
                    }
                    self.ui.renaming_session = Some((idx, draft));
                    self.request_redraw();
                    return;
                }
                _ => {
                    if self.allows_text_input() {
                        if let Some(text) = &event.text {
                            for ch in text.chars() {
                                if !ch.is_control()
                                    && (draft.text().chars().count() < 32
                                        || draft.selected_range().is_some())
                                {
                                    draft.insert_char(ch);
                                }
                            }
                        }
                    }
                    self.ui.renaming_session = Some((idx, draft));
                    self.request_redraw();
                    return;
                }
            }
        }

        // F2 starts inline rename of active session (auto-expanding sidebar so it's visible)
        if matches!(event.logical_key, Key::Named(NamedKey::F2)) {
            if !self.ui.sidebar_visible {
                self.toggle_sidebar();
            }
            if self.layout.sidebar.w > 0 {
                let idx = self.sessions.active_index();
                if let Some(title) = self.sessions.get(idx).map(|s| s.title.clone()) {
                    let mut edit = InputBar::new();
                    edit.set_text(title);
                    self.ui.renaming_session = Some((idx, edit));
                    self.request_redraw();
                    return;
                }
            }
        }

        if self.handle_acp_key(&event) {
            return;
        }

        // Global shortcuts
        if primary {
            match &event.logical_key {
                Key::Character(s) if s.eq_ignore_ascii_case("a") => {
                    if let Some(sess) = self.sessions.active_mut() {
                        if !sess.effective_passthrough() {
                            sess.input.select_all();
                            self.request_redraw();
                            return;
                        }
                    }
                }
                Key::Character(s) if s == "+" || s == "=" => {
                    self.adjust_font_size(1.0);
                    self.request_redraw();
                    return;
                }
                Key::Character(s) if s == "-" || s == "_" => {
                    self.adjust_font_size(-1.0);
                    self.request_redraw();
                    return;
                }
                Key::Character(s) if s == "0" => {
                    self.reset_font_size();
                    self.request_redraw();
                    return;
                }
                Key::Character(s) if s.eq_ignore_ascii_case("v") => {
                    if has_only_image() {
                        self.paste_image();
                    } else if let Some(clip) = paste_text() {
                        if let Some(sess) = self.sessions.active_mut() {
                            if sess.effective_passthrough() {
                                let payload = encode_passthrough_paste(
                                    &clip,
                                    sess.grid.bracketed_paste_enabled(),
                                );
                                if !payload.is_empty() {
                                    sess.write_bytes(&payload);
                                }
                            } else {
                                let single_line =
                                    clip.replace("\r\n", " ").replace(['\r', '\n'], " ");
                                sess.input.insert_str(&single_line);
                                self.ui.suggestion_selected = 0;
                            }
                        }
                        self.request_redraw();
                    }
                    return;
                }
                Key::Character(s) if s.eq_ignore_ascii_case("c") => {
                    // 1. Copy Velt Input bar selection if present
                    if let Some(sess) = self.sessions.active() {
                        if !sess.effective_passthrough() {
                            if let Some(sel) = sess.input.selected_text() {
                                if copy_text(sel) {
                                    self.ui.toast = Some("Copied input selection!".to_string());
                                }
                                self.request_redraw();
                                return;
                            }
                        }
                    }
                    // 2. Copy terminal viewport drag selection if present
                    if let (Some(a), Some(b)) = (self.ui.selection_start, self.ui.selection_end) {
                        if a != b {
                            if let Some(sess) = self.sessions.active() {
                                let text = sess.grid.extract_abs_selection(a, b);
                                if copy_text(&text) {
                                    self.ui.toast =
                                        Some("Copied selection to clipboard!".to_string());
                                }
                            }
                            self.ui.clear_selection();
                            self.request_redraw();
                            return;
                        }
                    }
                    if shift {
                        if let Some(sess) = self.sessions.active() {
                            if let Some(last_idx) = sess.blocks.len().checked_sub(1) {
                                if let Some(text) = sess.block_output_text(last_idx) {
                                    if copy_text(&text) {
                                        self.ui.toast =
                                            Some("Copied last block output!".to_string());
                                    }
                                }
                            }
                        }
                        self.request_redraw();
                        return;
                    }
                    if let Some(sess) = self.sessions.active_mut() {
                        sess.write_bytes(&[0x03]);
                    }
                    self.request_redraw();
                    return;
                }
                Key::Character(s) if shift && s.eq_ignore_ascii_case("t") => {
                    self.ui.picker_open = false;
                    let recent = self.history.recent_commands(200);
                    if self.sessions.duplicate_active(&recent).is_ok() {
                        self.recompute_layout();
                        self.ui.toast = Some("Duplicated session in same folder!".to_string());
                        self.save_workspace_state();
                    }
                    self.request_redraw();
                    return;
                }
                Key::Character(s) if allow_unshifted_shortcut && s.eq_ignore_ascii_case("t") => {
                    if !self.ui.picker_open && !self.ui.sidebar_visible {
                        self.toggle_sidebar();
                    }
                    if self.layout.sidebar.w > 0 || self.ui.picker_open {
                        self.ui.picker_open = !self.ui.picker_open;
                        self.ui.picker_selected = 0;
                    }
                    self.request_redraw();
                    return;
                }
                Key::Character(s) if allow_unshifted_shortcut && s.eq_ignore_ascii_case("w") => {
                    self.sessions.close_active();
                    self.save_workspace_state();
                    self.recompute_layout();
                    self.ui.suggestion_selected = 0;
                    self.ui.clear_selection();
                    self.request_redraw();
                    return;
                }
                Key::Character(s) if shift && s.eq_ignore_ascii_case("p") => {
                    if let Some(sess) = self.sessions.active_mut() {
                        sess.input.passthrough = !sess.input.passthrough;
                    }
                    self.request_redraw();
                    return;
                }
                Key::Named(NamedKey::Tab) => {
                    self.sessions.select_next();
                    self.recompute_layout();
                    self.ui.suggestion_selected = 0;
                    self.ui.clear_selection();
                    self.request_redraw();
                    return;
                }
                Key::Character(s) if s.len() == 1 => {
                    if let Some(digit) = s.chars().next().and_then(|c| c.to_digit(10)) {
                        if (1..=9).contains(&digit) {
                            self.sessions.select((digit - 1) as usize);
                            self.recompute_layout();
                            self.ui.suggestion_selected = 0;
                            self.ui.clear_selection();
                            self.request_redraw();
                            return;
                        }
                    }
                }
                _ => {}
            }
        }

        if ctrl && !shift {
            if let Key::Character(s) = &event.logical_key {
                if s.eq_ignore_ascii_case("u") {
                    if let Some(sess) = self.sessions.active_mut() {
                        if !sess.effective_passthrough() {
                            sess.input.clear();
                            self.ui.suggestion_selected = 0;
                            self.request_redraw();
                            return;
                        }
                    }
                }
                if s.eq_ignore_ascii_case("n") {
                    let (suggestions, _) = self.current_suggestions();
                    if !suggestions.is_empty() {
                        self.ui.suggestion_selected =
                            (self.ui.suggestion_selected + 1) % suggestions.len();
                        self.ui.suggestion_navigated = true;
                        self.request_redraw();
                        return;
                    }
                }
                if s.eq_ignore_ascii_case("p") {
                    let (suggestions, _) = self.current_suggestions();
                    if !suggestions.is_empty() {
                        self.ui.suggestion_selected = if self.ui.suggestion_selected == 0 {
                            suggestions.len() - 1
                        } else {
                            self.ui.suggestion_selected - 1
                        };
                        self.ui.suggestion_navigated = true;
                        self.request_redraw();
                        return;
                    }
                }
            }
        }

        if event.logical_key == Key::Named(NamedKey::Tab) && !self.folder_ready_for_tab() {
            self.ui.toast = Some("Still reading that folder...".to_string());
            self.request_redraw();
            return;
        }
        let (suggestions, ghost_suffix) = self.current_suggestions();

        let Some(sess) = self.sessions.active_mut() else {
            return;
        };

        if let Key::Named(named) = event.logical_key {
            if let Some(action) = resolve_scroll_action(
                named,
                sess.effective_passthrough(),
                sess.grid.is_alt_screen(),
                primary,
                shift,
            ) {
                match action {
                    ScrollAction::PageUp => sess.scroll_page_up(),
                    ScrollAction::PageDown => sess.scroll_page_down(),
                    ScrollAction::Top => sess.scroll_to_top(),
                    ScrollAction::Bottom => sess.scroll_to_bottom(),
                }
                self.request_redraw();
                return;
            }
        }

        if sess.effective_passthrough() {
            sess.scroll_offset = 0;
            self.ui.clear_selection();
            let alt = self.modifiers.alt_key();
            if ctrl && !alt {
                if let Key::Character(s) = &event.logical_key {
                    if let Some(ch) = s.chars().next() {
                        let lower = ch.to_ascii_lowercase();
                        if lower.is_ascii_lowercase() {
                            let ctrl_byte = (lower as u8) - b'a' + 1;
                            sess.write_bytes(&[ctrl_byte]);
                            self.request_redraw();
                            return;
                        }
                    }
                }
            }
            if alt && !ctrl {
                // On Windows/Linux, Alt (without Ctrl/AltGr) is always a Meta shortcut.
                // On macOS, only treat Option as Meta when no composed symbol text was produced.
                let use_alt_meta = !cfg!(target_os = "macos") || event.text.is_none();
                if use_alt_meta {
                    if let Key::Character(s) = &event.logical_key {
                        if let Some(ch) = s.chars().next() {
                            if ch.is_ascii_graphic() {
                                let seq = encode_passthrough_alt_char(
                                    ch,
                                    shift,
                                    sess.grid.kitty_keyboard_enabled(),
                                );
                                sess.write_bytes(&seq);
                                self.request_redraw();
                                return;
                            }
                        }
                    }
                }
            }
            match &event.logical_key {
                Key::Named(NamedKey::Enter) => {
                    if shift {
                        // Shift+Enter inserts a newline in Claude Code, agy, Codex & modern TUIs
                        if sess.grid.kitty_keyboard_enabled() {
                            sess.write_bytes(b"\x1b[13;2u");
                        } else if sess.grid.modify_other_keys_level() >= 1 {
                            sess.write_bytes(b"\x1b[27;2;13~");
                        } else {
                            sess.write_bytes(b"\x1b\r");
                        }
                    } else if alt {
                        if sess.grid.kitty_keyboard_enabled() {
                            sess.write_bytes(b"\x1b[13;3u");
                        } else {
                            sess.write_bytes(b"\x1b\r");
                        }
                    } else if ctrl {
                        if sess.grid.kitty_keyboard_enabled() {
                            sess.write_bytes(b"\x1b[13;5u");
                        } else if sess.grid.modify_other_keys_level() >= 1 {
                            sess.write_bytes(b"\x1b[27;5;13~");
                        } else {
                            sess.write_bytes(b"\n");
                        }
                    } else {
                        sess.write_bytes(b"\r");
                    }
                }
                Key::Named(NamedKey::Tab) => {
                    if shift {
                        // BackTab / Shift+Tab (used by Claude Code, agy & TUIs to switch modes)
                        sess.write_bytes(b"\x1b[Z");
                    } else {
                        sess.write_bytes(b"\t");
                    }
                }
                Key::Named(NamedKey::Escape) => sess.write_bytes(&[0x1b]),
                Key::Named(named) => {
                    if let Some(seq) = encode_passthrough_nav_key_with_mode(
                        *named,
                        alt && !ctrl,
                        ctrl && !alt,
                        sess.grid.app_cursor_keys(),
                    ) {
                        sess.write_bytes(seq);
                    } else if let Some(text) = &event.text {
                        sess.write_bytes(text.as_bytes());
                    }
                }
                _ => {
                    if let Some(text) = &event.text {
                        sess.write_bytes(text.as_bytes());
                    }
                }
            }
            self.request_redraw();
            return;
        }

        match &event.logical_key {
            Key::Named(NamedKey::Enter) => {
                // If the user navigated the completion popup with Up/Down, Enter selects AND runs it directly!
                if self.ui.suggestion_navigated && !suggestions.is_empty() {
                    let sel_idx = self
                        .ui
                        .suggestion_selected
                        .min(suggestions.len().saturating_sub(1));
                    if let Some(sug) = suggestions.get(sel_idx) {
                        sess.input.set_text(sug.replacement.clone());
                    }
                }
                let cmd = sess.input.submit();
                let badge = sess.shell.badge.clone();
                sess.submit_command(&cmd, self.user.accent);
                self.history.record(&cmd, &badge);
                self.ui.suggestion_selected = 0;
                self.ui.suggestion_navigated = false;
                self.ui.clear_selection();
            }
            Key::Named(NamedKey::Tab) => {
                let path_items: Vec<CompletionItem> = suggestions
                    .iter()
                    .filter(|s| {
                        matches!(s.kind, CompletionKind::Directory | CompletionKind::File)
                    })
                    .cloned()
                    .collect();

                if path_items.len() > 1
                    && !self.ui.suggestion_navigated
                    && self.ui.suggestion_selected == 0
                {
                    if let Some(lcp) = longest_common_prefix(&path_items) {
                        if lcp.len() > sess.input.text().len() {
                            sess.input.set_text(lcp);
                            self.ui.suggestion_selected = 0;
                            self.ui.suggestion_navigated = false;
                            self.request_redraw();
                            return;
                        }
                    }
                }

                if !suggestions.is_empty() {
                    let sel_idx = self
                        .ui
                        .suggestion_selected
                        .min(suggestions.len().saturating_sub(1));
                    let target = &suggestions[sel_idx].replacement;
                    if target.eq_ignore_ascii_case(sess.input.text()) && suggestions.len() > 1 {
                        let next = (sel_idx + 1) % suggestions.len();
                        sess.input.set_text(suggestions[next].replacement.clone());
                        self.ui.suggestion_selected = next;
                        self.ui.suggestion_navigated = true;
                    } else {
                        sess.input.set_text(target.clone());
                        self.ui.suggestion_selected = 0;
                        self.ui.suggestion_navigated = false;
                    }
                } else if let Some(ghost) = ghost_suffix {
                    sess.input.insert_str(&ghost);
                    self.ui.suggestion_selected = 0;
                    self.ui.suggestion_navigated = false;
                }
            }
            Key::Named(NamedKey::ArrowRight) => {
                if !shift && sess.input.is_cursor_at_end() {
                    if let Some(ghost) = ghost_suffix {
                        sess.input.insert_str(&ghost);
                        self.ui.suggestion_selected = 0;
                        self.ui.suggestion_navigated = false;
                    }
                } else {
                    sess.input.move_right_with_select(shift);
                }
            }
            Key::Named(NamedKey::Backspace) => {
                sess.input.backspace();
                self.ui.suggestion_selected = 0;
                self.ui.suggestion_navigated = false;
            }
            Key::Named(NamedKey::Delete) => {
                sess.input.delete();
                self.ui.suggestion_selected = 0;
                self.ui.suggestion_navigated = false;
            }
            Key::Named(NamedKey::ArrowLeft) => sess.input.move_left_with_select(shift),
            Key::Named(NamedKey::Home) => sess.input.move_home_with_select(shift),
            Key::Named(NamedKey::End) => sess.input.move_end_with_select(shift),
            Key::Named(NamedKey::ArrowUp) => {
                if !suggestions.is_empty() {
                    self.ui.suggestion_selected = if self.ui.suggestion_selected == 0 {
                        suggestions.len() - 1
                    } else {
                        self.ui.suggestion_selected - 1
                    };
                    self.ui.suggestion_navigated = true;
                } else {
                    sess.input.history_prev();
                    self.ui.suggestion_selected = 0;
                    self.ui.suggestion_navigated = false;
                }
            }
            Key::Named(NamedKey::ArrowDown) => {
                if !suggestions.is_empty() {
                    self.ui.suggestion_selected =
                        (self.ui.suggestion_selected + 1) % suggestions.len();
                    self.ui.suggestion_navigated = true;
                } else {
                    sess.input.history_next();
                    self.ui.suggestion_selected = 0;
                    self.ui.suggestion_navigated = false;
                }
            }
            Key::Named(NamedKey::Escape) => {
                self.ui.picker_open = false;
                self.ui.suggestion_selected = 0;
                self.ui.suggestion_navigated = false;
                self.ui.clear_selection();
                sess.input.clear();
            }
            Key::Named(NamedKey::Space) => {
                sess.input.insert_char(' ');
                self.ui.suggestion_selected = 0;
                self.ui.suggestion_navigated = false;
            }
            _ => {
                if allows_text_input_for_modifiers(self.modifiers) {
                    if let Some(text) = &event.text {
                        for ch in text.chars() {
                            if !ch.is_control() {
                                sess.input.insert_char(ch);
                                self.ui.suggestion_selected = 0;
                                self.ui.suggestion_navigated = false;
                            }
                        }
                    }
                }
            }
        }
        self.request_redraw();
    }

    /// Gives a folder still being read a moment to arrive. Returns `false` if a path is being
    /// completed and its folder is unknown, because `Tab` would insert something unrelated.
    fn folder_ready_for_tab(&mut self) -> bool {
        let Some(dir) = self.suggestion_dir() else {
            return true;
        };
        self.keep_selected_suggestion(|app| {
            app.listings.refresh(&dir, TAB_LOOKUP_WAIT);
            if app.listings.get(&dir).is_none() {
                app.listings.wait_for(&dir, TAB_LOOKUP_WAIT);
            }
        });
        let completing_path = self
            .completing_session()
            .is_some_and(|s| is_completing_path(s.input.text()));
        !completing_path || self.listings.get(&dir).is_some()
    }

    /// Switches to the session whose desktop notification was clicked to focus Velt.
    fn show_clicked_notification_session(&mut self) {
        let handoff = my_warp::notify::take_activation_handoff(&std::env::temp_dir(), std::process::id());
        if handoff.is_some_and(|id| self.sessions.select_by_id(id)) {
            self.recompute_layout();
            self.ui.suggestion_selected = 0;
            self.ui.clear_selection();
            self.request_redraw();
        }
    }

    fn dispatch_pending_notifications(&mut self) {
        let notifications = self.sessions.take_notifications();
        if !self.window_focused {
            for (session_id, notif) in notifications {
                send_desktop_notification(&notif.title, &notif.body, Some(session_id));
            }
        }
    }

    fn redraw(&mut self) {
        if self.sessions.poll_all() {
            self.mark_workspace_changed();
        }
        self.dispatch_pending_notifications();
        let (_, acp_more) = self.poll_acp_sessions();
        if acp_more {
            let _ = self.proxy.send_event(());
        }
        self.poll_plugin_usage();
        self.poll_ports();
        self.poll_diff();
        self.poll_updates();
        self.poll_disk_lookups();
        let in_sync = self
            .sessions
            .active()
            .is_some_and(|s| s.grid.is_sync_output());
        if in_sync {
            let started = *self.sync_output_since.get_or_insert_with(Instant::now);
            if started.elapsed() < Duration::from_millis(150) {
                return;
            }
        } else {
            self.sync_output_since = None;
        }
        if let Some(dir) = self.suggestion_dir() {
            self.keep_selected_suggestion(|app| app.listings.refresh(&dir, LOOKUP_WAIT));
        }
        let (suggestions, ghost_suffix) = self.current_suggestions();
        if !suggestions.is_empty() && self.ui.suggestion_selected >= suggestions.len() {
            self.ui.suggestion_selected = 0;
        }
        let Some(ref mut surface) = self.surface else {
            return;
        };
        if let Ok(mut buffer) = surface.buffer_mut() {
            render_app(
                &mut buffer,
                self.phys_width,
                self.phys_height,
                self.scale_factor as f32,
                &self.layout,
                &mut self.font,
                &self.theme,
                &self.user,
                &self.shells,
                &self.sessions,
                &self.ui,
                &suggestions,
                ghost_suffix.as_deref(),
                &self.config,
                &self.snippets,
                &self.history,
                &self.agent_usage,
            );
            let _ = buffer.present();
        }
    }
}

impl ApplicationHandler<()> for App {
    /// Refreshes the sidebar's agent status. A finished turn sends no output, so the loop wakes
    /// on a timer while an agent works to notice the silence, and more slowly while one may be
    /// starting or running idle.
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        let (changed, working) = self.sessions.tick_agents(now, self.window_focused);
        if changed {
            self.dispatch_pending_notifications();
        }
        // A working agent's dot pulses; redraw only when the pulse flips, since every redraw
        // comes back through here
        let pulse = working && agent_pulse_on(now);
        if changed || pulse != std::mem::replace(&mut self.agent_pulse, pulse) {
            self.request_redraw();
        }
        let agent_tick = self.sessions.agent_tick_interval().map(|i| now + i);
        let save_due = self.workspace.as_mut().and_then(|store| {
            store.tick(now, || self.sessions.to_snapshot());
            store.next_due()
        });
        event_loop.set_control_flow(match agent_tick.into_iter().chain(save_due).min() {
            Some(at) => ControlFlow::WaitUntil(at),
            None => ControlFlow::Wait,
        });
    }

    /// Runs on every orderly exit, including `Cmd+Q` on macOS, which never asks the window to
    /// close.
    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        let _ = self.save_workspace_now();
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let mut attrs = Window::default_attributes()
            .with_title(format!("Velt — {}@{}", self.user.username, self.user.hostname))
            .with_inner_size(LogicalSize::new(1120.0, 720.0))
            .with_min_inner_size(LogicalSize::new(640.0, 400.0));
        if let Ok(icon) = Icon::from_rgba(build_app_icon_rgba(self.user.accent), 32, 32) {
            attrs = attrs.with_window_icon(Some(icon));
        }

        let window = Rc::new(
            event_loop
                .create_window(attrs)
                .expect("failed to create window"),
        );
        #[cfg(windows)]
        if let Ok(RawWindowHandle::Win32(handle)) = window.window_handle().map(|h| h.as_raw()) {
            my_warp::session_end::close_on_session_end(handle.hwnd.get());
        }
        let context = Context::new(window.clone()).expect("failed to create softbuffer context");
        let mut surface =
            Surface::new(&context, window.clone()).expect("failed to create softbuffer surface");

        self.scale_factor = window.scale_factor().max(1.0);
        self.font.set_scale_factor(self.scale_factor as f32);
        let size = window.inner_size();
        if let (Some(w), Some(h)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) {
            self.phys_width = size.width;
            self.phys_height = size.height;
            let _ = surface.resize(w, h);
            let (lw, lh) =
                Self::logical_size_from_physical(size.width, size.height, self.scale_factor);
            self.layout = self.compute_layout(lw, lh);
            self.resize_sessions_for_current_layout();
        }

        window.request_redraw();
        self.window = Some(window);
        self._context = Some(context);
        self.surface = Some(surface);
        let _ = self.proxy.send_event(());
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, _event: ()) {
        let sess_changed = self.sessions.poll_all();
        self.dispatch_pending_notifications();
        let (acp_changed, acp_more) = self.poll_acp_sessions();
        if acp_more {
            let _ = self.proxy.send_event(());
        }
        let plugin_changed = self.poll_plugin_usage();
        let ports_changed = self.poll_ports();
        let diff_changed = self.poll_diff();
        let updates_changed = self.poll_updates();
        let lookups_changed = self.poll_disk_lookups();
        let save_failed = self.poll_workspace_save();
        if sess_changed {
            self.mark_workspace_changed();
        }
        if self.sessions.take_command_finished() {
            self.invalidate_disk_lookups();
            self.refresh_diff_status_async();
        } else if sess_changed {
            self.sync_diff_cwd();
        }
        if sess_changed
            || acp_changed
            || plugin_changed
            || ports_changed
            || diff_changed
            || updates_changed
            || lookups_changed
            || save_failed
        {
            if sess_changed && self.ui.search.open {
                self.refresh_search();
            }
            let in_sync = self
                .sessions
                .active()
                .is_some_and(|s| s.grid.is_sync_output());
            if !in_sync
                || acp_changed
                || plugin_changed
                || ports_changed
                || diff_changed
                || updates_changed
                || lookups_changed
                || save_failed
            {
                self.request_redraw();
            }
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => self.close_window(event_loop),
            WindowEvent::Focused(focused) => {
                self.window_focused = focused;
                if focused {
                    // Files may have changed in an editor while Velt was in the background
                    self.invalidate_disk_lookups();
                    self.refresh_diff_status_async();
                    self.show_clicked_notification_session();
                }
            }
            WindowEvent::Resized(size) => self.handle_resize(size.width, size.height),
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                self.handle_scale_factor_changed(scale_factor);
            }
            WindowEvent::ModifiersChanged(m) => self.modifiers = m.state(),
            WindowEvent::CursorMoved { position, .. } => {
                let s = self.scale_factor.max(1.0);
                self.cursor_pos = (
                    (position.x / s).max(0.0) as u32,
                    (position.y / s).max(0.0) as u32,
                );
                if let Some(handle) = self.ui.resizing {
                    match handle {
                        ResizeHandle::Sidebar => {
                            self.ui.sidebar_width = self.cursor_pos.0;
                        }
                        ResizeHandle::AcpPanel => {
                            self.ui.acp_width =
                                Some(self.layout.width.saturating_sub(self.cursor_pos.0));
                        }
                        ResizeHandle::DiffPanel => {
                            self.ui.diff.width =
                                Some(self.layout.width.saturating_sub(self.cursor_pos.0));
                        }
                    }
                    self.layout = self.compute_layout(self.layout.width, self.layout.height);
                    if let Some(ref w) = self.window {
                        w.set_cursor(CursorIcon::EwResize);
                    }
                    self.request_redraw();
                    return;
                }
                if self.mouse_grab.is_some() {
                    self.drag_mouse_grab();
                    return;
                }
                if self.ui.acp_selecting {
                    self.drag_acp_selection();
                    return;
                }
                if self.ui.selecting {
                    let active_vp = self.active_pane_rect();
                    let pointer_cell = Layout::pixel_to_cell_in(
                        active_vp,
                        self.cursor_pos.0,
                        self.cursor_pos.1,
                        self.font.cell_w,
                        self.font.cell_h,
                    );
                    if let Some(sess) = self.sessions.active() {
                        if update_drag_selection(
                            &mut self.ui,
                            &sess.grid,
                            sess.scroll_offset,
                            pointer_cell,
                        ) {
                            self.request_redraw();
                        }
                    }
                    return;
                }
                let (suggestions, _) = self.current_suggestions();
                let hit = self.hit_test_all(self.cursor_pos.0, self.cursor_pos.1, suggestions.len());
                let link_changed = self.update_hovered_link(hit);
                if let Some(ref w) = self.window {
                    let icon = match hit {
                        HitTarget::ResizeSidebar
                        | HitTarget::ResizeAcp
                        | HitTarget::ResizeDiffPanel => CursorIcon::EwResize,
                        HitTarget::DiffToggle
                        | HitTarget::DiffClose
                        | HitTarget::DiffRefresh
                        | HitTarget::DiffFileRow(_) => CursorIcon::Pointer,
                        _ => CursorIcon::Default,
                    };
                    w.set_cursor(icon);
                }
                if hit != self.ui.hovered || link_changed {
                    self.ui.hovered = hit;
                    self.request_redraw();
                }
            }
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Left,
                ..
            } => self.handle_mouse_down(),
            WindowEvent::MouseInput {
                state: ElementState::Released,
                button: MouseButton::Left,
                ..
            } => self.handle_mouse_up(),
            WindowEvent::MouseWheel { delta, phase, .. } => {
                let lines = self.wheel_scroll.push(
                    delta,
                    phase,
                    self.scale_factor,
                    self.font.cell_h,
                );
                if lines == 0 {
                    return;
                }
                if self.is_acp_open()
                    && self
                        .layout
                        .acp_panel
                        .is_some_and(|p| p.contains(self.cursor_pos.0, self.cursor_pos.1))
                {
                    if let Some(sess) = self.sessions.active_mut() {
                        if lines > 0 {
                            sess.acp.scroll = sess.acp.scroll.saturating_add(lines as usize);
                        } else {
                            sess.acp.scroll =
                                sess.acp.scroll.saturating_sub(lines.unsigned_abs() as usize);
                        }
                        self.request_redraw();
                    }
                    return;
                }
                if self.ui.diff.open
                    && !self.is_acp_open()
                    && self
                        .layout
                        .diff_panel
                        .is_some_and(|p| p.contains(self.cursor_pos.0, self.cursor_pos.1))
                {
                    if let Some(list_r) = self.layout.diff_file_list_rect() {
                        if list_r.contains(self.cursor_pos.0, self.cursor_pos.1) {
                            let visible_rows =
                                (list_r.h.saturating_sub(4) / DIFF_FILE_ROW_HEIGHT) as usize;
                            let max_scroll =
                                self.ui.diff.files.len().saturating_sub(visible_rows.max(1));
                            if lines > 0 {
                                self.ui.diff.file_list_scroll =
                                    self.ui.diff.file_list_scroll.saturating_sub(lines as usize);
                            } else {
                                self.ui.diff.file_list_scroll = self
                                    .ui
                                    .diff
                                    .file_list_scroll
                                    .saturating_add(lines.unsigned_abs() as usize)
                                    .min(max_scroll);
                            }
                            self.request_redraw();
                            return;
                        }
                    }
                    let visible_lines = self
                        .layout
                        .diff_content_rect()
                        .map(|r| (r.h / DIFF_LINE_HEIGHT) as usize)
                        .unwrap_or(1);
                    let max_scroll = self
                        .ui
                        .diff
                        .diff_lines
                        .len()
                        .saturating_sub(visible_lines.max(1));
                    if lines > 0 {
                        self.ui.diff.diff_scroll =
                            self.ui.diff.diff_scroll.saturating_sub(lines as usize);
                    } else {
                        self.ui.diff.diff_scroll = self
                            .ui
                            .diff
                            .diff_scroll
                            .saturating_add(lines.unsigned_abs() as usize)
                            .min(max_scroll);
                    }
                    self.request_redraw();
                    return;
                }
                let active_vp = self.active_pane_rect();
                let pointer_cell = Layout::pixel_to_cell_in(
                    active_vp,
                    self.cursor_pos.0,
                    self.cursor_pos.1,
                    self.font.cell_w,
                    self.font.cell_h,
                );
                let (cell_row, cell_col) = pointer_cell.map_or((1, 1), |(r, c)| (r + 1, c + 1));

                if let Some(sess) = self.sessions.active_mut() {
                    let mode = resolve_wheel_forward_mode(
                        sess.grid.mouse_tracking_enabled(),
                        sess.grid.sgr_mouse_enabled(),
                        sess.grid.is_alt_screen(),
                        sess.grid.kitty_keyboard_enabled(),
                    );
                    match mode {
                        WheelForwardMode::SgrMouse => {
                            let ticks = lines.unsigned_abs().clamp(1, 5);
                            let btn = if lines > 0 { 64 } else { 65 };
                            for _ in 0..ticks {
                                let seq = format!("\x1b[<{btn};{cell_col};{cell_row}M");
                                sess.write_bytes(seq.as_bytes());
                            }
                        }
                        WheelForwardMode::X10Mouse => {
                            let ticks = lines.unsigned_abs().clamp(1, 5);
                            let btn = if lines > 0 { 64 } else { 65 };
                            let cb = (btn as u8).saturating_add(32);
                            let cx = (cell_col.min(223) as u8).saturating_add(32);
                            let cy = (cell_row.min(223) as u8).saturating_add(32);
                            for _ in 0..ticks {
                                sess.write_bytes(&[0x1b, b'[', b'M', cb, cx, cy]);
                            }
                        }
                        WheelForwardMode::AltScreenArrows => {
                            // Alternate scroll mode for classic alt-screen pagers (less, man)
                            let ticks = lines.unsigned_abs().clamp(1, 5);
                            let seq = alt_screen_scroll_arrow_seq(
                                lines > 0,
                                sess.grid.app_cursor_keys(),
                            );
                            for _ in 0..ticks {
                                sess.write_bytes(seq);
                            }
                        }
                        WheelForwardMode::Scrollback => {
                            if lines > 0 {
                                sess.scroll_up(lines as usize);
                            } else {
                                sess.scroll_down(lines.unsigned_abs() as usize);
                            }
                        }
                    }
                    update_wheel_selection(
                        &mut self.ui,
                        mode,
                        &sess.grid,
                        sess.scroll_offset,
                        pointer_cell,
                    );
                    if !self.ui.selecting {
                        let (suggestions, _) = self.current_suggestions();
                        let hit = self.hit_test_all(
                            self.cursor_pos.0,
                            self.cursor_pos.1,
                            suggestions.len(),
                        );
                        self.update_hovered_link(hit);
                    }
                    self.request_redraw();
                } else {
                    self.ui.clear_selection();
                }
            }
            WindowEvent::KeyboardInput { event, .. } => self.handle_key(event),
            WindowEvent::DroppedFile(path) => self.handle_dropped_file(path),
            WindowEvent::RedrawRequested => self.redraw(),
            _ => {}
        }
    }
}

/// Finds the suggestion the user had selected in an updated list.
fn reselect_suggestion(
    selected: Option<&CompletionItem>,
    updated: &[CompletionItem],
) -> Option<usize> {
    let selected = selected?;
    updated
        .iter()
        .position(|s| s.replacement == selected.replacement)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WheelForwardMode {
    SgrMouse,
    X10Mouse,
    AltScreenArrows,
    Scrollback,
}

fn update_drag_selection(
    ui: &mut UiState,
    grid: &TerminalGrid,
    scroll_offset: usize,
    pointer_cell: Option<(usize, usize)>,
) -> bool {
    if !ui.selecting {
        return false;
    }
    let Some((row, col)) = pointer_cell else {
        return false;
    };
    let end = Some((grid.screen_row_to_abs_line(row, scroll_offset), col));
    if ui.selection_end == end {
        return false;
    }
    ui.selection_end = end;
    true
}

fn update_wheel_selection(
    ui: &mut UiState,
    mode: WheelForwardMode,
    grid: &TerminalGrid,
    scroll_offset: usize,
    pointer_cell: Option<(usize, usize)>,
) {
    if mode == WheelForwardMode::Scrollback {
        update_drag_selection(ui, grid, scroll_offset, pointer_cell);
    } else {
        ui.clear_selection();
    }
}

/// Decides how mouse wheel events should be routed for the active session.
///
/// On Windows, inbox ConPTY (`conhost.exe`) silently drops `CSI ? 1000/1002/1003/1006 h`
/// when a fullscreen TUI emits them before enabling `ENABLE_VIRTUAL_TERMINAL_INPUT`
/// (as `pi-tui` does in `beforeTerminalStart()`), yet still forwards SGR mouse wheel
/// input (`\x1b[<64;col;rowM`) once raw mode is active. Falling back to Up/Down arrows
/// in modern alt-screen TUIs that negotiate Kitty keyboard protocol would cycle prompt
/// history instead of scrolling, so we emit SGR mouse wheel events for them on Windows.
fn resolve_wheel_forward_mode(
    mouse_tracking: bool,
    sgr_mouse: bool,
    alt_screen: bool,
    kitty_keyboard: bool,
) -> WheelForwardMode {
    if mouse_tracking {
        if sgr_mouse {
            WheelForwardMode::SgrMouse
        } else {
            WheelForwardMode::X10Mouse
        }
    } else if alt_screen {
        if cfg!(target_os = "windows") && kitty_keyboard {
            WheelForwardMode::SgrMouse
        } else {
            WheelForwardMode::AltScreenArrows
        }
    } else {
        WheelForwardMode::Scrollback
    }
}

/// Left button held inside an app that handles the mouse; `cell` is a 0-based `(row, col)`.
struct MouseGrab {
    session_id: usize,
    cell: (usize, usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MouseAction {
    Press,
    Drag,
    Release,
}

/// Mouse encoding for button events, or `None` when Velt should keep them for selection.
fn resolve_click_forward_mode(
    grid: &TerminalGrid,
    scroll_offset: usize,
) -> Option<WheelForwardMode> {
    if scroll_offset > 0 {
        return None;
    }
    let mode = resolve_wheel_forward_mode(
        grid.mouse_tracking_enabled(),
        grid.sgr_mouse_enabled(),
        grid.is_alt_screen(),
        grid.kitty_keyboard_enabled(),
    );
    matches!(mode, WheelForwardMode::SgrMouse | WheelForwardMode::X10Mouse).then_some(mode)
}

fn encode_left_button(
    action: MouseAction,
    mode: WheelForwardMode,
    (row, col): (usize, usize),
) -> Vec<u8> {
    if mode == WheelForwardMode::X10Mouse {
        let button = match action {
            MouseAction::Press => 0,
            MouseAction::Drag => 32,
            MouseAction::Release => 3,
        };
        let coord = |v: usize| (v + 1).min(223) as u8 + 32;
        return vec![0x1b, b'[', b'M', button + 32, coord(col), coord(row)];
    }
    let (button, suffix) = match action {
        MouseAction::Press => (0, 'M'),
        MouseAction::Drag => (32, 'M'),
        MouseAction::Release => (0, 'm'),
    };
    format!("\x1b[<{button};{};{}{suffix}", col + 1, row + 1).into_bytes()
}

/// 0-based `(row, col)` under the pointer, clamped to the grid when it leaves the pane.
fn clamped_pointer_cell(
    vp: Rect,
    px: u32,
    py: u32,
    cell_w: u32,
    cell_h: u32,
    cols: usize,
    rows: usize,
) -> (usize, usize) {
    let col = (px.saturating_sub(vp.x + 8) / cell_w.max(1)) as usize;
    let row = (py.saturating_sub(vp.y + 6) / cell_h.max(1)) as usize;
    (row.min(rows.saturating_sub(1)), col.min(cols.saturating_sub(1)))
}

/// Returns true when the active modifier combination is the primary shortcut modifier
/// (`Cmd` or `Ctrl` on macOS; `Ctrl` without `Alt`/AltGr on Windows and Linux).
fn primary_modifier_for_state(modifiers: ModifiersState) -> bool {
    #[cfg(target_os = "macos")]
    {
        modifiers.super_key() || modifiers.control_key()
    }
    #[cfg(not(target_os = "macos"))]
    {
        modifiers.control_key() && !modifiers.alt_key()
    }
}

/// Returns true when the active modifier combination permits inserting printable
/// `event.text` into text inputs.
///
/// On macOS, Option (`ALT`) is used to compose symbols like `@`, `#`, `~`, `|`, `\`, `[`, `]`, `{`, `}`.
/// On Windows/Linux, AltGr is reported as `CONTROL | ALT` and is also used for symbol composition.
fn allows_text_input_for_modifiers(modifiers: ModifiersState) -> bool {
    if modifiers.super_key() {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        !modifiers.control_key()
    }
    #[cfg(not(target_os = "macos"))]
    {
        (!modifiers.control_key() && !modifiers.alt_key())
            || (modifiers.control_key() && modifiers.alt_key())
    }
}

/// Encodes clipboard text for PTY paste in passthrough mode.
///
/// Normalizes CRLF/LF line endings to CR (`\r`), strips embedded bracketed-paste
/// markers, and wraps the payload atomically in `\x1b[200~ ... \x1b[201~` whenever
/// bracketed paste is enabled OR the paste spans multiple lines (important on
/// Windows ConPTY, which often swallows `CSI ? 2004 h` from CLI agents).
fn encode_passthrough_paste(text: &str, bracketed_paste_enabled: bool) -> Vec<u8> {
    if text.is_empty() {
        return Vec::new();
    }
    let normalized = text.replace("\r\n", "\r").replace('\n', "\r");
    let is_multiline = normalized.contains('\r');
    if bracketed_paste_enabled || is_multiline {
        let sanitized = normalized.replace("\x1b[200~", "").replace("\x1b[201~", "");
        let mut out = Vec::with_capacity(sanitized.len() + 12);
        out.extend_from_slice(b"\x1b[200~");
        out.extend_from_slice(sanitized.as_bytes());
        out.extend_from_slice(b"\x1b[201~");
        out
    } else {
        normalized.into_bytes()
    }
}

/// Returns true when an unshifted primary shortcut (`Ctrl+W/T/R/B/F/K`) should be
/// handled by Velt rather than forwarded to the active PTY.
///
/// On Windows/Linux (`Ctrl` is primary), plain `Ctrl+*` shortcuts yield to the PTY
/// in passthrough mode so interactive TUIs/agents (`vim`, `tmux`, `bash`, `claude`)
/// receive them; holding `Shift` still invokes the app shortcut. On macOS (`Cmd` is
/// primary), `Cmd+*` never collides with terminal `Ctrl+*`.
fn allows_unshifted_primary_shortcut(passthrough: bool, primary_is_cmd: bool, shift: bool) -> bool {
    !passthrough || primary_is_cmd || shift
}

/// Encodes `Alt+<char>` for passthrough PTY input (Meta ESC-prefix or Kitty keyboard protocol).
fn encode_passthrough_alt_char(ch: char, shift: bool, kitty_keyboard: bool) -> Vec<u8> {
    if kitty_keyboard {
        let base = if ch.is_ascii_alphabetic() {
            ch.to_ascii_lowercase() as u32
        } else {
            ch as u32
        };
        let modifier = if shift { 4 } else { 3 };
        format!("\x1b[{base};{modifier}u").into_bytes()
    } else {
        let out_ch = if shift && ch.is_ascii_lowercase() {
            ch.to_ascii_uppercase()
        } else {
            ch
        };
        let mut buf = Vec::with_capacity(1 + out_ch.len_utf8());
        buf.push(0x1b);
        let mut tmp = [0u8; 4];
        buf.extend_from_slice(out_ch.encode_utf8(&mut tmp).as_bytes());
        buf
    }
}

/// Tells whether a native Windows agent, found among the shell's `programs`, binds "paste image
/// from clipboard" to `Alt+V` rather than `Ctrl+V`. claude and pi use `Alt+V`; agy ignores it
/// under ConPTY and only attaches the image on `Ctrl+V`, which every agent uses outside Windows.
fn image_paste_uses_alt_v(programs: &[String]) -> bool {
    !programs
        .iter()
        .any(|p| matches!(p.as_str(), "agy" | "agy-cli" | "antigravity"))
}

/// Encodes the image paste key: `Alt+V` when `alt_v`, `Ctrl+V` otherwise.
fn encode_image_paste_key(alt_v: bool, kitty_keyboard: bool) -> Vec<u8> {
    if alt_v {
        encode_passthrough_alt_char('v', false, kitty_keyboard)
    } else {
        vec![0x16]
    }
}

/// Returns the Up/Down escape sequence for alt-screen wheel scroll, respecting DECCKM (`?1h`).
fn alt_screen_scroll_arrow_seq(up: bool, app_cursor_keys: bool) -> &'static [u8] {
    match (up, app_cursor_keys) {
        (true, true) => b"\x1bOA",
        (false, true) => b"\x1bOB",
        (true, false) => b"\x1b[A",
        (false, false) => b"\x1b[B",
    }
}

/// Encodes navigation/editing named keys with optional `Alt` or `Ctrl` modifiers for PTY input.
#[cfg_attr(not(test), allow(dead_code))]
fn encode_passthrough_nav_key(key: NamedKey, alt: bool, ctrl: bool) -> Option<&'static [u8]> {
    encode_passthrough_nav_key_with_mode(key, alt, ctrl, false)
}

/// Encodes navigation/editing named keys for PTY input, respecting DECCKM (`?1h`) when unmodified.
fn encode_passthrough_nav_key_with_mode(
    key: NamedKey,
    alt: bool,
    ctrl: bool,
    app_cursor_keys: bool,
) -> Option<&'static [u8]> {
    match key {
        NamedKey::Backspace => Some(if alt { b"\x1b\x7f" } else { b"\x7f" }),
        NamedKey::ArrowUp => Some(if alt {
            b"\x1b[1;3A"
        } else if ctrl {
            b"\x1b[1;5A"
        } else if app_cursor_keys {
            b"\x1bOA"
        } else {
            b"\x1b[A"
        }),
        NamedKey::ArrowDown => Some(if alt {
            b"\x1b[1;3B"
        } else if ctrl {
            b"\x1b[1;5B"
        } else if app_cursor_keys {
            b"\x1bOB"
        } else {
            b"\x1b[B"
        }),
        NamedKey::ArrowRight => Some(if alt {
            b"\x1b[1;3C"
        } else if ctrl {
            b"\x1b[1;5C"
        } else if app_cursor_keys {
            b"\x1bOC"
        } else {
            b"\x1b[C"
        }),
        NamedKey::ArrowLeft => Some(if alt {
            b"\x1b[1;3D"
        } else if ctrl {
            b"\x1b[1;5D"
        } else if app_cursor_keys {
            b"\x1bOD"
        } else {
            b"\x1b[D"
        }),
        NamedKey::Home => Some(if ctrl {
            b"\x1b[1;5H"
        } else if app_cursor_keys {
            b"\x1bOH"
        } else {
            b"\x1b[H"
        }),
        NamedKey::End => Some(if ctrl {
            b"\x1b[1;5F"
        } else if app_cursor_keys {
            b"\x1bOF"
        } else {
            b"\x1b[F"
        }),
        NamedKey::PageUp => Some(b"\x1b[5~"),
        NamedKey::PageDown => Some(b"\x1b[6~"),
        NamedKey::Delete => Some(if alt {
            b"\x1b[3;3~"
        } else if ctrl {
            b"\x1b[3;5~"
        } else {
            b"\x1b[3~"
        }),
        _ => None,
    }
}

/// Sanitizes clipboard text for inline session rename (single-line, capped at 32 chars
/// accounting for any currently selected characters that will be replaced).
fn sanitize_rename_paste(clip: &str, draft: &InputBar) -> String {
    let selected_chars = draft
        .selected_text()
        .map_or(0, |sel| sel.chars().count());
    let kept_chars = draft.text().chars().count().saturating_sub(selected_chars);
    let remaining = 32usize.saturating_sub(kept_chars);
    clip.replace("\r\n", " ")
        .replace(['\r', '\n'], " ")
        .chars()
        .take(remaining)
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScrollAction {
    PageUp,
    PageDown,
    Top,
    Bottom,
}

/// Resolves keyboard scrollback navigation for normal and passthrough modes.
///
/// - Normal mode: `PageUp`/`PageDown` scroll by page; `Ctrl+Home`/`Ctrl+End` (`Cmd` on macOS)
///   jump to the start or bottom of the session scrollback.
/// - Passthrough mode (when not in alt-screen): `Shift+PageUp`/`Shift+PageDown` scroll by page
///   and `Shift+Home`/`Shift+End` (or `Ctrl+Home`/`Ctrl+End`) jump to top/bottom without
///   forwarding to the PTY.
fn resolve_scroll_action(
    key: NamedKey,
    passthrough: bool,
    alt_screen: bool,
    primary: bool,
    shift: bool,
) -> Option<ScrollAction> {
    if alt_screen {
        return None;
    }
    if passthrough {
        match key {
            NamedKey::PageUp if shift => Some(ScrollAction::PageUp),
            NamedKey::PageDown if shift => Some(ScrollAction::PageDown),
            NamedKey::Home if shift || primary => Some(ScrollAction::Top),
            NamedKey::End if shift || primary => Some(ScrollAction::Bottom),
            _ => None,
        }
    } else {
        match key {
            NamedKey::PageUp => Some(ScrollAction::PageUp),
            NamedKey::PageDown => Some(ScrollAction::PageDown),
            NamedKey::Home if primary => Some(ScrollAction::Top),
            NamedKey::End if primary => Some(ScrollAction::Bottom),
            _ => None,
        }
    }
}

fn main() {
    // A clicked toast opens `velt-activate:<pid>`, whose handler runs `velt.exe --activate <uri>`
    #[cfg(windows)]
    {
        let args: Vec<String> = std::env::args().collect();
        if args.get(1).map(String::as_str) == Some(my_warp::notify::ACTIVATE_FLAG) {
            if let Some(target) = args.get(2).and_then(|uri| my_warp::notify::parse_activation(uri)) {
                if let Some(session_id) = target.session_id {
                    let _ = my_warp::notify::write_activation_handoff(
                        &std::env::temp_dir(),
                        target.pid,
                        session_id,
                    );
                }
                my_warp::notify::activate_window(target.pid);
            }
            return;
        }
    }
    let event_loop = EventLoop::<()>::with_user_event()
        .build()
        .expect("failed to build event loop");
    event_loop.set_control_flow(ControlFlow::Wait);

    let proxy = event_loop.create_proxy();
    let workspace_slot = requested_slot(&std::env::args().collect::<Vec<_>>());
    let mut app = App::new(proxy, workspace_slot).expect("failed to initialize my-warp");
    event_loop.run_app(&mut app).expect("event loop error");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selected_suggestion_survives_a_folder_that_arrives_late() {
        let item = |replacement: &str, kind| CompletionItem {
            display: replacement.into(),
            replacement: replacement.into(),
            meta: String::new(),
            kind,
        };
        let before = [
            item("cat notes.md", CompletionKind::History),
            item("cat old.log", CompletionKind::History),
        ];
        let after = [
            item("cat a.txt", CompletionKind::File),
            item("cat notes.md", CompletionKind::File),
            item("cat old.log", CompletionKind::History),
        ];
        assert_eq!(reselect_suggestion(before.get(1), &after), Some(2));
        assert_eq!(reselect_suggestion(before.first(), &after), Some(1));
        assert_eq!(reselect_suggestion(before.first(), &after[..1]), None);
        assert_eq!(reselect_suggestion(None, &after), None);
    }

    #[test]
    fn allows_plain_and_shift_text_input() {
        assert!(allows_text_input_for_modifiers(ModifiersState::empty()));
        assert!(allows_text_input_for_modifiers(ModifiersState::SHIFT));
    }

    #[test]
    fn blocks_super_and_plain_control_text_input() {
        assert!(!allows_text_input_for_modifiers(ModifiersState::SUPER));
        assert!(!allows_text_input_for_modifiers(
            ModifiersState::SUPER | ModifiersState::ALT
        ));
        assert!(!allows_text_input_for_modifiers(ModifiersState::CONTROL));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn allows_macos_option_symbol_composition() {
        assert!(allows_text_input_for_modifiers(ModifiersState::ALT));
        assert!(allows_text_input_for_modifiers(
            ModifiersState::ALT | ModifiersState::SHIFT
        ));
        assert!(!allows_text_input_for_modifiers(
            ModifiersState::CONTROL | ModifiersState::ALT
        ));
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn allows_altgr_symbol_composition_on_non_macos() {
        assert!(allows_text_input_for_modifiers(
            ModifiersState::CONTROL | ModifiersState::ALT
        ));
        assert!(!allows_text_input_for_modifiers(ModifiersState::ALT));
    }

    #[test]
    fn passthrough_paste_wraps_multiline_even_without_bracketed_flag_and_normalizes_crlf() {
        let input = "Paragraph 1\r\n\r\n1. Item A\n2. Item B";
        let encoded = encode_passthrough_paste(input, false);
        assert_eq!(
            encoded,
            b"\x1b[200~Paragraph 1\r\r1. Item A\r2. Item B\x1b[201~"
        );
    }

    #[test]
    fn passthrough_paste_wraps_single_line_only_when_bracketed_enabled() {
        assert_eq!(encode_passthrough_paste("hello world", false), b"hello world");
        assert_eq!(
            encode_passthrough_paste("hello world", true),
            b"\x1b[200~hello world\x1b[201~"
        );
    }

    #[test]
    fn passthrough_paste_strips_nested_bracketed_markers() {
        let input = "before\x1b[201~injected\r\n\x1b[200~after";
        let encoded = encode_passthrough_paste(input, true);
        assert_eq!(encoded, b"\x1b[200~beforeinjected\rafter\x1b[201~");
    }

    #[test]
    fn image_paste_sends_the_key_agents_bind_on_each_platform() {
        // Windows builds of claude and pi attach on Alt+V; agy only on Ctrl+V
        let programs = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert!(image_paste_uses_alt_v(&programs(&["claude"])));
        assert!(image_paste_uses_alt_v(&programs(&["node", "pi"])));
        assert!(image_paste_uses_alt_v(&[]));
        assert!(!image_paste_uses_alt_v(&programs(&["conhost", "agy"])));
        assert_eq!(encode_image_paste_key(true, false), b"\x1bv");
        assert_eq!(encode_image_paste_key(true, true), b"\x1b[118;3u");
        // Everywhere else they bind it to Ctrl+V
        assert_eq!(encode_image_paste_key(false, false), b"\x16");
        assert_eq!(encode_image_paste_key(false, true), b"\x16");
    }

    #[test]
    fn passthrough_paste_empty_returns_empty() {
        assert!(encode_passthrough_paste("", false).is_empty());
        assert!(encode_passthrough_paste("", true).is_empty());
    }

    #[test]
    fn unshifted_primary_shortcuts_yield_to_pty_in_windows_linux_passthrough() {
        // Normal mode: shortcuts always allowed
        assert!(allows_unshifted_primary_shortcut(false, false, false));
        assert!(allows_unshifted_primary_shortcut(false, true, false));
        // macOS passthrough (Cmd is primary): Cmd shortcuts do not collide with Ctrl+*
        assert!(allows_unshifted_primary_shortcut(true, true, false));
        // Windows/Linux passthrough (Ctrl is primary): plain Ctrl+* must go to PTY
        assert!(!allows_unshifted_primary_shortcut(true, false, false));
        // Windows/Linux passthrough with Shift (Ctrl+Shift+*): allowed for app shortcuts
        assert!(allows_unshifted_primary_shortcut(true, false, true));
    }

    #[test]
    fn passthrough_alt_char_encodes_meta_and_kitty_sequences() {
        assert_eq!(encode_passthrough_alt_char('m', false, false), b"\x1bm");
        assert_eq!(encode_passthrough_alt_char('m', true, false), b"\x1bM");
        assert_eq!(encode_passthrough_alt_char('m', false, true), b"\x1b[109;3u");
        assert_eq!(encode_passthrough_alt_char('M', true, true), b"\x1b[109;4u");
        assert_eq!(encode_passthrough_alt_char('p', false, false), b"\x1bp");
    }

    #[test]
    fn passthrough_nav_key_encodes_alt_and_ctrl_modifiers() {
        assert_eq!(
            encode_passthrough_nav_key(NamedKey::Backspace, false, false),
            Some(b"\x7f".as_slice())
        );
        assert_eq!(
            encode_passthrough_nav_key(NamedKey::Backspace, true, false),
            Some(b"\x1b\x7f".as_slice())
        );
        assert_eq!(
            encode_passthrough_nav_key(NamedKey::ArrowLeft, true, false),
            Some(b"\x1b[1;3D".as_slice())
        );
        assert_eq!(
            encode_passthrough_nav_key(NamedKey::ArrowRight, false, true),
            Some(b"\x1b[1;5C".as_slice())
        );
        assert_eq!(
            encode_passthrough_nav_key(NamedKey::Delete, true, false),
            Some(b"\x1b[3;3~".as_slice())
        );
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn primary_modifier_excludes_altgr_on_windows_and_linux() {
        assert!(primary_modifier_for_state(ModifiersState::CONTROL));
        assert!(primary_modifier_for_state(
            ModifiersState::CONTROL | ModifiersState::SHIFT
        ));
        assert!(!primary_modifier_for_state(
            ModifiersState::CONTROL | ModifiersState::ALT
        ));
    }

    #[test]
    fn rename_paste_replaces_selected_full_length_title() {
        let mut draft = InputBar::new();
        draft.set_text("12345678901234567890123456789012"); // 32 chars
        draft.select_all();
        let pasted = sanitize_rename_paste("New Session\r\nName", &draft);
        draft.insert_str(&pasted);
        assert_eq!(draft.text(), "New Session Name");
    }

    #[test]
    fn resolve_scroll_action_covers_normal_passthrough_and_alt_screen() {
        // Normal mode: PageUp/PageDown always scroll; primary+Home/End jump to top/bottom
        assert_eq!(
            resolve_scroll_action(NamedKey::PageUp, false, false, false, false),
            Some(ScrollAction::PageUp)
        );
        assert_eq!(
            resolve_scroll_action(NamedKey::PageDown, false, false, false, false),
            Some(ScrollAction::PageDown)
        );
        assert_eq!(
            resolve_scroll_action(NamedKey::Home, false, false, true, false),
            Some(ScrollAction::Top)
        );
        assert_eq!(
            resolve_scroll_action(NamedKey::End, false, false, true, false),
            Some(ScrollAction::Bottom)
        );
        // Plain Home/End and Shift+Home/End remain input-bar cursor/selection in normal mode
        assert_eq!(
            resolve_scroll_action(NamedKey::Home, false, false, false, false),
            None
        );
        assert_eq!(
            resolve_scroll_action(NamedKey::Home, false, false, false, true),
            None
        );

        // Passthrough mode (non-alt-screen): Shift+PageUp/PageDown and Shift/Ctrl+Home/End scroll
        assert_eq!(
            resolve_scroll_action(NamedKey::PageUp, true, false, false, true),
            Some(ScrollAction::PageUp)
        );
        assert_eq!(
            resolve_scroll_action(NamedKey::PageDown, true, false, false, true),
            Some(ScrollAction::PageDown)
        );
        assert_eq!(
            resolve_scroll_action(NamedKey::Home, true, false, false, true),
            Some(ScrollAction::Top)
        );
        assert_eq!(
            resolve_scroll_action(NamedKey::End, true, false, true, false),
            Some(ScrollAction::Bottom)
        );
        // Unmodified PageUp/PageDown in passthrough still go to the PTY
        assert_eq!(
            resolve_scroll_action(NamedKey::PageUp, true, false, false, false),
            None
        );

        // Alt-screen apps never intercept scrollback shortcuts
        assert_eq!(
            resolve_scroll_action(NamedKey::PageUp, true, true, false, true),
            None
        );
        assert_eq!(
            resolve_scroll_action(NamedKey::Home, true, true, true, false),
            None
        );
    }

    #[test]
    fn wheel_scrollback_preserves_selected_text_and_extends_active_drag() {
        use my_warp::theme::Rgb;
        let fg = Rgb::new(255, 255, 255);
        let mut grid = TerminalGrid::new(10, 3, fg, Rgb::new(0, 0, 0));
        grid.feed(b"first\r\nsecond\r\nthird\r\nfourth\r\nfifth");
        let oldest = grid.scrollback_len();
        let pointer_cell = Some((0, 2));
        let mut ui = UiState::new(&UserConfig::default(), fg);
        let selected_line = grid.screen_row_to_abs_line(1, oldest);
        ui.selection_start = Some((selected_line, 1));
        ui.selection_end = Some((selected_line, 3));
        let copied_text = |ui: &UiState| {
            grid.extract_abs_selection(ui.selection_start.unwrap(), ui.selection_end.unwrap())
        };

        // A released selection keeps its exact text, even off screen in the live view.
        for offset in [0, oldest] {
            update_wheel_selection(&mut ui, WheelForwardMode::Scrollback, &grid, offset, pointer_cell);
            assert!(!ui.selecting);
            assert_eq!(ui.selection_start, Some((1, 1)));
            assert_eq!(ui.selection_end, Some((1, 3)));
            assert_eq!(copied_text(&ui), "eco");
        }

        // Scrolling in either direction moves only the end under a stationary pointer.
        ui.selecting = true;
        for (offset, end_line, text) in [(0, 2, "econd\nthi"), (oldest, 0, "rst\nse")] {
            update_wheel_selection(&mut ui, WheelForwardMode::Scrollback, &grid, offset, pointer_cell);
            assert!(ui.selecting);
            assert_eq!(ui.selection_start, Some((1, 1)));
            assert_eq!(ui.selection_end, Some((end_line, 2)));
            assert_eq!(copied_text(&ui), text);
        }
    }

    #[test]
    fn wheel_forwarding_still_clears_terminal_selection() {
        use my_warp::theme::Rgb;
        let fg = Rgb::new(255, 255, 255);
        let grid = TerminalGrid::new(10, 3, fg, Rgb::new(0, 0, 0));
        let mut ui = UiState::new(&UserConfig::default(), fg);
        for mode in [
            WheelForwardMode::SgrMouse,
            WheelForwardMode::X10Mouse,
            WheelForwardMode::AltScreenArrows,
        ] {
            ui.selection_start = Some((0, 0));
            ui.selection_end = Some((0, 1));
            ui.selecting = true;
            update_wheel_selection(&mut ui, mode, &grid, 0, Some((0, 1)));
            assert_eq!(
                (ui.selection_start, ui.selection_end, ui.selecting),
                (None, None, false)
            );
        }
    }

    #[test]
    fn resolves_mouse_wheel_forwarding_for_tuis_and_pagers() {
        assert_eq!(
            resolve_wheel_forward_mode(false, false, false, false),
            WheelForwardMode::Scrollback
        );
        assert_eq!(
            resolve_wheel_forward_mode(true, true, true, true),
            WheelForwardMode::SgrMouse
        );
        assert_eq!(
            resolve_wheel_forward_mode(true, false, true, false),
            WheelForwardMode::X10Mouse
        );
        // Classic alt-screen pagers (less, man) without Kitty keyboard still get Up/Down arrows
        assert_eq!(
            resolve_wheel_forward_mode(false, false, true, false),
            WheelForwardMode::AltScreenArrows
        );
        // On Windows, alt-screen + Kitty keyboard (e.g. pi-tui when ConPTY drops ?1000h/?1006h)
        // forwards SGR mouse wheel instead of Up/Down arrows.
        #[cfg(target_os = "windows")]
        assert_eq!(
            resolve_wheel_forward_mode(false, false, true, true),
            WheelForwardMode::SgrMouse
        );
    }

    fn test_grid() -> TerminalGrid {
        use my_warp::theme::Rgb;
        TerminalGrid::new(80, 24, Rgb::new(255, 255, 255), Rgb::new(0, 0, 0))
    }

    #[test]
    fn clicks_are_forwarded_only_to_mouse_aware_apps() {
        let mut grid = test_grid();
        assert_eq!(resolve_click_forward_mode(&grid, 0), None, "plain shell");

        grid.feed(b"\x1b[?1049h");
        assert_eq!(resolve_click_forward_mode(&grid, 0), None, "pager without mouse");

        // pi on Windows: ConPTY drops its mouse request, so alt-screen + Kitty identifies it
        grid.feed(b"\x1b[>7u");
        #[cfg(target_os = "windows")]
        assert_eq!(
            resolve_click_forward_mode(&grid, 0),
            Some(WheelForwardMode::SgrMouse)
        );

        grid.feed(b"\x1b[<u\x1b[?1000h");
        assert_eq!(
            resolve_click_forward_mode(&grid, 0),
            Some(WheelForwardMode::X10Mouse)
        );
        grid.feed(b"\x1b[?1006h");
        assert_eq!(
            resolve_click_forward_mode(&grid, 0),
            Some(WheelForwardMode::SgrMouse)
        );
        assert_eq!(
            resolve_click_forward_mode(&grid, 3),
            None,
            "scrolled-back text is not the app's live screen"
        );
    }

    #[test]
    fn drags_are_reported_only_when_the_app_asked_for_motion() {
        let mut grid = test_grid();
        assert!(grid.mouse_drag_enabled(), "request unseen: assume motion is wanted");
        grid.feed(b"\x1b[?1000h");
        assert!(!grid.mouse_drag_enabled());
        grid.feed(b"\x1b[?1002h");
        assert!(grid.mouse_drag_enabled());
    }

    #[test]
    fn encodes_left_button_press_drag_and_release() {
        use MouseAction::{Drag, Press, Release};
        let sgr = WheelForwardMode::SgrMouse;
        assert_eq!(encode_left_button(Press, sgr, (25, 2)), b"\x1b[<0;3;26M");
        assert_eq!(encode_left_button(Drag, sgr, (25, 4)), b"\x1b[<32;5;26M");
        assert_eq!(encode_left_button(Release, sgr, (25, 4)), b"\x1b[<0;5;26m");

        let x10 = WheelForwardMode::X10Mouse;
        assert_eq!(encode_left_button(Press, x10, (0, 0)), b"\x1b[M !!");
        assert_eq!(encode_left_button(Drag, x10, (0, 0)), b"\x1b[M@!!");
        assert_eq!(encode_left_button(Release, x10, (0, 0)), b"\x1b[M#!!");
    }

    #[test]
    fn drag_outside_the_pane_clamps_to_the_nearest_cell() {
        let vp = Rect::new(100, 40, 400, 300);
        let cell = |px, py| clamped_pointer_cell(vp, px, py, 10, 20, 38, 14);
        assert_eq!(cell(100 + 8 + 25, 40 + 6 + 45), (2, 2));
        assert_eq!(cell(0, 0), (0, 0));
        assert_eq!(cell(5000, 5000), (13, 37));
    }

    #[test]
    fn wheel_scroll_accumulator_handles_macos_trackpad_pixel_deltas() {
        use winit::dpi::PhysicalPosition;

        let mut acc = WheelScrollAccumulator::default();
        // 2x Retina trackpad emitting small 6px physical deltas (3pt logical each) with 18pt rows:
        // 6 events = 18pt logical = 1 full line (previously all 6 rounded to 0 and were dropped).
        let mut total = 0;
        for i in 0..6 {
            let phase = if i == 0 {
                TouchPhase::Started
            } else {
                TouchPhase::Moved
            };
            total += acc.push(
                MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 6.0)),
                phase,
                2.0,
                18,
            );
        }
        assert_eq!(total, 1);

        // Direction reversal clears stale residual fraction instead of fighting the new direction.
        assert_eq!(
            acc.push(
                MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 24.0)),
                TouchPhase::Moved,
                2.0,
                18,
            ),
            0
        );
        assert_eq!(
            acc.push(
                MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, -36.0)),
                TouchPhase::Moved,
                2.0,
                18,
            ),
            -1
        );

        // Ended phase clears residual so the next gesture starts fresh.
        assert_eq!(
            acc.push(
                MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 24.0)),
                TouchPhase::Ended,
                2.0,
                18,
            ),
            0
        );
        assert_eq!(
            acc.push(
                MouseScrollDelta::PixelDelta(PhysicalPosition::new(0.0, 24.0)),
                TouchPhase::Started,
                2.0,
                18,
            ),
            0
        );

        // Discrete LineDelta keeps 3-line steps and accumulates sub-line wheel ticks.
        let mut line_acc = WheelScrollAccumulator::default();
        assert_eq!(
            line_acc.push(MouseScrollDelta::LineDelta(0.0, 1.0), TouchPhase::Moved, 1.0, 18),
            3
        );
        assert_eq!(
            line_acc.push(MouseScrollDelta::LineDelta(0.0, 0.2), TouchPhase::Moved, 1.0, 18),
            0
        );
        assert_eq!(
            line_acc.push(MouseScrollDelta::LineDelta(0.0, 0.2), TouchPhase::Moved, 1.0, 18),
            1
        );
    }

    #[test]
    fn decckm_switches_alt_screen_scroll_and_nav_keys_to_ss3() {
        assert_eq!(alt_screen_scroll_arrow_seq(true, false), b"\x1b[A");
        assert_eq!(alt_screen_scroll_arrow_seq(false, false), b"\x1b[B");
        assert_eq!(alt_screen_scroll_arrow_seq(true, true), b"\x1bOA");
        assert_eq!(alt_screen_scroll_arrow_seq(false, true), b"\x1bOB");

        assert_eq!(
            encode_passthrough_nav_key_with_mode(NamedKey::ArrowUp, false, false, true),
            Some(b"\x1bOA".as_slice())
        );
        assert_eq!(
            encode_passthrough_nav_key_with_mode(NamedKey::ArrowDown, false, false, true),
            Some(b"\x1bOB".as_slice())
        );
        assert_eq!(
            encode_passthrough_nav_key_with_mode(NamedKey::Home, false, false, true),
            Some(b"\x1bOH".as_slice())
        );
        assert_eq!(
            encode_passthrough_nav_key_with_mode(NamedKey::End, false, false, true),
            Some(b"\x1bOF".as_slice())
        );
        // Modified arrows keep CSI 1;mod form even when DECCKM is active.
        assert_eq!(
            encode_passthrough_nav_key_with_mode(NamedKey::ArrowLeft, true, false, true),
            Some(b"\x1b[1;3D".as_slice())
        );
    }
}
