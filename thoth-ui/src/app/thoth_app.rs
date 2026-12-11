use crate::SettingsCtx;
use crate::theme::ThemeExt;
use eframe::{App, Frame, egui};
use std::path::PathBuf;

use crate::{
    app::{file_picker, pick_file, tab_manager::TabEvent},
    components::{self, traits::ContextComponent},
    core::{CoreAction, CoreEvent, ThothCore},
    file::FileKind,
    plugin::plugin_ui_host::PluginCore,
    settings, state,
    theme::ThemeColorsExt,
};

use super::{
    ShortcutAction, persistent_state::PersistentState, shortcut_handler::ShortcutHandler,
    update_handler::UpdateHandler,
};

pub struct ThothApp {
    /// Display-independent state shared with headless runtimes.
    pub core: ThothCore,
    pub window_state: state::WindowState,
    settings_dialog: components::settings_dialog::SettingsDialog,
    clipboard_text: Option<String>,
    show_update_consent: bool,
    /// Holds the live native menu bar (muda) so it isn't dropped.
    _native_menu: Option<crate::platform::native_menu::NativeMenu>,
    /// The plugin whose sidebar is currently mounted (independent of any tab).
    sidebar_plugin: Option<SidebarPluginRuntime>,
    /// Handles for `provide-dataset` pulls, keyed by `(tab, instance id)`.
    ///
    /// A pull is published under `<instance>#pull` and updated in place, so both
    /// the producer's own displayed dataset and every chart keep one stable
    /// handle.
    pull_handles: std::collections::HashMap<(crate::app::tab_manager::TabId, String), String>,
    /// Last seen revision of each producer tab's own displayed dataset, used to
    /// re-pull pull-only consumers when the producer's data changes.
    producer_signals: std::collections::HashMap<crate::app::tab_manager::TabId, u64>,
    /// Charts already told their source is unavailable, so the notification
    /// fires once per missing-source episode instead of every frame.
    unavailable_charts: std::collections::HashSet<crate::app::tab_manager::TabId>,
    /// Pending chart PNG export: `(chart rect in points, screenshot requested?)`
    /// — drives the two-frame screenshot → crop → save flow.
    chart_export: Option<(egui::Rect, bool)>,
    /// Crust colour for the window canvas, refreshed each frame from the *applied*
    /// palette. `clear_color` runs outside the frame and so can't read egui memory
    /// itself; caching it here is what lets an unsaved theme **preview** repaint
    /// the canvas instead of waiting for the settings to be saved.
    canvas_color: egui::Color32,
    /// Modal for opening remote S3 / GCS / Azure / HTTPS URIs via OpenDAL (#150).
    remote_open_modal: components::remote_open_modal::RemoteOpenModal,
    /// Keeps streamed remote temp files alive while open in tabs (#150).
    remote_temp_files: Vec<thoth_core::storage::NamedTempFile>,
}

/// Build the synthetic `http-response` UiEvent delivered to a plugin when an
/// async `submit()` request completes (or fails / awaits consent).
fn build_http_response_event(
    request_id: String,
    outcome: crate::plugin::plugin_ui_host::HttpCallResult,
) -> crate::plugin::render_node::UiEvent {
    let value = match outcome {
        Ok(raw) => {
            let body = String::from_utf8_lossy(&raw.body).to_string();
            serde_json::json!({
                "ok": {
                    "status": raw.status,
                    "headers": raw.headers,
                    "body": body,
                    "duration_ms": raw.duration_ms
                }
            })
            .to_string()
        }
        Err(msg) => {
            let code = if msg.contains("waiting for user consent") {
                "consent_pending"
            } else {
                "error"
            };
            serde_json::json!({"err": {"code": code, "message": msg}}).to_string()
        }
    };
    crate::plugin::render_node::UiEvent {
        widget_id: request_id,
        kind: "http-response".to_string(),
        value,
    }
}

/// Build the synthetic `query-result` UiEvent delivered to a plugin when an async
/// `db-runtime::submit-query` completes. `value` is JSON `{"ok": <rows-json>}` or
/// `{"err": {"message": "..."}}`.
fn build_query_result_event(
    request_id: String,
    result: std::result::Result<String, String>,
) -> crate::plugin::render_node::UiEvent {
    let value = match result {
        Ok(rows) => serde_json::json!({ "ok": rows }).to_string(),
        Err(msg) => serde_json::json!({ "err": { "message": msg } }).to_string(),
    };
    crate::plugin::render_node::UiEvent {
        widget_id: request_id,
        kind: "query-result".to_string(),
        value,
    }
}

/// Build the plugin UiEvent for a WebSocket lifecycle/message event. The
/// `widget_id` is the connection id; `kind`/`value` mirror the `websocket` WIT
/// contract (ws-open / ws-message / ws-error / ws-close).
fn build_ws_event(
    conn_id: String,
    event: crate::plugin::websocket::WsEvent,
) -> crate::plugin::render_node::UiEvent {
    use crate::plugin::websocket::WsEvent;
    let (kind, value) = match event {
        WsEvent::Open => ("ws-open", String::new()),
        WsEvent::Text(t) => ("ws-message", serde_json::json!({ "text": t }).to_string()),
        WsEvent::Binary(b) => {
            // Hex-encode binary frames for display (no extra dependency).
            let hex: String = b.iter().map(|byte| format!("{byte:02x}")).collect();
            (
                "ws-message",
                serde_json::json!({ "binary": hex, "len": b.len() }).to_string(),
            )
        }
        WsEvent::Error(m) => ("ws-error", m),
        WsEvent::Closed { code, reason } => (
            "ws-close",
            serde_json::json!({ "code": code, "reason": reason }).to_string(),
        ),
    };
    crate::plugin::render_node::UiEvent {
        widget_id: conn_id,
        kind: kind.to_string(),
        value,
    }
}

/// A plugin's sidebar instance, independent of any dock tab. Created when the user
/// opens the plugin's sidebar and kept alive while the sidebar is toggled, so its
/// state survives collapse/expand and never affects (or requires) a tab. Tabs are
/// spawned from it explicitly via the `ui-tabs` `open-tab` import.
struct SidebarPluginRuntime {
    plugin_id: String,
    loader: Box<dyn PluginCore>,
    output: Option<crate::plugin::render_node::UiOutput>,
}

impl ThothApp {
    /// The real app: restores the session persisted on disk.
    pub fn new(settings: settings::Settings, file_to_open: Option<PathBuf>) -> Self {
        Self::with_persistent_state(settings, file_to_open, PersistentState::load_or_default())
    }

    /// Construct with an explicit [`PersistentState`], bypassing the on-disk one.
    ///
    /// Tests pass [`PersistentState::blank`] so they start from no open tabs and no
    /// recent files. Without this they restore whatever session the developer has
    /// open, and any assertion about the active tab reads their real file instead
    /// of the test's fixture.
    pub fn with_persistent_state(
        settings: settings::Settings,
        file_to_open: Option<PathBuf>,
        persistent_state: PersistentState,
    ) -> Self {
        let canvas_color = settings.theme.colors().bg_sunken;
        let mut core = ThothCore::with_persistent_state(settings, persistent_state);
        let mut window_state = state::WindowState::default();
        if core.settings.ui.remember_sidebar_state {
            window_state.sidebar_expanded = core.persistent_state.get_sidebar_expanded();
        }

        // Replace the default TabManager with one that uses the configured nav history size.
        let nav_capacity = core.settings.performance.navigation_history_size;
        window_state.tab_manager = crate::app::TabManager::new(nav_capacity);

        let (pending_plugin_restores, session_restore_active_index) =
            if let Some(path) = file_to_open {
                // A file was passed via CLI / OS file association — open it directly,
                // skipping session restore so the user sees exactly what they asked for.
                window_state.tab_manager.open_file(path, nav_capacity);
                (Vec::new(), None)
            } else {
                // Restore the previous session (file tabs whose paths still exist, plugin tabs
                // that can be re-instantiated). Plugin tabs that can't be opened yet (because
                // the core plugin runtime is still initializing) are returned
                // here and retried via poll_pending_plugin_restores() each frame.
                let (deferred, active_index) = Self::restore_tab_session(
                    &mut window_state.tab_manager,
                    &core.persistent_state,
                    &core.settings,
                );
                // Switch to the previously-active tab immediately if there are no deferred
                // plugins; otherwise defer until poll_pending_plugin_restores() finishes.
                let restore_index = if deferred.is_empty() {
                    window_state
                        .tab_manager
                        .switch_to_tab_by_index(active_index);
                    None
                } else {
                    Some(active_index)
                };
                (deferred, restore_index)
            };

        core.pending_plugin_restores = pending_plugin_restores;
        core.session_restore_active_index = session_restore_active_index;

        Self {
            canvas_color,
            core,
            window_state,
            settings_dialog: components::settings_dialog::SettingsDialog::default(),
            clipboard_text: None,
            show_update_consent: false,
            _native_menu: None,
            sidebar_plugin: None,
            pull_handles: std::collections::HashMap::new(),
            producer_signals: std::collections::HashMap::new(),
            unavailable_charts: std::collections::HashSet::new(),
            chart_export: None,
            remote_open_modal: components::remote_open_modal::RemoteOpenModal::default(),
            remote_temp_files: Vec::new(),
        }
    }

    pub fn setup_native_menu(&mut self, cc: &eframe::CreationContext<'_>) {
        use raw_window_handle::HasWindowHandle as _;
        self._native_menu = cc.window_handle().ok().map(|h| h.as_raw()).and_then(|raw| {
            crate::platform::native_menu::setup(raw, &self.core.settings.shortcuts)
        });
    }

    pub fn create_new_window(&mut self) {
        use std::process::Command;
        if let Ok(exe_path) = std::env::current_exe() {
            match Command::new(exe_path).spawn() {
                Ok(_) => {}
                Err(e) => eprintln!("Failed to spawn new window: {}", e),
            }
        }
    }

    fn apply_new_settings(&mut self, new_settings: settings::Settings) {
        let prev_remember_sidebar = self.core.settings.ui.remember_sidebar_state;
        let prev_plugins_enabled = self.core.settings.plugins.enabled;
        let prev_disabled_plugin_ids = self.core.settings.plugins.disabled_plugin_ids.clone();

        self.core.settings = new_settings;
        self.core.settings_changed = true;

        if !prev_remember_sidebar && self.core.settings.ui.remember_sidebar_state {
            self.window_state.sidebar_expanded = self.core.persistent_state.get_sidebar_expanded();
        }

        if let Some(pm) = self.core.plugins.manager() {
            pm.update_plugin_settings(self.core.settings.plugins.plugin_settings.clone());
        }

        if let Some(tab) = self.window_state.tab_manager.active_tab_mut()
            && let Some(pane) = tab.active_plugin_pane.as_mut()
        {
            let updated = self
                .core
                .settings
                .plugins
                .plugin_settings
                .get(&pane.plugin_id)
                .cloned()
                .unwrap_or_default();
            if let Err(e) = pane.loader.on_setting_change(&updated) {
                eprintln!(
                    "Failed to notify plugin '{}' of setting change: {e}",
                    pane.plugin_id
                );
            }
        }

        let plugins_changed = self.core.settings.plugins.enabled != prev_plugins_enabled
            || self.core.settings.plugins.disabled_plugin_ids != prev_disabled_plugin_ids;
        if plugins_changed {
            crate::notification::NotificationManager::notify(
                crate::notification::Notification::new(
                    "Restart required",
                    "Plugin changes take effect after restarting the app.",
                )
                .with_id("plugin_restart_required")
                .with_action(
                    "Restart Now",
                    std::sync::Arc::new(|| {
                        if let Ok(exe) = std::env::current_exe() {
                            let _ = std::process::Command::new(exe).spawn();
                        }
                        std::process::exit(0);
                    }),
                )
                .with_action("Later", std::sync::Arc::new(|| {}))
                .with_toast(true),
            );
        }
    }

    fn open_settings_window(&mut self, ctx: &egui::Context) {
        self.settings_dialog.open(&self.core.settings);
        ctx.request_repaint();
    }
}

impl App for ThothApp {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        // Crust is the root canvas the floating panels sit on, with GUTTER_GAP
        // showing through between them. Not `visuals.panel_fill` — that is the
        // *content* background, and making it crust would tint every
        // `Frame::central_panel` too.
        self.canvas_color.to_normalized_gamma_f32()
    }

    fn update(&mut self, ctx: &egui::Context, _frame: &mut Frame) {
        #[cfg(feature = "profiling")]
        puffin::profile_function!();

        // Publish the context once so off-thread workers (WebSocket tasks) can
        // request a repaint when data arrives.
        let _ = crate::EGUI_CTX.set(ctx.clone());

        // Track the *applied* crust for `clear_color`, so previewing a theme in
        // settings repaints the canvas immediately. Only overwrite once a palette
        // has actually been published — `from_ctx` falls back to a zeroed one.
        if let Some(applied) = ctx.memory(|m| {
            m.data.get_temp::<crate::theme::ThemeColors>(egui::Id::new(
                thoth_plugin_sdk::theme::THEME_MEMORY_ID,
            ))
        }) {
            self.canvas_color = applied.bg_sunken;
        }

        if UpdateHandler::should_check_updates(&self.core.update_state, &self.core.settings) {
            UpdateHandler::check_for_updates(&mut self.core.update_state);
        }

        let should_show_updates =
            UpdateHandler::handle_update_messages(&mut self.core.update_state, ctx);

        if should_show_updates {
            self.show_update_consent = true;
            UpdateHandler::post_update_notification(&self.core.update_state);
        }

        if crate::OPEN_UPDATES_REQUESTED.swap(false, std::sync::atomic::Ordering::Relaxed)
            && !self.settings_dialog.open
        {
            self.settings_dialog.open_updates(&self.core.settings);
        }

        crate::notification::show_notifications(ctx);

        // Restore plugin tabs that were deferred while the core runtime initialized.
        self.poll_pending_plugin_restores();
        self.poll_plugin_capability_prompts();

        // Handle OS-dispatched file opens (e.g. macOS Apple Events / Finder)
        self.poll_os_open_requests();

        // Handle file drops
        self.handle_file_drop(ctx);
        self.update_window_title(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut Frame) {
        #[cfg(feature = "profiling")]
        puffin::profile_function!();

        let ctx = ui.ctx().clone();

        settings::Settings::store(&ctx, &self.core.settings);

        self.poll_plugin_panes(&ctx);
        self.drain_pending_exports();

        if self.core.settings.ui.show_toolbar {
            self.render_toolbar(ui);
        }

        if self.core.settings.ui.show_status_bar {
            self.render_status_bar(ui);
        }

        // Panel::show_inside shrinks the available_rect but not the painter's
        // clip_rect, so the outer painter still covers the status-bar area.
        // Restrict it now so panel shadows can't bleed into the transparent strip.
        ui.set_clip_rect(ui.available_rect_before_wrap().intersect(ui.clip_rect()));

        if let Some(text) = self.clipboard_text.take() {
            ctx.copy_text(text);
        }

        let _sidebar_msg = self.render_sidebar(ui);

        let shortcut_actions =
            ShortcutHandler::handle_shortcuts(ui.ctx(), &self.core.settings.shortcuts);
        self.handle_shortcut_actions(ui.ctx(), shortcut_actions);
        self.dispatch_active_plugin_shortcut(ui.ctx());
        self.refresh_chart_sources();

        // Release streamed remote temp files once no open tab references them.
        self.remote_temp_files.retain(|t| {
            self.window_state
                .tab_manager
                .tabs
                .values()
                .any(|tab| tab.file_path.as_deref() == Some(t.path()))
        });

        if let Some(temp) = self.remote_open_modal.render(ui) {
            let path = temp.path().to_path_buf();
            self.remote_temp_files.push(temp);
            let nav_capacity = self.core.settings.performance.navigation_history_size;
            let file_type = crate::components::toolbar::infer_file_type(&path);
            let id = self.window_state.tab_manager.open_file(path, nav_capacity);
            if let Some(tab) = self.window_state.tab_manager.tabs.get_mut(&id) {
                if let Some(ft) = file_type {
                    tab.file_type = ft;
                }
                tab.error = None;
            }
        }

        use crate::components::settings_dialog::{SettingsDialogEvent, SettingsDialogProps};
        use crate::components::traits::ContextComponent;

        let settings_output = self.settings_dialog.render(
            ui,
            SettingsDialogProps {
                update_state: Some(&self.core.update_state.update_status.state),
                last_check: self.core.update_state.update_status.last_check,
                current_version: crate::update::UpdateManager::get_current_version(),
            },
        );

        if !self.settings_dialog.open {
            crate::theme::apply_theme(&ctx, &self.core.settings);
        }

        if let Some(new_settings) = settings_output.new_settings {
            self.apply_new_settings(new_settings);
        }

        for event in settings_output.events {
            match event {
                SettingsDialogEvent::CheckForUpdates => {
                    UpdateHandler::check_for_updates(&mut self.core.update_state);
                }
                SettingsDialogEvent::DownloadUpdate => {
                    let latest_release =
                        if let crate::update::UpdateState::UpdateAvailable { releases, .. } =
                            &self.core.update_state.update_status.state
                        {
                            releases.first().cloned()
                        } else {
                            None
                        };

                    if let Some(latest) = latest_release {
                        self.core.update_state.pending_download_release = Some(latest.clone());
                        self.core.update_state.update_status.state =
                            crate::update::UpdateState::Downloading {
                                progress: 0.0,
                                version: latest.tag_name.clone(),
                            };
                        self.core
                            .update_state
                            .update_manager
                            .download_update(&latest);
                        ctx.request_repaint();
                    }
                }
                SettingsDialogEvent::InstallUpdate => {
                    if let Some(path) = self.core.update_state.pending_install_path.take() {
                        self.core.update_state.update_status.state =
                            crate::update::UpdateState::Installing;
                        self.core.update_state.update_manager.install_update(path);
                    }
                }
                SettingsDialogEvent::RegisterInPath => {
                    match crate::platform::path_registry::register_in_path() {
                        Ok(()) => {
                            ctx.request_repaint();
                        }
                        Err(e) => {
                            if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                                tab.error = Some(e);
                            }
                        }
                    }
                }
                SettingsDialogEvent::UnregisterFromPath => {
                    match crate::platform::path_registry::unregister_from_path() {
                        Ok(()) => {
                            ctx.request_repaint();
                        }
                        Err(e) => {
                            if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                                tab.error = Some(e);
                            }
                        }
                    }
                }
            }
        }

        // Dock — the main content panel floats in the body area as a squircle panel.
        // 10px right margin matches the body side-padding; left gap is provided by
        // the sidebar container's transparent RIGHT_GAP area, so no left margin here.
        {
            let dock_colors = ui
                .ctx()
                .memory(|m| {
                    m.data.get_temp::<crate::theme::ThemeColors>(egui::Id::new(
                        thoth_plugin_sdk::theme::THEME_MEMORY_ID,
                    ))
                })
                .unwrap_or_else(|| {
                    let dark_mode = ui.ctx().global_style().visuals.dark_mode;
                    crate::theme::Theme::for_dark_mode(dark_mode).colors()
                });
            egui::Frame::NONE
                .fill(dock_colors.bg)
                .outer_margin(egui::Margin {
                    left: 0,
                    right: crate::theme::GUTTER_GAP as i8 + 2, // 10px right body padding
                    top: 0,
                    bottom: crate::theme::GUTTER_GAP as i8,
                })
                .corner_radius(egui::CornerRadius::same(crate::theme::RADIUS_PANEL as u8))
                .shadow(crate::theme::panel_shadow(ui.visuals().dark_mode))
                .stroke(crate::theme::edge_stroke(&dock_colors))
                .show(ui, |ui| {
                    if self.window_state.sidebar_selected_section
                        == Some(components::sidebar::SidebarSection::MarketPlace)
                    {
                        use crate::components::marketplace::{
                            MarketplaceDetail, MarketplaceDetailProps,
                        };
                        use crate::components::traits::StatelessComponent;
                        MarketplaceDetail::render(ui, MarketplaceDetailProps);
                    } else {
                        self.render_central_panel(ui);
                    }
                });
        }

        self.render_error_modal(&ctx);
        self.render_update_consent_modal(ui);
        self.poll_chart_export(&ctx);

        if let Some(new_settings) = settings::Settings::take_if_dirty(&ctx) {
            self.apply_new_settings(new_settings);
        }
        self.save_settings_if_changed();
        self.save_session_if_dirty();

        #[cfg(feature = "profiling")]
        if self.core.settings.dev.show_profiler {
            puffin::GlobalProfiler::lock().new_frame();

            egui::Window::new(format!(
                "{} Profiler",
                egui_phosphor::regular::MAGNIFYING_GLASS
            ))
            .default_open(true)
            .show(&ctx, |ui| {
                ui.collapsing("Memory Profiling (dhat)", |ui| {
                    ui.label("📊 Memory allocations are being tracked.");
                    ui.label("When you close the app, dhat-heap.json will be generated.");
                    ui.separator();
                    ui.label("To view per-component memory usage:");
                    ui.label("1. Close the app normally");
                    ui.label("2. Open https://nnethercote.github.io/dh_view/dh_view.html");
                    ui.label("3. Load dhat-heap.json");
                    ui.separator();
                    ui.label("The viewer shows which components allocate the most memory,");
                    ui.label("with full call stacks for each allocation.");
                });

                ui.separator();

                ui.collapsing("Frame Stats", |ui| {
                    ctx.inspection_ui(ui);
                });

                ui.separator();

                ui.collapsing("Advanced Settings", |ui| {
                    ctx.settings_ui(ui);
                });
            });
        }
    }
}

impl ThothApp {
    fn handle_shortcut_actions(&mut self, ctx: &egui::Context, actions: Vec<ShortcutAction>) {
        let nav_capacity = self.core.settings.performance.navigation_history_size;

        for action in actions {
            match action {
                ShortcutAction::OpenFile => {
                    if let Some(path) = file_picker::pick_file(self.core.settings.plugins.enabled) {
                        if let Some(path_str) = path.to_str() {
                            self.core.persistent_state.add_recent_file(
                                path_str.to_string(),
                                self.core.settings.performance.max_recent_files,
                            );
                            let _ = self.core.persistent_state.save();
                        }
                        self.window_state.tab_manager.open_file(path, nav_capacity);
                    }
                }
                ShortcutAction::NewWindow => {
                    self.create_new_window();
                }
                ShortcutAction::Settings => {
                    self.open_settings_window(ctx);
                }
                ShortcutAction::ToggleSidebar => {
                    self.window_state.sidebar_expanded = !self.window_state.sidebar_expanded;
                    if self.window_state.sidebar_expanded
                        && self.window_state.sidebar_selected_section.is_none()
                    {
                        self.window_state.sidebar_selected_section =
                            Some(components::sidebar::SidebarSection::RecentFiles);
                    }
                    if self.core.settings.ui.remember_sidebar_state {
                        self.core
                            .persistent_state
                            .set_sidebar_expanded(self.window_state.sidebar_expanded);
                        if let Err(error) = PersistentState::save_sidebar_expanded(
                            self.window_state.sidebar_expanded,
                        ) {
                            eprintln!("Failed to persist sidebar visibility: {error}");
                        }
                    }
                }
                ShortcutAction::ToggleTheme => {
                    self.core.settings.dark_mode = !self.core.settings.dark_mode;
                    self.core.settings_changed = true;
                }
                ShortcutAction::ToggleProfiler => {
                    self.core.settings.dev.show_profiler = !self.core.settings.dev.show_profiler;
                    self.core.settings_changed = true;
                }
                ShortcutAction::NavBack => {
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut()
                        && let Some(path) = tab.navigation_history.back()
                    {
                        tab.central_panel.navigate_to_path(path);
                    }
                }
                ShortcutAction::NavForward => {
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut()
                        && let Some(path) = tab.navigation_history.forward()
                    {
                        tab.central_panel.navigate_to_path(path);
                    }
                }
                ShortcutAction::Escape => {
                    if self.window_state.sidebar_expanded {
                        self.window_state.sidebar_expanded = false;

                        if self.core.settings.ui.remember_sidebar_state {
                            self.core.persistent_state.set_sidebar_expanded(false);
                            let _ = self.core.persistent_state.save();
                        }
                    }
                }
                // ⌘S names the query before saving it. The builder owns the
                // name field, so this only asks it to start.
                ShortcutAction::SaveQuery => {
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut()
                        && tab.active_plugin_pane.is_none()
                    {
                        tab.central_panel.queue_query_action(
                            thoth_plugin_sdk::components::QueryAction::BeginNaming,
                        );
                    }
                }
                ShortcutAction::OpenSavedQueries => {
                    self.window_state.sidebar_expanded = true;
                    self.window_state.sidebar_selected_section =
                        Some(components::sidebar::SidebarSection::SavedQueries);

                    if self.core.settings.ui.remember_sidebar_state {
                        self.core.persistent_state.set_sidebar_expanded(true);
                        let _ = self.core.persistent_state.save();
                    }
                }
                // Query-builder lanes. Only a *file* tab answers these: a
                // plugin pane owns its own keys, and handing ⌘F to a builder
                // that is not on screen would take it from whatever is.
                ShortcutAction::ToggleQueryBuilder
                | ShortcutAction::RunQuery
                | ShortcutAction::AddFilter
                | ShortcutAction::GroupBy
                | ShortcutAction::AddAggregate
                | ShortcutAction::AddSort => {
                    use thoth_plugin_sdk::components::QueryAction;
                    let lane = match action {
                        ShortcutAction::ToggleQueryBuilder => QueryAction::ToggleLanes,
                        ShortcutAction::RunQuery => QueryAction::Run,
                        ShortcutAction::AddFilter => QueryAction::AddFilter,
                        ShortcutAction::GroupBy => QueryAction::AddGroupBy,
                        ShortcutAction::AddAggregate => QueryAction::AddAggregate,
                        _ => QueryAction::AddSort,
                    };
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut()
                        && tab.active_plugin_pane.is_none()
                    {
                        tab.central_panel.queue_query_action(lane);
                    }
                }
                ShortcutAction::ExpandNode => {
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                        tab.central_panel.expand_selected_node();
                    }
                }
                ShortcutAction::CollapseNode => {
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                        tab.central_panel.collapse_selected_node();
                    }
                }
                ShortcutAction::ExpandAll => {
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                        tab.central_panel.expand_all_nodes();
                    }
                }
                ShortcutAction::CollapseAll => {
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                        tab.central_panel.collapse_all_nodes();
                    }
                }
                ShortcutAction::MoveUp => {
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                        tab.central_panel.move_selection_up();
                    }
                }
                ShortcutAction::MoveDown => {
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                        tab.central_panel.move_selection_down();
                    }
                }
                ShortcutAction::CopyKey => {
                    // The tree copies from the node itself, so nothing comes
                    // back here to put on the clipboard.
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                        tab.central_panel.copy_selected_key();
                    }
                }
                ShortcutAction::CopyValue => {
                    // The tree copies from the node itself, so nothing comes
                    // back here to put on the clipboard.
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                        tab.central_panel.copy_selected_value();
                    }
                }
                ShortcutAction::CopyObject => {
                    // The tree copies from the node itself, so nothing comes
                    // back here to put on the clipboard.
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                        tab.central_panel.copy_selected_object();
                    }
                }
                ShortcutAction::CopyPath => {
                    // The tree copies from the node itself, so nothing comes
                    // back here to put on the clipboard.
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                        tab.central_panel.copy_selected_path();
                    }
                }
                ShortcutAction::CloseTab => {
                    let was_empty = self.window_state.tab_manager.close_active_tab();
                    let now_empty = self.window_state.tab_manager.tabs.is_empty();
                    if was_empty && now_empty {
                        // Last tab was already the welcome screen — close the window.
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    } else {
                        self.window_state.tab_manager.ensure_non_empty(nav_capacity);
                    }
                    self.core.session_dirty = true;
                }
                ShortcutAction::NewTab => {
                    self.window_state.tab_manager.open_new_tab(nav_capacity);
                    // Empty tabs are not persisted, so no session_dirty needed here.
                }
                ShortcutAction::NextTab => {
                    self.window_state.tab_manager.cycle_tab(1);
                }
                ShortcutAction::PrevTab => {
                    self.window_state.tab_manager.cycle_tab(-1);
                }
                ShortcutAction::SwitchToTab(idx) => {
                    self.window_state.tab_manager.switch_to_tab_by_index(idx);
                }
                ShortcutAction::SwitchToPlugin(idx) => {
                    self.open_plugin_by_index(idx);
                }
            }
        }
    }

    /// Open or focus the `idx`-th interactive plugin (`data-source` or `new-ui-component`).
    fn open_plugin_by_index(&mut self, idx: usize) {
        let Some(manager) = self.core.plugins.manager() else {
            return;
        };
        let mut plugins: Vec<crate::plugin::Plugin> = manager
            .registry
            .get_all_plugins()
            .into_iter()
            .filter(|p| {
                p.capabilities
                    .contains(&crate::plugin::Capability::DataSource)
                    || p.capabilities
                        .contains(&crate::plugin::Capability::NewUIComponent)
            })
            .cloned()
            .collect();
        plugins.sort_by(|a, b| a.name.cmp(&b.name));
        let Some(plugin) = plugins.get(idx) else {
            return;
        };
        Self::open_plugin_tab(
            &mut self.window_state.tab_manager,
            &manager,
            &plugin.id,
            None,
            &self.core.settings,
        );
        self.core.session_dirty = true;
    }

    /// If the active tab is hosting a plugin pane that declared `[[shortcuts]]`,
    /// match and dispatch any triggered custom shortcut as a `"shortcut"` event.
    fn dispatch_active_plugin_shortcut(&mut self, ctx: &egui::Context) {
        let Some(manager) = self.core.plugins.manager() else {
            return;
        };
        let Some(tab_id) = self.window_state.tab_manager.active_tab_id() else {
            return;
        };
        let Some(tab) = self.window_state.tab_manager.tabs.get(&tab_id) else {
            return;
        };
        let Some(pane) = tab.active_plugin_pane.as_ref() else {
            return;
        };
        let Some(plugin_meta) = manager.registry.get_by_id(&pane.plugin_id) else {
            return;
        };
        if plugin_meta.shortcuts.is_empty() {
            return;
        }
        if let Some(shortcut_id) = ShortcutHandler::match_plugin_shortcuts(
            ctx,
            &plugin_meta.shortcuts,
            &self.core.settings.shortcuts,
        ) {
            self.dispatch_plugin_event_for(
                tab_id,
                crate::plugin::render_node::UiEvent {
                    widget_id: shortcut_id,
                    kind: "shortcut".to_string(),
                    value: String::new(),
                },
            );
        }
    }

    fn update_window_title(&mut self, ctx: &egui::Context) {
        // active_tab_id() borrows mutably; store result before the immutable tabs lookup.
        let active_id = self.window_state.tab_manager.active_tab_id();
        let title = active_id
            .and_then(|id| self.window_state.tab_manager.tabs.get(&id))
            .and_then(|tab| tab.file_path.as_deref())
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            .map(|name| format!("Thoth — {}", name))
            .unwrap_or_else(|| "Thoth — JSON & NDJSON Viewer".to_owned());
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(title));
    }

    /// Build an `ActivePluginPane`, snapshotting the plugin's tab title/icon so the
    /// dock label can be rendered cheaply without locking the WASM store each frame.
    fn make_plugin_pane(
        plugin_id: String,
        loader: Box<dyn PluginCore>,
        ui_output: crate::plugin::render_node::UiOutput,
    ) -> crate::state::ActivePluginPane {
        let cached_tab_title = loader.tab_title();
        let cached_tab_icon = loader.tab_icon();
        crate::state::ActivePluginPane {
            plugin_id,
            display_url: String::new(),
            ui_output,
            loader,
            cached_tab_title,
            cached_tab_icon,
        }
    }

    /// Forward a UI event to the plugin pane on a specific tab (used so async HTTP
    /// results land in the tab that originated them, not whichever tab is active).
    fn dispatch_plugin_event_for(
        &mut self,
        tab_id: crate::app::tab_manager::TabId,
        event: crate::plugin::render_node::UiEvent,
    ) {
        // Reserved system action: a producer plugin asked to open Chart Studio
        // bound to its own tab. Handled by the host, not forwarded to the plugin.
        if event.kind == "click" && event.widget_id == thoth_plugin_sdk::actions::OPEN_IN_CHARTS {
            self.open_charts_for(tab_id);
            return;
        }
        // Reserved system action: a DataView's Export dropdown picked an exporter
        // plugin for its dataset. Value = {"handle","exporter"}. Host-handled.
        if event.kind == "click" && event.widget_id == thoth_plugin_sdk::actions::EXPORT_DATASET {
            self.export_dataset(&event.value);
            return;
        }
        let mut handled = false;
        if let Some(tab) = self.window_state.tab_manager.tabs.get_mut(&tab_id)
            && let Some(pane) = tab.active_plugin_pane.as_mut()
        {
            let Some(ui) = pane.loader.as_ui() else {
                tab.error = Some(crate::error::ThothError::Unknown {
                    message: format!("Plugin '{}' has no UI facet", pane.plugin_id),
                });
                return;
            };
            match ui.handle_event(event) {
                Ok(new_output) => {
                    pane.ui_output = new_output;
                    // Title/icon may change in response to the event.
                    pane.cached_tab_title = pane.loader.tab_title();
                    pane.cached_tab_icon = pane.loader.tab_icon();
                    if let Ok(sidebar) = ui.render_sidebar() {
                        tab.plugin_sidebar_output = sidebar;
                    }
                    handled = true;
                }
                Err(e) => {
                    tab.error = Some(crate::error::ThothError::Unknown {
                        message: e.to_string(),
                    });
                }
            }
        }
        // A plugin interaction may have changed its persisted state (e.g. edited
        // SQL, switched database), so mark the session dirty. The actual write is
        // skipped by `save_session_if_dirty` when the serialized tabs are unchanged.
        if handled {
            self.core.session_dirty = true;
        }
    }

    /// Open a pure ui-component plugin in a tab (reusing an empty active tab or a
    /// new one), optionally seeding it with a saved state blob.
    /// Instantiate the right loader for a plugin based on its capabilities:
    /// data-source plugins (which import http-client) use the data-source loader;
    /// pure ui-component plugins use the ui-component loader.
    fn build_plugin_loader(
        manager: &crate::plugin::manager::PluginManager,
        plugin_id: &str,
        settings: &settings::Settings,
    ) -> Option<Box<dyn PluginCore>> {
        use crate::plugin::Capability;
        let plugin = manager.registry.get_by_id(plugin_id)?;
        if plugin.capabilities.contains(&Capability::DataSource) {
            use crate::plugin::network_policy::NetworkPolicy;
            let user_policy = settings
                .plugins
                .network_policies
                .get(plugin_id)
                .cloned()
                .unwrap_or_default();
            let policy = NetworkPolicy::from_plugin_and_settings(
                &plugin.network.clone().unwrap_or_default(),
                &user_policy,
            );
            manager
                .open_data_source(plugin_id, policy)
                .ok()
                .map(|l| Box::new(l) as Box<dyn PluginCore>)
        } else if plugin.capabilities.contains(&Capability::NewUIComponent) {
            manager
                .open_ui_component(plugin_id)
                .ok()
                .map(|l| Box::new(l) as Box<dyn PluginCore>)
        } else {
            None
        }
    }

    fn open_ui_component_tab(&mut self, plugin_id: &str, initial_state: Option<&str>) {
        let Some(manager) = self.core.plugins.manager() else {
            return;
        };
        let Some(loader) = Self::build_plugin_loader(&manager, plugin_id, &self.core.settings)
        else {
            if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                tab.error = Some(crate::error::ThothError::Unknown {
                    message: format!("Failed to load plugin '{plugin_id}'"),
                });
            }
            return;
        };
        if let Some(state) = initial_state {
            let _ = loader.init_with_state(state);
        }
        let Some(ui) = loader.as_ui() else {
            if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                tab.error = Some(crate::error::ThothError::Unknown {
                    message: format!("Plugin '{plugin_id}' does not expose a UI component"),
                });
            }
            return;
        };
        let ui_output = match ui.render_ui() {
            Ok(output) => output,
            Err(error) => {
                if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                    tab.error = Some(error);
                }
                return;
            }
        };
        let sidebar_output = ui.render_sidebar().ok().flatten();
        let nav_capacity = self.core.settings.performance.navigation_history_size;
        let tab_id = if self
            .window_state
            .tab_manager
            .active_tab_mut()
            .is_some_and(|t| t.is_empty())
        {
            self.window_state.tab_manager.active_tab_id().unwrap()
        } else {
            self.window_state.tab_manager.open_new_tab(nav_capacity)
        };
        if let Some(t) = self.window_state.tab_manager.tabs.get_mut(&tab_id) {
            t.active_plugin_pane = Some(Self::make_plugin_pane(
                plugin_id.to_string(),
                loader,
                ui_output,
            ));
            t.plugin_sidebar_output = sidebar_output;
        }
        self.core.session_dirty = true;
    }

    /// Handle a plugin-initiated `open-tab` request: always open a fresh instance
    /// in a new tab, seeded with the requested initial state.
    fn open_ui_component_tab_from_request(
        &mut self,
        req: crate::plugin::plugin_ui_host::TabOpenRequest,
    ) {
        let Some(manager) = self.core.plugins.manager() else {
            return;
        };
        let Some(loader) = Self::build_plugin_loader(&manager, &req.plugin_id, &self.core.settings)
        else {
            return;
        };
        if let Some(state) = req.initial_state.as_deref() {
            let _ = loader.init_with_state(state);
        }
        let Some(ui) = loader.as_ui() else {
            return;
        };
        let Ok(ui_output) = ui.render_ui() else {
            return;
        };
        let sidebar_output = ui.render_sidebar().ok().flatten();
        let nav_capacity = self.core.settings.performance.navigation_history_size;
        let tab_id = self.window_state.tab_manager.open_new_tab(nav_capacity);
        if let Some(t) = self.window_state.tab_manager.tabs.get_mut(&tab_id) {
            let mut pane = Self::make_plugin_pane(req.plugin_id.clone(), loader, ui_output);
            // Prefer the title/icon the plugin passed to open-tab if it didn't
            // override them via tab-title/tab-icon.
            if pane.cached_tab_title.is_none() && !req.title.is_empty() {
                pane.cached_tab_title = Some(req.title);
            }
            if pane.cached_tab_icon.is_none() {
                pane.cached_tab_icon = req.icon;
            }
            t.active_plugin_pane = Some(pane);
            t.plugin_sidebar_output = sidebar_output;
        }
        self.core.session_dirty = true;
    }

    /// Ensure a tab-independent sidebar runtime is mounted for `plugin_id`,
    /// reusing the existing one if it already hosts this plugin.
    fn ensure_sidebar_plugin(&mut self, plugin_id: &str) {
        if self
            .sidebar_plugin
            .as_ref()
            .is_some_and(|s| s.plugin_id == plugin_id)
        {
            return;
        }
        let Some(manager) = self.core.plugins.manager() else {
            return;
        };
        let Some(loader) = Self::build_plugin_loader(&manager, plugin_id, &self.core.settings)
        else {
            return;
        };
        let output = loader
            .as_ui()
            .and_then(|ui| ui.render_sidebar().ok().flatten());
        self.sidebar_plugin = Some(SidebarPluginRuntime {
            plugin_id: plugin_id.to_string(),
            loader,
            output,
        });
    }

    /// Forward a widget event from the mounted plugin sidebar to its loader and
    /// refresh the cached sidebar output. (Tab-open requests it raises are drained
    /// in `poll_plugin_panes`.)
    fn dispatch_sidebar_event(&mut self, event: crate::plugin::render_node::UiEvent) {
        if let Some(rt) = self.sidebar_plugin.as_mut() {
            let Some(ui) = rt.loader.as_ui() else {
                return;
            };
            match ui.handle_event(event) {
                Ok(_) => {
                    rt.output = ui.render_sidebar().ok().flatten();
                }
                Err(e) => {
                    eprintln!("Plugin sidebar event error: {e}");
                }
            }
        }
    }

    /// Drain OS-dispatched file open requests (e.g. macOS Apple Events) and
    /// load the most recent one. Called once per frame from `update()`.
    ///
    /// This mirrors the existing `poll_plugin_http_results` pattern: a
    /// platform-specific handler enqueues paths from a callback thread, and
    /// we drain them on the UI thread each frame.
    pub fn poll_os_open_requests(&mut self) {
        let paths = crate::platform::drain_open_requests();
        if let Some(path) = paths.into_iter().last() {
            self.core.dispatch_event(CoreEvent::OpenFile(path));
        }

        for action in self.core.tick() {
            match action {
                CoreAction::OpenFile(path) => {
                    // Add to recent files (same as toolbar / sidebar open-file paths)
                    if let Some(path_str) = path.to_str() {
                        self.core.persistent_state.add_recent_file(
                            path_str.to_string(),
                            self.core.settings.performance.max_recent_files,
                        );
                        let _ = self.core.persistent_state.save();
                    }

                    let nav_capacity = self.core.settings.performance.navigation_history_size;
                    self.window_state.tab_manager.open_file(path, nav_capacity);
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                        tab.error = None;
                    }
                }
            }
        }
    }

    /// Drive every open plugin tab once per frame, before rendering:
    ///  * deliver completed async HTTP results to the tab that originated them,
    ///  * re-dispatch consent-approved retries,
    ///  * open any tabs the plugins requested via `open-tab`,
    ///  * fire on-tab-focused / on-tab-blurred when the active tab changes.
    fn poll_plugin_panes(&mut self, ctx: &egui::Context) {
        use crate::app::tab_manager::TabId;
        use crate::plugin::plugin_ui_host::{PluginHttpRequest, TabOpenRequest};
        use crate::plugin::render_node::UiEvent;

        // Collect drained items into owned vecs BEFORE mutating the tab manager
        // (opening tabs / dispatching events borrows it mutably).
        let ids: Vec<TabId> = self.window_state.tab_manager.tabs.keys().copied().collect();
        let mut http_dispatch: Vec<(TabId, UiEvent)> = Vec::new();
        let mut query_dispatch: Vec<(TabId, UiEvent)> = Vec::new();
        let mut ws_dispatch: Vec<(TabId, UiEvent)> = Vec::new();
        let mut retry_dispatch: Vec<(TabId, String, PluginHttpRequest)> = Vec::new();
        let mut tab_open_reqs: Vec<TabOpenRequest> = Vec::new();
        let mut needs_repaint = false;

        for id in &ids {
            let Some(tab) = self.window_state.tab_manager.tabs.get(id) else {
                continue;
            };
            let Some(pane) = tab.active_plugin_pane.as_ref() else {
                continue;
            };
            // Spawn workers for newly-submitted queries (always — just enqueues).
            pane.loader.pump_queries();
            // Fold async results only when no query worker holds the Store mutex:
            // dispatching calls `handle_event`, which takes that mutex, so draining
            // while busy would block the UI thread. Results stay queued (and
            // `has_pending_*` keeps a repaint scheduled) until the worker frees it.
            if !pane.loader.busy() {
                for (request_id, outcome) in pane.loader.drain_http_results() {
                    http_dispatch.push((*id, build_http_response_event(request_id, outcome)));
                }
                for (request_id, result) in pane.loader.drain_query_results() {
                    query_dispatch.push((*id, build_query_result_event(request_id, result)));
                }
                for (conn_id, event) in pane.loader.drain_ws_events() {
                    ws_dispatch.push((*id, build_ws_event(conn_id, event)));
                }
            }
            for (request_id, req) in pane.loader.drain_retry_requests() {
                retry_dispatch.push((*id, request_id, req));
            }
            tab_open_reqs.extend(pane.loader.drain_tab_open_requests());
            if pane.loader.has_pending_http() || pane.loader.has_pending_query() {
                needs_repaint = true;
            }
        }

        // The mounted plugin sidebar runs independently of tabs — drive it too.
        let mut sidebar_http: Vec<UiEvent> = Vec::new();
        let mut sidebar_query: Vec<UiEvent> = Vec::new();
        let mut sidebar_ws: Vec<UiEvent> = Vec::new();
        let mut sidebar_retry: Vec<(String, PluginHttpRequest)> = Vec::new();
        if let Some(rt) = self.sidebar_plugin.as_ref() {
            rt.loader.pump_queries();
            // Same as the tab panes: defer folding async results while a query
            // worker owns the Store, so the sidebar never blocks the UI thread.
            if !rt.loader.busy() {
                for (request_id, outcome) in rt.loader.drain_http_results() {
                    sidebar_http.push(build_http_response_event(request_id, outcome));
                }
                for (request_id, result) in rt.loader.drain_query_results() {
                    sidebar_query.push(build_query_result_event(request_id, result));
                }
                for (conn_id, event) in rt.loader.drain_ws_events() {
                    sidebar_ws.push(build_ws_event(conn_id, event));
                }
            }
            // Consent-approved retries must be replayed here too, or a sidebar
            // plugin's submit()/query stalls after the user approves the host.
            for (request_id, req) in rt.loader.drain_retry_requests() {
                sidebar_retry.push((request_id, req));
            }
            tab_open_reqs.extend(rt.loader.drain_tab_open_requests());
            if rt.loader.has_pending_http() || rt.loader.has_pending_query() {
                needs_repaint = true;
            }
        }

        for (id, event) in http_dispatch {
            self.dispatch_plugin_event_for(id, event);
        }
        for (id, event) in query_dispatch {
            self.dispatch_plugin_event_for(id, event);
        }
        for (id, event) in ws_dispatch {
            self.dispatch_plugin_event_for(id, event);
        }
        for event in sidebar_http {
            self.dispatch_sidebar_event(event);
        }
        for event in sidebar_query {
            self.dispatch_sidebar_event(event);
        }
        for event in sidebar_ws {
            self.dispatch_sidebar_event(event);
        }

        for (request_id, req) in sidebar_retry {
            if let Some(rt) = self.sidebar_plugin.as_ref() {
                rt.loader.dispatch_approved_request(request_id, req);
            }
            self.dispatch_sidebar_event(UiEvent {
                widget_id: "consent-approved".to_string(),
                kind: "notify".to_string(),
                value: String::new(),
            });
            ctx.request_repaint();
        }

        for (id, request_id, req) in retry_dispatch {
            if let Some(tab) = self.window_state.tab_manager.tabs.get(&id)
                && let Some(pane) = tab.active_plugin_pane.as_ref()
            {
                pane.loader.dispatch_approved_request(request_id, req);
            }
            self.dispatch_plugin_event_for(
                id,
                UiEvent {
                    widget_id: "consent-approved".to_string(),
                    kind: "notify".to_string(),
                    value: String::new(),
                },
            );
            ctx.request_repaint();
        }

        for req in tab_open_reqs {
            self.open_ui_component_tab_from_request(req);
        }

        // Tab focus/blur lifecycle: notify plugins when the active tab changes.
        let active = self.window_state.tab_manager.active_tab_id();
        if active != self.core.last_active_plugin_tab {
            if let Some(prev) = self.core.last_active_plugin_tab
                && let Some(tab) = self.window_state.tab_manager.tabs.get(&prev)
                && let Some(pane) = tab.active_plugin_pane.as_ref()
            {
                pane.loader.on_tab_blurred();
            }
            if let Some(cur) = active
                && let Some(tab) = self.window_state.tab_manager.tabs.get(&cur)
                && let Some(pane) = tab.active_plugin_pane.as_ref()
            {
                pane.loader.on_tab_focused();
            }
            self.core.last_active_plugin_tab = active;
        }

        if needs_repaint {
            ctx.request_repaint();
        }
    }

    fn render_toolbar(&mut self, ui: &mut egui::Ui) {
        #[cfg(feature = "profiling")]
        puffin::profile_function!();

        let (file_type, file_path_opt, can_go_back, can_go_forward) =
            if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                let back = tab.navigation_history.can_go_back();
                let fwd = tab.navigation_history.can_go_forward();
                (tab.file_type, tab.file_path.clone(), back, fwd)
            } else {
                // TODO: Check if this needs fixing
                (FileKind::default(), None, false, false)
            };

        let output = self.window_state.toolbar.render(
            ui,
            components::toolbar::ToolbarProps {
                file_type: &file_type,
                dark_mode: self.core.settings.dark_mode,
                shortcuts: &self.core.settings.shortcuts,
                file_path: file_path_opt.as_deref(),
                is_fullscreen: ui
                    .ctx()
                    .input(|i: &egui::InputState| i.viewport().fullscreen.unwrap_or(false)),
                can_go_back,
                can_go_forward,
                plugins_enabled: self.core.settings.plugins.enabled,
            },
        );

        let nav_capacity = self.core.settings.performance.navigation_history_size;

        for event in output.events {
            match event {
                components::toolbar::ToolbarEvent::FileOpen { path, file_type } => {
                    if let Some(path_str) = path.to_str() {
                        self.core.persistent_state.add_recent_file(
                            path_str.to_string(),
                            self.core.settings.performance.max_recent_files,
                        );
                        let _ = self.core.persistent_state.save();
                    }
                    let id = self.window_state.tab_manager.open_file(path, nav_capacity);
                    if let Some(tab) = self.window_state.tab_manager.tabs.get_mut(&id) {
                        tab.file_type = file_type;
                        tab.error = None;
                    }
                }
                components::toolbar::ToolbarEvent::OpenRemote => {
                    self.remote_open_modal.show_dialog();
                }
                components::toolbar::ToolbarEvent::CloseTab => {
                    let was_empty = self.window_state.tab_manager.close_active_tab();
                    let now_empty = self.window_state.tab_manager.tabs.is_empty();
                    if was_empty && now_empty {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    } else {
                        self.window_state.tab_manager.ensure_non_empty(nav_capacity);
                    }
                    self.core.session_dirty = true;
                }
                components::toolbar::ToolbarEvent::NewWindow => {
                    self.create_new_window();
                }
                components::toolbar::ToolbarEvent::ToggleTheme => {
                    self.core.settings.dark_mode = !self.core.settings.dark_mode;
                    self.core.settings_changed = true;
                }
                components::toolbar::ToolbarEvent::OpenSettings => {
                    self.open_settings_window(ui.ctx());
                }
                components::toolbar::ToolbarEvent::NavigateBack => {
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut()
                        && let Some(path) = tab.navigation_history.back()
                    {
                        tab.central_panel.navigate_to_path(path);
                    }
                }
                components::toolbar::ToolbarEvent::NavigateForward => {
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut()
                        && let Some(path) = tab.navigation_history.forward()
                    {
                        tab.central_panel.navigate_to_path(path);
                    }
                }
            }
        }

        // Poll native menu bar events (macOS / Windows).
        // Linux falls back to the egui in-window menu bar rendered by toolbar.rs.
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        for action in crate::platform::native_menu::poll_events() {
            use crate::platform::native_menu::MenuAction;
            match action {
                MenuAction::OpenFile => {
                    let plugins_enabled = self.core.settings.plugins.enabled;
                    if let Some(path) = crate::app::pick_file(plugins_enabled)
                        && let Some(file_type) =
                            crate::components::toolbar::infer_file_type_pub(&path)
                    {
                        if let Some(path_str) = path.to_str() {
                            self.core.persistent_state.add_recent_file(
                                path_str.to_string(),
                                self.core.settings.performance.max_recent_files,
                            );
                            let _ = self.core.persistent_state.save();
                        }
                        let id = self.window_state.tab_manager.open_file(path, nav_capacity);
                        if let Some(tab) = self.window_state.tab_manager.tabs.get_mut(&id) {
                            tab.file_type = file_type;
                            tab.error = None;
                        }
                    }
                }
                MenuAction::OpenRemote => self.remote_open_modal.show_dialog(),
                MenuAction::NewWindow => self.create_new_window(),
                MenuAction::CloseTab => {
                    let was_empty = self.window_state.tab_manager.close_active_tab();
                    let now_empty = self.window_state.tab_manager.tabs.is_empty();
                    if was_empty && now_empty {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    } else {
                        self.window_state.tab_manager.ensure_non_empty(nav_capacity);
                    }
                    self.core.session_dirty = true;
                }
                MenuAction::OpenSettings => self.open_settings_window(ui.ctx()),
            }
        }
    }

    fn save_settings_if_changed(&mut self) {
        if self.core.settings_changed {
            if let Err(e) = self.core.settings.save() {
                eprintln!("Failed to save settings: {}", e);
            }
            self.core.settings_changed = false;
        }
    }

    /// Re-open tabs saved from the previous session.
    /// Returns `(deferred_plugin_ids, active_tab_index)`.
    /// - `deferred_plugin_ids`: plugin IDs that couldn't be opened yet because
    ///   the core plugin runtime was still initializing; retried via
    ///   `poll_pending_plugin_restores()`.
    /// - `active_tab_index`: the dock-order index to switch to after all tabs are open.
    fn restore_tab_session(
        tab_manager: &mut crate::app::TabManager,
        persistent_state: &PersistentState,
        settings: &settings::Settings,
    ) -> (Vec<(String, Option<String>)>, usize) {
        use crate::app::persistent_state::PersistedTabKind;

        let nav_capacity = settings.performance.navigation_history_size;
        let persisted = persistent_state.get_open_tabs().to_vec();
        let active_tab_index = persistent_state.get_active_tab_index();
        let mut deferred_plugins = Vec::new();

        for tab in &persisted {
            match &tab.kind {
                PersistedTabKind::File { path } => {
                    let p = std::path::PathBuf::from(path);
                    if p.exists() {
                        tab_manager.open_file(p, nav_capacity);
                    }
                }
                PersistedTabKind::Chart { state } => {
                    if let Some(chart) =
                        crate::components::chart_studio::ChartTab::from_persisted_json(state)
                    {
                        let id = if tab_manager.active_tab_mut().is_some_and(|t| t.is_empty()) {
                            tab_manager.active_tab_id().unwrap()
                        } else {
                            tab_manager.open_new_tab(nav_capacity)
                        };
                        if let Some(t) = tab_manager.tabs.get_mut(&id) {
                            t.chart = Some(chart);
                        }
                    }
                }
                PersistedTabKind::Plugin { plugin_id, state } => {
                    // Plugin initialization begins after the app core is installed,
                    // so plugin tabs are restored by the non-blocking poll loop.
                    deferred_plugins.push((plugin_id.clone(), state.clone()));
                }
            }
        }

        (deferred_plugins, active_tab_index)
    }

    /// Try to open a single plugin tab. Shared by initial restore and the deferred poll loop.
    /// Picks the loader by capability: data-source plugins (which need http-client) use the
    /// data-source loader; pure ui-component plugins use the ui-component loader. `state` is
    /// the persisted per-tab blob, replayed via `init-with-state` after instantiation.
    fn open_plugin_tab(
        tab_manager: &mut crate::app::TabManager,
        manager: &crate::plugin::manager::PluginManager,
        plugin_id: &str,
        state: Option<&str>,
        settings: &settings::Settings,
    ) {
        let nav_capacity = settings.performance.navigation_history_size;
        let Some(loader) = Self::build_plugin_loader(manager, plugin_id, settings) else {
            return;
        };

        if let Some(s) = state {
            let _ = loader.init_with_state(s);
        }
        let Some(ui) = loader.as_ui() else {
            return;
        };
        let Ok(ui_output) = ui.render_ui() else {
            return;
        };
        let sidebar_output = ui.render_sidebar().ok().flatten();
        let tab_id = if tab_manager.active_tab_mut().is_some_and(|t| t.is_empty()) {
            tab_manager.active_tab_id().unwrap()
        } else {
            tab_manager.open_new_tab(nav_capacity)
        };
        if let Some(t) = tab_manager.tabs.get_mut(&tab_id) {
            t.active_plugin_pane = Some(Self::make_plugin_pane(
                plugin_id.to_string(),
                loader,
                ui_output,
            ));
            t.plugin_sidebar_output = sidebar_output;
        }
    }

    /// Called each frame from `update()`. Once the core plugin runtime is ready, drains
    /// `pending_plugin_restores` and opens each plugin tab, then applies the
    /// saved active-tab index.
    fn poll_pending_plugin_restores(&mut self) {
        if self.core.pending_plugin_restores.is_empty() {
            return;
        }
        use crate::plugin::runtime::PluginRuntimeState;
        let manager = match self.core.plugins.state() {
            PluginRuntimeState::Loading => return,
            PluginRuntimeState::Disabled => None,
            PluginRuntimeState::Ready(manager) => Some(manager),
        };
        let plugin_ids = std::mem::take(&mut self.core.pending_plugin_restores);
        if let Some(manager) = manager {
            for (plugin_id, state) in &plugin_ids {
                Self::open_plugin_tab(
                    &mut self.window_state.tab_manager,
                    &manager,
                    plugin_id,
                    state.as_deref(),
                    &self.core.settings,
                );
            }
            self.core.session_dirty = true;
        }

        // All deferred tabs are now open — apply the saved active-tab index.
        if let Some(idx) = self.core.session_restore_active_index.take() {
            self.window_state.tab_manager.switch_to_tab_by_index(idx);
        }
    }

    /// Prompt once on first load for any loaded plugin that declares host
    /// `permissions` in `plugin.toml` not yet recorded in `Settings` (#119).
    fn poll_plugin_capability_prompts(&self) {
        let Some(manager) = self.core.plugins.manager() else {
            return;
        };
        for plugin in manager.registry.get_all_plugins() {
            if plugin.permissions.is_empty()
                || self
                    .core
                    .settings
                    .plugins
                    .capability_grants
                    .contains_key(&plugin.id)
                || !crate::plugin::capability_grants::mark_prompted(&plugin.id)
            {
                continue;
            }
            let allow_id = plugin.id.clone();
            let allow_perms = plugin.permissions.clone();
            let deny_id = plugin.id.clone();
            crate::consent::manager::ConsentManager::push_capability_consent(
                &plugin.id,
                &plugin.name,
                &plugin.permissions,
                std::sync::Arc::new(move |_| {
                    crate::plugin::capability_grants::grant(&allow_id, &allow_perms);
                }),
                std::sync::Arc::new(move |_| {
                    crate::plugin::capability_grants::deny(&deny_id);
                }),
            );
        }
    }

    /// Snapshot the current open tabs and write them to persistent_state, then save to disk.
    fn save_session_if_dirty(&mut self) {
        if !self.core.session_dirty {
            return;
        }

        use crate::app::persistent_state::{PersistedTab, PersistedTabKind};

        let ordered_ids = self.window_state.tab_manager.ordered_tab_ids();
        let active_id = self.window_state.tab_manager.active_tab_id();

        let mut active_tab_index: usize = 0;
        let mut persisted_index: usize = 0;

        let tabs: Vec<PersistedTab> = ordered_ids
            .into_iter()
            .filter_map(|id| {
                let tab = self.window_state.tab_manager.tabs.get(&id)?;
                let entry = tab
                    .chart
                    .as_ref()
                    .map(|chart| PersistedTab {
                        kind: PersistedTabKind::Chart {
                            state: chart.to_persisted_json(),
                        },
                    })
                    .or_else(|| {
                        tab.file_path.as_ref().map(|path| PersistedTab {
                            kind: PersistedTabKind::File {
                                path: path.to_string_lossy().into_owned(),
                            },
                        })
                    })
                    .or_else(|| {
                        tab.active_plugin_pane.as_ref().map(|pane| PersistedTab {
                            kind: PersistedTabKind::Plugin {
                                plugin_id: pane.plugin_id.clone(),
                                state: pane.loader.get_state().ok().flatten(),
                            },
                        })
                    });
                if entry.is_some() {
                    if Some(id) == active_id {
                        active_tab_index = persisted_index;
                    }
                    persisted_index += 1;
                }
                entry
            })
            .collect();

        // Nothing structural or state-wise changed since the last write (a plugin
        // event that didn't touch persisted state, e.g. opening a dropdown) — clear
        // the flag without touching disk so typing/interaction doesn't churn I/O.
        if tabs == self.core.persistent_state.get_open_tabs()
            && active_tab_index == self.core.persistent_state.get_active_tab_index()
        {
            self.core.session_dirty = false;
            return;
        }

        self.core
            .persistent_state
            .set_open_tabs(tabs, active_tab_index);
        if let Err(e) = self.core.persistent_state.save() {
            eprintln!("Failed to save tab session: {e}");
        } else {
            self.core.session_dirty = false;
        }
    }

    fn render_status_bar(&mut self, ui: &mut egui::Ui) {
        #[cfg(feature = "profiling")]
        puffin::profile_function!();

        // Reconcile the process-global signal registry with the plugin instances
        // that still have a live pane, so a closed pane's signals stop showing.
        let open_instances: std::collections::HashSet<String> = self
            .window_state
            .tab_manager
            .tabs
            .iter()
            .map(|(id, t)| match t.active_plugin_pane.as_ref() {
                // Plugin producer/consumer instances.
                Some(p) => p.loader.instance_id().to_string(),
                // Core file tabs act as dataset producers under a stable marker.
                // Keyed on the tab existing, not on `file_path` — that is set an
                // event later than the sheet is published, so testing it here
                // would reap a freshly-opened file on its very first frame.
                None => format!("core#{id}"),
            })
            .collect();
        crate::plugin::signals::retain_instances(&open_instances);
        // Datasets are cleared when their producing instance closes too.
        crate::papyrus::retain_instances(&open_instances);
        // Release cached plugin renders whose dataset is gone (producer closed).
        let live_handles: std::collections::HashSet<String> =
            crate::papyrus::list().into_iter().map(|m| m.id).collect();
        prune_render_cache(&live_handles);

        let (file_path_opt, file_type, total_items, error_present, selected_path, active_plugin_id) =
            if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                let sel_path = tab.central_panel.get_selected_path().cloned();
                // A plugin pane tab: (plugin_id, instance_id) drives the
                // instance-scoped status bar.
                let plugin_id = tab
                    .active_plugin_pane
                    .as_ref()
                    .map(|p| (p.plugin_id.clone(), p.loader.instance_id().to_string()));
                (
                    tab.file_path.clone(),
                    tab.file_type,
                    tab.total_items,
                    tab.error.is_some(),
                    sel_path,
                    plugin_id,
                )
            } else {
                (None, FileKind::default(), 0, false, None, None)
            };

        // A filtered count belongs to the query builder's result and is not
        // wired to the status bar yet (#53 replaced the scan it used to come
        // from).
        let filtered_count: Option<usize> = None;

        let status = if filtered_count.is_some() {
            components::status_bar::StatusBarStatus::Filtered
        } else if error_present {
            components::status_bar::StatusBarStatus::Error
        } else {
            components::status_bar::StatusBarStatus::Ready
        };

        // Adopt any finished index and announce it, then report the progress of
        // whatever is still running on the active tab.
        let finished: Vec<(crate::app::tab_manager::TabId, String, usize)> = self
            .window_state
            .tab_manager
            .tabs
            .iter_mut()
            .filter_map(|(id, tab)| {
                tab.central_panel
                    .poll_index(*id)
                    .map(|(name, total)| (*id, name, total))
            })
            .collect();
        if !finished.is_empty() {
            // A finished index just added to the cache, so this is the moment
            // to bring it back under budget. Doing it here rather than on a
            // timer means the cache is only trimmed when it actually grew, and
            // never while a file is mid-index.
            let budget = self.core.settings.performance.index_cache_mb as u64 * 1024 * 1024;
            // Caches an open tab is reading from are off limits, whatever their
            // age -- evicting one would take its tab down with it.
            let in_use: std::collections::HashSet<std::path::PathBuf> = self
                .window_state
                .tab_manager
                .tabs
                .values()
                .filter_map(|t| t.file_path.as_ref())
                .filter_map(|p| crate::file::index_cache::database_path(p).ok())
                .collect();
            crate::file::index_cache::enforce_budget(budget, &in_use);
        }
        // The tab was reporting its preview's size; now it knows the real one.
        for (id, _, total) in &finished {
            if let Some(tab) = self.window_state.tab_manager.tabs.get_mut(id) {
                tab.total_items = *total;
            }
        }
        for (_, name, _) in finished {
            crate::notification::NotificationManager::notify(
                crate::notification::Notification::new(
                    "File indexed",
                    &format!("{name} is ready to browse."),
                )
                .with_kind(crate::notification::NotificationKind::Success),
            );
        }

        let active_id = self.window_state.tab_manager.active_tab_id();
        let indexing_progress: Option<f32> = active_id
            .and_then(|id| self.window_state.tab_manager.tabs.get(&id))
            .and_then(|t| match t.central_panel.index_progress() {
                Some(crate::file::indexing::Progress::Running { fraction }) => Some(fraction),
                _ => None,
            });

        let showing_preview = active_id
            .and_then(|id| self.window_state.tab_manager.tabs.get(&id))
            .is_some_and(|t| t.central_panel.showing_preview());

        let chart_summary: Option<String> = active_id
            .and_then(|id| self.window_state.tab_manager.tabs.get(&id))
            .and_then(|t| t.chart.as_ref().map(|c| c.status_summary()));

        let status_bar_output = self.window_state.status_bar.render(
            ui,
            components::status_bar::StatusBarProps {
                file_path: file_path_opt.as_deref(),
                file_type: &file_type,
                item_count: total_items,
                filtered_count,
                status,
                selected_path: selected_path.as_deref(),
                active_plugin: active_plugin_id
                    .as_ref()
                    .map(|(p, i)| (p.as_str(), i.as_str())),
                chart_summary: chart_summary.as_deref(),
                indexing: indexing_progress,
                preview: showing_preview,
            },
        );

        for event in status_bar_output.events {
            match event {
                components::status_bar::StatusBarEvent::NavigateToPath(path) => {
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                        tab.navigation_history.push(path.clone());
                        tab.central_panel.navigate_to_path(path);
                    }
                }
            }
        }
    }

    /// Render the DockArea that hosts all open tabs.
    fn render_central_panel(&mut self, ui: &mut egui::Ui) {
        #[cfg(feature = "profiling")]
        puffin::profile_function!();

        let nav_capacity = self.core.settings.performance.navigation_history_size;

        let colors = ui.ctx().memory(|m| {
            m.data.get_temp::<crate::theme::ThemeColors>(egui::Id::new(
                thoth_plugin_sdk::theme::THEME_MEMORY_ID,
            ))
        });

        let mut dock_style = colors
            .map(|c| c.dock_style(ui.style()))
            .unwrap_or_else(|| egui_dock::Style::from_egui(ui.style()));
        // Hide egui_dock's thick (hardcoded 7.5px) tab-bar overflow scroll bar.
        // Overflowing tabs still scroll via wheel/trackpad while hovering the bar.
        dock_style.tab_bar.show_scroll_bar_on_overflow = false;

        let (dock_state, tabs) = self.window_state.tab_manager.borrow_parts();

        let mut viewer = crate::app::tab_manager::ThothTabViewer {
            tabs,
            settings: &self.core.settings,
            persistent_state: &mut self.core.persistent_state,
            nav_capacity,
            events: Vec::new(),
            colors,
        };

        // Use a smaller font for tab labels (egui_dock hardcodes TextStyle::Button).
        // Scoped so nothing outside the DockArea is affected.
        let events = ui
            .scope(|ui| {
                ui.style_mut().text_styles.insert(
                    egui::TextStyle::Button,
                    egui::FontId::new(12.0, egui::FontFamily::Proportional),
                );
                egui_dock::DockArea::new(dock_state)
                    .style(dock_style)
                    .show_leaf_collapse_buttons(false)
                    .show_inside(ui, &mut viewer);
                viewer.events.drain(..).collect::<Vec<_>>()
            })
            .inner;

        // Drain and process events emitted during rendering.
        let events: Vec<TabEvent> = events;
        for event in events {
            self.handle_tab_event(event, nav_capacity);
        }

        self.handle_saved_query_requests();
        self.refresh_saved_queries();
    }

    /// Show the active tab's builder the queries saved for its file, and
    /// whether the one it holds has been edited since.
    ///
    /// Recomputed per frame because it is a handful of comparisons over a
    /// per-file list, and a stale "saved" marker is worse than the cost: the
    /// dot is the only thing saying an Update is worth making.
    fn refresh_saved_queries(&mut self) {
        use thoth_plugin_sdk::components::SavedQueryRef;

        let Some(file_path) = self
            .window_state
            .tab_manager
            .active_tab_mut()
            .and_then(|tab| tab.file_path.as_ref().and_then(|p| p.to_str()))
            .map(str::to_string)
        else {
            return;
        };
        let saved: Vec<SavedQueryRef> = self
            .core
            .persistent_state
            .saved_queries(&file_path)
            .into_iter()
            .map(|q| {
                let summary = q.spec.summary();
                SavedQueryRef {
                    id: q.id.clone(),
                    name: q.name.clone(),
                    // Saying the same thing twice is noise, so a query named
                    // after what it does gets one line, not two.
                    summary: (summary != q.name).then_some(summary),
                }
            })
            .collect();

        let Some(tab) = self.window_state.tab_manager.active_tab_mut() else {
            return;
        };
        let applied = tab.central_panel.applied_query().map(str::to_string);
        let (spec, sql) = tab.central_panel.current_query();
        let dirty = applied
            .as_deref()
            .and_then(|id| self.core.persistent_state.saved_query(id))
            .is_some_and(|q| q.spec != spec || q.sql != sql);

        if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
            tab.central_panel.set_saved_queries(saved, dirty);
        }
    }

    /// Store what the active tab's query builder asked for.
    ///
    /// The builder reports the intent and never persists anything itself: only
    /// the host knows which file the query belongs to, and a query saved
    /// against the wrong file is one that fails the moment it is applied.
    /// Apply a saved query, wherever its file is.
    ///
    /// Three cases, and the user should not have to know which they are in:
    /// its file is the one in front of them, so it applies where they stand;
    /// its file is open in another tab, so that tab comes forward rather than
    /// a second copy of the file opening beside it; or the file is not open,
    /// so it opens and the query is parked until it has loaded.
    fn apply_saved_query_anywhere(&mut self, id: &str, nav_capacity: usize) {
        let Some((file_path, spec, sql)) = self
            .core
            .persistent_state
            .saved_query(id)
            .map(|q| (PathBuf::from(&q.file_path), q.spec.clone(), q.sql.clone()))
        else {
            return;
        };

        let here = self
            .window_state
            .tab_manager
            .active_tab_mut()
            .and_then(|tab| tab.file_path.clone());
        if here.as_deref() == Some(file_path.as_path())
            && let Some(tab) = self.window_state.tab_manager.active_tab_mut()
        {
            tab.central_panel.apply_saved_query(id, spec, sql);
            return;
        }

        if let Some(tab_id) = self.window_state.tab_manager.tab_for_path(&file_path) {
            self.window_state.tab_manager.focus_tab(tab_id);
            if let Some(tab) = self.window_state.tab_manager.tabs.get_mut(&tab_id) {
                tab.central_panel.apply_saved_query(id, spec, sql);
            }
            return;
        }

        let tab_id = self
            .window_state
            .tab_manager
            .open_file(file_path, nav_capacity);
        if let Some(tab) = self.window_state.tab_manager.tabs.get_mut(&tab_id) {
            tab.pending_saved_query = Some(id.to_string());
        }
        self.core.session_dirty = true;
    }

    fn handle_saved_query_requests(&mut self) {
        use thoth_plugin_sdk::components::SavedAction;

        let Some(tab) = self.window_state.tab_manager.active_tab_mut() else {
            return;
        };
        let Some(request) = tab.central_panel.take_saved_request() else {
            return;
        };
        let Some(file_path) = tab
            .file_path
            .as_ref()
            .and_then(|p| p.to_str())
            .map(str::to_string)
        else {
            return;
        };
        let (spec, sql) = tab.central_panel.current_query();

        match request {
            SavedAction::Save(name) => {
                let id = self
                    .core
                    .persistent_state
                    .save_query(file_path, name, spec, sql);
                if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                    tab.central_panel.set_applied_query(Some(id));
                }
            }
            SavedAction::Update(id) => {
                self.core.persistent_state.update_query(&id, spec, sql);
            }
            SavedAction::Apply(id) => {
                let saved = self
                    .core
                    .persistent_state
                    .saved_query(&id)
                    .map(|q| (q.spec.clone(), q.sql.clone()));
                if let Some((spec, sql)) = saved
                    && let Some(tab) = self.window_state.tab_manager.active_tab_mut()
                {
                    tab.central_panel.apply_saved_query(&id, spec, sql);
                }
            }
        }
        if let Err(e) = self.core.persistent_state.save() {
            eprintln!("Failed to save queries: {e}");
        }
    }

    fn handle_tab_event(&mut self, event: TabEvent, nav_capacity: usize) {
        match event {
            TabEvent::FileOpened {
                tab_id,
                path,
                file_type,
                total_items,
            } => {
                if let Some(path_str) = path.to_str() {
                    self.core.persistent_state.add_recent_file(
                        path_str.to_string(),
                        self.core.settings.performance.max_recent_files,
                    );
                    let _ = self.core.persistent_state.save();
                }
                let mut pending_query = None;
                if let Some(tab) = self.window_state.tab_manager.tabs.get_mut(&tab_id) {
                    tab.file_path = Some(path);
                    tab.file_type = file_type;
                    tab.total_items = total_items;
                    tab.active_plugin_pane = None;
                    tab.plugin_sidebar_output = None;
                    if let Some(pending_path) = tab.pending_navigation.take() {
                        tab.central_panel.navigate_to_path(pending_path);
                    }
                    pending_query = tab.pending_saved_query.take();
                }
                if let Some(query_id) = pending_query {
                    // Now the engine knows the file's columns, which is what
                    // the query is written in terms of.
                    let saved = self
                        .core
                        .persistent_state
                        .saved_query(&query_id)
                        .map(|q| (q.spec.clone(), q.sql.clone()));
                    if let Some((spec, sql)) = saved
                        && let Some(tab) = self.window_state.tab_manager.tabs.get_mut(&tab_id)
                    {
                        tab.central_panel.apply_saved_query(&query_id, spec, sql);
                    }
                }
                self.core.session_dirty = true;
            }
            TabEvent::FileOpenError { tab_id, error } => {
                if let Some(tab) = self.window_state.tab_manager.tabs.get_mut(&tab_id) {
                    tab.error = Some(error);
                }
            }
            TabEvent::FileClosed { tab_id } => {
                if let Some(tab) = self.window_state.tab_manager.tabs.get_mut(&tab_id) {
                    tab.file_path = None;
                    tab.total_items = 0;
                }
                self.core.session_dirty = true;
            }
            TabEvent::FileTypeChanged { tab_id, file_type } => {
                if let Some(tab) = self.window_state.tab_manager.tabs.get_mut(&tab_id) {
                    tab.file_type = file_type;
                }
            }
            TabEvent::ErrorCleared { tab_id } => {
                if let Some(tab) = self.window_state.tab_manager.tabs.get_mut(&tab_id) {
                    tab.error = None;
                }
            }
            TabEvent::PluginUiEvent { tab_id, event } => {
                self.dispatch_plugin_event_for(tab_id, event);
            }
            TabEvent::NavigationPush { tab_id, path } => {
                if let Some(tab) = self.window_state.tab_manager.tabs.get_mut(&tab_id) {
                    tab.navigation_history.push(path);
                }
            }
            TabEvent::TabClosed(id) => {
                self.window_state.tab_manager.ensure_non_empty(nav_capacity);
                let _ = id;
                self.core.session_dirty = true;
            }
            TabEvent::OpenFilePicker => {
                let nav_cap = self.core.settings.performance.navigation_history_size;
                if let Some(path) = pick_file(self.core.settings.plugins.enabled) {
                    self.window_state.tab_manager.open_file(path, nav_cap);
                }
            }
            TabEvent::OpenRecentFile(path) => {
                self.window_state.tab_manager.open_file(path, nav_capacity);
            }
            TabEvent::NewWindow => {
                // Same target as `ShortcutAction::NewWindow` (⌘N).
                self.create_new_window();
            }
            TabEvent::BrowsePlugins => {
                self.window_state.sidebar_expanded = true;
                self.window_state.sidebar_selected_section =
                    Some(components::sidebar::SidebarSection::MarketPlace);
            }
            TabEvent::ClearRecentFiles => {
                // `PersistentState` exposes no `clear_recent_files`, so the list is
                // emptied through the existing per-path removal and saved once.
                for path in self.core.persistent_state.get_recent_files().to_vec() {
                    self.core.persistent_state.remove_recent_file(&path);
                }
                let _ = self.core.persistent_state.save();
            }
            TabEvent::ChartAction { tab_id, action } => {
                use crate::components::chart_studio::ChartTabAction;
                match action {
                    ChartTabAction::Edit => self.chart_edit(tab_id),
                    ChartTabAction::Refresh => self.chart_refresh(tab_id),
                    ChartTabAction::ExportPng(rect) => self.chart_export = Some((rect, false)),
                }
            }
        }
    }

    fn render_sidebar(&mut self, ui: &mut egui::Ui) -> Option<String> {
        #[cfg(feature = "profiling")]
        puffin::profile_function!();

        use crate::components::traits::ContextComponent;

        let plugin_manager = self.core.plugins.manager();
        let ds_plugins: Vec<&crate::plugin::Plugin> = plugin_manager
            .as_deref()
            .map(|m| m.get_data_source_plugins())
            .unwrap_or_default();

        let ui_plugins: Vec<&crate::plugin::Plugin> = plugin_manager
            .as_deref()
            .map(|m| m.get_ui_component_plugins())
            .unwrap_or_default();

        // Snapshot per-tab data we need for SidebarProps (avoids complex lifetime issues).
        let current_file_path = self
            .window_state
            .tab_manager
            .active_tab_mut()
            .and_then(|tab| tab.file_path.clone());

        // The mounted plugin sidebar (independent of any tab) drives the sidebar
        // panel and the icon-highlight state.
        let sidebar_plugin_id: Option<String> =
            self.sidebar_plugin.as_ref().map(|s| s.plugin_id.clone());

        let plugin_sidebar_strings: Option<(String, String, Option<String>)> =
            sidebar_plugin_id.as_ref().and_then(|plugin_id| {
                plugin_manager
                    .as_deref()
                    .and_then(|m| m.registry.get_by_id(plugin_id))
                    .map(|p| (p.id.clone(), p.name.clone(), p.icon.clone()))
            });

        let plugin_sidebar_output = self.sidebar_plugin.as_ref().and_then(|s| s.output.clone());

        let plugin_sidebar_prop: Option<components::sidebar::PluginSidebarInfo<'_>> =
            match (&plugin_sidebar_strings, &plugin_sidebar_output) {
                (Some((id, name, icon)), Some(output)) => {
                    Some(components::sidebar::PluginSidebarInfo {
                        plugin_id: id.as_str(),
                        plugin_name: name.as_str(),
                        icon: icon.as_deref(),
                        output,
                    })
                }
                _ => None,
            };

        // Feed the Chart Studio its live source list + open-chart list.
        let producers = self.gather_producers();
        self.window_state.sidebar.set_chart_producers(producers);
        let open_charts: Vec<(crate::app::tab_manager::TabId, String)> = self
            .window_state
            .tab_manager
            .tabs
            .iter()
            .filter_map(|(id, t)| t.chart.as_ref().map(|c| (*id, c.tab_title())))
            .collect();
        self.window_state.sidebar.set_chart_open(open_charts);

        // A query is saved against the file it was written on, so the list is
        // in two halves: the open file's, which apply where the user already
        // is, and every other file's, which are bookmarks — choosing one opens
        // its file and arrives with the query applied.
        let file_for_queries = current_file_path
            .as_ref()
            .and_then(|p| p.to_str())
            .unwrap_or_default()
            .to_string();
        let saved_queries = self.core.persistent_state.saved_queries(&file_for_queries);
        let other_saved_queries: Vec<&crate::app::persistent_state::SavedQuery> = self
            .core
            .persistent_state
            .all_saved_queries()
            .into_iter()
            .filter(|q| q.file_path != file_for_queries)
            .collect();
        let applied_query = self
            .window_state
            .tab_manager
            .active_tab_mut()
            .and_then(|tab| tab.central_panel.applied_query().map(str::to_string));

        let output = self.window_state.sidebar.render(
            ui,
            components::sidebar::SidebarProps {
                recent_files: self.core.persistent_state.get_recent_files(),
                saved_queries: &saved_queries,
                other_saved_queries: &other_saved_queries,
                applied_query: applied_query.as_deref(),
                current_file_path: current_file_path.as_ref().and_then(|p| p.to_str()),
                expanded: self.window_state.sidebar_expanded,
                sidebar_width: self.core.persistent_state.get_sidebar_width(),
                selected_section: self.window_state.sidebar_selected_section.clone(),
                data_source_plugins: &ds_plugins,
                ui_component_plugins: &ui_plugins,
                active_datasource_plugin_id: sidebar_plugin_id.as_deref(),
                plugin_sidebar: plugin_sidebar_prop,
            },
        );

        let nav_capacity = self.core.settings.performance.navigation_history_size;

        for event in output.events {
            match event {
                components::sidebar::SidebarEvent::OpenFile(file_path) => {
                    let path = std::path::PathBuf::from(&file_path);
                    self.window_state.tab_manager.open_file(path, nav_capacity);
                }
                components::sidebar::SidebarEvent::RemoveRecentFile(file_path) => {
                    self.core.persistent_state.remove_recent_file(&file_path);
                    if let Err(e) = self.core.persistent_state.save() {
                        eprintln!("Failed to save recent files: {}", e);
                    }
                }
                components::sidebar::SidebarEvent::OpenFilePicker => {
                    if let Some(path) = pick_file(self.core.settings.plugins.enabled) {
                        if let Some(path_str) = path.to_str() {
                            self.core.persistent_state.add_recent_file(
                                path_str.to_string(),
                                self.core.settings.performance.max_recent_files,
                            );
                            let _ = self.core.persistent_state.save();
                        }
                        self.window_state.tab_manager.open_file(path, nav_capacity);
                    }
                }
                components::sidebar::SidebarEvent::SectionToggled(section) => {
                    if let components::sidebar::SidebarSection::DataSource { ref plugin_id } =
                        section
                    {
                        // Opening/closing a plugin's sidebar must NOT touch its tab.
                        // Mount a tab-independent sidebar runtime and toggle only the
                        // sidebar's visibility. Tabs are spawned from the sidebar's
                        // own "New tab" control (the ui-tabs open-tab import).
                        let already_showing = self.window_state.sidebar_expanded
                            && matches!(
                                &self.window_state.sidebar_selected_section,
                                Some(components::sidebar::SidebarSection::PluginSidebar { plugin_id: p })
                                    if p == plugin_id
                            );
                        if already_showing {
                            self.window_state.sidebar_expanded = false;
                            self.window_state.sidebar_selected_section = None;
                        } else {
                            self.ensure_sidebar_plugin(plugin_id);
                            if self.sidebar_plugin.is_some() {
                                self.window_state.sidebar_expanded = true;
                                self.window_state.sidebar_selected_section =
                                    Some(components::sidebar::SidebarSection::PluginSidebar {
                                        plugin_id: plugin_id.clone(),
                                    });
                            }
                        }
                    } else {
                        // Non-plugin sections: pure sidebar visibility toggle —
                        // never disturb open plugin tabs.
                        if self.window_state.sidebar_expanded
                            && self.window_state.sidebar_selected_section == Some(section.clone())
                        {
                            self.window_state.sidebar_expanded = false;
                        } else {
                            self.window_state.sidebar_expanded = true;
                            self.window_state.sidebar_selected_section = Some(section);
                        }
                    }

                    if self.core.settings.ui.remember_sidebar_state {
                        self.core
                            .persistent_state
                            .set_sidebar_expanded(self.window_state.sidebar_expanded);
                        let _ = self.core.persistent_state.save();
                    }
                }
                components::sidebar::SidebarEvent::OpenUiComponentTab(plugin_id) => {
                    self.open_ui_component_tab(&plugin_id, None);
                }
                components::sidebar::SidebarEvent::WidthChanged(new_width) => {
                    self.core.persistent_state.set_sidebar_width(new_width);
                    let _ = self.core.persistent_state.save();
                }
                components::sidebar::SidebarEvent::ApplySavedQuery(id) => {
                    self.apply_saved_query_anywhere(&id, nav_capacity);
                }
                components::sidebar::SidebarEvent::DeleteSavedQuery(id) => {
                    self.core.persistent_state.remove_query(&id);
                    // The lanes still hold it, but it is no longer saved — so
                    // the head must stop claiming it is.
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut()
                        && tab.central_panel.applied_query() == Some(id.as_str())
                    {
                        tab.central_panel.set_applied_query(None);
                    }
                    if let Err(e) = self.core.persistent_state.save() {
                        eprintln!("Failed to save queries: {e}");
                    }
                }
                components::sidebar::SidebarEvent::JumpToPath(path) => {
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                        tab.navigation_history.push(path.clone());
                        tab.central_panel.navigate_to_path(path);
                    }
                }
                components::sidebar::SidebarEvent::DataSourceQueryResult { .. } => {}
                components::sidebar::SidebarEvent::DataSourceConsentNeeded(consent_request) => {
                    eprintln!(
                        "Data source plugin {} requests consent for domain: {}",
                        consent_request.plugin_id, consent_request.domain
                    );
                }
                components::sidebar::SidebarEvent::DataSourceError(err) => {
                    if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                        tab.error = Some(crate::error::ThothError::Unknown {
                            message: format!("Data source error: {}", err),
                        });
                    }
                }
                components::sidebar::SidebarEvent::DataSourceLoading(is_loading) => {
                    if is_loading {
                        ui.spinner();
                    }
                }
                components::sidebar::SidebarEvent::PluginSidebarEvent(evt) => {
                    self.dispatch_sidebar_event(evt);
                }
                components::sidebar::SidebarEvent::OpenSettings => {
                    self.settings_dialog.open(&self.core.settings);
                }
                components::sidebar::SidebarEvent::ChartSelectSource(tab_id, relation) => {
                    self.chart_select_source(tab_id, relation.as_deref());
                }
                components::sidebar::SidebarEvent::ChartGenerate(spec) => {
                    self.chart_generate(spec);
                }
                components::sidebar::SidebarEvent::ChartFocus(tab_id) => {
                    self.focus_tab(tab_id);
                }
            }
        }

        None
    }

    /// Open tabs eligible to provide a dataset for the picker: plugin panes
    /// whose manifest declares the `data-producer` capability (and whose loader
    /// supports the call), plus every open file tab (core JSON/NDJSON and
    /// file-loader plugins are producers by default).
    fn gather_producers(&mut self) -> Vec<crate::components::chart_studio::ProducerRef> {
        use crate::components::chart_studio::{ProducerKind, ProducerRef};

        // Resolved before the tab loop, which borrows the tabs mutably.
        let manager = self.core.plugins.manager();
        fn declares_producer(
            pm: Option<&crate::plugin::manager::PluginManager>,
            plugin_id: &str,
        ) -> bool {
            pm.is_some_and(|pm| {
                pm.get_plugin_by_id(plugin_id).is_some_and(|p| {
                    p.capabilities
                        .contains(&crate::plugin::Capability::DataProducer)
                })
            })
        }
        self.window_state
            .tab_manager
            .tabs
            .iter_mut()
            .flat_map(|(id, tab)| {
                // Plugin producer tabs: must declare the capability in their
                // manifest AND export a working provide-dataset.
                if let Some(pane) = tab.active_plugin_pane.as_ref() {
                    if !pane.loader.is_data_producer()
                        || !declares_producer(manager.as_deref(), &pane.plugin_id)
                    {
                        return Vec::new();
                    }
                    let label = pane
                        .cached_tab_title
                        .clone()
                        .unwrap_or_else(|| pane.plugin_id.clone());
                    return vec![ProducerRef {
                        tab_id: *id,
                        relation: None,
                        label,
                        kind: ProducerKind::Plugin,
                    }];
                }
                // Core producer: any open file tab. This includes files loaded
                // by a file-loader plugin, because the tab's live loader
                // exposes records uniformly.
                if let Some(path) = tab.file_path.as_ref() {
                    let file = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("file")
                        .to_string();
                    // A tab is not one dataset. An object holding five arrays
                    // holds five, and a database a table each — so each is
                    // offered on its own rather than the chart following
                    // whichever the grid happens to be showing.
                    let relations = tab.central_panel.relations();
                    if relations.is_empty() {
                        return vec![ProducerRef {
                            tab_id: *id,
                            relation: None,
                            label: file,
                            kind: ProducerKind::File,
                        }];
                    }
                    return relations
                        .into_iter()
                        .map(|name| ProducerRef {
                            tab_id: *id,
                            label: format!("{file} · {name}"),
                            relation: Some(name),
                            kind: ProducerKind::File,
                        })
                        .collect();
                }
                Vec::new()
            })
            .collect()
    }

    /// A Papyrus handle for a producer tab's chosen relation.
    ///
    /// File tabs already publish themselves; a plugin producer is called on
    /// demand and its result published, so every consumer reads the same bus.
    fn producer_handle(
        &mut self,
        tab_id: crate::app::tab_manager::TabId,
        relation: Option<&str>,
    ) -> Option<String> {
        {
            let tab = self.window_state.tab_manager.tabs.get_mut(&tab_id)?;
            if tab.active_plugin_pane.is_none() {
                return tab.central_panel.handle_for_relation(relation);
            }
        }

        let (plugin_id, instance, key, name, kind, columns, rows) = {
            let tab = self.window_state.tab_manager.tabs.get(&tab_id)?;
            let pane = tab.active_plugin_pane.as_ref()?;
            let dataset = pane.loader.provide_dataset().ok()?;
            let kind = if dataset.kind.is_empty() {
                "dataset".to_string()
            } else {
                dataset.kind
            };
            let instance_id = pane.loader.instance_id().to_string();
            (
                pane.plugin_id.clone(),
                format!("{instance_id}#pull"),
                (tab_id, instance_id),
                dataset.name,
                kind,
                dataset
                    .columns
                    .into_iter()
                    .map(|(name, type_hint)| crate::papyrus::DatasetColumn { name, type_hint })
                    .collect::<Vec<_>>(),
                dataset.rows,
            )
        };

        // The plugin's own displayed dataset lives under its instance id. Pull
        // it under `<instance>#pull` so that handle stays readable, and update
        // the pull in place so both consumers share one stable handle.
        if let Some(handle) = self.pull_handles.get(&key).cloned()
            && crate::papyrus::meta(&handle).is_some()
        {
            crate::papyrus::update(&instance, &handle, columns, rows);
            return Some(handle);
        }

        let handle =
            crate::papyrus::publish(&plugin_id, &instance, name, kind, Vec::new(), columns, rows);
        if handle.is_empty() {
            return None;
        }
        self.pull_handles.insert(key, handle.clone());
        Some(handle)
    }

    /// Resolve a producer through Papyrus. Returns `None` when the tab has no
    /// bus-backed dataset (text/plugin-rendered files), so the direct loader
    /// path can take over.
    fn resolve_via_papyrus(
        &mut self,
        tab_id: crate::app::tab_manager::TabId,
        relation: Option<&str>,
    ) -> Option<ResolvedSource> {
        let handle = self.producer_handle(tab_id, relation)?;
        let meta = crate::papyrus::meta(&handle)?;
        // Text sheets are lines, not records; a chart on a plugin-rendered
        // document still goes through the loader.
        if meta.kind == "text" {
            return None;
        }

        // The 5k row cap was the file/engine contract. A plugin's
        // `provide-dataset` used to return every row, so keep that here and
        // only bound each individual read.
        let cap = if meta.kind == "file" {
            crate::file::to_dataset::CAP
        } else {
            usize::MAX
        };
        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut offset = 0u64;
        while rows.len() < cap {
            let want = (cap - rows.len()).min(crate::papyrus::MAX_READ_LIMIT as usize) as u32;
            let Some(page) = crate::papyrus::read(&handle, offset, want) else {
                // The handle disappeared mid-read; let the caller fall back to
                // the direct loader rather than charting a partial dataset.
                return None;
            };
            let got = page.rows.len() as u64;
            rows.extend(page.rows);
            offset += got;
            if got == 0 || offset >= page.total {
                break;
            }
        }

        let columns = meta
            .columns
            .into_iter()
            .map(|c| (c.name, c.type_hint))
            .collect();
        Some(ResolvedSource {
            columns,
            rows,
            handle: Some(handle),
            revision: Some(meta.revision),
        })
    }

    /// Resolve a producer tab's data, preferring the bus and falling back to
    /// the live loader for text/plugin-rendered documents.
    fn resolve_source(
        &mut self,
        tab_id: crate::app::tab_manager::TabId,
        relation: Option<&str>,
    ) -> Option<ResolvedSource> {
        if let Some(resolved) = self.resolve_via_papyrus(tab_id, relation) {
            return Some(resolved);
        }

        let tab = self.window_state.tab_manager.tabs.get_mut(&tab_id)?;
        if tab.active_plugin_pane.is_none() {
            let (cols, rows) = tab.central_panel.to_dataset_for(relation)?;
            return Some(ResolvedSource {
                columns: cols,
                rows,
                handle: None,
                revision: None,
            });
        }
        let pane = tab.active_plugin_pane.as_ref()?;
        match pane.loader.provide_dataset() {
            Ok(ds) => Some(ResolvedSource {
                columns: ds.columns,
                rows: ds.rows,
                handle: None,
                revision: None,
            }),
            Err(_) => None,
        }
    }

    /// Open Chart Studio bound to `tab_id` as its data source — the host side of
    /// a producer plugin's [`OPEN_IN_CHARTS`](thoth_plugin_sdk::actions::OPEN_IN_CHARTS)
    /// action. Preselects the tab, resolves its columns, and expands the panel.
    fn open_charts_for(&mut self, tab_id: crate::app::tab_manager::TabId) {
        // Refresh the producer list so the tab is a valid selection this frame,
        // then preselect it and resolve its columns for the axis pickers.
        let producers = self.gather_producers();
        // A tab may offer several relations; Chart opens on the one the grid
        // is showing, which is the one the user was looking at when they
        // pressed it.
        let relation = self
            .window_state
            .tab_manager
            .tabs
            .get(&tab_id)
            .and_then(|tab| tab.central_panel.showing_relation());
        let relation = producers
            .iter()
            .find(|p| p.tab_id == tab_id && p.relation == relation)
            .or_else(|| producers.iter().find(|p| p.tab_id == tab_id))
            .and_then(|p| p.relation.clone());
        self.window_state.sidebar.set_chart_producers(producers);
        self.window_state
            .sidebar
            .select_chart_source(tab_id, relation.as_deref());
        self.chart_select_source(tab_id, relation.as_deref());
        self.window_state.sidebar_expanded = true;
        self.window_state.sidebar_selected_section =
            Some(components::sidebar::SidebarSection::ChartStudio);
    }

    /// The user picked a chart data source: resolve it, cache the snapshot, and
    /// feed the column schema (name + numeric flag) to the config panel.
    /// Replace the studio's source handle, moving the pin from the old handle
    /// to the new one.
    fn set_chart_source_ref(&mut self, next: Option<crate::core::ChartSourceRef>) {
        let same = self
            .core
            .chart_source_ref
            .as_ref()
            .map(|r| r.handle.as_str())
            == next.as_ref().map(|r| r.handle.as_str());
        if !same {
            // Acquire the incoming pin before releasing the outgoing one, so a
            // handoff never leaves the new handle unprotected for eviction.
            if let Some(handle) = next.as_ref() {
                crate::papyrus::pin(&handle.handle);
            }
            if let Some(old) = self.core.chart_source_ref.take() {
                crate::papyrus::unpin(&old.handle);
            }
        }
        self.core.chart_source_ref = next;
    }

    fn chart_select_source(
        &mut self,
        tab_id: crate::app::tab_manager::TabId,
        relation: Option<&str>,
    ) {
        let Some(resolved) = self.resolve_source(tab_id, relation) else {
            Self::notify_dataset_unavailable();
            return;
        };
        let columns = columns_info(&resolved.columns, &resolved.rows);
        let colnames = resolved.columns.iter().map(|(n, _)| n.clone()).collect();
        let key = crate::components::chart_studio::source_key(tab_id, relation);
        self.core.chart_source = Some((key, colnames, resolved.rows));
        self.set_chart_source_ref(resolved.handle.map(|handle| crate::core::ChartSourceRef {
            handle,
            revision: resolved.revision.unwrap_or(0),
            tab_id,
            relation: relation.map(str::to_string),
        }));
        self.window_state.sidebar.set_chart_columns(columns);
    }

    /// Build a chart from a spec: either update the edited tab in place or open
    /// a new dock tab.
    fn chart_generate(&mut self, spec: crate::components::chart_studio::ChartSpec) {
        let key = crate::components::chart_studio::source_key(
            spec.source_tab,
            spec.source_relation.as_deref(),
        );
        let Some(resolved) = self.resolve_source(spec.source_tab, spec.source_relation.as_deref())
        else {
            Self::notify_dataset_unavailable();
            return;
        };
        let colnames: Vec<String> = resolved.columns.iter().map(|(n, _)| n.clone()).collect();
        let handle = resolved.handle.clone();
        let revision = resolved.revision;
        self.core.chart_source = Some((key, colnames.clone(), resolved.rows.clone()));
        self.set_chart_source_ref(handle.clone().map(|handle| crate::core::ChartSourceRef {
            handle,
            revision: revision.unwrap_or(0),
            tab_id: spec.source_tab,
            relation: spec.source_relation.clone(),
        }));
        self.core.chart_counter += 1;
        let mut chart = crate::components::chart_studio::ChartTab::from_spec(
            &spec,
            colnames,
            resolved.rows,
            self.core.chart_counter,
        );
        chart.set_source_ref(handle, revision);
        // Creating/updating a chart changes the persisted session.
        self.core.session_dirty = true;
        // Editing: replace the target tab's chart in place.
        if let Some(target) = spec.edit_target
            && let Some(tab) = self.window_state.tab_manager.tabs.get_mut(&target)
            && tab.chart.is_some()
        {
            tab.chart = Some(chart);
            self.window_state.tab_manager.focus_tab(target);
            return;
        }
        let nav_capacity = self.core.settings.performance.navigation_history_size;
        let id = self.window_state.tab_manager.open_new_tab(nav_capacity);
        if let Some(tab) = self.window_state.tab_manager.tabs.get_mut(&id) {
            tab.chart = Some(chart);
        }
        self.window_state.tab_manager.focus_tab(id);
    }

    /// Load a chart tab's config back into the studio panel for editing, and
    /// open the panel.
    fn chart_edit(&mut self, tab_id: crate::app::tab_manager::TabId) {
        let Some(mut spec) = self
            .window_state
            .tab_manager
            .tabs
            .get(&tab_id)
            .and_then(|t| t.chart.as_ref().map(|c| c.to_spec()))
        else {
            return;
        };
        spec.edit_target = Some(tab_id);
        // Best-effort: resolve the source's current columns so the axis pickers
        // are populated (empty if the source tab is gone).
        let key = crate::components::chart_studio::source_key(
            spec.source_tab,
            spec.source_relation.as_deref(),
        );
        let columns = match self.resolve_source(spec.source_tab, spec.source_relation.as_deref()) {
            Some(resolved) => {
                let ci = columns_info(&resolved.columns, &resolved.rows);
                let colnames = resolved.columns.iter().map(|(n, _)| n.clone()).collect();
                self.core.chart_source = Some((key, colnames, resolved.rows));
                self.set_chart_source_ref(resolved.handle.map(|handle| {
                    crate::core::ChartSourceRef {
                        handle,
                        revision: resolved.revision.unwrap_or(0),
                        tab_id: spec.source_tab,
                        relation: spec.source_relation.clone(),
                    }
                }));
                ci
            }
            None => Vec::new(),
        };
        self.window_state.sidebar.edit_chart(spec, columns);
        self.window_state.sidebar_expanded = true;
        self.window_state.sidebar_selected_section =
            Some(components::sidebar::SidebarSection::ChartStudio);
    }

    /// Re-fetch a chart tab's source data and rebuild it (incl. axis names).
    fn chart_refresh(&mut self, tab_id: crate::app::tab_manager::TabId) {
        // Refresh re-reads the relation the chart was *built* against, not
        // whatever the tab has since been switched to — that silent re-point
        // is what keying a chart on the tab alone used to allow.
        let Some((source, relation)) = self
            .window_state
            .tab_manager
            .tabs
            .get(&tab_id)
            .and_then(|t| t.chart.as_ref())
            .map(|c| (c.source_tab(), c.source_relation().map(str::to_string)))
        else {
            return;
        };
        let Some(resolved) = self.resolve_source(source, relation.as_deref()) else {
            // Tell the user once per missing-source episode, not every frame.
            if self.unavailable_charts.insert(tab_id) {
                Self::notify_dataset_unavailable();
            }
            return;
        };
        self.unavailable_charts.remove(&tab_id);
        let colnames: Vec<String> = resolved.columns.iter().map(|(n, _)| n.clone()).collect();
        let handle = resolved.handle;
        let revision = resolved.revision;
        if let Some(tab) = self.window_state.tab_manager.tabs.get_mut(&tab_id)
            && let Some(chart) = tab.chart.as_mut()
        {
            chart.update_data(colnames, resolved.rows);
            chart.set_source_ref(handle, revision);
            self.core.session_dirty = true;
        }
    }

    /// Re-read any chart source whose producer revision moved (a `dataset-bus`
    /// `update`/`append`, or a re-published relation) so the studio and open
    /// charts follow the data instead of a stale snapshot.
    /// The revision of a producer tab's own displayed dataset, when it has one.
    fn producer_revision(&self, tab_id: crate::app::tab_manager::TabId) -> Option<u64> {
        let tab = self.window_state.tab_manager.tabs.get(&tab_id)?;
        let pane = tab.active_plugin_pane.as_ref()?;
        crate::papyrus::instance_revision(pane.loader.instance_id())
    }

    fn refresh_chart_sources(&mut self) {
        // A pull handle's own revision only moves when we re-pull it. Watch the
        // producer's own displayed dataset instead, and re-pull every consumer
        // bound to it when that revision moves.
        let mut producer_tabs: Vec<crate::app::tab_manager::TabId> = Vec::new();
        if let Some(src) = &self.core.chart_source_ref {
            producer_tabs.push(src.tab_id);
        }
        producer_tabs.extend(
            self.window_state
                .tab_manager
                .tabs
                .values()
                .filter_map(|tab| tab.chart.as_ref().map(|chart| chart.source_tab())),
        );
        producer_tabs.sort_unstable();
        producer_tabs.dedup();

        for tab_id in producer_tabs {
            let Some(revision) = self.producer_revision(tab_id) else {
                continue;
            };
            if self.producer_signals.insert(tab_id, revision) == Some(revision) {
                continue;
            }

            if let Some(src) = self.core.chart_source_ref.clone()
                && src.tab_id == tab_id
                && let Some(resolved) = self.resolve_source(tab_id, src.relation.as_deref())
            {
                let key =
                    crate::components::chart_studio::source_key(tab_id, src.relation.as_deref());
                let colnames = resolved.columns.iter().map(|(n, _)| n.clone()).collect();
                let info = columns_info(&resolved.columns, &resolved.rows);
                self.core.chart_source = Some((key, colnames, resolved.rows));
                self.set_chart_source_ref(resolved.handle.map(|handle| {
                    crate::core::ChartSourceRef {
                        handle,
                        revision: resolved.revision.unwrap_or(0),
                        tab_id,
                        relation: src.relation,
                    }
                }));
                self.window_state.sidebar.set_chart_columns(info);
            }

            let charts: Vec<crate::app::tab_manager::TabId> = self
                .window_state
                .tab_manager
                .tabs
                .iter()
                .filter(|(_, tab)| {
                    tab.chart
                        .as_ref()
                        .is_some_and(|chart| chart.source_tab() == tab_id)
                })
                .map(|(id, _)| *id)
                .collect();
            for id in charts {
                self.chart_refresh(id);
            }
        }

        // The studio's selected source.
        if let Some(src) = self.core.chart_source_ref.clone() {
            let stale = crate::papyrus::meta(&src.handle)
                .map(|meta| meta.revision != src.revision)
                .unwrap_or(true);
            if stale
                && let Some(resolved) = self.resolve_source(src.tab_id, src.relation.as_deref())
            {
                let key = crate::components::chart_studio::source_key(
                    src.tab_id,
                    src.relation.as_deref(),
                );
                let colnames = resolved.columns.iter().map(|(n, _)| n.clone()).collect();
                let info = columns_info(&resolved.columns, &resolved.rows);
                self.core.chart_source = Some((key, colnames, resolved.rows));
                self.set_chart_source_ref(resolved.handle.map(|handle| {
                    crate::core::ChartSourceRef {
                        handle,
                        revision: resolved.revision.unwrap_or(0),
                        tab_id: src.tab_id,
                        relation: src.relation,
                    }
                }));
                self.window_state.sidebar.set_chart_columns(info);
            }
        }

        // Open chart tabs whose source handle moved (or was released).
        let stale: Vec<crate::app::tab_manager::TabId> = self
            .window_state
            .tab_manager
            .tabs
            .iter()
            .filter_map(|(id, tab)| {
                let (handle, revision) = tab.chart.as_ref()?.source_ref()?;
                match crate::papyrus::meta(handle) {
                    Some(meta) if meta.revision == revision => None,
                    _ => Some(*id),
                }
            })
            .collect();
        for id in stale {
            self.chart_refresh(id);
        }
    }

    fn notify_dataset_unavailable() {
        crate::notification::NotificationManager::notify_error(
            crate::notification::Notification::new(
                "Dataset unavailable",
                "Could not read this source as a table.",
            ),
        );
    }

    /// Run a DataView "Export" pick: read the host-owned dataset, gate consent to
    /// hand it to the chosen exporter plugin, format it via that plugin, and save
    /// the returned bytes. `value` is `{"handle","exporter"}` from the dropdown.
    ///
    /// If consent is still needed, a prompt is raised and the export is queued to
    /// run automatically once the user approves (no second pick required).
    fn export_dataset(&mut self, value: &str) {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(value) else {
            return;
        };
        let (Some(handle), Some(exporter_id)) = (
            v.get("handle").and_then(|x| x.as_str()),
            v.get("exporter").and_then(|x| x.as_str()),
        ) else {
            return;
        };

        let Some(meta) = crate::papyrus::meta(handle) else {
            Self::notify_dataset_unavailable();
            return;
        };
        let source = meta.source_plugin.clone();

        // A built-in format is written by the host from the dataset it already
        // holds — the same read Copy makes — so there is no plugin to hand it
        // to and nothing to consent to.
        if let Some(format) = exporter_id.strip_prefix("builtin:") {
            Self::export_builtin(handle, format, &meta.name);
            return;
        }

        // Consent-gate handing *another* producer's data to the exporter plugin
        // (exporting your own plugin's dataset needs no prompt). On approval the
        // export runs automatically (queued for the app to drain).
        if exporter_id != source && !crate::plugin::dataset_grants::is_granted(exporter_id, &source)
        {
            if crate::plugin::dataset_grants::mark_pending(exporter_id, &source) {
                let (ea, sa) = (exporter_id.to_string(), source.clone());
                let (ed, sd) = (exporter_id.to_string(), source.clone());
                let (qh, qe) = (handle.to_string(), exporter_id.to_string());
                crate::consent::manager::ConsentManager::push_dataset_consent(
                    exporter_id,
                    &source,
                    &meta.name,
                    std::sync::Arc::new(move |_| {
                        crate::plugin::dataset_grants::grant(&ea, &sa);
                        queue_export(&qh, &qe);
                        if let Some(ctx) = crate::EGUI_CTX.get() {
                            ctx.request_repaint();
                        }
                    }),
                    std::sync::Arc::new(move |_| {
                        crate::plugin::dataset_grants::clear_pending(&ed, &sd);
                    }),
                );
            }
            return;
        }

        self.perform_export(handle, exporter_id, &meta.name);
    }

    /// Drain export requests approved via a consent prompt and run them.
    fn drain_pending_exports(&mut self) {
        for (handle, exporter_id) in drain_queued_exports() {
            // The dataset may have been dropped between approval and now.
            let Some(meta) = crate::papyrus::meta(&handle) else {
                Self::notify_dataset_unavailable();
                continue;
            };
            self.perform_export(&handle, &exporter_id, &meta.name);
        }
    }

    /// Write a dataset out in one of the host's own formats (#55).
    ///
    /// The whole result, not the page on screen: `dataset_pages` walks the
    /// registry to the end, so exporting an aggregate keeps every group rather
    /// than the first screenful of them.
    fn export_builtin(handle: &str, format: &str, name: &str) {
        let Some((columns, rows)) = dataset_grid(handle) else {
            Self::notify_dataset_unavailable();
            return;
        };
        let (bytes, ext) = match format {
            "csv" => (csv_bytes(&columns, &rows), "csv"),
            _ => (json_records(&columns, &rows), "json"),
        };
        Self::save_export(&bytes, name, ext);
    }

    /// Offer a save dialog and write `bytes`, reporting either way.
    fn save_export(bytes: &[u8], name: &str, ext: &str) {
        use crate::notification::{Notification, NotificationManager};

        let default_name = format!("{}.{}", sanitize_filename(name), ext);
        if let Some(path) = rfd::FileDialog::new()
            .set_file_name(&default_name)
            .add_filter(ext, &[ext])
            .save_file()
        {
            match std::fs::write(&path, bytes) {
                Ok(()) => NotificationManager::notify(
                    Notification::new("Exported", &format!("Saved to {}", path.display()))
                        .with_toast(true),
                ),
                Err(e) => NotificationManager::notify_error(Notification::new(
                    "Export failed",
                    &e.to_string(),
                )),
            };
        }
    }

    /// Read the dataset, run it through the exporter plugin, and save the bytes.
    /// Assumes consent has already been granted.
    fn perform_export(&self, handle: &str, exporter_id: &str, name: &str) {
        use crate::notification::{Notification, NotificationManager};

        // Resolve the exporter plugin + engine, then run it.
        let Some(pm) = self.core.plugins.manager() else {
            NotificationManager::notify_error(Notification::new(
                "Export failed",
                "The plugin manager is not available.",
            ));
            return;
        };
        let Some(plugin) = pm.get_plugin_by_id(exporter_id) else {
            NotificationManager::notify_error(Notification::new(
                "Export failed",
                &format!("Exporter plugin '{exporter_id}' is not installed."),
            ));
            return;
        };
        let Some(location) = plugin.location.as_deref() else {
            NotificationManager::notify_error(Notification::new(
                "Export failed",
                &format!("Exporter plugin '{exporter_id}' has no wasm location."),
            ));
            return;
        };
        let ext = plugin
            .exporter
            .as_ref()
            .map(|e| e.output_extension.clone())
            .unwrap_or_else(|| "txt".to_string());

        let bytes = match crate::plugin::wasm_exporter::run_export(
            pm.engine(),
            std::path::Path::new(location),
            handle,
            &[],
        ) {
            Ok(b) => b,
            Err(e) => {
                NotificationManager::notify_error(Notification::new(
                    "Export failed",
                    &e.to_string(),
                ));
                return;
            }
        };

        Self::save_export(&bytes, name, &ext);
    }

    /// Activate an existing tab by id.
    fn focus_tab(&mut self, tab_id: crate::app::tab_manager::TabId) {
        self.window_state.tab_manager.focus_tab(tab_id);
    }

    /// Drive the chart PNG export: request a viewport screenshot, then on the
    /// next frame crop it to the chart's rect and save via a file dialog.
    fn poll_chart_export(&mut self, ctx: &egui::Context) {
        let Some((rect, requested)) = self.chart_export else {
            return;
        };
        if !requested {
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(egui::UserData::default()));
            self.chart_export = Some((rect, true));
            ctx.request_repaint();
            return;
        }
        let image = ctx.input(|i| {
            i.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(image) = image {
            self.chart_export = None;
            let region = image.region(&rect, Some(ctx.pixels_per_point()));
            save_chart_png(&region);
        }
    }

    fn render_error_modal(&mut self, ctx: &egui::Context) {
        use crate::components::traits::StatefulComponent;
        use crate::error::RecoveryAction;

        let error = self
            .window_state
            .tab_manager
            .active_tab_mut()
            .and_then(|t| t.error.as_ref())
            .cloned();

        if let Some(error) = error {
            let mut output = None;
            egui::Area::new("error_modal_area".into())
                .movable(false)
                .interactable(false)
                .show(ctx, |ui| {
                    output = Some(self.window_state.error_modal.render(
                        ui,
                        components::error_modal::ErrorModalProps {
                            error: &error,
                            open: true,
                        },
                    ));
                });

            let Some(output) = output else { return };

            for event in output.events {
                match event {
                    components::error_modal::ErrorModalEvent::Close => {
                        if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                            tab.error = None;
                        }
                    }
                    components::error_modal::ErrorModalEvent::Retry => {
                        if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                            let path = tab.file_path.take();
                            tab.error = None;
                            tab.file_path = path;
                        }
                    }
                    components::error_modal::ErrorModalEvent::Reset => {
                        if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                            tab.error = None;
                            tab.file_path = None;
                            tab.total_items = 0;
                        }
                    }
                }
            }

            if let Some(recovery_action) = output.recovery_action {
                match recovery_action {
                    RecoveryAction::ClearError => {
                        if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                            tab.error = None;
                        }
                    }
                    RecoveryAction::Reset => {
                        if let Some(tab) = self.window_state.tab_manager.active_tab_mut() {
                            tab.error = None;
                            tab.file_path = None;
                            tab.total_items = 0;
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    fn render_update_consent_modal(&mut self, ui: &mut egui::Ui) {
        use super::update_handler::ConsentAction;
        match UpdateHandler::render_consent_modal(
            ui,
            &self.core.update_state,
            self.show_update_consent,
        ) {
            Some(ConsentAction::RemindLater) => self.show_update_consent = false,
            Some(ConsentAction::UpdateNow) => {
                self.show_update_consent = false;
                if !self.settings_dialog.open {
                    self.settings_dialog.open_updates(&self.core.settings);
                }
            }
            None => {}
        }
    }
}

/// A resolved data source: `(display name, columns [(name, type-hint)], rows)`.
/// A resolved producer source, with the bus handle/revision when it came from
/// Papyrus (so consumers can refresh or pin it).
struct ResolvedSource {
    columns: Vec<(String, String)>,
    rows: Vec<Vec<String>>,
    handle: Option<String>,
    revision: Option<u64>,
}

/// Resolver installed into the SDK so `DataView` render nodes read dataset rows
/// from the host's single-owned registry by handle. The rows are served from
/// the host's copy; they never re-enter the plugin.
/// Exports approved via a consent prompt, queued (handle, exporter id) for the
/// app to run on the next frame — the consent callback can't reach app state.
static PENDING_EXPORTS: std::sync::LazyLock<std::sync::Mutex<Vec<(String, String)>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

/// Queue an approved export to run on the next frame.
fn queue_export(handle: &str, exporter_id: &str) {
    if let Ok(mut q) = PENDING_EXPORTS.lock() {
        q.push((handle.to_string(), exporter_id.to_string()));
    }
}

/// Take all queued exports (drained each frame by the app).
fn drain_queued_exports() -> Vec<(String, String)> {
    PENDING_EXPORTS
        .lock()
        .map(|mut q| std::mem::take(&mut *q))
        .unwrap_or_default()
}

/// A filesystem-friendly name from a dataset name (for the export default file).
fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('_');
    if trimmed.is_empty() {
        "dataset".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Enumerate installed exporter plugins for the DataView's Export dropdown.
pub fn list_exporters_for_view() -> Vec<thoth_plugin_sdk::dataset::ExporterInfo> {
    let Some(pm) = crate::plugin::runtime::active_manager() else {
        return Vec::new();
    };
    pm.get_all_plugin_by_capability(crate::plugin::Capability::Exporter)
        .into_iter()
        .map(|p| thoth_plugin_sdk::dataset::ExporterInfo {
            id: p.id.clone(),
            label: p.name.clone(),
            extension: p
                .exporter
                .as_ref()
                .map(|e| e.output_extension.clone())
                .unwrap_or_else(|| "txt".to_string()),
        })
        .collect()
}

/// Enumerate installed renderer plugins for the DataView's view dropdown.
pub fn list_renderers_for_view() -> Vec<thoth_plugin_sdk::dataset::RendererInfo> {
    let Some(pm) = crate::plugin::runtime::active_manager() else {
        return Vec::new();
    };
    pm.get_all_plugin_by_capability(crate::plugin::Capability::Renderer)
        .into_iter()
        .map(|p| thoth_plugin_sdk::dataset::RendererInfo {
            id: p.id.clone(),
            label: p.name.clone(),
        })
        .collect()
}

/// A whole dataset as `(column names, rows of cells)`, or `None` when the
/// handle no longer resolves.
///
/// A cell that was NULL comes back as `None`, which is the distinction the
/// encoders need: in JSON it is `null` rather than `""`, and the two mean very
/// different things about the record.
type Cell = Option<String>;
fn dataset_grid(handle: &str) -> Option<(Vec<String>, Vec<Vec<Cell>>)> {
    let mut columns: Vec<String> = Vec::new();
    let mut rows: Vec<Vec<Cell>> = Vec::new();
    let mut offset: u64 = 0;
    let mut seen = false;
    while let Some(page) = crate::papyrus::read(handle, offset, crate::papyrus::MAX_READ_LIMIT) {
        seen = true;
        if columns.is_empty() {
            columns = page.columns.iter().map(|c| c.name.clone()).collect();
        }
        let got = page.rows.len() as u64;
        for (r, row) in page.rows.iter().enumerate() {
            rows.push(
                row.iter()
                    .enumerate()
                    .map(|(c, cell)| {
                        // `nulls` is empty for sources that cannot tell a NULL
                        // from an empty string, and then nothing is null.
                        let is_null = page
                            .nulls
                            .get(r)
                            .and_then(|mask| mask.get(c))
                            .copied()
                            .unwrap_or(false);
                        (!is_null).then(|| cell.clone())
                    })
                    .collect(),
            );
        }
        offset += got;
        if got == 0 || offset >= page.total {
            break;
        }
    }
    seen.then_some((columns, rows))
}

/// A grid as RFC 4180 CSV. A field is quoted when it has to be — a comma, a
/// quote or a newline in it — because quoting everything makes a file that is
/// correct and unreadable.
fn csv_bytes(columns: &[String], rows: &[Vec<Cell>]) -> Vec<u8> {
    fn field(value: &str) -> String {
        if value.contains([',', '"', '\n', '\r']) {
            format!("\"{}\"", value.replace('"', "\"\""))
        } else {
            value.to_string()
        }
    }
    let mut out = String::new();
    out.push_str(
        &columns
            .iter()
            .map(|c| field(c))
            .collect::<Vec<_>>()
            .join(","),
    );
    out.push('\n');
    for row in rows {
        out.push_str(
            &row.iter()
                .map(|cell| field(cell.as_deref().unwrap_or("")))
                .collect::<Vec<_>>()
                .join(","),
        );
        out.push('\n');
    }
    out.into_bytes()
}

/// A grid as an array of JSON objects — one per row, keyed by column.
///
/// Values are the strings the registry holds, except a NULL, which is `null`.
/// The registry stores display text, so a number exports as `"42"`; making it
/// a JSON number here would mean guessing a type the page no longer carries.
fn json_records(columns: &[String], rows: &[Vec<Cell>]) -> Vec<u8> {
    let records: Vec<serde_json::Value> = rows
        .iter()
        .map(|row| {
            let mut object = serde_json::Map::new();
            for (name, cell) in columns.iter().zip(row) {
                object.insert(
                    name.clone(),
                    match cell {
                        Some(value) => serde_json::Value::String(value.clone()),
                        None => serde_json::Value::Null,
                    },
                );
            }
            serde_json::Value::Object(object)
        })
        .collect();
    serde_json::to_vec_pretty(&records).unwrap_or_default()
}

/// A cached render outcome for a (plugin, handle) at a given dataset revision.
enum RenderCacheEntry {
    Ok(Box<thoth_plugin_sdk::render_node::RenderNode>),
    Failed,
}

/// `(plugin id, handle) -> (dataset revision, outcome)`.
type RenderCacheMap = std::collections::HashMap<(String, String), (u64, RenderCacheEntry)>;

/// Cache of render outcomes per (plugin, handle), validated by the dataset
/// revision so a renderer isn't re-run every frame — only when its data
/// actually changes. Stores the parsed tree (no re-parse on hits) and also
/// caches failures (so a broken renderer doesn't re-run WASM every frame).
static RENDER_CACHE: std::sync::LazyLock<std::sync::Mutex<RenderCacheMap>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(RenderCacheMap::new()));

/// Drop cached renders for datasets no longer in the registry (producer closed).
fn prune_render_cache(live_handles: &std::collections::HashSet<String>) {
    if let Ok(mut cache) = RENDER_CACHE.lock() {
        cache.retain(|(_, handle), _| live_handles.contains(handle));
    }
}

/// Render a dataset through a renderer plugin (host-side): consent-gate, read
/// the rows, run the plugin (cached by revision), and return the `RenderNode`
/// tree to draw.
pub fn render_dataset_with_plugin(
    plugin_id: &str,
    handle: &str,
) -> thoth_plugin_sdk::dataset::PluginRenderResult {
    use crate::notification::{Notification, NotificationManager};
    use thoth_plugin_sdk::dataset::PluginRenderResult;

    let Some(meta) = crate::papyrus::meta(handle) else {
        return PluginRenderResult::Unavailable;
    };
    let source = meta.source_plugin.clone();

    // Consent-gate handing *another* producer's data to the renderer plugin;
    // a plugin rendering its own dataset needs no prompt.
    if plugin_id != source && !crate::plugin::dataset_grants::is_granted(plugin_id, &source) {
        if crate::plugin::dataset_grants::mark_pending(plugin_id, &source) {
            let (ga, sa) = (plugin_id.to_string(), source.clone());
            let (gd, sd) = (plugin_id.to_string(), source.clone());
            crate::consent::manager::ConsentManager::push_dataset_consent(
                plugin_id,
                &source,
                &meta.name,
                std::sync::Arc::new(move |_| {
                    crate::plugin::dataset_grants::grant(&ga, &sa);
                    if let Some(ctx) = crate::EGUI_CTX.get() {
                        ctx.request_repaint();
                    }
                }),
                std::sync::Arc::new(move |_| {
                    crate::plugin::dataset_grants::clear_pending(&gd, &sd);
                }),
            );
        }
        return PluginRenderResult::ConsentPending;
    }

    let key = (plugin_id.to_string(), handle.to_string());

    // Serve the cached outcome unless the dataset revision changed.
    if let Ok(cache) = RENDER_CACHE.lock()
        && let Some((rev, entry)) = cache.get(&key)
        && *rev == meta.revision
    {
        return match entry {
            RenderCacheEntry::Ok(node) => PluginRenderResult::Rendered(node.clone()),
            RenderCacheEntry::Failed => PluginRenderResult::Unavailable,
        };
    }

    // Miss / stale: run the plugin. Structural failures (no manager / plugin /
    // path) aren't cached, so they retry once those resolve.
    let Some(pm) = crate::plugin::runtime::active_manager() else {
        return PluginRenderResult::Unavailable;
    };
    let Some(plugin) = pm.get_plugin_by_id(plugin_id) else {
        return PluginRenderResult::Unavailable;
    };
    let Some(location) = plugin.location.as_deref() else {
        return PluginRenderResult::Unavailable;
    };

    // Execution/parse failures are cached (keyed by revision) and reported once,
    // so a broken renderer doesn't re-run WASM or re-notify every frame.
    let outcome = match crate::plugin::wasm_renderer::run_render(
        pm.engine(),
        std::path::Path::new(location),
        handle,
    ) {
        Ok(node_json) => {
            match serde_json::from_str::<thoth_plugin_sdk::render_node::RenderNode>(&node_json) {
                Ok(node) => RenderCacheEntry::Ok(Box::new(node)),
                Err(e) => {
                    NotificationManager::notify_error(Notification::new(
                        "Render failed",
                        &format!("{plugin_id} returned invalid output: {e}"),
                    ));
                    RenderCacheEntry::Failed
                }
            }
        }
        Err(e) => {
            NotificationManager::notify_error(Notification::new("Render failed", &e.to_string()));
            RenderCacheEntry::Failed
        }
    };

    let result = match &outcome {
        RenderCacheEntry::Ok(node) => PluginRenderResult::Rendered(node.clone()),
        RenderCacheEntry::Failed => PluginRenderResult::Unavailable,
    };
    if let Ok(mut cache) = RENDER_CACHE.lock() {
        cache.insert(key, (meta.revision, outcome));
    }
    result
}

pub fn resolve_dataset_for_view(
    handle: &str,
    limit: u32,
) -> Option<thoth_plugin_sdk::dataset::DatasetPage> {
    let page = crate::papyrus::read(handle, 0, limit)?;
    Some(thoth_plugin_sdk::dataset::DatasetPage {
        columns: page
            .columns
            .into_iter()
            .map(|c| thoth_plugin_sdk::dataset::DatasetColumn {
                name: c.name,
                type_hint: c.type_hint,
            })
            .collect(),
        rows: page.rows,
        nulls: page.nulls,
        total: page.total,
    })
}

/// Encode a cropped screenshot as PNG and save it via a file dialog.
fn save_chart_png(image: &egui::ColorImage) {
    let [w, h] = image.size;
    let mut bytes: Vec<u8> = Vec::with_capacity(w * h * 4);
    for px in &image.pixels {
        bytes.extend_from_slice(&px.to_array());
    }
    let Some(buf) = image::RgbaImage::from_raw(w as u32, h as u32, bytes) else {
        return;
    };
    if let Some(path) = rfd::FileDialog::new()
        .set_file_name("chart.png")
        .add_filter("PNG image", &["png"])
        .save_file()
    {
        let ok = buf.save_with_format(&path, image::ImageFormat::Png).is_ok();
        if ok {
            crate::notification::NotificationManager::notify(
                crate::notification::Notification::new(
                    "Chart exported",
                    &path.display().to_string(),
                ),
            );
        } else {
            crate::notification::NotificationManager::notify_error(
                crate::notification::Notification::new("Export failed", "Could not write the PNG."),
            );
        }
    }
}

/// Build the Chart Studio column schema (name + numeric flag) from resolved
/// `(name, type-hint)` columns and the sampled rows.
fn columns_info(
    cols: &[(String, String)],
    rows: &[Vec<String>],
) -> Vec<crate::components::chart_studio::ColumnInfo> {
    cols.iter()
        .enumerate()
        .map(
            |(c, (name, hint))| crate::components::chart_studio::ColumnInfo {
                name: name.clone(),
                numeric: matches!(hint.as_str(), "integer" | "float") || column_is_numeric(rows, c),
            },
        )
        .collect()
}

/// True when a majority of sampled rows parse as numbers in column `c` — used
/// to decide which columns the Chart Studio offers as Y series.
fn column_is_numeric(rows: &[Vec<String>], c: usize) -> bool {
    if rows.is_empty() {
        return false;
    }
    let sample = rows.len().clamp(1, 32);
    let ok = (0..sample)
        .filter(|&r| {
            rows[r]
                .get(c)
                .and_then(|s| s.trim().parse::<f64>().ok())
                .is_some()
        })
        .count();
    ok * 2 >= sample
}

#[cfg(test)]
mod export_tests {
    use super::*;

    #[test]
    fn empty_rows_do_not_report_numeric() {
        assert!(!column_is_numeric(&[], 0));
    }

    fn cell(value: &str) -> Cell {
        Some(value.to_string())
    }

    #[test]
    fn a_csv_field_is_quoted_only_when_it_has_to_be() {
        let columns = vec!["name".to_string(), "note".to_string()];
        let rows = vec![
            vec![cell("ada"), cell("plain")],
            // A comma, a quote and a newline are each a reason to quote, and
            // an embedded quote is doubled rather than escaped.
            vec![cell("bob, jr"), cell("said \"hi\"\nthen left")],
            vec![cell(""), None],
        ];
        let csv = String::from_utf8(csv_bytes(&columns, &rows)).unwrap();
        assert_eq!(
            csv,
            "name,note\n\
             ada,plain\n\
             \"bob, jr\",\"said \"\"hi\"\"\nthen left\"\n\
             ,\n"
        );
    }

    #[test]
    fn a_null_exports_as_null_and_an_empty_string_as_a_string() {
        // The mask is the only thing that separates a field the record does
        // not carry from one that carries "", and an export that loses it
        // cannot be read back into the same records.
        let columns = vec!["a".to_string(), "b".to_string()];
        let rows = vec![vec![cell(""), None]];
        let json = String::from_utf8(json_records(&columns, &rows)).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed[0]["a"], serde_json::json!(""));
        assert_eq!(parsed[0]["b"], serde_json::Value::Null);
    }

    #[test]
    fn an_empty_result_still_exports_its_header() {
        // A query that matched nothing is an answer; a zero-byte file is not.
        let csv =
            String::from_utf8(csv_bytes(&["hour".to_string(), "events".to_string()], &[])).unwrap();
        assert_eq!(csv, "hour,events\n");
        assert_eq!(
            String::from_utf8(json_records(&["hour".to_string()], &[])).unwrap(),
            "[]"
        );
    }
}
