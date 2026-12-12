//! "Import CSV…" of a table in the DB tab: pick a file, check which CSV column goes where, import.
//! All rows or none, on the session of the current file ([`db_exec::Session::import_csv`]).

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use db_conn::Connection;
use db_exec::{ColumnInfo, CsvColumn, CsvImport, CsvPreview, TableKind, csv_mapping, csv_preview};
use gpui::{prelude::FluentBuilder as _, *};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    menu::{DropdownMenu as _, PopupMenuItem},
    v_flex,
};

use crate::{
    Siesta,
    runner::{Handles, Opts, RT, SlotKey, acquire},
};

const DELIMITERS: [(&str, u8); 4] = [("Comma ,", b','), ("Semicolon ;", b';'), ("Tab", b'\t'), ("Pipe |", b'|')];

/// The table, and the session the rows go through.
#[derive(Clone)]
pub struct Target {
    pub slot: SlotKey,
    pub conn: Connection,
    pub schema: String,
    pub table: String,
    pub columns: Vec<ColumnInfo>,
}

/// An import on its way. Dropped with the dialog (closed, or the app quits): it stops.
struct Running {
    handles: Handles,
    rows: Arc<AtomicU64>,
    started: Instant,
    /// It ended by itself: nothing to stop.
    done: bool,
}

impl Drop for Running {
    fn drop(&mut self) {
        if !self.done {
            self.handles.stop();
        }
    }
}

pub struct CsvForm {
    app: WeakEntity<Siesta>,
    target: Target,
    file: PathBuf,
    preview: CsvPreview,
    header: bool,
    /// Per CSV column: the index of the table column, `None` = skipped.
    pub map: Vec<Option<usize>>,
    running: Option<Running>,
    pub error: Option<String>,
}

/// Room for long names and values side by side, as the other data windows have.
fn dialog_width(window: &Window) -> Pixels {
    (window.viewport_size().width * 0.85).min(px(1000.))
}

/// What the dialog shows as the columns to import.
pub fn spec(target: &Target, header: bool, delimiter: u8, map: &[Option<usize>]) -> CsvImport {
    let binary = |ty: &str| ["blob", "binary"].iter().any(|b| ty.to_ascii_lowercase().contains(b));
    CsvImport {
        schema: target.schema.clone(),
        table: target.table.clone(),
        columns: map
            .iter()
            .enumerate()
            .filter_map(|(from, to)| {
                let c = &target.columns[(*to)?];
                Some(CsvColumn { from, name: c.name.clone(), nullable: c.nullable, binary: binary(&c.data_type) })
            })
            .collect(),
        header,
        delimiter,
    }
}

async fn import_job(h: Handles, conn: Connection, opts: Opts, file: PathBuf, spec: CsvImport, rows: Arc<AtomicU64>, token: u64) -> (Result<(u64, Vec<String>), String>, bool) {
    let mut g = match acquire(&h, &conn, opts, token).await {
        Ok(Some(g)) => g,
        Ok(None) => return (Err("Cancelled".into()), false),
        Err(e) => return (Err(e.to_string()), false),
    };
    let s = g.as_mut().expect("session opened");
    let r = s.import_csv(&file, &spec, &rows, &|| h.valid(token)).await;
    let r = r.map_err(|e| if h.valid(token) { format!("{}{}", e.message, e.detail.as_ref().map(|d| format!("\n{d}")).unwrap_or_default()) } else { "Cancelled".into() });
    (r, s.in_transaction())
}

impl CsvForm {
    fn new(app: WeakEntity<Siesta>, target: Target, file: PathBuf, preview: CsvPreview) -> Self {
        let mut form = CsvForm { app, target, file, preview, header: true, map: vec![], running: None, error: None };
        // No name matches a column: the first line is most likely data.
        form.remap();
        if form.map.iter().all(Option::is_none) {
            form.header = false;
            form.remap();
        }
        form
    }

    fn remap(&mut self) {
        let names: Vec<String> = self.target.columns.iter().map(|c| c.name.clone()).collect();
        self.map = csv_mapping(&self.preview.first, self.header, &names);
    }

    fn set_delimiter(&mut self, d: u8, cx: &mut Context<Self>) {
        match csv_preview(&self.file, Some(d)) {
            Ok(p) => {
                (self.preview, self.error) = (p, None);
                self.remap();
            }
            Err(e) => self.error = Some(e.to_string()),
        }
        cx.notify();
    }

    /// A table column takes one CSV column: the choice frees it elsewhere.
    pub fn choose(&mut self, csv: usize, to: Option<usize>, cx: &mut Context<Self>) {
        for m in self.map.iter_mut().filter(|m| to.is_some() && **m == to) {
            *m = None;
        }
        self.map[csv] = to;
        cx.notify();
    }

    /// The Import button; a protected connection asks first.
    pub fn import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.running.is_some() {
            return;
        }
        if !self.target.conn.protected {
            return self.start(window, cx);
        }
        let name = self.file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let answer = window.prompt(PromptLevel::Warning, &format!("Import into {} on PROTECTED {}?", self.target.table, self.target.slot.1), Some(&format!("Every row of {name} is added to the table.")), &["Import", "Cancel"], cx);
        cx.spawn_in(window, async move |this, cx| {
            if answer.await == Ok(0) {
                this.update_in(cx, |this, window, cx| this.start(window, cx)).ok();
            }
        })
        .detach();
    }

    fn start(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let spec = spec(&self.target, self.header, self.preview.delimiter, &self.map);
        let (rows, form) = (Arc::new(AtomicU64::new(0)), cx.entity().downgrade());
        let (target, file) = (self.target.clone(), self.file.clone());
        let Ok(handles) = self.app.update(cx, |app, cx| app.start_import(target, file, spec, rows.clone(), form, window, cx)) else { return };
        self.error = None;
        self.running = Some(Running { handles, rows, started: Instant::now(), done: false });
        // The row count moves while it runs.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_millis(200)).await;
                let more = this.update(cx, |this, cx| {
                    cx.notify();
                    this.running.is_some()
                });
                if !more.unwrap_or(false) {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    /// The import ended; `error`: why nothing was imported.
    fn ended(&mut self, error: Option<String>, cx: &mut Context<Self>) {
        if let Some(mut r) = self.running.take() {
            r.done = true;
        }
        self.error = error;
        cx.notify();
    }
}

impl Render for CsvForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let t = cx.theme();
        let (muted, danger, border) = (t.muted_foreground, t.danger, t.border);
        let busy = self.running.is_some();
        let view = cx.entity().downgrade();
        let current = self.preview.delimiter;
        let label = DELIMITERS.iter().find(|(_, d)| *d == current).map_or("Comma ,", |(l, _)| *l);
        let delimiter = {
            let view = view.clone();
            Button::new("csv-delimiter").label(label).dropdown_caret(true).outline().small().disabled(busy).dropdown_menu(move |menu, _, _| {
                DELIMITERS.iter().fold(menu, |menu, (label, d)| {
                    let (view, d) = (view.clone(), *d);
                    menu.item(PopupMenuItem::new(*label).checked(d == current).on_click(move |_, _, cx| {
                        view.update(cx, |this, cx| this.set_delimiter(d, cx)).ok();
                    }))
                })
            })
        };
        let options = h_flex()
            .gap_4()
            .items_center()
            .child(Checkbox::new("csv-header").label("First line is a header").checked(self.header).disabled(busy).on_click(cx.listener(|this, v: &bool, _, cx| {
                this.header = *v;
                this.remap();
                cx.notify();
            })))
            .child(div().text_sm().text_color(muted).child("Delimiter"))
            .child(delimiter);
        let pick_w = dialog_width(window) * 0.36;
        let names: Arc<Vec<(String, String)>> = Arc::new(self.target.columns.iter().map(|c| (c.name.clone(), c.data_type.clone())).collect());
        let sample = if self.header { self.preview.second.as_ref() } else { Some(&self.preview.first) };
        let rows = self.map.iter().enumerate().map(|(i, to)| {
            let to = *to;
            let name = if self.header { self.preview.first[i].clone() } else { format!("Column {}", i + 1) };
            let example = sample.and_then(|s| s.get(i)).map(|s| s.lines().next().unwrap_or("").chars().take(80).collect::<String>()).unwrap_or_default();
            let (view, names) = (view.clone(), names.clone());
            let picked = to.map_or("Skip".to_string(), |c| format!("{} · {}", names[c].0, names[c].1));
            let pick = Button::new(("csv-to", i)).label(picked).dropdown_caret(true).outline().w_full().disabled(busy).dropdown_menu(move |menu, _, _| {
                let item = |label: String, value: Option<usize>| {
                    let view = view.clone();
                    PopupMenuItem::new(label).checked(to == value).on_click(move |_, _, cx| {
                        view.update(cx, |this, cx| this.choose(i, value, cx)).ok();
                    })
                };
                // As wide as its button. Only a long list scrolls: a scrolled one cuts its first item.
                let menu = menu.min_w(pick_w).max_w(pick_w).when(names.len() > 12, |m| m.scrollable(true).max_h(px(420.)));
                names.iter().enumerate().fold(menu.item(item("Skip".into(), None)), |menu, (c, (name, ty))| menu.item(item(format!("{name} · {ty}"), Some(c))))
            });
            h_flex()
                .w_full()
                .gap_3()
                .items_center()
                .child(div().flex_1().min_w_0().truncate().child(name))
                .child(div().flex_1().min_w_0().truncate().text_sm().text_color(muted).child(example))
                .child(div().flex_none().text_color(muted).child("→"))
                .child(div().flex_none().w(pick_w).child(pick))
        });
        let list = v_flex().id("csv-columns").max_h(window.viewport_size().height * 0.55).overflow_y_scroll().gap_3().py_3().border_t_1().border_b_1().border_color(border).children(rows);
        let head = |text: &'static str| div().text_xs().text_color(muted).child(text);
        let heads = h_flex()
            .w_full()
            .gap_3()
            .child(head("CSV column").flex_1())
            .child(head("First value").flex_1())
            .child(div().flex_none().text_xs().opacity(0.).child("→"))
            .child(head("Table column").flex_none().w(pick_w));
        let unfilled: Vec<&str> = self.target.columns.iter().enumerate().filter(|(i, _)| !self.map.contains(&Some(*i))).map(|(_, c)| c.name.as_str()).collect();
        let note = if unfilled.is_empty() { String::new() } else { format!("Left to their defaults: {}. ", unfilled.join(", ")) };
        let status = match &self.running {
            Some(r) => format!("Importing… {} rows, {:.0} s", r.rows.load(Ordering::Relaxed), r.started.elapsed().as_secs_f32()),
            None => String::new(),
        };
        v_flex()
            .gap_3()
            .child(div().text_sm().text_color(muted).truncate().child(self.file.display().to_string()))
            .child(options)
            .child(v_flex().gap_1().child(heads).child(list))
            .child(div().text_sm().text_color(muted).child(format!("{note}Empty cells become NULL where the column allows it. If a row fails, nothing is imported.")))
            .children(self.error.clone().map(|e| div().text_sm().text_color(danger).child(e)))
            .child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().text_sm().text_color(muted).child(status))
                    .child(Button::new("csv-cancel").label(if busy { "Stop" } else { "Cancel" }).on_click(cx.listener(|this, _, window, cx| match &this.running {
                        // The job answers "Cancelled" when it has undone its rows.
                        Some(r) => r.handles.stop(),
                        None => window.close_dialog(cx),
                    })))
                    .child(
                        Button::new("csv-import")
                            .label("Import")
                            .map(|b| if self.target.conn.protected { b.danger() } else { b.primary() })
                            .loading(busy)
                            .disabled(busy || self.map.iter().all(Option::is_none))
                            .on_click(cx.listener(|this, _, window, cx| this.import(window, cx))),
                    ),
            )
    }
}

impl Siesta {
    /// The DB tab's "Import CSV…": the file dialog, then the mapping.
    pub(crate) fn pick_csv(&mut self, schema: &str, table: &str, window: &mut Window, cx: &mut Context<Self>) {
        let target = match self.import_target(schema, table) {
            Ok(t) => t,
            Err(e) => return window.push_notification(e, cx),
        };
        let picked = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some("Import".into()) });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = picked.await else { return };
            let Some(file) = paths.into_iter().next() else { return };
            this.update_in(cx, |this, window, cx| _ = this.open_csv(target, &file, window, cx)).ok();
        })
        .detach();
    }

    /// The table on the current file's connection, or why nothing can be imported into it.
    pub(crate) fn import_target(&self, schema: &str, table: &str) -> Result<Target, String> {
        let path = self.doc().map(|d| (*d.path).clone()).ok_or("Open a .sql file first")?;
        let (name, conn) = self.connection_of(&path)?;
        if conn.read_only {
            return Err(format!("'{name}' is read-only: nothing can be imported"));
        }
        let key = crate::schema_cache::key(&conn);
        let schemas = self.schemas.borrow();
        let found = schemas.schemas.get(&key).and_then(|s| s.schemas.iter().find(|s| s.name == schema)?.tables.iter().find(|t| t.name == table && t.kind == TableKind::Table));
        let columns = found.ok_or("The table is not in the loaded schema: refresh it")?.columns.clone();
        Ok(Target { slot: (path, name, conn.database.clone()), conn, schema: schema.into(), table: table.into(), columns })
    }

    pub(crate) fn open_csv(&mut self, target: Target, file: &Path, window: &mut Window, cx: &mut Context<Self>) -> Option<Entity<CsvForm>> {
        let preview = match csv_preview(file, None) {
            Ok(p) => p,
            Err(e) => {
                window.push_notification(format!("{}: {e}", file.display()), cx);
                return None;
            }
        };
        let title = format!("Import CSV into {} on {}", target.table, target.slot.1);
        let app = cx.entity().downgrade();
        let form = cx.new(|_| CsvForm::new(app, target, file.to_path_buf(), preview));
        let shown = form.clone();
        window.open_dialog(cx, move |dialog, window, _| dialog.w(dialog_width(window)).title(title.clone()).child(shown.clone()));
        Some(form)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_import(&mut self, target: Target, file: PathBuf, spec: CsvImport, rows: Arc<AtomicU64>, form: WeakEntity<CsvForm>, window: &mut Window, cx: &mut Context<Self>) -> Handles {
        let Target { slot, conn, schema, table, .. } = target;
        let (handles, token) = self.handles_of(&slot.0, &slot.1, &conn);
        let names = spec.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(", ");
        let job = RT.spawn(import_job(handles.clone(), conn.clone(), self.opts(&conn), file.clone(), spec, rows, token));
        let started = Instant::now();
        cx.spawn_in(window, async move |this, cx| {
            let (result, in_tx) = job.await.unwrap_or_else(|e| (Err(e.to_string()), false));
            this.update_in(cx, |this, window, cx| {
                if let Some(s) = this.slots.get_mut(&slot) {
                    s.in_tx = in_tx;
                }
                let file_name = file.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                // A comment: "Run again" in History must not look like it repeats the import.
                let entry = db_exec::history::Entry {
                    source: "gui".into(),
                    connection: slot.1.clone(),
                    database: slot.2.clone(),
                    sql: format!("-- import {} into {schema}.{table} ({names})", file_name.replace(['\n', '\r'], " ")),
                    duration_ms: started.elapsed().as_millis() as u64,
                    affected: result.as_ref().ok().map(|r| r.0),
                    error: result.as_ref().err().cloned(),
                    ..Default::default()
                };
                this.record_history(&slot.0, vec![entry], cx);
                let open = form.upgrade();
                if let Some(form) = &open {
                    form.update(cx, |f, cx| f.ended(result.as_ref().err().cloned(), cx));
                }
                match result {
                    Ok((n, warnings)) => {
                        if open.is_some() {
                            window.close_dialog(cx);
                        }
                        window.push_notification(format!("Imported {n} row{} into {table}{}", if n == 1 { "" } else { "s" }, if in_tx { ", not committed yet" } else { "" }), cx);
                        if !warnings.is_empty() {
                            window.push_notification(format!("The server warned: {}", warnings.join("; ")), cx);
                        }
                    }
                    Err(e) if open.is_none() => window.push_notification(format!("Nothing was imported: {e}"), cx),
                    Err(_) => {}
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        handles
    }
}

#[cfg(test)]
mod tests {
    use super::{Target, spec};

    #[test]
    fn the_mapping_becomes_columns() {
        let col = |name: &str, ty: &str, nullable| db_exec::ColumnInfo { name: name.into(), data_type: ty.into(), nullable, primary_key: false, ordinal: 1 };
        let conn = db_conn::Connection { name: "c".into(), driver: db_conn::Driver::MySql, url: None, host: None, socket: None, port: None, ssh: None, database: None, user: None, password: None, password_enc: None, ssl: Default::default(), read_only: false, protected: false, schema: None, init_sql: None, color: None, statement_timeout_ms: None, manual_commit: false };
        let t = Target { slot: ("a.sql".into(), "c".into(), None), conn, schema: "d".into(), table: "t".into(), columns: vec![col("id", "int(11)", false), col("pic", "LONGBLOB", true)] };
        let s = spec(&t, true, b';', &[Some(1), None, Some(0)]);
        let got: Vec<_> = s.columns.iter().map(|c| (c.from, c.name.as_str(), c.nullable, c.binary)).collect();
        assert_eq!(got, [(0, "pic", true, true), (2, "id", false, false)]);
    }
}
