// 把窗格移到同一工作区的另一个标签页或新标签页（move pane to tab）：右键菜单、
// 边框按钮和拖到标签栏三个入口共用这里的候选列表与请求逻辑。
use super::*;
use crate::protocol::ClientShellPane;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PaneMoveTabChoice {
    pub(super) tab_id: String,
    pub(super) label: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct PaneMoveTargets {
    /// Tabs of the pane's workspace other than its own, in tab bar order.
    pub(super) tabs: Vec<PaneMoveTabChoice>,
    /// Moving the only pane of a tab into a new tab would just recreate it.
    pub(super) new_tab: bool,
}

impl PaneMoveTargets {
    pub(super) fn is_empty(&self) -> bool {
        self.tabs.is_empty() && !self.new_tab
    }
}

pub(super) fn pane_move_targets(snapshot: &ClientShellSnapshot, pane_id: &str) -> PaneMoveTargets {
    let Some(pane) = snapshot.panes.iter().find(|pane| pane.pane_id == pane_id) else {
        return PaneMoveTargets::default();
    };
    let tabs = other_tabs(snapshot, pane)
        .map(|tab| PaneMoveTabChoice {
            tab_id: tab.tab_id.clone(),
            label: super::render::tab_label(tab),
        })
        .collect();
    PaneMoveTargets {
        tabs,
        new_tab: tab_has_other_panes(snapshot, pane),
    }
}

/// Allocation-free `!pane_move_targets(..).is_empty()` for per-pane render paths.
pub(super) fn pane_has_move_target(snapshot: &ClientShellSnapshot, pane: &ClientShellPane) -> bool {
    tab_has_other_panes(snapshot, pane) || other_tabs(snapshot, pane).next().is_some()
}

fn other_tabs<'a>(
    snapshot: &'a ClientShellSnapshot,
    pane: &'a ClientShellPane,
) -> impl Iterator<Item = &'a ClientShellTab> {
    snapshot
        .tabs
        .iter()
        .filter(|tab| tab.workspace_id == pane.workspace_id && tab.tab_id != pane.tab_id)
}

fn tab_has_other_panes(snapshot: &ClientShellSnapshot, pane: &ClientShellPane) -> bool {
    snapshot
        .panes
        .iter()
        .any(|other| other.tab_id == pane.tab_id && other.pane_id != pane.pane_id)
}

impl ClientShellState {
    pub(super) fn pane_move_targets(&self, pane_id: &str) -> PaneMoveTargets {
        self.snapshot
            .as_deref()
            .map(|snapshot| pane_move_targets(snapshot, pane_id))
            .unwrap_or_default()
    }

    pub(super) fn open_pane_move_menu(&mut self, pane_id: String, x: u16, y: u16) {
        let targets = self.pane_move_targets(&pane_id);
        if targets.is_empty() {
            return;
        }
        self.overlay = Some(ClientShellOverlay::ContextMenu(ClientContextMenuOverlay {
            target: ClientContextMenuTarget::PaneMoveTab { pane_id, targets },
            x,
            y,
            highlighted: 0,
        }));
    }

    /// The server leaves zoomed tabs unchanged on `pane.move`, so both ends are
    /// unzoomed first; requests from one client run in order.
    pub(super) fn request_pane_move_to_tab(
        &mut self,
        pane_id: String,
        tab_id: String,
        outcome: &mut ClientShellInput,
    ) {
        use crate::api::schema::{
            Method, PaneMoveDestination, PaneMoveParams, PaneZoomMode, PaneZoomParams,
            SplitDirection,
        };

        let Some(snapshot) = self.snapshot.as_deref() else {
            return;
        };
        let Some(source_tab_id) = snapshot
            .panes
            .iter()
            .find(|pane| pane.pane_id == pane_id)
            .map(|pane| pane.tab_id.clone())
        else {
            return;
        };
        if source_tab_id == tab_id {
            return;
        }
        let tab_is_zoomed = |tab_id: &str| {
            snapshot
                .tabs
                .iter()
                .any(|tab| tab.tab_id == tab_id && tab.zoomed)
        };
        let mut unzoom_targets = Vec::new();
        if tab_is_zoomed(&source_tab_id) {
            unzoom_targets.push(pane_id.clone());
        }
        if tab_is_zoomed(&tab_id) {
            unzoom_targets.extend(
                snapshot
                    .panes
                    .iter()
                    .find(|pane| pane.tab_id == tab_id && pane.floating.is_none())
                    .map(|pane| pane.pane_id.clone()),
            );
        }
        tracing::info!(
            pane = %pane_id,
            from_tab = %source_tab_id,
            to_tab = %tab_id,
            unzoom = unzoom_targets.len(),
            "requesting pane move to tab"
        );
        for target in unzoom_targets {
            self.push_endpoint_method(
                Method::PaneZoom(PaneZoomParams {
                    pane_id: Some(target),
                    mode: PaneZoomMode::Off,
                }),
                outcome,
            );
        }
        self.push_endpoint_method(
            Method::PaneMove(PaneMoveParams {
                pane_id,
                destination: PaneMoveDestination::Tab {
                    tab_id,
                    target_pane_id: None,
                    split: SplitDirection::Right,
                    ratio: None,
                },
                focus: true,
            }),
            outcome,
        );
    }

    /// The server leaves a zoomed source tab unchanged on `pane.move`, so it is
    /// unzoomed first.
    pub(super) fn request_pane_move_to_new_tab(
        &mut self,
        pane_id: String,
        outcome: &mut ClientShellInput,
    ) {
        use crate::api::schema::{
            Method, PaneMoveDestination, PaneMoveParams, PaneZoomMode, PaneZoomParams,
        };

        let Some(snapshot) = self.snapshot.as_deref() else {
            return;
        };
        let Some(pane) = snapshot.panes.iter().find(|pane| pane.pane_id == pane_id) else {
            return;
        };
        let workspace_id = pane.workspace_id.clone();
        let source_zoomed = snapshot
            .tabs
            .iter()
            .any(|tab| tab.tab_id == pane.tab_id && tab.zoomed);
        tracing::info!(
            pane = %pane_id,
            from_tab = %pane.tab_id,
            workspace = %workspace_id,
            unzoom = source_zoomed,
            "requesting pane move to new tab"
        );
        if source_zoomed {
            self.push_endpoint_method(
                Method::PaneZoom(PaneZoomParams {
                    pane_id: Some(pane_id.clone()),
                    mode: PaneZoomMode::Off,
                }),
                outcome,
            );
        }
        self.push_endpoint_method(
            Method::PaneMove(PaneMoveParams {
                pane_id,
                destination: PaneMoveDestination::NewTab {
                    workspace_id: Some(workspace_id),
                    label: None,
                },
                focus: true,
            }),
            outcome,
        );
    }

    /// Tab of the tab bar under `point` that `pane_id` can be dropped into.
    pub(super) fn pane_drop_tab_at(&self, pane_id: &str, point: (u16, u16)) -> Option<String> {
        let tab_id = self
            .hits
            .tabs
            .iter()
            .find(|(rect, _)| contains(*rect, point))
            .map(|(_, tab_id)| tab_id)?;
        self.pane_move_targets(pane_id)
            .tabs
            .into_iter()
            .find(|choice| &choice.tab_id == tab_id)
            .map(|choice| choice.tab_id)
    }
}
