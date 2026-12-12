//! Siesta GUI: sidebar (Files | DB), tabs of open files, a plain-text SQL editor (no run buttons or
//! statuses in its lines), connection picker in the top-right corner, result panel on the right.
//!
//! Running statements lives in `runner`, the result panel and table in `results`, the value
//! dialog in `value_popup`, pure formatting in `format`; everything else of the shell is here.

mod columns;
mod complete;
mod conn_form;
mod history_page;
mod connections_page;
mod csv_import;
mod dbtab;
mod doc;
mod edit;
mod export;
mod format;
mod highlight;
mod keymap;
mod lang;
mod palette;
mod related;
mod plan_view;
mod results;
mod runner;
mod schema_cache;
mod settings_page;
mod sidebar;
mod themes;
mod value_popup;

use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
};

use db_conn::Connections;
use doc::Doc;
use gpui::{prelude::FluentBuilder as _, *};
use gpui_component::{
    ActiveTheme as _, Icon, IconName, Root, Sizable as _, Theme, ThemeMode, WindowExt as _, h_flex, h_resizable, v_resizable,
    button::{Button, ButtonVariants as _},
    input::{Editor, EditorState, InputEvent, InputState, Position, RopeExt as _},
    menu::{DropdownMenu as _, PopupMenu, PopupMenuItem},
    resizable_panel,
};
use siesta_workspace::{OpenFile, WorkspaceState};

actions!(
    siesta,
    [
        RunStatement, RunAll, RepeatLast, CancelRun, CommitTransaction, RollbackTransaction, SaveFile, CloseTab, ToggleSidebar, NextTab, OpenSettings, OpenConnections, Import, Quit,
        PickConnection, ToggleResult, ToggleSplit, GoToFile, GoToStatement, GoToWorkspaceStatement, CommandPalette, PrevStatement,
        NextStatement, FocusEditor, ToggleFilters, ShowColumns, RefreshSchema, ToggleHistory, RenameFile, FormatFile, About,
        // In the result table ("ResultTable" context), the Record tab ("ResultRecord") and the value dialog ("ValuePopup").
        CopyCells, OpenCell, OpenRow, RelatedRows, NextPage, PrevPage, RecordPrev, RecordNext, PopupPrev, PopupNext
    ]
);

/// Shown in an empty workspace (not written until saved): it names the first existing connection,
/// and without any connection it has no `@connection` line.
fn sample(conns: &Connections) -> String {
    match conns.names().first() {
        Some(name) => format!("-- @connection {name}\nSELECT 1;\n"),
        None => "SELECT 1;\n".into(),
    }
}
#[cfg(target_os = "macos")]
const RUN_KEY: &str = "Cmd+Enter";
#[cfg(not(target_os = "macos"))]
const RUN_KEY: &str = "Ctrl+Enter";

/// A notification that is safe while the window is still being built (no `Root` yet: an
/// immediate one panics), so startup paths use this.
/// "Connections renamed to the new name rules: My DB → my-db, …".
fn connections_renamed_note(renames: &[(String, String)]) -> String {
    let list: Vec<String> = renames.iter().map(|(o, n)| format!("{o} → {n}")).collect();
    format!("Connections renamed to the new name rules: {}", list.join(", "))
}

fn notify_later(window: &mut Window, cx: &mut App, msg: impl Into<SharedString>) {
    let msg = msg.into();
    window.defer(cx, move |window, cx| window.push_notification(msg, cx));
}

/// The user's `keymap.json`, next to the global `settings.json`.
fn keymap_path(s: &siesta_settings::Loaded) -> Option<PathBuf> {
    Some(s.global_path.as_ref()?.parent()?.join("keymap.json"))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum SideTab {
    Files,
    Db,
}

/// Files and their mtimes, to notice changes on disk.
type Stamp = Vec<(PathBuf, Option<std::time::SystemTime>)>;

pub(crate) struct Siesta {
    /// The connections of the config dir, shared by every open file.
    conns: Arc<Connections>,
    /// Where `state.json`, history and the schema cache live (`~/.siesta`); `None` = nothing is saved.
    base: Option<PathBuf>,
    docs: Vec<Doc>,
    current: Option<usize>,
    /// Folders and `.sql` files of the central folder (`<config dir>/collections`), as in Respite.
    central: Vec<PathBuf>,
    /// The query files of `central` (no folders).
    files: Vec<PathBuf>,
    /// Connections expanded in the sidebar's CONNECTIONS (their databases shown).
    conn_expanded: HashSet<String>,
    /// Files being dragged in from Finder; taken on mouse up (see `file_drop`).
    dragged: Option<Vec<PathBuf>>,
    side_tab: SideTab,
    /// Expanded files in the sidebar.
    expanded: HashSet<PathBuf>,
    /// Statements and connection of files that are not open, read once.
    outlines: HashMap<PathBuf, sidebar::Cached>,
    rows: Vec<sidebar::Row>,
    sidebar_filter: Entity<InputState>,
    /// Schemas per connection name, in memory and in `~/.siesta/cache`; shared with the editors' completion.
    schemas: schema_cache::Shared,
    /// DB tab: the tree's rows, the filter, and the toggled nodes (see `dbtab::rows`).
    db_rows: Vec<dbtab::DbRow>,
    db_filter: Entity<InputState>,
    db_toggled: HashSet<String>,
    /// Folders are open by default; this holds the collapsed ones.
    collapsed_dirs: HashSet<PathBuf>,
    sidebar: bool,
    /// Cmd+J hides the result panel.
    result_open: bool,
    /// The databases each connection's server offers (`schema_cache::key` of the connection as
    /// saved), read in the background when a picker opens; kept until "Refresh".
    db_lists: HashMap<String, runner::DbList>,
    /// The database picker's menu while it exists (rebuilt when a list arrives with it open).
    db_menu: Rc<RefCell<Option<WeakEntity<PopupMenu>>>>,
    /// The connection files at the last check; a change reloads connections.
    conns_seen: Option<Stamp>,
    /// A dirty tab whose close was requested once; the next close discards it.
    close_armed: Option<PathBuf>,
    /// Re-renders the open search dialog (Cmd+P …) as its query changes.
    picker_sub: Option<Subscription>,
    /// Tabs, most recently used first (Ctrl+Tab).
    mru: Vec<PathBuf>,
    /// Ctrl+Tab held down: the MRU order when it started and how far it has gone.
    tab_cycle: Option<(Vec<PathBuf>, usize)>,
    /// Sessions per (file, connection, database), opened by the first run and closed with the file.
    slots: HashMap<runner::SlotKey, runner::Slot>,
    /// Results per (file, statement text).
    store: results::Store,
    /// The result panel's table, filter fields and pin.
    ui: results::Ui,
    /// The "Running…" clock is ticking.
    ticking: bool,
    /// Where the last export went: the next save dialog starts there.
    export_dir: Option<PathBuf>,
    /// The last value typed for a parameter of a file; this run of the app only, secrets never.
    param_values: std::collections::HashMap<(PathBuf, String), String>,
    /// Enter in a field of the open parameters dialog.
    param_subs: Vec<Subscription>,
    settings: siesta_settings::Loaded,
    settings_window: Option<WindowHandle<Root>>,
    connections_window: Option<WindowHandle<Root>>,
    /// `~/.config/siesta`: `collections/` (the central folder of `.sql` files) and
    /// `connections/<name>.json`; `None` = no home (nothing listed, no connections).
    config_dir: Option<PathBuf>,
    /// The open New / Edit connection form. Weak: the dialog owns it, so closing the dialog any way
    /// (Esc, ×, Close) drops the form and with it a running Test.
    conn_form: Option<WeakEntity<conn_form::ConnForm>>,
    /// History page (Cmd+Y) in place of the editor.
    show_history: bool,
    /// `history/` and `history/running/` mtimes at the last reload (`poll_history`).
    history_stamp: [Option<std::time::SystemTime>; 2],
    /// This project's history, newest first; read when the page opens and after runs.
    history: Vec<db_exec::history::Entry>,
    /// Indices into `history` matching the filter (the list's rows).
    history_rows: Vec<usize>,
    history_filter: Entity<InputState>,
    history_scroll: UniformListScrollHandle,
    /// Holds focus when nothing else does (no tabs), so shortcuts still reach the "Siesta" context.
    focus: FocusHandle,
    /// Theme's own monospace font, used when `font_family` is empty.
    default_mono: SharedString,
    _subs: Vec<Subscription>,
}

/// `path` or `path:line` (1-based). A real file named `a:3` wins over the suffix.
/// Fills the database picker's menu; re-run on the open menu when the list changes.
pub(crate) type DbMenuBuild = Rc<dyn Fn(PopupMenu, &mut Window, &mut Context<PopupMenu>) -> PopupMenu>;

/// One row of the database picker below "Default (...)".
#[derive(Debug, PartialEq)]
enum DbRow {
    Loading,
    Error(String),
    Database(String),
    Retry,
    Refresh,
}

fn db_rows(list: Option<&runner::DbList>) -> Vec<DbRow> {
    match list {
        None | Some(runner::DbList::Loading) => vec![DbRow::Loading, DbRow::Refresh],
        Some(runner::DbList::Failed(e)) => vec![DbRow::Error(db_error_text(e)), DbRow::Retry],
        Some(runner::DbList::Ready(names)) => names.iter().cloned().map(DbRow::Database).chain([DbRow::Refresh]).collect(),
    }
}

/// "Can't list databases: <first line>", whole (the connection form clips it by width).
pub(crate) fn db_error_line(e: &str) -> String {
    format!("Can't list databases: {}", e.lines().next().unwrap_or("").trim())
}

/// "Can't list databases: <first line, at most 80 chars>".
pub(crate) fn db_error_text(e: &str) -> String {
    let line = e.lines().next().unwrap_or("").trim();
    let short = if line.chars().count() > 80 { format!("{}…", line.chars().take(80).collect::<String>()) } else { line.to_string() };
    format!("Can't list databases: {short}")
}

fn parse_target(arg: &str) -> (PathBuf, Option<u32>) {
    if let Some((p, l)) = arg.rsplit_once(':')
        && let Ok(n) = l.parse::<u32>()
        && !Path::new(arg).exists()
    {
        return (p.into(), Some(n));
    }
    (arg.into(), None)
}

impl Siesta {
    /// `open`: a file (and 1-based line) that is brought to the front after the saved tabs.
    fn new(
        open: Option<(PathBuf, Option<u32>)>,
        base: Option<PathBuf>,
        settings: siesta_settings::Loaded,
        config_dir: Option<PathBuf>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        for e in &settings.errors {
            notify_later(window, cx, format!("Settings: {e}"));
        }
        let sidebar_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Search statements"));
        let db_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Search tables and columns"));
        let history_filter = cx.new(|cx| InputState::new(window, cx).placeholder("Filter: SQL, connection, file, error"));
        // The close button: with unsaved files, ask (as Quit does) instead of closing.
        let view = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            view.update(cx, |this, cx| {
                // Unsaved files and open transactions both need an answer first.
                let busy = this.docs.iter().any(|d| d.dirty) || !this.paths_in_tx().is_empty();
                if busy {
                    this.confirm_quit(window, cx);
                }
                !busy
            })
            .unwrap_or(true)
        });
        let _subs = vec![
            cx.subscribe_in(&sidebar_filter, window, |_, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&db_filter, window, |_, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&history_filter, window, |this, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.history_scroll.scroll_to_item(0, ScrollStrategy::Top);
                    cx.notify();
                }
            }),
            // Remember the open files and cursors for the next launch of this workspace.
            cx.on_app_quit(|this, cx| {
                this.remember(cx);
                async {}
            }),
            cx.observe_window_appearance(window, |this, window, cx| {
                if this.settings.settings.appearance == siesta_settings::Appearance::System {
                    Theme::sync_system_appearance(Some(window), cx);
                    // Switching mode reloads the highlight theme; re-apply the option.
                    themes::current_line(this.settings.settings.editor.highlight_current_line, cx);
                }
            }),
        ];
        // Connections named by the old rules are renamed before anything reads them; no file is open yet.
        if let (Some(config), Some(keys)) = (config_dir.as_deref(), siesta_settings::data_dir()) {
            let (renames, warnings) = db_conn::migrate_names(config, &keys);
            for w in &warnings {
                notify_later(window, cx, format!("Connections: {w}"));
            }
            if !renames.is_empty() {
                let (_, errors) = siesta_workspace::rewrite_connection_refs(&siesta_settings::collections_dir_in(config), &renames);
                for e in &errors {
                    notify_later(window, cx, format!("Connections: {e}"));
                }
                notify_later(window, cx, connections_renamed_note(&renames));
            }
        }
        let conns = Arc::new(config_dir.as_deref().map(Connections::load).unwrap_or_default());
        let mut this = Self {
            conns,
            base,
            docs: vec![],
            current: None,
            central: vec![],
            files: vec![],
            conn_expanded: HashSet::new(),
            dragged: None,
            side_tab: SideTab::Files,
            expanded: HashSet::new(),
            outlines: HashMap::new(),
            rows: vec![],
            sidebar_filter,
            schemas: Default::default(),
            db_rows: vec![],
            db_filter,
            db_toggled: HashSet::new(),
            collapsed_dirs: HashSet::new(),
            sidebar: true,
            result_open: true,
            db_lists: HashMap::new(),
            db_menu: Default::default(),
            conns_seen: None,
            close_armed: None,
            picker_sub: None,
            mru: vec![],
            tab_cycle: None,
            slots: HashMap::new(),
            store: results::Store::default(),
            ui: results::Ui::new(cx.entity().downgrade(), window, cx),
            ticking: false,
            export_dir: None,
            param_values: Default::default(),
            param_subs: vec![],
            settings,
            settings_window: None,
            connections_window: None,
            config_dir,
            conn_form: None,
            show_history: false,
            history_stamp: [None; 2],
            history: vec![],
            history_rows: vec![],
            history_filter,
            history_scroll: UniformListScrollHandle::new(),
            focus: cx.focus_handle(),
            default_mono: cx.theme().mono_font_family.clone(),
            _subs,
        };
        this.report_connections(&this.conns, window, cx);
        this.load_workspace(open, window, cx);
        this.apply_settings(window, cx);
        this
    }

    /// List the files and bring back the saved tabs; `open` (a launch argument) ends up in front.
    /// Without any file, a sample is offered in the central folder (and written only on save).
    fn load_workspace(&mut self, open: Option<(PathBuf, Option<u32>)>, window: &mut Window, cx: &mut Context<Self>) {
        self.expanded = HashSet::new();
        self.rescan();
        let state = self.base.as_deref().map(siesta_workspace::load_state).unwrap_or_default();
        // Before the tabs: opening one saves the state.
        self.store.layouts = crate::columns::Layouts::load(state.columns);
        for f in state.open.iter().filter(|f| f.path.is_file()) {
            if let Some(ix) = self.open(f.path.clone(), None, window, cx) {
                self.docs[ix].editor.update(cx, |s, cx| s.set_cursor_position(Position::new(f.line, f.column), window, cx));
            }
        }
        if let Some(path) = state.current.filter(|p| self.docs.iter().any(|d| *d.path == *p)) {
            self.open(path, None, window, cx);
        }
        match open {
            Some((path, line)) => {
                // Every file lives in the central folder: one from elsewhere is copied in (as Import).
                let folder = self.folder();
                let path = if path.starts_with(&folder) { Some(path) } else { self.import_paths(vec![path], &folder, window, cx).pop() };
                if let Some(path) = path {
                    self.open(path.clone(), None, window, cx);
                    if let Some(line) = line {
                        self.go_to(path, line as usize, false, window, cx);
                    }
                }
            }
            None if self.docs.is_empty() => {
                let first = self.files.iter().find(|f| siesta_workspace::is_sql(f)).cloned();
                match first {
                    Some(path) => self.open(path, None, window, cx),
                    None => self.open(self.folder().join("untitled.sql"), Some(sample(&self.conns)), window, cx),
                };
            }
            None => {}
        }
    }

    /// Re-read the central folder.
    pub(crate) fn rescan(&mut self) {
        self.central = if self.config_dir.is_some() { siesta_workspace::scan(&self.folder()) } else { vec![] };
        self.files = self.central.iter().filter(|p| siesta_workspace::is_sql(p)).cloned().collect();
    }

    /// The central folder `<config dir>/collections` (as in Respite): where new files go, and what
    /// relative paths count from. Settings, keymap and `connections/` sit next to it.
    pub(crate) fn folder(&self) -> PathBuf {
        self.config_dir.as_ref().map(|c| siesta_settings::collections_dir_in(c)).unwrap_or_default()
    }

    /// Open files changed on disk: an unedited tab takes the new text (as an undoable edit), an
    /// edited one keeps the user's text, says so, and makes the next save ask first. A changed
    /// connection file reloads connections.
    fn check_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for ix in 0..self.docs.len() {
            let d = &mut self.docs[ix];
            let now = doc::mtime(&d.path);
            if now.is_none() || now == d.mtime {
                continue;
            }
            d.mtime = now;
            let Ok(disk) = std::fs::read_to_string(&*d.path) else { continue };
            let editing = d.editor.read(cx).value().to_string();
            if disk == editing {
                // The disk caught up with the tab (saved elsewhere, or the same text written).
                (d.saved, d.dirty, d.conflict) = (doc::text_hash(&disk), false, false);
                continue;
            }
            if d.dirty {
                if !d.conflict {
                    d.conflict = true;
                    window.push_notification(format!("{} changed on disk; your unsaved edits are kept. Saving asks whether to overwrite it.", d.name()), cx);
                }
                continue;
            }
            self.load_from_disk(ix, disk, window, cx);
        }
        let conns = self.conns_stamp();
        if self.conns_seen.as_ref().is_some_and(|seen| *seen != conns) {
            self.reload_connections(window, cx);
        }
        self.conns_seen = Some(conns);
    }

    /// The connection files of the config dir with their mtimes; a change reloads connections.
    fn conns_stamp(&self) -> Stamp {
        let Some(dir) = &self.config_dir else { return vec![] };
        db_conn::names(dir).into_iter().map(|n| dir.join("connections").join(format!("{n}.json"))).map(|p| (p.clone(), doc::mtime(&p))).collect()
    }

    /// Surface what `Connections::load` found wrong, the way Respite does for env files.
    fn report_connections(&self, c: &Connections, window: &mut Window, cx: &mut App) {
        for w in &c.warnings {
            notify_later(window, cx, format!("Connections: {w}"));
        }
        for (name, e) in &c.errors {
            notify_later(window, cx, format!("Connection '{name}' skipped: {e}"));
        }
    }

    fn reload_connections(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.migrate_connection_names(window, cx);
        let c = Arc::new(self.config_dir.as_deref().map(Connections::load).unwrap_or_default());
        self.report_connections(&c, window, cx);
        self.conns = c.clone();
        for d in &mut self.docs {
            d.conns = c.clone();
            d.reparse(cx);
        }
        cx.notify();
    }

    /// Re-read the settings files when they change on disk (edited by hand, another window).
    // ponytail: polls mtimes every second (with the open files), as Respite does; `notify` if this ever shows up in a profile.
    fn start_watch(&self, window: &mut Window, cx: &mut Context<Self>) {
        let stamp = |l: &siesta_settings::Loaded| {
            [&l.global_path, &keymap_path(l)].map(|p| p.as_ref().and_then(|p| std::fs::metadata(p).and_then(|m| m.modified()).ok()))
        };
        let mut last = stamp(&self.settings);
        cx.spawn_in(window, async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
                let alive = this.update_in(cx, |this, window, cx| {
                    let now = stamp(&this.settings);
                    this.check_files(window, cx);
                    this.poll_history(cx);
                    if now == last {
                        return;
                    }
                    last = now;
                    let fresh = siesta_settings::Loaded::load_from(this.settings.global_path.clone());
                    // A half-written or broken file keeps the current settings.
                    if !fresh.errors.is_empty() {
                        for e in &fresh.errors {
                            window.push_notification(format!("Settings: {e}"), cx);
                        }
                        return;
                    }
                    this.settings = fresh;
                    this.apply_settings(window, cx);
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Write one setting to the global file and apply everything live.
    fn set(&mut self, key: &str, value: serde_json::Value, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(e) = self.settings.set(key, value) {
            window.push_notification(format!("Settings not saved: {e}"), cx);
        }
        self.apply_settings(window, cx);
        cx.notify();
    }

    fn apply_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use siesta_settings::Appearance as A;
        let s = self.settings.settings.clone();
        themes::select(&s.theme, cx);
        match s.appearance {
            A::System => Theme::sync_system_appearance(Some(window), cx),
            A::Light => Theme::change(ThemeMode::Light, Some(window), cx),
            A::Dark => Theme::change(ThemeMode::Dark, Some(window), cx),
        }
        themes::current_line(s.editor.highlight_current_line, cx);
        let t = Theme::global_mut(cx);
        t.font_size = px(s.ui_font_size);
        t.mono_font_size = px(s.font_size);
        t.mono_font_family = if s.font_family.is_empty() { self.default_mono.clone() } else { s.font_family.clone().into() };
        for d in &self.docs {
            d.editor.update(cx, |e, cx| {
                e.set_line_number(s.editor.line_numbers, window, cx);
                e.set_soft_wrap(s.editor.soft_wrap, window, cx);
            });
        }
        for e in keymap::apply(s.keymap, keymap_path(&self.settings).as_deref(), cx) {
            notify_later(window, cx, e);
        }
        set_menus(cx); // the menus show the current shortcuts
        cx.refresh_windows();
    }

    /// Switch to `path`'s tab, opening it first if needed (`text` overrides the file content).
    fn open(&mut self, path: PathBuf, text: Option<String>, window: &mut Window, cx: &mut Context<Self>) -> Option<usize> {
        // Opening a file (sidebar, Cmd+P, history …) shows it, so leave the History page.
        self.show_history = false;
        let ix = match self.docs.iter().position(|d| *d.path == path) {
            Some(ix) => ix,
            None => {
                let text = match text.map(Ok).unwrap_or_else(|| std::fs::read_to_string(&path)) {
                    Ok(t) => t,
                    Err(e) => {
                        notify_later(window, cx, format!("{}: {e}", path.display()));
                        return None;
                    }
                };
                let st = &self.settings.settings;
                let (line_numbers, soft_wrap) = (st.editor.line_numbers, st.editor.soft_wrap);
                let sql = siesta_workspace::is_sql(&path);
                let es = siesta_workspace::is_es(&path);
                let mongo = siesta_workspace::is_mongo(&path);
                let hl_dialect = Rc::new(std::cell::Cell::new(siesta_workspace::file_dialect(&path)));
                let editor = cx.new(|cx| {
                    let mut s = EditorState::new(window, cx);
                    if sql {
                        s = s.language(if es { "json" } else if mongo { "javascript" } else { "sql" });
                    }
                    s = s.searchable(true).line_number(line_numbers).soft_wrap(soft_wrap).default_value(text);
                    if es {
                        s.set_highlighter_factory(Rc::new(|_: &str| Some(Box::new(highlight::EsHighlighter::default()) as _)), cx);
                        s.set_gutter_decorations_width(px(3.), cx);
                    } else if mongo {
                        s.set_highlighter_factory(Rc::new(|_: &str| Some(Box::new(highlight::SqlHighlighter::new("javascript", "//")) as _)), cx);
                        s.set_gutter_decorations_width(px(3.), cx);
                    } else if sql {
                        let d = hl_dialect.clone();
                        s.set_highlighter_factory(Rc::new(move |_: &str| Some(Box::new(highlight::SqlHighlighter::sql(d.clone())) as _)), cx);
                        s.set_gutter_decorations_width(px(3.), cx);
                    }
                    s
                });
                let subs = vec![
                    cx.subscribe_in(&editor, window, |this, editor, ev: &InputEvent, window, cx| {
                        let Some(ix) = this.docs.iter().position(|d| d.editor == *editor) else { return };
                        if !matches!(ev, InputEvent::Change) {
                            return;
                        }
                        let d = &mut this.docs[ix];
                        let before = (d.connection().map(str::to_string), d.database().map(str::to_string));
                        d.refresh_dirty(cx);
                        d.reparse(cx);
                        // Another `-- @connection` / `-- @database` (typed or written by a picker):
                        // the schema of that one loads.
                        if (d.connection(), d.database()) != (before.0.as_deref(), before.1.as_deref()) {
                            let path = (*d.path).clone();
                            this.autoload_schema(&path, window, cx);
                        }
                        if let Some(key) = this.docs[ix].schema_key() {
                            this.load_cached_schema(&key);
                        }
                    }),
                    // Cursor moves and scrolling only notify; re-render overlays and the active statement.
                    cx.observe(&editor, |this, editor, cx| {
                        if let Some(d) = this.docs.iter_mut().find(|d| d.editor == editor) {
                            d.sync_active(cx);
                        }
                        cx.notify();
                    }),
                ];
                self.docs.push(Doc::new(path.clone(), editor, hl_dialect, self.conns.clone(), self.schemas.clone(), subs, cx));
                let ix = self.docs.len() - 1;
                if let Some(key) = self.docs[ix].schema_key() {
                    self.load_cached_schema(&key);
                }
                // The file's `-- @connection` loads the schema like a fresh pick.
                self.autoload_schema(&path, window, cx);
                ix
            }
        };
        self.current = Some(ix);
        self.touch_mru();
        self.expanded.insert(path);
        // Now, not only on quit: closing the window or killing the process skips the quit hook.
        self.remember(cx);
        self.docs[ix].editor.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
        Some(ix)
    }

    fn doc(&self) -> Option<&Doc> {
        self.current.map(|ix| &self.docs[ix])
    }

    /// The current tab goes first in the Ctrl+Tab order (not while Ctrl+Tab is cycling).
    fn touch_mru(&mut self) {
        let Some(path) = self.doc().map(|d| (*d.path).clone()) else { return };
        if self.tab_cycle.is_none() {
            self.mru.retain(|p| *p != path);
            self.mru.insert(0, path);
        }
    }

    /// Ctrl+Tab: the previously used tab; again (Ctrl still held) the one before it, and so on.
    fn next_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let open: Vec<PathBuf> = self.mru.iter().filter(|p| self.docs.iter().any(|d| *d.path == **p)).cloned().collect();
        if open.len() < 2 {
            return;
        }
        let (order, at) = self.tab_cycle.get_or_insert((open, 0));
        *at = (*at + 1) % order.len();
        let path = order[*at].clone();
        if let Some(ix) = self.docs.iter().position(|d| *d.path == path) {
            self.select(ix, window, cx);
        }
    }

    fn select(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        if ix < self.docs.len() {
            self.current = Some(ix);
            self.touch_mru();
            self.remember(cx);
            self.docs[ix].editor.update(cx, |s, cx| s.focus(window, cx));
            cx.notify();
        }
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.current else { return };
        // Not on disk yet (opened from CONNECTIONS, or the sample): it gets a name first.
        if !self.docs[ix].path.exists() {
            let path = (*self.docs[ix].path).clone();
            return self.save_new(path, false, window, cx);
        }
        if !self.docs[ix].conflict {
            self.save_doc(ix, window, cx);
            return;
        }
        // The file changed on disk under unsaved edits: never overwrite it silently.
        let message = format!("{} changed on disk since it was opened", self.docs[ix].name());
        let detail = "Overwrite it with your edits, or reload it from disk and lose your edits.";
        let answer = window.prompt(PromptLevel::Warning, &message, Some(detail), &["Overwrite", "Reload from Disk", "Cancel"], cx);
        let path = self.docs[ix].path.clone();
        cx.spawn_in(window, async move |this, cx| {
            let Ok(answer) = answer.await else { return };
            this.update_in(cx, |this, window, cx| {
                // The tab may have moved or closed while the dialog was open.
                let Some(ix) = this.docs.iter().position(|d| d.path == path) else { return };
                match answer {
                    0 => {
                        this.save_doc(ix, window, cx);
                    }
                    1 => match std::fs::read_to_string(&*path) {
                        Ok(disk) => this.load_from_disk(ix, disk, window, cx),
                        Err(e) => window.push_notification(format!("{}: {e}", path.display()), cx),
                    },
                    _ => {}
                }
            })
            .ok();
        })
        .detach();
    }

    /// Tab `ix` takes `disk` as its text (one undoable edit) and is clean.
    fn load_from_disk(&mut self, ix: usize, disk: String, window: &mut Window, cx: &mut Context<Self>) {
        let d = &mut self.docs[ix];
        // Set before the edit: its change event compares against it and leaves the tab clean.
        (d.saved, d.conflict, d.mtime) = (doc::text_hash(&disk), false, doc::mtime(&d.path));
        d.editor.clone().update(cx, |s, cx| {
            let old = s.value().to_string();
            if old == disk {
                return;
            }
            let (range, text) = doc::changed(&old, &disk);
            let rope = s.text();
            let range = lsp_types::Range::new(rope.offset_to_position(range.start), rope.offset_to_position(range.end));
            s.apply_lsp_edits(&vec![lsp_types::TextEdit { range, new_text: text }], window, cx);
        });
        self.docs[ix].refresh_dirty(cx);
        self.outlines.remove(&*self.docs[ix].path.clone());
        cx.notify();
    }

    /// Ask before quitting with unsaved files: save them all, discard them, or stay.
    /// Cmd+Q, the Quit menu item and the window's close button all come here.
    fn confirm_quit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let dirty: Vec<String> = self.docs.iter().filter(|d| d.dirty).map(|d| d.name()).collect();
        if dirty.is_empty() {
            // Nothing unsaved: only open transactions can still stop the quit.
            return self.quit_checked(window, cx);
        }
        let message = match dirty.len() {
            1 => format!("Save changes to {} before quitting?", dirty[0]),
            n => format!("Save changes to {n} files before quitting?"),
        };
        let detail = (dirty.len() > 1).then(|| dirty.join("\n"));
        let answer = window.prompt(PromptLevel::Warning, &message, detail.as_deref(), &["Save All", "Don't Save", "Cancel"], cx);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(answer) = answer.await else { return };
            this.update_in(cx, |this, window, cx| match answer {
                0 => {
                    let all_saved = (0..this.docs.len()).filter(|&ix| this.docs[ix].dirty).collect::<Vec<_>>().into_iter().all(|ix| this.save_doc(ix, window, cx));
                    // A failed save (shown as a notification) keeps the app open.
                    if all_saved {
                        this.quit_checked(window, cx);
                    }
                }
                1 => this.quit_checked(window, cx),
                _ => {}
            })
            .ok();
        })
        .detach();
    }

    /// Write tab `ix` to disk; `false` (with a notification) when that fails.
    fn save_doc(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let Some(d) = self.docs.get_mut(ix) else { return false };
        let text = d.editor.read(cx).value();
        let saved = std::fs::write(&*d.path, text.as_bytes());
        match saved {
            Ok(()) => {
                (d.dirty, d.conflict, d.saved) = (false, false, doc::text_hash(&text));
                d.mtime = doc::mtime(&d.path);
                d.title = None;
                let path = (*d.path).clone();
                self.outlines.remove(&path);
                // A new file (e.g. the untitled sample) shows up in the tree.
                self.rescan();
                self.remember(cx);
                cx.notify();
                true
            }
            Err(e) => {
                window.push_notification(format!("Save failed: {}: {e}", d.path.display()), cx);
                cx.notify();
                false
            }
        }
    }

    /// Open files, cursors, the front tab and the result columns (`state.json`); back on the next launch.
    fn remember(&self, cx: &App) {
        let Some(base) = &self.base else { return };
        let open = self
            .docs
            .iter()
            .filter(|d| d.path.is_file())
            .map(|d| {
                let pos = d.editor.read(cx).cursor_position();
                OpenFile { path: (*d.path).clone(), line: pos.line, column: pos.character }
            })
            .collect();
        let state = WorkspaceState { open, current: self.doc().map(|d| (*d.path).clone()), columns: self.store.layouts.save() };
        siesta_workspace::save_state(base, &state);
    }

    /// A dirty tab needs a second close (or a save) — no silent data loss.
    fn close(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.docs.get(ix) else { return };
        if d.dirty && self.close_armed.as_deref() != Some(d.path.as_path()) {
            if !d.path.exists() {
                return self.ask_save_new(ix, window, cx);
            }
            self.close_armed = Some((*d.path).clone());
            let msg = format!("Unsaved changes in {}. Cmd+S saves, closing again discards them.", d.name());
            window.push_notification(msg, cx);
            return;
        }
        let path = (*d.path).clone();
        self.close_armed = None;
        // An open transaction: Commit / Rollback / Cancel first. The unsaved-changes question has
        // been answered by now, so the answer closes the file without asking it again.
        if self.in_tx(&path) {
            let then = {
                let path = path.clone();
                move |this: &mut Self, window: &mut Window, cx: &mut Context<Self>| {
                    if let Some(ix) = this.docs.iter().position(|d| *d.path == path) {
                        this.close_now(ix, window, cx);
                    }
                }
            };
            return self.ask_transaction(path, then, window, cx);
        }
        self.close_now(ix, window, cx);
    }

    /// Closing an edited tab that was never saved: Save… (asks the name, then closes), Don't Save, Cancel.
    fn ask_save_new(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let d = &self.docs[ix];
        let path = (*d.path).clone();
        let message = format!("Save {} before closing?", d.name());
        let answer = window.prompt(PromptLevel::Warning, &message, Some("It is not saved to a file yet."), &["Save…", "Don't Save", "Cancel"], cx);
        cx.spawn_in(window, async move |this, cx| {
            let Ok(answer) = answer.await else { return };
            this.update_in(cx, |this, window, cx| match answer {
                0 => this.save_new(path, true, window, cx),
                1 => {
                    let Some(ix) = this.docs.iter().position(|d| *d.path == path) else { return };
                    // Answered: the close goes on (an open transaction still asks).
                    this.close_armed = Some(path);
                    this.close(ix, window, cx);
                }
                _ => {}
            })
            .ok();
        })
        .detach();
    }

    /// Closes tab `ix` for good: its sessions, results and outline go with it.
    fn close_now(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let path = (*self.docs.remove(ix).path).clone();
        self.close_sessions(&path);
        self.store.entries.retain(|k, _| k.0 != path);
        self.store.batches.remove(&path);
        if self.ui.pinned.as_ref().is_some_and(|k| k.0 == path) {
            self.ui.pinned = None;
        }
        self.outlines.remove(&path);
        self.current = match self.docs.len() {
            0 => None,
            n => Some(ix.min(n - 1)),
        };
        match self.current {
            Some(ix) => self.select(ix, window, cx),
            // The closed editor may still hold focus; take it, or shortcuts stop working.
            None => {
                self.remember(cx);
                window.focus(&self.focus, cx);
            }
        }
        cx.notify();
    }

    /// Jump to a 1-based `line` of `path` (opening it); `run` also runs the statement there.
    fn go_to(&mut self, path: PathBuf, line: usize, run: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.open(path, None, window, cx) else { return };
        self.docs[ix].editor.update(cx, |s, cx| {
            s.set_cursor_position(Position::new(line.saturating_sub(1) as u32, 0), window, cx);
            s.focus(window, cx);
        });
        // The editor observer syncs the active statement only after this update: a run below needs it now.
        self.docs[ix].sync_active(cx);
        center_line(self.docs[ix].editor.clone(), line.saturating_sub(1), true, window, cx);
        self.remember(cx);
        if run {
            self.run_current(window, cx);
        }
    }

    /// The ▶ in the gutter (`Doc::run_buttons`): run the statement at `line`, or stop the file's run.
    pub(crate) fn run_or_stop(&mut self, path: &Path, line: usize, busy: bool, window: &mut Window, cx: &mut Context<Self>) {
        if busy {
            return self.cancel_run(window, cx);
        }
        self.go_to(path.to_path_buf(), line, true, window, cx);
    }

    /// Statement start offsets of the current file that are running now (their ▶ shows ■).
    fn running_starts(&self, cx: &App) -> Vec<usize> {
        let Some(d) = self.doc() else { return vec![] };
        let texts: Vec<&str> = self.store.entries.iter().filter(|(k, e)| k.0 == *d.path && e.running.is_some()).map(|(k, _)| k.1.as_str()).collect();
        if texts.is_empty() {
            return vec![];
        }
        let src = d.editor.read(cx).value();
        d.file.statements.iter().filter(|s| texts.contains(&s.text(&src))).map(|s| s.range.start).collect()
    }

    /// A click on a statement row in the tree: one click jumps, a double click jumps and runs.
    pub(crate) fn click_statement(&mut self, path: PathBuf, line: usize, clicks: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.go_to(path, line, clicks >= 2, window, cx);
    }

    // ---- connection ----

    /// The picker's choice for the current file (`None` = no connection).
    pub(crate) fn select_connection(&mut self, name: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.doc().map(|d| (*d.path).clone()) else { return };
        self.pick_for(&path, name, window, cx);
    }

    /// Writes `name` into `path`'s open tab as its `-- @connection` line (inserted first, replaced,
    /// or removed for `None`), as Respite writes `# @env`: an ordinary undoable edit, saved with the
    /// file, so the choice travels with it and the CLI sees the same. Another connection drops
    /// `-- @database` too (it belonged to the old server). The schema of the new one loads.
    pub(crate) fn pick_for(&mut self, path: &Path, name: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.docs.iter().position(|d| *d.path == path) else { return };
        let d = &self.docs[ix];
        let old = d.editor.read(cx).value().to_string();
        let new = sql_split::set_connection(&old, d.dialect, name.as_deref());
        if new != old {
            self.replace_text(ix, &old, &new, window, cx);
        }
        if let Some(key) = self.docs[ix].schema_key() {
            self.load_cached_schema(&key);
        }
        if name.is_some() {
            self.autoload_schema(path, window, cx);
        }
        cx.notify();
    }

    /// Turns doc `ix`'s text `old` into `new` as one undoable edit of the changed span, then re-splits.
    fn replace_text(&mut self, ix: usize, old: &str, new: &str, window: &mut Window, cx: &mut Context<Self>) {
        let (range, text) = doc::changed(old, new);
        self.docs[ix].editor.update(cx, |s, cx| {
            let rope = s.text().clone();
            let edit = lsp_types::TextEdit { range: lsp_types::Range::new(rope.offset_to_position(range.start), rope.offset_to_position(range.end)), new_text: text };
            s.apply_lsp_edits(&vec![edit], window, cx);
        });
        self.docs[ix].reparse(cx);
    }

    /// The Format button and Shift+Alt+F: formats the selection (Cmd+A first for the whole
    /// file), or else the statement under the cursor (the one Cmd+Enter runs).
    fn format_current(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.current.filter(|&ix| self.docs[ix].sql) else { return };
        let d = &self.docs[ix];
        let sel = d.editor.read(cx).selected_range();
        let range = if sel.is_empty() { d.active_statement().map(|s| s.range.clone()) } else { Some(sel) };
        if let Some(range) = range {
            self.format_range(ix, range, window, cx);
        }
    }

    /// Lays out the statements in `range` of doc `ix` with `format::format_file`, as one
    /// undoable edit.
    fn format_range(&mut self, ix: usize, range: std::ops::Range<usize>, window: &mut Window, cx: &mut Context<Self>) {
        let old = self.docs[ix].editor.read(cx).value().to_string();
        let Some(part) = old.get(range.clone()) else { return };
        let new = format!("{}{}{}", &old[..range.start], format::format_file(part, self.docs[ix].dialect), &old[range.end..]);
        if new != old {
            self.replace_text(ix, &old, &new, window, cx);
            cx.notify();
        }
    }

    /// Connections were renamed (`renames`: `(old, new)`): every file whose `-- @connection old`
    /// line would now name an unknown connection is rewritten right away (open tabs as an undoable
    /// edit, other listed files on disk), then one notification says how many files were updated
    /// (and which could not be written).
    pub(crate) fn rename_references(&mut self, renames: &[(String, String)], window: &mut Window, cx: &mut Context<Self>) {
        let new_of = |old: Option<&str>| old.and_then(|o| renames.iter().find(|(r, _)| r == o)).map(|(_, n)| n.clone());
        let open: Vec<(usize, String)> = self.docs.iter().enumerate().filter_map(|(ix, d)| Some((ix, new_of(d.connection())?))).collect();
        let closed: Vec<(PathBuf, String)> = self
            .files
            .iter()
            .filter(|f| siesta_workspace::is_sql(f) && !self.docs.iter().any(|d| *d.path == **f))
            .filter_map(|f| {
                let t = std::fs::read_to_string(f).ok()?;
                Some((f.clone(), new_of(sql_split::split(&t, Default::default()).connection.as_deref())?))
            })
            .collect();
        let mut updated = 0;
        for (ix, new) in open {
            let text = self.docs[ix].editor.read(cx).value().to_string();
            if let Some(t) = sql_split::rewrite_connection(&text, self.docs[ix].dialect, Some(&new)) {
                self.replace_text(ix, &text, &t, window, cx);
                updated += 1;
            }
        }
        let mut failed = Vec::new();
        for (f, new) in closed {
            let Ok(t) = std::fs::read_to_string(&f) else { continue };
            let Some(r) = sql_split::rewrite_connection(&t, Default::default(), Some(&new)) else { continue };
            match std::fs::write(&f, r) {
                Ok(()) => {
                    updated += 1;
                    self.outlines.remove(&f);
                }
                Err(e) => failed.push(format!("{}: {e}", f.display())),
            }
        }
        if updated > 0 {
            window.push_notification(format!("Updated `-- @connection` in {updated} {}", if updated == 1 { "file" } else { "files" }), cx);
        }
        if !failed.is_empty() {
            window.push_notification(failed.join("\n"), cx);
        }
        cx.notify();
    }

    /// Renames the connection files whose names break the naming rules (the password moves with the
    /// file) and rewrites the `-- @connection` lines of the open tabs; one notification lists the renames.
    fn migrate_connection_names(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(config), Some(keys)) = (self.config_dir.clone(), siesta_settings::data_dir()) else { return };
        let (renames, warnings) = db_conn::migrate_names(&config, &keys);
        for w in &warnings {
            notify_later(window, cx, format!("Connections: {w}"));
        }
        if renames.is_empty() {
            return;
        }
        notify_later(window, cx, connections_renamed_note(&renames));
        self.rename_references(&renames, window, cx);
    }

    /// The database picker's choice for the current file (`None` = the connection's default):
    /// written as its `-- @database` line (right after `-- @connection`), an undoable edit. The file
    /// moves to a new session; a transaction open in the old one is asked about first.
    pub(crate) fn select_database(&mut self, name: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.doc().filter(|d| d.sql && d.connection().is_some()) else { return };
        let path = (*d.path).clone();
        let Some(base) = d.connection().and_then(|n| d.conns.connections.get(n)) else { return };
        let target = name.clone().or(base.database.clone());
        if self.in_tx_elsewhere(&path, &base.name, &target) {
            return self.ask_transaction(path.clone(), move |this, window, cx| this.apply_database(path, name, window, cx), window, cx);
        }
        self.apply_database(path, name, window, cx);
    }

    fn apply_database(&mut self, path: PathBuf, name: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.docs.iter().position(|d| *d.path == path) else { return };
        let d = &self.docs[ix];
        let old = d.editor.read(cx).value().to_string();
        let new = sql_split::set_database(&old, d.dialect, name.as_deref());
        if new != old {
            self.replace_text(ix, &old, &new, window, cx);
        }
        let d = &self.docs[ix];
        let (conn, keep, key) = (d.connection().map(str::to_string), d.shown_database(), d.schema_key());
        if let Some(c) = conn {
            self.close_other_database_sessions(&path, &c, &keep);
        }
        if let Some(key) = key {
            self.load_cached_schema(&key);
        }
        self.autoload_schema(&path, window, cx);
        self.remember(cx);
        cx.notify();
    }

    /// Top-right database picker, next to the connection picker: the databases the credentials can
    /// access, read from the server in the background when the picker opens (and kept until Refresh).
    fn database_picker(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        // An Elasticsearch cluster and a SQLite file have no databases.
        let d = self.doc().filter(|d| d.sql && !matches!(d.dialect, sql_split::Dialect::Elastic | sql_split::Dialect::Sqlite))?;
        let label = d.shown_database().unwrap_or_else(|| "(default)".into());
        let build = self.db_menu_builder(cx.entity().downgrade())?;
        let view = cx.entity().downgrade();
        let opened = view.clone();
        Some(
            Button::new("database-picker")
                .label(label)
                .dropdown_caret(true)
                .small()
                .ghost()
                .tooltip("Writes `-- @database` in this file")
                .dropdown_menu(move |menu, window, cx| build(menu, window, cx))
                .on_open_change(move |open, window, cx| {
                    if *open {
                        opened.update(cx, |this, cx| this.fetch_databases(false, window, cx)).ok();
                    }
                })
                .into_any_element(),
        )
    }

    /// The database list rows of the current file's connection, as the picker shows them.
    #[cfg(test)]
    fn db_rows(&self) -> Option<Vec<DbRow>> {
        let d = self.doc().filter(|d| d.sql)?;
        let conn = d.conns.connections.get(d.connection()?)?;
        Some(db_rows(self.db_lists.get(&schema_cache::key(conn))))
    }

    /// Builds the picker menu from the current state. It also remembers the menu entity it fills,
    /// so a list that arrives while the menu is open can `rebuild` it (see `fetch_databases_of`).
    pub(crate) fn db_menu_builder(&self, view: WeakEntity<Self>) -> Option<DbMenuBuild> {
        let d = self.doc().filter(|d| d.sql)?;
        let conn = d.conns.connections.get(d.connection()?)?;
        let explicit = d.database().map(str::to_string);
        let default_label = format!("Default ({})", conn.database.as_deref().unwrap_or("server default"));
        let mysql = conn.driver == db_conn::Driver::MySql;
        let rows = db_rows(self.db_lists.get(&schema_cache::key(conn)));
        let slot = self.db_menu.clone();
        Some(Rc::new(move |menu, _, cx| {
            *slot.borrow_mut() = Some(cx.entity().downgrade());
            let pick = |name: Option<String>| {
                let view = view.clone();
                move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                    view.update(cx, |this, cx| this.select_database(name.clone(), window, cx)).ok();
                }
            };
            let again = |name: &'static str| {
                let view = view.clone();
                PopupMenuItem::new(name).on_click(move |_, window, cx| _ = view.update(cx, |this, cx| this.refresh_databases(window, cx)))
            };
            // A server can hold hundreds of databases: a short list that scrolls.
            let mut menu = menu.scrollable(true).max_h(px(320.)).item(PopupMenuItem::new(default_label.clone()).checked(explicit.is_none()).on_click(pick(None))).separator();
            for row in &rows {
                menu = match row {
                    DbRow::Loading => menu.item(PopupMenuItem::new("Loading…").disabled(true)),
                    DbRow::Error(t) => menu.item(PopupMenuItem::new(t.clone()).disabled(true)),
                    DbRow::Database(n) => {
                        let muted = mysql && db_exec::is_system_database(n);
                        let text = n.clone();
                        let item = PopupMenuItem::element(move |_, cx| {
                            let c = if muted { cx.theme().muted_foreground } else { cx.theme().foreground };
                            div().text_color(c).child(text.clone())
                        });
                        menu.item(item.checked(explicit.as_deref() == Some(n.as_str())).on_click(pick(Some(n.clone()))))
                    }
                    DbRow::Retry => menu.separator().item(again("Retry")),
                    DbRow::Refresh => menu.separator().item(again("Refresh")),
                };
            }
            menu
        }))
    }

    /// Above the editor: a red "Protected" banner for a `protected` connection; a read-only one alone
    /// only gets a neutral badge.
    fn banner(&self, cx: &App) -> Option<AnyElement> {
        let d = self.doc()?;
        let name = d.connection()?;
        let c = d.conns.connections.get(name)?;
        let t = cx.theme();
        let bar = || div().flex_none().px_3().py_1().text_sm().font_weight(FontWeight::SEMIBOLD);
        Some(match (c.protected, c.read_only) {
            (false, false) => return None,
            (true, ro) => bar().bg(t.danger).text_color(t.danger_foreground).child(format!("Protected: {name}{}", if ro { " (read only)" } else { "" })).into_any_element(),
            (false, true) => bar().bg(t.secondary).text_color(t.muted_foreground).child(format!("Read only: {name}")).into_any_element(),
        })
    }

    /// The current file's connection colour (its own, or red for protected), in the theme's shade.
    fn connection_color(&self, cx: &App) -> Option<Hsla> {
        doc_color(self.doc()?, cx.theme().is_dark())
    }

    /// Top-right connection picker: the connections, "No connection", and the form / page entries. The dot is grey until sessions exist (green / red later).
    fn connection_picker(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let d = self.doc().filter(|d| d.sql)?;
        let current = d.connection().map(str::to_string);
        // A directive naming a connection that does not exist: shown in red.
        let unknown = d.connection().filter(|n| !d.conns.connections.contains_key(*n)).map(str::to_string);
        // Red too: a connection of the other language (`.es` on SQL, `.sql` on Elasticsearch).
        let mismatch = d.connection_mismatch();
        // Every connection, grouped by kind; those that can't run this file are greyed out (why in
        // `off`): not pickable, but their pencil still edits them.
        let kind = |c: &db_conn::Connection| match c.driver {
            db_conn::Driver::Postgres | db_conn::Driver::MySql | db_conn::Driver::Sqlite => 0,
            db_conn::Driver::Elastic => 1,
            db_conn::Driver::Mongo => 2,
        };
        let mut all: Vec<(usize, String)> = d.conns.connections.iter().map(|(n, c)| (kind(c), n.clone())).collect();
        all.sort();
        let off: std::collections::HashMap<String, &'static str> =
            d.conns.connections.iter().filter_map(|(n, c)| Some((n.clone(), siesta_workspace::mismatch(&d.path, db_exec::dialect(c.driver))?))).collect();
        let names: Vec<String> = all.iter().map(|(_, n)| n.clone()).collect();
        // Nothing to pick yet: the picker becomes the way to make the first connection.
        if names.is_empty() && unknown.is_none() {
            return Some(
                Button::new("connection-add")
                    .icon(IconName::Plus)
                    .label("Add connection")
                    .small()
                    .primary()
                    .tooltip("No connections yet: create one to run queries")
                    .on_click(cx.listener(|this, _, window, cx| this.open_conn_form(None, window, cx)))
                    .into_any_element(),
            );
        }
        let conn_of = |n: &str| d.conns.connections.get(n);
        let protected = current.as_deref().and_then(conn_of).is_some_and(|c| c.protected);
        // Each connection's colour (its own, or red for protected) marks it in the picker.
        let dark = cx.theme().is_dark();
        let colors: std::collections::HashMap<String, Hsla> = names.iter().filter_map(|n| Some((n.clone(), format::parse_color(conn_of(n)?.display_color()?, dark)?))).collect();
        let own = current.as_ref().and_then(|n| colors.get(n).copied());
        let status = self.dot_of(&d.path, current.as_deref(), d.shown_database());
        let (can_test, can_disconnect) = (current.is_some(), self.slots.keys().any(|(p, ..)| *p == *d.path));
        let t = cx.theme();
        let (muted, fs) = (t.muted_foreground, t.font_size);
        // The dot is the connection's colour: dimmed until a session is live; a failed one shows red.
        let status_color = match (status, own) {
            (runner::Dot::Red, _) => t.danger,
            (runner::Dot::Grey, Some(c)) => c.opacity(0.5),
            (runner::Dot::Green, Some(c)) => c,
            (runner::Dot::Grey, None) => muted.opacity(0.6),
            (runner::Dot::Green, None) => t.success,
        };
        let dot = |color: Hsla| div().flex_none().size(fs * 0.55).rounded_full().bg(color);
        let label = current.clone().unwrap_or_else(|| "No connection".into());
        let view = cx.entity().downgrade();
        Some(
            Button::new("connection-picker")
                .icon(IconName::Network)
                .child(h_flex().gap_1p5().child(dot(status_color)).child(label))
                .dropdown_caret(true)
                .small()
                .when(protected || unknown.is_some() || mismatch.is_some(), |b| b.danger())
                .when(!(protected || unknown.is_some() || mismatch.is_some()), |b| b.ghost())
                .tooltip(match (&unknown, mismatch) {
                    (Some(n), _) => format!("Unknown connection `{n}` (from `@connection`)"),
                    (None, Some(m)) => format!("Wrong kind of connection: {m}"),
                    (None, None) => "Writes `@connection` in this file".to_string(),
                })
                .dropdown_menu(move |menu, _, cx| {
                    let pick = |name: Option<String>| {
                        let view = view.clone();
                        move |_: &ClickEvent, window: &mut Window, cx: &mut App| {
                            view.update(cx, |this, cx| this.select_connection(name.clone(), window, cx)).ok();
                        }
                    };
                    let row = |label: String, name: Option<String>| {
                        let color = name.as_ref().and_then(|n| colors.get(n).copied()).unwrap_or(cx.theme().muted_foreground.opacity(0.6));
                        let size = cx.theme().font_size * 0.55;
                        // A pencil on each connection edits it without picking it: the pencil's click
                        // runs first and marks it, then the row's own click (which also closes the
                        // menu) opens the form instead of picking.
                        let edit_clicked = std::rc::Rc::new(std::cell::Cell::new(false));
                        let pencil_name = name.clone();
                        let flag = edit_clicked.clone();
                        let checked = current == name;
                        let reason = name.as_ref().and_then(|n| off.get(n).copied());
                        let on_pick = pick(name.clone());
                        let view = view.clone();
                        let muted = cx.theme().muted_foreground;
                        PopupMenuItem::element(move |_, _| {
                            let edit = pencil_name.as_ref().map(|n| {
                                let flag = flag.clone();
                                Button::new(SharedString::from(format!("edit-conn-{n}")))
                                    .icon(Icon::default().data(include_bytes!("../assets/pencil.svg")))
                                    .ghost()
                                    .xsmall()
                                    .tooltip("Edit connection")
                                    .on_click(move |_, _, _| flag.set(true))
                            });
                            h_flex()
                                .id(SharedString::from(format!("conn-row-{label}")))
                                .w_full()
                                .gap_2()
                                .items_center()
                                .when(reason.is_some(), |r| r.text_color(muted.opacity(0.6)))
                                .child(div().flex_none().size(size).rounded_full().bg(if reason.is_some() { color.opacity(0.35) } else { color }))
                                .child(div().flex_1().child(label.clone()))
                                .children(edit)
                        })
                        .checked(checked)
                        .on_click(move |ev, window, cx| match (edit_clicked.replace(false), name.clone()) {
                            (true, Some(n)) => _ = view.update(cx, |this, cx| this.open_conn_form(Some(n), window, cx)),
                            // Greyed out: the wrong kind for this file, so a click picks nothing.
                            _ if reason.is_some() => {}
                            _ => on_pick(ev, window, cx),
                        })
                    };
                    let mut menu = menu.item(row("No connection".into(), None)).separator();
                    if names.is_empty() {
                        menu = menu.item(PopupMenuItem::new("New connection…").on_click({
                            let view = view.clone();
                            move |_, window, cx| _ = view.update(cx, |this, cx| this.open_conn_form(None, window, cx))
                        }));
                    }
                    let mut group = usize::MAX;
                    for (k, n) in &all {
                        if *k != group {
                            group = *k;
                            let title = ["SQL", "Elasticsearch", "MongoDB"][group];
                            // A greyed-out group says on its title why its connections can't run this file.
                            let why = off.get(n).copied();
                            menu = menu.item(
                                PopupMenuItem::element(move |_, cx| {
                                    div()
                                        .id(SharedString::from(format!("conn-group-{title}")))
                                        .text_color(cx.theme().muted_foreground)
                                        .child(title)
                                        .when_some(why, |d, why| d.tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(why).build(window, cx)))
                                })
                                .disabled(true),
                            );
                        }
                        menu = menu.item(row(n.clone(), Some(n.clone())));
                    }
                    // Connections are made in a form (edited with the pencil on each row); Test needs a connection,
                    // Disconnect a live session.
                    let new = {
                        let view = view.clone();
                        PopupMenuItem::new("New connection…").on_click(move |_, window, cx| _ = view.update(cx, |this, cx| this.open_conn_form(None, window, cx)))
                    };
                    menu = menu.separator().item(new).item(
                        PopupMenuItem::new("Manage connections…").on_click({
                            let view = view.clone();
                            move |_, window, cx| _ = view.update(cx, |this, cx| this.open_connections(window, cx))
                        }),
                    );
                    let hook = |label: &'static str, enabled: bool, run: fn(&mut Siesta, &mut Window, &mut Context<Siesta>)| {
                        let view = view.clone();
                        PopupMenuItem::new(label).disabled(!enabled).on_click(move |_, window, cx| {
                            view.update(cx, |this, cx| run(this, window, cx)).ok();
                        })
                    };
                    menu = menu
                        .separator()
                        .item(hook("Test connection", can_test, Siesta::test_connection))
                        .item(hook("Disconnect", can_disconnect, Siesta::disconnect));
                    menu
                })
                .into_any_element(),
        )
    }

    /// Open files as rounded buttons on the window background; the current one is raised with a
    /// fill and a hairline border. The close button shows on the current or hovered tab, the
    /// unsaved dot always.
    fn tabs(&self, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let (muted, fg, hover_bg, raised, border, row_bg) = (t.muted_foreground, t.foreground, t.list_hover, t.secondary, t.border, t.sidebar);
        // Sized from the interface font, so the tabs keep up with the label.
        let fs = t.font_size;
        let dark = t.is_dark();
        let tabs = self.docs.iter().enumerate().map(|(i, d)| {
            let current = self.current == Some(i);
            // A clean background tab keeps no room for its close button: the label sits centred, and
            // the button shows over the tab's right end on hover.
            let floating = !current && !d.dirty;
            // A file with a coloured connection: its tab is tinted with that colour (stronger when current).
            let tint = doc_color(d, dark);
            let group: SharedString = format!("doc-tab-{i}").into();
            // An icon, not a `×` glyph: the glyph sits small and low next to the label.
            let close = div()
                .id(("close", i))
                .size(fs * 1.4)
                .flex()
                .items_center()
                .justify_center()
                .rounded_sm()
                .text_color(muted)
                .hover(move |s| s.text_color(fg).bg(hover_bg))
                .map(|el| match d.dirty {
                    true => el.child(div().size(fs * 0.5).rounded_full().bg(muted)),
                    false => el.child(Icon::new(IconName::Close).size(fs)),
                })
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.close(i, window, cx);
                }));
            // Over the label's end: backed by the hovered tab's own colour, so the text under it is hidden.
            let hovered_bg = tint.map_or(hover_bg, |c| c.opacity(0.35));
            let close = match floating {
                false => close.into_any_element(),
                true => div()
                    .absolute()
                    .top_0()
                    .bottom_0()
                    .right_1()
                    .flex()
                    .items_center()
                    .opacity(0.)
                    .group_hover(group.clone(), |s| s.opacity(1.))
                    .child(div().rounded_sm().bg(row_bg).child(div().rounded_sm().bg(hovered_bg).child(close)))
                    .into_any_element(),
            };
            div()
                .id(("doc-tab", i))
                .group(group)
                .relative()
                .flex_none()
                .h(fs * 2.3)
                .pl_3()
                .map(|el| if floating { el.pr_3() } else { el.pr_1() })
                .flex()
                .items_center()
                .gap_1()
                .rounded_lg()
                .border_1()
                .map(|el| match (current, tint) {
                    (true, None) => el.bg(raised).border_color(border).text_color(fg),
                    (false, None) => el.border_color(gpui::transparent_black()).text_color(muted).hover(move |s| s.bg(hover_bg).text_color(fg)),
                    (true, Some(c)) => el.bg(c.opacity(0.45)).border_color(c).text_color(fg),
                    (false, Some(c)) => el.bg(c.opacity(0.25)).border_color(gpui::transparent_black()).text_color(fg.opacity(0.75)).hover(move |s| s.bg(c.opacity(0.35)).text_color(fg)),
                })
                .on_click(cx.listener(move |this, _, window, cx| this.select(i, window, cx)))
                .child(d.name())
                .child(close)
        });
        // ponytail: no scroll-into-view for the current tab; add when many open files hide it.
        // No left padding: a tab's border and `pl_3` put the first label over the file path in the
        // card below (the card's border and the path's `px_3`).
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .pr_1()
            .pb_1()
            .child(div().id("docs").flex_1().min_w_0().flex().gap_1().overflow_x_scroll().children(tabs))
            .into_any_element()
    }

    /// The file's toolbar, over its editor and result: Run and Format on the left, the connection
    /// and database pickers on the right. The tab above names the file, so the bar doesn't.
    fn toolbar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let d = self.doc()?;
        let format = d.sql.then(|| {
            Button::new("format-file")
                .icon(Icon::default().data(include_bytes!("../assets/wand-sparkles.svg")))
                .ghost()
                .small()
                .tooltip("Format the statement or the selection (Shift+Alt+F)")
                .on_click(cx.listener(|this, _, window, cx| this.format_current(window, cx)))
        });
        let run = d.sql.then(|| self.run_button(cx));
        Some(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .py_1()
                .border_b_1()
                .border_color(cx.theme().border)
                .children(run)
                .children(format)
                .child(div().flex_1())
                .children(self.connection_picker(cx))
                .children(self.database_picker(cx))
                .into_any_element(),
        )
    }

    /// The left (or top) side of the file's card: its editor, the History page, or a hint.
    fn editor_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        if self.show_history {
            return self.history_page(cx).into_any_element();
        }
        let body = match self.doc() {
            Some(d) => div()
                .flex_1()
                .min_h_0()
                .relative()
                .child(Editor::new(&d.editor).size_full().bordered(false))
                .child(d.statement_tint())
                .when(d.sql && self.settings.settings.editor.run_button, |el| el.child(d.run_buttons(self.running_starts(cx), cx.entity().downgrade()))),
            None => div()
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .text_color(cx.theme().muted_foreground)
                .child("Open a file from the sidebar"),
        };
        body.into_any_element()
    }

    /// The tabs on top; under them one card for the current file: banner, toolbar, then the
    /// editor and the result panel.
    fn workspace(&mut self, focused: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let tabs = (!self.docs.is_empty()).then(|| self.tabs(cx));
        let body = self.editor_body(cx);
        // Before the toolbar: the result panel syncs the shown result that Run / Stop reads.
        let split = self.editor_and_result(body, window, cx);
        let toolbar = (!self.show_history).then(|| self.toolbar(cx)).flatten();
        // The card's frame takes the file's connection colour (dimmed while unfocused).
        let frame = self.connection_color(cx).map(|c| if focused { c } else { c.opacity(0.5) });
        let card = card(focused, cx)
            .when_some(frame, |c, f| c.border_color(f))
            .children(self.banner(cx))
            .children(toolbar)
            .child(div().flex_1().min_h_0().child(split));
        div().size_full().p_1().flex().flex_col().children(tabs).child(card).into_any_element()
    }

}

/// A file's connection colour (its own, or red for protected) in the shade for a `dark` or light theme.
fn doc_color(d: &doc::Doc, dark: bool) -> Option<Hsla> {
    if !d.sql {
        return None;
    }
    format::parse_color(d.conns.connections.get(d.connection()?)?.display_color()?, dark)
}

/// A panel on the window background: rounded, hairline border, ring colour while it has focus.
fn card(focused: bool, cx: &App) -> Div {
    let t = cx.theme();
    div()
        .flex_1()
        .min_h_0()
        .size_full()
        .flex()
        .flex_col()
        .overflow_hidden()
        .rounded_lg()
        .border_1()
        .border_color(if focused { t.ring } else { t.border })
        .bg(t.background)
}

/// Panel groups without a painted divider: the gap between cards is the drag area.
fn invisible_dividers(group: gpui_component::resizable::ResizablePanelGroup) -> gpui_component::resizable::ResizablePanelGroup {
    group.with_handle_appearance(std::rc::Rc::new(|_: &gpui_base::ResizeHandleContext, _: &mut Window, _: &mut App| {
        Some(div().into_any_element())
    }))
}

/// Scroll so 0-based `line` sits mid-viewport, unless it's already well inside it (the editor
/// alone only scrolls it into view, onto the bottom row). A just-opened editor has no layout
/// yet: `retry` waits one frame for it.
fn center_line(editor: Entity<EditorState>, line: usize, retry: bool, window: &mut Window, cx: &mut App) {
    let done = editor.update(cx, |s, cx| {
        let (Some(lh), Some(bounds)) = (s.line_height(), s.text_bounds()) else { return false };
        let row = s.display_map().buffer_line_to_display_row(line);
        if s.visible_row_range().is_some_and(|r| r.start + 2 < row && row + 3 < r.end) {
            return true;
        }
        let y = (bounds.size.height - lh) / 2. - lh * row as f32;
        s.set_scroll_offset(point(px(0.), y.min(px(0.))), cx);
        true
    });
    if !done && retry {
        window.on_next_frame(move |window, cx| center_line(editor, line, false, window, cx));
    }
}

impl Siesta {
    /// Editor and result panel side by side or stacked (`split`, Cmd+\), sized by `split_ratio`;
    /// dragging the divider saves the new ratio. Cmd+J hides the result panel.
    fn editor_and_result(&mut self, center: AnyElement, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let s = &self.settings.settings;
        let vertical = s.split == siesta_settings::Split::Vertical;
        let ratio = s.split_ratio.clamp(0.2, 0.8);
        // Initial sizes only: the group keeps what the user drags. A separate id per
        // orientation gives a switch fresh sizes.
        let vp = window.viewport_size();
        let total = if vertical { vp.height - px(40.) } else { vp.width - if self.sidebar { px(260.) } else { px(0.) } };
        // Both sides share the file's card: a painted hairline divides them.
        let group = if vertical { v_resizable("split-v") } else { h_resizable("split-h") };
        let (view, open) = (cx.entity().downgrade(), self.result_open);
        // Room on both sides of the divider, so neither side's content runs up to the line.
        let gap = px(8.);
        let result = div().size_full().flex().flex_col().overflow_hidden().map(|d| if vertical { d.pt(gap) } else { d.pl(gap) }).child(self.result_panel(window, cx));
        group
            .on_resize(move |state, window, cx| {
                let sizes = state.read(cx).sizes().clone();
                if !open || sizes.len() != 2 || sizes[0] + sizes[1] <= px(0.) {
                    return;
                }
                let r = ((sizes[0] / (sizes[0] + sizes[1])) * 100.).round() / 100.;
                view.update(cx, |this, cx| this.set("split_ratio", serde_json::json!(r), window, cx)).ok();
            })
            .child(resizable_panel().size(total * ratio).child(div().size_full().flex().flex_col().overflow_hidden().when(open, |d| if vertical { d.pb(gap) } else { d.pr(gap) }).child(center)))
            .child(resizable_panel().size(total * (1. - ratio)).visible(self.result_open).child(result))
            .into_any_element()
    }
}

impl Siesta {
    /// Query files dragged in from Finder: copied into the central folder and opened, like Import.
    ///
    /// Not `on_drop`: gpui drops it when the last input was a key (a Finder drag doesn't switch
    /// the window to mouse input, so nothing counts as hovered). `on_drag_move` has no hover
    /// check and keeps the paths; a window-wide mouse-up listener takes them.
    fn file_drop(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let this = cx.entity().downgrade();
        canvas(
            |_, _, _| {},
            move |_, _, window, _| {
                let this = this.clone();
                // A real mouse down starts some other gesture: a drag that left the window is over.
                window.on_mouse_event({
                    let this = this.clone();
                    move |_: &MouseDownEvent, phase, _, cx| {
                        if phase == DispatchPhase::Capture {
                            this.update(cx, |this, _| this.dragged = None).ok();
                        }
                    }
                });
                window.on_mouse_event(move |_: &MouseUpEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture || !cx.has_active_drag() {
                        return;
                    }
                    let Some(this) = this.upgrade() else { return };
                    let Some(paths) = this.update(cx, |this, _| this.dragged.take()) else { return };
                    cx.stop_active_drag(window);
                    this.update(cx, |this, cx| {
                        let folder = this.folder();
                        this.import_paths(paths, &folder, window, cx);
                    });
                });
            },
        )
        .absolute()
        .size_0()
    }
}

impl Render for Siesta {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if window.focused(cx).is_none() {
            window.focus(&self.focus, cx);
        }
        let sidebar = div().size_full().p_1().child(card(false, cx).child(self.sidebar(cx)));
        let editor_focused = self.doc().is_some_and(|d| d.editor.focus_handle(cx).contains_focused(window, cx));
        let workspace = self.workspace(editor_focused, window, cx);
        div()
            .key_context("Siesta")
            .track_focus(&self.focus)
            .size_full()
            .p_1()
            // The sidebar, the editor and the result float on it as cards.
            .bg(cx.theme().sidebar)
            .text_color(cx.theme().foreground)
            .on_drag_move(cx.listener(|this, e: &DragMoveEvent<ExternalPaths>, _, cx| this.dragged = Some(e.drag(cx).paths().to_vec())))
            .child(self.file_drop(cx))
            .on_action(cx.listener(|this, _: &RunStatement, window, cx| this.run_current(window, cx)))
            .on_action(cx.listener(|this, _: &RunAll, window, cx| this.run_all(window, cx)))
            .on_action(cx.listener(|this, _: &RepeatLast, window, cx| this.repeat_last(window, cx)))
            .on_action(cx.listener(|this, _: &CancelRun, window, cx| this.cancel_run(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleFilters, window, cx| this.toggle_filters(window, cx)))
            .on_action(cx.listener(|this, _: &ShowColumns, window, cx| this.open_columns(window, cx)))
            .on_action(cx.listener(|this, _: &CommitTransaction, window, cx| this.end_transaction(true, window, cx)))
            .on_action(cx.listener(|this, _: &RollbackTransaction, window, cx| this.end_transaction(false, window, cx)))
            .on_action(cx.listener(|this, _: &RefreshSchema, window, cx| this.refresh_schema(window, cx)))
            // Esc reaches here only when the editor had nothing of its own to close.
            // ponytail: Esc that closes the completion menu also gets here (the menu propagates it).
            .on_action(cx.listener(|this, _: &gpui_component::input::Escape, window, cx| this.cancel_run(window, cx)))
            .on_action(cx.listener(|this, _: &FocusEditor, window, cx| {
                if let Some(d) = this.doc() {
                    d.editor.update(cx, |s, cx| s.focus(window, cx));
                }
            }))
            // Ctrl+Tab cycles in most-recently-used order while Ctrl is held; letting go commits.
            .on_modifiers_changed(cx.listener(|this, ev: &ModifiersChangedEvent, _, _| {
                if this.tab_cycle.is_some() && !ev.modifiers.modified() {
                    this.tab_cycle = None;
                    this.touch_mru();
                }
            }))
            .on_action(cx.listener(|this, _: &GoToFile, window, cx| this.pick_file(window, cx)))
            .on_action(cx.listener(|this, _: &GoToStatement, window, cx| this.pick_statement(window, cx)))
            .on_action(cx.listener(|this, _: &GoToWorkspaceStatement, window, cx| this.pick_workspace_statement(window, cx)))
            .on_action(cx.listener(|this, _: &PickConnection, window, cx| this.pick_connection(window, cx)))
            .on_action(cx.listener(|this, _: &CommandPalette, window, cx| this.pick_command(commands(), window, cx)))
            .on_action(cx.listener(|this, _: &PrevStatement, window, cx| this.step_statement(false, window, cx)))
            .on_action(cx.listener(|this, _: &NextStatement, window, cx| this.step_statement(true, window, cx)))
            .on_action(cx.listener(|this, _: &SaveFile, window, cx| this.save(window, cx)))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                if let Some(ix) = this.current {
                    this.close(ix, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &RenameFile, window, cx| {
                if let Some(path) = this.doc().map(|d| (*d.path).clone()) {
                    this.rename(path, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &FormatFile, window, cx| this.format_current(window, cx)))
            .on_action(cx.listener(|this, _: &Import, window, cx| this.import(window, cx)))
            .on_action(cx.listener(|_, _: &About, window, cx| show_about(window, cx)))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| this.open_settings(window, cx)))
            .on_action(cx.listener(|this, _: &OpenConnections, window, cx| this.open_connections(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.sidebar = !this.sidebar;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| this.next_tab(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleResult, _, cx| {
                this.result_open = !this.result_open;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleHistory, window, cx| this.toggle_history(window, cx)))
            .on_action(cx.listener(|this, _: &ToggleSplit, window, cx| {
                use siesta_settings::Split;
                let next = if this.settings.settings.split == Split::Vertical { Split::Horizontal } else { Split::Vertical };
                this.set("split", serde_json::json!(next), window, cx);
            }))
            .child(
                invisible_dividers(h_resizable("main"))
                    .child(resizable_panel().size(px(260.)).size_range(px(160.)..px(520.)).visible(self.sidebar).child(sidebar))
                    .child(resizable_panel().child(workspace)),
            )
    }
}

/// The build number and date are set by `scripts/bundle-macos.sh`; a plain cargo build has none.
fn show_about(window: &mut Window, cx: &mut App) {
    window.open_dialog(cx, move |dialog, _, cx| {
        let muted = cx.theme().muted_foreground;
        // Version and build date are what people open this for: large, in their own box.
        let fact = |label: &'static str, value: String| {
            gpui_component::v_flex()
                .flex_1()
                .items_center()
                .gap_1()
                .child(div().text_sm().text_color(muted).child(label))
                .child(div().text_xl().font_weight(gpui::FontWeight::SEMIBOLD).child(value))
        };
        let version = env!("CARGO_PKG_VERSION");
        let version = match option_env!("SIESTA_BUILD") {
            Some(build) => format!("{version} ({build})"),
            None => version.to_string(),
        };
        let facts = h_flex()
            .w_full()
            .py_4()
            .rounded(cx.theme().radius)
            .bg(cx.theme().muted)
            .child(fact("Version", version))
            .children(option_env!("SIESTA_BUILD_DATE").map(|date| fact("Build date", date.to_string())));
        let about = gpui_component::v_flex()
            .items_center()
            .text_center()
            .gap_5()
            .py_3()
            .child(div().text_2xl().font_weight(gpui::FontWeight::BOLD).child("Siesta"))
            .child(
                gpui_component::v_flex()
                    .items_center()
                    .gap_2()
                    .child("A fast, text-first database client. Queries are plain files.")
                    .child(div().text_sm().text_color(muted).child("Postgres · MySQL / MariaDB · Elasticsearch · MongoDB"))
                    .child(div().text_sm().text_color(muted).child("Write a statement, run it, read the result."))
                    .child(div().text_sm().text_color(muted).child("No project files, no cloud, no lock-in.")),
            )
            .child(facts);
        dialog.title("About Siesta").w(px(560.)).child(about).footer(
            h_flex().w_full().justify_end().child(Button::new("about-ok").label("OK").primary().on_click(|_, window, cx| window.close_dialog(cx))),
        )
    });
}

/// macOS menu bar (Linux has none); shortcuts shown come from the keymap.
fn set_menus(cx: &mut App) {
    use gpui_component::input::{Copy, Cut, Paste, Redo, Search, SelectAll, Undo};
    cx.set_menus([
        Menu::new("Siesta").items([
            MenuItem::action("About Siesta", About),
            MenuItem::separator(),
            MenuItem::action("Settings…", OpenSettings),
            MenuItem::action("Connections…", OpenConnections),
            MenuItem::separator(),
            MenuItem::os_submenu("Services", SystemMenuType::Services),
            MenuItem::separator(),
            MenuItem::action("Quit Siesta", Quit),
        ]),
        Menu::new("File").items([
            MenuItem::action("Import…", Import),
            MenuItem::separator(),
            MenuItem::action("Save", SaveFile),
            MenuItem::action("Rename File…", RenameFile),
            MenuItem::action("Close Tab", CloseTab),
        ]),
        Menu::new("Edit").items([
            MenuItem::os_action("Undo", Undo, OsAction::Undo),
            MenuItem::os_action("Redo", Redo, OsAction::Redo),
            MenuItem::separator(),
            MenuItem::os_action("Cut", Cut, OsAction::Cut),
            MenuItem::os_action("Copy", Copy, OsAction::Copy),
            MenuItem::os_action("Paste", Paste, OsAction::Paste),
            MenuItem::os_action("Select All", SelectAll, OsAction::SelectAll),
            MenuItem::separator(),
            MenuItem::action("Find", Search),
            MenuItem::action("Format", FormatFile),
        ]),
        Menu::new("Run").items([
            MenuItem::action("Run Statement", RunStatement),
            MenuItem::action("Run All in File", RunAll),
            MenuItem::action("Repeat Last", RepeatLast),
            MenuItem::action("Cancel Running", CancelRun),
            MenuItem::action("Commit Transaction", CommitTransaction),
            MenuItem::action("Rollback Transaction", RollbackTransaction),
            MenuItem::action("Toggle Column Filters", ToggleFilters),
            MenuItem::action("Columns…", ShowColumns),
            MenuItem::separator(),
            MenuItem::action("Pick Connection…", PickConnection),
            MenuItem::action("Refresh Schema", RefreshSchema),
        ]),
        Menu::new("View").items([
            MenuItem::action("Toggle Sidebar", ToggleSidebar),
            MenuItem::action("Toggle Result Panel", ToggleResult),
            MenuItem::action("History", ToggleHistory),
            MenuItem::action("Toggle Split Orientation", ToggleSplit),
            MenuItem::action("Next Tab", NextTab),
            MenuItem::separator(),
            MenuItem::action("Focus Editor", FocusEditor),
        ]),
        Menu::new("Go").items([
            MenuItem::action("Go to File…", GoToFile),
            MenuItem::action("Go to Statement…", GoToStatement),
            MenuItem::action("Go to Statement in Workspace…", GoToWorkspaceStatement),
            MenuItem::action("Previous Statement", PrevStatement),
            MenuItem::action("Next Statement", NextStatement),
            MenuItem::separator(),
            MenuItem::action("Command Palette…", CommandPalette),
        ]),
    ]);
}

/// What Cmd+Shift+P offers: the menu commands, by their menu names.
fn commands() -> Vec<(&'static str, Box<dyn Action>)> {
    vec![
        ("Run Statement", Box::new(RunStatement)),
        ("Run All in File", Box::new(RunAll)),
        ("Repeat Last", Box::new(RepeatLast)),
        ("Cancel Running", Box::new(CancelRun)),
        ("Commit Transaction", Box::new(CommitTransaction)),
        ("Rollback Transaction", Box::new(RollbackTransaction)),
        ("Toggle Column Filters", Box::new(ToggleFilters)),
        ("Columns…", Box::new(ShowColumns)),
        ("Pick Connection…", Box::new(PickConnection)),
        ("Refresh Schema", Box::new(RefreshSchema)),
        ("Go to File…", Box::new(GoToFile)),
        ("Go to Statement…", Box::new(GoToStatement)),
        ("Go to Statement in Workspace…", Box::new(GoToWorkspaceStatement)),
        ("Previous Statement", Box::new(PrevStatement)),
        ("Next Statement", Box::new(NextStatement)),
        ("Focus Editor", Box::new(FocusEditor)),
        ("Toggle Result Panel", Box::new(ToggleResult)),
        ("History", Box::new(ToggleHistory)),
        ("Toggle Split Orientation", Box::new(ToggleSplit)),
        ("Toggle Sidebar", Box::new(ToggleSidebar)),
        ("Next Tab", Box::new(NextTab)),
        ("Save", Box::new(SaveFile)),
        ("Rename File…", Box::new(RenameFile)),
        ("Format", Box::new(FormatFile)),
        ("Close Tab", Box::new(CloseTab)),
        ("Import…", Box::new(Import)),
        ("Settings…", Box::new(OpenSettings)),
        ("Connections", Box::new(OpenConnections)),
        ("About Siesta", Box::new(About)),
        ("Quit Siesta", Box::new(Quit)),
    ]
}

/// `siesta [path[:line]]`: a folder opens as the workspace, a file opens in its repo's workspace;
/// no argument reopens the last workspace.
fn main() -> std::process::ExitCode {
    // SAFETY: nothing has started a thread yet.
    unsafe { db_exec::forget_pg_env() };
    let (config, base) = (siesta_settings::config_dir(), siesta_settings::data_dir());
    // Older versions kept the password key among the user's files; it belongs to the data dir.
    if let (Some(c), Some(d)) = (&config, &base)
        && let Err(e) = db_conn::crypto::adopt_old_key(c, d)
    {
        eprintln!("siesta: password key not moved: {e}");
    }
    if let Some(code) = siesta_cli::main_if_cli() {
        return code;
    }
    // ponytail: hand-rolled GUI args; fold into clap when the GUI grows options.
    // `-psn_…` is a process serial number some macOS launches still pass to app bundles.
    let target = std::env::args().skip(1).rfind(|a| a != "open" && !a.starts_with("-psn_"));
    let cwd = std::env::current_dir().expect("current dir");
    // A file argument opens (one from outside the central folder is copied into it); there are no project folders.
    let open = match target.map(|t| parse_target(&t)).map(|(p, l)| (std::path::absolute(&p).unwrap_or_else(|_| cwd.join(&p)), l)) {
        Some((p, _)) if p.is_dir() => {
            eprintln!("siesta: {} is a folder; open a .sql file, or import files from the sidebar", p.display());
            None
        }
        other => other,
    };
    // The central folder is there from the start (New File / Import put files in it).
    if let Some(dir) = config.as_deref().map(siesta_settings::collections_dir_in)
        && let Err(e) = std::fs::create_dir_all(&dir)
    {
        eprintln!("siesta: {}: {e}", dir.display());
    }
    gpui_platform::application().with_assets(gpui_kit_assets::Assets).run(move |cx: &mut App| {
        gpui_component::init(cx); // theme and fonts come from settings (Siesta::apply_settings)
        themes::register(cx);
        // Shortcuts themselves are bound by `Siesta::apply_settings` (they depend on settings).
        keymap::init(cx);
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(size(px(1440.), px(880.)), cx)),
            titlebar: Some(TitlebarOptions { title: Some("Siesta".into()), ..Default::default() }),
            ..Default::default()
        };
        let mut view = None;
        let handle = cx
            .open_window(options, |window, cx| {
                let settings = siesta_settings::Loaded::load();
                let v = cx.new(|cx| Siesta::new(open, base, settings, config, window, cx));
                v.update(cx, |this, cx| this.start_watch(window, cx));
                view = Some(v.downgrade());
                cx.new(|cx| Root::new(v, window, cx))
            })
            .unwrap();
        let main = handle.window_id();
        // Quit (Cmd+Q, menu) asks about unsaved files in the main window, from any window.
        let view = view.expect("main view");
        cx.on_action(move |_: &Quit, cx| {
            let view = view.clone();
            let asked = handle.update(cx, |_, window, cx| view.update(cx, |this, cx| this.confirm_quit(window, cx)));
            if !matches!(asked, Ok(Ok(()))) {
                cx.quit();
            }
        });
        // Closing the settings window keeps the app running.
        cx.on_window_closed(move |cx, id| {
            if id == main {
                cx.quit();
            }
        })
        .detach();
        cx.activate(true);
    });
    std::process::ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    // Not `super::*`: it brings `gpui::test`, which shadows `#[test]`.
    use super::{Siesta, parse_target};
    use gpui::{AppContext as _, Entity, TestAppContext, VisualTestContext};
    use gpui_component::Root;
    use std::path::{Path, PathBuf};

    #[test]
    fn target_with_line() {
        assert_eq!(parse_target("/no/such/q.sql:12"), (PathBuf::from("/no/such/q.sql"), Some(12)));
        assert_eq!(parse_target("/no/such/q.sql"), (PathBuf::from("/no/such/q.sql"), None));
        assert_eq!(parse_target("/no/such/q.sql:x"), (PathBuf::from("/no/such/q.sql:x"), None));
    }

    /// A config dir as the real one: three connections in `connections/` (`dev` Postgres, `my`
    /// MySQL, `live` protected) and a few files in `collections/` (the central folder).
    fn workspace() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let r = dir.path();
        // Nothing listens on port 1: a picked connection tries to load its schema and fails at once.
        std::fs::create_dir_all(r.join("connections")).unwrap();
        for (name, json) in [
            ("dev", r#"{"driver": "postgres", "url": "postgres://nobody@127.0.0.1:1/d"}"#),
            ("my", r#"{"driver": "mysql", "read_only": true, "url": "mysql://nobody@127.0.0.1:1/d"}"#),
            ("live", r#"{"driver": "postgres", "protected": true, "url": "postgres://nobody@127.0.0.1:1/p"}"#),
        ] {
            std::fs::write(r.join(format!("connections/{name}.json")), json).unwrap();
        }
        let c = r.join("collections");
        std::fs::create_dir_all(&c).unwrap();
        std::fs::write(c.join("a.sql"), "SELECT 1;\n\nSELECT 2;\n\n-- @name third\nSELECT 3;\n").unwrap();
        std::fs::write(c.join("b.sql"), "SELECT 'b';\n").unwrap();
        std::fs::write(c.join("c.sql"), "-- @connection my\nSELECT 'c';\n").unwrap();
        dir
    }

    fn open_app(cx: &mut TestAppContext, root: &Path, base: &Path, open: Option<PathBuf>) -> (Entity<Siesta>, VisualTestContext) {
        if !cx.update(|cx| cx.has_global::<gpui_component::Theme>()) {
            cx.update(gpui_component::init);
        }
        // A picked connection loads its schema on the tokio runtime (nothing listens on port 1, so
        // it fails at once); its result wakes GPUI from the tokio thread, which the deterministic
        // scheduler would otherwise report as an error at a random point.
        cx.executor().allow_parking();
        let mut view = None;
        let window = cx.update(|cx| {
            cx.open_window(Default::default(), |window, cx| {
                let settings = siesta_settings::Loaded::load_from(None);
                let v = cx.new(|cx| Siesta::new(open.map(|p| (p, None)), Some(base.to_path_buf()), settings, Some(root.to_path_buf()), window, cx));
                view = Some(v.clone());
                cx.new(|cx| Root::new(v, window, cx))
            })
            .unwrap()
        });
        (view.unwrap(), VisualTestContext::from_window(window.into(), cx))
    }

    fn cursor_line(app: &Entity<Siesta>, cx: &mut VisualTestContext) -> u32 {
        cx.update(|_, cx| app.read(cx).doc().unwrap().editor.read(cx).cursor_position().line)
    }

    #[gpui::test]
    fn active_statement_follows_the_cursor(cx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let (app, mut cx) = open_app(cx, ws.path(), base.path(), Some(ws.path().join("collections/a.sql")));
        let active = |app: &Entity<Siesta>, cx: &mut VisualTestContext| {
            cx.update(|_, cx| app.read(cx).doc().unwrap().active_statement().map(|s| s.line))
        };
        assert_eq!(active(&app, &mut cx), Some(1));
        cx.update(|window, cx| {
            app.update(cx, |this, cx| this.docs[this.current.unwrap()].editor.update(cx, |s, cx| s.set_cursor_position(gpui_component::input::Position::new(5, 3), window, cx)))
        });
        cx.run_until_parked();
        assert_eq!(active(&app, &mut cx), Some(6)); // the `@name third` statement starts on line 6
        // Between statements (a blank line) the previous one stays active.
        cx.update(|window, cx| {
            app.update(cx, |this, cx| this.docs[this.current.unwrap()].editor.update(cx, |s, cx| s.set_cursor_position(gpui_component::input::Position::new(1, 0), window, cx)))
        });
        cx.run_until_parked();
        assert_eq!(active(&app, &mut cx), Some(1));
    }

    fn done(text: &str, cols: &[(&str, &str)], rows: Vec<Vec<db_exec::Value>>, has_more: bool) -> crate::results::Done {
        crate::results::Done {
            text: text.into(),
            bound: None,
            kind: sql_split::Kind::Query,
            page: db_exec::Page::default(),
            range: None,
            conn: "dev".into(),
            database: None,
            color: None,
            driver: db_conn::Driver::Postgres,
            result: Ok(db_exec::Outcome {
                columns: cols.iter().map(|(n, t)| db_exec::Column { name: n.to_string(), type_name: t.to_string() }).collect(),
                rows,
                wrapped: true,
                has_more,
                truncated: false,
                rows_affected: None,
                notices: vec![],
                executed_sql: text.into(),
                params: vec![],
                in_transaction: false,
                duration: std::time::Duration::from_millis(5),
                raw: None,
            }),
            plan: None,
        }
    }

    /// Cursor to (0-based) `line`, then let the panel load what it shows; the table's statement.
    fn shown_at(app: &Entity<Siesta>, cx: &mut VisualTestContext, line: u32) -> Option<String> {
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.docs[this.current.unwrap()].editor.update(cx, |s, cx| s.set_cursor_position(gpui_component::input::Position::new(line, 0), window, cx));
            })
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.sync_results(window, cx);
                this.ui.table.read(cx).delegate().done.as_ref().map(|d| d.text.clone())
            })
        })
    }

    #[gpui::test]
    fn a_result_that_cannot_run_again_exports_its_fetched_rows(cx: &mut TestAppContext) {
        use db_exec::Value::Int;
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let (app, mut cx) = open_app(cx, ws.path(), base.path(), Some(a.clone()));
        let target = base.path().join("out.csv");
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                // `DELETE … RETURNING`: running it again would delete again.
                let result = crate::results::Done { kind: sql_split::Kind::Other, ..done("SELECT 1", &[("id", "int4")], vec![vec![Int(7)]], false) };
                let key = (a.clone(), "SELECT 1".to_string());
                this.store.put(key.clone(), result);
                let result = this.store.entries[&key].done.clone().unwrap();
                assert!(!crate::export::runs_again(&result));
                this.export_to(key.clone(), result, db_exec::ExportFormat::Csv, target.clone(), window, cx);
                assert!(this.store.entries[&key].running.is_none(), "nothing runs");
            })
        });
        cx.run_until_parked();
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "id\r\n7\r\n");
    }

    #[gpui::test]
    fn explain_opens_in_plan_and_a_later_select_in_the_table(cx: &mut TestAppContext) {
        use crate::results::Tab;
        use db_exec::Value::Text;
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let (app, mut cx) = open_app(cx, ws.path(), base.path(), Some(a.clone()));
        let conn = db_conn::Connection {
            name: "dev".into(),
            driver: db_conn::Driver::Postgres,
            url: Some("postgres://nobody@127.0.0.1:1/none".into()),
            host: None,
            socket: None,
            port: None,
            ssh: None,
            database: None,
            user: None,
            password: None,
            password_enc: None,
            ssl: Default::default(),
            read_only: false,
            protected: false,
            schema: None,
            init_sql: None,
            color: None,
            statement_timeout_ms: None, manual_commit: false,
        };
        let stmt = |text: &str, kind| crate::runner::Stmt { text: text.into(), kind, page: Default::default(), range: None, fresh: true, bound: None };
        let outcome = |text: &str, cols: &[(&str, &str)], rows| done(text, cols, rows, false).result.unwrap();
        let plan_rows = vec![vec![Text("Seq Scan on t  (cost=0.00..1.01 rows=1 width=4)".into())]];
        let run = |text: &str, kind, o: db_exec::Outcome, app: &Entity<Siesta>, cx: &mut VisualTestContext| {
            let key = (a.clone(), text.to_string());
            let report = crate::runner::Report { results: vec![Ok(o)], in_tx: false, live: true, skipped: false };
            cx.update(|window, cx| {
                app.update(cx, |this, cx| {
                    this.store.entries.entry(key.clone()).or_default().plan_folded.insert(3);
                    this.finish(a.clone(), "dev".into(), conn.clone(), vec![stmt(text, kind)], vec![key.clone()], report, window, cx);
                    let e = &this.store.entries[&key];
                    (e.tab, e.done.as_ref().unwrap().plan.is_some(), e.plan_folded.len())
                })
            })
        };
        let o = outcome("EXPLAIN SELECT 1", &[("QUERY PLAN", "text")], plan_rows);
        assert_eq!(run("EXPLAIN SELECT 1", sql_split::Kind::Read, o, &app, &mut cx), (Tab::Plan, true, 0));
        // Plan is not a view: nothing is remembered, and the render shows the tab.
        cx.update(|_, cx| assert!(app.read(cx).store.views.is_empty()));
        // The panel falls back to the table when the plan is gone.
        let o = outcome("SELECT 1", &[("a", "int4")], vec![vec![db_exec::Value::Int(1)]]);
        assert_eq!(run("SELECT 1", sql_split::Kind::Query, o, &app, &mut cx), (Tab::Result, false, 0));
        cx.update(|_, cx| {
            app.update(cx, |this, _| {
                let k = (a.clone(), "SELECT 1".to_string());
                this.store.entries.get_mut(&k).unwrap().tab = Tab::Plan;
            })
        });
        cx.run_until_parked();
    }

    /// A deep plan in a narrow panel: every label stays visible, the columns wrap under it.
    #[gpui::test]
    fn plan_labels_fit_a_narrow_panel(cx: &mut TestAppContext) {
        use gpui::{px, size};
        use crate::results::Tab;
        use db_exec::Value::Text;
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let (app, mut cx) = open_app(cx, ws.path(), base.path(), Some(a.clone()));
        const DEPTH: usize = 16;
        let rows = (0..DEPTH)
            .map(|i| {
                let (pad, arrow) = if i == 0 { (0, "") } else { (i * 6 - 4, "->  ") };
                vec![Text(format!("{}{arrow}Seq Scan on realty r  (cost=0.00..9.00 rows=1 width=4) (actual time=0.010..1.200 rows=1 loops=1)", " ".repeat(pad)).into())]
            })
            .collect();
        let mut d = done("EXPLAIN ANALYZE SELECT 1", &[("QUERY PLAN", "text")], rows, false);
        let plan = db_exec::plan::parse(&d.text, sql_split::Dialect::Postgres, d.outcome().unwrap()).expect("plan");
        assert_eq!(plan.nodes.last().unwrap().depth, DEPTH - 1);
        d.plan = Some(std::sync::Arc::new(plan));
        d.text = "SELECT 1".into();
        let key = (a.clone(), "SELECT 1".to_string());
        cx.update(|_, cx| {
            app.update(cx, |this, _| {
                this.store.put(key.clone(), d);
                this.store.entries.get_mut(&key).unwrap().tab = Tab::Plan;
            })
        });
        assert_eq!(shown_at(&app, &mut cx, 0).as_deref(), Some("SELECT 1"));
        let mut wrapped = Vec::new();
        for w in [900., 2400.] {
            cx.simulate_resize(size(px(w), px(1600.)));
            cx.run_until_parked();
            let mut under = 0;
            for i in 0..DEPTH {
                let label = cx.debug_bounds(Box::leak(format!("plan-label-{i}").into_boxed_str())).unwrap();
                let metrics = cx.debug_bounds(Box::leak(format!("plan-metrics-{i}").into_boxed_str())).unwrap();
                assert!(label.size.width >= px(60.), "{w}: label {i} is {:?}", label.size);
                assert!(label.right() <= metrics.left() || label.bottom() <= metrics.top(), "{w}: {i} overlaps: {label:?} {metrics:?}");
                under += usize::from(label.bottom() <= metrics.top());
            }
            wrapped.push(under);
        }
        assert!(wrapped[0] > 0 && wrapped[1] == 0, "{wrapped:?}");
    }

    #[gpui::test]
    fn plan_tab_folds_and_renders(cx: &mut TestAppContext) {
        use crate::results::Tab;
        use db_exec::Value::Text;
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let (app, mut cx) = open_app(cx, ws.path(), base.path(), Some(a.clone()));
        let lines = [
            "Nested Loop  (cost=0.00..9.00 rows=1 width=4) (actual time=0.010..1.200 rows=500 loops=1)",
            "  ->  Seq Scan on t  (cost=0.00..1.00 rows=1 width=4) (actual time=0.005..0.300 rows=1 loops=1)",
            "        Filter: (id > 0)",
            "  ->  Index Scan using u_pkey on u  (cost=0.00..8.00 rows=1 width=4) (actual time=0.001..0.002 rows=1 loops=500)",
            "Planning Time: 0.100 ms",
            "Execution Time: 1.300 ms",
        ];
        let rows = lines.iter().map(|l| vec![Text((*l).into())]).collect();
        let mut d = done("EXPLAIN ANALYZE SELECT 1", &[("QUERY PLAN", "text")], rows, false);
        let plan = db_exec::plan::parse(&d.text, sql_split::Dialect::Postgres, d.outcome().unwrap()).expect("plan");
        assert!(plan.has_children(0));
        d.plan = Some(std::sync::Arc::new(plan));
        d.text = "SELECT 1".into();
        let key = (a.clone(), "SELECT 1".to_string());
        cx.update(|_, cx| {
            app.update(cx, |this, _| {
                this.store.put(key.clone(), d);
                this.store.entries.get_mut(&key).unwrap().tab = Tab::Plan;
            })
        });
        assert_eq!(shown_at(&app, &mut cx, 0).as_deref(), Some("SELECT 1"));
        cx.run_until_parked();
        let visible = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                let this = app.read(cx);
                let e = &this.store.entries[&key];
                (e.plan_folded.clone(), e.done.as_ref().and_then(|d| d.plan.as_ref()).map_or(0, |p| p.visible(&e.plan_folded).len()))
            })
        };
        cx.update(|_, cx| app.update(cx, |this, cx| this.toggle_plan_node(0, cx)));
        cx.run_until_parked();
        let (folded, n) = visible(&mut cx);
        assert!(folded.contains(&0));
        assert_eq!(n, 1);
        cx.update(|_, cx| app.update(cx, |this, cx| this.fold_plan(false, cx)));
        assert!(visible(&mut cx).0.is_empty());
        cx.update(|_, cx| app.update(cx, |this, cx| this.fold_plan(true, cx)));
        assert_eq!(visible(&mut cx).1, 1);
        // A new result for the key resets the folds.
        let (conn, stmt) = (
            db_conn::Connection { name: "dev".into(), driver: db_conn::Driver::Postgres, url: Some("postgres://nobody@127.0.0.1:1/none".into()), host: None, socket: None, port: None, ssh: None, database: None, user: None, password: None, password_enc: None, ssl: Default::default(), read_only: false, protected: false, schema: None, init_sql: None, color: None, statement_timeout_ms: None, manual_commit: false },
            crate::runner::Stmt { text: "SELECT 1".into(), kind: sql_split::Kind::Query, page: Default::default(), range: None, fresh: true, bound: None },
        );
        let o = done("SELECT 1", &[("a", "int4")], vec![vec![db_exec::Value::Int(1)]], false).result.unwrap();
        let report = crate::runner::Report { results: vec![Ok(o)], in_tx: false, live: true, skipped: false };
        cx.update(|window, cx| app.update(cx, |this, cx| this.finish(a.clone(), "dev".into(), conn, vec![stmt], vec![key.clone()], report, window, cx)));
        assert!(visible(&mut cx).0.is_empty());
    }

    #[gpui::test]
    fn result_follows_the_cursor(cx: &mut TestAppContext) {
        use db_exec::Value::Int;
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let (app, mut cx) = open_app(cx, ws.path(), base.path(), Some(a.clone()));
        cx.update(|_, cx| {
            app.update(cx, |this, _| {
                this.store.put((a.clone(), "SELECT 1".into()), done("SELECT 1", &[("a", "int4")], vec![vec![Int(1)]], false));
                this.store.put((a.clone(), "SELECT 2".into()), done("SELECT 2", &[("b", "int4")], vec![vec![Int(2)], vec![Int(3)]], false));
            })
        });
        assert_eq!(shown_at(&app, &mut cx, 0).as_deref(), Some("SELECT 1"));
        assert_eq!(shown_at(&app, &mut cx, 2).as_deref(), Some("SELECT 2"));
        let rows = cx.update(|_, cx| app.read(cx).ui.table.read(cx).delegate().order.len());
        assert_eq!(rows, 2);
        // `SELECT 3` was never run: nothing to show. Back on the first one, its result is back.
        assert_eq!(shown_at(&app, &mut cx, 5), None);
        assert_eq!(shown_at(&app, &mut cx, 0).as_deref(), Some("SELECT 1"));
        // The sidebar counts rows per statement.
        let status = |line: usize, cx: &mut VisualTestContext| cx.update(|_, cx| app.read(cx).statement_status(&a, line, cx));
        assert_eq!(status(3, &mut cx), Some(("2".to_string(), false)));
        assert_eq!(status(6, &mut cx), None);
        // Pin keeps the first result while the cursor moves.
        cx.update(|_, cx| app.update(cx, |this, cx| this.ui.pinned = this.active_key(cx)));
        assert_eq!(shown_at(&app, &mut cx, 2).as_deref(), Some("SELECT 1"));
    }

    #[gpui::test]
    fn popup_shows_formatted_json_and_the_row_as_json(cx: &mut TestAppContext) {
        use db_exec::Value::{Int, Json, Text};
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let (app, mut cx) = open_app(cx, ws.path(), base.path(), Some(a.clone()));
        let doc = serde_json::json!({"tags": ["x", "y"], "n": {"k": null}});
        let rows = vec![vec![Int(1), Json(doc.clone()), Text("{\"t\":1}".into())], vec![Int(2), Json(serde_json::json!([1])), Text("plain".into())]];
        cx.update(|_, cx| app.update(cx, |this, _| this.store.put((a.clone(), "SELECT 1".into()), done("SELECT 1", &[("id", "int4"), ("doc", "jsonb"), ("note", "text")], rows, false))));
        assert_eq!(shown_at(&app, &mut cx, 0).as_deref(), Some("SELECT 1"));
        let popup = |cx: &mut VisualTestContext, row: usize, col: Option<usize>| {
            cx.update(|window, cx| app.update(cx, |this, cx| this.open_popup(row, col, window, cx)));
            cx.run_until_parked();
            cx.update(|_, cx| {
                let p = app.read(cx).ui.popup.clone().unwrap();
                let p = p.read(cx);
                (p.title(), p.shown_text().to_string())
            })
        };
        let (title, text) = popup(&mut cx, 0, Some(1));
        assert_eq!(title, "doc · jsonb · row 1");
        assert_eq!(text, serde_json::to_string_pretty(&doc).unwrap());
        assert!(text.contains("\n  \"tags\": [\n    \"x\","));
        // Text that parses as JSON is formatted too; plain text stays as it is.
        assert_eq!(popup(&mut cx, 0, Some(2)).1, "{\n  \"t\": 1\n}");
        assert_eq!(popup(&mut cx, 1, Some(2)).1, "plain");
        // The whole row: a JSON object in column order.
        let (title, text) = popup(&mut cx, 0, None);
        assert_eq!(title, "Row 1");
        assert!(text.starts_with("{\n  \"id\": 1,\n  \"doc\": {\n    \"tags\": ["), "{text}");
        assert!(serde_json::from_str::<serde_json::Value>(&text).is_ok());
        // The viewer is read-only: typing into it changes nothing.
        cx.update(|window, cx| app.update(cx, |this, cx| this.open_popup(1, Some(2), window, cx)));
        cx.run_until_parked();
        let editor = cx.update(|_, cx| app.read(cx).ui.popup.clone().unwrap().read(cx).editor());
        assert!(!cx.update(|_, cx| editor.read(cx).is_editable()), "viewer is editable");
        cx.update(|window, cx| editor.update(cx, |s, cx| s.focus(window, cx)));
        cx.simulate_input("zz");
        cx.simulate_keystrokes("enter backspace");
        assert_eq!(cx.update(|_, cx| editor.read(cx).value().to_string()), "plain");
    }

    #[gpui::test]
    fn record_tab_walks_the_rows_and_opens_a_field(cx: &mut TestAppContext) {
        use crate::results::Tab;
        use db_exec::Value::{Int, Text};
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let (app, mut cx) = open_app(cx, ws.path(), base.path(), Some(a.clone()));
        let key = (a.clone(), "SELECT 1".to_string());
        let rows = vec![vec![Int(1), Text("one".into())], vec![Int(2), Text("two".into())], vec![Int(3), Text("three".into())]];
        cx.update(|_, cx| app.update(cx, |this, _| this.store.put(key.clone(), done("SELECT 1", &[("id", "int4"), ("name", "text")], rows, false))));
        assert_eq!(shown_at(&app, &mut cx, 0).as_deref(), Some("SELECT 1"));
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.store.entries.get_mut(&key).unwrap().tab = Tab::Record;
                this.ui.table.update(cx, |t, cx| t.set_selected_cell(0, 1, cx));
                window.focus(&this.ui.record_focus, cx);
                cx.notify();
            })
        });
        cx.run_until_parked();
        let row = |cx: &mut VisualTestContext| cx.update(|_, cx| app.read(cx).record_row(cx));
        assert_eq!(row(&mut cx), 0);
        // ↓ moves the table's selection too; it stops at the last row and ↑ at the first.
        cx.simulate_keystrokes("down down down");
        assert_eq!(row(&mut cx), 2);
        assert_eq!(cx.update(|_, cx| app.read(cx).ui.table.read(cx).selected_cell()), Some((2, 1)));
        cx.simulate_keystrokes("up up up up");
        assert_eq!(row(&mut cx), 0);
        cx.simulate_keystrokes("down cmd-c");
        assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()).as_deref(), Some("two"));
        // Enter opens the highlighted field in the value viewer.
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let title = cx.update(|_, cx| app.read(cx).ui.popup.clone().unwrap().read(cx).title());
        assert_eq!(title, "name · text · row 2");
    }

    #[gpui::test]
    fn record_tab_scrolls_to_the_selected_field(cx: &mut TestAppContext) {
        use crate::results::Tab;
        use db_exec::Value::Int;
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let (app, mut cx) = open_app(cx, ws.path(), base.path(), Some(a.clone()));
        let key = (a.clone(), "SELECT 1".to_string());
        let names: Vec<String> = (0..80).map(|i| format!("c{i}")).collect();
        let cols: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "int4")).collect();
        let rows = vec![(0..80).map(Int).collect()];
        cx.update(|_, cx| app.update(cx, |this, _| this.store.put(key.clone(), done("SELECT 1", &cols, rows, false))));
        assert_eq!(shown_at(&app, &mut cx, 0).as_deref(), Some("SELECT 1"));
        // The last field is selected in the table, then the Record tab opens: it is brought into view.
        cx.update(|_, cx| {
            app.update(cx, |this, cx| {
                this.ui.table.update(cx, |t, cx| t.set_selected_cell(0, 79, cx));
                this.store.entries.get_mut(&key).unwrap().tab = Tab::Record;
                cx.notify();
            })
        });
        cx.run_until_parked();
        // The list's first layout drops the request (see `record_view`); the next frame scrolls.
        cx.update(|window, _| window.refresh());
        cx.run_until_parked();
        let offset = cx.update(|_, cx| app.read(cx).ui.record_scroll.offset().y);
        assert!(offset < gpui::px(0.), "not scrolled: {offset:?}");
    }

    #[gpui::test]
    fn record_tab_in_edit_mode_opens_large_values_for_editing(cx: &mut TestAppContext) {
        use crate::edit::{Edit, State, Target};
        use crate::results::Tab;
        use db_exec::Value::{Int, Json, Text};
        use gpui_component::WindowExt as _;
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let key = (a.clone(), "SELECT 1".to_string());
        let (app, mut cx) = open_app(cx, ws.path(), base.path(), Some(a.clone()));
        let rows = vec![vec![Int(1), Text("short".into()), Json(serde_json::json!({"k": 1})), Int(7)]];
        let cols = [("id", "int4"), ("name", "text"), ("doc", "jsonb"), ("n", "int4")];
        cx.update(|_, cx| app.update(cx, |this, _| this.store.put(key.clone(), done("SELECT 1", &cols, rows, false))));
        assert_eq!(shown_at(&app, &mut cx, 0).as_deref(), Some("SELECT 1"));
        // `n` is an expression: read-only.
        let table = db_exec::SourceTable { schema: "public".into(), name: "t".into(), primary_key: vec!["id".into()] };
        let target = Target { tables: vec![table], cols: vec![Some((0, "id".into())), Some((0, "name".into())), Some((0, "doc".into())), None], keys: vec![vec![0]], note: None };
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                let id = this.store.entries[&key].id;
                this.ui.edit = Some(Edit { key: key.clone(), state: State::Ready(std::sync::Arc::new(target)), id, changes: Default::default(), error: None, saving: false, inline: None });
                this.store.entries.get_mut(&key).unwrap().tab = Tab::Record;
                window.focus(&this.ui.record_focus, cx);
                cx.notify();
            })
        });
        cx.run_until_parked();
        // (field, a dialog opened, the value viewer opened, a field opened in the table)
        let open = |cx: &mut VisualTestContext, col: usize| {
            cx.update(|window, cx| {
                window.close_all_dialogs(cx);
                app.update(cx, |this, cx| {
                    this.ui.popup = None;
                    this.ui.table.update(cx, |t, cx| t.set_selected_cell(0, col, cx));
                    window.focus(&this.ui.record_focus, cx);
                })
            });
            cx.run_until_parked();
            cx.simulate_keystrokes("enter");
            cx.run_until_parked();
            cx.update(|window, cx| {
                let this = app.read(cx);
                let (popup, inline) = (this.ui.popup.is_some(), this.ui.edit.as_ref().unwrap().inline.is_some());
                (window.has_active_dialog(cx), popup, inline)
            })
        };
        // JSON: the editing window, not the viewer.
        assert_eq!(open(&mut cx, 2), (true, false, false));
        // A short value: nothing opens here (a notice points to the Table tab).
        assert_eq!(open(&mut cx, 1), (false, false, false));
        // A read-only column: the viewer.
        assert_eq!(open(&mut cx, 3), (true, true, false));
    }

    /// In-place editing with real keys: ↑ / Tab / Enter end editing (no caret left in the old
    /// cell) and move only the table's selection; Esc drops the edit.
    #[gpui::test]
    fn in_place_editing_keys_end_editing(cx: &mut TestAppContext) {
        use crate::edit::{Edit, NewValue, State, Target};
        use db_exec::Value::{Int, Text};
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let key = (a.clone(), "SELECT 1".to_string());
        let (app, mut cx) = open_app(cx, ws.path(), base.path(), Some(a.clone()));
        let rows = (1..=3).map(|i| vec![Int(i), Text(format!("n{i}"))]).collect();
        cx.update(|_, cx| app.update(cx, |this, _| this.store.put(key.clone(), done("SELECT 1", &[("id", "int4"), ("name", "text")], rows, false))));
        assert_eq!(shown_at(&app, &mut cx, 0).as_deref(), Some("SELECT 1"));
        let table = db_exec::SourceTable { schema: "public".into(), name: "t".into(), primary_key: vec!["id".into()] };
        let target = Target { tables: vec![table], cols: vec![Some((0, "id".into())), Some((0, "name".into()))], keys: vec![vec![0]], note: None };
        cx.update(|_, cx| {
            app.update(cx, |this, _| {
                let id = this.store.entries[&key].id;
                this.ui.edit = Some(Edit { key: key.clone(), state: State::Ready(std::sync::Arc::new(target)), id, changes: Default::default(), error: None, saving: false, inline: None });
            })
        });
        let edit = |cx: &mut VisualTestContext, r: usize, c: usize| {
            cx.update(|window, cx| {
                app.update(cx, |this, cx| {
                    this.ui.table.update(cx, |t, cx| t.set_selected_cell(r, c, cx));
                    this.edit_cell(r, c, window, cx);
                })
            });
            cx.run_until_parked();
            assert!(cx.update(|_, cx| app.read(cx).ui.edit.as_ref().unwrap().inline.is_some()), "field open at {r},{c}");
        };
        let state = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                let this = app.read(cx);
                let e = this.ui.edit.as_ref().unwrap();
                (e.inline.is_some(), this.ui.table.read(cx).selected_cell(), e.changes.clone())
            })
        };
        // ↑ / ↓ / Tab do nothing while the field is open: no other cell is reached by keys.
        edit(&mut cx, 1, 1);
        cx.simulate_keystrokes("up down tab shift-tab");
        assert!(state(&mut cx).0);
        assert_eq!(state(&mut cx).1, Some((1, 1)));
        // Enter keeps the typed value and closes the field on the same cell.
        cx.simulate_input("X");
        // Tab typed nothing: the field has just what was typed.
        let typed = cx.update(|_, cx| app.read(cx).ui.edit.as_ref().unwrap().inline.as_ref().unwrap().input.read(cx).value().to_string());
        assert_eq!(typed, "X");
        cx.simulate_keystrokes("enter");
        let (open, selected, changes) = state(&mut cx);
        assert_eq!((open, selected), (false, Some((1, 1))));
        assert_eq!(changes.get(&(1, 1)), Some(&Some(NewValue::Text("X".into()))));
        // Esc drops what was typed.
        edit(&mut cx, 2, 1);
        cx.simulate_input("Y");
        cx.simulate_keystrokes("escape");
        let (open, _, changes) = state(&mut cx);
        assert!(!open && !changes.contains_key(&(2, 1)));
        // Selecting another cell (a click) keeps the value and closes the field.
        edit(&mut cx, 0, 1);
        cx.simulate_input("Z");
        cx.update(|_, cx| app.update(cx, |this, cx| this.ui.table.update(cx, |t, cx| t.set_selected_cell(2, 0, cx))));
        cx.run_until_parked();
        let (open, _, changes) = state(&mut cx);
        assert!(!open, "the field closes when another cell is selected");
        assert_eq!(changes.get(&(0, 1)), Some(&Some(NewValue::Text("Z".into()))));
    }

    #[gpui::test]
    fn sort_clicks_and_filters_become_the_page(cx: &mut TestAppContext) {
        use db_exec::Value::Int;
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let key = (a.clone(), "SELECT 1".to_string());
        let (app, mut cx) = open_app(cx, ws.path(), base.path(), Some(a.clone()));
        cx.update(|_, cx| app.update(cx, |this, _| this.store.put(key.clone(), done("SELECT 1", &[("a", "int4"), ("b", "int4")], vec![vec![Int(1), Int(2)]; 3], true))));
        assert_eq!(shown_at(&app, &mut cx, 0).as_deref(), Some("SELECT 1"));
        // No connection is picked, so nothing is sent; the page that would be asked for is what counts.
        let page = |cx: &mut VisualTestContext| cx.update(|_, cx| app.read(cx).store.entries[&key].page.clone());
        let click = |col: &str, shift: bool, cx: &mut VisualTestContext| {
            let col = col.to_string();
            cx.update(|window, cx| app.update(cx, |this, cx| this.sort_by(col, shift, window, cx)))
        };
        click("a", false, &mut cx);
        assert_eq!(page(&mut cx).sort, [("a".to_string(), false)]);
        click("a", false, &mut cx);
        assert_eq!(page(&mut cx).sort, [("a".to_string(), true)]);
        click("b", true, &mut cx);
        assert_eq!(page(&mut cx).sort, [("a".to_string(), true), ("b".to_string(), false)]);
        click("a", false, &mut cx); // a plain click works on that column alone: desc → none
        assert_eq!(page(&mut cx).sort, []);
        // Next page: offset by one page size; the first page has no previous one.
        cx.update(|window, cx| app.update(cx, |this, cx| this.step_page(false, window, cx)));
        assert_eq!(page(&mut cx).offset, 0);
        cx.update(|window, cx| app.update(cx, |this, cx| this.step_page(true, window, cx)));
        assert_eq!(page(&mut cx).offset, 100);
        // Filter fields: Enter applies them as (column, text); a sort resets to the first page.
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.toggle_filters(window, cx);
                this.sync_results(window, cx);
                let inputs = this.ui.table.read(cx).delegate().filters.clone();
                assert_eq!(inputs.len(), 2);
                inputs[1].update(cx, |s, cx| s.set_value(">10", window, cx));
                this.apply_filters(window, cx);
            })
        });
        let p = page(&mut cx);
        assert_eq!((p.filters, p.offset), ([("b".to_string(), ">10".to_string())].to_vec(), 0));
    }

    #[gpui::test]
    fn alt_down_and_up_step_between_statements(cx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let (app, mut cx) = open_app(cx, ws.path(), base.path(), Some(ws.path().join("collections/a.sql")));
        assert_eq!(cursor_line(&app, &mut cx), 0);
        for want in [2, 5] {
            cx.update(|window, cx| app.update(cx, |this, cx| this.step_statement(true, window, cx)));
            assert_eq!(cursor_line(&app, &mut cx), want);
        }
        // No next statement: the cursor stays.
        cx.update(|window, cx| app.update(cx, |this, cx| this.step_statement(true, window, cx)));
        assert_eq!(cursor_line(&app, &mut cx), 5);
        cx.update(|window, cx| app.update(cx, |this, cx| this.step_statement(false, window, cx)));
        assert_eq!(cursor_line(&app, &mut cx), 2);
    }

    #[gpui::test]
    fn clicking_a_statement_in_the_tree_moves_the_cursor(cx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let (app, mut cx) = open_app(cx, ws.path(), base.path(), Some(ws.path().join("collections/b.sql")));
        let a = ws.path().join("collections/a.sql");
        // The file expands into its statements: `@name` or the first line.
        let rows = cx.update(|_, cx| {
            app.update(cx, |this, _| {
                this.expanded.insert(a.clone());
                this.build_rows("")
            })
        });
        let statements: Vec<(usize, String)> = rows
            .iter()
            .filter_map(|r| match r {
                crate::sidebar::Row::Statement { path, line, label, .. } if *path == a => Some((*line, label.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(statements, [(1, "SELECT 1".to_string()), (3, "SELECT 2".to_string()), (6, "third".to_string())]);
        // A click on the third one opens the file and puts the cursor on its line (a double click would also run it).
        cx.update(|window, cx| app.update(cx, |this, cx| this.click_statement(a.clone(), 6, 1, window, cx)));
        cx.run_until_parked();
        assert_eq!(cx.update(|_, cx| app.read(cx).doc().unwrap().path.as_ref().clone()), a);
        assert_eq!(cursor_line(&app, &mut cx), 5);
        assert_eq!(cx.update(|_, cx| app.read(cx).doc().unwrap().active_statement().map(|s| s.line)), Some(6));
    }

    #[gpui::test]
    fn es_files_split_as_requests_and_take_only_elasticsearch_connections(tcx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        std::fs::write(ws.path().join("connections/es.json"), r#"{"driver": "elasticsearch", "url": "http://127.0.0.1:1"}"#).unwrap();
        let q = ws.path().join("collections/q.es");
        std::fs::write(&q, "GET /logs/_search\n{\"query\": {\"match_all\": {}}}\n").unwrap();
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(q.clone()));
        let state = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                let this = app.read(cx);
                let d = this.doc().unwrap();
                (d.dialect, d.file.statements.iter().map(|s| s.kind).collect::<Vec<_>>(), d.connection_mismatch(), this.connection_of(&q).err(), d.editor.read(cx).value().to_string())
            })
        };
        let (dialect, kinds, ..) = state(&mut cx);
        assert_eq!((dialect, kinds), (sql_split::Dialect::Elastic, vec![sql_split::Kind::Query]));
        cx.update(|window, cx| app.update(cx, |this, cx| this.select_connection(Some("es".into()), window, cx)));
        let (dialect, _, mismatch, err, text) = state(&mut cx);
        assert_eq!((dialect, mismatch, err), (sql_split::Dialect::Elastic, None, None));
        assert!(text.starts_with("# @connection es\nGET /logs/_search"), "{text}");
        // A SQL connection on an `.es` file: the dialect stays, running is refused.
        cx.update(|window, cx| app.update(cx, |this, cx| this.select_connection(Some("dev".into()), window, cx)));
        let (dialect, _, mismatch, err, _) = state(&mut cx);
        assert_eq!((dialect, mismatch), (sql_split::Dialect::Elastic, Some(".es files run on Elasticsearch connections")));
        assert!(err.unwrap().contains("can't run this file"));
        // The DB tab inserts a search, without `;`.
        cx.update(|window, cx| app.update(cx, |this, cx| assert!(this.insert_select("indices", "logs", window, cx))));
        assert!(state(&mut cx).4.ends_with("{\"query\": {\"match_all\": {}}}\n\nGET /logs/_search\n"), "{:?}", state(&mut cx).4);
    }

    #[gpui::test]
    fn mongo_files_split_as_calls_and_take_only_mongodb_connections(tcx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        std::fs::write(ws.path().join("connections/mg.json"), r#"{"driver": "mongodb", "url": "mongodb://127.0.0.1:1/shop"}"#).unwrap();
        let q = ws.path().join("collections/q.mongodb.js");
        std::fs::write(&q, "db.orders.find({status: 'new'})\n  .sort({at: -1})\ndb.orders.deleteMany({})\n").unwrap();
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(q.clone()));
        let state = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                let this = app.read(cx);
                let d = this.doc().unwrap();
                (d.dialect, d.file.statements.iter().map(|s| s.kind).collect::<Vec<_>>(), d.connection_mismatch(), this.connection_of(&q).err(), d.editor.read(cx).value().to_string())
            })
        };
        let (dialect, kinds, ..) = state(&mut cx);
        assert_eq!((dialect, kinds), (sql_split::Dialect::Mongo, vec![sql_split::Kind::Query, sql_split::Kind::Other]));
        cx.update(|window, cx| app.update(cx, |this, cx| this.select_connection(Some("mg".into()), window, cx)));
        let (dialect, _, mismatch, err, text) = state(&mut cx);
        assert_eq!((dialect, mismatch, err), (sql_split::Dialect::Mongo, None, None));
        assert!(text.starts_with("// @connection mg\ndb.orders.find"), "{text}");
        cx.update(|window, cx| app.update(cx, |this, cx| this.select_connection(Some("dev".into()), window, cx)));
        let (_, _, mismatch, err, _) = state(&mut cx);
        assert_eq!(mismatch, Some(".mongodb.js files run on MongoDB connections"));
        assert!(err.unwrap().contains("can't run this file"));
        // The DB tab inserts a find below the statement under the cursor, without `;`.
        cx.update(|window, cx| app.update(cx, |this, cx| assert!(this.insert_select("shop", "my orders", window, cx))));
        assert!(state(&mut cx).4.ends_with(".sort({at: -1})\n\ndb.getCollection(\"my orders\").find({})\ndb.orders.deleteMany({})\n"), "{:?}", state(&mut cx).4);
        assert_eq!(state(&mut cx).1.len(), 3);
    }

    #[gpui::test]
    fn picking_writes_the_connection_into_the_file(tcx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let (a, b, c) = (ws.path().join("collections/a.sql"), ws.path().join("collections/b.sql"), ws.path().join("collections/c.sql"));
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        let conn = |app: &Entity<Siesta>, cx: &mut VisualTestContext, p: &Path| -> (Option<String>, sql_split::Dialect, String, bool) {
            cx.update(|_, cx| {
                let d = app.read(cx).docs.iter().find(|d| *d.path == p).unwrap();
                (d.connection().map(str::to_string), d.dialect, d.editor.read(cx).value().to_string(), d.dirty)
            })
        };
        // Nothing picked: no connection, default dialect.
        assert_eq!(conn(&app, &mut cx, &a).0, None);
        cx.update(|window, cx| app.update(cx, |this, cx| this.select_connection(Some("dev".into()), window, cx)));
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.open(b.clone(), None, window, cx);
                this.select_connection(Some("my".into()), window, cx);
                this.open(c.clone(), None, window, cx);
                // c.sql names `my` already: the pick rewrites its line, no question asked.
                this.select_connection(Some("dev".into()), window, cx);
            })
        });
        // The pick is the file's first line, an unsaved edit, as Respite writes `# @env`.
        let (name, dialect, text, dirty) = conn(&app, &mut cx, &a);
        assert_eq!((name.as_deref(), dialect, dirty), (Some("dev"), sql_split::Dialect::Postgres, true));
        assert!(text.starts_with("-- @connection dev\nSELECT 1;"), "{text}");
        assert_eq!(conn(&app, &mut cx, &b).1, sql_split::Dialect::MySql); // the dialect follows the driver
        assert_eq!(conn(&app, &mut cx, &c).2, "-- @connection dev\nSELECT 'c';\n");
        // Saved, it travels with the file: a restart (nothing about connections in state.json) has it.
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                for ix in 0..this.docs.len() {
                    assert!(this.save_doc(ix, window, cx));
                }
                this.remember(cx);
            })
        });
        assert!(std::fs::read_to_string(&b).unwrap().starts_with("-- @connection my\n"));
        assert_eq!(siesta_workspace::load_state(base.path()).open.len(), 3);
        assert!(!std::fs::read_to_string(base.path().join("state.json")).unwrap().contains("connections"));
        let (again, mut cx2) = open_app(tcx, ws.path(), base.path(), None);
        assert_eq!(conn(&again, &mut cx2, &a).0.as_deref(), Some("dev"));
        assert_eq!(conn(&again, &mut cx2, &b).0.as_deref(), Some("my"));
        // A file's connection reads its schema in the background right away (nothing was run).
        let loading = cx2.update(|_, cx| {
            let this = again.read(cx);
            let key = this.docs.iter().find(|d| *d.path == a).unwrap().schema_key().unwrap();
            this.schemas.borrow().loading.contains(&key)
        });
        assert!(loading);
    }

    #[gpui::test]
    fn database_precedence_session_key_schema_key_and_directive_rewrite(tcx: &mut TestAppContext) {
        use crate::runner::Slot;
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        // (database(), shown database, session key's database, schema key)
        let st = |app: &Entity<Siesta>, cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                let this = app.read(cx);
                let d = this.doc().unwrap();
                (d.database().map(str::to_string), d.shown_database(), this.connection_of(&a).unwrap().1.database, d.schema_key().unwrap())
            })
        };
        let select = |cx: &mut VisualTestContext, db: Option<&str>| cx.update(|window, cx| app.update(cx, |this, cx| this.select_database(db.map(Into::into), window, cx)));
        let connect = |cx: &mut VisualTestContext, n: &str| cx.update(|window, cx| app.update(cx, |this, cx| this.select_connection(Some(n.into()), window, cx)));
        let text = |cx: &mut VisualTestContext| text_of(&app, cx);
        connect(&mut cx, "dev");
        let (_, default_db, _, default_key) = st(&app, &mut cx);
        // No choice: the connection's default.
        assert_eq!(st(&app, &mut cx).0, None);

        // A pick writes `-- @database` right after `-- @connection`; it changes the session key and the schema cache key.
        select(&mut cx, Some("app"));
        let (pick, shown, session_db, key_app) = st(&app, &mut cx);
        assert_eq!((pick.as_deref(), shown.as_deref(), session_db.as_deref()), (Some("app"), Some("app"), Some("app")));
        assert_ne!(key_app, default_key);
        assert!(text(&mut cx).starts_with("-- @connection dev\n-- @database app\nSELECT 1;"));
        // Switching closes the session of the old database (nothing in a transaction: no question).
        cx.update(|_, cx| app.update(cx, |this, _| _ = this.slots.insert((a.clone(), "dev".into(), Some("app".into())), Slot::new())));
        select(&mut cx, Some("other"));
        let (_, _, session_db, key_other) = st(&app, &mut cx);
        assert_eq!(session_db.as_deref(), Some("other"));
        assert!(key_other != key_app && key_other != default_key);
        assert!(cx.update(|_, cx| app.read(cx).slots.keys().all(|(_, _, db)| db.as_deref() != Some("app"))));
        // A transaction in the old session is asked about first.
        cx.update(|_, cx| {
            app.update(cx, |this, _| {
                let mut slot = Slot::new();
                slot.in_tx = true;
                this.slots.insert((a.clone(), "dev".into(), Some("other".into())), slot);
            })
        });
        select(&mut cx, Some("app"));
        assert!(cx.pending_prompt().unwrap().0.contains("open transaction"));
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert_eq!(st(&app, &mut cx).0.as_deref(), Some("other"));
        // "Default" removes the line.
        cx.update(|_, cx| app.update(cx, |this, _| _ = this.slots.remove(&(a.clone(), "dev".into(), Some("other".into())))));
        select(&mut cx, None);
        let (pick, shown, _, key) = st(&app, &mut cx);
        assert_eq!((pick, shown, key), (None, default_db, default_key));
        assert!(text(&mut cx).starts_with("-- @connection dev\nSELECT 1;"));

        // A typed `-- @database` is the choice too.
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.doc().unwrap().editor.update(cx, |s, cx| s.set_value("-- @connection dev\n-- @database fromfile\nSELECT 1;\n", window, cx));
                this.docs[0].reparse(cx);
            })
        });
        assert_eq!(st(&app, &mut cx).2.as_deref(), Some("fromfile"));
        // Another connection drops the database line: it starts from its own default.
        connect(&mut cx, "my");
        assert_eq!((st(&app, &mut cx).0, text(&mut cx)), (None, "-- @connection my\nSELECT 1;\n".to_string()));
        // "No connection" removes the connection line; undo brings the last edit back.
        cx.update(|window, cx| app.update(cx, |this, cx| this.select_connection(None, window, cx)));
        assert_eq!(text(&mut cx), "SELECT 1;\n");
        assert!(cx.update(|_, cx| app.read(cx).doc().unwrap().connection().is_none()));
    }

    #[gpui::test]
    fn the_picker_follows_a_typed_connection_line(tcx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(ws.path().join("collections/a.sql")));
        let name = |cx: &mut VisualTestContext| cx.update(|_, cx| app.read(cx).doc().unwrap().connection().map(str::to_string));
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.doc().unwrap().editor.update(cx, |s, cx| s.set_value("-- @connection my\nSELECT 1;\n", window, cx));
                this.docs[0].reparse(cx);
            })
        });
        assert_eq!(name(&mut cx).as_deref(), Some("my"));
        // Picking the protected one asks nothing here: the run asks (see the protected test); the line just changes.
        cx.update(|window, cx| app.update(cx, |this, cx| this.select_connection(Some("live".into()), window, cx)));
        assert!(cx.pending_prompt().is_none());
        assert_eq!((name(&mut cx).as_deref(), text_of(&app, &mut cx).as_str()), (Some("live"), "-- @connection live\nSELECT 1;\n"));
    }

    #[gpui::test]
    fn protected_run_asks_once_and_paging_does_not(tcx: &mut TestAppContext) {
        use db_exec::Value::Int;
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        let run = |cx: &mut VisualTestContext| cx.update(|window, cx| app.update(cx, |this, cx| this.run_current(window, cx)));
        let ran = |cx: &mut VisualTestContext| cx.update(|_, cx| app.read(cx).store.last.is_some());
        // A dev connection runs a plain SELECT without asking.
        cx.update(|window, cx| app.update(cx, |this, cx| this.select_connection(Some("dev".into()), window, cx)));
        run(&mut cx);
        assert!(!cx.has_pending_prompt() && ran(&mut cx));
        cx.update(|_, cx| app.update(cx, |this, _| this.store.last = None));

        // A protected one runs a SELECT without asking, but asks for an UPDATE; Cancel runs nothing.
        cx.update(|window, cx| app.update(cx, |this, cx| this.select_connection(Some("live".into()), window, cx)));
        run(&mut cx);
        assert!(!cx.has_pending_prompt() && ran(&mut cx));
        cx.update(|_, cx| app.update(cx, |this, _| this.store.last = None));
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                // The pick is the file's first line, so the new text keeps it.
                this.doc().unwrap().editor.update(cx, |s, cx| s.set_value("-- @connection live\nUPDATE t SET a = 1", window, cx));
                this.docs[0].reparse(cx);
            })
        });
        run(&mut cx);
        assert!(cx.has_pending_prompt());
        assert!(cx.pending_prompt().unwrap().0.contains("PROTECTED live"));
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert!(!ran(&mut cx));
        run(&mut cx);
        cx.simulate_prompt_answer("Run");
        cx.run_until_parked();
        assert!(ran(&mut cx));

        // Paging, sorting and filtering re-run the confirmed result: no second question.
        let key = (a.clone(), "SELECT 9".to_string());
        cx.update(|_, cx| app.update(cx, |this, _| this.store.put(key.clone(), done("SELECT 9", &[("a", "int4")], vec![vec![Int(1)]; 3], true))));
        cx.update(|_, cx| app.update(cx, |this, _| this.ui.pinned = Some(key.clone())));
        cx.update(|window, cx| app.update(cx, |this, cx| this.step_page(true, window, cx)));
        assert!(!cx.has_pending_prompt());
        // The re-run really was requested (page 2, running), without a dialog.
        let (offset, running) = cx.update(|_, cx| {
            let e = &app.read(cx).store.entries[&key];
            (e.page.offset, e.running.is_some())
        });
        assert_eq!((offset, running), (100, true));
    }

    #[gpui::test]
    fn form_saves_into_the_config_dir_and_picks_for_its_own_file_only(tcx: &mut TestAppContext) {
        use db_conn::Driver;
        let (ws, base, cfg) = (workspace(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, b) = (ws.path().join("collections/a.sql"), ws.path().join("collections/b.sql"));
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        let dir = cfg.path().join("siesta");
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.config_dir = Some(dir.clone());
                this.open_conn_form(None, window, cx);
                // The user moves on to another file before pressing Save.
                this.open(b.clone(), None, window, cx);
            })
        });
        let form = cx.update(|_, cx| app.read(cx).conn_form.as_ref().and_then(|f| f.upgrade()).expect("the form is open"));
        cx.update(|window, cx| {
            form.update(cx, |f, cx| {
                f.name.update(cx, |s, cx| s.set_value("fresh", window, cx));
                f.host.update(cx, |s, cx| s.set_value("127.0.0.1", window, cx));
                f.port.update(cx, |s, cx| s.set_value("1", window, cx));
                f.password.update(cx, |s, cx| s.set_value("pw", window, cx));
                f.driver = Some(Driver::MySql);
                f.save(window, cx);
            })
        });
        let file: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("connections/fresh.json")).unwrap()).unwrap();
        let mut file = file;
        assert!(file.as_object_mut().unwrap().remove("password_enc").is_some());
        assert_eq!(file, serde_json::json!({"driver": "mysql", "host": "127.0.0.1", "port": 1}));
        // The key went to the data dir (`base`), not next to the connection files.
        assert!(db_conn::crypto::key_path(base.path()).is_file() && !db_conn::crypto::key_path(&dir).exists());
        let stored = |d: &Path, n: &str| db_conn::Connections::load(d).connections[n].resolve_password_in(base.path()).unwrap().password;
        assert_eq!(stored(&dir, "fresh").as_deref(), Some("pw"));
        // Every open file sees the connection; only `a.sql` (the file the form was opened for) picked it.
        let (pa, pb, known) = cx.update(|_, cx| {
            let this = app.read(cx);
            let doc = |p: &Path| this.docs.iter().find(|d| *d.path == p).unwrap();
            (doc(&a).connection().map(str::to_string), doc(&b).connection().map(str::to_string), doc(&b).conns.connections.contains_key("fresh"))
        });
        assert_eq!((pa.as_deref(), pb, known), (Some("fresh"), None, true));
        assert!(cx.update(|_, cx| app.read(cx).docs.iter().find(|d| *d.path == a).unwrap().editor.read(cx).value().starts_with("-- @connection fresh\n")));
        // Edit: the same dialog on the saved connection, then Delete: the line stays and reads as unknown.
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.open(a.clone(), None, window, cx);
                this.open_conn_form(Some("fresh".into()), window, cx);
            })
        });
        let form = cx.update(|_, cx| app.read(cx).conn_form.as_ref().and_then(|f| f.upgrade()).unwrap());
        assert_eq!(cx.update(|_, cx| form.read(cx).collect(cx).host), "127.0.0.1");
        std::fs::remove_file(dir.join("connections/fresh.json")).unwrap();
        cx.update(|window, cx| app.update(cx, |this, cx| this.connection_deleted("fresh", window, cx)));
        cx.update(|_, cx| {
            let d = app.read(cx).docs.iter().find(|d| *d.path == a).unwrap();
            assert_eq!(d.connection(), Some("fresh"));
            assert!(d.effective_connection().is_none());
        });
    }

    #[gpui::test]
    fn the_tree_is_connections_then_the_central_folder(tcx: &mut TestAppContext) {
        let (ws, base, other) = (workspace(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let z = other.path().join("z.sql");
        std::fs::write(&z, "SELECT 'z';\n").unwrap();
        let col = ws.path().join("collections");
        std::fs::create_dir_all(col.join("empty")).unwrap();
        // A file from elsewhere given at launch is copied into the central folder and opened there.
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(z.clone()));
        let central = cx.update(|_, cx| app.read(cx).central.clone());
        let names: Vec<String> = central.iter().map(|p| p.strip_prefix(&col).unwrap().display().to_string()).collect();
        assert_eq!(names, ["a.sql", "b.sql", "c.sql", "empty", "z.sql"]);
        assert_eq!(cx.update(|_, cx| app.read(cx).doc().map(|d| (*d.path).clone())), Some(col.join("z.sql")));
        assert!(z.is_file());
        // CONNECTIONS first (by name), then FILES (the central folder).
        let rows = cx.update(|_, cx| app.update(cx, |this, _| this.build_rows("")));
        let head: Vec<String> = rows
            .iter()
            .take(5)
            .map(|r| match r {
                crate::sidebar::Row::Section(crate::sidebar::Section::Connections) => "CONNECTIONS".into(),
                crate::sidebar::Row::Section(crate::sidebar::Section::Collections) => "FILES".into(),
                crate::sidebar::Row::Connection { name, .. } => name.clone(),
                _ => "?".into(),
            })
            .collect();
        assert_eq!(head, ["CONNECTIONS", "dev", "live", "my", "FILES"]);
        // A file row names its connection (and database): `c.sql` runs on `my`, `b.sql` on none.
        let bound = |n: &str| {
            rows.iter().find_map(|r| match r {
                crate::sidebar::Row::File { name, connection, database, .. } if name == n => Some((connection.clone(), database.clone())),
                _ => None,
            })
        };
        assert_eq!((bound("c.sql"), bound("b.sql")), (Some((Some("my".into()), None)), Some((None, None))));
    }

    #[gpui::test]
    fn a_database_opens_its_file_or_a_new_unsaved_one(tcx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let col = ws.path().join("collections");
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(col.join("a.sql")));
        let open_db = |cx: &mut VisualTestContext, conn: &'static str, db: Option<&'static str>| {
            cx.update(|window, cx| app.update(cx, |this, cx| this.open_database(conn, db, window, cx)));
            cx.update(|_, cx| {
                let d = app.read(cx).doc().unwrap();
                ((*d.path).clone(), d.name(), d.dirty, app.read(cx).docs.len())
            })
        };
        // `c.sql` says `-- @connection my` with no database: the file of the connection itself.
        assert_eq!(open_db(&mut cx, "my", None), (col.join("c.sql"), "c.sql".into(), false, 2));
        // Nothing bound to dev / other: a new tab, unsaved, not on disk.
        let (path, name, dirty, tabs) = open_db(&mut cx, "dev", Some("other"));
        assert_eq!((&path, name.as_str(), dirty, tabs), (&col.join("dev-other.sql"), "dev · other", true, 3));
        assert!(!path.exists());
        assert_eq!(cx.update(|_, cx| app.read(cx).doc().unwrap().editor.read(cx).value().to_string()), "-- @connection dev\n-- @database other\n\n");
        // Again: the same tab, not another one.
        assert_eq!(open_db(&mut cx, "dev", Some("other")).3, 3);
        // Closing it asks; Don't Save closes it and writes nothing.
        cx.update(|window, cx| app.update(cx, |this, cx| this.close(this.current.unwrap(), window, cx)));
        assert!(cx.pending_prompt().unwrap().0.contains("Save dev · other before closing?"));
        cx.simulate_prompt_answer("Don't Save");
        cx.run_until_parked();
        assert_eq!(cx.update(|_, cx| app.read(cx).docs.len()), 2);
        assert!(!path.exists());
    }

    fn open_names(app: &Entity<Siesta>, cx: &mut VisualTestContext) -> Vec<String> {
        cx.update(|_, cx| app.read(cx).docs.iter().map(|d| d.name()).collect())
    }

    #[gpui::test]
    fn renaming_an_open_file_moves_it_and_keeps_the_tabs(tcx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let col = ws.path().join("collections");
        let (a, b, c, bb) = (col.join("a.sql"), col.join("b.sql"), col.join("c.sql"), col.join("bb.sql"));
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.open(b.clone(), None, window, cx);
                this.open(c.clone(), None, window, cx);
                this.select(1, window, cx);
                this.record_history(&b, vec![db_exec::history::Entry { connection: "dev".into(), sql: "SELECT 'b'".into(), ..Default::default() }], cx);
            })
        });
        cx.run_until_parked();
        // No `.sql` typed: it is added; the tab stays where it was and stays the front one.
        assert!(cx.update(|window, cx| app.update(cx, |this, cx| this.rename_path(&b, "bb", window, cx))));
        assert!(!b.exists() && bb.is_file());
        assert_eq!(open_names(&app, &mut cx), ["a.sql", "bb.sql", "c.sql"]);
        cx.update(|_, cx| {
            let this = app.read(cx);
            assert_eq!(this.current, Some(1));
            assert!(this.docs.iter().all(|d| *d.path != b) && this.files.contains(&bb) && !this.files.contains(&b));
            assert!(this.mru.iter().all(|p| *p != b));
        });
        let state = siesta_workspace::load_state(base.path());
        assert_eq!(state.current.as_deref(), Some(bb.as_path()));
        assert!(state.open.iter().any(|o| o.path == bb) && state.open.iter().all(|o| o.path != b));
        // The history follows the file.
        assert_eq!(db_exec::history::Store::open(base.path()).unwrap().list()[0].file, bb.to_str().unwrap());
        // The same name again is a no-op.
        assert!(!cx.update(|window, cx| app.update(cx, |this, cx| this.rename_path(&bb, "bb.sql", window, cx))));
        // A bad name changes nothing.
        assert!(!cx.update(|window, cx| app.update(cx, |this, cx| this.rename_path(&bb, "x/y", window, cx))));
        assert!(bb.is_file());
    }

    #[gpui::test]
    fn renaming_onto_an_existing_file_is_refused(tcx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let col = ws.path().join("collections");
        let (a, b) = (col.join("a.sql"), col.join("b.sql"));
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        assert!(!cx.update(|window, cx| app.update(cx, |this, cx| this.rename_path(&a, "b.sql", window, cx))));
        assert!(!cx.update(|window, cx| app.update(cx, |this, cx| this.rename_path(&a, "b", window, cx))));
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "SELECT 'b';\n");
        assert!(std::fs::read_to_string(&a).unwrap().starts_with("SELECT 1;"));
        assert_eq!(open_names(&app, &mut cx), ["a.sql"]);
        assert_eq!(cx.update(|_, cx| app.read(cx).docs[0].path.as_path().to_path_buf()), a);
    }

    #[gpui::test]
    fn disk_changes_reload_clean_tabs_every_time_and_mark_edited_ones(tcx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        // A write on disk; `mtime = None` stands for "the poll saw a new mtime".
        let disk = |cx: &mut VisualTestContext, text: &str| {
            std::fs::write(&a, text).unwrap();
            cx.update(|window, cx| {
                app.update(cx, |this, cx| {
                    this.docs[0].mtime = None;
                    this.check_files(window, cx);
                })
            });
            cx.run_until_parked();
        };
        let state = |cx: &mut VisualTestContext| cx.update(|_, cx| {
            let d = &app.read(cx).docs[0];
            (d.editor.read(cx).value().to_string(), d.dirty, d.conflict)
        });
        // Twice: the reload's own edit event must not leave the tab dirty (it used to, and the second change was missed).
        disk(&mut cx, "SELECT 10;\n");
        assert_eq!(state(&mut cx), ("SELECT 10;\n".into(), false, false));
        disk(&mut cx, "SELECT 20;\n");
        assert_eq!(state(&mut cx), ("SELECT 20;\n".into(), false, false));
        // An edit as the user makes one (an edit event; `set_value` sends none), replacing the whole text.
        let edit = |cx: &mut VisualTestContext, text: &str| {
            cx.update(|window, cx| {
                app.update(cx, |this, cx| {
                    this.docs[0].editor.update(cx, |s, cx| {
                        use gpui_component::input::RopeExt as _;
                        let rope = s.text();
                        let range = lsp_types::Range::new(rope.offset_to_position(0), rope.offset_to_position(rope.len()));
                        s.apply_lsp_edits(&vec![lsp_types::TextEdit { range, new_text: text.into() }], window, cx);
                    })
                })
            });
            cx.run_until_parked();
        };
        // An edit, then a change on disk: the edit stays, the tab is in conflict (saving asks).
        edit(&mut cx, "SELECT 'mine';\n");
        assert_eq!(state(&mut cx), ("SELECT 'mine';\n".into(), true, false));
        disk(&mut cx, "SELECT 30;\n");
        assert_eq!(state(&mut cx), ("SELECT 'mine';\n".into(), true, true));
        // Reload from disk: the disk's text, clean, no conflict.
        cx.update(|window, cx| app.update(cx, |this, cx| this.load_from_disk(0, "SELECT 30;\n".into(), window, cx)));
        cx.run_until_parked();
        assert_eq!(state(&mut cx), ("SELECT 30;\n".into(), false, false));
        // Editing back to the saved text is clean again.
        edit(&mut cx, "x");
        assert!(state(&mut cx).1);
        edit(&mut cx, "SELECT 30;\n");
        assert!(!state(&mut cx).1);
    }

    #[gpui::test]
    fn renaming_a_folder_moves_the_tabs_inside(tcx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let col = ws.path().join("collections");
        let (sub, sub2, x) = (col.join("sub"), col.join("sub2"), col.join("sub/x.sql"));
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::write(&x, "SELECT 'x';\n").unwrap();
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(col.join("a.sql")));
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.open(x.clone(), None, window, cx);
                this.collapsed_dirs.insert(sub.clone());
                this.rescan();
            })
        });
        assert!(cx.update(|window, cx| app.update(cx, |this, cx| this.rename_path(&sub, "sub2", window, cx))));
        assert!(!sub.exists() && sub2.join("x.sql").is_file());
        cx.update(|_, cx| {
            let this = app.read(cx);
            assert_eq!(this.docs.iter().map(|d| (*d.path).clone()).collect::<Vec<_>>(), [col.join("a.sql"), sub2.join("x.sql")]);
            assert_eq!(this.current, Some(1));
            assert!(this.collapsed_dirs.contains(&sub2) && !this.collapsed_dirs.contains(&sub));
            assert!(this.files.contains(&sub2.join("x.sql")) && !this.files.contains(&x));
        });
        let state = siesta_workspace::load_state(base.path());
        assert_eq!(state.current, Some(sub2.join("x.sql")));
    }

    #[gpui::test]
    fn a_case_only_rename_is_allowed(tcx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let col = ws.path().join("collections");
        let (b, upper) = (col.join("b.sql"), col.join("B.sql"));
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(b.clone()));
        assert!(cx.update(|window, cx| app.update(cx, |this, cx| this.rename_path(&b, "B.sql", window, cx))));
        let names: Vec<String> = std::fs::read_dir(&col).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        assert!(names.contains(&"B.sql".to_string()) && !names.contains(&"b.sql".to_string()), "{names:?}");
        assert_eq!(std::fs::read_to_string(&upper).unwrap(), "SELECT 'b';\n");
        assert_eq!(open_names(&app, &mut cx), ["B.sql"]);
    }

    #[gpui::test]
    fn a_dirty_buffer_keeps_its_text_and_saves_to_the_new_path(tcx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let col = ws.path().join("collections");
        let (b, moved) = (col.join("b.sql"), col.join("moved.sql"));
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(b.clone()));
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.docs[0].editor.update(cx, |s, cx| s.set_value("SELECT 99;\n", window, cx));
                this.docs[0].dirty = true;
            })
        });
        assert!(cx.update(|window, cx| app.update(cx, |this, cx| this.rename_path(&b, "moved", window, cx))));
        // The disk still has the saved text; the buffer has the unsaved one and is still dirty.
        assert_eq!(std::fs::read_to_string(&moved).unwrap(), "SELECT 'b';\n");
        assert_eq!(cx.update(|_, cx| app.read(cx).docs[0].editor.read(cx).value().to_string()), "SELECT 99;\n");
        assert!(cx.update(|_, cx| app.read(cx).docs[0].dirty));
        cx.update(|window, cx| app.update(cx, |this, cx| this.save(window, cx)));
        assert_eq!(std::fs::read_to_string(&moved).unwrap(), "SELECT 99;\n");
        assert!(!b.exists());
    }

    #[gpui::test]
    fn import_and_new_file_land_in_the_central_folder(tcx: &mut TestAppContext) {
        let (ws, base, other) = (workspace(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (z, txt) = (other.path().join("z.sql"), other.path().join("notes.txt"));
        std::fs::write(&z, "SELECT 'z';\n").unwrap();
        std::fs::write(&txt, "").unwrap();
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), None);
        let col = ws.path().join("collections");
        // File → Import… goes into the central folder `collections/`.
        assert_eq!(cx.update(|_, cx| app.read(cx).folder()), col);
        // Import copies .sql files into the folder (others refused) and opens the first.
        let copied = cx.update(|window, cx| app.update(cx, |this, cx| this.import_paths(vec![z.clone(), txt.clone()], &col, window, cx)));
        let dest = col.join("z.sql");
        assert_eq!((copied, std::fs::read_to_string(&dest).unwrap().as_str()), (vec![dest.clone()], "SELECT 'z';\n"));
        assert!(!col.join("notes.txt").exists());
        // Importing the same name again never overwrites.
        std::fs::write(&z, "changed").unwrap();
        let again = cx.update(|window, cx| app.update(cx, |this, cx| this.import_paths(vec![z.clone()], &col, window, cx)));
        assert!(again.is_empty() && std::fs::read_to_string(&dest).unwrap() == "SELECT 'z';\n");
        // A new file in a subfolder (`.sql` added), listed and opened; an existing one isn't truncated.
        let made = cx.update(|window, cx| app.update(cx, |this, cx| this.create_file(&col.join("reports"), "daily", window, cx)));
        let daily = col.join("reports/daily.sql");
        assert_eq!(made.as_ref(), Some(&daily));
        let (files, front) = cx.update(|_, cx| {
            let this = app.read(cx);
            (this.files.clone(), this.doc().map(|d| (*d.path).clone()))
        });
        assert_eq!((files.contains(&daily), front), (true, Some(daily.clone())));
        cx.update(|window, cx| app.update(cx, |this, cx| this.create_file(&col, "a.sql", window, cx)));
        assert!(std::fs::read_to_string(ws.path().join("collections/a.sql")).unwrap().starts_with("SELECT 1;"));
    }

    #[gpui::test]
    fn clicking_a_column_adds_it_to_the_select_under_the_cursor(tcx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(ws.path().join("collections/b.sql")));
        let set = |cx: &mut VisualTestContext, text: &'static str| {
            cx.update(|window, cx| {
                app.update(cx, |this, cx| {
                    this.docs[0].editor.update(cx, |s, cx| {
                        s.set_value(text, window, cx);
                        s.set_cursor_position(gpui_component::input::Position::new(0, 0), window, cx);
                    });
                    this.docs[0].reparse(cx);
                })
            })
        };
        let click = |cx: &mut VisualTestContext, col: &'static str| {
            cx.update(|window, cx| app.update(cx, |this, cx| this.add_column(col, window, cx)));
            text_of(&app, cx)
        };
        set(&mut cx, "SELECT * FROM t;\n");
        assert_eq!(click(&mut cx, "id"), "SELECT id FROM t;\n");
        assert_eq!(click(&mut cx, "kind"), "SELECT id, kind FROM t;\n");
        assert_eq!(click(&mut cx, "id"), "SELECT id, kind FROM t;\n"); // already there
        assert_eq!(click(&mut cx, "Created At"), "SELECT id, kind, \"Created At\" FROM t;\n");
        // Not a SELECT: the name goes at the cursor.
        set(&mut cx, "UPDATE t SET  = 1;\n");
        cx.update(|window, cx| app.update(cx, |this, cx| this.docs[0].editor.update(cx, |s, cx| s.set_cursor_position(gpui_component::input::Position::new(0, 13), window, cx))));
        assert_eq!(click(&mut cx, "kind"), "UPDATE t SET kind = 1;\n");
    }

    #[gpui::test]
    fn history_records_filters_and_inserts(tcx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let b = ws.path().join("collections/b.sql");
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(b.clone()));
        let entry = |sql: &str, error: Option<&str>| db_exec::history::Entry { connection: "dev".into(), sql: sql.into(), error: error.map(Into::into), rows: Some(1), ..Default::default() };
        cx.update(|_, cx| app.update(cx, |this, cx| this.record_history(&b, vec![entry("SELECT 42", None), entry("SELECT nope", Some("42703 column does not exist"))], cx)));
        cx.run_until_parked();
        cx.update(|window, cx| app.update(cx, |this, cx| this.toggle_history(window, cx)));
        let shown = |cx: &mut VisualTestContext| cx.update(|_, cx| {
            let this = app.read(cx);
            // The page shows the file relative to the central folder; the entry keeps it absolute.
            (this.show_history, this.history.iter().map(|e| (e.sql.clone(), this.short_path(Path::new(&e.file)), e.outcome())).collect::<Vec<_>>())
        });
        assert_eq!(shown(&mut cx), (true, vec![("SELECT nope".into(), "b.sql".into(), "42703 column does not exist".into()), ("SELECT 42".into(), "b.sql".into(), "1 row".into())]));
        // The filter matches errors too; rows are computed when the page renders.
        cx.update(|window, cx| app.update(cx, |this, cx| this.history_filter.update(cx, |s, cx| s.set_value("42703", window, cx))));
        cx.run_until_parked();
        assert_eq!(cx.update(|_, cx| app.read(cx).history_rows.clone()), vec![0]);
        // Insert: into the file it was recorded in (b.sql, though a.sql is current), after a blank
        // line, with a `;`; the page closes.
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.open(ws.path().join("collections/a.sql"), None, window, cx);
                this.show_history = true;
                _ = this.history_insert(1, window, cx);
            })
        });
        let current = cx.update(|_, cx| (*app.read(cx).doc().unwrap().path).clone());
        assert_eq!((current, text_of(&app, &mut cx)), (b.clone(), "SELECT 'b';\n\nSELECT 42;\n".into()));
        assert!(!shown(&mut cx).0);
    }

    #[gpui::test]
    fn a_finished_run_lands_in_history_but_a_page_change_does_not(tcx: &mut TestAppContext) {
        use crate::runner::{Report, Stmt};
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        // `finish` with a ready report: a real run would wake the test scheduler from the tokio thread.
        let finish = |cx: &mut VisualTestContext, fresh: bool| {
            cx.update(|window, cx| {
                app.update(cx, |this, cx| {
                    let conn = this.doc().unwrap().conns.connections["dev"].clone();
                    let stmt = Stmt { text: "SELECT 2".into(), kind: sql_split::Kind::Query, page: Default::default(), range: None, fresh, bound: None };
                    let report = Report { results: vec![Err(db_exec::DbError { message: "connection refused".into(), ..Default::default() })], in_tx: false, live: false, skipped: false };
                    this.finish(a.clone(), "dev".into(), conn, vec![stmt], vec![(a.clone(), "SELECT 2".into())], report, window, cx);
                })
            });
            cx.run_until_parked();
            db_exec::history::Store::open(base.path()).unwrap().list()
        };
        assert!(finish(&mut cx, false).is_empty());
        let list = finish(&mut cx, true);
        let e = &list[0];
        assert_eq!((e.sql.as_str(), e.connection.as_str(), e.file.as_str(), e.line, e.source.as_str()), ("SELECT 2", "dev", a.to_str().unwrap(), 3, "gui"));
        assert_eq!((e.error.as_deref(), e.rows), (Some("connection refused"), None));
    }

    #[gpui::test]
    fn a_run_with_parameters_asks_first_and_keeps_the_statement_as_written(tcx: &mut TestAppContext) {
        use crate::runner::{Report, Spec, Stmt, bind_specs};
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let written = "SELECT :'pass', nope";
        std::fs::write(&a, format!("-- @connection dev\n-- @confirm\n{written};\n")).unwrap();
        // The component's own keys (Enter in a field) survive the app's keymap only through `keymap::init`.
        tcx.update(|cx| {
            gpui_component::init(cx);
            crate::keymap::init(cx);
        });
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        cx.update(|window, cx| app.update(cx, |this, cx| this.run_current(window, cx)));
        cx.run_until_parked();
        // A dialog, nothing running yet.
        assert!(cx.update(gpui_component::WindowExt::has_active_dialog));
        assert!(cx.update(|_, cx| app.read(cx).store.entries.is_empty()));
        // Enter takes the values; the confirmation then shows the SQL that will run.
        cx.simulate_input("it's");
        cx.simulate_keystrokes("enter");
        cx.run_until_parked();
        let (_, detail) = cx.pending_prompt().expect("confirmation");
        assert_eq!(detail, "SELECT 'it''s', nope");
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        // A secret is not remembered.
        assert!(cx.update(|_, cx| app.read(cx).param_values.is_empty()));

        let src = format!("{written};");
        let spec = Spec::of(&sql_split::split(&src, sql_split::Dialect::Postgres).statements[0], &src);
        let bound = bind_specs(std::slice::from_ref(&spec), sql_split::Dialect::Postgres, &[("pass".to_string(), "hunter2".to_string())].into()).unwrap().remove(0);
        assert_eq!((bound.text.as_str(), bound.template()), ("SELECT 'hunter2', nope", written));
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                let conn = this.doc().unwrap().conns.connections["dev"].clone();
                let stmt = Stmt { text: bound.text.clone(), kind: bound.kind, page: Default::default(), range: None, fresh: true, bound: bound.bound.clone() };
                let at = bound.text.find("nope").unwrap() + 1;
                let report = Report { results: vec![Err(db_exec::DbError { message: "no column".into(), position: Some(at), ..Default::default() })], in_tx: false, live: true, skipped: false };
                let key = (a.clone(), written.to_string());
                this.store.entries.entry(key.clone()).or_default();
                this.finish(a.clone(), "dev".into(), conn, vec![stmt], vec![key.clone()], report, window, cx);
                let done = this.store.entries[&key].done.clone().unwrap();
                assert_eq!(done.result.as_ref().unwrap_err().position, Some(written.find("nope").unwrap() + 1));
            })
        });
        cx.run_until_parked();
        let e = db_exec::history::Store::open(base.path()).unwrap().list().remove(0);
        assert_eq!((e.sql.as_str(), e.line, e.params["pass"].as_str()), (written, 3, "••••"));
    }

    #[gpui::test]
    fn rename_rewrites_directives_and_closing_drops_the_form(tcx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let (a, c, d) = (ws.path().join("collections/a.sql"), ws.path().join("collections/c.sql"), ws.path().join("collections/d.sql"));
        std::fs::write(&d, "-- @connection my\nSELECT 'd';\n").unwrap();
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.select_connection(Some("my".into()), window, cx);
                this.open(c.clone(), None, window, cx);
                this.open_conn_form_for(Some("my".into()), false, false, window, cx);
            })
        });
        let form = cx.update(|_, cx| app.read(cx).conn_form.as_ref().and_then(|f| f.upgrade()).unwrap());
        cx.update(|window, cx| {
            form.update(cx, |f, cx| {
                f.name.update(cx, |s, cx| s.set_value("mine", window, cx));
                f.save(window, cx);
            })
        });
        drop(form);
        cx.run_until_parked();
        // a.sql's line came from the picker, c.sql's and d.sql's were typed: all follow the rename.
        let (picked, c_text) = cx.update(|_, cx| {
            let this = app.read(cx);
            let doc = |p: &Path| this.docs.iter().find(|d| *d.path == p).unwrap();
            (doc(&a).connection().map(str::to_string), doc(&c).editor.read(cx).value().to_string())
        });
        assert_eq!(picked.as_deref(), Some("mine"));
        assert_eq!(c_text, "-- @connection mine\nSELECT 'c';\n");
        assert_eq!(std::fs::read_to_string(&d).unwrap(), "-- @connection mine\nSELECT 'd';\n");
        // Esc / × close the dialog without the form's buttons: the form (and a running Test) goes with it.
        cx.update(|window, cx| app.update(cx, |this, cx| this.open_conn_form_for(Some("mine".into()), false, false, window, cx)));
        cx.update(gpui_component::WindowExt::close_dialog);
        cx.run_until_parked();
        assert!(cx.update(|_, cx| app.read(cx).conn_form.as_ref().and_then(|f| f.upgrade()).is_none()));
    }

    #[gpui::test]
    fn typing_a_url_fills_the_fields_and_saving_writes_no_url(tcx: &mut TestAppContext) {
        let (ws, base, cfg) = (workspace(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(ws.path().join("collections/a.sql")));
        let dir = cfg.path().join("siesta");
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.config_dir = Some(dir.clone());
                this.open_conn_form(None, window, cx);
            })
        });
        let form = cx.update(|_, cx| app.read(cx).conn_form.as_ref().and_then(|f| f.upgrade()).unwrap());
        cx.update(|window, cx| {
            form.update(cx, |f, cx| {
                f.name.update(cx, |s, cx| s.set_value("viaurl", window, cx));
                // `set_value` emits no Change event (typing does), so apply what the subscription would.
                f.apply_url("mysql://me:p%40ss@db.local:3307/shop?ssl-mode=REQUIRED", window, cx);
            })
        });
        cx.run_until_parked();
        let f = cx.update(|_, cx| form.read(cx).collect(cx));
        assert_eq!((f.driver, f.user.as_str(), f.password.as_str(), f.host.as_str(), f.port.as_str(), f.database.as_str(), f.ssl_mode), (Some(db_conn::Driver::MySql), "me", "p@ss", "db.local", "3307", "shop", Some(db_conn::SslMode::Require)));
        // An incomplete URL leaves the fields as they are.
        cx.update(|window, cx| form.update(cx, |f, cx| f.apply_url("postgres://", window, cx)));
        cx.run_until_parked();
        assert_eq!(cx.update(|_, cx| form.read(cx).collect(cx).host), "db.local");
        cx.update(|window, cx| form.update(cx, |f, cx| f.save(window, cx)));
        let file: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("connections/viaurl.json")).unwrap()).unwrap();
        let mut file = file;
        assert!(file.as_object_mut().unwrap().remove("password_enc").is_some());
        assert_eq!(file, serde_json::json!({"driver": "mysql", "host": "db.local", "port": 3307, "database": "shop", "user": "me", "ssl": {"mode": "require"}}));
        assert_eq!(db_conn::Connections::load(&dir).connections["viaurl"].resolve_password_in(base.path()).unwrap().password.as_deref(), Some("p@ss"));
    }

    #[gpui::test]
    fn connections_page_lists_edits_and_deletes_without_touching_picks(tcx: &mut TestAppContext) {
        use crate::connections_page::{ConnectionsPage, build_rows};
        let (ws, base, cfg) = (workspace(), tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (a, dir) = (ws.path().join("collections/a.sql"), cfg.path().to_path_buf());
        std::fs::create_dir_all(dir.join("connections")).unwrap();
        std::fs::write(dir.join("connections/gl.json"), r#"{"driver": "postgres", "host": "h", "port": 5, "database": "d"}"#).unwrap();
        std::fs::write(dir.join("connections/other.json"), r#"{"driver": "postgres", "host": "127.0.0.1", "port": 1}"#).unwrap();
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        db_conn::set_password(&dir, base.path(), "gl", "pw").unwrap();
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.config_dir = Some(dir.clone());
                this.reload_connections(window, cx);
                this.pick_for(&a, Some("other".into()), window, cx);
            })
        });
        // The page is one flat list with a "password set" mark (`password_enc` present).
        let rows = cx.update(|_, cx| {
            let (conns, current) = app.read(cx).conns_for_page();
            build_rows(&conns, current.as_deref(), "")
        });
        assert_eq!(rows.iter().map(|r| (r.name.as_str(), r.password, r.used, r.target.as_str())).collect::<Vec<_>>(), [("gl", true, false, "h:5/d"), ("other", false, true, "127.0.0.1:1")]);
        // The page itself renders.
        let (weak, main) = (app.downgrade(), cx.update(|window, _| window.window_handle()));
        let page = tcx.update(|cx| cx.open_window(Default::default(), |w, cx| cx.new(|cx| ConnectionsPage::new(weak, main, w, cx))).unwrap());
        VisualTestContext::from_window(page.into(), tcx).run_until_parked();
        // Duplicate: a new form prefilled from `gl`, no password.
        cx.update(|window, cx| app.update(cx, |this, cx| this.open_conn_form_for(Some("gl".into()), true, false, window, cx)));
        let form = cx.update(|_, cx| app.read(cx).conn_form.as_ref().and_then(|f| f.upgrade()).unwrap());
        let f = cx.update(|_, cx| form.read(cx).collect(cx));
        assert_eq!((f.name.as_str(), f.host.as_str(), f.password.as_str(), f.has_password), ("gl-copy", "h", "", false));
        // Edit a connection the file did not pick: the pick stays; the stored password is announced, not shown.
        cx.update(|window, cx| app.update(cx, |this, cx| this.open_conn_form_for(Some("gl".into()), false, false, window, cx)));
        let form = cx.update(|_, cx| app.read(cx).conn_form.as_ref().and_then(|f| f.upgrade()).unwrap());
        let f = cx.update(|_, cx| form.read(cx).collect(cx));
        assert_eq!((f.name.as_str(), f.password.as_str(), f.has_password), ("gl", "", true));
        cx.update(|window, cx| {
            form.update(cx, |f, cx| {
                f.host.update(cx, |s, cx| s.set_value("edited", window, cx));
                f.save(window, cx);
            })
        });
        assert_eq!(cx.update(|_, cx| app.read(cx).doc().unwrap().connection().map(str::to_string)).as_deref(), Some("other"));
        assert_eq!(db_conn::read_form(&dir, "gl").unwrap().host, "edited");
        assert_eq!(db_conn::Connections::load(&dir).connections["gl"].resolve_password_in(base.path()).unwrap().password.as_deref(), Some("pw")); // the empty password field kept it
        // Delete removes the connection with its password, and leaves the pick.
        cx.update(|window, cx| app.update(cx, |this, cx| this.delete_connection("gl", window, cx)));
        assert!(db_conn::read_form(&dir, "gl").is_none() && !db_conn::has_password(&dir, "gl"));
        assert_eq!(cx.update(|_, cx| app.read(cx).doc().unwrap().connection().map(str::to_string)).as_deref(), Some("other"));
    }

    #[gpui::test]
    fn json_cells_stay_one_line_until_toggled_on(tcx: &mut TestAppContext) {
        use db_exec::Value::{Int, Json, Text};
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        let rows = vec![vec![Int(1), Json(serde_json::json!({"a": [1, 2, 3], "b": {"c": null}}))], vec![Int(2), Text("[1]".into())]];
        cx.update(|_, cx| app.update(cx, |this, _| this.store.put((a.clone(), "SELECT 1".into()), done("SELECT 1", &[("id", "int4"), ("doc", "jsonb")], rows, false))));
        shown_at(&app, &mut cx, 0);
        let grid = |cx: &mut VisualTestContext| cx.update(|_, cx| {
            let g = app.read(cx).ui.table.read(cx).delegate();
            (g.has_json, g.tall())
        });
        assert_eq!(grid(&mut cx), (true, false)); // results.json_preview_lines defaults to 0
        // The `{ }` toggle turns it on (4 lines when the setting is 0) and off again.
        let toggle = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| app.update(cx, |this, cx| this.toggle_json_preview(cx)));
            shown_at(&app, cx, 0);
        };
        toggle(&mut cx);
        assert_eq!((grid(&mut cx), cx.update(|_, cx| app.read(cx).json_lines())), ((true, true), 4));
        toggle(&mut cx);
        assert_eq!(grid(&mut cx), (true, false));
    }

    /// `public.users` (+ `analytics.events`), as `Session::schema()` would give it.
    fn demo_schema() -> db_exec::Schema {
        use db_exec::{ColumnInfo, SchemaNode, Table, TableKind};
        let table = |name: &str| Table {
            name: name.into(),
            kind: TableKind::Table,
            columns: vec![ColumnInfo { name: "id".into(), data_type: "integer".into(), nullable: false, primary_key: true, ordinal: 1 }],
            indexes: vec![], foreign_keys: vec![],
        };
        db_exec::Schema {
            schemas: vec![
                SchemaNode { name: "analytics".into(), tables: vec![table("events")] },
                SchemaNode { name: "public".into(), tables: vec![table("users")] },
            ],
        }
    }

    fn text_of(app: &Entity<Siesta>, cx: &mut VisualTestContext) -> String {
        cx.update(|_, cx| app.read(cx).doc().unwrap().editor.read(cx).value().to_string())
    }

    #[gpui::test]
    fn a_related_row_opens_under_the_statement_once(tcx: &mut TestAppContext) {
        use db_exec::Value::Int;
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        cx.update(|_, cx| app.update(cx, |this, _| this.store.put((a.clone(), "SELECT 1".into()), done("SELECT 1", &[("id", "int4"), ("user_id", "int4")], vec![vec![Int(1), Int(5)]], false))));
        shown_at(&app, &mut cx, 0);
        // A right click on a cell selects it and opens the menu.
        cx.update(|_, cx| app.read(cx).ui.table.clone()).update(&mut cx, |_, cx| cx.emit(gpui_component::table::TableEvent::RightClickedCell(0, 1)));
        cx.run_until_parked();
        let (menu, cell) = cx.update(|_, cx| (app.read(cx).ui.cell_menu.is_some(), app.read(cx).ui.table.read(cx).selected_cell()));
        assert_eq!((menu, cell), (true, Some((0, 1))));
        let sql = "SELECT * FROM users WHERE id = 5";
        let open = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| app.update(cx, |this, cx| this.open_link(&a, sql, window, cx)));
            cx.run_until_parked();
        };
        open(&mut cx);
        let want = format!("SELECT 1;\n\n{sql};\n\nSELECT 2;\n\n-- @name third\nSELECT 3;\n");
        assert_eq!(text_of(&app, &mut cx), want);
        // Again, from the first statement: the cursor goes to the one already there.
        shown_at(&app, &mut cx, 0);
        open(&mut cx);
        assert_eq!((text_of(&app, &mut cx), cursor_line(&app, &mut cx)), (want, 2));
    }

    /// The whole way on a real SQLite file: run, right-click a cell with the mouse, F4.
    #[gpui::test]
    fn f4_follows_a_foreign_key(tcx: &mut TestAppContext) {
        use gpui::{Modifiers, MouseButton, point, px, size};
        // With the components' own keys, as `main` has them (Esc in a menu).
        tcx.update(|cx| {
            gpui_component::init(cx);
            crate::keymap::init(cx);
        });
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let db = ws.path().join("shop.db");
        std::fs::write(&db, "").unwrap(); // an empty file is an empty database
        let json = serde_json::json!({ "driver": "sqlite", "database": db });
        std::fs::write(ws.path().join("connections/shop.json"), json.to_string()).unwrap();
        let conns = db_conn::Connections::load(ws.path());
        crate::runner::RT.block_on(async {
            let mut s = db_exec::Session::open(&conns.connections["shop"]).await.unwrap();
            for sql in ["CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)", "CREATE TABLE orders (id INTEGER PRIMARY KEY, user_id INT REFERENCES users)", "INSERT INTO users VALUES (5, 'ann')", "INSERT INTO orders VALUES (1, 5)"] {
                s.run(sql, sql_split::Kind::Other, &db_exec::Page::default()).await.unwrap();
            }
            s.close().await;
        });
        let a = ws.path().join("collections/shop.sql");
        std::fs::write(&a, "-- @connection shop\nSELECT * FROM orders;\n").unwrap();
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        let wait = |cx: &mut VisualTestContext, what: &str, ok: &dyn Fn(&Siesta, &gpui::App) -> bool| {
            for _ in 0..500 {
                cx.run_until_parked();
                if cx.update(|_, cx| ok(app.read(cx), cx)) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("no {what}");
        };
        wait(&mut cx, "schema", &|this, _| !this.schemas.borrow().schemas.is_empty());
        shown_at(&app, &mut cx, 1);
        cx.update(|window, cx| app.update(cx, |this, cx| this.run_current(window, cx)));
        wait(&mut cx, "rows", &|this, cx| this.ui.table.read(cx).delegate().outcome().is_some_and(|o| o.rows.len() == 1));
        cx.simulate_resize(size(px(1200.), px(800.)));
        cx.run_until_parked();
        // Where the cells are depends on the layout: the first one a right click finds.
        let menu = |cx: &mut VisualTestContext| cx.update(|_, cx| app.read(cx).ui.cell_menu.is_some());
        'found: for y in (440..780).step_by(8) {
            for x in (300..1190).step_by(300) {
                let at = point(px(x as f32), px(y as f32));
                cx.simulate_mouse_down(at, MouseButton::Right, Modifiers::default());
                cx.simulate_mouse_up(at, MouseButton::Right, Modifiers::default());
                cx.run_until_parked();
                if menu(&mut cx) {
                    break 'found;
                }
            }
        }
        assert!(menu(&mut cx), "the cell's menu opens");
        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(!menu(&mut cx));
        cx.update(|_, cx| app.read(cx).ui.table.clone()).update(&mut cx, |t, cx| t.set_selected_cell(0, 1, cx));
        cx.run_until_parked();
        cx.simulate_keystrokes("f4");
        wait(&mut cx, "related row", &|this, cx| this.ui.table.read(cx).delegate().outcome().is_some_and(|o| o.rows == [[db_exec::Value::Int(5), db_exec::Value::Text("ann".into())]]));
        assert_eq!(text_of(&app, &mut cx), "-- @connection shop\nSELECT * FROM orders;\n\nSELECT * FROM users WHERE id = 5;\n");
    }

    /// Manual commit on a real SQLite file: a change waits for the header's Commit / Rollback, and a
    /// tab with an open transaction closes only after the answer.
    #[gpui::test]
    fn manual_commit_waits_for_the_buttons(tcx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let db = ws.path().join("m.db");
        std::fs::write(&db, "").unwrap();
        let json = serde_json::json!({ "driver": "sqlite", "database": db, "manual_commit": true });
        std::fs::write(ws.path().join("connections/m.json"), json.to_string()).unwrap();
        let conn = db_conn::Connections::load(ws.path()).connections["m"].clone();
        // Another session: what is really saved.
        let sql = |sql: &str, kind| {
            crate::runner::RT.block_on(async {
                let mut s = db_exec::Session::open(&conn).await.unwrap();
                let o = s.run(sql, kind, &db_exec::Page { size: 10, ..Default::default() }).await.unwrap();
                s.close().await;
                o.rows.iter().map(|r| r[0].display()).collect::<Vec<_>>().join(",")
            })
        };
        sql("CREATE TABLE t (a INT)", sql_split::Kind::Other);
        let saved = || sql("SELECT a FROM t ORDER BY a", sql_split::Kind::Query);
        let a = ws.path().join("collections/m.sql");
        std::fs::write(&a, "-- @connection m\nINSERT INTO t VALUES (1);\n").unwrap();
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        shown_at(&app, &mut cx, 1);
        let wait = |cx: &mut VisualTestContext, what: &str, ok: &dyn Fn(&Siesta) -> bool| {
            for _ in 0..500 {
                cx.run_until_parked();
                if cx.update(|_, cx| ok(app.read(cx))) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("no {what}");
        };
        let insert = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| app.update(cx, |this, cx| this.run_current(window, cx)));
            wait(cx, "transaction", &|this| this.in_tx(&a));
        };
        let end = |cx: &mut VisualTestContext, commit: bool| {
            cx.update(|window, cx| app.update(cx, |this, cx| this.end_transaction(commit, window, cx)));
            wait(cx, "end", &|this| !this.in_tx(&a));
        };
        insert(&mut cx);
        assert_eq!(saved(), "");
        end(&mut cx, false);
        assert_eq!(saved(), "");
        insert(&mut cx);
        end(&mut cx, true);
        assert_eq!(saved(), "1");
        // Closing the tab asks; Commit saves, then the tab goes.
        insert(&mut cx);
        cx.update(|window, cx| app.update(cx, |this, cx| this.close(0, window, cx)));
        assert!(cx.pending_prompt().unwrap().0.contains("open transaction"));
        cx.simulate_prompt_answer("Commit");
        wait(&mut cx, "closed tab", &|this| this.docs.is_empty());
        assert_eq!(saved(), "1,1");
    }

    /// Import CSV on a real SQLite file: the mapping found by name, a failure that stays in the
    /// dialog, then the rows in the table and the dialog gone.
    #[gpui::test]
    fn csv_import_dialog(tcx: &mut TestAppContext) {
        use gpui_component::WindowExt as _;
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let db = ws.path().join("i.db");
        std::fs::write(&db, "").unwrap();
        for (name, flags) in [("i", serde_json::json!({})), ("iro", serde_json::json!({"read_only": true})), ("iprot", serde_json::json!({"protected": true}))] {
            let mut json = serde_json::json!({ "driver": "sqlite", "database": db });
            json.as_object_mut().unwrap().extend(flags.as_object().unwrap().clone());
            std::fs::write(ws.path().join(format!("connections/{name}.json")), json.to_string()).unwrap();
        }
        let conn = db_conn::Connections::load(ws.path()).connections["i"].clone();
        let sql = |sql: &str, kind| {
            crate::runner::RT.block_on(async {
                let mut s = db_exec::Session::open(&conn).await.unwrap();
                let o = s.run(sql, kind, &db_exec::Page { size: 10, ..Default::default() }).await.unwrap();
                s.close().await;
                o.rows.iter().map(|r| r.iter().map(|v| v.display()).collect::<Vec<_>>().join("|")).collect::<Vec<_>>().join(",")
            })
        };
        sql("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)", sql_split::Kind::Other);
        let a = ws.path().join("collections/i.sql");
        std::fs::write(&a, "-- @connection i\nSELECT 1;\n").unwrap();
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        let wait = |cx: &mut VisualTestContext, what: &str, ok: &dyn Fn(&gpui::App) -> bool| {
            for _ in 0..500 {
                cx.run_until_parked();
                if cx.update(|_, cx| ok(cx)) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("no {what}");
        };
        let target = |cx: &mut VisualTestContext| cx.update(|_, cx| app.read(cx).import_target("main", "t"));
        wait(&mut cx, "schema", &|cx| app.read(cx).import_target("main", "t").is_ok());
        let file = ws.path().join("rows.csv");
        let open = |cx: &mut VisualTestContext, csv: &str| {
            std::fs::write(&file, csv).unwrap();
            let t = target(cx).ok().unwrap();
            let form = cx.update(|window, cx| app.update(cx, |this, cx| this.open_csv(t, &file, window, cx))).unwrap();
            cx.run_until_parked();
            form
        };
        let form = open(&mut cx, "Name;junk;ID\nann;x;1\nbob;y;1\n");
        assert_eq!(cx.update(|_, cx| form.read(cx).map.clone()), [Some(1), None, Some(0)]);
        cx.update(|window, cx| form.update(cx, |f, cx| f.import(window, cx)));
        wait(&mut cx, "error", &|cx| form.read(cx).error.is_some());
        assert!(cx.update(|_, cx| form.read(cx).error.clone()).unwrap().starts_with("line 3 of the file"));
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)));
        assert_eq!(sql("SELECT * FROM t", sql_split::Kind::Query), "");
        cx.update(|window, cx| window.close_dialog(cx));
        // No header: the columns go by position.
        let form = open(&mut cx, "1,ann\n2,\n");
        assert_eq!(cx.update(|_, cx| form.read(cx).map.clone()), [Some(0), Some(1)]);
        cx.update(|window, cx| form.update(cx, |f, cx| f.import(window, cx)));
        let dialog_gone = |cx: &mut VisualTestContext| {
            for _ in 0..500 {
                cx.run_until_parked();
                if !cx.update(|window, cx| window.has_active_dialog(cx)) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            panic!("the dialog stays: {:?}", cx.update(|_, cx| form.read(cx).error.clone()));
        };
        dialog_gone(&mut cx);
        assert_eq!(sql("SELECT * FROM t ORDER BY id", sql_split::Kind::Query), "1|ann,2|NULL");
        // Read-only: refused before a file is asked for. Protected: a question first.
        let pick = |cx: &mut VisualTestContext, name: &str| cx.update(|window, cx| app.update(cx, |this, cx| this.select_connection(Some(name.into()), window, cx)));
        pick(&mut cx, "iro");
        assert!(target(&mut cx).err().unwrap().contains("read-only"));
        pick(&mut cx, "iprot");
        wait(&mut cx, "schema", &|cx| app.read(cx).import_target("main", "t").is_ok());
        let form = open(&mut cx, "id\n3\n");
        cx.update(|window, cx| form.update(cx, |f, cx| f.import(window, cx)));
        assert!(cx.pending_prompt().unwrap().0.contains("PROTECTED"));
        cx.simulate_prompt_answer("Cancel");
        cx.run_until_parked();
        assert_eq!(sql("SELECT count(*) FROM t", sql_split::Kind::Query), "2");
    }

    /// The component scrolls to a clicked cell, for a pinned one to the first column: undone.
    #[gpui::test]
    fn a_click_on_a_pinned_cell_keeps_the_scroll(tcx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        let names: Vec<String> = (0..80).map(|i| format!("c{i}")).collect();
        let cols: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "int4")).collect();
        cx.update(|_, cx| app.update(cx, |this, _| this.store.put((a.clone(), "SELECT 1".into()), done("SELECT 1", &cols, vec![(0..80).map(db_exec::Value::Int).collect()], false))));
        shown_at(&app, &mut cx, 0);
        cx.update(|window, cx| app.update(cx, |this, cx| this.pin_column(&("c5".into(), 0), true, window, cx)));
        cx.run_until_parked();
        let table = cx.update(|_, cx| app.read(cx).ui.table.clone());
        let scroll = |cx: &mut VisualTestContext| cx.update(|_, cx| table.read(cx).horizontal_scroll_handle.offset().x);
        table.update(&mut cx, |t, cx| t.set_selected_cell(0, 79, cx));
        cx.run_until_parked();
        let x = scroll(&mut cx);
        assert!(x < gpui::px(-500.), "{x:?}");
        // With the mouse (it notes the scroll first) the table stays, with the keys it goes along.
        cx.update(|_, cx| app.update(cx, |this, _| this.ui.pressed_at = Some(x)));
        table.update(&mut cx, |t, cx| t.set_selected_cell(0, 0, cx));
        cx.run_until_parked();
        assert_eq!(scroll(&mut cx), x);
        table.update(&mut cx, |t, cx| t.set_selected_cell(0, 0, cx));
        cx.run_until_parked();
        assert_eq!(scroll(&mut cx), gpui::px(0.));
    }

    /// Pinned and hidden columns move the table's column numbers, never which value is meant.
    #[gpui::test]
    fn pinned_and_hidden_columns(tcx: &mut TestAppContext) {
        use db_exec::Value::Int;
        use gpui_component::table::TableDelegate as _;
        tcx.update(|cx| {
            gpui_component::init(cx);
            crate::keymap::init(cx);
        });
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        let cols = [("a", "int4"), ("b", "int4"), ("c", "int4"), ("d", "int4")];
        let row = |n: i64| vec![Int(n), Int(n + 1), Int(n + 2), Int(n + 3)];
        let put = |cx: &mut VisualTestContext, sql: &str, n: i64| cx.update(|_, cx| app.update(cx, |this, _| this.store.put((a.clone(), sql.into()), done(sql, &cols, vec![row(n)], false))));
        put(&mut cx, "SELECT 1", 10);
        shown_at(&app, &mut cx, 0);
        let id = |n: &str| (n.to_string(), 0);
        let names = |cx: &mut VisualTestContext| {
            cx.run_until_parked();
            cx.update(|_, cx| {
                let t = app.read(cx).ui.table.read(cx);
                (0..t.delegate().columns_count(cx)).map(|i| t.delegate().column(i, cx)).map(|c| format!("{}{}", c.name, if c.fixed.is_some() { "*" } else { "" })).collect::<Vec<_>>().join(" ")
            })
        };
        let selected = |cx: &mut VisualTestContext| cx.update(|_, cx| (app.read(cx).selected(cx), app.read(cx).ui.table.read(cx).selected_cell()));
        // `d` is selected, then pinned: the selection stays on it, at the table's first column.
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.ui.table.update(cx, |t, cx| t.set_selected_cell(0, 3, cx));
                this.pin_column(&id("d"), true, window, cx);
            })
        });
        assert_eq!(names(&mut cx), "d* a b c");
        assert_eq!(selected(&mut cx), (Some((0, 3)), Some((0, 0))));
        cx.update(|window, cx| app.update(cx, |this, cx| this.hide_column(&id("a"), true, window, cx)));
        assert_eq!(names(&mut cx), "d* b c");
        // Saved at once, so the next launch has it.
        let saved = siesta_workspace::load_state(base.path()).columns;
        assert_eq!((saved.len(), &saved[0].pinned, &saved[0].hidden), (1, &vec![id("d")], &vec![id("a")]));
        // The table's third column is the result's `c`: copied, and opened by a double click.
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.ui.table.update(cx, |t, cx| t.set_selected_cell(0, 2, cx));
                this.copy_selection(window, cx);
            })
        });
        assert_eq!(cx.read_from_clipboard().and_then(|c| c.text()).as_deref(), Some("12"));
        cx.update(|_, cx| app.read(cx).ui.table.clone()).update(&mut cx, |_, cx| cx.emit(gpui_component::table::TableEvent::DoubleClickedCell(0, 2)));
        cx.run_until_parked();
        assert_eq!(cx.update(|_, cx| app.read(cx).ui.popup.clone().unwrap().read(cx).source().to_string()), "12");
        cx.update(gpui_component::WindowExt::close_dialog);
        // Another statement of the file with the same columns looks the same, one with others does not.
        put(&mut cx, "SELECT 2", 20);
        shown_at(&app, &mut cx, 2);
        assert_eq!(names(&mut cx), "d* b c");
        cx.update(|_, cx| app.update(cx, |this, _| this.store.put((a.clone(), "SELECT 3".into()), done("SELECT 3", &cols[..2], vec![vec![Int(1), Int(2)]], false))));
        shown_at(&app, &mut cx, 5);
        assert_eq!(names(&mut cx), "a b");
        // The last shown column stays.
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.hide_column(&id("a"), true, window, cx);
                this.hide_column(&id("b"), true, window, cx);
            })
        });
        assert_eq!(names(&mut cx), "b");
        // A right click on a heading: its menu's first item pins the column.
        cx.simulate_resize(gpui::size(gpui::px(1200.), gpui::px(800.)));
        cx.run_until_parked();
        for (y, x) in (440..620).step_by(8).flat_map(|y| [260, 280, 300, 320].map(|x| (y, x))) {
            let at = gpui::point(gpui::px(x as f32), gpui::px(y as f32));
            cx.simulate_mouse_down(at, gpui::MouseButton::Right, gpui::Modifiers::default());
            cx.simulate_mouse_up(at, gpui::MouseButton::Right, gpui::Modifiers::default());
            cx.run_until_parked();
            cx.simulate_keystrokes("down enter");
            if names(&mut cx) == "b*" {
                break;
            }
            cx.simulate_keystrokes("escape");
        }
        assert_eq!(names(&mut cx), "b*");
        cx.update(|window, cx| app.update(cx, |this, cx| this.pin_column(&id("b"), false, window, cx)));
        // The dialog renders, "Show all" brings everything back.
        cx.update(|window, cx| app.update(cx, |this, cx| this.open_columns(window, cx)));
        cx.run_until_parked();
        cx.update(|window, cx| app.update(cx, |this, cx| this.show_all_columns(window, cx)));
        assert_eq!(names(&mut cx), "a b");
        // The next launch: the columns are as they were left.
        let (app2, mut cx2) = open_app(tcx, ws.path(), base.path(), Some(a.clone()));
        cx2.update(|_, cx| app2.update(cx, |this, _| this.store.put((a.clone(), "SELECT 1".into()), done("SELECT 1", &cols, vec![row(1)], false))));
        shown_at(&app2, &mut cx2, 0);
        assert_eq!(cx2.update(|_, cx| { let g = app2.read(cx).ui.table.read(cx).delegate(); g.cols.clone() }), [3, 1, 2]);
    }

    #[gpui::test]
    fn db_tab_inserts_the_select_after_the_current_statement(tcx: &mut TestAppContext) {
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(ws.path().join("collections/a.sql")));
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.select_connection(Some("dev".into()), window, cx);
                let key = this.doc().unwrap().schema_key().unwrap();
                this.schemas.borrow_mut().schemas.insert(key, std::sync::Arc::new(demo_schema()));
            })
        });
        // The tree: `public` is the default schema, both are listed.
        let rows = cx.update(|_, cx| {
            app.update(cx, |this, _| {
                let key = this.doc().unwrap().schema_key().unwrap();
                crate::dbtab::rows(&this.schemas.borrow().schemas[&key], "", &this.db_toggled)
            })
        });
        assert_eq!(rows.len(), 4);
        // The cursor is on the first statement: the new one goes right below it and becomes the active one.
        let ok = cx.update(|window, cx| app.update(cx, |this, cx| this.insert_select("public", "users", window, cx)));
        assert!(ok);
        // A blank line separates it from the statement above (the picked connection is the first line).
        assert_eq!(text_of(&app, &mut cx), "-- @connection dev\nSELECT 1;\n\nSELECT * FROM users;\n\nSELECT 2;\n\n-- @name third\nSELECT 3;\n");
        let active = cx.update(|_, cx| {
            let d = app.read(cx).doc().unwrap();
            let src = d.editor.read(cx).value();
            d.active_statement().map(|s| (s.line, s.text(&src).to_string()))
        });
        assert_eq!(active, Some((4, "SELECT * FROM users".to_string())));
        assert_eq!(cursor_line(&app, &mut cx), 3);
        // Outside the default schema the name is qualified; a statement without `;` gets one.
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                // The connection is the file's first line, so new text keeps it.
                this.docs[0].editor.update(cx, |s, cx| s.set_value("-- @connection dev\nSELECT 1", window, cx));
                this.docs[0].reparse(cx);
                assert!(this.insert_select("analytics", "events", window, cx));
            })
        });
        assert_eq!(text_of(&app, &mut cx), "-- @connection dev\nSELECT 1;\n\nSELECT * FROM analytics.events;");
        // "Insert name" replaces the selection.
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.docs[0].editor.update(cx, |s, cx| s.set_value("-- @connection dev\nSELECT  FROM x", window, cx));
                this.docs[0].reparse(cx);
                this.docs[0].editor.update(cx, |s, cx| s.set_cursor_position(gpui_component::input::Position::new(1, 7), window, cx));
                this.insert_name("public", "users", window, cx);
            })
        });
        assert_eq!(text_of(&app, &mut cx), "-- @connection dev\nSELECT users FROM x");
    }

    #[gpui::test]
    fn completion_provider_offers_tables_after_from(tcx: &mut TestAppContext) {
        use gpui_component::input::{CompletionProvider as _, Rope};
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(ws.path().join("collections/a.sql")));
        cx.update(|window, cx| {
            app.update(cx, |this, cx| {
                this.select_connection(Some("dev".into()), window, cx);
                let key = this.doc().unwrap().schema_key().unwrap();
                this.schemas.borrow_mut().schemas.insert(key, std::sync::Arc::new(demo_schema()));
            })
        });
        let lang = cx.update(|_, cx| crate::lang::Lang(app.read(cx).doc().unwrap().lang.clone()));
        let ask = |cx: &mut VisualTestContext, sql: &str| -> Vec<String> {
            let (text, offset) = (Rope::from(sql), sql.len());
            let ctx = lsp_types::CompletionContext { trigger_kind: lsp_types::CompletionTriggerKind::INVOKED, trigger_character: None };
            let task = cx.update(|window, cx| lang.completions(&text, offset, ctx, window, cx));
            match cx.foreground_executor().block_test(task).unwrap() {
                lsp_types::CompletionResponse::Array(items) => items.into_iter().map(|i| i.label).collect(),
                lsp_types::CompletionResponse::List(l) => l.items.into_iter().map(|i| i.label).collect(),
            }
        };
        assert_eq!(ask(&mut cx, "SELECT * FROM "), ["analytics.events", "users"]);
        assert_eq!(ask(&mut cx, "SELECT * FROM us"), ["users"]);
        assert_eq!(ask(&mut cx, "SELECT * FROM users u WHERE u."), ["id"]);
        // Directives need no schema; a string needs nothing at all.
        assert_eq!(ask(&mut cx, "-- @conf"), ["confirm"]);
        assert!(ask(&mut cx, "SELECT 'FROM us").is_empty());
        // The provider follows the picked connection: none, no tables.
        cx.update(|window, cx| app.update(cx, |this, cx| this.select_connection(None, window, cx)));
        assert!(ask(&mut cx, "SELECT * FROM ").is_empty());
    }

    #[test]
    fn db_error_text_is_first_line_truncated() {
        assert_eq!(super::db_error_text("password authentication failed\nDETAIL: x"), "Can't list databases: password authentication failed");
        let long = "x".repeat(200);
        assert_eq!(super::db_error_text(&long), format!("Can't list databases: {}…", "x".repeat(80)));
    }

    #[gpui::test]
    fn database_list_failure_shows_error_and_retry(tcx: &mut TestAppContext) {
        use super::DbRow;
        use crate::runner::DbList;
        let (ws, base) = (workspace(), tempfile::tempdir().unwrap());
        let a = ws.path().join("collections/a.sql");
        let (app, mut cx) = open_app(tcx, ws.path(), base.path(), Some(a));
        cx.update(|window, cx| app.update(cx, |this, cx| this.select_connection(Some("dev".into()), window, cx)));
        let key = cx.update(|_, cx| crate::schema_cache::key(&app.read(cx).doc().unwrap().conns.connections["dev"]));
        let rows = |app: &Entity<Siesta>, cx: &mut VisualTestContext| cx.update(|_, cx| app.read(cx).db_rows().unwrap());
        let set = |cx: &mut VisualTestContext, l: DbList| cx.update(|_, cx| app.update(cx, |this, _| _ = this.db_lists.insert(key.clone(), l)));
        set(&mut cx, DbList::Failed("28P01 password authentication failed".into()));
        assert_eq!(rows(&app, &mut cx), vec![DbRow::Error("Can't list databases: 28P01 password authentication failed".into()), DbRow::Retry]);
        set(&mut cx, DbList::Ready(vec!["app".into()]));
        assert_eq!(rows(&app, &mut cx), vec![DbRow::Database("app".into()), DbRow::Refresh]);
    }
}
