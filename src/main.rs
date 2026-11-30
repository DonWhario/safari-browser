//! A small Safari-like web browser for Linux.
//!
//! Built on GTK3 (the `gtk` crate) for the shell and WebKit2GTK (the
//! `webkit2gtk` crate) for the web engine — the same engine family that powers
//! Safari. Besides tabbed browsing it reproduces the capabilities Apple
//! advertises for Safari that are achievable off the Apple platform:
//!
//!   * Intelligent Tracking Prevention (WebKit ITP)
//!   * Third-party cookie blocking
//!   * Private Browsing (ephemeral sessions)
//!   * Tracking-parameter stripping from URLs (utm_*, fbclid, gclid, …)
//!   * Automatic HTTP → HTTPS upgrade
//!   * A Privacy Report popover
//!   * A local, persistent Reading List
//!   * Profiles — separate, persistent cookies/history/cache per profile
//!   * Tab Groups — named groups of tabs you can switch between
//!   * A download manager with a chosen destination (fixed folder or a
//!     "ask every time" save dialog) and live progress, like Safari's
//!
//! Per-tab process isolation, the fast JavaScriptCore engine and modern web
//! standards come for free from WebKit itself.

use std::cell::{Cell, RefCell};
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;

use gtk::gdk;
use gtk::glib;
use gtk::prelude::*;
use gtk::{
    Application, ApplicationWindow, Box as GtkBox, Button, CheckButton, CssProvider, Entry,
    EntryIconPosition, FileChooserAction, FileChooserDialog, HeaderBar, IconSize, Image, Label,
    ListBox, MenuButton, Notebook, Orientation, Popover, ProgressBar, ReliefStyle, ResponseType,
    ScrolledWindow, Separator, Stack, StyleContext,
};
// webkit2gtk 2.0 has no `prelude`; its extension traits are re-exported at the
// crate root, so we bring in the ones whose methods we actually call.
use webkit2gtk::{
    CookieAcceptPolicy, CookieManagerExt, Download, DownloadExt, NavigationPolicyDecision,
    NavigationPolicyDecisionExt, PolicyDecisionExt, PolicyDecisionType, SettingsExt,
    URIRequestExt, URIResponseExt, WebContext, WebContextExt, WebView, WebViewExt,
    WebsiteDataManager, WebsiteDataManagerExt,
};

const APP_ID: &str = "org.rustsafari.Browser";
/// The offline start page, embedded in the binary.
const START_PAGE: &str = include_str!("start_page.html");

/// Query-string keys that only exist to track you across the web. Any key here,
/// plus anything beginning with `utm_`, is stripped before navigating.
const TRACKING_PARAMS: &[&str] = &[
    "fbclid", "gclid", "gclsrc", "dclid", "msclkid", "mc_eid", "mc_cid", "_hsenc", "_hsmi",
    "igshid", "mkt_tok", "yclid", "_openstat", "wickedid", "twclid", "vero_id", "oly_anon_id",
    "oly_enc_id", "s_cid", "ml_subscriber", "ml_subscriber_hash", "spm", "scm", "fb_action_ids",
    "fb_action_types", "fb_source", "campaign_id", "ad_id",
];

/// Lightweight, Safari-inspired theming layered on top of the GTK theme.
const CSS: &str = r#"
headerbar { min-height: 46px; padding: 4px 6px; }
entry.address {
    border-radius: 11px;
    padding: 6px 12px;
    min-height: 24px;
    background: alpha(@theme_base_color, 0.9);
}
entry.address:focus { box-shadow: 0 0 0 3px alpha(#0071e3, 0.35); }
button.nav, .nav { border-radius: 9px; padding: 2px 8px; margin: 0 1px; }
notebook > header { padding: 2px 4px; }
notebook > header tab { border-radius: 8px 8px 0 0; padding: 4px 8px; min-height: 30px; }
notebook > header tab button { padding: 0; min-width: 18px; min-height: 18px; border-radius: 6px; }
.popmenu { padding: 8px; }
.popmenu button { border-radius: 8px; padding: 6px 10px; }
.privacy-title { font-weight: 700; font-size: 1.05em; }
.dl-active { color: #0071e3; }
"#;

// ===========================================================================
// Persistence paths
// ===========================================================================

fn data_dir() -> PathBuf {
    let d = glib::user_data_dir().join("safari-browser");
    let _ = fs::create_dir_all(&d);
    d
}

// ===========================================================================
// Reading List (Apple's "Lecturas") — local and persistent, no iCloud.
// ===========================================================================

#[derive(Clone)]
struct ReadingList {
    items: Rc<RefCell<Vec<(String, String)>>>, // (uri, title)
    path: PathBuf,
}

impl ReadingList {
    fn load() -> ReadingList {
        let path = data_dir().join("reading-list.tsv");
        let mut items = Vec::new();
        if let Ok(text) = fs::read_to_string(&path) {
            for line in text.lines() {
                if let Some((uri, title)) = line.split_once('\t') {
                    items.push((uri.to_string(), title.to_string()));
                }
            }
        }
        ReadingList {
            items: Rc::new(RefCell::new(items)),
            path,
        }
    }

    fn save(&self) {
        let mut out = String::new();
        for (uri, title) in self.items.borrow().iter() {
            out.push_str(uri);
            out.push('\t');
            out.push_str(title);
            out.push('\n');
        }
        let _ = fs::write(&self.path, out);
    }

    fn add(&self, uri: &str, title: &str) {
        if uri.is_empty() || uri.starts_with("about:") {
            return;
        }
        {
            let mut items = self.items.borrow_mut();
            if items.iter().any(|(u, _)| u == uri) {
                return;
            }
            let title = if title.is_empty() { uri } else { title };
            items.insert(0, (uri.to_string(), title.to_string()));
        }
        self.save();
    }

    fn remove(&self, uri: &str) {
        self.items.borrow_mut().retain(|(u, _)| u != uri);
        self.save();
    }
}

// ===========================================================================
// Downloads — destination preference + live progress (Safari-style)
// ===========================================================================

/// The lifecycle phase of a single download, used to drive the row UI and to
/// finalize (badge/counter) exactly once.
#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Active,
    Done,
    Failed,
    Canceled,
}

/// Where downloaded files go. Either a fixed folder, or a "Guardar como" dialog
/// shown for each download (Safari's "Preguntar para cada descarga").
struct DownloadPrefs {
    ask: bool,
    dir: PathBuf,
}

impl DownloadPrefs {
    fn config_path() -> PathBuf {
        data_dir().join("downloads.conf")
    }

    fn default_dir() -> PathBuf {
        glib::user_special_dir(glib::UserDirectory::Downloads)
            .unwrap_or_else(|| glib::home_dir().join("Descargas"))
    }

    fn load() -> DownloadPrefs {
        let mut ask = true; // default: ask where to save, like Safari can
        let mut dir = Self::default_dir();
        if let Ok(text) = fs::read_to_string(Self::config_path()) {
            for line in text.lines() {
                if let Some((k, v)) = line.split_once('=') {
                    match k.trim() {
                        "ask" => ask = v.trim() == "true",
                        "dir" if !v.trim().is_empty() => dir = PathBuf::from(v.trim()),
                        _ => {}
                    }
                }
            }
        }
        DownloadPrefs { ask, dir }
    }

    fn save(&self) {
        let out = format!("ask={}\ndir={}\n", self.ask, self.dir.to_string_lossy());
        let _ = fs::write(Self::config_path(), out);
    }
}

/// Human-readable byte size, e.g. 1536 -> "1.5 KB".
fn human_bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut f = n as f64;
    let mut i = 0;
    while f >= 1024.0 && i < UNITS.len() - 1 {
        f /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{n} B")
    } else {
        format!("{f:.1} {}", UNITS[i])
    }
}

/// A non-colliding path inside `dir` for `filename`, appending " (1)", " (2)" …
/// before the extension if needed.
fn unique_path(dir: &std::path::Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if !candidate.exists() {
        return candidate;
    }
    let p = std::path::Path::new(filename);
    let stem = p
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "descarga".to_string());
    let ext = p.extension().map(|s| s.to_string_lossy().into_owned());
    for i in 1.. {
        let name = match &ext {
            Some(e) => format!("{stem} ({i}).{e}"),
            None => format!("{stem} ({i})"),
        };
        let c = dir.join(name);
        if !c.exists() {
            return c;
        }
    }
    unreachable!()
}

// ===========================================================================
// Profiles and Tab Groups
// ===========================================================================

/// A browsing profile: its own WebKit context with isolated cookies, history,
/// cache and ITP data stored under its own directory.
#[derive(Clone)]
struct Profile {
    name: String,
    ctx: WebContext,
}

/// A named group of tabs. Each group is backed by its own `Notebook` living in
/// the window's `Stack`; switching groups just swaps the visible notebook.
#[derive(Clone)]
struct Group {
    name: String,
    notebook: Notebook,
}

/// Escape a string for safe embedding inside a JSON string literal.
fn json_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            '\n' => o.push_str("\\n"),
            '\r' => o.push_str("\\r"),
            '\t' => o.push_str("\\t"),
            '<' => o.push_str("\\u003c"), // avoid closing the <script> element
            c if (c as u32) < 0x20 => o.push_str(&format!("\\u{:04x}", c as u32)),
            c => o.push(c),
        }
    }
    o
}

fn sanitize_id(name: &str) -> String {
    let s: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if s.is_empty() {
        "perfil".to_string()
    } else {
        s
    }
}

/// Apply Safari-style privacy defaults to a WebKit context: Intelligent
/// Tracking Prevention on, third-party cookies blocked.
fn harden(ctx: &WebContext) {
    if let Some(dm) = ctx.website_data_manager() {
        dm.set_itp_enabled(true);
    }
    if let Some(cm) = ctx.cookie_manager() {
        cm.set_accept_policy(CookieAcceptPolicy::NoThirdParty);
    }
}

/// Build a persistent context for a named profile, with its storage under a
/// profile-specific directory.
fn make_profile_ctx(name: &str) -> WebContext {
    let base = data_dir().join("profiles").join(sanitize_id(name));
    let data = base.join("data");
    let cache = base.join("cache");
    let _ = fs::create_dir_all(&data);
    let _ = fs::create_dir_all(&cache);
    let dm = WebsiteDataManager::builder()
        .base_data_directory(data.to_string_lossy().as_ref())
        .base_cache_directory(cache.to_string_lossy().as_ref())
        .build();
    let ctx = WebContext::builder().website_data_manager(&dm).build();
    harden(&ctx);
    ctx
}

// ===========================================================================
// Shared UI handle
// ===========================================================================

#[derive(Clone)]
struct Ui {
    window: ApplicationWindow,
    stack: Stack,
    url_entry: Entry,
    back_btn: Button,
    forward_btn: Button,
    group_btn: MenuButton,
    profile_btn: MenuButton,
    groups: Rc<RefCell<Vec<Group>>>,
    group_seq: Rc<Cell<u32>>,
    profiles: Rc<RefCell<Vec<Profile>>>,
    active_profile: Rc<Cell<usize>>,
    private_ctx: WebContext,
    trackers: Rc<Cell<u32>>,
    reading: ReadingList,
    groups_path: PathBuf,
    profiles_path: PathBuf,
    // Downloads
    dl_prefs: Rc<RefCell<DownloadPrefs>>,
    dl_btn: MenuButton,
    dl_list: ListBox,
    dl_empty: Label,
    dl_active: Rc<Cell<u32>>,
}

impl Ui {
    // --- Context lookups ---------------------------------------------------

    fn current_notebook(&self) -> Option<Notebook> {
        self.stack
            .visible_child()
            .and_then(|c| c.downcast::<Notebook>().ok())
    }

    fn current_webview(&self) -> Option<WebView> {
        let nb = self.current_notebook()?;
        let idx = nb.current_page()?;
        nb.nth_page(Some(idx))?.downcast::<WebView>().ok()
    }

    /// True when `wv` is the selected tab of the currently visible group.
    fn is_current(&self, wv: &WebView) -> bool {
        if let (Some(parent_nb), Some(cur)) = (
            wv.parent().and_then(|p| p.downcast::<Notebook>().ok()),
            self.current_notebook(),
        ) {
            parent_nb == cur && parent_nb.page_num(wv) == parent_nb.current_page()
        } else {
            false
        }
    }

    fn active_profile_ctx(&self) -> WebContext {
        let profiles = self.profiles.borrow();
        let i = self.active_profile.get().min(profiles.len().saturating_sub(1));
        profiles[i].ctx.clone()
    }

    // --- Chrome refresh ----------------------------------------------------

    fn sync_chrome(&self, wv: &WebView) {
        let uri = wv.uri().map(|s| s.to_string()).unwrap_or_default();
        if uri.starts_with("about:") || uri.is_empty() {
            self.url_entry.set_text("");
        } else {
            self.url_entry.set_text(&uri);
        }
        self.url_entry.set_icon_from_icon_name(
            EntryIconPosition::Primary,
            Some(if uri.starts_with("https://") {
                "channel-secure-symbolic"
            } else {
                "system-search-symbolic"
            }),
        );
        self.back_btn.set_sensitive(wv.can_go_back());
        self.forward_btn.set_sensitive(wv.can_go_forward());
        let title = wv.title().map(|s| s.to_string()).unwrap_or_default();
        self.window
            .set_title(if title.is_empty() { "Safari" } else { &title });
    }

    fn refresh_labels(&self) {
        let cur = self.current_notebook();
        let gname = self
            .groups
            .borrow()
            .iter()
            .find(|g| Some(&g.notebook) == cur.as_ref())
            .map(|g| g.name.clone())
            .unwrap_or_else(|| "Pestañas".to_string());
        self.group_btn.set_label(&format!("👥 {gname} ▾"));

        let profiles = self.profiles.borrow();
        let i = self.active_profile.get().min(profiles.len().saturating_sub(1));
        let pname = profiles.get(i).map(|p| p.name.clone()).unwrap_or_default();
        self.profile_btn.set_label(&format!("👤 {pname} ▾"));
    }

    // --- Tabs --------------------------------------------------------------

    fn new_tab_in(
        &self,
        notebook: &Notebook,
        uri: Option<&str>,
        load: bool,
        private: bool,
    ) -> WebView {
        let ctx = if private {
            self.private_ctx.clone()
        } else {
            self.active_profile_ctx()
        };
        let webview = WebView::builder().web_context(&ctx).build();
        if private {
            // Marker so the session snapshot skips private tabs.
            webview.set_widget_name("private");
        }

        if let Some(settings) = WebViewExt::settings(&webview) {
            settings.set_enable_developer_extras(true);
            settings.set_enable_smooth_scrolling(true);
            settings.set_javascript_can_open_windows_automatically(true);
        }

        // Tab label: title + close button.
        let tab_box = GtkBox::new(Orientation::Horizontal, 6);
        let base_title = if private {
            "🕶 Pestaña privada".to_string()
        } else if let Some(u) = uri {
            display_host(u)
        } else {
            "Nueva pestaña".to_string()
        };
        let tab_label = Label::new(Some(base_title.as_str()));
        tab_label.set_ellipsize(gtk::pango::EllipsizeMode::End);
        tab_label.set_width_chars(14);
        tab_label.set_max_width_chars(20);
        let close_btn = Button::new();
        close_btn.set_image(Some(&Image::from_icon_name(
            Some("window-close-symbolic"),
            IconSize::Menu,
        )));
        close_btn.set_relief(ReliefStyle::None);
        close_btn.set_tooltip_text(Some("Cerrar pestaña"));
        tab_box.pack_start(&tab_label, true, true, 0);
        tab_box.pack_start(&close_btn, false, false, 0);
        tab_box.show_all();

        let idx = notebook.append_page(&webview, Some(&tab_box));
        notebook.set_tab_reorderable(&webview, true);
        webview.show_all();

        // Close button.
        {
            let notebook = notebook.clone();
            let ui = self.clone();
            let wv = webview.clone();
            close_btn.connect_clicked(move |_| {
                if let Some(i) = notebook.page_num(&wv) {
                    notebook.remove_page(Some(i));
                }
                if notebook.n_pages() == 0 {
                    ui.new_tab_in(&notebook, None, true, false);
                }
                ui.save_groups();
            });
        }

        // Title -> tab label + window title.
        {
            let ui = self.clone();
            let tab_label = tab_label.clone();
            webview.connect_title_notify(move |wv| {
                let title = wv.title().map(|s| s.to_string()).unwrap_or_default();
                let shown = if title.is_empty() {
                    base_title.to_string()
                } else if private {
                    format!("🕶 {title}")
                } else {
                    title.clone()
                };
                tab_label.set_text(&shown);
                tab_label.set_tooltip_text(Some(&shown));
                if ui.is_current(wv) {
                    ui.window
                        .set_title(if title.is_empty() { "Safari" } else { &title });
                }
            });
        }

        // URI -> address bar + nav buttons.
        {
            let ui = self.clone();
            webview.connect_uri_notify(move |wv| {
                if ui.is_current(wv) {
                    ui.sync_chrome(wv);
                }
            });
        }

        // Loading progress -> entry progress bar.
        {
            let ui = self.clone();
            webview.connect_estimated_load_progress_notify(move |wv| {
                if ui.is_current(wv) {
                    let p = wv.estimated_load_progress();
                    ui.url_entry
                        .set_progress_fraction(if p >= 1.0 { 0.0 } else { p });
                }
            });
        }

        // Load state -> clear progress, refresh nav, snapshot the session.
        {
            let ui = self.clone();
            webview.connect_load_changed(move |wv, event| {
                if event == webkit2gtk::LoadEvent::Finished {
                    ui.save_groups();
                }
                if ui.is_current(wv) {
                    if event == webkit2gtk::LoadEvent::Finished {
                        ui.url_entry.set_progress_fraction(0.0);
                    }
                    ui.back_btn.set_sensitive(wv.can_go_back());
                    ui.forward_btn.set_sensitive(wv.can_go_forward());
                }
            });
        }

        // Privacy: clean tracking params + upgrade to HTTPS.
        {
            let trackers = self.trackers.clone();
            webview.connect_decide_policy(move |wv, decision, dtype| {
                if dtype == PolicyDecisionType::NavigationAction {
                    if let Some(nav) = decision.downcast_ref::<NavigationPolicyDecision>() {
                        if let Some(uri) = nav
                            .navigation_action()
                            .and_then(|a| a.request())
                            .and_then(|r| r.uri())
                        {
                            if let Some(clean) = clean_url(&uri, &trackers) {
                                decision.ignore();
                                wv.load_uri(&clean);
                                return true;
                            }
                        }
                    }
                }
                false
            });
        }

        // window.open / target=_blank -> new tab in the same group + mode.
        {
            let ui = self.clone();
            let notebook = notebook.clone();
            webview.connect_create(move |_wv, action| {
                let uri = action.request().and_then(|r| r.uri());
                let new_wv = ui.new_tab_in(&notebook, uri.as_deref(), false, private);
                Some(new_wv.upcast::<gtk::Widget>())
            });
        }

        if load {
            match uri {
                Some(u) => webview.load_uri(u),
                None => webview.load_html(&self.render_start_page(), None),
            }
        }
        notebook.set_current_page(Some(idx));
        webview.grab_focus();
        webview
    }

    /// New tab in the currently visible group.
    fn new_tab(&self, uri: Option<&str>, load: bool, private: bool) {
        if let Some(nb) = self.current_notebook() {
            self.new_tab_in(&nb, uri, load, private);
        }
    }

    fn add_current_to_reading(&self) {
        if let Some(wv) = self.current_webview() {
            let uri = wv.uri().map(|s| s.to_string()).unwrap_or_default();
            let title = wv.title().map(|s| s.to_string()).unwrap_or_default();
            self.reading.add(&uri, &title);
        }
    }

    /// Render the start page HTML with live data injected: the session tracker
    /// count (Privacy Report) and the saved Reading List.
    fn render_start_page(&self) -> String {
        let trackers = self.trackers.get().to_string();
        let items = self.reading.items.borrow();
        let reading_json = {
            let entries: Vec<String> = items
                .iter()
                .map(|(u, t)| format!("{{\"t\":\"{}\",\"u\":\"{}\"}}", json_escape(t), json_escape(u)))
                .collect();
            format!("[{}]", entries.join(","))
        };
        START_PAGE
            .replace("{{TRACKERS}}", &trackers)
            .replace("{{READING_JSON}}", &reading_json)
    }

    // --- Groups ------------------------------------------------------------

    /// Create a group, fill it with `urls` (or one blank tab), make it visible.
    fn add_group(&self, name: &str, urls: &[String]) {
        let notebook = Notebook::new();
        notebook.set_scrollable(true);
        notebook.set_show_border(false);
        {
            let ui = self.clone();
            notebook.connect_switch_page(move |nb, page, _| {
                if let Some(wv) = page.downcast_ref::<WebView>() {
                    // Load a lazily-restored tab the first time it is selected.
                    if let Some(uri) = unsafe { wv.steal_data::<String>("safari_pending") } {
                        wv.load_uri(&uri);
                    }
                    if ui.current_notebook().as_ref() == Some(nb) {
                        ui.sync_chrome(wv);
                    }
                }
            });
        }

        let seq = self.group_seq.get();
        self.group_seq.set(seq + 1);
        let id = format!("grp{seq}");
        self.stack.add_named(&notebook, &id);
        self.groups.borrow_mut().push(Group {
            name: name.to_string(),
            notebook: notebook.clone(),
        });

        if urls.is_empty() {
            self.new_tab_in(&notebook, None, true, false);
        } else {
            // Load only the first tab now; restore the rest lazily (they load
            // when first selected) so a saved session with many heavy tabs
            // doesn't blow past WebKit's memory limit at startup.
            for (i, u) in urls.iter().enumerate() {
                let wv = self.new_tab_in(&notebook, Some(u), i == 0, false);
                if i != 0 {
                    unsafe { wv.set_data("safari_pending", u.clone()) };
                }
            }
            notebook.set_current_page(Some(0));
        }
        notebook.show_all();
        self.stack.set_visible_child(&notebook);
        self.refresh_labels();
        self.save_groups();
    }

    fn switch_group(&self, notebook: &Notebook) {
        self.stack.set_visible_child(notebook);
        self.refresh_labels();
        if let Some(wv) = self.current_webview() {
            self.sync_chrome(&wv);
        }
    }

    fn delete_group(&self, notebook: &Notebook) {
        if self.groups.borrow().len() <= 1 {
            return; // keep at least one group
        }
        self.stack.remove(notebook);
        self.groups.borrow_mut().retain(|g| &g.notebook != notebook);
        if let Some(first) = self.groups.borrow().first().map(|g| g.notebook.clone()) {
            self.stack.set_visible_child(&first);
        }
        self.refresh_labels();
        if let Some(wv) = self.current_webview() {
            self.sync_chrome(&wv);
        }
        self.save_groups();
    }

    // --- Session / profile persistence ------------------------------------

    /// Snapshot every non-private group and tab to disk.
    fn save_groups(&self) {
        let mut out = String::new();
        for g in self.groups.borrow().iter() {
            let mut line = g.name.replace(['\t', '\n'], " ");
            for child in g.notebook.children() {
                if let Ok(wv) = child.downcast::<WebView>() {
                    if wv.widget_name() == "private" {
                        continue;
                    }
                    let uri = wv.uri().map(|s| s.to_string()).unwrap_or_default();
                    if uri.is_empty() || uri.starts_with("about:") || uri.starts_with("data:") {
                        continue;
                    }
                    line.push('\t');
                    line.push_str(&uri);
                }
            }
            out.push_str(&line);
            out.push('\n');
        }
        let _ = fs::write(&self.groups_path, out);
    }

    fn save_profiles(&self) {
        let mut out = String::new();
        for p in self.profiles.borrow().iter() {
            out.push_str(&p.name.replace(['\t', '\n'], " "));
            out.push('\n');
        }
        let _ = fs::write(&self.profiles_path, out);
    }

    fn add_profile(&self, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let ctx = make_profile_ctx(name);
        self.attach_downloads(&ctx);
        self.profiles.borrow_mut().push(Profile {
            name: name.to_string(),
            ctx,
        });
        self.active_profile.set(self.profiles.borrow().len() - 1);
        self.save_profiles();
        self.refresh_labels();
    }

    // --- Downloads ---------------------------------------------------------

    /// Route a context's downloads through our manager.
    fn attach_downloads(&self, ctx: &WebContext) {
        let ui = self.clone();
        ctx.connect_download_started(move |_ctx, download| {
            ui.on_download_started(download);
        });
    }

    /// Tint the toolbar button and update its tooltip while downloads run.
    fn update_dl_badge(&self) {
        let n = self.dl_active.get();
        let sc = self.dl_btn.style_context();
        if n > 0 {
            self.dl_btn
                .set_tooltip_text(Some(&format!("Descargas — {n} activa(s)")));
            sc.add_class("dl-active");
        } else {
            self.dl_btn.set_tooltip_text(Some("Descargas"));
            sc.remove_class("dl-active");
        }
    }

    /// Wire up a freshly started download: choose a destination (fixed folder or
    /// a save dialog), then track its progress in a row in the downloads list.
    fn on_download_started(&self, download: &Download) {
        // Per-download mutable state shared across the signal closures.
        let phase = Rc::new(Cell::new(Phase::Active));
        let path: Rc<RefCell<Option<PathBuf>>> = Rc::new(RefCell::new(None));
        let received = Rc::new(Cell::new(0u64));
        let total = Rc::new(Cell::new(0u64));
        let finalized = Rc::new(Cell::new(false));

        // --- Row widgets ---
        let row = GtkBox::new(Orientation::Vertical, 3);
        row.set_margin_top(4);
        row.set_margin_bottom(4);
        let top = GtkBox::new(Orientation::Horizontal, 6);
        let name = Label::new(Some("Preparando descarga…"));
        name.set_xalign(0.0);
        name.set_hexpand(true);
        name.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
        name.set_max_width_chars(34);
        let action = Button::new();
        action.set_relief(ReliefStyle::None);
        action.set_image(Some(&Image::from_icon_name(
            Some("process-stop-symbolic"),
            IconSize::Menu,
        )));
        action.set_tooltip_text(Some("Cancelar"));
        top.pack_start(&name, true, true, 0);
        top.pack_start(&action, false, false, 0);
        let bar = ProgressBar::new();
        let status = Label::new(Some("Iniciando…"));
        status.set_xalign(0.0);
        status.set_ellipsize(gtk::pango::EllipsizeMode::End);
        row.pack_start(&top, false, false, 0);
        row.pack_start(&bar, false, false, 0);
        row.pack_start(&status, false, false, 0);

        self.dl_empty.hide();
        self.dl_list.insert(&row, 0);
        self.dl_list.show_all();

        self.dl_active.set(self.dl_active.get() + 1);
        self.update_dl_badge();

        // Finalize (decrement the active counter) exactly once.
        let finalize = {
            let ui = self.clone();
            let finalized = finalized.clone();
            move || {
                if !finalized.replace(true) {
                    ui.dl_active.set(ui.dl_active.get().saturating_sub(1));
                    ui.update_dl_badge();
                }
            }
        };

        // Action button: cancel while active, open the file once done.
        {
            let phase = phase.clone();
            let path = path.clone();
            let download = download.clone();
            let window = self.window.clone();
            action.connect_clicked(move |_| match phase.get() {
                Phase::Active => {
                    phase.set(Phase::Canceled);
                    download.cancel();
                }
                Phase::Done => {
                    if let Some(p) = path.borrow().as_ref() {
                        if let Ok(uri) = glib::filename_to_uri(p, None) {
                            let _ = gtk::show_uri_on_window(Some(&window), &uri, 0);
                        }
                    }
                }
                _ => {}
            });
        }

        // Decide where the file is saved (runs before data flows).
        {
            let ui = self.clone();
            let name = name.clone();
            let status = status.clone();
            let total = total.clone();
            let path = path.clone();
            let phase = phase.clone();
            let action = action.clone();
            let finalize = finalize.clone();
            download.connect_decide_destination(move |dl, suggested| {
                if let Some(resp) = dl.response() {
                    let cl = resp.content_length();
                    if cl > 0 {
                        total.set(cl);
                    }
                }
                let suggested = suggested.trim();
                let suggested = if suggested.is_empty() {
                    "descarga"
                } else {
                    suggested
                };

                let (ask, dir) = {
                    let p = ui.dl_prefs.borrow();
                    (p.ask, p.dir.clone())
                };
                let dest: Option<PathBuf> = if ask {
                    let dialog = FileChooserDialog::with_buttons(
                        Some("Guardar como"),
                        Some(&ui.window),
                        FileChooserAction::Save,
                        &[
                            ("Cancelar", ResponseType::Cancel),
                            ("Guardar", ResponseType::Accept),
                        ],
                    );
                    let _ = dialog.set_current_folder(&dir);
                    dialog.set_current_name(suggested);
                    dialog.set_do_overwrite_confirmation(true);
                    let chosen = match dialog.run() {
                        ResponseType::Accept => dialog.filename(),
                        _ => None,
                    };
                    dialog.close();
                    chosen
                } else {
                    let _ = fs::create_dir_all(&dir);
                    Some(unique_path(&dir, suggested))
                };

                match dest {
                    Some(p) => {
                        dl.set_allow_overwrite(true);
                        dl.set_destination(&p.to_string_lossy());
                        let shown = p
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_else(|| suggested.to_string());
                        name.set_text(&shown);
                        name.set_tooltip_text(Some(&p.to_string_lossy()));
                        status.set_text("Iniciando…");
                        *path.borrow_mut() = Some(p);
                        true
                    }
                    None => {
                        phase.set(Phase::Canceled);
                        dl.cancel();
                        status.set_text("Cancelada");
                        action.hide();
                        finalize();
                        true
                    }
                }
            });
        }

        // Progress bar.
        {
            let bar = bar.clone();
            download.connect_estimated_progress_notify(move |dl| {
                bar.set_fraction(dl.estimated_progress());
            });
        }

        // Bytes received -> "X de Y".
        {
            let status = status.clone();
            let received = received.clone();
            let total = total.clone();
            let phase = phase.clone();
            download.connect_received_data(move |_dl, len| {
                if phase.get() != Phase::Active {
                    return;
                }
                received.set(received.get() + len);
                let r = received.get();
                let t = total.get();
                if t > 0 {
                    status.set_text(&format!("{} de {}", human_bytes(r), human_bytes(t)));
                } else {
                    status.set_text(&human_bytes(r));
                }
            });
        }

        // Completed.
        {
            let bar = bar.clone();
            let status = status.clone();
            let action = action.clone();
            let phase = phase.clone();
            let path = path.clone();
            let finalize = finalize.clone();
            download.connect_finished(move |_dl| {
                if phase.get() != Phase::Active {
                    return;
                }
                let saved = path.borrow().as_ref().map(|p| p.exists()).unwrap_or(false);
                if saved {
                    phase.set(Phase::Done);
                    bar.set_fraction(1.0);
                    let size = path
                        .borrow()
                        .as_ref()
                        .and_then(|p| fs::metadata(p).ok())
                        .map(|m| m.len())
                        .unwrap_or(0);
                    status.set_text(&format!("Completada — {}", human_bytes(size)));
                    action.set_image(Some(&Image::from_icon_name(
                        Some("document-open-symbolic"),
                        IconSize::Menu,
                    )));
                    action.set_tooltip_text(Some("Abrir"));
                } else {
                    phase.set(Phase::Canceled);
                    status.set_text("Cancelada");
                    action.hide();
                }
                finalize();
            });
        }

        // Failed or canceled.
        {
            let status = status.clone();
            let action = action.clone();
            let phase = phase.clone();
            download.connect_failed(move |_dl, _err| {
                let canceled = phase.get() == Phase::Canceled;
                phase.set(if canceled { Phase::Canceled } else { Phase::Failed });
                status.set_text(if canceled {
                    "Cancelada"
                } else {
                    "Error en la descarga"
                });
                action.hide();
                finalize();
            });
        }
    }
}

// ===========================================================================
// URL privacy helpers
// ===========================================================================

/// A short tab label derived from a URL: its host without a leading "www.".
fn display_host(url: &str) -> String {
    let after = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let host = after.split(['/', '?', '#']).next().unwrap_or(after);
    let host = host.split(':').next().unwrap_or(host);
    let host = host.strip_prefix("www.").unwrap_or(host);
    if host.is_empty() {
        "Nueva pestaña".to_string()
    } else {
        host.to_string()
    }
}

fn is_local_host(host: &str) -> bool {
    let h = host.to_ascii_lowercase();
    h == "localhost"
        || h == "127.0.0.1"
        || h == "[::1]"
        || h == "::1"
        || h.ends_with(".localhost")
        || h.ends_with(".test")
}

fn is_tracking_param(key: &str) -> bool {
    key.starts_with("utm_") || TRACKING_PARAMS.contains(&key)
}

/// Returns a cleaned URL if anything changed: http→https upgrade (except for
/// local dev hosts) and removal of tracking query parameters. Idempotent.
fn clean_url(input: &str, trackers: &Rc<Cell<u32>>) -> Option<String> {
    let mut changed = false;
    let mut s = input.to_string();

    if let Some(rest) = s.strip_prefix("http://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        let host = host.split('@').last().unwrap_or(host);
        if !is_local_host(host.split(':').next().unwrap_or(host)) {
            s = format!("https://{rest}");
            changed = true;
        }
    }

    let (before_frag, frag) = match s.split_once('#') {
        Some((a, b)) => (a.to_string(), Some(b.to_string())),
        None => (s.clone(), None),
    };
    if let Some((base, query)) = before_frag.split_once('?') {
        let mut kept = Vec::new();
        let mut removed = 0u32;
        for pair in query.split('&') {
            if pair.is_empty() {
                continue;
            }
            let key = pair.split('=').next().unwrap_or("");
            if is_tracking_param(key) {
                removed += 1;
            } else {
                kept.push(pair);
            }
        }
        if removed > 0 {
            changed = true;
            trackers.set(trackers.get() + removed);
            let mut rebuilt = base.to_string();
            if !kept.is_empty() {
                rebuilt.push('?');
                rebuilt.push_str(&kept.join("&"));
            }
            if let Some(f) = frag {
                rebuilt.push('#');
                rebuilt.push_str(&f);
            }
            s = rebuilt;
        }
    }

    if changed {
        Some(s)
    } else {
        None
    }
}

fn normalize_url(input: &str) -> String {
    let t = input.trim();
    if t.is_empty() {
        return "about:blank".to_string();
    }
    let has_scheme = ["http://", "https://", "file://", "about:", "data:"]
        .iter()
        .any(|s| t.starts_with(s));
    if has_scheme {
        return t.to_string();
    }
    let looks_like_host =
        !t.contains(' ') && (t.contains('.') || t == "localhost" || t.starts_with("localhost:"));
    if looks_like_host {
        let host = t.split(['/', '?', '#']).next().unwrap_or("");
        let host = host.split(':').next().unwrap_or(host);
        let scheme = if is_local_host(host) { "http" } else { "https" };
        format!("{scheme}://{t}")
    } else {
        let q = glib::Uri::escape_string(t, None, true);
        format!("https://duckduckgo.com/?q={q}")
    }
}

// ===========================================================================
// Toolbar + popovers
// ===========================================================================

fn nav_button(icon: &str, tooltip: &str) -> Button {
    let btn = Button::new();
    btn.set_image(Some(&Image::from_icon_name(Some(icon), IconSize::Button)));
    btn.set_relief(ReliefStyle::None);
    btn.set_tooltip_text(Some(tooltip));
    btn.style_context().add_class("nav");
    btn
}

fn menu_button_icon(icon: &str, tooltip: &str) -> MenuButton {
    let btn = MenuButton::new();
    btn.set_image(Some(&Image::from_icon_name(Some(icon), IconSize::Button)));
    btn.set_relief(ReliefStyle::None);
    btn.set_tooltip_text(Some(tooltip));
    btn.style_context().add_class("nav");
    btn
}

fn menu_button_label(tooltip: &str) -> MenuButton {
    let btn = MenuButton::new();
    btn.set_relief(ReliefStyle::None);
    btn.set_tooltip_text(Some(tooltip));
    btn.style_context().add_class("nav");
    btn
}

/// A flat, left-aligned button for use inside popover menus.
fn menu_row(label: &str) -> Button {
    let btn = Button::with_label(label);
    btn.set_relief(ReliefStyle::None);
    if let Some(l) = btn.child().and_then(|c| c.downcast::<Label>().ok()) {
        l.set_xalign(0.0);
    }
    btn
}

fn build_privacy_popover(btn: &MenuButton, ui: &Ui) {
    let pop = Popover::new(Some(btn));
    let vbox = GtkBox::new(Orientation::Vertical, 8);
    vbox.style_context().add_class("popmenu");
    vbox.set_width_request(300);

    let title = Label::new(None);
    title.set_markup("🛡️ Reporte de Privacidad");
    title.set_xalign(0.0);
    title.style_context().add_class("privacy-title");
    vbox.pack_start(&title, false, false, 0);
    vbox.pack_start(&Separator::new(Orientation::Horizontal), false, false, 0);

    let add_row = |text: &str| {
        let l = Label::new(None);
        l.set_markup(text);
        l.set_xalign(0.0);
        l.set_line_wrap(true);
        vbox.pack_start(&l, false, false, 0);
    };
    add_row(
        "Prevención de Rastreo Inteligente: \
         <span foreground=\"#2a9d3a\" weight=\"bold\">Activada</span>",
    );
    add_row("Cookies de terceros: <b>Bloqueadas</b>");
    add_row("Actualización automática a HTTPS: <b>Activada</b>");

    let count = Label::new(None);
    count.set_xalign(0.0);
    count.set_line_wrap(true);
    vbox.pack_start(&count, false, false, 0);

    pop.add(&vbox);
    vbox.show_all();
    btn.set_popover(Some(&pop));

    let trackers = ui.trackers.clone();
    btn.connect_toggled(move |b| {
        if b.is_active() {
            count.set_markup(&format!(
                "Rastreadores eliminados de las URL: <b>{}</b>",
                trackers.get()
            ));
        }
    });
}

fn build_reading_popover(btn: &MenuButton, ui: &Ui) {
    let pop = Popover::new(Some(btn));
    let vbox = GtkBox::new(Orientation::Vertical, 8);
    vbox.style_context().add_class("popmenu");
    vbox.set_width_request(340);

    let title = Label::new(None);
    title.set_markup("📖 Lecturas");
    title.set_xalign(0.0);
    title.style_context().add_class("privacy-title");
    vbox.pack_start(&title, false, false, 0);

    let add_btn = menu_row("＋ Agregar esta página");
    {
        let ui = ui.clone();
        add_btn.connect_clicked(move |_| ui.add_current_to_reading());
    }
    vbox.pack_start(&add_btn, false, false, 0);
    vbox.pack_start(&Separator::new(Orientation::Horizontal), false, false, 0);

    let scroller = ScrolledWindow::builder()
        .min_content_height(220)
        .min_content_width(320)
        .build();
    let list = ListBox::new();
    scroller.add(&list);
    vbox.pack_start(&scroller, true, true, 0);

    pop.add(&vbox);
    vbox.show_all();
    btn.set_popover(Some(&pop));

    let ui = ui.clone();
    let list_ref = list.clone();
    btn.connect_toggled(move |b| {
        if !b.is_active() {
            return;
        }
        for child in list_ref.children() {
            list_ref.remove(&child);
        }
        let items = ui.reading.items.borrow().clone();
        if items.is_empty() {
            let empty = Label::new(Some("Aún no has guardado páginas."));
            empty.set_xalign(0.0);
            empty.set_margin_top(8);
            list_ref.add(&empty);
        } else {
            for (uri, label) in items {
                let row = GtkBox::new(Orientation::Horizontal, 6);
                let open = Button::with_label(&label);
                open.set_relief(ReliefStyle::None);
                open.set_hexpand(true);
                if let Some(l) = open.child().and_then(|c| c.downcast::<Label>().ok()) {
                    l.set_xalign(0.0);
                    l.set_ellipsize(gtk::pango::EllipsizeMode::End);
                    l.set_max_width_chars(34);
                }
                open.set_tooltip_text(Some(&uri));
                {
                    let ui = ui.clone();
                    let uri = uri.clone();
                    open.connect_clicked(move |_| {
                        if let Some(wv) = ui.current_webview() {
                            wv.load_uri(&uri);
                        } else {
                            ui.new_tab(Some(&uri), true, false);
                        }
                    });
                }
                let del = Button::new();
                del.set_image(Some(&Image::from_icon_name(
                    Some("user-trash-symbolic"),
                    IconSize::Menu,
                )));
                del.set_relief(ReliefStyle::None);
                del.set_tooltip_text(Some("Quitar"));
                {
                    let ui = ui.clone();
                    let uri = uri.clone();
                    let list_ref2 = list_ref.clone();
                    let row2 = row.clone();
                    del.connect_clicked(move |_| {
                        ui.reading.remove(&uri);
                        list_ref2.remove(&row2);
                    });
                }
                row.pack_start(&open, true, true, 0);
                row.pack_start(&del, false, false, 0);
                list_ref.add(&row);
            }
        }
        list_ref.show_all();
    });
}

fn build_group_popover(btn: &MenuButton, ui: &Ui) {
    let pop = Popover::new(Some(btn));
    let outer = GtkBox::new(Orientation::Vertical, 8);
    outer.style_context().add_class("popmenu");
    outer.set_width_request(280);

    let title = Label::new(None);
    title.set_markup("👥 Grupos de pestañas");
    title.set_xalign(0.0);
    title.style_context().add_class("privacy-title");
    outer.pack_start(&title, false, false, 0);

    let list = GtkBox::new(Orientation::Vertical, 2);
    outer.pack_start(&list, false, false, 0);
    outer.pack_start(&Separator::new(Orientation::Horizontal), false, false, 0);

    // New group row: entry + create button.
    let new_row = GtkBox::new(Orientation::Horizontal, 6);
    let entry = Entry::new();
    entry.set_placeholder_text(Some("Nombre del nuevo grupo"));
    entry.set_hexpand(true);
    let create = Button::with_label("Crear");
    new_row.pack_start(&entry, true, true, 0);
    new_row.pack_start(&create, false, false, 0);
    outer.pack_start(&new_row, false, false, 0);

    let do_create = {
        let ui = ui.clone();
        let entry = entry.clone();
        let btn = btn.clone();
        move || {
            let text = entry.text();
            let name = if text.trim().is_empty() {
                format!("Grupo {}", ui.groups.borrow().len() + 1)
            } else {
                text.trim().to_string()
            };
            ui.add_group(&name, &[]);
            entry.set_text("");
            btn.set_active(false);
        }
    };
    {
        let f = do_create.clone();
        create.connect_clicked(move |_| f());
    }
    {
        let f = do_create.clone();
        entry.connect_activate(move |_| f());
    }

    pop.add(&outer);
    outer.show_all();
    btn.set_popover(Some(&pop));

    // Rebuild the group list each time the popover opens.
    let ui = ui.clone();
    let list_ref = list.clone();
    let btn_ref = btn.clone();
    btn.connect_toggled(move |b| {
        if !b.is_active() {
            return;
        }
        for child in list_ref.children() {
            list_ref.remove(&child);
        }
        let groups = ui.groups.borrow().clone();
        let cur = ui.current_notebook();
        let multiple = groups.len() > 1;
        for g in groups {
            let row = GtkBox::new(Orientation::Horizontal, 6);
            let active = Some(&g.notebook) == cur.as_ref();
            let label = if active {
                format!("● {}", g.name)
            } else {
                format!("   {}", g.name)
            };
            let open = menu_row(&label);
            open.set_hexpand(true);
            {
                let ui = ui.clone();
                let nb = g.notebook.clone();
                let btn_ref = btn_ref.clone();
                open.connect_clicked(move |_| {
                    ui.switch_group(&nb);
                    btn_ref.set_active(false);
                });
            }
            row.pack_start(&open, true, true, 0);
            if multiple {
                let del = Button::new();
                del.set_image(Some(&Image::from_icon_name(
                    Some("window-close-symbolic"),
                    IconSize::Menu,
                )));
                del.set_relief(ReliefStyle::None);
                del.set_tooltip_text(Some("Cerrar grupo"));
                {
                    let ui = ui.clone();
                    let nb = g.notebook.clone();
                    let list_ref2 = list_ref.clone();
                    let row2 = row.clone();
                    del.connect_clicked(move |_| {
                        ui.delete_group(&nb);
                        list_ref2.remove(&row2);
                    });
                }
                row.pack_start(&del, false, false, 0);
            }
            list_ref.add(&row);
        }
        list_ref.show_all();
    });
}

fn build_profile_popover(btn: &MenuButton, ui: &Ui) {
    let pop = Popover::new(Some(btn));
    let outer = GtkBox::new(Orientation::Vertical, 8);
    outer.style_context().add_class("popmenu");
    outer.set_width_request(260);

    let title = Label::new(None);
    title.set_markup("👤 Perfiles");
    title.set_xalign(0.0);
    title.style_context().add_class("privacy-title");
    outer.pack_start(&title, false, false, 0);

    let hint = Label::new(Some("Cada perfil guarda cookies, historial y caché por separado."));
    hint.set_xalign(0.0);
    hint.set_line_wrap(true);
    hint.set_opacity(0.7);
    outer.pack_start(&hint, false, false, 0);

    let list = GtkBox::new(Orientation::Vertical, 2);
    outer.pack_start(&list, false, false, 0);
    outer.pack_start(&Separator::new(Orientation::Horizontal), false, false, 0);

    let new_row = GtkBox::new(Orientation::Horizontal, 6);
    let entry = Entry::new();
    entry.set_placeholder_text(Some("Nombre del nuevo perfil"));
    entry.set_hexpand(true);
    let create = Button::with_label("Crear");
    new_row.pack_start(&entry, true, true, 0);
    new_row.pack_start(&create, false, false, 0);
    outer.pack_start(&new_row, false, false, 0);

    let do_create = {
        let ui = ui.clone();
        let entry = entry.clone();
        let btn = btn.clone();
        move || {
            let text = entry.text();
            if !text.trim().is_empty() {
                ui.add_profile(text.trim());
                entry.set_text("");
            }
            btn.set_active(false);
        }
    };
    {
        let f = do_create.clone();
        create.connect_clicked(move |_| f());
    }
    {
        let f = do_create.clone();
        entry.connect_activate(move |_| f());
    }

    pop.add(&outer);
    outer.show_all();
    btn.set_popover(Some(&pop));

    let ui = ui.clone();
    let list_ref = list.clone();
    let btn_ref = btn.clone();
    btn.connect_toggled(move |b| {
        if !b.is_active() {
            return;
        }
        for child in list_ref.children() {
            list_ref.remove(&child);
        }
        let profiles = ui.profiles.borrow().clone();
        let active = ui.active_profile.get();
        for (i, p) in profiles.into_iter().enumerate() {
            let label = if i == active {
                format!("● {}", p.name)
            } else {
                format!("   {}", p.name)
            };
            let row = menu_row(&label);
            {
                let ui = ui.clone();
                let btn_ref = btn_ref.clone();
                row.connect_clicked(move |_| {
                    ui.active_profile.set(i);
                    ui.refresh_labels();
                    btn_ref.set_active(false);
                });
            }
            list_ref.add(&row);
        }
        list_ref.show_all();
    });
}

fn build_menu_popover(btn: &MenuButton, ui: &Ui) {
    let pop = Popover::new(Some(btn));
    let vbox = GtkBox::new(Orientation::Vertical, 2);
    vbox.style_context().add_class("popmenu");
    vbox.set_width_request(230);

    let private = menu_row("🕶  Nueva pestaña privada");
    {
        let ui = ui.clone();
        let btn = btn.clone();
        private.connect_clicked(move |_| {
            ui.new_tab(None, true, true);
            btn.set_active(false);
        });
    }
    vbox.pack_start(&private, false, false, 0);

    let add_reading = menu_row("📖  Agregar página a Lecturas");
    {
        let ui = ui.clone();
        let btn = btn.clone();
        add_reading.connect_clicked(move |_| {
            ui.add_current_to_reading();
            btn.set_active(false);
        });
    }
    vbox.pack_start(&add_reading, false, false, 0);

    pop.add(&vbox);
    vbox.show_all();
    btn.set_popover(Some(&pop));
}

/// The downloads popover: a destination preference (ask vs. fixed folder) on
/// top of the live list of downloads (kept in `ui.dl_list`).
fn build_downloads_popover(btn: &MenuButton, ui: &Ui) {
    let pop = Popover::new(Some(btn));
    let vbox = GtkBox::new(Orientation::Vertical, 8);
    vbox.style_context().add_class("popmenu");
    vbox.set_width_request(380);

    let title = Label::new(None);
    title.set_markup("⬇️ Descargas");
    title.set_xalign(0.0);
    title.style_context().add_class("privacy-title");
    vbox.pack_start(&title, false, false, 0);

    // Ask-every-time toggle.
    let ask = CheckButton::with_label("Preguntar dónde guardar cada archivo");
    ask.set_active(ui.dl_prefs.borrow().ask);
    {
        let ui = ui.clone();
        ask.connect_toggled(move |c| {
            let mut p = ui.dl_prefs.borrow_mut();
            p.ask = c.is_active();
            p.save();
        });
    }
    vbox.pack_start(&ask, false, false, 0);

    // Fixed-folder chooser.
    let folder_row = GtkBox::new(Orientation::Horizontal, 6);
    let folder_prefix = Label::new(Some("Carpeta:"));
    let folder_lbl = Label::new(None);
    folder_lbl.set_xalign(0.0);
    folder_lbl.set_hexpand(true);
    folder_lbl.set_ellipsize(gtk::pango::EllipsizeMode::Middle);
    let cur_dir = ui.dl_prefs.borrow().dir.to_string_lossy().into_owned();
    folder_lbl.set_text(&cur_dir);
    folder_lbl.set_tooltip_text(Some(&cur_dir));
    let folder_btn = Button::with_label("Cambiar…");
    folder_btn.set_relief(ReliefStyle::None);
    {
        let ui = ui.clone();
        let folder_lbl = folder_lbl.clone();
        folder_btn.connect_clicked(move |_| {
            let dialog = FileChooserDialog::with_buttons(
                Some("Carpeta de descargas"),
                Some(&ui.window),
                FileChooserAction::SelectFolder,
                &[
                    ("Cancelar", ResponseType::Cancel),
                    ("Elegir", ResponseType::Accept),
                ],
            );
            let _ = dialog.set_current_folder(&ui.dl_prefs.borrow().dir);
            let chosen = match dialog.run() {
                ResponseType::Accept => dialog.filename(),
                _ => None,
            };
            dialog.close();
            if let Some(p) = chosen {
                let shown = p.to_string_lossy().into_owned();
                folder_lbl.set_text(&shown);
                folder_lbl.set_tooltip_text(Some(&shown));
                let mut pr = ui.dl_prefs.borrow_mut();
                pr.dir = p;
                pr.save();
            }
        });
    }
    folder_row.pack_start(&folder_prefix, false, false, 0);
    folder_row.pack_start(&folder_lbl, true, true, 0);
    folder_row.pack_start(&folder_btn, false, false, 0);
    vbox.pack_start(&folder_row, false, false, 0);

    vbox.pack_start(&Separator::new(Orientation::Horizontal), false, false, 0);

    // The live list of downloads lives on the Ui so download signals can append
    // to it; here we just place it (and its empty-state label) in the popover.
    vbox.pack_start(&ui.dl_empty, false, false, 0);
    let scroller = ScrolledWindow::builder()
        .min_content_height(240)
        .min_content_width(360)
        .build();
    scroller.add(&ui.dl_list);
    vbox.pack_start(&scroller, true, true, 0);

    pop.add(&vbox);
    vbox.show_all();
    btn.set_popover(Some(&pop));
}

// ===========================================================================
// Application bootstrap
// ===========================================================================

fn build_ui(app: &Application) {
    let window = ApplicationWindow::new(app);
    window.set_title("Safari");
    window.set_default_size(1200, 800);

    let groups_path = data_dir().join("groups.tsv");
    let profiles_path = data_dir().join("profiles.tsv");

    // Load (or default) the profile list and build a context for each.
    let mut profile_names: Vec<String> = fs::read_to_string(&profiles_path)
        .map(|t| {
            t.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default();
    if profile_names.is_empty() {
        profile_names = vec!["Personal".to_string(), "Trabajo".to_string()];
    }
    let profiles: Vec<Profile> = profile_names
        .iter()
        .map(|n| Profile {
            name: n.clone(),
            ctx: make_profile_ctx(n),
        })
        .collect();

    let private_ctx = WebContext::new_ephemeral();
    harden(&private_ctx);

    // --- Toolbar widgets ---------------------------------------------------
    let back_btn = nav_button("go-previous-symbolic", "Atrás");
    let forward_btn = nav_button("go-next-symbolic", "Adelante");
    let reload_btn = nav_button("view-refresh-symbolic", "Recargar");
    let new_tab_btn = nav_button("tab-new-symbolic", "Nueva pestaña (Ctrl+T)");
    let group_btn = menu_button_label("Grupos de pestañas");
    let profile_btn = menu_button_label("Perfiles");
    let privacy_btn = menu_button_icon("security-high-symbolic", "Reporte de Privacidad");
    let reading_btn = menu_button_icon("user-bookmarks-symbolic", "Lecturas");
    let dl_btn = menu_button_icon("folder-download-symbolic", "Descargas");
    let menu_btn = menu_button_icon("open-menu-symbolic", "Menú");
    back_btn.set_sensitive(false);
    forward_btn.set_sensitive(false);

    // Downloads: preferences + the (initially empty) live list.
    let dl_prefs = Rc::new(RefCell::new(DownloadPrefs::load()));
    let dl_list = ListBox::new();
    let dl_empty = Label::new(Some("No hay descargas todavía."));
    dl_empty.set_xalign(0.0);
    dl_empty.set_margin_top(6);
    dl_empty.set_margin_bottom(6);

    let url_entry = Entry::new();
    url_entry.set_placeholder_text(Some("Buscar o escribir una dirección"));
    url_entry.set_width_chars(50);
    url_entry.set_icon_from_icon_name(EntryIconPosition::Primary, Some("system-search-symbolic"));
    url_entry.style_context().add_class("address");

    let stack = Stack::new();

    // --- Header bar --------------------------------------------------------
    let header = HeaderBar::new();
    header.set_show_close_button(true);

    let nav_group = GtkBox::new(Orientation::Horizontal, 0);
    nav_group.style_context().add_class("linked");
    nav_group.add(&back_btn);
    nav_group.add(&forward_btn);

    header.pack_start(&nav_group);
    header.pack_start(&reload_btn);
    header.pack_start(&group_btn);
    header.pack_start(&profile_btn);
    header.set_custom_title(Some(&url_entry));
    header.pack_end(&menu_btn);
    header.pack_end(&new_tab_btn);
    header.pack_end(&reading_btn);
    header.pack_end(&privacy_btn);
    header.pack_end(&dl_btn);

    window.set_titlebar(Some(&header));
    window.add(&stack);

    let ui = Ui {
        window: window.clone(),
        stack: stack.clone(),
        url_entry: url_entry.clone(),
        back_btn: back_btn.clone(),
        forward_btn: forward_btn.clone(),
        group_btn: group_btn.clone(),
        profile_btn: profile_btn.clone(),
        groups: Rc::new(RefCell::new(Vec::new())),
        group_seq: Rc::new(Cell::new(0)),
        profiles: Rc::new(RefCell::new(profiles)),
        active_profile: Rc::new(Cell::new(0)),
        private_ctx,
        trackers: Rc::new(Cell::new(0)),
        reading: ReadingList::load(),
        groups_path,
        profiles_path,
        dl_prefs,
        dl_btn: dl_btn.clone(),
        dl_list: dl_list.clone(),
        dl_empty: dl_empty.clone(),
        dl_active: Rc::new(Cell::new(0)),
    };

    build_privacy_popover(&privacy_btn, &ui);
    build_reading_popover(&reading_btn, &ui);
    build_group_popover(&group_btn, &ui);
    build_profile_popover(&profile_btn, &ui);
    build_downloads_popover(&dl_btn, &ui);
    build_menu_popover(&menu_btn, &ui);

    // Route every context's downloads (all profiles + private) to the manager.
    for p in ui.profiles.borrow().iter() {
        ui.attach_downloads(&p.ctx);
    }
    ui.attach_downloads(&ui.private_ctx);

    // --- Toolbar wiring ----------------------------------------------------
    {
        let ui = ui.clone();
        url_entry.connect_activate(move |entry| {
            let url = normalize_url(&entry.text());
            match ui.current_webview() {
                Some(wv) => wv.load_uri(&url),
                None => ui.new_tab(Some(&url), true, false),
            }
        });
    }
    {
        let ui = ui.clone();
        back_btn.connect_clicked(move |_| {
            if let Some(wv) = ui.current_webview() {
                wv.go_back();
            }
        });
    }
    {
        let ui = ui.clone();
        forward_btn.connect_clicked(move |_| {
            if let Some(wv) = ui.current_webview() {
                wv.go_forward();
            }
        });
    }
    {
        let ui = ui.clone();
        reload_btn.connect_clicked(move |_| {
            if let Some(wv) = ui.current_webview() {
                wv.reload();
            }
        });
    }
    {
        let ui = ui.clone();
        new_tab_btn.connect_clicked(move |_| ui.new_tab(None, true, false));
    }

    // Switching the visible group updates the chrome + labels.
    {
        let ui = ui.clone();
        stack.connect_visible_child_notify(move |_| {
            if let Some(wv) = ui.current_webview() {
                ui.sync_chrome(&wv);
            }
            ui.refresh_labels();
        });
    }

    // --- Keyboard shortcuts ------------------------------------------------
    {
        let ui = ui.clone();
        window.connect_key_press_event(move |_w, ev| {
            let ctrl = ev.state().contains(gdk::ModifierType::CONTROL_MASK);
            let shift = ev.state().contains(gdk::ModifierType::SHIFT_MASK);
            if ctrl {
                match ev.keyval() {
                    gdk::keys::constants::n | gdk::keys::constants::N if shift => {
                        ui.new_tab(None, true, true);
                        return glib::Propagation::Stop;
                    }
                    gdk::keys::constants::t => {
                        ui.new_tab(None, true, false);
                        return glib::Propagation::Stop;
                    }
                    gdk::keys::constants::w => {
                        if let Some(nb) = ui.current_notebook() {
                            if let Some(idx) = nb.current_page() {
                                nb.remove_page(Some(idx));
                                if nb.n_pages() == 0 {
                                    ui.new_tab_in(&nb, None, true, false);
                                }
                                ui.save_groups();
                            }
                        }
                        return glib::Propagation::Stop;
                    }
                    gdk::keys::constants::l => {
                        ui.url_entry.grab_focus();
                        return glib::Propagation::Stop;
                    }
                    gdk::keys::constants::r => {
                        if let Some(wv) = ui.current_webview() {
                            wv.reload();
                        }
                        return glib::Propagation::Stop;
                    }
                    gdk::keys::constants::d => {
                        ui.add_current_to_reading();
                        return glib::Propagation::Stop;
                    }
                    _ => {}
                }
            }
            glib::Propagation::Proceed
        });
    }

    // --- Restore the saved session (groups + tabs) -------------------------
    let saved: Vec<(String, Vec<String>)> = fs::read_to_string(&ui.groups_path)
        .map(|t| {
            t.lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| {
                    let mut parts = l.split('\t');
                    let name = parts.next().unwrap_or("Pestañas").to_string();
                    let urls = parts.map(String::from).collect();
                    (name, urls)
                })
                .collect()
        })
        .unwrap_or_default();
    if saved.is_empty() {
        ui.add_group("Pestañas", &[]);
    } else {
        for (name, urls) in saved {
            ui.add_group(&name, &urls);
        }
        if let Some(first) = ui.groups.borrow().first().map(|g| g.notebook.clone()) {
            ui.stack.set_visible_child(&first);
        }
    }
    ui.refresh_labels();
    window.show_all();
}

fn load_css() {
    let provider = CssProvider::new();
    let _ = provider.load_from_data(CSS.as_bytes());
    if let Some(screen) = gdk::Screen::default() {
        StyleContext::add_provider_for_screen(
            &screen,
            &provider,
            gtk::STYLE_PROVIDER_PRIORITY_APPLICATION,
        );
    }
}

fn main() -> glib::ExitCode {
    // The app is single-instance by default (re-launching raises the existing
    // window). Set SAFARI_APP_ID to a different id to run a separate instance.
    let app_id = std::env::var("SAFARI_APP_ID").unwrap_or_else(|_| APP_ID.to_string());
    let app = Application::builder().application_id(app_id).build();
    app.connect_startup(|_| load_css());
    app.connect_activate(build_ui);
    app.run()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counter() -> Rc<Cell<u32>> {
        Rc::new(Cell::new(0))
    }

    #[test]
    fn strips_tracking_params() {
        let c = counter();
        assert_eq!(
            clean_url("https://example.com/a?id=5&utm_source=x&fbclid=abc&q=hi", &c),
            Some("https://example.com/a?id=5&q=hi".to_string())
        );
        assert_eq!(c.get(), 2);
    }

    #[test]
    fn drops_query_when_only_trackers() {
        let c = counter();
        assert_eq!(
            clean_url("https://example.com/p?gclid=1&utm_medium=cpc", &c),
            Some("https://example.com/p".to_string())
        );
    }

    #[test]
    fn keeps_fragment() {
        let c = counter();
        assert_eq!(
            clean_url("https://example.com/p?utm_source=x&a=1#frag", &c),
            Some("https://example.com/p?a=1#frag".to_string())
        );
    }

    #[test]
    fn upgrades_http_to_https() {
        let c = counter();
        assert_eq!(
            clean_url("http://example.com/x", &c),
            Some("https://example.com/x".to_string())
        );
    }

    #[test]
    fn never_upgrades_local_dev() {
        let c = counter();
        assert_eq!(clean_url("http://localhost:3000/app", &c), None);
        assert_eq!(clean_url("http://127.0.0.1:8080/", &c), None);
        assert_eq!(clean_url("http://api.test/health", &c), None);
    }

    #[test]
    fn clean_url_is_idempotent() {
        let c = counter();
        assert_eq!(clean_url("https://example.com/p?a=1&b=2", &c), None);
    }

    #[test]
    fn normalize_distinguishes_search_from_url() {
        assert_eq!(normalize_url("example.com"), "https://example.com");
        assert_eq!(normalize_url("localhost:3000"), "http://localhost:3000");
        assert!(normalize_url("how to center a div").starts_with("https://duckduckgo.com/?q="));
        assert_eq!(normalize_url("https://a.b/c"), "https://a.b/c");
    }

    #[test]
    fn sanitize_id_is_filesystem_safe() {
        assert_eq!(sanitize_id("Trabajo"), "trabajo");
        assert_eq!(sanitize_id("Mi Perfil #2"), "mi_perfil__2");
        assert_eq!(sanitize_id(""), "perfil");
    }
}
