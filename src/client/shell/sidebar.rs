use super::*;
use ratatui::{
    text::Line,
    widgets::{Paragraph, Widget},
};

fn workspace_selection_background(palette: &Palette) -> ratatui::style::Color {
    if palette.selection_bg == ratatui::style::Color::Reset {
        palette.active_row_bg
    } else {
        palette.selection_bg
    }
}

pub(in crate::client::shell) fn workspace_active_background(
    palette: &Palette,
    navigating: bool,
) -> ratatui::style::Color {
    // The fallback cursor shares the active-row color; only fill the cursor while navigating.
    if navigating && palette.selection_bg == ratatui::style::Color::Reset {
        palette.sidebar_bg
    } else {
        palette.active_row_bg
    }
}

pub(in crate::client::shell) fn collapsed_sidebar_sections(
    area: Rect,
) -> (Rect, Option<u16>, Rect) {
    let content = Rect::new(area.x, area.y, area.width.saturating_sub(1), area.height);
    if content.is_empty() {
        return (Rect::default(), None, Rect::default());
    }
    if content.height < 7 {
        return (content, None, Rect::default());
    }
    let workspace_height = content.height.div_ceil(2);
    let divider_y = content.y + workspace_height;
    let detail_height = content.height.saturating_sub(workspace_height + 1);
    (
        Rect::new(content.x, content.y, content.width, workspace_height),
        Some(divider_y),
        Rect::new(content.x, divider_y + 1, content.width, detail_height),
    )
}

pub(crate) fn render_collapsed_sidebar(
    buffer: &mut Buffer,
    area: Rect,
    snapshot: &ClientShellSnapshot,
    config: &ClientShellConfig,
    selected_workspace_id: Option<&str>,
    hits: &mut ShellHitMap,
) {
    let palette = &config.palette;
    let selection_background = workspace_selection_background(palette);
    let active_background = workspace_active_background(palette, selected_workspace_id.is_some());
    render_sidebar_background(buffer, area, palette);
    let (workspace_area, divider_y, detail_area) = collapsed_sidebar_sections(area);
    for (index, workspace) in snapshot
        .workspaces
        .iter()
        .take(workspace_area.height as usize)
        .enumerate()
    {
        let rect = Rect::new(
            workspace_area.x,
            workspace_area.y + index as u16,
            workspace_area.width,
            1,
        );
        let selected = selected_workspace_id == Some(workspace.workspace_id.as_str());
        if selected {
            buffer.set_style(rect, Style::default().bg(selection_background));
        } else if workspace.focused {
            buffer.set_style(rect, Style::default().bg(active_background));
        }
        let number_style = if selected {
            Style::default()
                .fg(palette.overlay1)
                .bg(selection_background)
        } else if workspace.focused {
            Style::default().fg(palette.text).bg(active_background)
        } else {
            Style::default().fg(palette.overlay0)
        };
        put_text(
            buffer,
            rect.x,
            rect.y,
            rect.width.min(2),
            &format!("{:<2}", index + 1),
            number_style,
        );
        let status = workspace.agent_status;
        put_text(
            buffer,
            rect.x.saturating_add(2),
            rect.y,
            rect.width.saturating_sub(2),
            status_icon(status, config.status_indicators),
            Style::default().fg(status_color(status, palette)),
        );
        hits.workspaces.push(WorkspaceHit {
            rect,
            endpoint_id: ClientEndpointId::Local,
            workspace_id: workspace.workspace_id.clone(),
            indented: false,
            group_toggle: None,
        });
    }

    if let Some(divider_y) = divider_y {
        put_text(
            buffer,
            workspace_area.x,
            divider_y,
            workspace_area.width,
            &"─".repeat(workspace_area.width as usize),
            Style::default().fg(palette.surface_dim),
        );
    }

    let detail_content = Rect::new(
        detail_area.x,
        detail_area.y,
        detail_area.width,
        detail_area.height.saturating_sub(1),
    );
    for (index, pane_id) in super::ordered_agent_pane_ids(snapshot, config.agent_panel_sort)
        .into_iter()
        .take(detail_content.height as usize)
        .enumerate()
    {
        let Some(agent) = snapshot
            .agents
            .iter()
            .find(|agent| agent.pane_id == pane_id)
        else {
            continue;
        };
        let rect = Rect::new(
            detail_content.x,
            detail_content.y + index as u16,
            detail_content.width,
            1,
        );
        if agent.focused {
            buffer.set_style(rect, Style::default().bg(palette.active_row_bg));
        }
        put_text(
            buffer,
            rect.x,
            rect.y,
            rect.width.min(2),
            &format!("{:<2}", index + 1),
            Style::default().fg(if agent.focused {
                palette.text
            } else {
                palette.overlay0
            }),
        );
        put_text(
            buffer,
            rect.x.saturating_add(2),
            rect.y,
            rect.width.saturating_sub(2),
            super::super::agent_animation::indicator_icon(
                agent.agent_status,
                config.status_indicators,
            ),
            Style::default().fg(status_color(agent.agent_status, palette)),
        );
        hits.agents.push((rect, pane_id));
        if rect.width > 2 {
            hits.agent_indicators
                .push(super::super::agent_animation::AgentIndicator {
                    rect: Rect::new(rect.x + 2, rect.y, 1, 1),
                    status: agent.agent_status,
                    spinner: true,
                });
        }
    }
    hits.sidebar_toggle = if area.is_empty() || workspace_area.width == 0 {
        Rect::default()
    } else {
        Rect::new(
            workspace_area.x + workspace_area.width / 2,
            area.bottom().saturating_sub(1),
            1,
            1,
        )
    };
    put_text(
        buffer,
        hits.sidebar_toggle.x,
        hits.sidebar_toggle.y,
        hits.sidebar_toggle.width,
        "»",
        if super::super::global_menu::global_menu_attention(snapshot) {
            Style::default()
                .fg(palette.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.overlay0)
        },
    );
}

pub(crate) fn render_sidebar(
    buffer: &mut Buffer,
    area: Rect,
    snapshot: &ClientShellSnapshot,
    config: &ClientShellConfig,
    state: &mut ShellRenderState<'_>,
    hits: &mut ShellHitMap,
) {
    let palette = &config.palette;
    render_sidebar_background(buffer, area, palette);
    hits.sidebar_divider = if area.is_empty() {
        Rect::default()
    } else {
        Rect::new(area.right().saturating_sub(1), area.y, 1, area.height)
    };
    let (workspace_area, detail_area) =
        crate::ui::expanded_sidebar_sections(area, state.sidebar_section_split);
    hits.sidebar_section_divider =
        crate::ui::sidebar_section_divider_rect(area, state.sidebar_section_split);
    let core_machines = state
        .core_state
        .map(|cs| cs.machines.as_slice())
        .unwrap_or(&[]);
    let core_bg_terminals = state
        .core_state
        .map(|cs| cs.background_terminals.as_slice())
        .unwrap_or(&[]);
    let machines_section_height = if core_machines.is_empty() {
        0
    } else {
        let raw =
            (core_machines.len().min(4) as u16 + 1).min(workspace_area.height.saturating_sub(3));
        if raw < 2 {
            0
        } else {
            raw
        }
    };
    // 顶部至少留 3 行 Agents 头部，底部留 1 行给侧边栏折叠按钮 «。
    let bg_max_height = detail_area.height.saturating_sub(4);
    let bg_section_height = if core_bg_terminals.is_empty() || bg_max_height < 2 {
        0
    } else {
        let desired_rows = state
            .core_background_rows
            .unwrap_or_else(|| core_bg_terminals.len().min(5) as u16);
        desired_rows.saturating_add(2).clamp(2, bg_max_height)
    };
    let bg_drag_bounds = if bg_section_height > 0 {
        Rect::new(
            detail_area.x,
            detail_area.y.saturating_add(3),
            detail_area.width,
            bg_max_height,
        )
    } else {
        Rect::default()
    };
    hits.core_background_drag_bounds = bg_drag_bounds;
    let workspace_footer_reserved = 1 + machines_section_height;
    let bg_footer_reserved = if bg_section_height > 0 {
        bg_section_height + 1
    } else {
        0
    };
    let agent_detail_area = Rect::new(
        detail_area.x,
        detail_area.y,
        detail_area.width,
        detail_area.height.saturating_sub(bg_footer_reserved),
    );
    let bg_section_area = Rect::new(
        detail_area.x,
        agent_detail_area.bottom(),
        detail_area.width,
        bg_section_height,
    );
    put_text(
        buffer,
        workspace_area.x,
        workspace_area.y,
        workspace_area.width,
        " Spaces",
        Style::default()
            .fg(palette.overlay0)
            .add_modifier(Modifier::BOLD),
    );

    let entries = workspace_entries(snapshot, state.collapsed_groups);
    let body = Rect::new(
        workspace_area.x,
        workspace_area.y.saturating_add(WORKSPACE_HEADER_ROWS),
        workspace_area.width,
        workspace_area
            .height
            .saturating_sub(WORKSPACE_HEADER_ROWS + workspace_footer_reserved),
    );
    hits.workspace_body = body;
    let row_heights = entries
        .iter()
        .map(|entry| {
            snapshot
                .workspaces
                .get(entry.index)
                .map(|workspace| {
                    workspace_row_height(
                        workspace,
                        displayed_workspace_status(snapshot, workspace, state.collapsed_groups),
                        entry.indented,
                        &config.spaces,
                    )
                })
                .unwrap_or(1)
        })
        .collect::<Vec<_>>();
    let gaps = entries
        .iter()
        .enumerate()
        .map(|(index, _)| {
            entries
                .get(index + 1)
                .map_or(0, |next| u16::from(!next.indented) * config.spaces.row_gap)
        })
        .collect::<Vec<_>>();
    let mut metrics = super::scroll::list_scroll_metrics(
        &row_heights,
        &gaps,
        body.height,
        *state.workspace_scroll,
    );
    if !body.is_empty() && std::mem::take(state.reveal_focused_workspace) {
        if let Some(target) = entries
            .iter()
            .position(|entry| snapshot.workspaces[entry.index].focused)
        {
            *state.workspace_scroll = super::scroll::list_scroll_start_to_reveal(
                &row_heights,
                &gaps,
                body.height,
                *state.workspace_scroll,
                target,
            );
            metrics = super::scroll::list_scroll_metrics(
                &row_heights,
                &gaps,
                body.height,
                *state.workspace_scroll,
            );
        }
    }
    hits.workspace_max_scroll = metrics.max_offset_from_bottom;
    hits.workspace_scroll_metrics = Some(metrics);
    *state.workspace_scroll = metrics
        .max_offset_from_bottom
        .saturating_sub(metrics.offset_from_bottom);
    let show_scrollbar = metrics.max_offset_from_bottom > 0 && body.width > 1;
    let content_width = body.width.saturating_sub(u16::from(show_scrollbar));
    let mut y = body.y;
    for (entry_position, entry) in entries.iter().enumerate().skip(*state.workspace_scroll) {
        let Some(workspace) = snapshot.workspaces.get(entry.index) else {
            continue;
        };
        let status = displayed_workspace_status(snapshot, workspace, state.collapsed_groups);
        let row_height = workspace_row_height(workspace, status, entry.indented, &config.spaces)
            .min(body.height);
        if y.saturating_add(row_height) > body.bottom() {
            break;
        }
        let rect = Rect::new(body.x, y, content_width, row_height);
        let selected = state.selected_workspace_id.is_some_and(|target| {
            target.matches(state.active_endpoint_id, &workspace.workspace_id)
        });
        let dragged = state.dragged_workspace_id == Some(workspace.workspace_id.as_str());
        match config.spaces.card_style {
            SidebarCardStyle::Plain => {
                let rows = workspace_rows(workspace, status, entry.indented, &config.spaces);
                if selected {
                    buffer.set_style(rect, Style::default().bg(palette.selection_bg));
                } else if dragged {
                    buffer.set_style(rect, Style::default().bg(palette.surface1));
                } else if workspace.focused {
                    buffer.set_style(rect, Style::default().bg(palette.active_row_bg));
                }
                render_workspace_rows(
                    buffer,
                    rect,
                    status,
                    config.status_indicators,
                    entry,
                    rows,
                    workspace.focused,
                    selected,
                    state.selected_workspace_id.is_some(),
                    dragged,
                    palette,
                );
            }
            card_style => {
                render_workspace_card(
                    buffer,
                    rect,
                    status,
                    config.status_indicators,
                    workspace,
                    entry.indented,
                    workspace.focused,
                    selected,
                    dragged,
                    palette,
                    card_style,
                );
            }
        }
        let group_toggle = render_parent_group_toggle(
            buffer,
            rect,
            snapshot,
            entry.index,
            state.collapsed_groups,
            palette,
        );
        hits.workspaces.push(WorkspaceHit {
            rect,
            endpoint_id: ClientEndpointId::Local,
            workspace_id: workspace.workspace_id.clone(),
            indented: entry.indented,
            group_toggle,
        });
        let gap = entries
            .get(entry_position + 1)
            .map_or(0, |next| u16::from(!next.indented) * config.spaces.row_gap);
        y = y.saturating_add(row_height + gap);
    }

    if show_scrollbar {
        let track = Rect::new(body.right().saturating_sub(1), body.y, 1, body.height);
        hits.workspace_scrollbar = track;
        super::scroll::render_list_scrollbar(buffer, track, metrics, palette);
    }

    if let Some(row) = state.workspace_drop_indicator_row.filter(|row| {
        *row >= workspace_area.y.saturating_add(1)
            && *row
                < workspace_area
                    .bottom()
                    .saturating_sub(workspace_footer_reserved)
    }) {
        put_text(
            buffer,
            body.x,
            row,
            body.width,
            &"─".repeat(body.width as usize),
            Style::default().fg(palette.accent),
        );
    }

    if machines_section_height > 0 {
        let machines_area = Rect::new(
            workspace_area.x,
            workspace_area
                .bottom()
                .saturating_sub(1 + machines_section_height),
            workspace_area.width,
            machines_section_height,
        );
        render_core_machines_section(buffer, machines_area, core_machines, palette, hits);
    }

    let footer_y = workspace_area.bottom().saturating_sub(1);
    if config.mouse_capture {
        hits.new_workspace = Rect::new(
            workspace_area.x,
            footer_y,
            2.min(workspace_area.width),
            u16::from(workspace_area.height > 0),
        );
        put_text(
            buffer,
            workspace_area.x,
            footer_y,
            workspace_area.width,
            " +",
            Style::default().fg(palette.overlay0),
        );
        let attention = super::super::global_menu::global_menu_attention(snapshot);
        let launcher_width = if attention { 4 } else { 2 }.min(workspace_area.width);
        hits.global_launcher = Rect::new(
            workspace_area.right().saturating_sub(launcher_width),
            footer_y,
            launcher_width,
            1,
        );
        if attention {
            let start_x = workspace_area.right().saturating_sub(4);
            put_text(
                buffer,
                start_x,
                footer_y,
                2,
                "● ",
                Style::default()
                    .fg(palette.accent)
                    .add_modifier(Modifier::BOLD),
            );
            put_text(
                buffer,
                start_x.saturating_add(2),
                footer_y,
                2,
                "☰",
                Style::default().fg(palette.overlay0),
            );
        } else {
            put_right_text(
                buffer,
                workspace_area,
                footer_y,
                "☰",
                Style::default().fg(palette.overlay0),
            );
        }
    }

    super::render_agent_panel(
        buffer,
        agent_detail_area,
        snapshot,
        config,
        state.agent_scroll,
        hits,
    );
    if bg_section_height > 0 {
        render_core_background_terminals_section(
            buffer,
            bg_section_area,
            core_bg_terminals,
            config,
            state.core_background_scroll,
            hits,
        );
    } else {
        *state.core_background_scroll = 0;
        hits.core_background_divider = Rect::default();
        hits.core_background_body = Rect::default();
        hits.core_background_scrollbar = Rect::default();
        hits.core_background_scroll_metrics = None;
        hits.core_background_max_scroll = 0;
    }

    hits.sidebar_toggle = Rect::new(
        area.right().saturating_sub(2),
        area.bottom().saturating_sub(1),
        u16::from(area.width > 1),
        u16::from(area.height > 0),
    );
    put_text(
        buffer,
        hits.sidebar_toggle.x,
        hits.sidebar_toggle.y,
        hits.sidebar_toggle.width,
        "«",
        Style::default().fg(palette.overlay0),
    );
}

fn render_core_machines_section(
    buffer: &mut Buffer,
    area: Rect,
    machines: &[crate::protocol::endpoint::EndpointCoreMachine],
    palette: &Palette,
    hits: &mut ShellHitMap,
) {
    if area.height < 2 || area.width == 0 {
        return;
    }
    put_text(
        buffer,
        area.x,
        area.y,
        area.width,
        " Machines",
        Style::default()
            .fg(palette.overlay0)
            .add_modifier(Modifier::BOLD),
    );
    let max_rows = usize::from(area.height.saturating_sub(1));
    for (idx, machine) in machines.iter().take(max_rows).enumerate() {
        let rect = Rect::new(area.x, area.y + 1 + idx as u16, area.width, 1);
        let connected = machine.is_connected();
        let (dot, dot_color, action_glyph) = match machine.state.as_str() {
            "connected" => ("●", palette.green, "+"),
            "connecting" => ("○", palette.yellow, "↻"),
            _ => ("!", palette.red, "↻"),
        };
        put_text(
            buffer,
            rect.x + 1,
            rect.y,
            1,
            dot,
            Style::default().fg(dot_color),
        );
        let name_width = rect.width.saturating_sub(5);
        put_text(
            buffer,
            rect.x + 3,
            rect.y,
            name_width,
            &machine.name,
            Style::default().fg(if connected {
                palette.text
            } else {
                palette.overlay0
            }),
        );
        put_right_text(
            buffer,
            rect,
            rect.y,
            action_glyph,
            Style::default().fg(palette.overlay0),
        );
        hits.core_machines
            .push((rect, machine.name.clone(), connected));
    }
}

fn render_core_background_terminals_section(
    buffer: &mut Buffer,
    area: Rect,
    terminals: &[crate::protocol::endpoint::EndpointCoreBackgroundTerminal],
    config: &ClientShellConfig,
    scroll: &mut usize,
    hits: &mut ShellHitMap,
) {
    if area.height < 2 || area.width == 0 {
        *scroll = 0;
        hits.core_background_divider = Rect::default();
        hits.core_background_body = Rect::default();
        hits.core_background_scrollbar = Rect::default();
        hits.core_background_scroll_metrics = None;
        hits.core_background_max_scroll = 0;
        return;
    }
    let palette = &config.palette;
    let divider = Rect::new(area.x, area.y, area.width, 1);
    hits.core_background_divider = divider;
    put_text(
        buffer,
        divider.x,
        divider.y,
        divider.width,
        &"─".repeat(divider.width as usize),
        Style::default().fg(palette.surface_dim),
    );
    put_text(
        buffer,
        area.x,
        area.y.saturating_add(1),
        area.width,
        &format!(" Background ({})", terminals.len()),
        Style::default()
            .fg(palette.overlay0)
            .add_modifier(Modifier::BOLD),
    );
    let body = Rect::new(
        area.x,
        area.y.saturating_add(2),
        area.width,
        area.height.saturating_sub(2),
    );
    let viewport_rows = usize::from(body.height);
    let max_scroll = terminals.len().saturating_sub(viewport_rows);
    *scroll = (*scroll).min(max_scroll);
    let metrics = crate::pane::ScrollMetrics {
        offset_from_bottom: max_scroll.saturating_sub(*scroll),
        max_offset_from_bottom: max_scroll,
        viewport_rows,
    };
    hits.core_background_body = area;
    hits.core_background_max_scroll = max_scroll;
    hits.core_background_scroll_metrics = Some(metrics);
    let show_scrollbar = max_scroll > 0 && body.width > 1;
    let content_width = body.width.saturating_sub(u16::from(show_scrollbar));
    for (idx, term) in terminals
        .iter()
        .skip(*scroll)
        .take(viewport_rows)
        .enumerate()
    {
        let rect = Rect::new(body.x, body.y + idx as u16, content_width, 1);
        if term.peeking {
            buffer.set_style(rect, Style::default().bg(palette.active_row_bg));
        }
        put_text(
            buffer,
            rect.x + 1,
            rect.y,
            1,
            status_icon(term.status, config.status_indicators),
            Style::default().fg(status_color(term.status, palette)),
        );
        let display = match &term.machine {
            Some(machine) => format!(
                "{} {machine}/{}",
                crate::terminal::REMOTE_TERMINAL_BADGE,
                term.label
            ),
            None => term.label.clone(),
        };
        let label_width = rect.width.saturating_sub(8);
        put_text(
            buffer,
            rect.x + 3,
            rect.y,
            label_width,
            &display,
            Style::default().fg(if term.peeking {
                palette.text
            } else {
                palette.subtext0
            }),
        );
        let (action_label, action_color) = if term.peeking {
            ("hide", palette.accent)
        } else {
            ("peek", palette.overlay0)
        };
        put_right_text(
            buffer,
            rect,
            rect.y,
            action_label,
            Style::default().fg(action_color),
        );
        hits.core_background_terminals
            .push((rect, term.address.clone()));
    }
    if show_scrollbar {
        let track = Rect::new(body.right().saturating_sub(1), body.y, 1, body.height);
        hits.core_background_scrollbar = track;
        super::scroll::render_list_scrollbar(buffer, track, metrics, palette);
    } else {
        hits.core_background_scrollbar = Rect::default();
    }
}

pub(crate) fn workspace_entries(
    snapshot: &ClientShellSnapshot,
    collapsed_groups: &HashSet<String>,
) -> Vec<WorkspaceEntry> {
    let mut members = HashMap::<&str, Vec<usize>>::new();
    for (index, workspace) in snapshot.workspaces.iter().enumerate() {
        if let Some(worktree) = &workspace.worktree {
            members.entry(&worktree.key).or_default().push(index);
        }
    }
    let grouped = members
        .iter()
        .filter(|(_, indices)| {
            indices.iter().any(|index| {
                snapshot.workspaces[*index]
                    .worktree
                    .as_ref()
                    .is_some_and(|worktree| worktree.is_linked_worktree)
            }) && indices.iter().any(|index| {
                snapshot.workspaces[*index]
                    .worktree
                    .as_ref()
                    .is_some_and(|worktree| !worktree.is_linked_worktree)
            })
        })
        .map(|(key, _)| *key)
        .collect::<HashSet<_>>();
    let mut emitted = HashSet::<&str>::new();
    let mut entries = Vec::new();
    for (index, workspace) in snapshot.workspaces.iter().enumerate() {
        let Some(worktree) = workspace
            .worktree
            .as_ref()
            .filter(|worktree| grouped.contains(worktree.key.as_str()))
        else {
            entries.push(WorkspaceEntry {
                index,
                indented: false,
                last_child: false,
            });
            continue;
        };
        if !emitted.insert(&worktree.key) {
            continue;
        }
        let Some(group_members) = members.get(worktree.key.as_str()) else {
            continue;
        };
        for parent in group_members.iter().copied().filter(|member| {
            snapshot.workspaces[*member]
                .worktree
                .as_ref()
                .is_some_and(|worktree| !worktree.is_linked_worktree)
        }) {
            entries.push(WorkspaceEntry {
                index: parent,
                indented: false,
                last_child: false,
            });
        }
        if collapsed_groups.contains(&worktree.key) {
            if let Some(active) = group_members.iter().copied().find(|member| {
                let workspace = &snapshot.workspaces[*member];
                workspace.focused
                    && workspace
                        .worktree
                        .as_ref()
                        .is_some_and(|worktree| worktree.is_linked_worktree)
            }) {
                entries.push(WorkspaceEntry {
                    index: active,
                    indented: true,
                    last_child: true,
                });
            }
            continue;
        }
        let children = group_members
            .iter()
            .copied()
            .filter(|member| {
                snapshot.workspaces[*member]
                    .worktree
                    .as_ref()
                    .is_some_and(|worktree| worktree.is_linked_worktree)
            })
            .collect::<Vec<_>>();
        for (child_index, child) in children.iter().enumerate() {
            entries.push(WorkspaceEntry {
                index: *child,
                indented: true,
                last_child: child_index + 1 == children.len(),
            });
        }
    }
    entries
}

fn parent_group_key(snapshot: &ClientShellSnapshot, index: usize) -> Option<String> {
    let workspace = snapshot.workspaces.get(index)?;
    let worktree = workspace.worktree.as_ref()?;
    if worktree.is_linked_worktree {
        return None;
    }
    snapshot
        .workspaces
        .iter()
        .any(|candidate| {
            candidate.worktree.as_ref().is_some_and(|candidate| {
                candidate.key == worktree.key && candidate.is_linked_worktree
            })
        })
        .then(|| worktree.key.clone())
}

pub(in crate::client::shell) fn workspace_close_is_group(
    snapshot: &ClientShellSnapshot,
    workspace: &ClientShellWorkspace,
) -> bool {
    let Some(worktree) = workspace
        .worktree
        .as_ref()
        .filter(|worktree| !worktree.is_linked_worktree)
    else {
        return false;
    };
    let mut has_child = false;
    for member in &snapshot.workspaces {
        if member.workspace_id == workspace.workspace_id {
            continue;
        }
        if let Some(candidate) = member
            .worktree
            .as_ref()
            .filter(|candidate| candidate.key == worktree.key)
        {
            if !candidate.is_linked_worktree {
                return false;
            }
            has_child = true;
        }
    }
    has_child
}

pub(in crate::client::shell) fn render_parent_group_toggle(
    buffer: &mut Buffer,
    workspace_rect: Rect,
    snapshot: &ClientShellSnapshot,
    workspace_index: usize,
    collapsed_groups: &HashSet<String>,
    palette: &Palette,
) -> Option<(Rect, String)> {
    let key = parent_group_key(snapshot, workspace_index)?;
    let toggle = Rect::new(
        workspace_rect.right().saturating_sub(1),
        workspace_rect.y,
        1,
        1,
    );
    put_text(
        buffer,
        toggle.x,
        toggle.y,
        toggle.width,
        if collapsed_groups.contains(&key) {
            "▸"
        } else {
            "▾"
        },
        Style::default().fg(palette.accent),
    );
    Some((toggle, key))
}

pub(in crate::client::shell) fn displayed_workspace_status(
    snapshot: &ClientShellSnapshot,
    workspace: &ClientShellWorkspace,
    collapsed_groups: &HashSet<String>,
) -> crate::api::schema::AgentStatus {
    let Some(worktree) = workspace
        .worktree
        .as_ref()
        .filter(|worktree| !worktree.is_linked_worktree)
    else {
        return workspace.agent_status;
    };
    if !collapsed_groups.contains(&worktree.key) {
        return workspace.agent_status;
    }
    snapshot
        .workspaces
        .iter()
        .filter(|candidate| {
            candidate.worktree.as_ref().is_some_and(|member| {
                member.key == worktree.key
                    && (member.is_linked_worktree
                        || candidate.workspace_id == workspace.workspace_id)
            })
        })
        .map(|candidate| candidate.agent_status)
        .max_by_key(|status| status_priority(*status))
        .unwrap_or(workspace.agent_status)
}

fn workspace_display_label(workspace: &ClientShellWorkspace, indented: bool) -> &str {
    if indented && !workspace.custom_label {
        workspace
            .branch
            .as_deref()
            .and_then(|branch| branch.strip_prefix("worktree/").or(Some(branch)))
            .unwrap_or(&workspace.label)
    } else {
        &workspace.label
    }
}

fn card_branch(workspace: &ClientShellWorkspace, indented: bool) -> Option<&str> {
    if indented {
        None
    } else {
        workspace.branch.as_deref()
    }
}

fn workspace_row_height(
    workspace: &ClientShellWorkspace,
    status: crate::api::schema::AgentStatus,
    indented: bool,
    config: &SpacesSidebarConfig,
) -> u16 {
    match config.card_style {
        SidebarCardStyle::Plain => workspace_rows(workspace, status, indented, config)
            .len()
            .max(1)
            .min(u16::MAX as usize) as u16,
        SidebarCardStyle::Compact => 3,
        SidebarCardStyle::Full => 3 + u16::from(card_branch(workspace, indented).is_some()),
    }
}

pub(in crate::client::shell) fn render_workspace_card(
    buffer: &mut Buffer,
    area: Rect,
    status: crate::api::schema::AgentStatus,
    indicators: crate::config::StatusIndicatorStyle,
    workspace: &ClientShellWorkspace,
    indented: bool,
    focused: bool,
    selected: bool,
    dragged: bool,
    palette: &Palette,
    style: SidebarCardStyle,
) {
    if !super::super::sidebar_card::card_fits(area) {
        return;
    }
    let border = if selected || focused || dragged {
        palette.accent
    } else {
        palette.overlay0
    };
    super::super::sidebar_card::draw_card_border(buffer, area, border);

    let inner_left = area.x + 2;
    let inner_right = area.right().saturating_sub(2);
    let highlighted = focused || dragged;
    let name_style = Style::default()
        .fg(if highlighted {
            palette.text
        } else {
            palette.subtext0
        })
        .add_modifier(if highlighted {
            Modifier::BOLD
        } else {
            Modifier::empty()
        });
    let secondary_style = Style::default().fg(if focused {
        palette.mauve
    } else {
        palette.overlay0
    });
    let branch = card_branch(workspace, indented);

    let y = area.y + 1;
    let mut x = put_segment(
        buffer,
        inner_left,
        y,
        inner_right,
        status_icon(status, indicators),
        Style::default().fg(status_color(status, palette)),
    );
    x = put_segment(buffer, x, y, inner_right, " ", name_style);
    put_segment(
        buffer,
        x,
        y,
        inner_right,
        workspace_display_label(workspace, indented),
        name_style,
    );
    if style == SidebarCardStyle::Compact {
        if let Some(branch) = branch {
            super::super::sidebar_card::draw_card_border_title(buffer, area, branch, border);
        }
    }
    if style == SidebarCardStyle::Full {
        if let Some(branch) = branch {
            put_segment(
                buffer,
                inner_left,
                area.y + 2,
                inner_right,
                branch,
                secondary_style,
            );
        }
    }
}

pub(in crate::client::shell) fn workspace_rows(
    workspace: &ClientShellWorkspace,
    status: crate::api::schema::AgentStatus,
    indented: bool,
    config: &SpacesSidebarConfig,
) -> Vec<Vec<crate::ui::ResolvedToken>> {
    let label = workspace_display_label(workspace, indented);
    let token_values = workspace.tokens.iter().cloned().collect::<HashMap<_, _>>();
    crate::ui::sidebar_space_rows(
        config,
        crate::ui::SpaceTokenContext {
            workspace: label,
            branch: workspace.branch.as_deref(),
            state_text: status_text(status),
            ahead_behind: workspace.git_ahead_behind,
            tokens: &token_values,
            suppress_git_details: indented,
        },
    )
}

pub(in crate::client::shell) fn render_workspace_rows(
    buffer: &mut Buffer,
    area: Rect,
    status: crate::api::schema::AgentStatus,
    indicators: crate::config::StatusIndicatorStyle,
    entry: &WorkspaceEntry,
    rows: Vec<Vec<crate::ui::ResolvedToken>>,
    focused: bool,
    selected: bool,
    navigating: bool,
    dragged: bool,
    palette: &Palette,
) {
    for (row_index, row) in rows.iter().enumerate() {
        let y = area.y + row_index as u16;
        if y >= area.bottom() {
            break;
        }
        let mut x = area.x;
        if entry.indented {
            let prefix = if row_index == 0 {
                if entry.last_child {
                    "   └─ "
                } else {
                    "   ├─ "
                }
            } else if entry.last_child {
                "        "
            } else {
                "   │    "
            };
            x = put_segment(
                buffer,
                x,
                y,
                area.right(),
                prefix,
                Style::default().fg(palette.overlay0),
            );
        } else if row_index == 0 {
            x = x.saturating_add(1);
        } else {
            x = x.saturating_add(3);
        }
        let highlighted = focused || dragged;
        let workspace_style = Style::default()
            .fg(if highlighted {
                palette.text
            } else {
                palette.subtext0
            })
            .add_modifier(if highlighted {
                Modifier::BOLD
            } else {
                Modifier::empty()
            });
        let secondary_style = Style::default().fg(if focused {
            palette.mauve
        } else {
            palette.overlay0
        });
        let spans = crate::ui::resolved_token_spans(
            row,
            (
                status_icon(status, indicators),
                Style::default().fg(status_color(status, palette)),
            ),
            Style::default().fg(status_color(status, palette)),
            workspace_style,
            secondary_style,
            Style::default().fg(palette.overlay1),
            palette,
            area.right().saturating_sub(2).saturating_sub(x) as usize,
            |_| {},
        );
        Paragraph::new(Line::from(spans)).render(
            Rect::new(x, y, area.right().saturating_sub(2).saturating_sub(x), 1),
            buffer,
        );
    }

    let background = if selected {
        Some(workspace_selection_background(palette))
    } else if dragged {
        Some(palette.surface1)
    } else if focused {
        Some(workspace_active_background(palette, navigating))
    } else {
        None
    };
    if let Some(background) = background {
        for y in area.y..area.bottom() {
            for x in area.x..area.right() {
                buffer[(x, y)].set_bg(background);
            }
        }
    }
}

#[cfg(test)]
mod core_sidebar_tests {
    use super::*;

    #[test]
    fn core_machines_and_background_sections_record_hit_regions() {
        let palette = Palette::catppuccin();
        let config = ClientShellConfig::from_config(&crate::config::Config::default());
        let mut hits = ShellHitMap::default();
        let mut buffer = Buffer::empty(Rect::new(0, 0, 28, 7));

        let machines = vec![
            crate::protocol::endpoint::EndpointCoreMachine {
                name: "prod".into(),
                host: "prod.local".into(),
                state: "connected".into(),
                temporary: false,
            },
            crate::protocol::endpoint::EndpointCoreMachine {
                name: "dev".into(),
                host: "dev.local".into(),
                state: "unreachable".into(),
                temporary: false,
            },
        ];
        render_core_machines_section(
            &mut buffer,
            Rect::new(0, 0, 28, 3),
            &machines,
            &palette,
            &mut hits,
        );
        assert_eq!(hits.core_machines.len(), 2);
        assert_eq!(hits.core_machines[0].1, "prod");
        assert!(hits.core_machines[0].2);
        assert_eq!(hits.core_machines[1].1, "dev");
        assert!(!hits.core_machines[1].2);

        let bg = vec![
            crate::protocol::endpoint::EndpointCoreBackgroundTerminal {
                address: "prod/t9".into(),
                label: "worker".into(),
                cwd: "/srv".into(),
                machine: Some("prod".into()),
                status: crate::api::schema::AgentStatus::Blocked,
                parent: Some("t1".into()),
                peeking: false,
            },
            crate::protocol::endpoint::EndpointCoreBackgroundTerminal {
                address: "t10".into(),
                label: "preview".into(),
                cwd: "/tmp".into(),
                machine: None,
                status: crate::api::schema::AgentStatus::Idle,
                parent: None,
                peeking: true,
            },
        ];
        let mut bg_scroll = 0;
        render_core_background_terminals_section(
            &mut buffer,
            Rect::new(0, 3, 28, 4),
            &bg,
            &config,
            &mut bg_scroll,
            &mut hits,
        );
        assert_eq!(hits.core_background_divider, Rect::new(0, 3, 28, 1));
        assert_eq!(hits.core_background_terminals.len(), 2);
        assert_eq!(hits.core_background_terminals[0].1, "prod/t9");
        assert_eq!(hits.core_background_terminals[1].1, "t10");
        let rendered: String = (0..7)
            .map(|y| {
                let mut line = String::new();
                let mut x = 0u16;
                while x < 28 {
                    let sym = buffer[(x, y)].symbol();
                    line.push_str(sym);
                    x += usize::from(display_width(sym)).max(1) as u16;
                }
                line
            })
            .collect::<Vec<_>>()
            .join("\n");
        assert!(rendered.contains("Machines"));
        assert!(rendered.contains("prod"));
        assert!(rendered.contains("Background (2)"));
        let badge = crate::terminal::REMOTE_TERMINAL_BADGE;
        assert!(rendered.contains(&format!("{badge} prod/worker")));
        assert!(rendered.contains("peek"));
        let preview_line = rendered
            .lines()
            .find(|line| line.contains("preview"))
            .unwrap();
        assert!(!preview_line.contains(badge));
        assert!(rendered.contains("hide"));
    }

    #[test]
    fn expanded_sidebar_reserves_bottom_row_so_background_peek_does_not_overlap_toggle() {
        let config = ClientShellConfig::from_config(&crate::config::Config::default());
        let snapshot = super::super::tests::snapshot();
        let core_state = crate::protocol::endpoint::EndpointCoreState {
            boot_id: "b1".into(),
            revision: 1,
            focused_remote_terminal: false,
            background_terminals: vec![crate::protocol::endpoint::EndpointCoreBackgroundTerminal {
                address: "t9".into(),
                label: "bgjob".into(),
                cwd: "/tmp".into(),
                machine: None,
                status: crate::api::schema::AgentStatus::Working,
                parent: None,
                peeking: false,
            }],
            machines: vec![],
        };
        let mut buffer = Buffer::empty(Rect::new(0, 0, 28, 20));
        let mut hits = ShellHitMap::default();
        let mut workspace_scroll = 0;
        let mut agent_scroll = 0;
        let mut core_background_scroll = 0;
        let mut tab_scroll = 0;
        let mut reveal_ws = false;
        let mut reveal_tab = false;
        let mut reveal_nav_ws = false;
        let endpoints = [];
        let collapsed_endpoints = HashSet::new();
        let collapsed_groups = HashSet::new();
        let remote_collapsed_groups = HashMap::new();
        let diagnostics = super::super::machine_diagnostics::MachineDiagnostics::default();
        let mut state = ShellRenderState {
            machine_diagnostics: &diagnostics,
            core_state: Some(&core_state),
            endpoints: &endpoints,
            active_endpoint_id: &ClientEndpointId::Local,
            collapsed_endpoints: &collapsed_endpoints,
            collapsed_groups: &collapsed_groups,
            remote_collapsed_groups: &remote_collapsed_groups,
            workspace_scroll: &mut workspace_scroll,
            agent_scroll: &mut agent_scroll,
            core_background_scroll: &mut core_background_scroll,
            tab_scroll: &mut tab_scroll,
            reveal_focused_workspace: &mut reveal_ws,
            reveal_focused_tab: &mut reveal_tab,
            sidebar_collapsed: false,
            sidebar_section_split: 0.5,
            core_background_rows: None,
            tab_drag_insert_index: None,
            pane_drop_tab_id: None,
            selected_workspace_id: None,
            reveal_navigation_workspace: &mut reveal_nav_ws,
            dragged_workspace_id: None,
            workspace_drop_indicator_row: None,
        };
        render_sidebar(
            &mut buffer,
            Rect::new(0, 0, 28, 20),
            &snapshot,
            &config,
            &mut state,
            &mut hits,
        );
        assert_eq!(hits.core_background_terminals.len(), 1);
        let bg_rect = hits.core_background_terminals[0].0;
        assert!(
            bg_rect.bottom() <= hits.sidebar_toggle.y,
            "后台终端行 {:?} 不得与折叠按钮 {:?} 重叠",
            bg_rect,
            hits.sidebar_toggle
        );
    }

    #[test]
    fn background_section_scrolls_with_wheel_and_clamps_when_shrunk() {
        use crossterm::event::{KeyModifiers, MouseEvent, MouseEventKind};

        let mut config = crate::config::Config::default();
        config.ui.mouse_capture = true;
        let mut state = ClientShellState::new(ClientShellConfig::from_config(&config));
        let mut snapshot = super::super::tests::snapshot();
        snapshot.workspaces.truncate(1);
        state.set_snapshot(Box::new(snapshot));
        let make_terminals = |count: usize| {
            (1..=count)
                .map(
                    |i| crate::protocol::endpoint::EndpointCoreBackgroundTerminal {
                        address: format!("t{i}"),
                        label: format!("bg-{i}"),
                        cwd: "/tmp".into(),
                        machine: None,
                        status: crate::api::schema::AgentStatus::Idle,
                        parent: None,
                        peeking: i == 6,
                    },
                )
                .collect()
        };
        let ep = state.active_endpoint_id.clone();
        let gen = state.active_snapshot_generation.unwrap_or(0);
        state.core_state = Some((
            ep.clone(),
            gen,
            crate::protocol::endpoint::EndpointCoreState {
                boot_id: "b1".into(),
                revision: 1,
                background_terminals: make_terminals(8),
                ..Default::default()
            },
        ));

        state.compose(100, 30).expect("initial compose");
        assert_eq!(state.hits.core_background_terminals.len(), 5);
        assert_eq!(state.hits.core_background_max_scroll, 3);
        assert!(state.hits.core_background_scrollbar.width == 1);
        assert_eq!(
            state.hits.core_background_terminals[0].0.right(),
            state.hits.core_background_scrollbar.x,
            "条目区域不得与滚动条重叠"
        );
        assert_eq!(state.hits.core_background_terminals[0].1, "t1");
        assert_eq!(state.hits.core_background_terminals[4].1, "t5");

        let body = state.hits.core_background_body;
        for _ in 0..5 {
            state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
                kind: MouseEventKind::ScrollDown,
                column: body.x + 1,
                row: body.y,
                modifiers: KeyModifiers::empty(),
            })]);
        }
        assert_eq!(state.core_background_scroll, 3);
        state.compose(100, 30).expect("scrolled compose");
        assert_eq!(state.hits.core_background_terminals[0].1, "t4");
        assert_eq!(state.hits.core_background_terminals[4].1, "t8");
        assert!(
            state
                .hits
                .core_background_terminals
                .iter()
                .any(|(_, addr)| addr == "t6"),
            "滚动后应能看到第 6 个终端 t6"
        );

        state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: body.x + 1,
            row: body.y + 1,
            modifiers: KeyModifiers::empty(),
        })]);
        assert_eq!(state.core_background_scroll, 2);

        // 终端数减少后重新渲染应自动回钳制，且不足一页时隐藏滚动条。
        state.core_state = Some((
            ep,
            gen,
            crate::protocol::endpoint::EndpointCoreState {
                boot_id: "b1".into(),
                revision: 2,
                background_terminals: make_terminals(3),
                ..Default::default()
            },
        ));
        state.compose(100, 30).expect("shrunk compose");
        assert_eq!(state.core_background_scroll, 0);
        assert_eq!(state.hits.core_background_max_scroll, 0);
        assert_eq!(state.hits.core_background_scrollbar.width, 0);
        assert_eq!(state.hits.core_background_terminals.len(), 3);
    }

    #[test]
    fn background_divider_resizes_down_to_header_only_and_persists() {
        use crossterm::event::{KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

        let path = std::env::temp_dir().join(format!(
            "herdr-bg-divider-prefs-{}.json",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let mut raw_config = crate::config::Config::default();
        raw_config.ui.mouse_capture = true;
        let config =
            ClientShellConfig::from_config(&raw_config).with_preferences_path(path.clone());
        let mut state = ClientShellState::new(config);
        let mut snapshot = super::super::tests::snapshot();
        snapshot.workspaces.truncate(1);
        state.set_snapshot(Box::new(snapshot));
        let terminals = (1..=8)
            .map(
                |i| crate::protocol::endpoint::EndpointCoreBackgroundTerminal {
                    address: format!("t{i}"),
                    label: format!("bg-{i}"),
                    cwd: "/tmp".into(),
                    machine: None,
                    status: crate::api::schema::AgentStatus::Idle,
                    parent: None,
                    peeking: false,
                },
            )
            .collect();
        let ep = state.active_endpoint_id.clone();
        let gen = state.active_snapshot_generation.unwrap_or(0);
        state.core_state = Some((
            ep,
            gen,
            crate::protocol::endpoint::EndpointCoreState {
                boot_id: "b1".into(),
                revision: 1,
                background_terminals: terminals,
                ..Default::default()
            },
        ));

        state.compose(100, 30).expect("initial compose");
        let divider = state.hits.core_background_divider;
        let bounds = state.hits.core_background_drag_bounds;
        assert_eq!(divider.height, 1);

        // 拖到最底：只剩分隔线 + Background 标题行（0 行条目）。
        state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: divider.x + 1,
            row: divider.y,
            modifiers: KeyModifiers::empty(),
        })]);
        state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: divider.x + 1,
            row: bounds.bottom(),
            modifiers: KeyModifiers::empty(),
        })]);
        state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: divider.x + 1,
            row: bounds.bottom(),
            modifiers: KeyModifiers::empty(),
        })]);
        assert_eq!(state.core_background_rows, Some(0));
        state.compose(100, 30).expect("collapsed header compose");
        assert!(state.hits.core_background_terminals.is_empty());
        assert_eq!(state.hits.core_background_divider.height, 1);

        // 再向上拉高并持久化。
        let divider = state.hits.core_background_divider;
        state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: divider.x + 1,
            row: divider.y,
            modifiers: KeyModifiers::empty(),
        })]);
        let target_row = bounds.y + 1;
        let expected_rows = bounds.bottom().saturating_sub(target_row).saturating_sub(2);
        state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Drag(MouseButton::Left),
            column: divider.x + 1,
            row: target_row,
            modifiers: KeyModifiers::empty(),
        })]);
        state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: divider.x + 1,
            row: target_row,
            modifiers: KeyModifiers::empty(),
        })]);
        assert_eq!(state.core_background_rows, Some(expected_rows));

        let reloaded = ClientShellState::new(
            ClientShellConfig::from_config(&raw_config).with_preferences_path(path.clone()),
        );
        assert_eq!(reloaded.core_background_rows, Some(expected_rows));
        let _ = std::fs::remove_file(&path);
    }
}
