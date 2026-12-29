use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Clear, Paragraph, Widget},
};

use super::render::{display_width, put_segment, put_text};
use super::*;
use crate::protocol::{ClientShellAgent, ClientShellPane};

const CLOSE_BUTTON_WIDTH: u16 = 3;
/// 圆角卡片高度（上下边框 + 一行内容）。
const MOBILE_CARD_HEIGHT: u16 = 3;

#[derive(Clone, Copy, PartialEq, Eq)]
enum MobileItemKind {
    Section,
    Card,
    Row,
}

struct MobileHitSpan {
    offset: u16,
    width: u16,
    target: ClientMobileTarget,
}

struct MobileItem {
    kind: MobileItemKind,
    lines: Vec<Line<'static>>,
    gap: u16,
    background: Color,
    target: Option<ClientMobileTarget>,
    inline_targets: Vec<MobileHitSpan>,
}

impl MobileItem {
    fn row(
        lines: Vec<Line<'static>>,
        background: Color,
        target: Option<ClientMobileTarget>,
    ) -> Self {
        Self {
            kind: MobileItemKind::Row,
            lines,
            gap: 0,
            background,
            target,
            inline_targets: Vec::new(),
        }
    }

    fn inline_row(
        line: Line<'static>,
        background: Color,
        inline_targets: Vec<MobileHitSpan>,
    ) -> Self {
        Self {
            kind: MobileItemKind::Row,
            lines: vec![line],
            gap: 0,
            background,
            target: None,
            inline_targets,
        }
    }

    fn card(lines: Vec<Line<'static>>, background: Color, target: ClientMobileTarget) -> Self {
        Self {
            kind: MobileItemKind::Card,
            lines,
            gap: 0,
            background,
            target: Some(target),
            inline_targets: Vec::new(),
        }
    }

    fn section(label: &str, content_width: u16, palette: &Palette) -> Self {
        let head = format!("── {label} ");
        let fill = "─"
            .repeat(usize::from(content_width).saturating_sub(usize::from(display_width(&head))));
        Self {
            kind: MobileItemKind::Section,
            lines: vec![Line::from(vec![
                Span::styled(
                    head,
                    Style::default()
                        .fg(palette.subtext0)
                        .bg(palette.panel_bg)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    fill,
                    Style::default().fg(palette.surface1).bg(palette.panel_bg),
                ),
            ])],
            gap: 0,
            background: palette.panel_bg,
            target: None,
            inline_targets: Vec::new(),
        }
    }

    fn action(label: &'static str, target: ClientMobileTarget, palette: &Palette) -> Self {
        Self::row(
            vec![Line::from(Span::styled(
                label,
                Style::default()
                    .fg(palette.accent)
                    .bg(palette.panel_bg)
                    .add_modifier(Modifier::BOLD),
            ))],
            palette.panel_bg,
            Some(target),
        )
    }
}

fn non_empty_trimmed(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

fn cwd_leaf_name(path: &str) -> Option<&str> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = trimmed.trim_end_matches(['/', '\\']);
    if normalized.is_empty() {
        return Some("/");
    }
    normalized
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
}

fn pane_base_display_name(
    pane: &ClientShellPane,
    agent: Option<&ClientShellAgent>,
) -> Option<String> {
    if let Some(name) = agent
        .and_then(|a| non_empty_trimmed(a.title.as_deref()))
        .or_else(|| non_empty_trimmed(pane.label.as_deref()))
        .or_else(|| agent.and_then(|a| non_empty_trimmed(a.display_agent.as_deref())))
        .or_else(|| agent.and_then(|a| non_empty_trimmed(a.name.as_deref())))
        .or_else(|| agent.and_then(|a| non_empty_trimmed(a.agent.as_deref())))
        .or_else(|| agent.and_then(|a| non_empty_trimmed(a.terminal_title_stripped.as_deref())))
        .or_else(|| agent.and_then(|a| non_empty_trimmed(a.terminal_title.as_deref())))
    {
        return Some(name.to_owned());
    }
    pane.foreground_cwd
        .as_deref()
        .and_then(cwd_leaf_name)
        .or_else(|| pane.cwd.as_deref().and_then(cwd_leaf_name))
        .map(str::to_owned)
}

fn focused_pane_display_name(
    snapshot: &ClientShellSnapshot,
    focused_remote: bool,
) -> Option<String> {
    let pane = snapshot
        .focused_pane_id
        .as_deref()
        .and_then(|id| snapshot.panes.iter().find(|p| p.pane_id == id))
        .or_else(|| snapshot.panes.iter().find(|p| p.focused));
    let agent = pane.and_then(|p| snapshot.agents.iter().find(|a| a.pane_id == p.pane_id));
    let base = pane.and_then(|p| pane_base_display_name(p, agent));
    if focused_remote {
        let badge = crate::terminal::REMOTE_TERMINAL_BADGE;
        return Some(match base {
            Some(name) => format!("{badge} {name}"),
            None => format!("{badge} remote"),
        });
    }
    base
}

fn blocked_agent_summary(
    endpoints: &[ClientShellEndpoint],
) -> (usize, Option<(ClientEndpointId, String)>) {
    let mut count = 0usize;
    let mut first = None;
    for endpoint in endpoints {
        let Some(snapshot) = endpoint.snapshot.as_deref() else {
            continue;
        };
        for agent in &snapshot.agents {
            if agent.agent_status == crate::api::schema::AgentStatus::Blocked {
                count += 1;
                if first.is_none() {
                    first = Some((endpoint.endpoint_id.clone(), agent.pane_id.clone()));
                }
            }
        }
    }
    (count, first)
}

fn focused_tab_and_counts(
    snapshot: &ClientShellSnapshot,
) -> (Option<&ClientShellTab>, usize, usize, usize) {
    let Some(ws_id) = snapshot.focused_workspace_id.as_deref() else {
        return (None, 0, 0, 0);
    };
    let tabs: Vec<&ClientShellTab> = snapshot
        .tabs
        .iter()
        .filter(|t| t.workspace_id == ws_id)
        .collect();
    let tab_count = tabs.len();
    let active_idx = snapshot
        .focused_tab_id
        .as_deref()
        .and_then(|id| tabs.iter().position(|t| t.tab_id == id))
        .or_else(|| tabs.iter().position(|t| t.focused))
        .unwrap_or(0);
    let active_tab = tabs.get(active_idx).copied();
    let pane_count = active_tab
        .map(|tab| {
            snapshot
                .panes
                .iter()
                .filter(|p| p.tab_id == tab.tab_id)
                .count()
        })
        .unwrap_or(0);
    (active_tab, active_idx, tab_count, pane_count)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_mobile_header(
    buffer: &mut Buffer,
    area: Rect,
    snapshot: &ClientShellSnapshot,
    endpoints: &[ClientShellEndpoint],
    _active_endpoint_id: &ClientEndpointId,
    core_state: Option<&crate::protocol::endpoint::EndpointCoreState>,
    config: &ClientShellConfig,
    hits: &mut ShellHitMap,
) {
    if area.is_empty() {
        return;
    }
    let palette = &config.palette;
    let y = area.y;
    buffer.set_style(area, Style::default().bg(palette.panel_bg));

    let (active_tab, active_tab_idx, tab_count, pane_count) = focused_tab_and_counts(snapshot);
    let show_zoom = active_tab.is_some_and(|tab| tab.zoomed || pane_count >= 2);
    let show_tab_nav = tab_count >= 2;
    let (blocked_count, first_blocked) = blocked_agent_summary(endpoints);
    let mut right = area.right();

    // 右侧按优先级从右向左分配快捷热区：zoom -> prev/next tab -> blocked 跳转。
    if show_zoom && right.saturating_sub(area.x) >= 12 {
        let zoomed = active_tab.is_some_and(|tab| tab.zoomed);
        let (label, fg) = if zoomed {
            (" ⤡ ", palette.accent)
        } else {
            (" ⤢ ", palette.overlay1)
        };
        let width = display_width(label);
        let rect = Rect::new(right.saturating_sub(width), y, width, 1);
        buffer.set_style(rect, Style::default().bg(palette.surface0));
        put_text(
            buffer,
            rect.x,
            y,
            rect.width,
            label,
            Style::default()
                .fg(fg)
                .bg(palette.surface0)
                .add_modifier(if zoomed {
                    Modifier::BOLD
                } else {
                    Modifier::empty()
                }),
        );
        hits.mobile_zoom = rect;
        right = rect.x;
    }

    if show_tab_nav && right.saturating_sub(area.x) >= 14 {
        let (prev_label, next_label) = if area.width < 40 {
            ("‹ ", " ›")
        } else {
            (" ‹ ", " › ")
        };
        let next_w = display_width(next_label);
        let next_rect = Rect::new(right.saturating_sub(next_w), y, next_w, 1);
        buffer.set_style(next_rect, Style::default().bg(palette.surface0));
        put_text(
            buffer,
            next_rect.x,
            y,
            next_rect.width,
            next_label,
            Style::default().fg(palette.text).bg(palette.surface0),
        );
        hits.mobile_next_tab = next_rect;
        right = next_rect.x;

        let prev_w = display_width(prev_label);
        let prev_rect = Rect::new(right.saturating_sub(prev_w), y, prev_w, 1);
        buffer.set_style(prev_rect, Style::default().bg(palette.surface0));
        put_text(
            buffer,
            prev_rect.x,
            y,
            prev_rect.width,
            prev_label,
            Style::default().fg(palette.text).bg(palette.surface0),
        );
        hits.mobile_prev_tab = prev_rect;
        right = prev_rect.x;
    }

    if blocked_count > 0 {
        if let Some((endpoint_id, pane_id)) = first_blocked {
            let badge = format!(" ◉{blocked_count} ");
            let width = display_width(&badge);
            if right.saturating_sub(area.x) >= width.saturating_add(8) {
                let rect = Rect::new(right.saturating_sub(width), y, width, 1);
                buffer.set_style(rect, Style::default().bg(palette.panel_bg));
                put_text(
                    buffer,
                    rect.x,
                    y,
                    rect.width,
                    &badge,
                    Style::default()
                        .fg(palette.red)
                        .bg(palette.panel_bg)
                        .add_modifier(Modifier::BOLD),
                );
                hits.mobile_blocked = Some((rect, endpoint_id, pane_id));
                right = rect.x;
            }
        }
    }

    let left_width = right.saturating_sub(area.x);
    let left_area = Rect::new(area.x, y, left_width, 1);
    hits.mobile_switch = left_area;
    if left_area.is_empty() {
        return;
    }

    let Some(workspace) = snapshot.focused_workspace_id.as_deref().and_then(|id| {
        snapshot
            .workspaces
            .iter()
            .find(|workspace| workspace.workspace_id == id)
    }) else {
        put_text(
            buffer,
            left_area.x,
            y,
            left_area.width,
            " ☰ no workspace",
            Style::default()
                .fg(palette.text)
                .bg(palette.panel_bg)
                .add_modifier(Modifier::BOLD),
        );
        return;
    };

    let focused_remote = core_state.is_some_and(|s| s.focused_remote_terminal);
    let focused_status = snapshot
        .focused_pane_id
        .as_deref()
        .and_then(|id| snapshot.agents.iter().find(|a| a.pane_id == id))
        .map(|a| a.agent_status)
        .unwrap_or(workspace.agent_status);

    let mut x = left_area.x;
    x = put_segment(
        buffer,
        x,
        y,
        left_area.right(),
        " ☰ ",
        Style::default()
            .fg(palette.overlay1)
            .bg(palette.panel_bg)
            .add_modifier(Modifier::BOLD),
    );
    let icon = format!("{} ", status_icon(focused_status, config.status_indicators));
    x = put_segment(
        buffer,
        x,
        y,
        left_area.right(),
        &icon,
        Style::default()
            .fg(status_color(focused_status, palette))
            .bg(palette.panel_bg),
    );

    let tab_counter = if tab_count >= 2 {
        format!(" {}/{}", active_tab_idx + 1, tab_count)
    } else {
        String::new()
    };
    let counter_width = display_width(&tab_counter);
    let avail = left_area.right().saturating_sub(x);
    let text_budget = avail.saturating_sub(counter_width).saturating_sub(1);

    let pane_name = focused_pane_display_name(snapshot, focused_remote);
    let badge_prefix = format!("{} ", crate::terminal::REMOTE_TERMINAL_BADGE);
    let base_pane_name = pane_name
        .as_deref()
        .map(|s| s.strip_prefix(&badge_prefix).unwrap_or(s));
    let pane_differs = base_pane_name.is_some_and(|name| name != workspace.label);

    if let (Some(pane_text), true) = (pane_name.as_deref(), pane_differs) {
        let sep = " · ";
        let sep_w = display_width(sep);
        let pane_w = display_width(pane_text);
        let ws_w = display_width(&workspace.label);
        if text_budget >= pane_w.saturating_add(sep_w).saturating_add(4) {
            let ws_budget = text_budget
                .saturating_sub(pane_w)
                .saturating_sub(sep_w)
                .min(ws_w);
            let ws_short = crate::ui::truncate_end(&workspace.label, usize::from(ws_budget));
            x = put_segment(
                buffer,
                x,
                y,
                left_area.right(),
                &ws_short,
                Style::default().fg(palette.subtext0).bg(palette.panel_bg),
            );
            x = put_segment(
                buffer,
                x,
                y,
                left_area.right(),
                sep,
                Style::default().fg(palette.overlay0).bg(palette.panel_bg),
            );
            x = put_segment(
                buffer,
                x,
                y,
                left_area.right(),
                pane_text,
                Style::default()
                    .fg(palette.text)
                    .bg(palette.panel_bg)
                    .add_modifier(Modifier::BOLD),
            );
        } else {
            let truncated = crate::ui::truncate_end(pane_text, usize::from(text_budget));
            x = put_segment(
                buffer,
                x,
                y,
                left_area.right(),
                &truncated,
                Style::default()
                    .fg(palette.text)
                    .bg(palette.panel_bg)
                    .add_modifier(Modifier::BOLD),
            );
        }
    } else {
        let label = match pane_name {
            Some(name) => name,
            None if focused_remote => format!("{badge_prefix}{}", workspace.label),
            None => workspace.label.clone(),
        };
        let truncated = crate::ui::truncate_end(&label, usize::from(text_budget));
        x = put_segment(
            buffer,
            x,
            y,
            left_area.right(),
            &truncated,
            Style::default()
                .fg(palette.text)
                .bg(palette.panel_bg)
                .add_modifier(Modifier::BOLD),
        );
    }

    if !tab_counter.is_empty() && left_area.right().saturating_sub(x) >= counter_width {
        let _ = put_segment(
            buffer,
            x,
            y,
            left_area.right(),
            &tab_counter,
            Style::default().fg(palette.overlay1).bg(palette.panel_bg),
        );
    }
}

struct SwitcherTabLabel {
    tab: MobileSwitcherTab,
    label: String,
    badge: Option<(String, Color)>,
}

fn switcher_tab_labels(
    snapshot: &ClientShellSnapshot,
    endpoints: &[ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    core_state: Option<&crate::protocol::endpoint::EndpointCoreState>,
    config: &ClientShellConfig,
    available_width: u16,
) -> Vec<SwitcherTabLabel> {
    let agents = super::aggregate_navigation::aggregate_agent_rows(
        endpoints,
        active_endpoint_id,
        config.agent_panel_sort,
    );
    let agent_count = agents.len();
    let blocked_count = agents
        .iter()
        .filter(|row| row.agent.agent_status == crate::api::schema::AgentStatus::Blocked)
        .count();
    let bg_count = core_state.map_or(0, |s| s.background_terminals.len());
    let has_update = snapshot.update_available.is_some();

    let build = |compact: bool, show_counts: bool| {
        let palette = &config.palette;
        let tabs_name = if compact { "Tab" } else { "Tabs" };
        let agents_name = if compact { "Agt" } else { "Agents" };
        let spaces_name = if compact { "Spc" } else { "Spaces" };
        let bg_name = "Bg";
        let more_name = if compact { "···" } else { "More" };
        vec![
            SwitcherTabLabel {
                tab: MobileSwitcherTab::Tabs,
                label: tabs_name.to_owned(),
                badge: None,
            },
            SwitcherTabLabel {
                tab: MobileSwitcherTab::Agents,
                label: agents_name.to_owned(),
                badge: if blocked_count > 0 {
                    Some((format!("◉{blocked_count}"), palette.red))
                } else if show_counts && agent_count > 0 {
                    Some((format!("·{agent_count}"), palette.overlay1))
                } else {
                    None
                },
            },
            SwitcherTabLabel {
                tab: MobileSwitcherTab::Spaces,
                label: spaces_name.to_owned(),
                badge: None,
            },
            SwitcherTabLabel {
                tab: MobileSwitcherTab::Background,
                label: bg_name.to_owned(),
                badge: (bg_count > 0 && (show_counts || !compact))
                    .then(|| (format!("·{bg_count}"), palette.overlay1)),
            },
            SwitcherTabLabel {
                tab: MobileSwitcherTab::More,
                label: more_name.to_owned(),
                badge: has_update.then(|| ("●".to_owned(), palette.accent)),
            },
        ]
    };

    let width_of = |items: &[SwitcherTabLabel]| -> u16 {
        items
            .iter()
            .map(|item| {
                let badge_w = item.badge.as_ref().map_or(0, |(b, _)| display_width(b));
                display_width(&item.label)
                    .saturating_add(badge_w)
                    .saturating_add(2)
            })
            .sum()
    };

    let full = build(false, true);
    if width_of(&full) <= available_width {
        return full;
    }
    let full_no_counts = build(false, false);
    if width_of(&full_no_counts) <= available_width {
        return full_no_counts;
    }
    let compact = build(true, true);
    if width_of(&compact) <= available_width {
        return compact;
    }
    build(true, false)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn render_mobile_switcher(
    buffer: &mut Buffer,
    area: Rect,
    snapshot: &ClientShellSnapshot,
    endpoints: &[ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    core_state: Option<&crate::protocol::endpoint::EndpointCoreState>,
    config: &ClientShellConfig,
    selected_workspace_id: Option<&WorkspaceNavigationTarget>,
    active_tab: &mut MobileSwitcherTab,
    scroll: &mut usize,
    reveal_workspace: &mut bool,
    hits: &mut ShellHitMap,
) {
    if area.is_empty() {
        return;
    }
    let palette = &config.palette;
    Clear.render(area, buffer);
    buffer.set_style(area, Style::default().bg(palette.panel_bg));
    hits.mobile_switch = Rect::default();
    hits.mobile_prev_tab = Rect::default();
    hits.mobile_next_tab = Rect::default();
    hits.mobile_zoom = Rect::default();
    hits.mobile_blocked = None;
    if area.height <= 2 {
        *scroll = 0;
        put_text(
            buffer,
            area.x,
            area.y,
            area.width,
            &"─".repeat(usize::from(area.width)),
            Style::default()
                .fg(palette.surface_dim)
                .bg(palette.panel_bg),
        );
        return;
    }

    if snapshot.focused_workspace_id.is_none() && *active_tab == MobileSwitcherTab::Tabs {
        *active_tab = MobileSwitcherTab::Spaces;
    }

    // 第 0 行：分段标签栏 + 最右关闭按钮
    let close_w = CLOSE_BUTTON_WIDTH.min(area.width);
    let close = Rect::new(area.right().saturating_sub(close_w), area.y, close_w, 1);
    hits.mobile_close = close;
    buffer.set_style(close, Style::default().bg(palette.surface0));
    put_text(
        buffer,
        close.x.saturating_add(close.width / 2),
        close.y,
        1,
        "×",
        Style::default()
            .fg(palette.text)
            .bg(palette.surface0)
            .add_modifier(Modifier::BOLD),
    );

    let tabs_bar_width = close.x.saturating_sub(area.x);
    let tab_labels = switcher_tab_labels(
        snapshot,
        endpoints,
        active_endpoint_id,
        core_state,
        config,
        tabs_bar_width,
    );
    let mut tab_x = area.x;
    let mut active_indicator = None;
    for item in tab_labels {
        let badge_w = item.badge.as_ref().map_or(0, |(b, _)| display_width(b));
        let ideal_w = display_width(&item.label)
            .saturating_add(badge_w)
            .saturating_add(2);
        let remaining = close.x.saturating_sub(tab_x);
        if remaining == 0 {
            break;
        }
        let width = ideal_w.min(remaining);
        let rect = Rect::new(tab_x, area.y, width, 1);
        let is_active = item.tab == *active_tab;
        let bg = if is_active {
            palette.surface0
        } else {
            palette.panel_bg
        };
        let fg = if is_active {
            palette.accent
        } else {
            palette.subtext0
        };
        buffer.set_style(rect, Style::default().bg(bg));
        let mut cursor = tab_x.saturating_add(if width > 1 { 1 } else { 0 });
        cursor = put_segment(
            buffer,
            cursor,
            area.y,
            rect.right(),
            &item.label,
            Style::default().fg(fg).bg(bg).add_modifier(if is_active {
                Modifier::BOLD
            } else {
                Modifier::empty()
            }),
        );
        if let Some((badge, color)) = item.badge {
            if rect.right().saturating_sub(cursor) >= display_width(&badge) {
                let _ = put_segment(
                    buffer,
                    cursor,
                    area.y,
                    rect.right(),
                    &badge,
                    Style::default()
                        .fg(color)
                        .bg(bg)
                        .add_modifier(Modifier::BOLD),
                );
            }
        }
        if is_active {
            active_indicator = Some((rect.x, rect.width));
        }
        hits.mobile_targets
            .push((rect, ClientMobileTarget::SwitcherTab(item.tab)));
        tab_x = rect.right();
    }

    // 第 1 行：分隔线 + 选中分段高亮指示条
    let rule_y = area.y + 1;
    put_text(
        buffer,
        area.x,
        rule_y,
        area.width,
        &"─".repeat(usize::from(area.width)),
        Style::default()
            .fg(palette.surface_dim)
            .bg(palette.panel_bg),
    );
    if let Some((ix, iw)) = active_indicator {
        put_text(
            buffer,
            ix,
            rule_y,
            iw,
            &"━".repeat(usize::from(iw)),
            Style::default().fg(palette.accent).bg(palette.panel_bg),
        );
    }

    let show_update_footer =
        snapshot.update_available.is_some() && area.height.saturating_sub(2) >= 3;
    let body_height = area
        .height
        .saturating_sub(2)
        .saturating_sub(u16::from(show_update_footer));
    if show_update_footer {
        let footer_y = area.bottom().saturating_sub(1);
        put_text(
            buffer,
            area.x,
            footer_y,
            area.width,
            " ● update ready",
            Style::default()
                .fg(palette.accent)
                .bg(palette.panel_bg)
                .add_modifier(Modifier::BOLD),
        );
    }

    let viewport = Rect::new(area.x, rule_y.saturating_add(1), area.width, body_height);
    if viewport.is_empty() {
        *scroll = 0;
        return;
    }

    let content_width = viewport.width.saturating_sub(1);
    let items = mobile_items_for_tab(
        *active_tab,
        snapshot,
        endpoints,
        active_endpoint_id,
        core_state,
        config,
        selected_workspace_id,
        content_width,
    );
    let total_rows = items
        .iter()
        .map(|item| item.gap.saturating_add(item.lines.len() as u16) as usize)
        .sum::<usize>();
    let max_scroll = total_rows.saturating_sub(usize::from(viewport.height));
    *scroll = (*scroll).min(max_scroll);
    if *reveal_workspace && *active_tab == MobileSwitcherTab::Spaces {
        if let Some(selected_workspace_id) = selected_workspace_id {
            let mut document_row = 0usize;
            for item in &items {
                let start = document_row.saturating_add(usize::from(item.gap));
                let end = start.saturating_add(item.lines.len());
                if matches!(
                    item.target.as_ref(),
                    Some(ClientMobileTarget::Workspace {
                        endpoint_id,
                        workspace_id,
                    }) if selected_workspace_id.matches(endpoint_id, workspace_id)
                ) {
                    if start < *scroll {
                        *scroll = start;
                    } else if end > (*scroll).saturating_add(usize::from(viewport.height)) {
                        *scroll = end
                            .saturating_sub(usize::from(viewport.height))
                            .min(max_scroll);
                    }
                    break;
                }
                document_row = end;
            }
        }
        *reveal_workspace = false;
    }
    hits.mobile_max_scroll = max_scroll;
    let content = if viewport.width > 1 {
        Rect::new(
            viewport.x + 1,
            viewport.y,
            viewport.width - 1,
            viewport.height,
        )
    } else {
        Rect::default()
    };
    if max_scroll > 0 {
        render_left_scrollbar(buffer, viewport, total_rows, *scroll, palette);
    }
    if content.is_empty() {
        return;
    }

    let viewport_start = *scroll;
    let viewport_end = viewport_start.saturating_add(usize::from(viewport.height));
    let mut document_row = 0usize;
    for item in items {
        let item_start = document_row.saturating_add(usize::from(item.gap));
        let item_end = item_start.saturating_add(item.lines.len());
        let visible_start = item_start.max(viewport_start);
        let visible_end = item_end.min(viewport_end);
        if visible_start < visible_end {
            let y = viewport.y + u16::try_from(visible_start - viewport_start).unwrap_or(u16::MAX);
            let height = u16::try_from(visible_end - visible_start).unwrap_or(u16::MAX);
            let rect = Rect::new(content.x, y, content.width, height);
            buffer.set_style(rect, Style::default().bg(item.background));
            for row in visible_start..visible_end {
                let line = item.lines[row - item_start].clone();
                Paragraph::new(line).render(
                    Rect::new(
                        content.x,
                        viewport.y + u16::try_from(row - viewport_start).unwrap_or(u16::MAX),
                        content.width,
                        1,
                    ),
                    buffer,
                );
            }
            if !item.inline_targets.is_empty() {
                for span in item.inline_targets {
                    let sx = content.x.saturating_add(span.offset);
                    let sw = span.width.min(content.right().saturating_sub(sx));
                    if sw > 0 {
                        hits.mobile_targets
                            .push((Rect::new(sx, y, sw, 1), span.target));
                    }
                }
            } else if let Some(target) = item.target {
                hits.mobile_targets.push((rect, target));
            }
        }
        document_row = item_end;
    }
}

/// 把一张卡片画进临时缓冲再拆成文本行：条目滚动管线只认行，
/// 卡片布局则直接复用侧栏的渲染函数，两边不各画一套。
fn card_lines(
    width: u16,
    height: u16,
    config: &ClientShellConfig,
    stale: bool,
    draw: impl FnOnce(&mut Buffer, Rect),
) -> Vec<Line<'static>> {
    let area = Rect::new(0, 0, width, height);
    let mut scratch = Buffer::empty(area);
    draw(&mut scratch, area);
    if stale {
        scratch.set_style(
            area,
            Style::default()
                .fg(config.palette.overlay0)
                .add_modifier(Modifier::DIM),
        );
    }
    (0..area.height)
        .map(|y| {
            let mut spans: Vec<Span<'static>> = Vec::new();
            for x in 0..area.width {
                let cell = &scratch[(x, y)];
                let symbol = cell.symbol();
                if symbol.is_empty() {
                    continue;
                }
                let style = Style::default().fg(cell.fg).add_modifier(cell.modifier);
                match spans.last_mut() {
                    Some(last) if last.style == style => last.content.to_mut().push_str(symbol),
                    _ => spans.push(Span::styled(symbol.to_owned(), style)),
                }
            }
            Line::from(spans)
        })
        .collect()
}

/// Tab 卡片：tab 内的 agent 名压上边框，框里是 tab 名与右对齐状态。
fn render_tab_card(
    buffer: &mut Buffer,
    rect: Rect,
    title: &str,
    label: &str,
    status: crate::api::schema::AgentStatus,
    focused: bool,
    config: &ClientShellConfig,
) {
    if !super::sidebar_card::card_fits(rect) {
        return;
    }
    let palette = &config.palette;
    let border = if focused {
        palette.accent
    } else {
        palette.overlay0
    };
    super::sidebar_card::draw_card_border(buffer, rect, border);
    super::sidebar_card::draw_card_border_title(buffer, rect, title, border);
    let inner_left = rect.x + 2;
    let inner_right = rect.right().saturating_sub(2);
    let y = rect.y + 1;
    let state_text = super::agent_sidebar::status_badge_text(status);
    let state_width = display_width(state_text);
    let show_state = inner_right.saturating_sub(inner_left) >= state_width.saturating_add(2);
    let label_right = if show_state {
        inner_right.saturating_sub(state_width.saturating_add(1))
    } else {
        inner_right
    };
    put_segment(
        buffer,
        inner_left,
        y,
        label_right,
        label,
        Style::default()
            .fg(palette.text)
            .add_modifier(Modifier::BOLD),
    );
    if show_state {
        put_segment(
            buffer,
            inner_right.saturating_sub(state_width),
            y,
            inner_right,
            state_text,
            Style::default().fg(status_color(status, palette)),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn mobile_items_for_tab(
    active_tab: MobileSwitcherTab,
    snapshot: &ClientShellSnapshot,
    endpoints: &[ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    core_state: Option<&crate::protocol::endpoint::EndpointCoreState>,
    config: &ClientShellConfig,
    selected_workspace_id: Option<&WorkspaceNavigationTarget>,
    content_width: u16,
) -> Vec<MobileItem> {
    let palette = &config.palette;
    let mut items = Vec::new();
    match active_tab {
        MobileSwitcherTab::Tabs => {
            build_tabs_items(
                snapshot,
                active_endpoint_id,
                core_state,
                config,
                content_width,
                &mut items,
            );
        }
        MobileSwitcherTab::Agents => {
            build_agents_items(
                snapshot,
                endpoints,
                active_endpoint_id,
                config,
                content_width,
                &mut items,
            );
        }
        MobileSwitcherTab::Spaces => {
            build_spaces_items(
                endpoints,
                active_endpoint_id,
                config,
                selected_workspace_id,
                content_width,
                &mut items,
            );
        }
        MobileSwitcherTab::Background => {
            build_background_items(core_state, config, content_width, &mut items);
        }
        MobileSwitcherTab::More => {
            build_more_items(
                snapshot,
                endpoints,
                core_state,
                palette,
                content_width,
                &mut items,
            );
        }
    }

    let mut prev: Option<MobileItemKind> = None;
    for item in &mut items {
        item.gap = match (item.kind, prev) {
            (MobileItemKind::Row, _) | (_, Some(MobileItemKind::Section)) | (_, None) => 0,
            _ => 1,
        };
        prev = Some(item.kind);
    }
    items
}

fn build_tabs_items(
    snapshot: &ClientShellSnapshot,
    active_endpoint_id: &ClientEndpointId,
    core_state: Option<&crate::protocol::endpoint::EndpointCoreState>,
    config: &ClientShellConfig,
    content_width: u16,
    items: &mut Vec<MobileItem>,
) {
    let palette = &config.palette;
    let (active_tab, _, _, _) = focused_tab_and_counts(snapshot);
    let zoomed = active_tab.is_some_and(|tab| tab.zoomed);
    let zoom_label = if zoomed { "[unzoom]" } else { "[zoom]" };
    let new_label = "[+ new tab]";
    let split_label = "[split]";
    let mut spans = Vec::new();
    let mut inline_targets = Vec::new();
    let mut offset = 1u16;
    spans.push(Span::styled(" ", Style::default().bg(palette.panel_bg)));
    for (label, target, color) in [
        (new_label, ClientMobileTarget::NewTab, palette.accent),
        (split_label, ClientMobileTarget::SplitPane, palette.text),
        (
            zoom_label,
            ClientMobileTarget::ToggleZoom,
            if zoomed { palette.accent } else { palette.text },
        ),
    ] {
        let w = display_width(label);
        if offset > 1 {
            spans.push(Span::styled("  ", Style::default().bg(palette.panel_bg)));
            offset = offset.saturating_add(2);
        }
        spans.push(Span::styled(
            label,
            Style::default()
                .fg(color)
                .bg(palette.surface0)
                .add_modifier(Modifier::BOLD),
        ));
        inline_targets.push(MobileHitSpan {
            offset,
            width: w,
            target,
        });
        offset = offset.saturating_add(w);
    }
    items.push(MobileItem::inline_row(
        Line::from(spans),
        palette.panel_bg,
        inline_targets,
    ));

    if let Some(tab) = active_tab {
        let tab_panes: Vec<&ClientShellPane> = snapshot
            .panes
            .iter()
            .filter(|pane| pane.tab_id == tab.tab_id)
            .collect();
        if tab_panes.len() >= 2 {
            items.push(MobileItem::section("panes", content_width, palette));
            let focused_remote = core_state.is_some_and(|s| s.focused_remote_terminal);
            for (idx, pane) in tab_panes.iter().enumerate() {
                let agent = snapshot.agents.iter().find(|a| a.pane_id == pane.pane_id);
                let status = agent
                    .map(|a| a.agent_status)
                    .unwrap_or(crate::api::schema::AgentStatus::Unknown);
                let base_name = pane_base_display_name(pane, agent)
                    .unwrap_or_else(|| format!("pane {}", idx + 1));
                let display = if pane.focused && focused_remote {
                    format!("{} {base_name}", crate::terminal::REMOTE_TERMINAL_BADGE)
                } else {
                    base_name
                };
                let bg = if pane.focused {
                    palette.active_row_bg
                } else {
                    palette.panel_bg
                };
                let text_budget = usize::from(content_width.saturating_sub(5));
                let truncated = crate::ui::truncate_end(&display, text_budget);
                items.push(MobileItem::row(
                    vec![Line::from(vec![
                        Span::styled("  ", Style::default().bg(bg)),
                        Span::styled(
                            status_icon(status, config.status_indicators),
                            Style::default().fg(status_color(status, palette)).bg(bg),
                        ),
                        Span::styled(
                            format!(" {truncated}"),
                            Style::default()
                                .fg(if pane.focused {
                                    palette.text
                                } else {
                                    palette.subtext0
                                })
                                .bg(bg)
                                .add_modifier(if pane.focused {
                                    Modifier::BOLD
                                } else {
                                    Modifier::empty()
                                }),
                        ),
                    ])],
                    bg,
                    Some(ClientMobileTarget::Pane {
                        endpoint_id: active_endpoint_id.clone(),
                        pane_id: pane.pane_id.clone(),
                    }),
                ));
            }
        }
    }

    if let Some(workspace_id) = snapshot.focused_workspace_id.as_deref() {
        items.push(MobileItem::section("tabs", content_width, palette));
        for (index, tab) in snapshot
            .tabs
            .iter()
            .filter(|tab| tab.workspace_id == workspace_id)
            .enumerate()
        {
            let label = if tab.custom_label {
                format!("{} · {}", index + 1, tab.label)
            } else {
                format!("tab {}", tab.label)
            };
            let title = snapshot
                .agents
                .iter()
                .filter(|agent| agent.tab_id == tab.tab_id)
                .filter_map(|agent| {
                    agent
                        .display_agent
                        .as_deref()
                        .or(agent.name.as_deref())
                        .or(agent.agent.as_deref())
                })
                .collect::<Vec<_>>()
                .join(" · ");
            let lines = card_lines(
                content_width,
                MOBILE_CARD_HEIGHT,
                config,
                false,
                |buffer, rect| {
                    render_tab_card(
                        buffer,
                        rect,
                        &title,
                        &label,
                        tab.agent_status,
                        tab.focused,
                        config,
                    );
                },
            );
            items.push(MobileItem::card(
                lines,
                palette.panel_bg,
                ClientMobileTarget::Tab {
                    endpoint_id: active_endpoint_id.clone(),
                    tab_id: tab.tab_id.clone(),
                },
            ));
        }
    }
}

fn build_agents_items(
    snapshot: &ClientShellSnapshot,
    endpoints: &[ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    config: &ClientShellConfig,
    content_width: u16,
    items: &mut Vec<MobileItem>,
) {
    let palette = &config.palette;
    let agents = super::aggregate_navigation::aggregate_agent_rows(
        endpoints,
        active_endpoint_id,
        config.agent_panel_sort,
    );
    let title = snapshot
        .agent_view_label
        .as_deref()
        .map(|label| format!("agents · {label}"))
        .unwrap_or_else(|| "agents".to_owned());
    items.push(MobileItem::section(&title, content_width, palette));
    if agents.is_empty() {
        items.push(MobileItem::row(
            vec![Line::from(Span::styled(
                "  no matching agents",
                Style::default()
                    .fg(palette.overlay0)
                    .bg(palette.panel_bg)
                    .add_modifier(Modifier::DIM),
            ))],
            palette.panel_bg,
            None,
        ));
        return;
    }
    for row in agents {
        let endpoint = row.endpoint;
        // 机器名只在多机时跟在名称后，单机省略（同 AgentCardContent::context）。
        let machine = (endpoints.len() > 1).then_some(endpoint.label);
        let Some(mut card) =
            super::agent_sidebar::agent_row(endpoint.snapshot, &row.agent.pane_id, config, machine)
        else {
            continue;
        };
        card.focused &= endpoint.endpoint_id == active_endpoint_id;
        let height = super::agent_sidebar::agent_row_lines(&card, SidebarCardStyle::Compact)
            .min(u16::MAX as usize) as u16;
        let lines = card_lines(
            content_width,
            height,
            config,
            endpoint.stale(),
            |buffer, rect| {
                super::agent_sidebar::render_agent_card(
                    buffer,
                    rect,
                    &card,
                    config,
                    SidebarCardStyle::Compact,
                    &mut ShellHitMap::default(),
                );
            },
        );
        items.push(MobileItem::card(
            lines,
            palette.panel_bg,
            ClientMobileTarget::Agent {
                endpoint_id: endpoint.endpoint_id.clone(),
                pane_id: row.agent.pane_id.clone(),
            },
        ));
    }
}

fn build_spaces_items(
    endpoints: &[ClientShellEndpoint],
    active_endpoint_id: &ClientEndpointId,
    config: &ClientShellConfig,
    selected_workspace_id: Option<&WorkspaceNavigationTarget>,
    content_width: u16,
    items: &mut Vec<MobileItem>,
) {
    let palette = &config.palette;
    items.push(MobileItem::section("spaces", content_width, palette));
    items.push(MobileItem::action(
        "  + new workspace",
        ClientMobileTarget::NewWorkspace,
        palette,
    ));
    for endpoint in super::aggregate_navigation::cached_endpoint_snapshots(endpoints) {
        for entry in super::render::workspace_entries(endpoint.snapshot, &HashSet::new()) {
            let Some(workspace) = endpoint.snapshot.workspaces.get(entry.index) else {
                continue;
            };
            let selected = selected_workspace_id.is_some_and(|target| {
                target.matches(endpoint.endpoint_id, &workspace.workspace_id)
            });
            let focused = endpoint.endpoint_id == active_endpoint_id && workspace.focused;
            let lines = card_lines(
                content_width,
                MOBILE_CARD_HEIGHT,
                config,
                endpoint.stale(),
                |buffer, rect| {
                    super::render::render_workspace_card(
                        buffer,
                        rect,
                        workspace.agent_status,
                        config.status_indicators,
                        workspace,
                        entry.indented,
                        focused,
                        selected,
                        false,
                        &config.palette,
                        SidebarCardStyle::Compact,
                    );
                },
            );
            items.push(MobileItem::card(
                lines,
                palette.panel_bg,
                ClientMobileTarget::Workspace {
                    endpoint_id: endpoint.endpoint_id.clone(),
                    workspace_id: workspace.workspace_id.clone(),
                },
            ));
        }
    }
}

fn build_background_items(
    core_state: Option<&crate::protocol::endpoint::EndpointCoreState>,
    config: &ClientShellConfig,
    content_width: u16,
    items: &mut Vec<MobileItem>,
) {
    let palette = &config.palette;
    let terminals = core_state
        .map(|cs| cs.background_terminals.as_slice())
        .unwrap_or(&[]);
    let title = format!("background ({})", terminals.len());
    items.push(MobileItem::section(&title, content_width, palette));
    if terminals.is_empty() {
        items.push(MobileItem::row(
            vec![Line::from(Span::styled(
                "  no background terminals",
                Style::default()
                    .fg(palette.overlay0)
                    .bg(palette.panel_bg)
                    .add_modifier(Modifier::DIM),
            ))],
            palette.panel_bg,
            None,
        ));
        return;
    }

    for term in terminals {
        let bg = if term.peeking {
            palette.active_row_bg
        } else {
            palette.panel_bg
        };
        let display = match &term.machine {
            Some(machine) => format!(
                "{} {machine}/{}",
                crate::terminal::REMOTE_TERMINAL_BADGE,
                term.label
            ),
            None => term.label.clone(),
        };
        let peek_text = if term.peeking { "[hide]" } else { "[peek]" };
        let keep_text = "[keep]";
        let icon_str = status_icon(term.status, config.status_indicators);
        let prefix_w = 1u16
            .saturating_add(display_width(icon_str))
            .saturating_add(1);
        let peek_w = display_width(peek_text);
        let keep_w = display_width(keep_text);
        let right_actions_w = peek_w.saturating_add(1).saturating_add(keep_w);
        let label_budget = content_width
            .saturating_sub(prefix_w)
            .saturating_sub(1)
            .saturating_sub(right_actions_w)
            .saturating_sub(1);
        let truncated = crate::ui::truncate_end(&display, usize::from(label_budget));
        let truncated_w = display_width(&truncated);
        let pad_w = label_budget.saturating_sub(truncated_w).saturating_add(1);

        let line = Line::from(vec![
            Span::styled(" ", Style::default().bg(bg)),
            Span::styled(
                icon_str,
                Style::default()
                    .fg(status_color(term.status, palette))
                    .bg(bg),
            ),
            Span::styled(" ", Style::default().bg(bg)),
            Span::styled(
                truncated,
                Style::default()
                    .fg(if term.peeking {
                        palette.text
                    } else {
                        palette.subtext0
                    })
                    .bg(bg),
            ),
            Span::styled(" ".repeat(usize::from(pad_w)), Style::default().bg(bg)),
            Span::styled(
                peek_text,
                Style::default()
                    .fg(if term.peeking {
                        palette.accent
                    } else {
                        palette.overlay1
                    })
                    .bg(palette.surface0),
            ),
            Span::styled(" ", Style::default().bg(bg)),
            Span::styled(
                keep_text,
                Style::default().fg(palette.text).bg(palette.surface0),
            ),
        ]);

        let actions_start = prefix_w.saturating_add(truncated_w).saturating_add(pad_w);
        let keep_start = actions_start.saturating_add(peek_w).saturating_add(1);
        let inline_targets = vec![
            MobileHitSpan {
                offset: 0,
                width: actions_start,
                target: ClientMobileTarget::CoreBackgroundPeek {
                    address: term.address.clone(),
                },
            },
            MobileHitSpan {
                offset: actions_start,
                width: peek_w,
                target: ClientMobileTarget::CoreBackgroundPeek {
                    address: term.address.clone(),
                },
            },
            MobileHitSpan {
                offset: keep_start,
                width: keep_w,
                target: ClientMobileTarget::CoreBackgroundKeep {
                    address: term.address.clone(),
                },
            },
        ];
        items.push(MobileItem::inline_row(line, bg, inline_targets));
    }
}

fn build_more_items(
    snapshot: &ClientShellSnapshot,
    endpoints: &[ClientShellEndpoint],
    core_state: Option<&crate::protocol::endpoint::EndpointCoreState>,
    palette: &Palette,
    content_width: u16,
    items: &mut Vec<MobileItem>,
) {
    if endpoints.len() > 1 {
        items.push(MobileItem::section("machines", content_width, palette));
        for endpoint in endpoints {
            let background = palette.panel_bg;
            let (symbol, state, color) = endpoint_status_presentation(endpoint.status, palette);
            items.push(MobileItem::row(
                vec![
                    Line::from(vec![
                        Span::styled("  ", Style::default().bg(background)),
                        Span::styled(symbol, Style::default().fg(color).bg(background)),
                        Span::styled(
                            format!(" {}", endpoint.label),
                            Style::default()
                                .fg(palette.text)
                                .bg(background)
                                .add_modifier(Modifier::BOLD),
                        ),
                    ]),
                    Line::from(Span::styled(
                        format!("    {state}"),
                        Style::default().fg(palette.overlay0).bg(background),
                    )),
                ],
                background,
                Some(ClientMobileTarget::Machine(endpoint.endpoint_id.clone())),
            ));
        }
    }

    if let Some(core_machines) = core_state
        .map(|s| s.machines.as_slice())
        .filter(|m| !m.is_empty())
    {
        items.push(MobileItem::section("herdr-core", content_width, palette));
        for machine in core_machines {
            let connected = machine.is_connected();
            let (symbol, state, color) = if connected {
                ("●", "connected", palette.green)
            } else {
                ("○", machine.state.as_str(), palette.overlay0)
            };
            items.push(MobileItem::row(
                vec![Line::from(vec![
                    Span::styled("  ", Style::default().bg(palette.panel_bg)),
                    Span::styled(symbol, Style::default().fg(color).bg(palette.panel_bg)),
                    Span::styled(
                        format!(" {} ", machine.name),
                        Style::default()
                            .fg(palette.text)
                            .bg(palette.panel_bg)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        state.to_owned(),
                        Style::default().fg(palette.overlay0).bg(palette.panel_bg),
                    ),
                ])],
                palette.panel_bg,
                Some(ClientMobileTarget::CoreMachine {
                    machine: machine.name.clone(),
                    connected,
                }),
            ));
        }
    }

    items.push(MobileItem::section("menu", content_width, palette));
    for (index, (label, _)) in super::global_menu::global_menu_items(snapshot)
        .into_iter()
        .enumerate()
    {
        items.push(MobileItem::row(
            vec![Line::from(Span::styled(
                format!("  {label}"),
                Style::default().fg(palette.overlay1).bg(palette.panel_bg),
            ))],
            palette.panel_bg,
            Some(ClientMobileTarget::Menu(index)),
        ));
    }
}

impl ClientShellState {
    fn step_mobile_tab(&mut self, delta: isize, outcome: &mut ClientShellInput) {
        let Some(snapshot) = self.snapshot.as_deref() else {
            return;
        };
        let Some(ws_id) = snapshot.focused_workspace_id.as_deref() else {
            return;
        };
        let tabs: Vec<&ClientShellTab> = snapshot
            .tabs
            .iter()
            .filter(|tab| tab.workspace_id == ws_id)
            .collect();
        if tabs.len() < 2 {
            return;
        }
        let current = snapshot
            .focused_tab_id
            .as_deref()
            .and_then(|id| tabs.iter().position(|t| t.tab_id == id))
            .or_else(|| tabs.iter().position(|t| t.focused))
            .unwrap_or(0);
        let next = (current as isize + delta).rem_euclid(tabs.len() as isize) as usize;
        let tab_id = tabs[next].tab_id.clone();
        self.focus_or_activate(
            self.active_endpoint_id.clone(),
            ClientEndpointFocusTarget::Tab(tab_id),
            outcome,
        );
        outcome.repaint = true;
    }

    pub(super) fn handle_mobile_mouse(
        &mut self,
        mouse: crossterm::event::MouseEvent,
        outcome: &mut ClientShellInput,
    ) -> bool {
        let mobile = self
            .last_composed_size
            .is_some_and(|(cols, rows)| !self.layout(cols, rows).mobile_header.is_empty());
        if !mobile || self.overlay.is_some() {
            return false;
        }
        use crossterm::event::{MouseButton, MouseEventKind};
        let point = (mouse.column, mouse.row);
        if self.mode != ClientShellMode::Navigate {
            if matches!(
                self.mode,
                ClientShellMode::Terminal | ClientShellMode::Resize
            ) && mouse.kind == MouseEventKind::Down(MouseButton::Left)
            {
                if let Some((rect, endpoint_id, pane_id)) = self.hits.mobile_blocked.clone() {
                    if super::contains(rect, point) {
                        self.focus_or_activate(
                            endpoint_id,
                            ClientEndpointFocusTarget::Pane(pane_id),
                            outcome,
                        );
                        outcome.repaint = true;
                        return true;
                    }
                }
                if super::contains(self.hits.mobile_prev_tab, point) {
                    self.step_mobile_tab(-1, outcome);
                    return true;
                }
                if super::contains(self.hits.mobile_next_tab, point) {
                    self.step_mobile_tab(1, outcome);
                    return true;
                }
                if super::contains(self.hits.mobile_zoom, point) {
                    self.record_binding(
                        crate::input::KeybindMatch::Action(crate::input::KeybindAction::Zoom),
                        outcome,
                    );
                    outcome.repaint = true;
                    return true;
                }
                if super::contains(self.hits.mobile_switch, point) {
                    self.mobile_switcher_scroll = 0;
                    self.reveal_mobile_workspace = false;
                    self.pending_workspace_highlight = None;
                    if self
                        .snapshot
                        .as_deref()
                        .is_none_or(|s| s.focused_workspace_id.is_none())
                    {
                        self.mobile_switcher_tab = MobileSwitcherTab::Spaces;
                    }
                    self.mode = ClientShellMode::Navigate;
                    self.navigate_workspace_id = self.focused_navigation_target();
                    outcome.repaint = true;
                    return true;
                }
            }
            return false;
        }

        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.mobile_switcher_scroll = self.mobile_switcher_scroll.saturating_sub(2);
                outcome.repaint = true;
                return true;
            }
            MouseEventKind::ScrollDown => {
                self.mobile_switcher_scroll = self
                    .mobile_switcher_scroll
                    .saturating_add(2)
                    .min(self.hits.mobile_max_scroll);
                outcome.repaint = true;
                return true;
            }
            MouseEventKind::Down(MouseButton::Left) => {}
            _ => return true,
        }

        if super::contains(self.hits.mobile_close, point) {
            self.mode = ClientShellMode::Terminal;
            self.navigate_workspace_id = None;
            outcome.repaint = true;
            return true;
        }
        let target = self
            .hits
            .mobile_targets
            .iter()
            .find(|(rect, _)| super::contains(*rect, point))
            .map(|(_, target)| target.clone());
        match target {
            Some(ClientMobileTarget::SwitcherTab(tab)) => {
                self.mobile_switcher_tab = tab;
                self.mobile_switcher_scroll = 0;
                self.reveal_mobile_workspace = false;
            }
            Some(ClientMobileTarget::Machine(endpoint_id)) => {
                if endpoint_id == self.active_endpoint_id {
                    self.mode = ClientShellMode::Terminal;
                    self.navigate_workspace_id = None;
                    if endpoint_id.is_local() {
                        self.activate_endpoint(endpoint_id, outcome);
                    }
                } else if self.activate_endpoint(endpoint_id, outcome) {
                    self.mode = ClientShellMode::Terminal;
                    self.navigate_workspace_id = None;
                }
            }
            Some(ClientMobileTarget::CoreMachine { machine, connected }) => {
                let action = if connected {
                    crate::protocol::endpoint::EndpointCoreAction::OpenOnMachine { machine }
                } else {
                    crate::protocol::endpoint::EndpointCoreAction::ConnectMachine { machine }
                };
                if let Ok(msg) = crate::protocol::endpoint::core_action_message(&action) {
                    outcome.requests.push(msg);
                }
                self.mode = ClientShellMode::Terminal;
                self.navigate_workspace_id = None;
            }
            Some(ClientMobileTarget::CoreBackgroundPeek { address }) => {
                let action =
                    crate::protocol::endpoint::EndpointCoreAction::PeekTerminal { address };
                if let Ok(msg) = crate::protocol::endpoint::core_action_message(&action) {
                    outcome.requests.push(msg);
                }
                self.mode = ClientShellMode::Terminal;
                self.navigate_workspace_id = None;
            }
            Some(ClientMobileTarget::CoreBackgroundKeep { address }) => {
                let action = crate::protocol::endpoint::EndpointCoreAction::KeepTerminal {
                    address,
                    place: "tab".to_owned(),
                };
                if let Ok(msg) = crate::protocol::endpoint::core_action_message(&action) {
                    outcome.requests.push(msg);
                }
                self.mode = ClientShellMode::Terminal;
                self.navigate_workspace_id = None;
            }
            Some(ClientMobileTarget::NewWorkspace) => {
                self.mobile_switcher_suspended = true;
                self.record_binding(
                    crate::input::KeybindMatch::Action(crate::input::KeybindAction::NewWorkspace),
                    outcome,
                );
            }
            Some(ClientMobileTarget::Workspace {
                endpoint_id,
                workspace_id,
            }) => {
                if self.focus_or_activate(
                    endpoint_id,
                    ClientEndpointFocusTarget::Workspace(workspace_id),
                    outcome,
                ) {
                    self.mode = ClientShellMode::Terminal;
                    self.navigate_workspace_id = None;
                }
            }
            Some(ClientMobileTarget::Agent {
                endpoint_id,
                pane_id,
            }) => {
                if self.focus_or_activate(
                    endpoint_id,
                    ClientEndpointFocusTarget::Pane(pane_id),
                    outcome,
                ) {
                    self.mode = ClientShellMode::Terminal;
                    self.navigate_workspace_id = None;
                }
            }
            Some(ClientMobileTarget::Pane {
                endpoint_id,
                pane_id,
            }) => {
                if self.focus_or_activate(
                    endpoint_id,
                    ClientEndpointFocusTarget::Pane(pane_id),
                    outcome,
                ) {
                    self.mode = ClientShellMode::Terminal;
                    self.navigate_workspace_id = None;
                }
            }
            Some(ClientMobileTarget::Tab {
                endpoint_id,
                tab_id,
            }) => {
                if self.focus_or_activate(
                    endpoint_id,
                    ClientEndpointFocusTarget::Tab(tab_id),
                    outcome,
                ) {
                    self.mode = ClientShellMode::Terminal;
                    self.navigate_workspace_id = None;
                }
            }
            Some(ClientMobileTarget::NewTab) => {
                self.mobile_switcher_suspended = true;
                self.record_binding(
                    crate::input::KeybindMatch::Action(crate::input::KeybindAction::NewTab),
                    outcome,
                );
            }
            Some(ClientMobileTarget::SplitPane) => {
                self.mode = ClientShellMode::Terminal;
                self.navigate_workspace_id = None;
                self.record_binding(
                    crate::input::KeybindMatch::Action(crate::input::KeybindAction::SplitVertical),
                    outcome,
                );
            }
            Some(ClientMobileTarget::ToggleZoom) => {
                self.mode = ClientShellMode::Terminal;
                self.navigate_workspace_id = None;
                self.record_binding(
                    crate::input::KeybindMatch::Action(crate::input::KeybindAction::Zoom),
                    outcome,
                );
            }
            Some(ClientMobileTarget::Menu(index)) => {
                let actionable = self.snapshot.as_deref().is_some_and(|snapshot| {
                    super::global_menu::global_menu_items(snapshot)
                        .get(index)
                        .is_some_and(|(_, action)| {
                            *action != super::global_menu::ClientGlobalMenuAction::WhatsNew
                                || snapshot.release_notes.is_some()
                        })
                });
                if actionable {
                    self.mobile_switcher_suspended = true;
                    self.activate_global_menu_item(index, outcome);
                }
            }
            None => {}
        }
        outcome.repaint = true;
        true
    }
}

fn render_left_scrollbar(
    buffer: &mut Buffer,
    viewport: Rect,
    total_rows: usize,
    scroll: usize,
    palette: &Palette,
) {
    if viewport.is_empty() {
        return;
    }
    let metrics = crate::pane::ScrollMetrics {
        offset_from_bottom: total_rows
            .saturating_sub(usize::from(viewport.height))
            .saturating_sub(scroll),
        max_offset_from_bottom: total_rows.saturating_sub(usize::from(viewport.height)),
        viewport_rows: usize::from(viewport.height),
    };
    let track = Rect::new(viewport.x, viewport.y, 1, viewport.height);
    for y in track.y..track.bottom() {
        put_text(
            buffer,
            track.x,
            y,
            1,
            "│",
            Style::default()
                .fg(palette.surface_dim)
                .bg(palette.panel_bg),
        );
    }
    if let Some(thumb) = crate::ui::scrollbar_thumb(metrics, track) {
        for y in thumb.top..thumb.top.saturating_add(thumb.len) {
            put_text(
                buffer,
                track.x,
                y,
                1,
                "▌",
                Style::default().fg(palette.accent).bg(palette.panel_bg),
            );
        }
    }
}
