use crate::{
    bindings::{
        exports::thoth::plugin::ui_component::UiEvent,
        thoth::plugin::{
            http_client,
            signals::{self, Status as SignalStatus},
            websocket,
        },
    },
    helper::{
        compute_line_diff, is_body_method, parse_kv_list, parse_str, parse_url_into_state,
        status_text,
    },
    http::build_request,
    persist_data, CachedResponse, HistoryEntry, KvPair, ResponseState, State, WsDir, WsLogEntry,
};
use serde_json::Value;
use thoth_plugin_sdk::components::{
    Align, Badge, BgColor, Button, ButtonColor, ButtonSize, ButtonType, Code, CodeEditor,
    Collapsible, Column, DataRow, DataRowIcon, IconButton, Input, JsonTree, KeyValueList, KvEntry,
    List, ListItem, ListItemAction, ListItemBadge, Modal, Radio, Row, Scroll, Select, SelectOption,
    Separator, Size, Spacer, Spinner, Split, TabAction, TableView, Tabs, Typography,
    TypographyVariant,
};
use thoth_plugin_sdk::render_node::RenderNode;

// egui_phosphor::regular glyphs
const ICON_PLUS: &str = "\u{E3D4}"; // PLUS
const ICON_CODE: &str = "\u{E1BC}"; // CODE (export cURL)
const ICON_DOWNLOAD: &str = "\u{E20C}"; // DOWNLOAD_SIMPLE (import cURL)
const ICON_CHART_LINE: &str = "\u{E154}"; // CHART_LINE (open in Charts)
const ICON_LIGHTNING: &str = "\u{E2DE}"; // LIGHTNING (send request)

// ── Layout constants ───────────────────────────────────────────────────────

/// Gap between floating panes and toolbar controls — the design's 8px panel
/// gutter (`GUTTER_GAP`), which is also `.urlbar{gap:8px}`.
const GUTTER_GAP: f32 = 8.0;
/// Toolbar / status-strip inner padding — design `.urlbar{padding:10px}` and
/// `.respstat{padding:9px 12px}`.
const STRIP_PAD: f32 = 10.0;

// ── Small helpers ──────────────────────────────────────────────────────────

/// Theme-token badge colour for an HTTP method. The design tints the method
/// chip per verb (GET blue, POST green, PUT/PATCH peach, DELETE red,
/// HEAD/OPTIONS mauve); those hues map onto palette tokens so both themes
/// resolve them, never a baked hex.
fn method_badge_token(method: &str) -> &'static str {
    match method {
        "GET" => "info",
        "POST" => "success",
        "PUT" | "PATCH" => "warning",
        "DELETE" => "error",
        "HEAD" | "OPTIONS" => "accent",
        _ => "muted",
    }
}

/// Theme token for the response status chip — the design's soft `200 OK` pill
/// on `--green`, with the other classes stepping through the semantic ramp.
fn status_token(code: u16) -> &'static str {
    match code {
        // 1xx is informational, not a failure — it reads as a neutral note.
        100..=199 => "info",
        200..=299 => "success",
        300..=399 => "info",
        400..=499 => "warning",
        _ => "error",
    }
}

/// Convert the plugin's `KvPair`s into SDK `KvEntry`s.
fn to_entries(pairs: &[KvPair]) -> Vec<KvEntry> {
    pairs
        .iter()
        .map(|p| {
            KvEntry::builder()
                .key(p.key.clone())
                .value(p.value.clone())
                .enabled(p.enabled)
                .build()
        })
        .collect()
}

/// Plain text node.
fn text(value: &str) -> RenderNode {
    RenderNode::Text(Typography::builder().text(value).build())
}

/// Muted text node.
fn muted(value: &str) -> RenderNode {
    RenderNode::Text(
        Typography::builder()
            .text(value)
            .variant(TypographyVariant::BodyMuted)
            .build(),
    )
}

/// An elevated button node.
fn btn(id: &str, label: &str, enabled: bool, color: ButtonColor) -> RenderNode {
    RenderNode::Button(
        Button::builder()
            .id(id)
            .label(label)
            .color(color)
            .enabled(enabled)
            .build(),
    )
}

// ── Main request/response view ──────────────────────────────────────────────

pub fn build_ui(st: &State) -> RenderNode {
    // Request | response are two floating panes on a crust gutter (design
    // `.splith{background:bg-sunken;padding:8px}` + `.pane`). `framed` supplies
    // the whole posture — the sunken canvas, the gutter inset and the pane cards —
    // so no wrapper row is needed. The old 1px region borders (the separator under
    // the url bar and the split's own divider) go away with them: a floating pane
    // carries its own hairline edge and must not double up.
    // `resizable` supersedes `gap` for the one divider: the grabber (design
    // `.hhandle`, 11px) *is* the gutter between the two cards, so the request and
    // response panes drag against each other like seshat's editor↔results do.
    // `gap` stays declared as the fallback for a non-resizable rendering.
    let panes = RenderNode::Split(
        Split::builder()
            .gap(GUTTER_GAP)
            .framed(true)
            .fill_height(true)
            .resizable(true)
            .id("url-source-panes")
            .children(vec![build_request_column(st), build_response_column(st)])
            .build(),
    );

    RenderNode::Column(
        Column::builder()
            .gap(0.0)
            .children(vec![build_url_bar(st), panes, curl_export_modal(st)])
            .build(),
    )
}

/// Rendered by the host in its sidebar panel.
pub fn build_sidebar(st: &State) -> RenderNode {
    fn to_list_item(req: &crate::SavedRequest) -> ListItem {
        ListItem::builder()
            .title(req.name.clone())
            .description(req.url.clone())
            .badge(
                ListItemBadge::builder()
                    .text(req.method.clone())
                    .color(method_badge_token(&req.method))
                    .build(),
            )
            .actions(vec![ListItemAction::builder()
                .icon("x")
                .tooltip("Delete")
                .build()])
            .build()
    }

    let mut folders: Vec<String> = Vec::new();
    for req in &st.saved_requests {
        let f = req.folder.trim().to_string();
        if !f.is_empty() && !folders.contains(&f) {
            folders.push(f);
        }
    }
    folders.sort();

    let mut collection_nodes: Vec<RenderNode> = Vec::new();
    for folder in &folders {
        let folder_items: Vec<ListItem> = st
            .saved_requests
            .iter()
            .filter(|r| r.folder.trim() == folder)
            .map(to_list_item)
            .collect();
        collection_nodes.push(RenderNode::Collapsible(
            Collapsible::builder()
                .label(format!("{folder} ({})", folder_items.len()))
                .children(vec![RenderNode::List(
                    List::builder()
                        .id(format!("saved-folder-{folder}"))
                        .items(folder_items)
                        .build(),
                )])
                .build(),
        ));
    }

    let ungrouped_items: Vec<ListItem> = st
        .saved_requests
        .iter()
        .filter(|r| r.folder.trim().is_empty())
        .map(to_list_item)
        .collect();
    collection_nodes.push(RenderNode::List(
        List::builder()
            .id("saved-requests")
            .items(ungrouped_items)
            .empty_label(if folders.is_empty() {
                "No saved requests"
            } else {
                ""
            })
            .build(),
    ));

    let env_entries: Vec<KvEntry> = st
        .env_vars
        .iter()
        .map(|v| {
            KvEntry::builder()
                .key(v.key.clone())
                .value(v.value.clone())
                .enabled(v.enabled)
                .build()
        })
        .collect();

    RenderNode::Column(
        Column::builder()
            .gap(0.0)
            .children(vec![
                RenderNode::Row(
                    Row::builder()
                        .padding(6.0)
                        .children(vec![RenderNode::Text(
                            Typography::builder()
                                .text("COLLECTIONS")
                                .variant(TypographyVariant::PanelHeader)
                                .build(),
                        )])
                        .build(),
                ),
                RenderNode::Row(
                    Row::builder()
                        .gap(6.0)
                        .padding(6.0)
                        .max_width(true)
                        .align(Align::Fill)
                        .children(vec![
                            RenderNode::Button(
                                Button::builder()
                                    .id("open-new-tab")
                                    .label("New Request")
                                    .color(ButtonColor::Primary)
                                    .icon(ICON_PLUS)
                                    .full_width(true)
                                    .build(),
                            ),
                            RenderNode::IconButton(
                                IconButton::builder()
                                    .id("import-curl")
                                    .icon(ICON_DOWNLOAD)
                                    .tooltip("Import cURL")
                                    .frame(true)
                                    .build(),
                            ),
                        ])
                        .build(),
                ),
                RenderNode::Separator(Separator::plain()),
                RenderNode::Row(
                    Row::builder()
                        .gap(4.0)
                        .padding(6.0)
                        .max_width(true)
                        .align(Align::Fill)
                        .children(vec![
                            RenderNode::Input(
                                Input::builder()
                                    .id("request-name")
                                    .value(st.request_name.clone())
                                    .placeholder("Request name")
                                    .grow(true)
                                    .build(),
                            ),
                            RenderNode::Input(
                                Input::builder()
                                    .id("request-folder")
                                    .value(st.request_folder.clone())
                                    .placeholder("Folder")
                                    .build(),
                            ),
                            btn("save", "Save", !st.url.is_empty(), ButtonColor::Default),
                        ])
                        .build(),
                ),
                RenderNode::Separator(Separator::plain()),
                RenderNode::Column(
                    Column::builder()
                        .gap(2.0)
                        .children(collection_nodes)
                        .build(),
                ),
                RenderNode::Separator(Separator::plain()),
                RenderNode::Collapsible(
                    Collapsible::builder()
                        .label(format!("Environment ({})", st.env_vars.len()))
                        .children(vec![RenderNode::KeyValueList(
                            KeyValueList::builder()
                                .id("env-vars")
                                .entries(env_entries)
                                .add_label("Add variable")
                                .build(),
                        )])
                        .build(),
                ),
                curl_import_modal(st),
            ])
            .build(),
    )
}

fn curl_import_modal(st: &State) -> RenderNode {
    RenderNode::Modal(Box::new(
        Modal::builder()
            .id("import-modal")
            .title("Import cURL")
            .open(st.show_import_modal)
            .close_id("close-import")
            .width_pct(0.7)
            .height_pct(0.7)
            .children(vec![
                RenderNode::Input(
                    Input::builder()
                        .id("curl-import-input")
                        .value(st.curl_import_input.clone())
                        .label("cURL command")
                        .placeholder("Paste cURL command here…")
                        .multiline(true)
                        .rows(10)
                        .build(),
                ),
                btn(
                    "curl-import-submit",
                    "Import",
                    !st.curl_import_input.is_empty(),
                    ButtonColor::Default,
                ),
            ])
            .build(),
    ))
}

fn curl_export_modal(st: &State) -> RenderNode {
    let curl = crate::build_curl_command(st);
    RenderNode::Modal(Box::new(
        Modal::builder()
            .id("export-modal")
            .title("Export cURL")
            .open(st.show_export_modal)
            .close_id("close-export")
            .width_pct(0.7)
            .height_pct(0.7)
            .children(vec![
                RenderNode::Input(
                    Input::builder()
                        .id("curl-output")
                        .value(curl.clone())
                        .label("cURL command")
                        .multiline(true)
                        .rows(10)
                        .build(),
                ),
                RenderNode::Button(
                    Button::builder()
                        .label("Copy to Clipboard")
                        .copy(curl)
                        .build(),
                ),
            ])
            .build(),
    ))
}

fn build_request_column(st: &State) -> RenderNode {
    RenderNode::Scroll(
        Scroll::builder()
            .id("request-scroll")
            .child(RenderNode::Column(
                Column::builder()
                    .gap(6.0)
                    .children(vec![build_req_tabs(st)])
                    .build(),
            ))
            .build(),
    )
}

fn build_response_column(st: &State) -> RenderNode {
    if is_ws_mode(st) {
        return build_ws_panel(st);
    }

    if st.loading {
        let label = if st.consent_pending {
            "Waiting for consent approval…"
        } else {
            "Sending request…"
        };
        // Reads as the pane's status strip while in flight — same `bg-panel`
        // band as `.respstat`, which it is replaced by on arrival.
        return RenderNode::Row(
            Row::builder()
                .bg_color(BgColor::BgPanel)
                .max_width(true)
                .padding(STRIP_PAD)
                .gap(GUTTER_GAP)
                .children(vec![
                    RenderNode::Spinner(Spinner::builder().size(14.0).build()),
                    muted(label),
                ])
                .build(),
        );
    }

    if let Some(resp) = &st.response {
        RenderNode::Scroll(
            Scroll::builder()
                .id("response-scroll")
                .child(build_response_panel(st, resp))
                .build(),
        )
    } else {
        // An empty pane: a quiet hint padded onto the pane's own fill, not a
        // filled band — the floating pane already reads as a region.
        RenderNode::Row(
            Row::builder()
                .max_width(true)
                .padding(STRIP_PAD)
                .children(vec![muted("Send a request to see the response here.")])
                .build(),
        )
    }
}

/// WebSocket panel: status header, send box, then the message log (fills the
/// rest and scrolls). Shown in the response column for ws(s):// URLs.
fn build_ws_panel(st: &State) -> RenderNode {
    let status = if st.ws_connected {
        "● connected"
    } else if st.ws_conn_id.is_some() {
        "○ connecting…"
    } else {
        "○ disconnected"
    };

    let log_rows: Vec<RenderNode> = if st.ws_log.is_empty() {
        vec![muted("No messages yet. Connect, then send a frame.")]
    } else {
        st.ws_log
            .iter()
            .enumerate()
            .map(|(i, e)| ws_log_row(i, e))
            .collect()
    };

    RenderNode::Column(
        Column::builder()
            .gap(0.0)
            .children(vec![
                // Connection status reads as this pane's `.respstat` band.
                RenderNode::Row(
                    Row::builder()
                        .bg_color(BgColor::BgPanel)
                        .max_width(true)
                        .padding(STRIP_PAD)
                        .children(vec![muted(status)])
                        .build(),
                ),
                // Send box: a `.urlbar`-shaped control strip (field grows, button
                // trails), so the row's own padding — not a trailing spacer —
                // insets it from the pane edge.
                RenderNode::Row(
                    Row::builder()
                        .gap(GUTTER_GAP)
                        .padding(STRIP_PAD)
                        .max_width(true)
                        .align(Align::Fill)
                        .children(vec![
                            RenderNode::Input(
                                Input::builder()
                                    .id("ws-send-text")
                                    .value(st.ws_send_text.clone())
                                    .placeholder("Message to send…")
                                    .grow(true)
                                    .disabled(!st.ws_connected)
                                    .build(),
                            ),
                            btn(
                                "ws-send",
                                "Send",
                                st.ws_connected && !st.ws_send_text.is_empty(),
                                ButtonColor::Primary,
                            ),
                        ])
                        .build(),
                ),
                RenderNode::Separator(Separator::plain()),
                RenderNode::Scroll(
                    Scroll::builder()
                        .id("ws-log-scroll")
                        .child(RenderNode::Column(
                            Column::builder().gap(2.0).children(log_rows).build(),
                        ))
                        .build(),
                ),
            ])
            .build(),
    )
}

// Phosphor (regular) arrows for the WebSocket log direction.
const ICON_ARROW_UP: &str = "\u{E08E}"; // ARROW_UP — sent
const ICON_ARROW_DOWN: &str = "\u{E03E}"; // ARROW_DOWN — received
const ICON_DOT: &str = "\u{E18A}"; // CIRCLE — system

/// One message-log line as a DataRow with a colour-coded direction arrow:
/// sent (↑, blue), received (↓, green), system (•, muted).
fn ws_log_row(idx: usize, entry: &WsLogEntry) -> RenderNode {
    let (glyph, color) = match entry.dir {
        WsDir::Sent => (ICON_ARROW_UP, Some("info".to_string())),
        WsDir::Recv => (ICON_ARROW_DOWN, Some("success".to_string())),
        WsDir::System => (ICON_DOT, None),
    };
    RenderNode::DataRow(
        DataRow::builder()
            .row_id(format!("ws-log-{idx}"))
            .display_text(entry.text.clone())
            .leading_icon(
                DataRowIcon::builder()
                    .glyph(glyph)
                    .maybe_color(color)
                    .build(),
            )
            .build(),
    )
}

fn build_url_bar(st: &State) -> RenderNode {
    let method_options: Vec<SelectOption> = ["GET", "POST", "PUT", "PATCH", "DELETE", "WS", "WSS"]
        .iter()
        .map(|m| SelectOption::builder().value(*m).label(*m).build())
        .collect();

    // Design `.urlbar{gap:8px;padding:10px}`: method select (min-width 96) ·
    // URL field (flex 1) · Clear · Send.
    RenderNode::Row(
        Row::builder()
            .gap(GUTTER_GAP)
            .padding(STRIP_PAD)
            .max_width(true)
            .align(Align::Fill)
            .children(vec![
                RenderNode::Select(
                    Select::builder()
                        .id("method")
                        .value(st.method.clone())
                        .options(method_options)
                        .width(96.0)
                        .build(),
                ),
                RenderNode::Input(
                    Input::builder()
                        .id("url")
                        .value(st.url.clone())
                        .placeholder("https://api.example.com/endpoint")
                        .grow(true)
                        .required(true)
                        .build(),
                ),
                btn("clear", "Clear", true, ButtonColor::Danger),
                ws_or_send_button(st),
            ])
            .build(),
    )
}

/// True when the URL scheme is ws:// or wss://.
pub fn is_ws_url(url: &str) -> bool {
    let u = url.trim_start().to_ascii_lowercase();
    u.starts_with("ws://") || u.starts_with("wss://")
}

/// WebSocket mode is active when the method is WS/WSS or the URL already uses a
/// ws(s):// scheme (e.g. a pasted URL).
pub fn is_ws_mode(st: &State) -> bool {
    st.method == "WS" || st.method == "WSS" || is_ws_url(&st.url)
}

/// The URL to connect to, normalised to a ws(s):// scheme. If the URL already
/// has a ws(s):// scheme it's used as-is; otherwise the scheme is derived from
/// the selected method (WS → ws://, else wss://), replacing any http(s)://.
fn ws_connect_url(st: &State) -> String {
    let u = st.url.trim();
    if is_ws_url(u) {
        return u.to_string();
    }
    let scheme = if st.method == "WS" { "ws://" } else { "wss://" };
    let bare = u
        .strip_prefix("https://")
        .or_else(|| u.strip_prefix("http://"))
        .unwrap_or(u);
    format!("{scheme}{bare}")
}

/// Connect/Disconnect for ws(s):// URLs; ⚡ Send otherwise.
fn ws_or_send_button(st: &State) -> RenderNode {
    if is_ws_mode(st) {
        if st.ws_conn_id.is_some() {
            btn("ws-toggle", "Disconnect", true, ButtonColor::Danger)
        } else {
            btn(
                "ws-toggle",
                "Connect",
                !st.url.is_empty(),
                ButtonColor::Primary,
            )
        }
    } else {
        // Design `.btn.primary` with a leading `ph-lightning` — a real Phosphor
        // glyph plus the button's 6px icon gap, not an emoji baked into the label.
        RenderNode::Button(
            Button::builder()
                .id("send")
                .label("Send")
                .icon(ICON_LIGHTNING)
                .color(ButtonColor::Primary)
                .enabled(!st.url.is_empty())
                .build(),
        )
    }
}

fn build_req_tabs(st: &State) -> RenderNode {
    RenderNode::Tabs(
        Tabs::builder()
            .id("req-tabs")
            .headers(vec![
                "Params".to_string(),
                "Auth".to_string(),
                "Headers".to_string(),
                "Body".to_string(),
                "Scripts".to_string(),
            ])
            .content_gap(0.0)
            .actions(vec![TabAction::builder()
                .id("export-curl")
                .icon(ICON_CODE)
                .tooltip("Export cURL")
                .build()])
            .children(vec![
                RenderNode::KeyValueList(
                    KeyValueList::builder()
                        .id("params")
                        .entries(to_entries(&st.params))
                        .add_label("Add param")
                        .build(),
                ),
                build_auth_panel(st),
                RenderNode::KeyValueList(
                    KeyValueList::builder()
                        .id("headers")
                        .entries(to_entries(&st.req_headers))
                        .add_label("Add header")
                        .build(),
                ),
                RenderNode::CodeEditor(
                    CodeEditor::builder()
                        .id("body")
                        .value(st.body.clone())
                        .rows(25)
                        .disabled(!is_body_method(&st.method))
                        .build(),
                ),
                RenderNode::Column(
                    Column::builder()
                        .gap(8.0)
                        .padding(8.0)
                        .children(vec![
                            muted("Pre-request script (set header/param/body):"),
                            RenderNode::CodeEditor(
                                CodeEditor::builder()
                                    .id("pre-script")
                                    .value(st.pre_script.clone())
                                    .rows(6)
                                    .build(),
                            ),
                            muted("Post-request script (select $.path, assert status == 200, assert contains ...):"),
                            RenderNode::CodeEditor(
                                CodeEditor::builder()
                                    .id("post-script")
                                    .value(st.post_script.clone())
                                    .rows(6)
                                    .build(),
                            ),
                        ])
                        .build(),
                ),
            ])
            .build(),
    )
}

fn build_auth_panel(st: &State) -> RenderNode {
    let type_opts = vec![
        SelectOption::builder()
            .value("none")
            .label("No Auth")
            .build(),
        SelectOption::builder()
            .value("bearer")
            .label("Bearer Token")
            .build(),
        SelectOption::builder()
            .value("basic")
            .label("Basic Auth")
            .build(),
        SelectOption::builder()
            .value("api-key")
            .label("API Key")
            .build(),
    ];

    let mut rows: Vec<RenderNode> = vec![RenderNode::Radio(
        Radio::builder()
            .id("auth-type")
            .label("Auth Type")
            .value(st.auth_type.clone())
            .options(type_opts)
            .build(),
    )];

    let password = |id: &str, label: &str, value: &str| {
        RenderNode::Input(
            Input::builder()
                .id(id)
                .label(label)
                .value(value.to_string())
                .password(true)
                .build(),
        )
    };
    let field = |id: &str, label: &str, value: &str, placeholder: &str| {
        RenderNode::Input(
            Input::builder()
                .id(id)
                .label(label)
                .value(value.to_string())
                .placeholder(placeholder.to_string())
                .build(),
        )
    };

    match st.auth_type.as_str() {
        "bearer" => rows.push(password("auth-token", "Token", &st.auth_token)),
        "basic" => {
            rows.push(field("auth-username", "Username", &st.auth_username, ""));
            rows.push(password("auth-password", "Password", &st.auth_password));
        }
        "api-key" => {
            rows.push(RenderNode::Radio(
                Radio::builder()
                    .id("auth-key-in")
                    .label("Add Key To")
                    .value(st.auth_key_in.clone())
                    .options(vec![
                        SelectOption::builder()
                            .value("header")
                            .label("Header")
                            .build(),
                        SelectOption::builder()
                            .value("query")
                            .label("Query Params")
                            .build(),
                    ])
                    .build(),
            ));
            let ph = if st.auth_key_in == "header" {
                "X-API-Key"
            } else {
                "api_key"
            };
            rows.push(field("auth-key-name", "Key Name", &st.auth_key_name, ph));
            rows.push(password("auth-key-value", "Value", &st.auth_key_value));
        }
        _ => {}
    }

    RenderNode::Column(Column::builder().gap(8.0).children(rows).build())
}

/// Whether the parsed response can be turned into a table for charting: a JSON
/// object, or an array whose first element is an object (mirrors what
/// `provide_dataset` accepts).
fn response_is_chartable(resp: &ResponseState) -> bool {
    match &resp.parsed_body {
        Some(Value::Object(_)) => true,
        Some(Value::Array(a)) => a.first().is_some_and(Value::is_object),
        _ => false,
    }
}

fn build_response_panel(st: &State, resp: &ResponseState) -> RenderNode {
    let (color, status_label) = if resp.error.is_some() {
        ("error".to_string(), "Error".to_string())
    } else {
        (
            status_token(resp.status).to_string(),
            format!("{} {}", resp.status, status_text(resp.status)),
        )
    };

    // Design `.respstat .badge`: a *soft* chip — a faint tint of the status hue
    // behind coloured mono text — at `.badge{font-size:10px;padding:2px 7px}`
    // (the medium pill), not a solid fill.
    let mut status_children: Vec<RenderNode> = vec![RenderNode::Badge(
        Badge::builder()
            .label(status_label)
            .color(color)
            .soft(true)
            .size(Size::Medium)
            .build(),
    )];
    if resp.is_cached {
        let label = if resp.cached_at.is_empty() {
            "CACHED (OFFLINE)".to_string()
        } else {
            format!("CACHED · {}", resp.cached_at)
        };
        status_children.push(RenderNode::Badge(
            Badge::builder()
                .label(label)
                .color("warning")
                .soft(true)
                .size(Size::Medium)
                .build(),
        ));
    }
    if let Some(ms) = resp.duration_ms {
        let t = if ms < 1000 {
            format!("{ms} ms")
        } else {
            format!("{:.2} s", ms as f64 / 1000.0)
        };
        status_children.push(muted(&t));
    }
    if resp.size_bytes > 0 {
        let s = if resp.size_bytes < 1024 {
            format!("{} B", resp.size_bytes)
        } else if resp.size_bytes < 1024 * 1024 {
            format!("{:.1} KB", resp.size_bytes as f64 / 1024.0)
        } else {
            format!("{:.1} MB", resp.size_bytes as f64 / (1024.0 * 1024.0))
        };
        status_children.push(muted(&s));
    }
    // A shortcut to plot a tabular response in Chart Studio. The reserved widget
    // id is a host-interpreted action (see `actions::OPEN_IN_CHARTS`): clicking
    // opens the studio bound to this tab, which is a producer via `provide-dataset`.
    if resp.error.is_none() && response_is_chartable(resp) {
        // The design's `.respstat` ends with a `flex:1` spacer and a lavender
        // `.btn.text.sm`, so the shortcut sits hard right of the status metrics.
        status_children.push(RenderNode::Spacer(Spacer::builder().size(0.0).build()));
        status_children.push(RenderNode::Button(
            Button::builder()
                .id(thoth_plugin_sdk::actions::OPEN_IN_CHARTS)
                .label("Charts")
                .icon(ICON_CHART_LINE)
                .button_type(ButtonType::Text)
                .color(ButtonColor::Primary)
                .button_size(ButtonSize::Small)
                .build(),
        ));
    }
    // Design `.respstat{padding:9px 12px;gap:12px;background:bg-panel}` — a
    // status strip across the top of the response pane.
    let status_row = RenderNode::Row(
        Row::builder()
            .bg_color(BgColor::BgPanel)
            .max_width(true)
            .padding(STRIP_PAD)
            .gap(12.0)
            .align(Align::Fill)
            .children(status_children)
            .build(),
    );

    if let Some(err) = &resp.error {
        return RenderNode::Column(
            Column::builder()
                .gap(0.0)
                .children(vec![
                    status_row,
                    // The pane owns the fill now, so the error body is just
                    // padded text on it (design `.pane-pad{padding:10px 12px}`).
                    RenderNode::Row(
                        Row::builder()
                            .max_width(true)
                            .padding(STRIP_PAD)
                            .children(vec![text(err)])
                            .build(),
                    ),
                ])
                .build(),
        );
    }

    // The tree and the header grid sit inside the floating response pane, which
    // already owns the panel corners and hairline edge — so they draw flush
    // (design `.tree.pane-scroll`), never a second container inside the first.
    let pretty = match &resp.parsed_body {
        Some(val) => {
            RenderNode::JsonTree(JsonTree::builder().value(val.clone()).framed(false).build())
        }
        None => RenderNode::Code(
            Code::builder()
                .value(resp.body.clone())
                .language("text")
                .build(),
        ),
    };

    let header_rows: Vec<Vec<RenderNode>> = resp
        .headers
        .iter()
        .map(|h| vec![text(&h.key), muted(&h.value)])
        .collect();

    let history_options: Vec<SelectOption> = st
        .response_history
        .iter()
        .enumerate()
        .map(|(i, h)| {
            SelectOption::builder()
                .value(i.to_string())
                .label(format!("#{} · {} ({})", i + 1, h.status, h.label))
                .build()
        })
        .collect();
    let history_pane = if st.response_history.is_empty() {
        muted("Send requests in this session to compare response history.")
    } else {
        let left_idx = st.diff_left.min(st.response_history.len() - 1);
        let right_idx = st.diff_right.min(st.response_history.len() - 1);
        let diff_text = compute_line_diff(
            &st.response_history[left_idx].body,
            &st.response_history[right_idx].body,
        );
        RenderNode::Column(
            Column::builder()
                .gap(8.0)
                .children(vec![
                    RenderNode::Row(
                        Row::builder()
                            .gap(8.0)
                            .padding(8.0)
                            .children(vec![
                                muted("Left:"),
                                RenderNode::Select(
                                    Select::builder()
                                        .id("diff-left")
                                        .value(left_idx.to_string())
                                        .options(history_options.clone())
                                        .width(180.0)
                                        .build(),
                                ),
                                muted("Right:"),
                                RenderNode::Select(
                                    Select::builder()
                                        .id("diff-right")
                                        .value(right_idx.to_string())
                                        .options(history_options)
                                        .width(180.0)
                                        .build(),
                                ),
                            ])
                            .build(),
                    ),
                    RenderNode::Code(Code::builder().value(diff_text).language("diff").build()),
                ])
                .build(),
        )
    };

    let resp_tabs = RenderNode::Tabs(
        Tabs::builder()
            .id("resp-tabs")
            .headers(vec![
                "Pretty".to_string(),
                "Raw".to_string(),
                "Headers".to_string(),
                format!("History ({})", st.response_history.len()),
            ])
            .children(vec![
                pretty,
                RenderNode::Code(
                    Code::builder()
                        .value(resp.body.clone())
                        .language("json")
                        .build(),
                ),
                RenderNode::Table(
                    TableView::builder()
                        .headers(vec!["Header".to_string(), "Value".to_string()])
                        .rows(header_rows)
                        .framed(false)
                        .build(),
                ),
                history_pane,
            ])
            .build(),
    );

    RenderNode::Column(
        Column::builder()
            .gap(0.0)
            .children(vec![status_row, resp_tabs])
            .build(),
    )
}

// =============================================================================
// Async HTTP response handler
// =============================================================================

/// Called when the host delivers an async HTTP result via handle_event with
/// kind="http-response".
fn handle_http_response(st: &mut State, event: &UiEvent) {
    if st.pending_request_id.as_deref() != Some(event.widget_id.as_str()) {
        return;
    }

    let val: Value = match serde_json::from_str(&event.value) {
        Ok(v) => v,
        Err(e) => {
            st.loading = false;
            st.pending_request_id = None;
            st.response = Some(ResponseState {
                error: Some(format!("response parse error: {e}")),
                ..Default::default()
            });
            signals::emit_signal("http", &st.method, SignalStatus::Error, 0);
            return;
        }
    };

    let is_consent_pending = val
        .get("err")
        .and_then(|e| e.get("code"))
        .and_then(|c| c.as_str())
        .map(|c| c == "consent_pending")
        .unwrap_or_else(|| {
            val.get("err")
                .and_then(|e| e.get("message"))
                .and_then(|m| m.as_str())
                .map(|m| m.contains("waiting for user consent"))
                .unwrap_or(false)
        });
    if is_consent_pending {
        st.consent_pending = true;
        return;
    }

    st.loading = false;
    st.consent_pending = false;
    st.pending_request_id = None;
    st.resp_tab = "pretty".to_string();

    if let Some(ok) = val.get("ok") {
        let status = ok.get("status").and_then(|v| v.as_u64()).unwrap_or(0) as u16;
        let mut body_raw = ok
            .get("body")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let script_err = if st.post_script.trim().is_empty() {
            None
        } else {
            crate::scripts::run_post_script(&st.post_script, status, &mut body_raw).err()
        };
        let headers: Vec<KvPair> = ok
            .get("headers")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|pair| {
                        let a = pair.as_array()?;
                        Some(KvPair {
                            key: a.first()?.as_str()?.to_string(),
                            value: a.get(1)?.as_str()?.to_string(),
                            enabled: true,
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let duration_ms = ok.get("duration_ms").and_then(|v| v.as_u64());
        let size_bytes = body_raw.len();
        // Keep `body` as the exact raw payload so the Raw tab matches the
        // server response. The Pretty/JSON viewer uses `parsed_body`.
        let parsed_body = serde_json::from_str::<Value>(&body_raw).ok();
        let ms_label = duration_ms
            .map(|ms| format!("{ms}ms"))
            .unwrap_or_else(|| "ok".to_string());
        st.response_history.push(HistoryEntry {
            label: ms_label.clone(),
            status,
            duration_ms,
            body: body_raw.clone(),
        });
        if st.response_history.len() > 20 {
            st.response_history.remove(0);
        }
        let n = st.response_history.len();
        st.diff_left = n.saturating_sub(2);
        st.diff_right = n.saturating_sub(1);

        if status < 400 {
            if let Some(saved) = st
                .saved_requests
                .iter_mut()
                .find(|r| r.name == st.request_name || r.url == st.url)
            {
                saved.cached_response = Some(CachedResponse {
                    status,
                    headers: headers.clone(),
                    body: body_raw.clone(),
                    timestamp: format!("session #{n}"),
                });
                persist_data(&st.saved_requests, &st.env_vars);
            }
        }

        st.response = Some(ResponseState {
            status,
            headers,
            body: body_raw,
            parsed_body,
            error: script_err,
            duration_ms,
            size_bytes,
            is_cached: false,
            cached_at: String::new(),
        });
        // Status-bar signal: request method + HTTP status + latency; >=400 is error.
        let sig_status = if status >= 400 {
            SignalStatus::Error
        } else {
            SignalStatus::Ready
        };
        let latency = duration_ms
            .map(|ms| format!(" · {ms} ms"))
            .unwrap_or_default();
        signals::emit_signal(
            "http",
            &format!("{} {status}{latency}", st.method),
            sig_status,
            0,
        );
    } else if let Some(err) = val.get("err") {
        let message = err
            .get("message")
            .and_then(|v| v.as_str())
            .unwrap_or("unknown error")
            .to_string();
        if let Some(c) = st
            .saved_requests
            .iter()
            .find(|r| r.name == st.request_name || r.url == st.url)
            .and_then(|r| r.cached_response.clone())
        {
            let parsed_body = serde_json::from_str::<Value>(&c.body).ok();
            let size_bytes = c.body.len();
            st.response = Some(ResponseState {
                status: c.status,
                headers: c.headers,
                body: c.body,
                parsed_body,
                error: None,
                duration_ms: None,
                size_bytes,
                is_cached: true,
                cached_at: format!("{} · offline fallback ({message})", c.timestamp),
            });
        } else {
            st.response = Some(ResponseState {
                error: Some(message),
                ..Default::default()
            });
        }
        signals::emit_signal("http", &st.method, SignalStatus::Error, 0);
    } else {
        // Payload had neither `ok` nor `err`: still clear the sticky Loading.
        signals::emit_signal("http", &st.method, SignalStatus::Error, 0);
    }
}

// =============================================================================
// WebSocket handlers
// =============================================================================

/// Human-readable byte count for the status bar.
fn fmt_bytes(n: usize) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    }
}

/// Push the WebSocket status-bar signal: total bytes sent / received.
fn emit_ws_signal(st: &State, status: SignalStatus) {
    let value = format!(
        "↑{} ↓{}",
        fmt_bytes(st.ws_bytes_sent),
        fmt_bytes(st.ws_bytes_recv)
    );
    signals::emit_signal("ws", &value, status, 0);
}

/// Append a log line, capping the log so it can't grow without bound.
fn ws_log(st: &mut State, dir: WsDir, text: impl Into<String>) {
    const MAX: usize = 500;
    st.ws_log.push(WsLogEntry {
        dir,
        text: text.into(),
    });
    if st.ws_log.len() > MAX {
        let excess = st.ws_log.len() - MAX;
        st.ws_log.drain(0..excess);
    }
}

/// Connect headers: enabled custom request headers, plus bearer auth.
fn ws_headers(st: &State) -> Vec<(String, String)> {
    let mut headers: Vec<(String, String)> = st
        .req_headers
        .iter()
        .filter(|h| h.enabled && !h.key.is_empty())
        .map(|h| (h.key.clone(), h.value.clone()))
        .collect();
    if st.auth_type == "bearer" && !st.auth_token.is_empty() {
        headers.push((
            "Authorization".to_string(),
            format!("Bearer {}", st.auth_token),
        ));
    }
    headers
}

fn ws_toggle(st: &mut State) {
    if st.ws_conn_id.is_some() {
        ws_disconnect(st);
    } else {
        ws_connect(st);
    }
}

fn ws_connect(st: &mut State) {
    if st.url.is_empty() {
        return;
    }
    let url = ws_connect_url(st);
    let headers = ws_headers(st);
    match websocket::connect(&url, &headers) {
        Ok(id) => {
            st.ws_conn_id = Some(id);
            st.ws_connected = false;
            st.ws_bytes_sent = 0;
            st.ws_bytes_recv = 0;
            ws_log(st, WsDir::System, format!("connecting to {url}…"));
            emit_ws_signal(st, SignalStatus::Loading);
        }
        Err(e) => ws_log(st, WsDir::System, format!("connect failed: {}", e.message)),
    }
}

fn ws_disconnect(st: &mut State) {
    if let Some(id) = st.ws_conn_id.take() {
        websocket::close(&id);
    }
    st.ws_connected = false;
    ws_log(st, WsDir::System, "disconnected");
}

fn ws_send(st: &mut State) {
    let Some(id) = st.ws_conn_id.clone() else {
        return;
    };
    let text = st.ws_send_text.clone();
    if text.is_empty() {
        return;
    }
    match websocket::send_text(&id, &text) {
        Ok(()) => {
            st.ws_bytes_sent += text.len();
            ws_log(st, WsDir::Sent, text);
            st.ws_send_text.clear();
            emit_ws_signal(st, SignalStatus::Ready);
        }
        Err(e) => ws_log(st, WsDir::System, format!("send failed: {}", e.message)),
    }
}

/// Fold a host WebSocket event (ws-open/message/error/close) into state.
fn handle_ws_event(st: &mut State, event: &UiEvent) {
    // Only events for the current connection matter (ignore a stale one).
    if st.ws_conn_id.as_deref() != Some(event.widget_id.as_str()) {
        return;
    }
    match event.kind.as_str() {
        "ws-open" => {
            st.ws_connected = true;
            ws_log(st, WsDir::System, "connected");
            emit_ws_signal(st, SignalStatus::Ready);
        }
        "ws-message" => {
            let v: Value = serde_json::from_str(&event.value).unwrap_or(Value::Null);
            if let Some(t) = v.get("text").and_then(|t| t.as_str()) {
                st.ws_bytes_recv += t.len();
                ws_log(st, WsDir::Recv, t.to_string());
            } else if let Some(hex) = v.get("binary").and_then(|b| b.as_str()) {
                let len = v.get("len").and_then(|l| l.as_u64()).unwrap_or(0);
                st.ws_bytes_recv += len as usize;
                ws_log(st, WsDir::Recv, format!("<binary {len} bytes> {hex}"));
            }
            emit_ws_signal(st, SignalStatus::Ready);
        }
        "ws-error" => {
            // Errors are terminal (the host task ends), so reset like a close.
            st.ws_connected = false;
            st.ws_conn_id = None;
            let msg = event.value.clone();
            ws_log(st, WsDir::System, format!("error: {msg}"));
            emit_ws_signal(st, SignalStatus::Error);
            // Release the host-side connection entry.
            websocket::close(&event.widget_id);
        }
        "ws-close" => {
            let v: Value = serde_json::from_str(&event.value).unwrap_or(Value::Null);
            let code = v.get("code").and_then(|c| c.as_u64()).unwrap_or(0);
            let reason = v
                .get("reason")
                .and_then(|r| r.as_str())
                .unwrap_or("")
                .to_string();
            st.ws_connected = false;
            st.ws_conn_id = None;
            let msg = if reason.is_empty() {
                format!("closed ({code})")
            } else {
                format!("closed ({code}): {reason}")
            };
            ws_log(st, WsDir::System, msg);
            // Keep the final byte totals visible, but mark the socket idle.
            emit_ws_signal(st, SignalStatus::Ready);
            // Release the host-side connection entry (server-initiated close).
            websocket::close(&event.widget_id);
        }
        _ => {}
    }
}

// =============================================================================
// Event → state mutations
// =============================================================================

pub fn apply_event(st: &mut State, event: &UiEvent) {
    if event.kind == "http-response" {
        handle_http_response(st, event);
        return;
    }
    // WebSocket lifecycle/message events are keyed by connection id, not a
    // known widget id, so route them by kind.
    if event.kind.starts_with("ws-") {
        handle_ws_event(st, event);
        return;
    }

    match event.widget_id.as_str() {
        "ws-toggle" => ws_toggle(st),
        "ws-send-text" => {
            st.ws_send_text = parse_str(&event.value);
            // Enter in the box sends.
            if event.kind == "submit" {
                ws_send(st);
            }
        }
        "ws-send" => ws_send(st),
        "request-name" => st.request_name = parse_str(&event.value),
        "request-folder" => st.request_folder = parse_str(&event.value),
        "env-vars" => {
            st.env_vars = parse_kv_list(&event.value);
            persist_data(&st.saved_requests, &st.env_vars);
        }
        "diff-left" => {
            if let Ok(i) = parse_str(&event.value).parse::<usize>() {
                st.diff_left = i;
            }
        }
        "diff-right" => {
            if let Ok(i) = parse_str(&event.value).parse::<usize>() {
                st.diff_right = i;
            }
        }

        "method" => st.method = parse_str(&event.value),
        "url" => {
            let raw = parse_str(&event.value);
            parse_url_into_state(st, raw);
            // Typing/pasting a ws(s):// URL switches the method to WS/WSS so the
            // UI enters WebSocket mode.
            let scheme = st.url.trim_start().to_ascii_lowercase();
            if scheme.starts_with("wss://") {
                st.method = "WSS".to_string();
            } else if scheme.starts_with("ws://") {
                st.method = "WS".to_string();
            } else if st.ws_conn_id.is_some() && !is_ws_url(&st.url) {
                // Navigated away from a WebSocket endpoint while connected —
                // close the socket so it isn't orphaned.
                ws_disconnect(st);
            }
        }

        "req-tabs" if parse_str(&event.value) == "Body" && !is_body_method(&st.method) => {
            st.method = "POST".to_string();
        }

        "params" => st.params = parse_kv_list(&event.value),
        "headers" => st.req_headers = parse_kv_list(&event.value),
        "body" => st.body = parse_str(&event.value),
        "pre-script" => st.pre_script = parse_str(&event.value),
        "post-script" => st.post_script = parse_str(&event.value),

        "auth-type" => st.auth_type = parse_str(&event.value),
        "auth-token" => st.auth_token = parse_str(&event.value),
        "auth-username" => st.auth_username = parse_str(&event.value),
        "auth-password" => st.auth_password = parse_str(&event.value),
        "auth-key-name" => st.auth_key_name = parse_str(&event.value),
        "auth-key-value" => st.auth_key_value = parse_str(&event.value),
        "auth-key-in" => st.auth_key_in = parse_str(&event.value),

        "send" if !st.url.is_empty() => {
            let req = if st.pre_script.trim().is_empty() {
                build_request(st)
            } else {
                let saved_headers = st.req_headers.clone();
                let saved_params = st.params.clone();
                let saved_body = st.body.clone();
                crate::scripts::run_pre_script(st);
                let built = build_request(st);
                st.req_headers = saved_headers;
                st.params = saved_params;
                st.body = saved_body;
                built
            };
            let request_id = http_client::submit(&req);
            st.pending_request_id = Some(request_id);
            st.loading = true;
            st.response = None;
            // Push a "requesting" signal (method only); the response overwrites
            // it with method + status + latency.
            signals::emit_signal("http", &st.method, SignalStatus::Loading, 0);
        }

        _ => {}
    }
}
