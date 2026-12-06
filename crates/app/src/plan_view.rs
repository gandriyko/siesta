//! The Plan tab: `EXPLAIN` output as a tree.

use std::{collections::HashSet, sync::Arc};

use db_exec::plan::Plan;
use gpui::*;
use gpui_component::{ActiveTheme as _, v_flex};

use crate::Siesta;

impl Siesta {
    // ponytail: stub, node labels indented by depth; the real tree replaces this body.
    pub(crate) fn plan_view(&self, plan: &Arc<Plan>, folded: &HashSet<usize>, cx: &mut Context<Self>) -> AnyElement {
        let muted = cx.theme().muted_foreground;
        v_flex()
            .id("plan")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_3()
            .text_sm()
            .text_color(muted)
            .children(plan.visible(folded).into_iter().map(|i| {
                let n = &plan.nodes[i];
                div().pl(px(16.0 * n.depth as f32)).child(n.label.clone())
            }))
            .into_any_element()
    }
}
