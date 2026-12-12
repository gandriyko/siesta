//! The result panel: per-statement results (`Store`), the table (gpui-component `DataTable`),
//! header, tabs (Plan | Table | Record | JSON | Raw | Messages | Query), pagination, sorting and the filter row.
//!
//! The panel shows the result of the statement under the cursor (or the pinned one). Page, sort
//! and filter changes run the statement again in the same session while the previous page stays
//! on screen.

use std::{
    collections::HashMap,
    ops::Range,
    path::{Path, PathBuf},
    rc::Rc,
    sync::Arc,
    time::Instant,
};

use db_conn::Driver;
use db_exec::{DbError, Outcome, Page, Value};
use gpui::{prelude::FluentBuilder as _, *};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, IconName, Selectable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    h_flex,
    input::{EditorState, Input, InputEvent, InputState, RopeExt as _},
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenu, PopupMenuItem},
    tab::{Tab as TabItem, TabBar},
    table::{Column, DataTable, TableDelegate, TableEvent, TableState},
    v_flex,
};
use sql_split::{Dialect, Kind};

use crate::{Siesta, RUN_KEY, doc::dialect_of, format::*, runner::Spec};

/// Lines a hover tip shows; the rest is one line pointing at the value dialog.
const TIP_LINES: usize = 2000;
/// Characters of one line a hover tip keeps.
const TIP_LINE_CHARS: usize = 4000;

/// Token kinds of a pretty-printed JSON line, named after the theme's syntax styles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tok {
    Key,
    Str,
    Num,
    Bool,
    Null,
}

impl Tok {
    fn style(self) -> &'static str {
        match self {
            Tok::Key => "property",
            Tok::Str => "string",
            Tok::Num => "number",
            Tok::Bool => "boolean",
            Tok::Null => "constant",
        }
    }
}

/// Byte ranges of the tokens of one line of `serde_json::to_string_pretty` output (a cut-off
/// line just ends inside its token). Punctuation stays unstyled.
fn json_tokens(line: &str) -> Vec<(Range<usize>, Tok)> {
    let b = line.as_bytes();
    let (mut out, mut i) = (vec![], 0);
    while i < b.len() {
        let start = i;
        match b[i] {
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    i += if b[i] == b'\\' { 2 } else { 1 };
                }
                i = (i + 1).min(b.len());
                let key = line[i..].trim_start().starts_with(':');
                out.push((start..i, if key { Tok::Key } else { Tok::Str }));
            }
            b'-' | b'0'..=b'9' => {
                while i < b.len() && matches!(b[i], b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9') {
                    i += 1;
                }
                out.push((start..i, Tok::Num));
            }
            b't' | b'f' | b'n' => {
                while i < b.len() && b[i].is_ascii_alphabetic() {
                    i += 1;
                }
                out.push((start..i, if b[start] == b'n' { Tok::Null } else { Tok::Bool }));
            }
            _ => i += 1,
        }
    }
    out
}

/// The hover tip of a JSON cell: the document pretty-printed and highlighted, scrollable both ways.
struct JsonTip {
    lines: Vec<SharedString>,
}

impl JsonTip {
    fn new(j: &serde_json::Value) -> Self {
        let pretty = serde_json::to_string_pretty(j).unwrap_or_default();
        let total = pretty.lines().count();
        let mut lines: Vec<SharedString> = pretty
            .lines()
            .take(TIP_LINES)
            .map(|l| if l.len() > TIP_LINE_CHARS { format!("{}…", l.chars().take(TIP_LINE_CHARS).collect::<String>()).into() } else { l.to_string().into() })
            .collect();
        if total > TIP_LINES {
            lines.push(format!("… {} more lines: double-click the cell for the whole value", total - TIP_LINES).into());
        }
        Self { lines }
    }
}

impl Render for JsonTip {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // A hoverable tip survives clicks (GPUI only hides plain tooltips on mouse down): once a
        // double click opened the value dialog, draw nothing.
        if gpui_component::WindowExt::has_active_dialog(window, cx) {
            return div().id("json-tip");
        }
        let t = cx.theme();
        let syntax = t.highlight_theme.clone();
        let lines = self.lines.iter().map(|l| {
            let runs: Vec<(Range<usize>, HighlightStyle)> = json_tokens(l).into_iter().filter_map(|(r, k)| Some((r, syntax.style(k.style())?))).collect();
            div().whitespace_nowrap().child(StyledText::new(l.clone()).with_highlights(runs))
        });
        div()
            .id("json-tip")
            .max_w(px(640.))
            .max_h(px(420.))
            .overflow_scroll()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(t.border)
            .bg(t.popover)
            .text_color(t.popover_foreground)
            .shadow_md()
            .font_family(t.mono_font_family.clone())
            // Smaller than the grid, so more of the document fits.
            .text_size(t.mono_font_size * 0.8)
            .children(lines)
    }
}

/// A statement of a file: where its result lives. Edit the text and it is a new statement.
pub type Key = (PathBuf, String);

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
pub enum Tab {
    /// The table.
    #[default]
    Result,
    /// The row selected in the table as a list of fields (name, type, value): for wide results.
    Record,
    /// The page's rows as a JSON array of objects (Elasticsearch: the documents).
    Json,
    /// The server's JSON (Elasticsearch: the whole response; MongoDB: the documents as extended JSON).
    Raw,
    /// EXPLAIN output as a tree; only when it parsed.
    Plan,
    Messages,
    Query,
}

impl Tab {
    /// A way to see the rows (remembered per file), not the run's metadata.
    pub fn is_view(self) -> bool {
        matches!(self, Tab::Result | Tab::Record | Tab::Json | Tab::Raw)
    }
}

/// A finished run of one statement.
pub struct Done {
    /// What ran (parameter values in).
    pub text: String,
    pub bound: Option<Arc<crate::runner::Bound>>,
    pub kind: Kind,
    /// The page that was asked for (offset, size, sort, filters).
    pub page: Page,
    /// Where the statement was in the editor when it ran.
    pub range: Option<std::ops::Range<usize>>,
    pub conn: String,
    /// The database it ran on (`None` = the server's default).
    pub database: Option<String>,
    pub color: Option<String>,
    pub driver: Driver,
    pub result: Result<Outcome, DbError>,
    /// `EXPLAIN` output read as a tree (parsed once, when the run finished).
    pub plan: Option<Arc<db_exec::plan::Plan>>,
}

impl Done {
    /// `connection · database` (just the connection when no database is known).
    pub fn label(&self) -> String {
        match &self.database {
            Some(db) => format!("{} · {db}", self.conn),
            None => self.conn.clone(),
        }
    }

    pub fn outcome(&self) -> Option<&Outcome> {
        self.result.as_ref().ok()
    }

    pub fn dialect(&self) -> Dialect {
        dialect_of(self.driver)
    }

    /// The server pages, sorts and filters this result. Not so for statements that cannot be
    /// wrapped, nor for queries that ran unwrapped (repeated column names): those sort locally.
    pub fn paged(&self) -> bool {
        self.kind == Kind::Query && self.outcome().is_none_or(|o| o.wrapped)
    }
}

#[derive(Default)]
pub struct Entry {
    /// Bumped by every new result or local re-sort: the table reloads when it changes.
    pub id: u64,
    pub running: Option<Instant>,
    /// The run in progress is an export; the rows written so far.
    pub exporting: Option<Arc<std::sync::atomic::AtomicU64>>,
    pub done: Option<Arc<Done>>,
    /// The page the next run asks for; `done.page` is the one on screen.
    pub page: Page,
    /// "Count all": the filters it was counted with, and the count.
    pub count: Option<(Vec<(String, String)>, u64)>,
    pub tab: Tab,
    /// Plan nodes folded in the Plan tab; cleared by a new result.
    pub plan_folded: std::collections::HashSet<usize>,
}

#[derive(Default)]
pub struct Store {
    pub entries: HashMap<Key, Entry>,
    /// The statements of the latest multi-statement run per file (empty: a single statement ran).
    pub batches: HashMap<PathBuf, Vec<Key>>,
    pub last: Option<(PathBuf, Vec<Spec>)>,
    /// The view (Table / JSON / Raw) last picked per file; a fresh run opens in it.
    // ponytail: in memory only; persist in state.json if it should survive a restart.
    pub views: HashMap<PathBuf, Tab>,
    /// Pinned and hidden columns, in memory too.
    pub layouts: HashMap<crate::columns::Key, crate::columns::Layout>,
}

impl Store {
    /// Put a finished result in place (used by the run pipeline, and by tests).
    #[cfg(test)]
    pub fn put(&mut self, key: Key, done: Done) {
        let e = self.entries.entry(key).or_default();
        e.id += 1;
        e.page = done.page.clone();
        e.done = Some(Arc::new(done));
    }
}

/// What the pin takes in the heading of a pinned column.
const PIN_W: Pixels = px(18.);

/// The table's data and look.
pub struct Grid {
    view: WeakEntity<Siesta>,
    pub done: Option<Arc<Done>>,
    /// Display order of the rows (identity, or the local sort).
    pub order: Vec<usize>,
    /// The columns as the table shows them: indexes into the result's, the first `pinned` in place.
    /// The table's own column numbers count these; everywhere else a column is the result's.
    pub cols: Vec<usize>,
    pinned: usize,
    numeric: Vec<bool>,
    widths: Vec<Pixels>,
    sort: Vec<(String, bool)>,
    null_text: String,
    preview_bytes: usize,
    pub filters: Vec<Entity<InputState>>,
    show_filters: bool,
    /// The result has a JSON column (or text cells that are JSON objects / arrays): the toggle shows.
    pub has_json: bool,
    /// JSON preview on: lines per cell (0 = off) and the row height that fits them.
    json_lines: usize,
    line_h: Pixels,
    row_h: Pixels,
    /// First lines of the pretty-printed JSON per (row in `done`, column); only with the preview on.
    previews: HashMap<(usize, usize), Vec<String>>,
    /// Edit mode: which columns can be edited (empty: not editing), and the pending values per
    /// (row in `done`, column).
    pub editable: Vec<bool>,
    pub changes: crate::edit::Changes,
    /// The cell edited in place: (display row, column, its field).
    pub editing: Option<(usize, usize, Entity<InputState>)>,
    /// What a cell draws, per (row in `done`, column), made on its first render: the table renders
    /// all visible cells on every frame (a caret blink in the edited cell is one), so formatting
    /// and JSON parsing happen once per result, not per frame.
    cells: HashMap<(usize, usize), Rc<Cell>>,
}

/// A cell ready to draw.
struct Cell {
    text: SharedString,
    /// The document of a JSON cell (its hover tip).
    json: Option<Arc<serde_json::Value>>,
    null: bool,
    bytes: bool,
}

impl Grid {
    fn new(view: WeakEntity<Siesta>) -> Self {
        Grid {
            view,
            done: None,
            order: vec![],
            cols: vec![],
            pinned: 0,
            numeric: vec![],
            widths: vec![],
            sort: vec![],
            null_text: "NULL".into(),
            preview_bytes: 8 * 1024,
            filters: vec![],
            show_filters: false,
            has_json: false,
            json_lines: 0,
            line_h: px(18.),
            row_h: px(30.),
            previews: HashMap::new(),
            editable: vec![],
            changes: Default::default(),
            editing: None,
            cells: HashMap::new(),
        }
    }

    /// The drawable cell at (row in `done`, column), made once.
    fn cell(&mut self, ri: usize, col: usize) -> Option<Rc<Cell>> {
        if let Some(c) = self.cells.get(&(ri, col)) {
            return Some(c.clone());
        }
        let v = self.outcome()?.rows.get(ri)?.get(col)?;
        let c = Rc::new(Cell {
            text: cell_display(v, &self.null_text, self.preview_bytes).into(),
            json: cell_json(v).map(|j| Arc::new(j.into_owned())),
            null: matches!(v, Value::Null),
            bytes: matches!(v, Value::Bytes(_)),
        });
        self.cells.insert((ri, col), c.clone());
        Some(c)
    }

    pub(crate) fn lay_out(&mut self, cols: Vec<usize>, pinned: usize, widths: &[(usize, Pixels)]) {
        for &(c, w) in widths {
            if let Some(old) = self.widths.get_mut(c) {
                *old = w;
            }
        }
        // Room for the pin in the heading, given once and taken back when the column is unpinned.
        let before = self.cols[..self.pinned].to_vec();
        for (c, w) in self.widths.iter_mut().enumerate() {
            match (before.contains(&c), cols[..pinned].contains(&c)) {
                (false, true) => *w += PIN_W,
                (true, false) => *w -= PIN_W,
                _ => {}
            }
        }
        (self.cols, self.pinned) = (cols, pinned);
    }

    /// Where the table shows the result's column `col`; `None`: hidden.
    pub fn shown_col(&self, col: usize) -> Option<usize> {
        self.cols.iter().position(|&c| c == col)
    }

    /// Whether the rows are tall (the JSON preview is on and there is JSON to show).
    pub fn tall(&self) -> bool {
        self.json_lines > 0 && self.has_json
    }

    pub fn outcome(&self) -> Option<&Outcome> {
        self.done.as_ref().and_then(|d| d.outcome())
    }

    /// The value of the result's column `col` in the display row `row`.
    pub fn value(&self, row: usize, col: usize) -> Option<&Value> {
        self.outcome()?.rows.get(*self.order.get(row)?)?.get(col)
    }

    /// `json_lines`: lines of JSON per cell, 0 = no preview; `mono`: the monospace font size they use.
    #[allow(clippy::too_many_arguments)]
    fn load(&mut self, done: Arc<Done>, sort: Vec<(String, bool)>, null_text: &str, preview_bytes: usize, fs: Pixels, json_lines: usize, mono: Pixels) {
        let mut order = vec![];
        let (mut numeric, mut widths) = (vec![], vec![]);
        let mut previews = HashMap::new();
        self.has_json = false;
        if let Some(o) = done.outcome() {
            // ponytail: JSON is looked for in the first 200 rows; a column that only has JSON later gets no preview.
            self.has_json = o.rows.iter().take(200).any(|r| r.iter().any(|v| cell_json(v).is_some()));
            if json_lines > 0 && self.has_json {
                for (ri, r) in o.rows.iter().enumerate() {
                    for (ci, v) in r.iter().enumerate() {
                        if let Some(j) = cell_json(v) {
                            previews.insert((ri, ci), json_preview(&j, json_lines));
                        }
                    }
                }
            }
            // The server sorted wrappable statements; the others are sorted here ("local").
            order = if done.paged() { (0..o.rows.len()).collect() } else { sort_order(&o.rows, &o.columns, &sort) };
            for (i, c) in o.columns.iter().enumerate() {
                let sample = o.rows.iter().take(50).map(|r| cell_display(&r[i], null_text, 64).chars().count());
                let chars = sample.chain([c.name.chars().count() + 3, c.type_name.chars().count()]).max().unwrap_or(4);
                widths.push((fs * 0.62 * chars as f32 + px(28.)).clamp(px(64.), px(360.)));
                numeric.push(is_numeric_column(&o.rows, i));
            }
        }
        (self.cols, self.pinned) = ((0..widths.len()).collect(), 0);
        (self.done, self.order, self.numeric, self.widths, self.sort) = (Some(done), order, numeric, widths, sort);
        (self.null_text, self.preview_bytes) = (null_text.to_string(), preview_bytes);
        self.json_lines = if previews.is_empty() { 0 } else { json_lines };
        self.line_h = mono * 1.4;
        self.row_h = self.line_h * json_lines as f32 + px(10.);
        self.previews = previews;
        self.cells.clear();
    }
}

impl TableDelegate for Grid {
    fn columns_count(&self, _: &App) -> usize {
        self.cols.len()
    }

    fn rows_count(&self, _: &App) -> usize {
        self.order.len()
    }

    fn column(&self, ix: usize, _: &App) -> Column {
        let pinned = ix < self.pinned;
        let ix = self.cols[ix];
        let name = self.outcome().map_or_else(String::new, |o| o.columns[ix].name.clone());
        let c = Column::new(name.clone(), name).width(self.widths.get(ix).copied().unwrap_or(px(120.))).resizable(true).movable(false).selectable(true);
        let c = if pinned { c.fixed_left() } else { c };
        if self.numeric.get(ix) == Some(&true) { c.text_right() } else { c }
    }

    /// Name and type, the sort mark, and (with Cmd+Alt+F) the filter field. A click sorts.
    fn render_th(&mut self, ix: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let pinned = ix < self.pinned;
        let all_shown = self.outcome().is_some_and(|o| o.columns.len() == self.cols.len());
        let Some((ix, col)) = self.cols.get(ix).and_then(|&ix| Some((ix, self.outcome()?.columns.get(ix)?.clone()))) else { return div().into_any_element() };
        let id = self.outcome().map(|o| crate::columns::ids(&o.columns)[ix].clone()).unwrap_or_default();
        let t = cx.theme();
        let mark =self.sort.iter().position(|(n, _)| *n == col.name).map(|i| {
            let arrow = if self.sort[i].1 { "↓" } else { "↑" };
            if self.sort.len() > 1 { format!("{arrow}{}", i + 1) } else { arrow.to_string() }
        });
        let view = self.view.clone();
        let name = col.name.clone();
        let local = self.done.as_ref().is_some_and(|d| !d.paged());
        // Edit mode: read-only columns are muted.
        let read_only = !self.editable.is_empty() && self.editable.get(ix) != Some(&true);
        let head = div()
            .id(("th", ix))
            .w_full()
            .cursor_pointer()
            .when(read_only, |d| d.text_color(t.muted_foreground))
            .on_click(move |ev: &ClickEvent, window, cx| {
                let shift = ev.modifiers().shift;
                view.update(cx, |this, cx| this.sort_by(name.clone(), shift, window, cx)).ok();
            })
            .child(
                h_flex()
                    .gap_1()
                    .items_baseline()
                    .when(pinned, |d| {
                        let (view, id) = (self.view.clone(), id.clone());
                        d.child(
                            div()
                                .id(("th-pin", ix))
                                .flex_none()
                                .self_center()
                                .child(Icon::default().data(include_bytes!("../assets/pin.svg")).size(t.font_size * 0.85).text_color(t.primary))
                                .tooltip(|window, cx| gpui_component::tooltip::Tooltip::new("Pinned: click to unpin").build(window, cx))
                                // Not the heading's click: that one sorts.
                                .on_click(move |_, window, cx| {
                                    cx.stop_propagation();
                                    view.update(cx, |this, cx| this.pin_column(&id, false, window, cx)).ok();
                                }),
                        )
                    })
                    .child(div().truncate().font_weight(FontWeight::SEMIBOLD).child(col.name.clone()))
                    .children(mark.map(|m| div().flex_none().text_color(t.primary).child(if local { format!("{m} local") } else { m }))),
            )
            // Only names in the header; the type is a hover away.
            .tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(col.type_name.clone()).build(window, cx));
        let view = self.view.clone();
        let head = head.context_menu(move |menu, _, _| {
            let item = |label: &'static str, run: fn(&mut Siesta, &crate::columns::ColId, &mut Window, &mut Context<Siesta>)| {
                let (view, id) = (view.clone(), id.clone());
                PopupMenuItem::new(label).on_click(move |_, window, cx| {
                    view.update(cx, |this, cx| run(this, &id, window, cx)).ok();
                })
            };
            menu.item(if pinned { item("Unpin column", |this, id, window, cx| this.pin_column(id, false, window, cx)) } else { item("Pin column", |this, id, window, cx| this.pin_column(id, true, window, cx)) })
                .item(item("Hide column", |this, id, window, cx| this.hide_column(id, true, window, cx)))
                .when(!all_shown, |m| m.item(item("Show all columns", |this, _, window, cx| this.show_all_columns(window, cx))))
                .separator()
                .item(item("Columns…", |this, _, window, cx| this.open_columns(window, cx)))
        });
        let filter = self.show_filters.then(|| self.filters.get(ix).cloned()).flatten().map(|input| {
            // A click in the field must not sort.
            div().id(("th-filter", ix)).w_full().pt_1().on_click(|_, _, cx| cx.stop_propagation()).child(Input::new(&input).small().cleanable(true))
        });
        v_flex().w_full().child(head).children(filter).into_any_element()
    }

    /// With the JSON preview on, every row is as tall as N lines: gpui-component's table takes the
    /// row height from the row element itself (`render_tr`) and its list measures the first row.
    fn render_tr(&mut self, row_ix: usize, _: &mut Window, _: &mut Context<TableState<Self>>) -> Stateful<Div> {
        let tr = div().id(("row", row_ix));
        if self.tall() { tr.h(self.row_h) } else { tr }
    }

    fn render_td(&mut self, row: usize, col: usize, _: &mut Window, cx: &mut Context<TableState<Self>>) -> impl IntoElement {
        let Some(&col) = self.cols.get(col) else { return div().into_any_element() };
        // Edited in place: the field, which keeps its clicks (they must not reselect the table)
        // and turns Esc into cancel.
        if let Some((_, _, input)) = self.editing.as_ref().filter(|(r, c, _)| (*r, *c) == (row, col)) {
            let view = self.view.clone();
            return div()
                .id(("cell-edit", col))
                .w_full()
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                // Only Enter (keep) and Esc (cancel) leave the field; no other key reaches another
                // cell. Enter arrives as the table's `OpenCell` (see `open_selected`).
                .map(|d| edit_keys(d, view))
                // Bare text: the selected cell's own frame is the only border. `small`, as the table
                // (`DataTable::small`): the same font size as the other cells.
                .child(Input::new(input).appearance(false).small().p_0())
                .into_any_element();
        }
        let Some(&ri) = self.order.get(row) else { return div().into_any_element() };
        let Some(cell) = self.cell(ri, col) else { return div().into_any_element() };
        let t = cx.theme();
        // A pending edit: the new value, highlighted, until it is saved or discarded.
        if let Some(new) = self.order.get(row).and_then(|r| self.changes.get(&(*r, col))) {
            return div()
                .w_full()
                .truncate()
                .px_1()
                .rounded_sm()
                .bg(t.warning.opacity(0.22))
                .when(new.is_none(), |d| d.italic())
                .child(new.as_ref().map_or_else(|| self.null_text.clone(), |v| cell_display(&v.as_value(), &self.null_text, self.preview_bytes)))
                .into_any_element();
        }
        // JSON cells: hovering shows the whole document, formatted; the tip stays while the
        // pointer is on it, so it can be scrolled.
        let json_tip = |el: Div| -> AnyElement {
            let Some(j) = cell.json.clone() else { return el.into_any_element() };
            el.id(("json-cell", col)).hoverable_tooltip(move |_, cx| cx.new(|_| JsonTip::new(&j)).into()).into_any_element()
        };
        if let Some(lines) = self.previews.get(&(ri, col)) {
            let (mono, size, line_h) = (t.mono_font_family.clone(), t.mono_font_size, self.line_h);
            return json_tip(div().w_full().font_family(mono).text_size(size).children(lines.iter().map(|l| div().w_full().h(line_h).truncate().child(l.clone()))));
        }
        json_tip(
            div()
                .w_full()
                .truncate()
                .when(cell.null, |d| d.italic().text_color(t.muted_foreground))
                .when(cell.bytes, |d| d.text_color(t.muted_foreground))
                .when(self.numeric.get(col) == Some(&true), |d| d.text_right())
                .child(cell.text.clone()),
        )
    }

    fn context_menu(&mut self, row: usize, menu: gpui_component::menu::PopupMenu, _: &mut Window, _: &mut Context<TableState<Self>>) -> gpui_component::menu::PopupMenu {
        let item = |label: &'static str, what: fn(&mut Siesta, usize, &mut Window, &mut Context<Siesta>)| {
            let view = self.view.clone();
            PopupMenuItem::new(label).on_click(move |_, window, cx| {
                view.update(cx, |this, cx| what(this, row, window, cx)).ok();
            })
        };
        let menu = menu.item(item("Copy row", Siesta::copy_row_tsv)).item(item("Copy as JSON", Siesta::copy_row_json)).item(item("Copy as INSERT", Siesta::copy_row_insert));
        let sql = self.done.as_ref().is_some_and(|d| d.dialect().is_sql() && d.kind == Kind::Query);
        let menu = if sql { menu.separator().item(item("Related rows…", |this, _, window, cx| this.related_rows(window, cx))) } else { menu };
        if self.editable.is_empty() {
            return menu;
        }
        menu.separator().item(item("Set cell to NULL", |this, row, window, cx| this.set_selected(true, row, window, cx))).item(item("Revert cell", |this, row, window, cx| this.set_selected(false, row, window, cx)))
    }

    fn cell_text(&self, row: usize, col: usize, _: &App) -> String {
        self.cols.get(col).and_then(|&c| self.value(row, c)).map(tsv_cell).unwrap_or_default()
    }
}

/// The keys of the in-place field. A key may arrive as a binding of the field (Input context), of
/// the table (`SelectUp`, `SelectNextColumn`… run when the field lets an arrow through), or, when
/// nothing binds it, as a plain key (Tab would type a tab). The wrapper sits between the table and
/// the field, so its capture listeners see all of them first: the table's navigation is swallowed,
/// ↑ / ↓ / Tab do nothing, Esc cancels. ← / → stay the field's (the caret).
fn edit_keys(d: Stateful<Div>, view: WeakEntity<Siesta>) -> Stateful<Div> {
    use gpui_base::actions as a;
    use gpui_component::input as i;
    fn swallow<A: Action>(d: Stateful<Div>) -> Stateful<Div> {
        d.capture_action(|_: &A, _, cx| cx.stop_propagation())
    }
    let commit = {
        let view = view.clone();
        move |_: &i::Enter, window: &mut Window, cx: &mut App| {
            cx.stop_propagation();
            view.update(cx, |this, cx| this.commit_inline(window, cx)).ok();
        }
    };
    let d = d.capture_action(commit);
    let cancel = move |window: &mut Window, cx: &mut App| {
        cx.stop_propagation();
        view.update(cx, |this, cx| this.cancel_inline(window, cx)).ok();
    };
    let d = [swallow::<a::SelectUp>, swallow::<a::SelectDown>, swallow::<a::SelectPrevColumn>, swallow::<a::SelectNextColumn>, swallow::<a::SelectFirst>, swallow::<a::SelectLast>, swallow::<a::SelectPageUp>, swallow::<a::SelectPageDown>]
        .into_iter()
        .chain([swallow::<i::MoveUp>, swallow::<i::MoveDown>, swallow::<i::IndentInline>, swallow::<i::OutdentInline>])
        .fold(d, |d, f| f(d));
    let (c1, c2) = (cancel.clone(), cancel.clone());
    d.capture_action(move |_: &i::Escape, window, cx| c1(window, cx))
        .capture_action(move |_: &a::Cancel, window, cx| c2(window, cx))
        .capture_key_down(move |ev: &KeyDownEvent, window, cx| match ev.keystroke.key.as_str() {
            "tab" | "up" | "down" => cx.stop_propagation(),
            "escape" => cancel(window, cx),
            _ => {}
        })
}

/// Everything the panel keeps besides the results themselves.
pub struct Ui {
    pub table: Entity<TableState<Grid>>,
    /// Messages and Query tabs: a read-only editor, loaded when what it shows changes.
    meta: Entity<EditorState>,
    meta_shown: Option<(Key, u64, Tab)>,
    /// JSON and Raw tabs: a folding read-only JSON viewer with a JSONPath filter (as the value popup).
    json: Entity<EditorState>,
    json_filter: Entity<InputState>,
    /// (statement, result id, tab) the viewer holds, and its unfiltered text.
    json_shown: Option<(Key, u64, Tab)>,
    json_source: String,
    filter_cols: Vec<String>,
    filter_subs: Vec<Subscription>,
    pub filters_open: bool,
    /// (statement, result id, filter row visible, JSON preview lines): what the table currently holds.
    shown: Option<(Key, u64, bool, usize)>,
    /// The header's JSON preview toggle for this session; `None` follows `results.json_preview_lines`.
    pub json_on: Option<bool>,
    pub pinned: Option<Key>,
    /// The table's horizontal scroll when the mouse went down (see `keep_scroll`).
    pub(crate) pressed_at: Option<Pixels>,
    /// The right-click menu of a table cell, and where it opened.
    pub cell_menu: Option<(Point<Pixels>, Entity<PopupMenu>, Subscription)>,
    pub popup: Option<Entity<crate::value_popup::Popup>>,
    /// Edit mode of one result (the header's Edit button).
    pub edit: Option<crate::edit::Edit>,
    /// The Record tab's keys (↑ / ↓, Enter, Cmd+C). Its row and highlighted field are the table's
    /// selected cell, so both tabs show the same place.
    pub record_focus: FocusHandle,
    /// The Record tab's list, and the (result, row, field) it last scrolled to: the highlighted
    /// field is brought into view when it changes or the tab opens, never against the user's own scrolling.
    pub record_scroll: ScrollHandle,
    record_scrolled: std::cell::Cell<Option<(usize, usize, usize)>>,
    _subs: Vec<Subscription>,
}

impl Ui {
    pub fn new(view: WeakEntity<Siesta>, window: &mut Window, cx: &mut Context<Siesta>) -> Self {
        let table = cx.new(|cx| {
            TableState::new(Grid::new(view), window, cx).cell_selectable(true).row_header(false).col_selectable(false).row_selectable(false).sortable(false).col_movable(false)
        });
        let meta = cx.new(|cx| {
            let mut s = EditorState::new(window, cx).line_number(false).soft_wrap(true).folding(false).searchable(true).replaceable(false);
            s.set_readonly(true, cx);
            s
        });
        let subs = vec![cx.subscribe_in(&table, window, |this, _, ev: &TableEvent, window, cx| {
            // A single click only selects (it must be possible to select and copy);
            // a double click, Enter or Space opens the value.
            let col = |this: &Siesta, c: usize, cx: &App| this.ui.table.read(cx).delegate().cols.get(c).copied();
            match ev {
                TableEvent::DoubleClickedCell(r, c) => {
                    if let Some(c) = col(this, *c, cx) {
                        this.open_cell(*r, c, window, cx);
                    }
                }
                TableEvent::RightClickedCell(r, c) => {
                    if let Some(c) = col(this, *c, cx) {
                        this.open_cell_menu(*r, c, window, cx);
                    }
                }
                TableEvent::SelectCell(r, c) => {
                    this.keep_scroll(*c, cx);
                    let c = col(this, *c, cx);
                    // The selection left the cell being edited (any way at all): editing ends there.
                    if this.ui.edit.as_ref().and_then(|e| e.inline.as_ref()).is_some_and(|i| (i.row, Some(i.col)) != (*r, c)) {
                        this.commit_inline(window, cx);
                    }
                }
                _ => {}
            }
        })];
        let json = cx.new(|cx| {
            let mut s = EditorState::new(window, cx).line_number(false).soft_wrap(true).folding(true).searchable(true).replaceable(false);
            s.set_readonly(true, cx);
            s.set_highlighter(SharedString::from("json"), cx);
            s
        });
        let json_filter = cx.new(|cx| InputState::new(window, cx).placeholder("JSONPath filter, e.g. $[*].user.address.city"));
        let mut subs = subs;
        subs.push(cx.subscribe_in(&json_filter, window, |this, _, ev: &InputEvent, window, cx| {
            if matches!(ev, InputEvent::Change) {
                this.apply_json_filter(window, cx);
            }
        }));
        Ui { table, meta, meta_shown: None, json, json_filter, json_shown: None, json_source: String::new(), filter_cols: vec![], filter_subs: vec![], filters_open: false, shown: None, json_on: None, pinned: None, pressed_at: None, cell_menu: None, popup: None, edit: None, record_focus: cx.focus_handle(), record_scroll: ScrollHandle::new(), record_scrolled: Default::default(), _subs: subs }
    }
}

/// What the tree shows beside a statement: `…` while it runs, its row count, or ✕.
fn entry_status(e: &Entry) -> Option<(String, bool)> {
    if e.running.is_some() && e.done.is_none() {
        return Some(("…".into(), false));
    }
    match &e.done.as_ref()?.result {
        Ok(o) => Some((o.rows_affected.filter(|_| o.columns.is_empty()).map_or_else(|| o.rows.len().to_string(), |n| n.to_string()), false)),
        Err(_) => Some(("✕".into(), true)),
    }
}

fn plain_error(e: &DbError) -> String {
    let mut s = match &e.code {
        Some(c) => format!("ERROR {c}: {}", e.message),
        None => format!("ERROR: {}", e.message),
    };
    if let Some(d) = &e.detail {
        s += &format!("\nDETAIL: {d}");
    }
    if let Some(h) = &e.hint {
        s += &format!("\nHINT: {h}");
    }
    if let Some(p) = e.position {
        s += &format!("\nPOSITION: {p}");
    }
    s
}

/// The Messages tab.
pub fn messages_text(done: &Done) -> String {
    let mut parts = vec![];
    match &done.result {
        Err(e) => parts.push(plain_error(e)),
        Ok(o) => parts.extend(o.notices.iter().cloned()),
    }
    if parts.is_empty() { "No messages".into() } else { parts.join("\n\n") }
}

/// The Query tab: what was sent (with the page wrapper), and its parameters.
pub fn query_text(done: &Done) -> String {
    match &done.result {
        Ok(o) => {
            let params: String = o.params.iter().enumerate().map(|(i, p)| format!("\n-- ${} = {p}", i + 1)).collect();
            format!("{}{params}", o.executed_sql)
        }
        Err(_) => done.text.clone(),
    }
}

impl Siesta {
    /// The statement whose result is shown: the pinned one, else the one under the cursor.
    pub(crate) fn shown_key(&self, cx: &App) -> Option<Key> {
        if let Some(k) = &self.ui.pinned {
            return Some(k.clone());
        }
        self.active_key(cx)
    }

    /// The statement under the cursor of the current file.
    pub(crate) fn active_key(&self, cx: &App) -> Option<Key> {
        let d = self.doc().filter(|d| d.sql)?;
        let st = d.active_statement()?;
        let text = d.editor.read(cx).text().slice(st.range.clone()).to_string();
        Some(((*d.path).clone(), text))
    }

    /// Row count or ✕ beside a statement of the tree.
    #[cfg(test)]
    pub(crate) fn statement_status(&self, path: &Path, line: usize, cx: &App) -> Option<(String, bool)> {
        self.statement_statuses(path, cx).remove(&line)
    }

    /// Row count or ✕ per statement line (1-based) of an open file, for the tree. One pass over
    /// the file's results, not a text copy per statement: the tree is drawn every frame.
    pub(crate) fn statement_statuses(&self, path: &Path, cx: &App) -> HashMap<usize, (String, bool)> {
        let mut out = HashMap::new();
        let Some(d) = self.docs.iter().find(|d| *d.path == path) else { return out };
        let rope = d.editor.read(cx).text();
        for ((p, text), e) in &self.store.entries {
            let Some(status) = (p == path).then(|| entry_status(e)).flatten() else { continue };
            // Only a statement of the same length can have this text: compare those alone.
            for st in d.file.statements.iter().filter(|s| s.range.len() == text.len()) {
                if rope.slice(st.range.clone()) == text.as_str() {
                    out.insert(st.line, status.clone());
                }
            }
        }
        out
    }

    fn entry(&self, key: &Key) -> Option<&Entry> {
        self.store.entries.get(key)
    }

    fn done_of(&self, key: &Key) -> Option<Arc<Done>> {
        self.entry(key)?.done.clone()
    }

    /// Lines of JSON per cell while the preview is on, else 0: the header toggle (from the setting
    /// at first); a setting of 0 gives 4 when the toggle is switched on.
    pub(crate) fn json_lines(&self) -> usize {
        let n = self.settings.settings.results.json_preview_lines;
        if self.ui.json_on.unwrap_or(n > 0) { if n == 0 { 4 } else { n } } else { 0 }
    }

    pub(crate) fn toggle_json_preview(&mut self, cx: &mut Context<Self>) {
        self.ui.json_on = Some(self.json_lines() == 0);
        cx.notify();
    }

    /// Load the table (and the filter fields, and the Messages / Query text) when what is shown changed.
    pub(crate) fn sync_results(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let key = self.shown_key(cx);
        let json_lines = self.json_lines();
        let e = key.as_ref().and_then(|k| self.entry(k));
        let sig = key.clone().zip(e).map(|(k, e)| (k, e.id, self.ui.filters_open, json_lines));
        let (done, page) = e.map(|e| (e.done.clone(), e.page.clone())).unwrap_or_default();
        if sig != self.ui.shown {
            self.ui.shown = sig;
            let st = &self.settings.settings.results;
            let (null_text, preview, fs) = (st.null_text.clone(), st.cell_preview_kb * 1024, cx.theme().font_size);
            let mono = cx.theme().mono_font_size;
            let cols: Vec<String> = done.as_ref().and_then(|d| d.outcome()).map(|o| o.columns.iter().map(|c| c.name.clone()).collect()).unwrap_or_default();
            if cols != self.ui.filter_cols {
                self.rebuild_filter_inputs(&cols, window, cx);
            }
            // The fields show this statement's filters (the page that was asked for).
            for (name, input) in cols.iter().zip(&self.grid_filters(cx)) {
                let text = page.filters.iter().find(|(c, _)| c == name).map(|(_, t)| t.clone()).unwrap_or_default();
                input.update(cx, |s, cx| {
                    if s.value() != text.as_str() {
                        s.set_value(text, window, cx);
                    }
                });
            }
            let open = self.ui.filters_open;
            let local_sort = page.sort.clone();
            let layout = self.shown_layout(cx).map(|(c, l)| l.apply(&crate::columns::ids(&c)));
            self.ui.table.update(cx, |t, cx| {
                let g = t.delegate_mut();
                g.show_filters = open;
                match done {
                    Some(d) => {
                        g.load(d, local_sort, &null_text, preview, fs, json_lines, mono);
                        if let Some((cols, pinned)) = layout {
                            g.lay_out(cols, pinned, &[]);
                        }
                    }
                    None => *g = Grid { filters: std::mem::take(&mut g.filters), ..Grid::new(g.view.clone()) },
                }
                t.clear_selection(cx);
                t.refresh(cx);
            });
        }
        self.sync_json(key.clone(), window, cx);
        self.sync_meta(key, window, cx);
        self.sync_edit(cx);
    }

    /// Loads the JSON viewer when the shown result or tab changed; the filter is kept and applied.
    fn sync_json(&mut self, key: Option<Key>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(k) = key else { return };
        let Some(e) = self.entry(&k) else { return };
        let Some(o) = e.done.as_ref().filter(|_| matches!(e.tab, Tab::Json | Tab::Raw)).and_then(|d| d.outcome()) else { return };
        let sig = Some((k, e.id, e.tab));
        if sig == self.ui.json_shown {
            return;
        }
        self.ui.json_source = match (&o.raw, e.tab) {
            (Some(raw), Tab::Raw) => serde_json::to_string_pretty(raw).unwrap_or_default(),
            _ => rows_json(&o.columns, &o.rows),
        };
        self.ui.json_shown = sig;
        self.apply_json_filter(window, cx);
    }

    fn apply_json_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let expr = self.ui.json_filter.read(cx).value().trim().to_string();
        let text = if expr.is_empty() { self.ui.json_source.clone() } else { crate::value_popup::jsonpath(&self.ui.json_source, &expr).unwrap_or_else(|e| format!("// {e}")) };
        self.ui.json.update(cx, |s, cx| s.set_value(text, window, cx));
        cx.notify();
    }

    /// The JSON / Raw tab: the viewer over the filter field.
    fn json_view(&self) -> AnyElement {
        v_flex()
            .flex_1()
            .min_h_0()
            // The element's own `readonly` (default false) overrides the state's on every render.
            .child(div().flex_1().min_h_0().child(gpui_component::input::Editor::new(&self.ui.json).readonly(true).size_full().bordered(false)))
            .child(div().flex_none().px_2().py_1().child(Input::new(&self.ui.json_filter).small().cleanable(true)))
            .into_any_element()
    }

    fn grid_filters(&self, cx: &App) -> Vec<Entity<InputState>> {
        self.ui.table.read(cx).delegate().filters.clone()
    }

    fn rebuild_filter_inputs(&mut self, cols: &[String], window: &mut Window, cx: &mut Context<Self>) {
        self.ui.filter_cols = cols.to_vec();
        self.ui.filter_subs.clear();
        let inputs: Vec<Entity<InputState>> = cols.iter().map(|c| cx.new(|cx| InputState::new(window, cx).placeholder(format!("filter {c}")))).collect();
        for i in &inputs {
            // Enter applies all the fields at once (a run per keystroke would be a request per letter).
            let sub = cx.subscribe_in(i, window, |this, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::PressEnter { .. }) {
                    this.apply_filters(window, cx);
                }
            });
            self.ui.filter_subs.push(sub);
        }
        self.ui.table.update(cx, |t, _| t.delegate_mut().filters = inputs);
    }

    fn sync_meta(&mut self, key: Option<Key>, window: &mut Window, cx: &mut Context<Self>) {
        let Some(k) = key else { return };
        let Some(e) = self.entry(&k) else { return };
        let Some(done) = e.done.clone().filter(|_| matches!(e.tab, Tab::Messages | Tab::Query)) else { return };
        let sig = Some((k, e.id, e.tab));
        if sig == self.ui.meta_shown {
            return;
        }
        let (tab, text) = (e.tab, if e.tab == Tab::Messages { messages_text(&done) } else { query_text(&done) });
        self.ui.meta_shown = sig;
        let query_lang = match done.driver {
            Driver::Elastic => "json",
            Driver::Mongo => "javascript",
            Driver::Postgres | Driver::MySql | Driver::Sqlite => "sql",
        };
        self.ui.meta.update(cx, |s, cx| {
            s.set_highlighter(SharedString::from(if tab == Tab::Query { query_lang } else { "text" }), cx);
            s.set_value(text, window, cx);
        });
    }

    // ---- page, sort, filter ----

    fn edit_page(&mut self, window: &mut Window, cx: &mut Context<Self>, change: impl FnOnce(&mut Entry)) {
        let Some(key) = self.shown_key(cx) else { return };
        let Some(e) = self.store.entries.get_mut(&key) else { return };
        if e.done.is_none() || e.running.is_some() {
            return;
        }
        // Pending edits belong to the rows on screen: another page would drop them.
        let n = self.ui.edit.as_ref().filter(|ed| ed.key == key).map_or(0, |ed| ed.changes.len());
        if n > 0 {
            return window.push_notification(format!("Save or discard the {n} pending change{} first", if n == 1 { "" } else { "s" }), cx);
        }
        let Some(e) = self.store.entries.get_mut(&key) else { return };
        change(e);
        let local = e.done.as_ref().is_some_and(|d| !d.paged());
        if local {
            // Not wrappable: the sort happens in memory.
            e.id += 1;
            cx.notify();
        } else {
            self.rerun(&key, window, cx);
        }
    }

    /// Header click (Shift adds the column to the sort).
    pub(crate) fn sort_by(&mut self, col: String, shift: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_page(window, cx, |e| {
            e.page.sort = next_sort(&e.page.sort, &col, shift);
            e.page.offset = 0;
        });
    }

    /// Cmd+] / Cmd+[
    pub(crate) fn step_page(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(key) = self.shown_key(cx) else { return };
        let Some(e) = self.entry(&key) else { return };
        let Some(done) = e.done.as_ref().filter(|d| d.paged()) else { return };
        // The page on screen, not one that is still being fetched.
        let (offset, size, more) = (done.page.offset, done.page.size, done.outcome().is_some_and(|o| o.has_more));
        if (forward && !more) || (!forward && offset == 0) {
            return;
        }
        self.edit_page(window, cx, |e| e.page.offset = if forward { offset + size } else { offset.saturating_sub(size) });
    }

    pub(crate) fn set_page_size(&mut self, size: u64, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_page(window, cx, |e| {
            e.page.size = size.max(1);
            e.page.offset = 0;
        });
    }

    /// Enter in a filter field: all the fields become the page's filters.
    pub(crate) fn apply_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let cols = self.ui.filter_cols.clone();
        let texts: Vec<String> = self.grid_filters(cx).iter().map(|i| i.read(cx).value().trim().to_string()).collect();
        let filters: Vec<(String, String)> = cols.into_iter().zip(texts).filter(|(_, t)| !t.is_empty()).collect();
        self.edit_page(window, cx, |e| {
            e.page.filters = filters;
            e.page.offset = 0;
        });
    }

    pub(crate) fn clear_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.edit_page(window, cx, |e| {
            e.page.filters.clear();
            e.page.offset = 0;
        });
    }

    pub(crate) fn toggle_filters(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        self.ui.filters_open = !self.ui.filters_open;
        cx.notify();
    }

    fn pin(&mut self, cx: &mut Context<Self>) {
        self.ui.pinned = match self.ui.pinned {
            Some(_) => None,
            None => self.active_key(cx),
        };
        cx.notify();
    }

    // ---- selection and copying ----

    /// The selected cell: the display row and the result's column.
    pub(crate) fn selected(&self, cx: &App) -> Option<(usize, usize)> {
        let t = self.ui.table.read(cx);
        let (r, c) = t.selected_cell()?;
        Some((r, *t.delegate().cols.get(c)?))
    }

    /// Selects the cell of the result's column `col`; a hidden column can't be selected.
    fn select_cell(&self, row: usize, col: usize, cx: &mut App) {
        self.ui.table.update(cx, |t, cx| {
            if let Some(c) = t.delegate().shown_col(col) {
                t.set_selected_cell(row, c, cx);
            }
        });
    }

    /// The component scrolls to a clicked cell, for a pinned one to the first column: a pinned cell
    /// is in view anyway, so the table stays where it was.
    fn keep_scroll(&mut self, shown: usize, cx: &mut Context<Self>) {
        let Some(x) = self.ui.pressed_at.take() else { return };
        let t = self.ui.table.read(cx);
        if shown < t.delegate().pinned {
            let mut offset = t.horizontal_scroll_handle.offset();
            offset.x = x;
            t.horizontal_scroll_handle.set_offset(offset);
        }
    }

    /// Cmd+C: the selected cell (or row) for pasting into a spreadsheet.
    pub(crate) fn copy_selection(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((r, c)) = self.selected(cx) else { return };
        let text = self.ui.table.read(cx).delegate().value(r, c).map(tsv_cell);
        if let Some(t) = text {
            cx.write_to_clipboard(ClipboardItem::new_string(t));
            window.push_notification("Copied the cell", cx);
        }
    }

    pub(crate) fn with_row<R>(&self, row: usize, cx: &App, f: impl FnOnce(&Done, &Outcome, &[Value]) -> R) -> Option<R> {
        let g = self.ui.table.read(cx).delegate();
        let (done, o) = (g.done.as_ref()?, g.outcome()?);
        Some(f(done, o, o.rows.get(*g.order.get(row)?)?))
    }

    fn copy_text(&self, text: Option<String>, what: &str, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(t) = text {
            cx.write_to_clipboard(ClipboardItem::new_string(t));
            window.push_notification(format!("Copied {what}"), cx);
        }
    }

    pub(crate) fn copy_row_tsv(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.with_row(row, cx, |_, _, r| tsv([r]));
        self.copy_text(text, "the row", window, cx);
    }

    pub(crate) fn copy_row_json(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.with_row(row, cx, |_, o, r| row_json(&o.columns, r));
        self.copy_text(text, "the row as JSON", window, cx);
    }

    pub(crate) fn copy_row_insert(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.with_row(row, cx, |d, o, r| insert_sql("table_name", &o.columns, [r], d.dialect()));
        self.copy_text(text, "the row as INSERT", window, cx);
    }

    /// Copy the whole shown result (the page) as TSV with a header line.
    fn copy_result(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let g = self.ui.table.read(cx).delegate();
        let Some(o) = g.outcome() else { return };
        let head = o.columns.iter().map(|c| c.name.clone()).collect::<Vec<_>>().join("\t");
        let text = format!("{head}\n{}", tsv(g.order.iter().map(|&i| o.rows[i].as_slice())));
        let n = o.rows.len();
        self.copy_text(Some(text), &format!("{n} rows"), window, cx);
    }

    /// A right click on a cell selects it and opens its menu. The table's own menu never opens
    /// there: the cell keeps the click from it.
    fn open_cell_menu(&mut self, row: usize, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        let table = self.ui.table.clone();
        self.select_cell(row, col, cx);
        let menu = PopupMenu::build(window, cx, |menu, window, cx| table.update(cx, |t, cx| t.delegate_mut().context_menu(row, menu, window, cx)));
        let sub = cx.subscribe_in(&menu, window, |this, menu, _: &DismissEvent, window, cx| {
            // An item may have moved the focus already (a dialog, the editor).
            if menu.focus_handle(cx).contains_focused(window, cx) {
                this.focus_table(window, cx);
            }
            this.ui.cell_menu = None;
            cx.notify();
        });
        menu.focus_handle(cx).focus(window, cx);
        self.ui.cell_menu = Some((window.mouse_position(), menu, sub));
        cx.notify();
    }

    /// Enter / Space: the selected cell in the popup.
    pub(crate) fn open_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Enter while a cell is edited in place: keep the value and close the field (Enter toggles).
        if self.ui.edit.as_ref().is_some_and(|e| e.inline.is_some()) {
            return self.commit_inline(window, cx);
        }
        if let Some((r, c)) = self.selected(cx) {
            self.open_cell(r, c, window, cx);
        }
    }

    /// Double-click / Enter / Space: in edit mode an editable cell opens for editing, any other
    /// cell in the value viewer.
    fn open_cell(&mut self, row: usize, col: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !self.edit_cell(row, col, window, cx) {
            self.open_popup(row, Some(col), window, cx);
        }
    }

    /// Cmd+Shift+Enter in the table: the whole row as a JSON object.
    pub(crate) fn open_selected_row(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((r, _)) = self.selected(cx) {
            self.open_popup(r, None, window, cx);
        }
    }

    // ---- the panel ----

    /// Run, or Stop while the shown statement runs: in the file's toolbar over the editor and the result.
    pub(crate) fn run_button(&self, cx: &mut Context<Self>) -> Button {
        let running = self.shown_key(cx).and_then(|k| self.entry(&k)).and_then(|e| e.running);
        let can_run = self.doc().is_some_and(|d| d.sql && d.active_statement().is_some());
        Button::new("run")
            .label(if running.is_some() { "◼ Stop" } else { "▶ Run" })
            .primary()
            .small()
            .disabled(running.is_none() && !can_run)
            .tooltip(if running.is_some() { "Stop (Esc)" } else { "Run the statement (Cmd+Enter)" })
            .on_click(cx.listener(move |this, _, window, cx| if running.is_some() { this.cancel_run(window, cx) } else { this.run_current(window, cx) }))
    }

    /// The result panel: header (statement, Pin; status and actions), batch strip, tabs, then the
    /// tab's content and the page footer.
    pub(crate) fn result_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        self.sync_results(window, cx);
        let t = cx.theme();
        let (muted, border, fs) = (t.muted_foreground, t.border, t.font_size);
        let (danger, warning, primary, fg) = (t.danger, t.warning, t.primary, t.foreground);
        let key = self.shown_key(cx);
        let e = key.as_ref().and_then(|k| self.entry(k));
        let done = e.and_then(|e| e.done.clone());
        let running = e.and_then(|e| e.running);
        let tab = e.map_or(Tab::Result, |e| e.tab);
        let title = key.as_ref().map(|k| k.1.lines().next().unwrap_or("").trim().to_string());
        let icon = |svg: &'static [u8]| Icon::default().data(svg);
        let pin = Button::new("pin")
            .icon(icon(include_bytes!("../assets/pin.svg")))
            .ghost()
            .small()
            .selected(self.ui.pinned.is_some())
            .tooltip(if self.ui.pinned.is_some() { "Pinned: click to follow the cursor again" } else { "Pin: keep this result while the cursor moves" })
            .on_click(cx.listener(|this, _, _, cx| this.pin(cx)));
        let line1 = h_flex()
            .gap_3()
            .items_center()
            .child(div().min_w_0().flex_1().truncate().text_sm().text_color(muted).children(title))
            .child(pin);

        // Status: what ran, how long, where.
        let pill = |text: String, color: Hsla| div().flex_none().px_1p5().rounded_sm().bg(color.opacity(0.15)).text_color(color).text_xs().font_weight(FontWeight::BOLD).child(text);
        let mut status = h_flex().min_w_0().gap_2().items_center().text_xs().text_color(muted);
        if let Some(started) = running {
            let seconds = started.elapsed().as_secs_f32();
            let what = match key.as_ref().and_then(|k| self.store.entries.get(k)).and_then(|e| e.exporting.as_ref()) {
                Some(rows) => format!("Exporting {} rows… {seconds:.1} s", rows.load(std::sync::atomic::Ordering::Relaxed)),
                None => format!("Running… {seconds:.1} s"),
            };
            status = status.child(div().text_color(warning).child(what));
        }
        if let Some(d) = &done {
            status = match &d.result {
                Ok(o) => status.child(div().text_color(fg).font_weight(FontWeight::SEMIBOLD).child(rows_label(o))).child(duration_label(o.duration)),
                Err(_) => status.child(pill("Error".into(), danger)),
            };
            let dark = cx.theme().is_dark();
            let strip = d.color.as_deref().and_then(|c| parse_color(c, dark)).unwrap_or(muted.opacity(0.5));
            status = status.child(h_flex().gap_1().items_center().child(div().w(px(3.)).h(fs).rounded_full().bg(strip)).child(d.label()));
            let filters = d.page.filters.len();
            if filters > 0 {
                status = status.child(
                    Button::new("clear-filters")
                        .label(format!("{filters} filter{} ✕", if filters == 1 { "" } else { "s" }))
                        .ghost()
                        .xsmall()
                        .tooltip("Clear the filters")
                        .on_click(cx.listener(|this, _, window, cx| this.clear_filters(window, cx))),
                );
            }
            if running.is_some() {
                status = status.child("Loading…");
            }
        } else if running.is_none() {
            status = status.child(if key.is_some() { format!("{RUN_KEY} to run") } else { "No statement under the cursor".to_string() });
        }
        // The file's open transaction, whatever statement is shown.
        if self.doc().is_some_and(|d| self.in_tx(&d.path)) {
            let busy = running.is_some();
            let end = |id: &'static str, label: &'static str, tip: &'static str, commit: bool, cx: &mut Context<Self>| {
                Button::new(id).label(label).xsmall().disabled(busy).tooltip(tip).on_click(cx.listener(move |this, _, window, cx| this.end_transaction(commit, window, cx)))
            };
            status = status
                .child(div().flex_none().text_color(warning).font_weight(FontWeight::BOLD).child("TX ●"))
                .child(end("tx-commit", "Commit", "Keep the changes of the open transaction", true, cx).primary())
                .child(end("tx-rollback", "Rollback", "Undo the changes of the open transaction", false, cx));
        }
        let mut actions = h_flex().flex_none().gap_1();
        if self.ui.table.read(cx).delegate().has_json {
            let on = self.json_lines() > 0;
            actions = actions.child(
                Button::new("json-preview")
                    .label("{ }")
                    .ghost()
                    .xsmall()
                    .selected(on)
                    .tooltip(if on { "JSON preview on: click for one line per row" } else { "Preview JSON cells over several lines" })
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_json_preview(cx))),
            );
        }
        if done.as_ref().is_some_and(|d| d.outcome().is_some_and(|o| !o.columns.is_empty())) {
            actions = actions
                .child(
                    Button::new("filters")
                        .icon(IconName::Search)
                        .ghost()
                        .xsmall()
                        .selected(self.ui.filters_open)
                        .tooltip("Column filters (Cmd+Alt+F)")
                        .on_click(cx.listener(|this, _, window, cx| this.toggle_filters(window, cx))),
                )
                .child({
                    // Said here and in colour, or the missing columns would look like the query's doing.
                    let changed = self.shown_layout(cx).and_then(|(c, l)| l.summary(&crate::columns::ids(&c)));
                    let svg = icon(include_bytes!("../assets/columns.svg"));
                    let primary = cx.theme().primary;
                    Button::new("columns")
                        .icon(if changed.is_some() { svg.text_color(primary) } else { svg })
                        .when_some(changed, |b, text| b.child(div().text_color(primary).font_weight(FontWeight::SEMIBOLD).child(text)))
                        .ghost()
                        .xsmall()
                        .tooltip("Columns: show, hide, pin")
                        .on_click(cx.listener(|this, _, window, cx| this.open_columns(window, cx)))
                })
                .child(Button::new("copy-result").icon(IconName::Copy).ghost().xsmall().tooltip("Copy the page as TSV").on_click(cx.listener(|this, _, window, cx| this.copy_result(window, cx))));
            if let Some(d) = done.clone() {
                let view = cx.entity().downgrade();
                actions = actions.child(Button::new("export-result").label("Export").ghost().xsmall().dropdown_caret(true).tooltip(if crate::export::runs_again(&d) { "Every row into a file, with this sort and filters" } else { "The fetched rows into a file" }).dropdown_menu(move |menu, _, _| {
                    crate::export::formats(&d).iter().fold(menu, |menu, &(format, label)| {
                        let view = view.clone();
                        menu.item(PopupMenuItem::new(label).on_click(move |_, window, cx| {
                            view.update(cx, |this, cx| this.export_result(format, window, cx)).ok();
                        }))
                    })
                }));
            }
            // Elasticsearch / MongoDB documents change through requests, not cell edits.
            if done.as_ref().is_some_and(|d| d.kind == Kind::Query && matches!(d.driver, db_conn::Driver::Postgres | db_conn::Driver::MySql | db_conn::Driver::Sqlite)) {
                let editing = self.shown_edit(cx).is_some();
                actions = actions.child(
                    Button::new("edit-result")
                        .icon(icon(include_bytes!("../assets/pencil.svg")))
                        .label("Edit")
                        .ghost()
                        .xsmall()
                        .selected(editing)
                        .tooltip(if editing { "Leave edit mode" } else { "Edit cells: finds the table and its primary key, then UPDATEs by key after you confirm" })
                        .on_click(cx.listener(|this, _, window, cx| this.toggle_edit(window, cx))),
                );
            }
        }
        if let Some(d) = &done {
            let label = match d.driver {
                db_conn::Driver::Elastic => "Show page request",
                db_conn::Driver::Mongo => "Show page command",
                db_conn::Driver::Postgres | db_conn::Driver::MySql | db_conn::Driver::Sqlite => "Show page SQL",
            };
            actions = actions.child(Button::new("page-sql").label(label).ghost().xsmall().on_click(cx.listener(|this, _, _, cx| {
                if let Some(e) = this.shown_key(cx).and_then(|k| this.store.entries.get_mut(&k)) {
                    e.tab = Tab::Query;
                }
                cx.notify();
            })));
        }
        let line2 = h_flex().gap_2().items_center().justify_between().child(status).child(actions);
        let batch = self.batch_strip(key.as_ref(), cx);
        let header = v_flex().flex_none().gap_1().px_3().py_1p5().border_b_1().border_color(border).child(line1).child(line2).children(batch);

        // Raw only where the server's JSON was kept (Elasticsearch, MongoDB).
        let has_raw = done.as_ref().and_then(|d| d.outcome()).is_some_and(|o| o.raw.is_some());
        let plan = done.as_ref().and_then(|d| d.plan.clone());
        let tab = if tab == Tab::Raw && !has_raw { Tab::Json } else { tab };
        let tab = if tab == Tab::Plan && plan.is_none() { Tab::Result } else { tab };
        if tab != Tab::Record {
            self.ui.record_scrolled.set(None);
        }
        let shown_tabs: Vec<Tab> = [Tab::Plan, Tab::Result, Tab::Record, Tab::Json, Tab::Raw, Tab::Messages, Tab::Query].into_iter().filter(|t| (*t != Tab::Raw || has_raw) && (*t != Tab::Plan || plan.is_some())).collect();
        let tabs = done.as_ref().map(|d| {
            let msgs = match &d.result {
                Err(_) => Some(danger),
                Ok(o) if !o.notices.is_empty() => Some(warning),
                _ => None,
            };
            let list = shown_tabs.clone();
            let bar = TabBar::new("result-tabs").pill().small().selected_index(shown_tabs.iter().position(|t| *t == tab).unwrap_or(0)).on_click(cx.listener(move |this, ix: &usize, _, cx| {
                let picked = list[(*ix).min(list.len() - 1)];
                if let Some(k) = this.shown_key(cx) {
                    if picked.is_view() {
                        this.store.views.insert(k.0.clone(), picked);
                    }
                    if let Some(e) = this.store.entries.get_mut(&k) {
                        e.tab = picked;
                    }
                }
                cx.notify();
            }));
            shown_tabs.iter().fold(bar, |bar, t| {
                bar.child(match t {
                    Tab::Plan => TabItem::new().label("Plan"),
                    Tab::Result => TabItem::new().label("Table"),
                    Tab::Record => TabItem::new().label("Record"),
                    Tab::Json => TabItem::new().label("JSON"),
                    Tab::Raw => TabItem::new().label("Raw"),
                    Tab::Messages => match msgs {
                        Some(c) => TabItem::new().label("Messages").suffix(div().size(fs * 0.7).rounded_full().bg(c).mr(fs * 0.4)),
                        None => TabItem::new().label("Messages"),
                    },
                    Tab::Query => TabItem::new().label("Query"),
                })
            })
        });

        let body = match (&done, tab) {
            (None, _) => v_flex()
                .flex_1()
                .items_center()
                .justify_center()
                .text_color(muted)
                .child(if running.is_some() { "Running…".to_string() } else { format!("{RUN_KEY} to run") })
                .into_any_element(),
            (Some(d), Tab::Plan) if d.plan.is_some() => {
                let folded = e.map(|e| e.plan_folded.clone()).unwrap_or_default();
                self.plan_view(d.plan.as_ref().unwrap(), &folded, cx)
            }
            (Some(_), Tab::Messages | Tab::Query) => div().flex_1().min_h_0().child(gpui_component::input::Editor::new(&self.ui.meta).readonly(true).size_full().bordered(false)).into_any_element(),
            (Some(d), Tab::Json | Tab::Raw) if d.outcome().is_some_and(|o| !o.columns.is_empty() || o.raw.is_some()) => self.json_view(),
            (Some(d), Tab::Record) if d.outcome().is_some_and(|o| !o.columns.is_empty()) => self.record_view(running.is_some(), window, cx),
            (Some(d), Tab::Plan | Tab::Result | Tab::Record | Tab::Json | Tab::Raw) => match &d.result {
                Err(err) => v_flex()
                    .flex_1()
                    .min_h_0()
                    .p_3()
                    .gap_1()
                    .text_sm()
                    .child(div().text_color(danger).font_weight(FontWeight::SEMIBOLD).child(match &err.code {
                        Some(c) => format!("{c}: {}", err.message),
                        None => err.message.clone(),
                    }))
                    .children(err.detail.clone().map(|x| div().child(format!("DETAIL: {x}"))))
                    .children(err.hint.clone().map(|x| div().text_color(muted).child(format!("HINT: {x}"))))
                    .into_any_element(),
                Ok(o) if o.columns.is_empty() => v_flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .child(div().text_color(fg).child(rows_label(o)))
                    .children(o.notices.first().map(|n| div().text_xs().text_color(muted).child(n.clone())))
                    .into_any_element(),
                Ok(_) => self.table_view(running.is_some(), primary, window, cx),
            },
        };
        // Paging works in every view of the rows.
        let footer = tab.is_view().then(|| self.footer(key.as_ref(), cx)).flatten();
        let edit_bar = self.edit_bar(cx);
        let panel = v_flex().size_full().child(header).children(edit_bar).children(tabs.map(|t| div().flex_none().px_2().py_1().child(t))).child(body).children(footer);
        panel.into_any_element()
    }

    /// `Result 1 | Result 2 …` and `N statements · M rows affected` for a multi-statement run.
    fn batch_strip(&self, key: Option<&Key>, cx: &mut Context<Self>) -> Option<AnyElement> {
        let key = key?;
        let keys = self.store.batches.get(&key.0).filter(|b| b.len() > 1 && b.contains(key))?;
        let affected: u64 = keys.iter().filter_map(|k| self.done_of(k)).filter_map(|d| d.outcome().and_then(|o| o.rows_affected)).sum();
        let ran = keys.iter().filter(|k| self.entry(k).is_some_and(|e| e.done.is_some())).count();
        let mut row = h_flex().gap_1().items_center().flex_wrap();
        for (i, k) in keys.iter().enumerate() {
            let failed = self.done_of(k).is_some_and(|d| d.result.is_err());
            let (path, text) = k.clone();
            let b = Button::new(("batch", i))
                .label(format!("Result {}{}", i + 1, if failed { " ✕" } else { "" }))
                .ghost()
                .xsmall()
                .selected(k == key)
                .on_click(cx.listener(move |this, _, window, cx| this.go_to_statement_text(&path, &text, window, cx)));
            row = row.child(b);
        }
        let summary = format!("{} statements · {affected} rows affected{}", keys.len(), if ran < keys.len() { " (stopped)" } else { "" });
        Some(row.child(div().ml_2().text_xs().text_color(cx.theme().muted_foreground).child(summary)).into_any_element())
    }

    /// A batch tab: move the cursor to that statement, which brings its result up.
    fn go_to_statement_text(&mut self, path: &Path, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(d) = self.docs.iter().find(|d| *d.path == path) else { return };
        let editor = d.editor.clone();
        editor.update(cx, |s, cx| {
            if let Some(at) = s.value().find(text) {
                let pos = s.text().offset_to_position(at);
                s.set_cursor_position(pos, window, cx);
            }
        });
    }

    fn table_view(&self, loading: bool, _primary: Hsla, _: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let open = self.ui.filters_open;
        // The names alone: a row's own height (the table's default). The filter row adds a field under them.
        let head = t.font_size * 3.4;
        div()
            .id("result-table")
            .key_context("ResultTable")
            .flex_1()
            .min_h_0()
            .when(loading, |d| d.opacity(0.55))
            .capture_any_mouse_down(cx.listener(|this, _, _, cx| this.ui.pressed_at = Some(this.ui.table.read(cx).horizontal_scroll_handle.offset().x)))
            .on_action(cx.listener(|this, _: &crate::CopyCells, window, cx| this.copy_selection(window, cx)))
            .on_action(cx.listener(|this, _: &crate::OpenCell, window, cx| this.open_selected(window, cx)))
            .on_action(cx.listener(|this, _: &crate::OpenRow, window, cx| this.open_selected_row(window, cx)))
            .on_action(cx.listener(|this, _: &crate::RelatedRows, window, cx| this.related_rows(window, cx)))
            .on_action(cx.listener(|this, _: &crate::NextPage, window, cx| this.step_page(true, window, cx)))
            .on_action(cx.listener(|this, _: &crate::PrevPage, window, cx| this.step_page(false, window, cx)))
            .child(DataTable::new(&self.ui.table).small().bordered(false).stripe(true).when(open, |d| d.header_row_height(head)))
            .children(self.ui.cell_menu.as_ref().map(|(at, menu, _)| deferred(anchored().position(*at).snap_to_window_with_margin(px(8.)).child(menu.clone())).with_priority(1)))
            .into_any_element()
    }

    /// The row the Record tab shows: the one selected in the table, else the first.
    pub(crate) fn record_row(&self, cx: &App) -> usize {
        let t = self.ui.table.read(cx);
        let n = t.delegate().order.len();
        t.selected_cell().map_or(0, |(r, _)| r).min(n.saturating_sub(1))
    }

    /// The field the Record tab highlights: the column selected in the table, else the first.
    pub(crate) fn record_col(&self, cx: &App) -> usize {
        self.selected(cx).map_or_else(|| self.ui.table.read(cx).delegate().cols.first().copied().unwrap_or(0), |(_, c)| c)
    }

    /// Highlight a field of the Record tab: the table selects that cell.
    pub(crate) fn select_record_field(&mut self, row: usize, col: usize, cx: &mut Context<Self>) {
        self.select_cell(row, col, cx);
        cx.notify();
    }

    /// ↑ / ↓ in the Record tab: the previous / next row of the page. It moves the table's selection,
    /// so the Table tab opens on the same row.
    pub(crate) fn step_record(&mut self, forward: bool, cx: &mut Context<Self>) {
        let n = self.ui.table.read(cx).delegate().order.len();
        let row = self.record_row(cx);
        let next = if forward { row + 1 } else { row.wrapping_sub(1) };
        if next >= n {
            return;
        }
        let col = self.record_col(cx);
        self.select_record_field(next, col, cx);
    }

    /// Cmd+C in the Record tab: the highlighted field's value.
    fn copy_record_field(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (row, col) = (self.record_row(cx), self.record_col(cx));
        let text = self.ui.table.read(cx).delegate().value(row, col).map(tsv_cell);
        self.copy_text(text, "the value", window, cx);
    }

    /// The Record tab: one row as a list of fields (name and type, then the value), for results too
    /// wide to read across. A click highlights a field; a double click or Enter opens it in the value
    /// viewer, or in edit mode a large value in its editing window. Pending edits show as in the table;
    /// short values are edited in the Table tab.
    fn record_view(&self, loading: bool, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let (row, sel) = (self.record_row(cx), self.record_col(cx));
        let g = self.ui.table.read(cx).delegate();
        let Some(o) = g.outcome() else { return div().flex_1().into_any_element() };
        let n = g.order.len();
        let muted = cx.theme().muted_foreground;
        let Some(&ri) = g.order.get(row) else {
            return v_flex().flex_1().items_center().justify_center().text_color(muted).child("No rows").into_any_element();
        };
        let sig = Some((g.done.as_ref().map_or(0, |d| Arc::as_ptr(d) as usize), row, sel));
        // Owned, so the borrow of the table ends before the listeners need the context.
        let at = g.shown_col(sel).unwrap_or(0);
        let fields: Vec<(usize, String, String, String, bool, bool)> = g
            .cols
            .iter()
            .filter_map(|&ci| Some((ci, o.columns.get(ci)?, o.rows[ri].get(ci)?)))
            .map(|(ci, c, v)| {
                let (text, null, pending) = match g.changes.get(&(ri, ci)) {
                    Some(new) => (new.as_ref().map_or_else(|| g.null_text.clone(), |v| cell_display(&v.as_value(), &g.null_text, g.preview_bytes)), new.is_none(), true),
                    None => (cell_display(v, &g.null_text, g.preview_bytes), matches!(v, Value::Null | Value::Bytes(_)), false),
                };
                (ci, c.name.clone(), c.type_name.clone(), text, null, pending)
            })
            .collect();
        if self.ui.record_scrolled.get() != sig {
            self.ui.record_scroll.scroll_to_item(at);
            // gpui scrolls only once the list's overflow is known: on its first layout it drops the
            // request, so it is made again on the next frame.
            if self.ui.record_scroll.bounds().size.height > px(0.) {
                self.ui.record_scrolled.set(sig);
            } else {
                window.request_animation_frame();
            }
        }
        let t = cx.theme();
        let (fs, even, active, active_border, warning) = (t.font_size, t.table_even, t.table_active, t.table_active_border, t.warning);
        let longest = fields.iter().map(|f| f.1.chars().count().max(f.2.chars().count())).max().unwrap_or(4);
        let name_w = (fs * 0.62 * longest as f32 + px(12.)).clamp(px(80.), px(260.));
        let nav = h_flex()
            .flex_none()
            .gap_1()
            .items_center()
            .px_2()
            .text_xs()
            .text_color(muted)
            .child(Button::new("record-prev").icon(IconName::ChevronUp).ghost().xsmall().disabled(row == 0).tooltip("Previous row (↑)").on_click(cx.listener(|this, _, _, cx| this.step_record(false, cx))))
            .child(Button::new("record-next").icon(IconName::ChevronDown).ghost().xsmall().disabled(row + 1 >= n).tooltip("Next row (↓)").on_click(cx.listener(|this, _, _, cx| this.step_record(true, cx))))
            .child(format!("Row {} of {n} on this page", row + 1));
        let list = fields.into_iter().enumerate().map(|(i, (ci, name, ty, text, null, pending))| {
            h_flex()
                .id(("record-field", ci))
                .w_full()
                .px_3()
                .py_1()
                .gap_3()
                .items_start()
                .when(i % 2 == 1, |d| d.bg(even))
                // As the table's selected cell: its fill and frame.
                .border_1()
                .border_color(if ci == sel { active_border } else { transparent_black() })
                .when(ci == sel, |d| d.bg(active))
                .child(v_flex().flex_none().w(name_w).child(div().truncate().font_weight(FontWeight::SEMIBOLD).child(name)).child(div().truncate().text_xs().text_color(muted).child(ty)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .line_clamp(10)
                        .when(null, |d| d.italic().text_color(muted))
                        .when(pending, |d| d.px_1().rounded_sm().bg(warning.opacity(0.22)))
                        .child(text),
                )
                .on_click(cx.listener(move |this, ev: &ClickEvent, window, cx| {
                    this.select_record_field(row, ci, cx);
                    window.focus(&this.ui.record_focus, cx);
                    if matches!(ev, ClickEvent::Mouse(m) if m.up.click_count >= 2) {
                        this.edit_record_field(row, ci, window, cx);
                    }
                    cx.notify();
                }))
        });
        v_flex()
            .id("result-record")
            .key_context("ResultRecord")
            .track_focus(&self.ui.record_focus)
            .flex_1()
            .min_h_0()
            .text_sm()
            .when(loading, |d| d.opacity(0.55))
            .on_action(cx.listener(|this, _: &crate::RecordPrev, _, cx| this.step_record(false, cx)))
            .on_action(cx.listener(|this, _: &crate::RecordNext, _, cx| this.step_record(true, cx)))
            .on_action(cx.listener(|this, _: &crate::CopyCells, window, cx| this.copy_record_field(window, cx)))
            .on_action(cx.listener(|this, _: &crate::OpenCell, window, cx| {
                let (row, col) = (this.record_row(cx), this.record_col(cx));
                this.edit_record_field(row, col, window, cx);
            }))
            .on_action(cx.listener(|this, _: &crate::RelatedRows, window, cx| this.related_rows(window, cx)))
            .on_action(cx.listener(|this, _: &crate::NextPage, window, cx| this.step_page(true, window, cx)))
            .on_action(cx.listener(|this, _: &crate::PrevPage, window, cx| this.step_page(false, window, cx)))
            .child(div().flex_none().py_1().child(nav))
            .child(div().id("record-fields").flex_1().min_h_0().overflow_y_scroll().track_scroll(&self.ui.record_scroll).children(list))
            .into_any_element()
    }

    /// `‹ 1 / ? ›`, the page size, "Count all"; Query results only.
    fn footer(&self, key: Option<&Key>, cx: &mut Context<Self>) -> Option<AnyElement> {
        let e = self.entry(key?)?;
        let done = e.done.as_ref()?;
        let o = done.outcome().filter(|o| !o.columns.is_empty())?;
        let t = cx.theme();
        let muted = t.muted_foreground;
        let mut row = h_flex().flex_none().gap_2().items_center().px_3().py_1().border_t_1().border_color(t.border).text_xs().text_color(muted);
        if !done.paged() {
            let sorted = !e.page.sort.is_empty();
            row = row.child(format!("{}{}", rows_label(o), if sorted { " · sorted locally" } else { "" }));
            if o.truncated {
                row = row.child(div().text_color(t.warning).child("The result is cut at results.max_rows"));
            }
            return Some(row.into_any_element());
        }
        let (offset, size) = (done.page.offset, done.page.size);
        let total = e.count.as_ref().filter(|(f, _)| *f == done.page.filters).map(|(_, n)| *n);
        let sizes = [25u64, 50, 100, 200, 500, 1000];
        let view = cx.entity().downgrade();
        row = row
            .child(Button::new("page-prev").icon(IconName::ChevronLeft).ghost().xsmall().disabled(offset == 0).tooltip("Previous page (Cmd+[)").on_click(cx.listener(|this, _, window, cx| this.step_page(false, window, cx))))
            .child(page_label(offset, size, total))
            .child(Button::new("page-next").icon(IconName::ChevronRight).ghost().xsmall().disabled(!o.has_more).tooltip("Next page (Cmd+])").on_click(cx.listener(|this, _, window, cx| this.step_page(true, window, cx))))
            .child(
                Button::new("page-size")
                    .label(format!("{size} / page"))
                    .ghost()
                    .xsmall()
                    .dropdown_caret(true)
                    .dropdown_menu(move |menu, _, _| {
                        sizes.iter().fold(menu, |menu, &n| {
                            let view = view.clone();
                            menu.item(PopupMenuItem::new(format!("{n} rows")).checked(n == size).on_click(move |_, window, cx| {
                                view.update(cx, |this, cx| this.set_page_size(n, window, cx)).ok();
                            }))
                        })
                    }),
            );
        row = match total {
            Some(n) => row.child(format!("{n} rows in total")),
            None => row.child(Button::new("count-all").label("Count all").ghost().xsmall().on_click(cx.listener(|this, _, window, cx| this.count_all(window, cx)))),
        };
        Some(row.into_any_element())
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: it brings `gpui::test`, which shadows `#[test]`.
    use super::{JsonTip, TIP_LINE_CHARS, TIP_LINES, Tok, json_tokens};

    #[test]
    fn json_line_tokens() {
        let toks = |l: &str| json_tokens(l).into_iter().map(|(r, k)| (l[r].to_string(), k)).collect::<Vec<_>>();
        assert_eq!(toks(r#"  "a\"b": "x:y","#), [(r#""a\"b""#.into(), Tok::Key), (r#""x:y""#.into(), Tok::Str)]);
        assert_eq!(toks(r#"  "n": -1.5e3,"#), [(r#""n""#.into(), Tok::Key), ("-1.5e3".into(), Tok::Num)]);
        assert_eq!(toks("  true, false, null"), [("true".into(), Tok::Bool), ("false".into(), Tok::Bool), ("null".into(), Tok::Null)]);
        // A cut-off line ends inside its string.
        assert_eq!(toks(r#"  "ключ…"#), [(r#""ключ…"#.into(), Tok::Str)]);
        assert!(toks("  },").is_empty());
    }

    #[test]
    fn json_tip_is_pretty_and_capped() {
        let small = JsonTip::new(&serde_json::json!({"a": [1, 2]}));
        assert_eq!(small.lines, ["{", "  \"a\": [", "    1,", "    2", "  ]", "}"]);
        let big = JsonTip::new(&serde_json::Value::Array((0..TIP_LINES).map(|i| i.into()).collect()));
        assert_eq!(big.lines.len(), TIP_LINES + 1);
        assert_eq!(big.lines.last().unwrap().as_ref(), "… 2 more lines: double-click the cell for the whole value");
        let wide = JsonTip::new(&serde_json::json!(["x".repeat(TIP_LINE_CHARS + 10)]));
        assert_eq!(wide.lines[1].chars().count(), TIP_LINE_CHARS + 1);
    }
}
