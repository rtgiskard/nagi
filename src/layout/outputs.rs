use super::{
    LayoutState, Logical, OutputId, Rectangle, Selection, Size, WindowId, Workspace,
    WorkspaceStack, workspaces::Moved,
};
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum OutputItem {
    Selection(Selection),
    Workspace,
}

impl WorkspaceStack {
    pub(super) fn leading_empty(&self, enabled: bool) -> bool {
        enabled && (!self.above.is_empty() || !self.workspace.empty())
    }

    fn all_workspaces(&self) -> impl Iterator<Item = &Workspace> {
        std::iter::once(&self.workspace)
            .chain(&self.above)
            .chain(&self.below)
    }

    fn contains(&self, id: WindowId) -> bool {
        self.all_workspaces().any(|ws| ws.find(id).is_some())
    }

    fn take_workspace(&mut self) -> Workspace {
        let next = self
            .below
            .pop()
            .or_else(|| self.above.pop())
            .unwrap_or_default();
        let moved = std::mem::replace(&mut self.workspace, next);
        self.workspace.deferred = None;
        moved
    }

    fn enter_moved(&mut self, moved: Workspace, empty_above_first: bool) {
        let park_leading = empty_above_first && !self.leading_empty(true);
        let previous = std::mem::replace(&mut self.workspace, moved);
        if !previous.empty() {
            self.above.push(previous);
        } else if park_leading {
            self.leading_id = previous.id;
        }
    }
}

impl LayoutState {
    pub(crate) fn active_output(&self) -> Option<&OutputId> {
        self.active_output.as_ref()
    }

    pub(super) fn all_workspaces(&self) -> impl Iterator<Item = &Workspace> {
        self.stacks
            .values()
            .chain([&self.default_stack])
            .flat_map(WorkspaceStack::all_workspaces)
    }

    pub(crate) fn output_for_window(&self, window: WindowId) -> Option<&OutputId> {
        self.stacks
            .iter()
            .find_map(|(id, stack)| stack.contains(window).then_some(id))
    }

    pub(crate) fn ensure_output(&mut self, id: OutputId) {
        if self.stacks.is_empty() {
            self.stacks
                .insert(id, std::mem::take(&mut self.default_stack));
        } else {
            self.stacks.entry(id).or_default();
        }
    }

    pub(crate) fn bind_output(&mut self, id: OutputId) {
        self.ensure_output(id.clone());
        self.active_output = Some(id);
    }

    // Only the layout is borrowed here: a background client commit may reflow
    // its stack but must never change the seat, overview, or another stack.
    pub(crate) fn with_output<R>(&mut self, id: &OutputId, edit: impl FnOnce(&mut Self) -> R) -> R {
        if self.active_output() == Some(id) {
            return edit(self);
        }
        let previous = self.active_output.replace(id.clone());
        let result = edit(self);
        self.active_output = previous;
        result
    }

    // Return the background stack, if any, before the edit can remove its window.
    pub(crate) fn with_window<R>(
        &mut self,
        id: WindowId,
        edit: impl FnOnce(&mut Self) -> R,
    ) -> (Option<OutputId>, R) {
        if self.stacks.len() > 1
            && let Some(output) = self.output_for_window(id)
            && Some(output) != self.active_output()
        {
            let output = output.clone();
            let result = self.with_output(&output, edit);
            (Some(output), result)
        } else {
            (None, edit(self))
        }
    }

    pub(crate) fn set_geometry_for(
        &mut self,
        id: &OutputId,
        viewport: Size<f64, Logical>,
        area: Rectangle<f64, Logical>,
        scale: f64,
    ) -> bool {
        self.with_output(id, |layout| {
            layout.set_output_geometry(viewport, area, scale)
        })
    }

    pub(crate) fn remove_output(&mut self, id: &OutputId, fallback: Option<&OutputId>) {
        let Some(removed) = self.stacks.remove(id) else {
            return;
        };
        if self.active_output() == Some(id) {
            self.active_output = fallback.cloned();
        }
        let Some(fallback) = fallback else {
            // Keep the desktop usable by existing clients even while headless.
            self.default_stack = removed;
            return;
        };
        if removed.is_empty() {
            return;
        }
        self.with_output(fallback, |layout| {
            let destination = layout.stack_mut();
            if destination.is_empty() {
                // Retain the survivor's geometry, not the disconnected mode.
                destination.workspace = removed.workspace;
                destination.leading_id = removed.leading_id;
                destination.above = removed.above;
                destination.below = removed.below;
                for ws in destination.above.iter_mut().chain(&mut destination.below) {
                    ws.deferred = Some(Default::default());
                }
                layout.reflow_workspace();
            } else {
                // Both below stacks are bottom first. Stream the remaining
                // rows directly into the survivor, without growing the source.
                let active = (!removed.workspace.empty()).then_some(removed.workspace);
                let moved = removed
                    .below
                    .into_iter()
                    .chain(active)
                    .chain(removed.above.into_iter().rev());
                destination.below.extend(moved.map(|mut ws| {
                    ws.deferred = Some(Default::default());
                    ws
                }));
            }
        });
    }

    // Move before changing the seat. A rejected transfer leaves both stacks
    // intact; the caller can then resize the source and follow the selection.
    pub(crate) fn transfer_output(
        &mut self,
        target: &OutputId,
        transfer: Option<OutputItem>,
    ) -> bool {
        if self.active_output() == Some(target) || !self.stacks.contains_key(target) {
            return false;
        }
        let unit = match transfer {
            None => return true,
            Some(OutputItem::Selection(selection)) => selection,
            Some(OutputItem::Workspace) => {
                if self.workspace().empty() {
                    return false;
                }
                let moved = self.stack_mut().take_workspace();
                self.reflow_workspace();
                let leading = self.empty_above_first;
                self.with_output(target, |layout| {
                    layout.stack_mut().enter_moved(moved, leading);
                    layout.reflow_workspace();
                });
                return true;
            }
        };
        let Some(moved) = self.workspace_mut().extract(unit) else {
            return false;
        };
        self.reflow_workspace();
        self.with_output(target, |layout| match moved {
            Moved::Column(column) => layout.insert_column(column),
            Moved::Floating(mut item) => {
                item.reflow(layout.work_area());
                layout.workspace_mut().raise_float(item);
            }
        });
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{ColumnDisplay, WorkspaceTarget};

    fn pair() -> (LayoutState, OutputId, OutputId) {
        let a = OutputId("DP-1".into());
        let b = OutputId("DP-2".into());
        let mut layout = LayoutState::centered_fixture();
        layout.bind_output(b.clone());
        layout.set_viewport((600., 400.).into());
        layout.bind_output(a.clone());
        layout.set_viewport((1200., 800.).into());
        (layout, a, b)
    }

    #[test]
    fn workspace_transfer_realigns_spacing_without_changing_fixed_requests() {
        let (mut layout, a, b) = pair();
        let size = (1200., 800.).into();
        let bounds = Rectangle::from_size(size);
        layout.set_geometry_for(&b, size, bounds, 1.25);
        let mut options = layout.options.clone();
        options.gaps = 2;
        options.default_column_width = Some(crate::layout::Width::Fixed(401.));
        layout.reload_options(options);
        let id = WindowId::from_raw;
        for n in 1..=2 {
            layout.insert_window(id(n), Default::default());
        }
        for (output, scale, width, gap) in [(b, 1.25, 501., 3.), (a, 1., 401., 2.)] {
            assert!(layout.transfer_output(&output, Some(OutputItem::Workspace)));
            layout.bind_output(output);
            let first = layout.geometry(id(1)).unwrap();
            let second = layout.geometry(id(2)).unwrap();
            assert_eq!((first.size.w * scale).round(), width);
            assert_eq!(((second.loc.x - first.loc.x) * scale).round(), width + gap);
            assert_eq!(layout.target_size(id(1)).unwrap().w, 401);
            assert!(
                layout
                    .sizes(None)
                    .all(|(_, size, _)| size.unwrap().w == 401)
            );
        }
    }

    #[test]
    fn transfers_reflow_both_views_without_aliasing_the_keyboard_stack() {
        let (mut layout, a, b) = pair();
        let id = WindowId::from_raw;
        for n in 1..=3 {
            layout.insert_window(id(n), Default::default());
        }
        layout.consume_or_expel(crate::layout::Step::Prev);
        layout.set_column_display(Some(ColumnDisplay::Tabbed));
        assert!(layout.transfer_output(&b, Some(OutputItem::Selection(Selection::Column))));
        assert_eq!(layout.focused_window(), Some(id(1)));
        assert_eq!(layout.output_for_window(id(2)), Some(&b));
        let mut windows = layout
            .workspaces_for(&b)
            .next()
            .unwrap()
            .windows()
            .collect::<Vec<_>>();
        let selected = windows.pop().unwrap();
        assert_eq!(selected.column_display, Some(ColumnDisplay::Tabbed));
        assert_eq!(selected.target.unwrap().size.h, 352.);
        assert_eq!(windows[0].target, None);
        layout.bind_output(b.clone());
        assert!(layout.transfer_output(&a, Some(OutputItem::Selection(Selection::Window))));
        assert_eq!(layout.focused_window(), Some(id(2)));
        layout.bind_output(a);
        assert_eq!(layout.geometry(id(3)).unwrap().size.h, 752.);
        layout.toggle_floating();
        assert!(!layout.transfer_output(&b, Some(OutputItem::Selection(Selection::Column))));
        assert!(layout.transfer_output(&b, Some(OutputItem::Selection(Selection::Window))));
        layout.bind_output(b);
        assert!(layout.floating_active());
        assert!(layout.geometry(id(3)).unwrap().size.h <= 400.);
    }

    #[test]
    fn moving_and_unplugging_preserve_workspace_id_order_and_hidden_members() {
        let (mut layout, a, b) = pair();
        layout.empty_above_first = true;
        let id = WindowId::from_raw;
        for n in 1..=3 {
            layout.insert_window(id(n), Default::default());
            if n < 3 {
                layout.switch_workspace(WorkspaceTarget::Relative(crate::layout::Step::Next), None);
            }
        }
        let moved = layout.active_workspace_id();
        assert!(layout.transfer_output(&b, Some(OutputItem::Workspace)));
        assert_eq!(layout.focused_window(), Some(id(2)));
        layout.bind_output(b.clone());
        assert_eq!(layout.active_workspace_id(), moved);
        layout.remove_output(&a, Some(&b));
        assert_eq!(layout.active_workspace_id(), moved);
        assert!(layout.workspaces().map(|ws| ws.selected()).eq([
            None,
            Some(id(3)),
            Some(id(1)),
            Some(id(2))
        ]));
        assert!(layout.focus_hidden_window(id(1)));
        assert_eq!(layout.geometry(id(1)).unwrap().size.h, 352.);
    }

    #[test]
    fn unplugging_keeps_source_workspaces_in_display_order() {
        let (mut layout, a, b) = pair();
        let id = WindowId::from_raw;
        // Source is displayed as 1 (above), 2 (active), 3 (below).
        layout.insert_window(id(1), Default::default());
        assert!(
            layout.switch_workspace(WorkspaceTarget::Relative(crate::layout::Step::Next), None)
        );
        layout.insert_window(id(2), Default::default());
        assert!(
            layout.switch_workspace(WorkspaceTarget::Relative(crate::layout::Step::Next), None)
        );
        layout.insert_window(id(3), Default::default());
        assert!(
            layout.switch_workspace(WorkspaceTarget::Relative(crate::layout::Step::Prev), None)
        );
        assert!(
            layout
                .workspaces()
                .map(|ws| ws.selected())
                .eq([1, 2, 3].map(|n| Some(id(n))))
        );

        layout.bind_output(b.clone());
        layout.insert_window(id(4), Default::default());
        layout.bind_output(a.clone());
        layout.remove_output(&a, Some(&b));
        layout.bind_output(b);
        assert!(
            layout
                .workspaces()
                .map(|ws| ws.selected())
                .eq([4, 1, 2, 3].map(|n| Some(id(n))))
        );
    }
}
