//! Which columns of a result the table shows, and which stay in place while it scrolls: pinned ones
//! come first, hidden ones are left out (in the Record tab too). Only the view changes: filters,
//! copying and export keep every column.

use std::{
    collections::HashSet,
    path::{Path, PathBuf},
};

use db_exec::Column;
use gpui::{prelude::FluentBuilder as _, *};
use gpui_component::{
    ActiveTheme as _, Disableable as _, Icon, Sizable as _, WindowExt as _,
    button::{Button, ButtonVariants as _},
    checkbox::Checkbox,
    h_flex,
    input::{Input, InputState},
    v_flex,
};

use siesta_workspace::ResultColumns;

use crate::Siesta;

/// A column by name; a repeated name (`SELECT a.id, b.id`) also by its number.
pub type ColId = (String, usize);

pub fn ids(columns: &[Column]) -> Vec<ColId> {
    columns.iter().enumerate().map(|(i, c)| (c.name.clone(), columns[..i].iter().filter(|o| o.name == c.name).count())).collect()
}

/// The file, and what tells its results apart: the column names, so the choice survives an edited
/// `WHERE`; for documents, whose columns differ from page to page, the statement.
pub type Key = (PathBuf, Vec<String>);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Layout {
    /// In the order they were pinned.
    pinned: Vec<ColId>,
    hidden: HashSet<ColId>,
}

impl Layout {
    /// The shown columns as indexes into `ids`, pinned ones first, and how many are pinned.
    pub fn apply(&self, ids: &[ColId]) -> (Vec<usize>, usize) {
        let mut cols: Vec<usize> = self.pinned.iter().filter(|p| !self.hidden.contains(*p)).filter_map(|p| ids.iter().position(|i| i == p)).collect();
        let pinned = cols.len();
        cols.extend((0..ids.len()).filter(|&i| !self.hidden.contains(&ids[i]) && !self.pinned.contains(&ids[i])));
        // A page of documents with only hidden fields: an empty table would look like no data.
        if cols.is_empty() { ((0..ids.len()).collect(), 0) } else { (cols, pinned) }
    }

    pub fn is_hidden(&self, id: &ColId) -> bool {
        self.hidden.contains(id)
    }

    pub fn is_pinned(&self, id: &ColId) -> bool {
        self.pinned.contains(id)
    }

    /// Pinning a hidden column shows it.
    pub fn pin(&mut self, id: &ColId, on: bool) {
        self.pinned.retain(|p| p != id);
        if on {
            self.hidden.remove(id);
            self.pinned.push(id.clone());
        }
    }

    /// `false`: not done, it is the last one shown.
    pub fn hide(&mut self, id: &ColId, on: bool, ids: &[ColId]) -> bool {
        if !on {
            self.hidden.remove(id);
        } else if ids.iter().all(|i| i == id || self.hidden.contains(i)) {
            return false;
        } else {
            self.hidden.insert(id.clone());
        }
        true
    }

    /// `1 pinned · 2 hidden`; `None`: the result as it came.
    pub fn summary(&self, ids: &[ColId]) -> Option<String> {
        let (cols, pinned) = self.apply(ids);
        let hidden = ids.len() - cols.len();
        let parts: Vec<String> = [(pinned, "pinned"), (hidden, "hidden")].iter().filter(|(n, _)| *n > 0).map(|(n, what)| format!("{n} {what}")).collect();
        (!parts.is_empty()).then(|| parts.join(" · "))
    }

    pub fn show_all(&mut self) {
        self.hidden.clear();
    }

    /// Hides `these` but the pinned ones. One column always stays: the first of them when nothing
    /// else is shown.
    pub fn hide_all(&mut self, these: &[ColId], ids: &[ColId]) {
        self.hidden.extend(these.iter().filter(|i| !self.pinned.contains(i)).cloned());
        if ids.iter().all(|i| self.hidden.contains(i))
            && let Some(first) = these.first()
        {
            self.hidden.remove(first);
        }
    }
}

/// Layouts kept; the one changed longest ago goes first.
const KEPT: usize = 200;

/// The layouts of every result, the last changed at the end. Saved in `state.json`.
#[derive(Default)]
pub struct Layouts(Vec<(Key, Layout)>);

impl Layouts {
    pub fn get(&self, key: &Key) -> Option<&Layout> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, l)| l)
    }

    /// A layout that changes nothing is not kept.
    pub fn set(&mut self, key: Key, layout: Layout) {
        self.0.retain(|(k, _)| *k != key);
        if layout != Layout::default() {
            self.0.push((key, layout));
        }
        let over = self.0.len().saturating_sub(KEPT);
        self.0.drain(..over);
    }

    /// Files were renamed.
    pub fn rename(&mut self, to: impl Fn(&Path) -> PathBuf) {
        for ((path, _), _) in &mut self.0 {
            *path = to(path);
        }
    }

    /// Without the files that are gone.
    pub fn save(&self) -> Vec<ResultColumns> {
        let sorted = |h: &HashSet<ColId>| {
            let mut v: Vec<ColId> = h.iter().cloned().collect();
            v.sort();
            v
        };
        self.0.iter().filter(|((p, _), _)| p.is_file()).map(|((path, result), l)| ResultColumns { path: path.clone(), result: result.clone(), pinned: l.pinned.clone(), hidden: sorted(&l.hidden) }).collect()
    }

    pub fn load(saved: Vec<ResultColumns>) -> Self {
        Layouts(saved.into_iter().map(|c| ((c.path, c.result), Layout { pinned: c.pinned, hidden: c.hidden.into_iter().collect() })).collect())
    }
}

/// The "Columns…" dialog: search, show / hide, pin. Every click applies at once.
struct ColumnsForm {
    app: WeakEntity<Siesta>,
    search: Entity<InputState>,
}

impl Render for ColumnsForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let muted = cx.theme().muted_foreground;
        let query = self.search.read(cx).value().trim().to_lowercase();
        let (columns, layout) = self.app.upgrade().and_then(|a| a.read(cx).shown_layout(cx)).unwrap_or_default();
        let ids = ids(&columns);
        let hidden = ids.iter().filter(|i| layout.is_hidden(i)).count();
        // Both buttons act on what the search lists.
        let listed: Vec<ColId> = ids.iter().filter(|i| i.0.to_lowercase().contains(&query)).cloned().collect();
        let can_show = listed.iter().any(|i| layout.is_hidden(i));
        let can_hide = {
            let mut after = layout.clone();
            after.hide_all(&listed, &ids);
            after != layout
        };
        let (to_show, to_hide) = (listed.clone(), listed);
        let found = !query.is_empty();
        let rows = columns.iter().zip(&ids).enumerate().filter(|(_, (c, _))| c.name.to_lowercase().contains(&query)).map(|(i, (c, id))| {
            let pinned = layout.is_pinned(id);
            let (show, pin) = (id.clone(), id.clone());
            h_flex()
                .w_full()
                .gap_3()
                .items_center()
                .child(Checkbox::new(("column-show", i)).label(c.name.clone()).checked(!layout.is_hidden(id)).on_click(cx.listener(move |this, on: &bool, window, cx| {
                    let (id, on) = (show.clone(), *on);
                    this.app.update(cx, |app, cx| app.hide_column(&id, !on, window, cx)).ok();
                    cx.notify();
                })))
                .child(div().flex_1().min_w_0().truncate().text_xs().text_color(muted).child(c.type_name.clone()))
                .child(
                    Button::new(("column-pin", i)).icon(Icon::default().data(include_bytes!("../assets/pin.svg"))).xsmall().map(|b| if pinned { b.primary() } else { b.ghost() }).tooltip(if pinned { "Unpin" } else { "Pin to the left" }).on_click(cx.listener(
                        move |this, _, window, cx| {
                            this.app.update(cx, |app, cx| app.pin_column(&pin, !pinned, window, cx)).ok();
                            cx.notify();
                        },
                    )),
                )
        });
        let list = v_flex().id("columns-list").max_h(window.viewport_size().height * 0.55).overflow_y_scroll().gap_2().children(rows);
        v_flex().gap_3().child(Input::new(&self.search).cleanable(true)).child(list).child(
            h_flex()
                .gap_2()
                .items_center()
                .child(div().flex_1().text_sm().text_color(muted).child(if hidden == 0 { format!("{} columns", ids.len()) } else { format!("{hidden} of {} hidden", ids.len()) }))
                .child(Button::new("columns-none").label(if found { "Hide found" } else { "Hide all" }).disabled(!can_hide).tooltip("Pinned columns stay; so does one column at least").on_click(cx.listener(move |this, _, window, cx| {
                    this.app.update(cx, |app, cx| app.hide_columns(&to_hide, window, cx)).ok();
                    cx.notify();
                })))
                .child(Button::new("columns-all").label(if found { "Show found" } else { "Show all" }).disabled(!can_show).on_click(cx.listener(move |this, _, window, cx| {
                    this.app.update(cx, |app, cx| app.show_columns(&to_show, window, cx)).ok();
                    cx.notify();
                })))
                .child(Button::new("columns-done").label("Done").primary().on_click(|_, window, cx| window.close_dialog(cx))),
        )
    }
}

impl Siesta {
    /// The columns of the shown result and their layout.
    pub(crate) fn shown_layout(&self, cx: &App) -> Option<(Vec<Column>, Layout)> {
        let (key, columns) = self.layout_key(cx)?;
        Some((columns, self.store.layouts.get(&key).cloned().unwrap_or_default()))
    }

    fn layout_key(&self, cx: &App) -> Option<(Key, Vec<Column>)> {
        let shown = self.shown_key(cx)?;
        let done = self.store.entries.get(&shown)?.done.clone()?;
        let columns = done.outcome()?.columns.clone();
        let names = if done.dialect().is_sql() { columns.iter().map(|c| c.name.clone()).collect() } else { vec![shown.1] };
        Some(((shown.0, names), columns))
    }

    /// Changes the layout of the shown result and lays the table out again.
    fn change_layout(&mut self, window: &mut Window, cx: &mut Context<Self>, change: impl FnOnce(&mut Layout, &[ColId]) -> bool) {
        let Some((key, columns)) = self.layout_key(cx) else { return };
        let ids = ids(&columns);
        let mut layout = self.store.layouts.get(&key).cloned().unwrap_or_default();
        if !change(&mut layout, &ids) {
            return window.push_notification("At least one column stays visible", cx);
        }
        let (cols, pinned) = layout.apply(&ids);
        self.store.layouts.set(key, layout);
        self.remember(cx);
        // A cell edited in place keeps its value; its column may move or go.
        self.commit_inline(window, cx);
        let selected = self.selected(cx);
        self.ui.table.update(cx, |t, cx| {
            // The widths the user dragged stay with their columns.
            let widths: Vec<(usize, Pixels)> = t.delegate().cols.iter().enumerate().filter_map(|(i, &c)| Some((c, t.col_width(i)?))).collect();
            t.delegate_mut().lay_out(cols, pinned, &widths);
            t.refresh(cx);
            match selected.and_then(|(r, c)| Some((r, t.delegate().shown_col(c)?))) {
                Some((r, c)) => t.set_selected_cell(r, c, cx),
                None => t.clear_selection(cx),
            }
            cx.notify();
        });
        cx.notify();
    }

    pub(crate) fn pin_column(&mut self, id: &ColId, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.change_layout(window, cx, |l, _| {
            l.pin(id, on);
            true
        });
    }

    pub(crate) fn hide_column(&mut self, id: &ColId, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.change_layout(window, cx, |l, ids| l.hide(id, on, ids));
    }

    pub(crate) fn show_all_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.change_layout(window, cx, |l, _| {
            l.show_all();
            true
        });
    }

    /// "Hide all" / "Show all" of the dialog, for the columns it lists.
    pub(crate) fn hide_columns(&mut self, these: &[ColId], window: &mut Window, cx: &mut Context<Self>) {
        self.change_layout(window, cx, |l, ids| {
            l.hide_all(these, ids);
            true
        });
    }

    fn show_columns(&mut self, these: &[ColId], window: &mut Window, cx: &mut Context<Self>) {
        self.change_layout(window, cx, |l, ids| these.iter().all(|i| l.hide(i, false, ids)));
    }

    /// "Columns…": the result header's button, the Run menu, the palette.
    pub(crate) fn open_columns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.shown_layout(cx).is_none_or(|(c, _)| c.is_empty()) {
            return window.push_notification("No result with columns is shown", cx);
        }
        let app = cx.entity().downgrade();
        let search = cx.new(|cx| InputState::new(window, cx).placeholder("Search columns"));
        let input = search.clone();
        let form = cx.new(|cx| {
            cx.observe(&search, |_, _, cx| cx.notify()).detach();
            ColumnsForm { app, search }
        });
        window.open_dialog(cx, move |dialog, _, _| dialog.w(px(460.)).title("Columns").child(form.clone()));
        input.update(cx, |s, cx| s.focus(window, cx));
    }
}

#[cfg(test)]
mod tests {
    use super::{KEPT, Layout, Layouts, ids};

    #[test]
    fn layouts_survive_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.sql");
        std::fs::write(&file, "").unwrap();
        let key = |n: usize| (file.clone(), vec![n.to_string()]);
        let mut l = Layout::default();
        l.pin(&("b".into(), 1), true);
        l.hide(&("a".into(), 0), true, &[("a".into(), 0), ("b".into(), 1)]);
        let mut all = Layouts::default();
        for n in 0..KEPT + 5 {
            all.set(key(n), l.clone());
        }
        all.set((dir.path().join("gone.sql"), vec![]), l.clone());
        let mut back = Layouts::load(all.save());
        assert_eq!(back.get(&key(KEPT + 4)), Some(&l));
        assert!(back.get(&key(0)).is_none(), "the oldest went");
        assert!(back.get(&(dir.path().join("gone.sql"), vec![])).is_none());
        back.set(key(KEPT + 4), Layout::default());
        assert!(back.get(&key(KEPT + 4)).is_none());
        back.rename(|_| "/x/b.sql".into());
        assert!(back.get(&("/x/b.sql".into(), vec![(KEPT + 3).to_string()])).is_some());
    }

    #[test]
    fn pinned_first_hidden_out() {
        let cols: Vec<db_exec::Column> = ["id", "a", "id", "b"].iter().map(|n| db_exec::Column { name: n.to_string(), type_name: String::new() }).collect();
        let ids = ids(&cols);
        let mut l = Layout::default();
        assert_eq!(l.apply(&ids), (vec![0, 1, 2, 3], 0));
        assert_eq!(l.summary(&ids), None);
        l.pin(&ids[3], true);
        l.pin(&ids[2], true); // the second `id`, not the first
        assert_eq!(l.apply(&ids), (vec![3, 2, 0, 1], 2));
        assert!(l.hide(&ids[3], true, &ids) && l.hide(&ids[0], true, &ids));
        assert_eq!(l.apply(&ids), (vec![2, 1], 1));
        assert_eq!(l.summary(&ids).as_deref(), Some("1 pinned · 2 hidden"));
        // Shown again it is still pinned; unpinned it goes back to its place.
        l.hide(&ids[3], false, &ids);
        l.pin(&ids[2], false);
        assert_eq!(l.apply(&ids), (vec![3, 1, 2], 1));
        // The last one can't be hidden.
        assert!(l.hide(&ids[1], true, &ids) && l.hide(&ids[2], true, &ids) && !l.hide(&ids[3], true, &ids));
        // Another page of documents, all of its fields hidden.
        assert_eq!(l.apply(&ids[..1]), (vec![0], 0));
        l.show_all();
        assert_eq!(l.apply(&ids), (vec![3, 0, 1, 2], 1));
        // Hide all: the pinned one stays, without any the first does; a search hides only its finds.
        l.hide_all(&ids, &ids);
        assert_eq!(l.apply(&ids), (vec![3], 1));
        let mut l = Layout::default();
        l.hide_all(&ids[1..2], &ids);
        assert_eq!(l.apply(&ids), (vec![0, 2, 3], 0));
        l.hide_all(&ids, &ids);
        assert_eq!(l.apply(&ids), (vec![0], 0));
    }
}
