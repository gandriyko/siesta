//! "Export…" of a shown result: every row of a read, run again on the result's session and
//! streamed into the file picked in the save dialog. What cannot run again (a write's returned
//! rows, a page of an Elasticsearch scroll) is written from the rows already fetched.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicU64},
    time::Instant,
};

use db_conn::{Connection, Driver};
use db_exec::{ExportFormat, Outcome, Page, PartFile, Writer};
use gpui::*;
use gpui_component::WindowExt as _;
use sql_split::Kind;

use crate::{
    Siesta,
    results::{Done, Key},
    runner::{Handles, Opts, RT, acquire},
};

/// The result can be read again, so the export holds every row.
pub fn runs_again(done: &Done) -> bool {
    matches!(done.kind, Kind::Query | Kind::Read) && !(done.driver == Driver::Elastic && reads_next_page(&done.text))
}

/// An Elasticsearch request that moves a scroll or an SQL cursor on: again, it gives the page after
/// the shown one.
fn reads_next_page(text: &str) -> bool {
    sql_split::es_request(text).is_some_and(|r| {
        let path = r.path.split('?').next().unwrap_or("");
        path.contains("/_search/scroll") || (path.trim_matches('/') == "_sql" && r.body.contains("\"cursor\""))
    })
}

/// MongoDB documents have no fixed columns: no CSV of a re-read.
pub fn formats(done: &Done) -> &'static [(ExportFormat, &'static str)] {
    const ALL: [(ExportFormat, &str); 3] = [(ExportFormat::Csv, "Export as CSV…"), (ExportFormat::Json, "Export as JSON…"), (ExportFormat::Jsonl, "Export as JSON Lines…")];
    if done.driver == Driver::Mongo && runs_again(done) { &ALL[1..] } else { &ALL }
}

/// The rows already here into `target`; the row count.
fn write_fetched(o: &Outcome, format: ExportFormat, target: &Path) -> Result<u64, String> {
    let io = |e: std::io::Error| e.to_string();
    let mut part = PartFile::create(target, u64::MAX).map_err(io)?;
    let mut w = Writer::new(&mut part, format);
    w.columns(&o.columns).map_err(io)?;
    for row in &o.rows {
        w.row(row).map_err(io)?;
    }
    let rows = w.finish().map_err(io)?.1;
    part.publish(true).map_err(io)?;
    Ok(rows)
}

/// What runs on the tokio side.
pub struct Job {
    pub sql: String,
    pub kind: Kind,
    /// Sort and filters of the shown result.
    pub page: Page,
    pub format: ExportFormat,
    pub target: PathBuf,
}

/// Every row of the job's statement on the session of `h`. The target appears only when complete;
/// an existing file there was the user's choice in the save dialog.
pub async fn export_job(h: Handles, conn: Connection, opts: Opts, job: Job, progress: Arc<AtomicU64>, token: u64) -> Result<u64, String> {
    let mut g = acquire(&h, &conn, opts, token).await.map_err(|e| e.to_string())?.ok_or("Cancelled")?;
    let io = |e: std::io::Error| format!("{}: {e}", job.target.display());
    let mut part = PartFile::create(&job.target, u64::MAX).map_err(io)?;
    let mut w = Writer::new(&mut part, job.format);
    g.as_mut().expect("session opened").export(&job.sql, job.kind, &job.page, &mut w, &progress).await.map_err(|e| e.to_string())?;
    let rows = w.finish().map_err(io)?.1;
    // Cancelled while the last rows were arriving.
    if !h.valid(token) {
        return Err("Cancelled".into());
    }
    part.publish(true).map_err(io)?;
    Ok(rows)
}

fn rows_label(n: u64) -> String {
    format!("{n} row{}", if n == 1 { "" } else { "s" })
}

impl Siesta {
    /// The shown result, if it can be exported now; else says why not.
    fn exportable(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Option<(Key, Arc<Done>)> {
        let key = self.shown_key(cx)?;
        let e = self.store.entries.get(&key)?;
        let done = e.done.clone().filter(|d| d.outcome().is_some())?;
        if e.running.is_some() {
            window.push_notification("Wait for the running statement", cx);
            return None;
        }
        // Pending edits belong to the rows on screen, and the export reads the server's.
        let n = self.ui.edit.as_ref().filter(|ed| ed.key == key).map_or(0, |ed| ed.changes.len());
        if n > 0 {
            window.push_notification(format!("Save or discard the {n} pending change{} first", if n == 1 { "" } else { "s" }), cx);
            return None;
        }
        Some((key, done))
    }

    /// The save dialog, then [`Siesta::export_to`].
    pub(crate) fn export_result(&mut self, format: ExportFormat, window: &mut Window, cx: &mut Context<Self>) {
        let Some((key, done)) = self.exportable(window, cx) else { return };
        let dir = self.export_dir.clone().or_else(|| std::env::home_dir().map(|h| Some(h.join("Downloads")).filter(|d| d.is_dir()).unwrap_or(h))).unwrap_or_default();
        let stem = key.0.file_stem().and_then(|s| s.to_str()).unwrap_or("result");
        let picked = cx.prompt_for_new_path(&dir, Some(&format!("{stem}.{}", format.name())));
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = picked.await else { return };
            this.update_in(cx, |this, window, cx| this.export_to(key, done, format, path, window, cx)).ok();
        })
        .detach();
    }

    pub(crate) fn export_to(&mut self, key: Key, done: Arc<Done>, format: ExportFormat, target: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.export_dir = target.parent().map(Path::to_path_buf);
        if !runs_again(&done) {
            let to = target.clone();
            let write = cx.background_spawn(async move { done.outcome().map_or(Err("no rows".into()), |o| write_fetched(o, format, &to)) });
            cx.spawn_in(window, async move |_, cx| {
                let msg = match write.await {
                    Ok(n) => format!("Exported only the {} already fetched to {}", rows_label(n), target.display()),
                    Err(e) => format!("Export failed: {e}"),
                };
                cx.update(|window, cx| window.push_notification(msg, cx)).ok();
            })
            .detach();
            return;
        }
        // The connection of that result, not necessarily the picked one now.
        let Some(conn) = self.docs.iter().find(|d| *d.path == key.0).and_then(|d| d.conns.connections.get(&done.conn).map(|c| c.with_database(done.database.as_deref()))) else {
            return window.push_notification(format!("No connection '{}' any more", done.conn), cx);
        };
        let Some(e) = self.store.entries.get_mut(&key) else { return };
        if e.running.is_some() {
            return window.push_notification("Wait for the running statement", cx);
        }
        let started = Instant::now();
        let progress = Arc::new(AtomicU64::new(0));
        e.running = Some(started);
        e.exporting = Some(progress.clone());
        let opts = self.opts(&conn);
        let (handles, token) = self.handles_of(&key.0, &done.conn, &conn);
        // A local sort is not the server's: only a paged result's sort and filters go along.
        let page = if done.paged() { done.page.clone() } else { Page::default() };
        let job = Job { sql: done.text.clone(), kind: done.kind, page, format, target: target.clone() };
        let handle = RT.spawn(export_job(handles, conn, opts, job, progress.clone(), token));
        self.ensure_ticker(window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let result = handle.await.unwrap_or_else(|e| Err(format!("Internal error: {e}")));
            this.update_in(cx, |this, window, cx| {
                if let Some(e) = this.store.entries.get_mut(&key)
                    && e.exporting.as_ref().is_some_and(|p| Arc::ptr_eq(p, &progress))
                {
                    e.exporting = None;
                    if e.running == Some(started) {
                        e.running = None;
                    }
                }
                let written = done.bound.as_ref().map_or(done.text.as_str(), |b| b.sql.template.as_str());
                let entry = db_exec::history::Entry {
                    source: "gui".into(),
                    connection: done.conn.clone(),
                    database: done.database.clone(),
                    sql: written.to_string(),
                    params: done.bound.as_ref().map(|b| b.shown.clone()).unwrap_or_default(),
                    duration_ms: started.elapsed().as_millis() as u64,
                    rows: result.as_ref().ok().copied(),
                    error: result.as_ref().err().map(|e| done.bound.as_ref().map_or_else(|| e.clone(), |b| b.sql.scrub(e))),
                    export: Some(format!("{} → {}", format.name(), target.display())),
                    ..Default::default()
                };
                this.record_history(&key.0, vec![entry], cx);
                let msg = match &result {
                    Ok(n) => format!("Exported {} to {}", rows_label(*n), target.display()),
                    Err(e) => format!("Export failed: {e}"),
                };
                window.push_notification(msg, cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::reads_next_page;

    #[test]
    fn a_scroll_page_is_not_read_again() {
        assert!(reads_next_page("POST /_search/scroll\n{\"scroll_id\": \"x\"}"));
        assert!(reads_next_page("POST /_sql?format=json\n{\"cursor\": \"x\"}"));
        assert!(!reads_next_page("GET /i/_search?scroll=1m"));
        assert!(!reads_next_page("POST /_sql\n{\"query\": \"SELECT 1\"}"));
    }
}
