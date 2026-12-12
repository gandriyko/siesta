//! The Plan tab: `EXPLAIN` output as a collapsible tree.

use std::{collections::HashSet, sync::Arc};

use db_exec::plan::{Basis, Node, Plan};
use gpui::{prelude::FluentBuilder as _, *};
use gpui_component::{ActiveTheme as _, Sizable as _, button::{Button, ButtonVariants as _}, h_flex, v_flex};

use crate::{Siesta, sidebar::chevron};

fn num(v: f64) -> String {
    if v >= 100.0 || v.fract() == 0.0 { format!("{v:.0}") } else if v >= 10.0 { format!("{v:.1}") } else { format!("{v:.2}") }
}

/// Time of one loop, with `× loops` when the node ran more than once.
fn time_text(n: &Node) -> String {
    let Some(a) = n.actual else { return String::new() };
    let Some((_, total)) = a.time_ms else { return String::new() };
    if a.loops > 1.0 { format!("{} ms × {}", num(total), num(a.loops)) } else { format!("{} ms", num(total)) }
}

impl Siesta {
    // ponytail: a plain scrolled div, not a virtual list; plans have tens of nodes, not thousands.
    pub(crate) fn plan_view(&self, plan: &Arc<Plan>, folded: &HashSet<usize>, cx: &mut Context<Self>) -> AnyElement {
        let t = cx.theme();
        let (muted, border, fs) = (t.muted_foreground, t.border, t.font_size);
        let (danger, warning, primary) = (t.danger, t.warning, t.primary);
        let (mono, mono_size) = (t.mono_font_family.clone(), t.mono_font_size * 0.9);
        let ms = |v: f64| format!("{} ms", num(v));
        let mut head = Vec::new();
        head.extend(plan.planning_ms.map(|v| format!("Planning {}", ms(v))));
        head.extend(plan.execution_ms.map(|v| format!("Execution {}", ms(v))));
        head.extend(match plan.basis {
            Basis::Time => Some("share of time".to_string()),
            Basis::Cost => Some("share of estimated cost".to_string()),
            Basis::None => None,
        });
        let header = h_flex()
            .flex_none()
            .gap_2()
            .items_center()
            .justify_between()
            .px_3()
            .py_1()
            .border_b_1()
            .border_color(border)
            .child(div().text_sm().text_color(muted).child(head.join(" · ")))
            .child(
                h_flex()
                    .gap_1()
                    .child(Button::new("plan-expand").label("Expand all").ghost().xsmall().on_click(cx.listener(|this, _, _, cx| this.fold_plan(false, cx))))
                    .child(Button::new("plan-collapse").label("Collapse all").ghost().xsmall().on_click(cx.listener(|this, _, _, cx| this.fold_plan(true, cx)))),
            );

        // The indent shrinks, evenly for every depth, so the deepest node keeps over half of a narrow panel.
        let max_depth = plan.nodes.iter().map(|n| n.depth).max().unwrap_or(0).max(1) as f32;
        let indent = move |depth: usize| div().flex_none().w(fs * 1.2 * depth as f32).max_w(relative(0.4 * depth as f32 / max_depth));
        let line = fs * 1.4;
        let has_actual = plan.nodes.iter().any(|n| n.actual.is_some());
        let has_share = plan.basis != Basis::None;
        // Column widths in font sizes; rows and headings share them.
        const EST_W: f32 = 4.5;
        const TIME_W: f32 = 7.5;
        const ROWS_W: f32 = 4.5;
        const SHARE_W: f32 = 3.0;
        const BAR_W: f32 = 4.0;
        let (skipped_w, skipped_cols) = if has_actual { (EST_W + TIME_W + ROWS_W, 3.0) } else { (EST_W, 1.0) };
        let skipped_w = fs * skipped_w + px(12.0) * (skipped_cols - 1.0);
        let heading = |text: &'static str, w: f32| div().w(fs * w).flex_none().text_right().child(text);
        let columns = h_flex()
            .flex_none()
            .px_3()
            .py_0p5()
            .gap_2()
            .text_xs()
            .text_color(muted)
            .border_b_1()
            .border_color(border)
            .child(div().flex_1().min_w_0())
            .child(
                h_flex()
                    .flex_none()
                    .gap_3()
                    .child(heading("Est. rows", EST_W))
                    .when(has_actual, |d| d.child(heading("Time", TIME_W)).child(heading("Rows", ROWS_W)))
                    .when(has_share, |d| d.child(heading("Share", SHARE_W)).child(div().w(fs * BAR_W).flex_none())),
            );
        let rows = plan.visible(folded).into_iter().map(|i| {
            let n = &plan.nodes[i];
            let has_children = plan.has_children(i);
            let is_slowest = plan.slowest == Some(i);
            let hot = n.share >= 0.2;
            let share_color = if is_slowest { danger } else if hot { warning } else { muted };
            let op_len = [" on ", " using "].iter().filter_map(|s| n.label.find(s)).min().unwrap_or(n.label.len());
            let label = StyledText::new(n.label.clone()).with_highlights([(0..op_len, FontWeight::SEMIBOLD.into())]);
            let misestimate = n.misestimate().and_then(|_| Some((n.est_rows?, n.actual?.rows)));
            let est = n.est_rows.map(num).unwrap_or_default();
            let rows_text = n.actual.map(|a| num(a.rows)).unwrap_or_default();
            let metric = |text: String, w: f32, color: Hsla| div().w(fs * w).flex_none().text_right().text_color(color).child(text);
            let rows_el = {
                let el = div().id(("plan-rows", i)).w(fs * ROWS_W).flex_none().text_right().child(rows_text);
                match misestimate {
                    Some((e, a)) => el.text_color(warning).tooltip(move |window, cx| gpui_component::tooltip::Tooltip::new(format!("Estimated {} rows, got {}", num(e), num(a))).build(window, cx)).into_any_element(),
                    None => el.into_any_element(),
                }
            };
            let weight = if n.never_executed || plan.basis == Basis::None { None } else { Some(n.share) };
            let bar = div().w(fs * BAR_W).h(fs * 0.4).flex_none().rounded_full().bg(muted.opacity(0.15)).child(div().h_full().w(relative(weight.unwrap_or(0.0).clamp(0.0, 1.0) as f32)).rounded_full().bg(primary));
            let first = div()
                .id(("plan-row", i))
                .w_full()
                .flex()
                .items_start()
                .gap_2()
                .px_3()
                .py_0p5()
                .when(is_slowest, |d| d.bg(danger.opacity(0.10)))
                .when(has_children, |d| d.cursor_pointer().on_click(cx.listener(move |this, _, _, cx| this.toggle_plan_node(i, cx))))
                .child(indent(n.depth))
                // As high as the label's first line, to stay next to it when the columns wrap.
                .child(h_flex().flex_none().w(px(crate::sidebar::CHEVRON)).h(line).when(has_children, |d| d.child(chevron(!folded.contains(&i), muted))))
                .children(n.group.clone().map(|g| h_flex().h(line).flex_none().px_1p5().rounded_sm().bg(muted.opacity(0.15)).text_color(muted).text_xs().child(g)))
                // The columns go under the label when both don't fit on one line.
                .child(
                    div()
                        .flex()
                        .flex_1()
                        .min_w_0()
                        .flex_wrap()
                        .items_center()
                        .justify_end()
                        .gap_x_2()
                        .child(div().flex_grow(1.0).min_w_0().line_height(line).max_w_full().debug_selector(move || format!("plan-label-{i}")).when(n.never_executed, |d| d.text_color(muted)).child(label))
                        .child(
                            h_flex()
                                .flex_none()
                                .line_height(line)
                                .debug_selector(move || format!("plan-metrics-{i}"))
                                .gap_3()
                                .font_family(mono.clone())
                                .text_size(mono_size)
                                .text_color(muted)
                                .child(if n.never_executed {
                                    div().w(skipped_w).flex_none().text_right().child("never executed").into_any_element()
                                } else {
                                    h_flex()
                                        .gap_3()
                                        .child(metric(est, EST_W, muted))
                                        .when(has_actual, |d| d.child(metric(time_text(n), TIME_W, muted)).child(rows_el))
                                        .into_any_element()
                                })
                                .when(has_share, |d| d.child(metric(if weight.is_some() { format!("{:.0}%", n.share * 100.0) } else { String::new() }, SHARE_W, share_color)).child(bar)),
                        )
                );
            let details = n.details.iter().map(|d| {
                // The same indent, chevron and gaps as the label's row.
                h_flex()
                    .w_full()
                    .items_start()
                    .gap_2()
                    .px_3()
                    .font_family(mono.clone())
                    .text_size(mono_size)
                    .text_color(muted)
                    .child(indent(n.depth))
                    .child(div().w(px(crate::sidebar::CHEVRON)).flex_none())
                    .child(div().flex_1().min_w_0().child(d.clone()))
            });
            v_flex().w_full().child(first).children(details)
        });
        let summary = v_flex().px_3().py_1().gap_0p5().font_family(mono.clone()).text_size(mono_size).text_color(muted).children(plan.summary.iter().map(|l| div().child(l.clone())));
        v_flex()
            .flex_1()
            .min_h_0()
            .text_sm()
            .child(header)
            .child(columns)
            .child(v_flex().id("plan").flex_1().min_h_0().overflow_y_scroll().py_1().children(rows).child(summary))
            .into_any_element()
    }

    pub(crate) fn toggle_plan_node(&mut self, i: usize, cx: &mut Context<Self>) {
        if let Some(e) = self.shown_key(cx).and_then(|k| self.store.entries.get_mut(&k))
            && !e.plan_folded.remove(&i)
        {
            e.plan_folded.insert(i);
        }
        cx.notify();
    }

    /// Folds every node that has children (`all`), or unfolds everything.
    pub(crate) fn fold_plan(&mut self, all: bool, cx: &mut Context<Self>) {
        if let Some(e) = self.shown_key(cx).and_then(|k| self.store.entries.get_mut(&k)) {
            e.plan_folded.clear();
            if all && let Some(plan) = e.done.as_ref().and_then(|d| d.plan.clone()) {
                e.plan_folded.extend((0..plan.nodes.len()).filter(|&i| plan.has_children(i)));
            }
        }
        cx.notify();
    }
}
