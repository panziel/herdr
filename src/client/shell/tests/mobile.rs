use super::*;

#[test]
fn navigate_update_status_uses_released_desktop_and_mobile_placement() {
    let mut config = ClientShellConfig::from_config(&Config::default());
    config.tab_bar_position = crate::config::TabBarPositionConfig::Bottom;
    config.hide_tab_bar_when_single_tab = false;
    let mut state = ClientShellState::new(config);
    let mut endpoint_snapshot = snapshot();
    endpoint_snapshot.update_available = Some("0.8.3".into());
    state.set_snapshot(Box::new(endpoint_snapshot));
    state.set_pane_surface(surface());
    state.mode = ClientShellMode::Navigate;

    let bottom = state.compose(106, 30).expect("bottom-tab update shell");
    let row_text = |frame: &FrameData, row: u16| {
        let width = usize::from(frame.width);
        let start = usize::from(row) * width;
        frame.cells[start..start + width]
            .iter()
            .map(|cell| cell.symbol.as_str())
            .collect::<String>()
    };
    assert!(row_text(&bottom, 29).contains("update ready"));
    assert!(!row_text(&bottom, 28).contains("update ready"));
    assert!(state.hits.tabs.is_empty());
    assert!(state.hits.new_tab.is_empty());
    assert!(state.hits.tab_scroll_left.is_empty());
    assert!(state.hits.tab_scroll_right.is_empty());

    state.config.tab_bar_position = crate::config::TabBarPositionConfig::Top;
    state.visible_notification = Some(ClientVisibleNotification {
        endpoint_id: ClientEndpointId::Local,
        event: SemanticNotification {
            kind: SemanticNotificationKind::Custom,
            title: "bottom notification".into(),
            body: None,
            sound: None,
            agent: None,
            workspace_id: None,
            tab_id: None,
            pane_id: None,
            position: Some(crate::config::ToastHerdrPosition::BottomRight),
        },
        deadline: std::time::Instant::now(),
    });
    let top = state.compose(106, 30).expect("top-tab update shell");
    assert!(row_text(&top, 29).contains("update ready"));

    let mobile = state.compose(44, 30).expect("mobile update shell");
    let mobile_text = mobile
        .cells
        .iter()
        .map(|cell| cell.symbol.as_str())
        .collect::<String>();
    assert!(mobile_text.contains("update ready"));
}

#[test]
fn mobile_layout_reserves_only_client_header() {
    let config = ClientShellConfig::from_config(&Config::default());
    let state = ClientShellState::new(config);
    let layout = state.layout(44, 20);
    assert_eq!(layout.mobile_header, Rect::new(0, 0, 44, 2));
    assert_eq!(layout.pane_surface, Rect::new(0, 2, 44, 18));
    assert_eq!(
        state.surface_size(44, 20),
        ClientSurfaceSize { cols: 44, rows: 18 }
    );
}

#[test]
fn mobile_switcher_can_activate_an_online_saved_machine() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    let profile = crate::client::endpoint::SavedSshEndpoint {
        id: crate::client::endpoint::ProfileId::parse("0123456789abcdef0123456789abcdef").unwrap(),
        label: "Build".into(),
        target: "build".into(),
        session: "agents".into(),
        enabled: true,
    };
    let endpoint_id = ClientEndpointId::Ssh(profile.id.clone());
    state.set_endpoint_catalog(&[profile]);
    state.set_endpoint_status(&endpoint_id, ClientEndpointStatus::Online);
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface());
    let mut remote = snapshot();
    remote.boot_id = "remote-boot".into();
    state.set_endpoint_snapshot(&endpoint_id, Box::new(remote));
    state.mode = ClientShellMode::Navigate;
    state.mobile_switcher_tab = MobileSwitcherTab::More;

    let frame = state.compose(44, 30).expect("mobile machine switcher");
    let text = frame
        .cells
        .iter()
        .map(|cell| cell.symbol.as_str())
        .collect::<String>();
    assert!(text.contains("machines"));
    assert!(text.contains("Build"));
    let machine = state
        .hits
        .mobile_targets
        .iter()
        .find_map(|(rect, target)| {
            matches!(target, ClientMobileTarget::Machine(id) if id == &endpoint_id).then_some(*rect)
        })
        .expect("saved machine target");
    let outcome = state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: machine.x,
        row: machine.y,
        modifiers: KeyModifiers::empty(),
    })]);
    assert!(matches!(
        outcome.actions.as_slice(),
        [ClientShellAction::ActivateEndpoint {
            endpoint_id: activated,
            target: None,
        }] if activated == &endpoint_id
    ));

    // Local is still projected until the remote handoff completes.
    state.mode = ClientShellMode::Navigate;
    state.mobile_switcher_tab = MobileSwitcherTab::More;
    state.compose(44, 30).unwrap();
    let local = state
        .hits
        .mobile_targets
        .iter()
        .find_map(|(rect, target)| {
            matches!(target, ClientMobileTarget::Machine(ClientEndpointId::Local)).then_some(*rect)
        })
        .unwrap();
    let outcome = state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: local.x,
        row: local.y,
        modifiers: KeyModifiers::empty(),
    })]);
    assert!(matches!(
        outcome.actions.as_slice(),
        [ClientShellAction::ActivateEndpoint {
            endpoint_id: ClientEndpointId::Local,
            target: None,
        }]
    ));

    state.set_endpoint_status(&endpoint_id, ClientEndpointStatus::Online);
    assert!(state.activate_endpoint_projection(&endpoint_id));
    let mut remote_surface = surface();
    remote_surface.boot_id = "remote-boot".into();
    state.set_pane_surface(remote_surface);
    state.mark_endpoint_disconnected(&endpoint_id);
    state.receive_endpoint_unavailable("network lost".into());
    state.mode = ClientShellMode::Navigate;
    state.mobile_switcher_tab = MobileSwitcherTab::More;
    let stale = state.compose(44, 30).expect("stale mobile switcher");
    let text = stale
        .cells
        .iter()
        .map(|cell| cell.symbol.as_str())
        .collect::<String>();
    assert!(text.contains("reconnecting"), "frame: {text}");
    assert!(text.contains("network lost"), "frame: {text}");
}

#[test]
fn mobile_shell_controls_remain_clickable_when_pane_mouse_capture_is_disabled() {
    let mut config = ClientShellConfig::from_config(&Config::default());
    config.mouse_capture = false;
    let mut state = ClientShellState::new(config);
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface());
    state.compose(44, 30).expect("mobile header");
    assert!(!state.hits.mobile_switch.is_empty());
    let switch = state.hits.mobile_switch;
    state.handle_raw_events(vec![RawInputEvent::Mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: switch.x,
        row: switch.y,
        modifiers: KeyModifiers::empty(),
    })]);
    assert_eq!(state.mode, ClientShellMode::Navigate);
    state.compose(44, 30).expect("mobile switcher");
    assert!(!state.hits.mobile_close.is_empty());
    assert!(!state.hits.mobile_targets.is_empty());
}

#[test]
fn mobile_header_and_switcher_render_released_sections_and_stable_targets() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    let mut projected = snapshot();
    projected.agents.push(ClientShellAgent {
        pane_id: "pane_1".into(),
        workspace_id: "ws_1".into(),
        tab_id: "tab_1".into(),
        name: Some("pi".into()),
        display_agent: Some("pi".into()),
        agent: Some("pi".into()),
        title: None,
        terminal_title: None,
        terminal_title_stripped: None,
        agent_status: AgentStatus::Blocked,
        state_change_seq: 1,
        state_labels: vec![("blocked".into(), "waiting".into())],
        tokens: Vec::new(),
        focused: true,
    });
    projected.workspaces[0].agent_status = AgentStatus::Blocked;
    state.set_snapshot(Box::new(projected));
    let mut projected_surface = surface();
    for cell in &mut projected_surface.frame.cells {
        cell.symbol = "X".to_owned();
    }
    state.set_pane_surface(projected_surface);

    let header = state.compose(44, 30).expect("mobile header");
    let header_row0 = display_row_text(&header, 0);
    let header_row1 = display_row_text(&header, 1);
    assert!(header_row0.contains("client-shell"), "{header_row0:?}");
    assert!(header_row0.contains("[◉1]"), "{header_row0:?}");
    assert!(!header_row0.contains('☰'), "{header_row0:?}");
    assert!(header_row1.contains("pi"), "{header_row1:?}");
    assert_eq!(state.hits.mobile_switch, Rect::new(0, 0, 44, 2));

    let click = |rect: Rect| {
        RawInputEvent::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::empty(),
        })
    };
    let switcher_text_of = |frame: &FrameData| {
        frame
            .cells
            .chunks(frame.width as usize)
            .map(|row| {
                row.iter()
                    .map(|cell| cell.symbol.as_str())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    };
    let tab_hit_rect = |state: &ClientShellState, tab: MobileSwitcherTab| {
        state
            .hits
            .mobile_targets
            .iter()
            .find_map(|(rect, target)| {
                matches!(target, ClientMobileTarget::SwitcherTab(t) if *t == tab).then_some(*rect)
            })
            .expect("switcher tab hit")
    };

    let opened = state.handle_raw_events(vec![click(state.hits.mobile_switch)]);
    assert!(opened.repaint);
    assert_eq!(state.mode, ClientShellMode::Navigate);
    let tabs_frame = state.compose(44, 30).expect("mobile tabs switcher");
    let tabs_text = switcher_text_of(&tabs_frame);
    assert!(
        !tabs_text.contains('X'),
        "switcher must clear the pane surface"
    );
    for expected in [
        "[× close]",
        "Tabs",
        "Agents",
        "Spaces",
        "Bg",
        "More",
        "[+ new tab]",
        "tabs",
    ] {
        assert!(
            tabs_text.contains(expected),
            "missing {expected}: {tabs_text}"
        );
    }
    let switcher_tab_rect = tab_hit_rect(&state, MobileSwitcherTab::Spaces);
    assert_eq!(switcher_tab_rect.y, 1);
    assert_eq!(switcher_tab_rect.height, 2);
    let tab_hit = state
        .hits
        .mobile_targets
        .iter()
        .find_map(|(rect, target)| {
            matches!(
                target,
                ClientMobileTarget::Tab {
                    endpoint_id,
                    tab_id,
                } if endpoint_id.is_local() && tab_id == "tab_1"
            )
            .then_some(*rect)
        })
        .expect("tab hit");
    let focused = state.handle_raw_events(vec![click(tab_hit)]);
    assert!(focused.actions.iter().any(|action| matches!(
        action,
        ClientShellAction::Endpoint { request, .. }
            if matches!(
                &request.method,
                crate::api::schema::Method::TabFocus(params)
                    if params.tab_id == "tab_1"
            )
    )));

    // 切换到 Spaces 分段并验证工作区点击聚焦。
    state.compose(44, 30).expect("restored mobile header");
    state.handle_raw_events(vec![click(state.hits.mobile_switch)]);
    state.compose(44, 30).expect("switcher");
    state.handle_raw_events(vec![click(tab_hit_rect(&state, MobileSwitcherTab::Spaces))]);
    let spaces_frame = state.compose(44, 30).expect("spaces switcher");
    let spaces_text = switcher_text_of(&spaces_frame);
    assert!(spaces_text.contains("+ new workspace"), "{spaces_text}");
    let workspace_hit = state
        .hits
        .mobile_targets
        .iter()
        .find_map(|(rect, target)| {
            matches!(
                target,
                ClientMobileTarget::Workspace { workspace_id, .. } if workspace_id == "ws_1"
            )
            .then_some(*rect)
        })
        .expect("workspace hit");
    let focused = state.handle_raw_events(vec![click(workspace_hit)]);
    assert_eq!(state.mode, ClientShellMode::Terminal);
    assert!(state.navigate_workspace_id.is_none());
    assert!(focused.actions.iter().any(|action| matches!(
        action,
        ClientShellAction::Endpoint { request, .. }
            if matches!(
                &request.method,
                crate::api::schema::Method::WorkspaceFocus(params)
                    if params.workspace_id == "ws_1"
            )
    )));

    // 切换到 Agents 分段并验证 agent 点击聚焦。
    state.compose(44, 30).expect("restored mobile header");
    state.handle_raw_events(vec![click(state.hits.mobile_switch)]);
    state.compose(44, 30).expect("switcher");
    state.handle_raw_events(vec![click(tab_hit_rect(&state, MobileSwitcherTab::Agents))]);
    state.compose(44, 30).expect("agent switcher");
    let agent_hit = state
        .hits
        .mobile_targets
        .iter()
        .find_map(|(rect, target)| {
            matches!(
                target,
                ClientMobileTarget::Agent { pane_id, .. } if pane_id == "pane_1"
            )
            .then_some(*rect)
        })
        .expect("agent hit");
    let focused = state.handle_raw_events(vec![click(agent_hit)]);
    assert!(focused.actions.iter().any(|action| matches!(
        action,
        ClientShellAction::Endpoint { request, .. }
            if matches!(
                &request.method,
                crate::api::schema::Method::PaneFocus(params)
                    if params.pane_id == "pane_1"
            )
    )));

    // 切换到 More 分段并验证 menu 条目。
    state.compose(44, 30).expect("restored mobile header");
    state.handle_raw_events(vec![click(state.hits.mobile_switch)]);
    state.compose(44, 30).expect("switcher");
    state.handle_raw_events(vec![click(tab_hit_rect(&state, MobileSwitcherTab::More))]);
    let more_frame = state.compose(44, 30).expect("more switcher");
    let more_text = switcher_text_of(&more_frame);
    for expected in ["menu", "settings", "detach"] {
        assert!(
            more_text.contains(expected),
            "missing {expected}: {more_text}"
        );
    }
}

#[test]
fn mobile_background_workspace_card_shows_its_own_branch_and_name() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    let mut projected = snapshot();
    projected.tabs.push(ClientShellTab {
        tab_id: "tab_7".into(),
        workspace_id: "ws_1".into(),
        number: 7,
        label: "logs".into(),
        custom_label: true,
        zoomed: false,
        focused: false,
        agent_status: AgentStatus::Idle,
    });
    projected.workspaces.push(ClientShellWorkspace {
        workspace_id: "ws_2".into(),
        active_tab_id: "tab_3".into(),
        new_workspace_cwd: "/feature".into(),
        number: 2,
        label: "background".into(),
        custom_label: true,
        branch: Some("feature".into()),
        git_ahead_behind: None,
        tokens: Vec::new(),
        worktree: None,
        focused: false,
        agent_status: AgentStatus::Idle,
    });
    for (number, tab_id, label) in [(1, "tab_2", "one"), (7, "tab_3", "two")] {
        projected.tabs.push(ClientShellTab {
            tab_id: tab_id.into(),
            workspace_id: "ws_2".into(),
            number,
            label: label.into(),
            custom_label: true,
            zoomed: false,
            focused: false,
            agent_status: AgentStatus::Idle,
        });
    }
    state.set_snapshot(Box::new(projected));
    state.set_pane_surface(surface());
    state.mode = ClientShellMode::Navigate;
    state.mobile_switcher_tab = MobileSwitcherTab::Spaces;
    state.navigate_workspace_id = state.navigation_target(&ClientEndpointId::Local, "ws_2");
    let frame = state.compose(44, 30).expect("mobile switcher");
    let row_text = |y: u16| {
        let width = usize::from(frame.width);
        let start = usize::from(y) * width;
        frame.cells[start..start + width]
            .iter()
            .map(|cell| cell.symbol.as_str())
            .collect::<String>()
    };
    let background = state
        .hits
        .mobile_targets
        .iter()
        .find_map(|(rect, target)| {
            matches!(
                target,
                ClientMobileTarget::Workspace { workspace_id, .. } if workspace_id == "ws_2"
            )
            .then_some(*rect)
        })
        .expect("background workspace card");
    // 背景工作区卡片用它自己的分支和名字，而不是聚焦工作区的。
    let title = row_text(background.y);
    let body = row_text(background.y + 1);
    assert!(title.contains("feature"), "{title:?}");
    assert!(!title.contains("main"), "{title:?}");
    assert!(body.contains("background"), "{body:?}");
    assert!(!body.contains("client-shell"), "{body:?}");
    // 标签页行按列表序号命名，不按 tab 编号（在 Tabs 分段中验证）。
    state.mobile_switcher_tab = MobileSwitcherTab::Tabs;
    let tabs_frame = state.compose(44, 30).expect("mobile tabs switcher");
    let text = (0..tabs_frame.height)
        .map(|y| {
            let width = usize::from(tabs_frame.width);
            let start = usize::from(y) * width;
            tabs_frame.cells[start..start + width]
                .iter()
                .map(|cell| cell.symbol.as_str())
                .collect::<String>()
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("2 · logs"), "{text}");
    assert!(!text.contains("7 · logs"), "{text}");
}

#[test]
fn mobile_switcher_create_and_menu_rows_reuse_client_actions() {
    let mut config = ClientShellConfig::from_config(&Config::default());
    config.prompt_new_workspace_name = true;
    config.prompt_new_tab_name = true;
    let mut state = ClientShellState::new(config);
    state.set_snapshot(Box::new(snapshot()));
    state.set_pane_surface(surface());
    let click = |rect: Rect| {
        RawInputEvent::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::empty(),
        })
    };

    state.mode = ClientShellMode::Navigate;
    state.mobile_switcher_tab = MobileSwitcherTab::Tabs;
    state.compose(44, 30).expect("mobile create switcher");
    let new_tab = state
        .hits
        .mobile_targets
        .iter()
        .find_map(|(rect, target)| matches!(target, ClientMobileTarget::NewTab).then_some(*rect))
        .expect("new tab hit");
    state.handle_raw_events(vec![click(new_tab)]);
    assert!(matches!(
        state.overlay,
        Some(ClientShellOverlay::Rename(ClientRenameOverlay {
            target: ClientRenameTarget::NewTab { .. },
            ..
        }))
    ));
    state.handle_raw_events(vec![RawInputEvent::Key(crate::input::TerminalKey::new(
        KeyCode::Esc,
        KeyModifiers::empty(),
    ))]);
    assert!(state.overlay.is_none());
    assert_eq!(state.mode, ClientShellMode::Terminal);

    state.mode = ClientShellMode::Navigate;
    state.mobile_switcher_tab = MobileSwitcherTab::Spaces;
    state.compose(44, 30).expect("mobile workspace switcher");
    let new_workspace = state
        .hits
        .mobile_targets
        .iter()
        .find_map(|(rect, target)| {
            matches!(target, ClientMobileTarget::NewWorkspace).then_some(*rect)
        })
        .expect("new workspace hit");
    state.handle_raw_events(vec![click(new_workspace)]);
    assert!(matches!(
        state.overlay,
        Some(ClientShellOverlay::Rename(ClientRenameOverlay {
            target: ClientRenameTarget::NewWorkspace { .. },
            ..
        }))
    ));
    state.handle_raw_events(vec![RawInputEvent::Key(crate::input::TerminalKey::new(
        KeyCode::Esc,
        KeyModifiers::empty(),
    ))]);
    assert!(state.overlay.is_none());
    assert_eq!(state.mode, ClientShellMode::Terminal);

    state.mode = ClientShellMode::Navigate;
    state.mobile_switcher_tab = MobileSwitcherTab::More;
    state.compose(44, 30).expect("mobile menu switcher");
    let settings = state
        .hits
        .mobile_targets
        .iter()
        .find_map(|(rect, target)| matches!(target, ClientMobileTarget::Menu(0)).then_some(*rect))
        .expect("settings hit");
    state.handle_raw_events(vec![click(settings)]);
    assert!(matches!(
        state.overlay,
        Some(ClientShellOverlay::Settings(_))
    ));
    state.handle_raw_events(vec![RawInputEvent::Key(crate::input::TerminalKey::new(
        KeyCode::Esc,
        KeyModifiers::empty(),
    ))]);
    assert!(state.overlay.is_none());
    assert_eq!(state.mode, ClientShellMode::Terminal);
}

#[test]
fn mobile_menu_keeps_inert_notes_open_and_cancel_without_workspace_in_navigate() {
    let mut source_config = Config::default();
    source_config.ui.prompt_new_workspace_name = true;
    let config = ClientShellConfig::from_config(&source_config);
    let mut projected = snapshot();
    projected.latest_release_notes_available = true;
    projected.release_notes = None;
    let mut state = ClientShellState::new(config);
    state.set_snapshot(Box::new(projected));
    state.set_pane_surface(surface());
    state.mode = ClientShellMode::Navigate;
    state.mobile_switcher_tab = MobileSwitcherTab::More;
    state.compose(44, 30).expect("mobile switcher");
    let inert_notes = state
        .hits
        .mobile_targets
        .iter()
        .find_map(|(rect, target)| matches!(target, ClientMobileTarget::Menu(3)).then_some(*rect))
        .expect("what's new row");
    state.handle_raw_events(vec![RawInputEvent::Mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: inert_notes.x,
        row: inert_notes.y,
        modifiers: KeyModifiers::empty(),
    })]);
    assert_eq!(state.mode, ClientShellMode::Navigate);
    assert!(state.overlay.is_none());
    assert!(!state.mobile_switcher_suspended);

    let mut empty = snapshot();
    empty.focused_workspace_id = None;
    empty.focused_tab_id = None;
    empty.focused_pane_id = None;
    empty.workspaces.clear();
    empty.tabs.clear();
    empty.panes.clear();
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&source_config));
    state.set_snapshot(Box::new(empty));
    state.set_pane_surface(surface());
    state.mode = ClientShellMode::Navigate;
    state.compose(44, 30).expect("empty mobile switcher");
    let new_workspace = state
        .hits
        .mobile_targets
        .iter()
        .find_map(|(rect, target)| {
            matches!(target, ClientMobileTarget::NewWorkspace).then_some(*rect)
        })
        .expect("new workspace row");
    state.handle_raw_events(vec![RawInputEvent::Mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: new_workspace.x,
        row: new_workspace.y,
        modifiers: KeyModifiers::empty(),
    })]);
    assert!(matches!(state.overlay, Some(ClientShellOverlay::Rename(_))));
    state.handle_raw_events(vec![RawInputEvent::Key(crate::input::TerminalKey::new(
        KeyCode::Esc,
        KeyModifiers::empty(),
    ))]);
    assert_eq!(state.mode, ClientShellMode::Navigate);
}

#[test]
fn mobile_previous_workspace_action_wraps_across_expanded_entries() {
    let mut projected = snapshot();
    for index in 2..=3 {
        projected.workspaces.push(ClientShellWorkspace {
            workspace_id: format!("ws_{index}"),
            active_tab_id: format!("tab_{index}"),
            new_workspace_cwd: "/tmp".into(),
            number: index,
            label: format!("workspace-{index}"),
            custom_label: true,
            branch: None,
            git_ahead_behind: None,
            tokens: Vec::new(),
            worktree: None,
            focused: false,
            agent_status: AgentStatus::Idle,
        });
    }
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    state.set_snapshot(Box::new(projected));
    state.set_pane_surface(surface());
    state.compose(44, 30).expect("mobile layout");
    let mut outcome = ClientShellInput::default();
    state.record_binding(
        crate::input::KeybindMatch::Action(crate::input::KeybindAction::PreviousWorkspace),
        &mut outcome,
    );
    assert!(outcome.actions.iter().any(|action| matches!(
        action,
        ClientShellAction::Endpoint { request, .. }
            if matches!(
                &request.method,
                crate::api::schema::Method::WorkspaceFocus(target)
                    if target.workspace_id == "ws_3"
            )
    )));
}

#[test]
fn mobile_switcher_scroll_close_and_width_transition_clear_mobile_hits() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    let mut projected = snapshot();
    for index in 2..=8 {
        projected.workspaces.push(ClientShellWorkspace {
            workspace_id: format!("ws_{index}"),
            active_tab_id: format!("tab_{index}"),
            new_workspace_cwd: "/tmp".into(),
            number: index,
            label: format!("workspace-{index}"),
            custom_label: true,
            branch: None,
            git_ahead_behind: None,
            tokens: Vec::new(),
            worktree: None,
            focused: false,
            agent_status: AgentStatus::Idle,
        });
    }
    state.set_snapshot(Box::new(projected));
    state.set_pane_surface(surface());
    state.compose(44, 10).expect("mobile header");
    state.handle_raw_events(vec![RawInputEvent::Mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: state.hits.mobile_switch.x,
        row: state.hits.mobile_switch.y,
        modifiers: KeyModifiers::empty(),
    })]);
    state.mobile_switcher_tab = MobileSwitcherTab::Spaces;
    state.compose(44, 10).expect("mobile switcher");
    let wheel = state.handle_raw_events(vec![RawInputEvent::Mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: 20,
        row: 8,
        modifiers: KeyModifiers::empty(),
    })]);
    assert!(wheel.repaint);
    assert_eq!(state.mobile_switcher_scroll, 2);
    state.compose(44, 10).expect("wheel position stays stable");
    assert_eq!(state.mobile_switcher_scroll, 2);
    for _ in 0..7 {
        state.handle_raw_events(vec![RawInputEvent::Key(crate::input::TerminalKey::new(
            KeyCode::Down,
            KeyModifiers::empty(),
        ))]);
    }
    state.compose(44, 10).expect("revealed mobile selection");
    assert_eq!(
        state.navigate_workspace_id,
        state.navigation_target(&ClientEndpointId::Local, "ws_8")
    );
    assert!(state.mobile_switcher_scroll > 2);
    assert!(state.hits.mobile_targets.iter().any(|(_, target)| {
        matches!(
            target,
            ClientMobileTarget::Workspace { workspace_id, .. } if workspace_id == "ws_8"
        )
    }));
    let close = state.hits.mobile_close;
    state.handle_raw_events(vec![RawInputEvent::Mouse(crossterm::event::MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: close.x,
        row: close.y,
        modifiers: KeyModifiers::empty(),
    })]);
    assert_eq!(state.mode, ClientShellMode::Terminal);
    assert!(state.navigate_workspace_id.is_none());

    state.compose(80, 20).expect("desktop transition");
    assert!(state.hits.mobile_switch.is_empty());
    assert!(state.hits.mobile_close.is_empty());
    assert!(state.hits.mobile_targets.is_empty());

    state.mode = ClientShellMode::Navigate;
    let short = state.compose(44, 2).expect("short mobile switcher");
    assert_eq!(short.cells[0].symbol, "─");
    assert!(state.hits.mobile_close.is_empty());
    assert!(state.hits.mobile_targets.is_empty());
}

#[test]
fn mobile_switcher_cards_follow_the_sidebar_card_grammar() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    let mut projected = snapshot();
    projected.tabs[0].agent_status = AgentStatus::Working;
    projected.agents.push(ClientShellAgent {
        pane_id: "pane_1".into(),
        workspace_id: "ws_1".into(),
        tab_id: "tab_1".into(),
        name: Some("pi".into()),
        display_agent: Some("pi".into()),
        agent: Some("pi".into()),
        title: None,
        terminal_title: None,
        terminal_title_stripped: None,
        agent_status: AgentStatus::Working,
        state_change_seq: 1,
        state_labels: Vec::new(),
        tokens: Vec::new(),
        focused: true,
    });
    state.set_snapshot(Box::new(projected));
    state.set_pane_surface(surface());
    state.mode = ClientShellMode::Navigate;
    let frame_row_text = |frame: &FrameData, y: u16| {
        let width = usize::from(frame.width);
        let start = usize::from(y) * width;
        frame.cells[start..start + width]
            .iter()
            .map(|cell| cell.symbol.as_str())
            .collect::<String>()
    };
    let rect_of = |state: &ClientShellState, target: &ClientMobileTarget| {
        state
            .hits
            .mobile_targets
            .iter()
            .find(|(_, candidate)| candidate == target)
            .map(|(rect, _)| *rect)
            .expect("target hit")
    };

    // agents 卡 = 侧栏 compact agents 卡：space 名压上边框，框里是名字与右对齐状态。
    state.mobile_switcher_tab = MobileSwitcherTab::Agents;
    let agents_frame = state.compose(44, 30).expect("mobile agents switcher");
    let agent = rect_of(
        &state,
        &ClientMobileTarget::Agent {
            endpoint_id: ClientEndpointId::Local,
            pane_id: "pane_1".into(),
        },
    );
    let title = frame_row_text(&agents_frame, agent.y);
    let body = frame_row_text(&agents_frame, agent.y + 1);
    assert!(title.contains("client-shell"), "{title:?}");
    assert!(body.contains("pi"), "{body:?}");
    assert!(
        body.trim_end_matches(['│', ' ']).ends_with("running"),
        "{body:?}"
    );

    // spaces 卡 = 侧栏 compact spaces 卡：分支压上边框，框里是工作区名。
    state.mobile_switcher_tab = MobileSwitcherTab::Spaces;
    let spaces_frame = state.compose(44, 30).expect("mobile spaces switcher");
    let space = rect_of(
        &state,
        &ClientMobileTarget::Workspace {
            endpoint_id: ClientEndpointId::Local,
            workspace_id: "ws_1".into(),
        },
    );
    assert!(frame_row_text(&spaces_frame, space.y).contains("main"));
    assert!(frame_row_text(&spaces_frame, space.y + 1).contains("client-shell"));

    // tabs 卡：tab 内的 agent 名压上边框，框里是 tab 名与状态。
    state.mobile_switcher_tab = MobileSwitcherTab::Tabs;
    let tabs_frame = state.compose(44, 30).expect("mobile tabs switcher");
    let tab = rect_of(
        &state,
        &ClientMobileTarget::Tab {
            endpoint_id: ClientEndpointId::Local,
            tab_id: "tab_1".into(),
        },
    );
    let tab_title = frame_row_text(&tabs_frame, tab.y);
    let tab_body = frame_row_text(&tabs_frame, tab.y + 1);
    assert!(tab_title.contains("pi"), "{tab_title:?}");
    assert!(tab_body.contains("tab 1"), "{tab_body:?}");
    assert!(
        tab_body.trim_end_matches(['│', ' ']).ends_with("running"),
        "{tab_body:?}"
    );
}

#[test]
fn mobile_switcher_cards_truncate_titles_on_narrow_widths() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    let mut projected = snapshot();
    projected.workspaces[0].label = "a-very-long-workspace-name-for-truncation".into();
    projected.agents.push(ClientShellAgent {
        pane_id: "pane_1".into(),
        workspace_id: "ws_1".into(),
        tab_id: "tab_1".into(),
        name: Some("pi".into()),
        display_agent: Some("pi".into()),
        agent: Some("pi".into()),
        title: None,
        terminal_title: None,
        terminal_title_stripped: None,
        agent_status: AgentStatus::Working,
        state_change_seq: 1,
        state_labels: Vec::new(),
        tokens: Vec::new(),
        focused: true,
    });
    state.set_snapshot(Box::new(projected));
    state.set_pane_surface(surface());
    state.mode = ClientShellMode::Navigate;
    state.mobile_switcher_tab = MobileSwitcherTab::Agents;
    let frame = state.compose(32, 30).expect("narrow switcher");
    let row_text = |y: u16| {
        let width = usize::from(frame.width);
        let start = usize::from(y) * width;
        frame.cells[start..start + width]
            .iter()
            .map(|cell| cell.symbol.as_str())
            .collect::<String>()
    };
    let agent = state
        .hits
        .mobile_targets
        .iter()
        .find_map(|(rect, target)| {
            matches!(target, ClientMobileTarget::Agent { pane_id, .. } if pane_id == "pane_1")
                .then_some(*rect)
        })
        .expect("agent hit");
    let title = row_text(agent.y);
    let body = row_text(agent.y + 1);
    assert!(title.contains('…'), "{title:?}");
    assert!(
        body.trim_end_matches(['│', ' ']).ends_with("running"),
        "{body:?}"
    );
}

fn display_row_text(frame: &FrameData, y: u16) -> String {
    let width = usize::from(frame.width);
    let start = usize::from(y) * width;
    let mut out = String::new();
    let mut x = 0usize;
    while x < width {
        let sym = frame.cells[start + x].symbol.as_str();
        out.push_str(sym);
        x += unicode_width::UnicodeWidthStr::width(sym).max(1);
    }
    out
}

#[test]
fn mobile_header_displays_workspace_and_focused_pane_name_with_remote_badge() {
    let badge = crate::terminal::REMOTE_TERMINAL_BADGE;
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    let mut projected = snapshot();
    projected.workspaces[0].label = "herdr".into();
    projected.panes[0].label = Some("api-server".into());
    projected.panes[0].cwd = Some("/data/Projects/Source/herdr".into());
    state.set_snapshot(Box::new(projected.clone()));
    state.set_pane_surface(surface());

    let frame = state.compose(48, 20).expect("header");
    let row0 = display_row_text(&frame, 0);
    let row1 = display_row_text(&frame, 1);
    assert!(row0.contains("▸ herdr"), "{row0:?}");
    assert!(!row0.contains('☰'), "{row0:?}");
    assert!(row1.contains("api-server"), "{row1:?}");

    // 远端聚焦终端第 1 行应带 🌐 前缀。
    state.core_state = Some((
        ClientEndpointId::Local,
        state.active_snapshot_generation.unwrap_or(0),
        crate::protocol::endpoint::EndpointCoreState {
            boot_id: "b1".into(),
            revision: 1,
            focused_remote_terminal: true,
            background_terminals: Vec::new(),
            machines: Vec::new(),
        },
    ));
    let remote_row1 = display_row_text(&state.compose(48, 20).expect("remote header"), 1);
    assert!(
        remote_row1.contains(&format!("{badge} api-server")),
        "{remote_row1:?}"
    );

    // 32 列窄屏第 1 行依然完整展示 🌐 api-server。
    let narrow_row1 = display_row_text(&state.compose(32, 20).expect("narrow header"), 1);
    assert!(
        narrow_row1.contains(&format!("{badge} api-server")),
        "{narrow_row1:?}"
    );

    // 无人工命名/agent 名时回退 cwd 末级目录名。
    projected.panes[0].label = None;
    projected.panes[0].foreground_cwd = None;
    projected.panes[0].cwd = Some("/tmp/herdr".into());
    state.core_state = None;
    state.set_snapshot(Box::new(projected));
    let cwd_row1 = display_row_text(&state.compose(48, 20).expect("cwd header"), 1);
    assert!(cwd_row1.contains("herdr"), "{cwd_row1:?}");
}

#[test]
fn mobile_header_quick_buttons_jump_blocked_step_tabs_and_zoom() {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    let mut projected = snapshot();
    projected.tabs.push(ClientShellTab {
        tab_id: "tab_2".into(),
        workspace_id: "ws_1".into(),
        number: 2,
        label: "logs".into(),
        custom_label: true,
        zoomed: false,
        focused: false,
        agent_status: AgentStatus::Idle,
    });
    projected.panes.push(crate::protocol::ClientShellPane {
        pane_id: "pane_2".into(),
        workspace_id: "ws_1".into(),
        tab_id: "tab_1".into(),
        label: Some("worker".into()),
        cwd: Some("/tmp".into()),
        foreground_cwd: None,
        focused: false,
        right_click_passthrough: false,
        floating: None,
    });
    projected.agents.push(ClientShellAgent {
        pane_id: "pane_2".into(),
        workspace_id: "ws_1".into(),
        tab_id: "tab_1".into(),
        name: Some("codex".into()),
        display_agent: Some("codex".into()),
        agent: Some("codex".into()),
        title: None,
        terminal_title: None,
        terminal_title_stripped: None,
        agent_status: AgentStatus::Blocked,
        state_change_seq: 1,
        state_labels: Vec::new(),
        tokens: Vec::new(),
        focused: false,
    });
    state.set_snapshot(Box::new(projected.clone()));
    state.set_pane_surface(surface());

    let frame = state.compose(48, 20).expect("quick header");
    let row0 = display_row_text(&frame, 0);
    let row1 = display_row_text(&frame, 1);
    assert!(row0.contains("1/2"), "{row0:?}");
    assert!(row0.contains("[◉1]"), "{row0:?}");
    assert!(row1.contains("[‹]"), "{row1:?}");
    assert!(row1.contains("[›]"), "{row1:?}");
    assert!(row1.contains("[↗]"), "{row1:?}");

    let click = |rect: Rect| {
        RawInputEvent::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::empty(),
        })
    };

    // 点击 [◉1] 直跳 pane_2。
    let (blocked_rect, _, _) = state.hits.mobile_blocked.clone().expect("blocked hit");
    let jumped = state.handle_raw_events(vec![click(blocked_rect)]);
    assert!(jumped.actions.iter().any(|action| matches!(
        action,
        ClientShellAction::Endpoint { request, .. }
            if matches!(
                &request.method,
                crate::api::schema::Method::PaneFocus(params) if params.pane_id == "pane_2"
            )
    )));

    // 点击 [›] 切换到 tab_2。
    let next_tab = state.handle_raw_events(vec![click(state.hits.mobile_next_tab)]);
    assert!(next_tab.actions.iter().any(|action| matches!(
        action,
        ClientShellAction::Endpoint { request, .. }
            if matches!(
                &request.method,
                crate::api::schema::Method::TabFocus(params) if params.tab_id == "tab_2"
            )
    )));

    // 点击 [↗] 触发 Zoom。
    let zoomed = state.handle_raw_events(vec![click(state.hits.mobile_zoom)]);
    assert!(zoomed.actions.iter().any(|action| matches!(
        action,
        ClientShellAction::Endpoint { request, .. }
            if matches!(&request.method, crate::api::schema::Method::PaneZoom(_))
    )));

    // 无第 0 行右侧元素冲突时（单 tab + 无 blocked），Zoom 热区向上扩展至 2 行高。
    projected.tabs.truncate(1);
    projected.agents.clear();
    state.set_snapshot(Box::new(projected));
    state.compose(48, 20).expect("single tab zoom header");
    assert_eq!(state.hits.mobile_zoom.height, 2);
}

#[test]
fn mobile_switcher_tabs_background_and_core_machines_actions() {
    let badge = crate::terminal::REMOTE_TERMINAL_BADGE;
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    let mut projected = snapshot();
    projected.panes.push(crate::protocol::ClientShellPane {
        pane_id: "pane_2".into(),
        workspace_id: "ws_1".into(),
        tab_id: "tab_1".into(),
        label: Some("worker".into()),
        cwd: Some("/tmp".into()),
        foreground_cwd: None,
        focused: false,
        right_click_passthrough: false,
        floating: None,
    });
    state.set_snapshot(Box::new(projected));
    state.set_pane_surface(surface());
    state.core_state = Some((
        ClientEndpointId::Local,
        state.active_snapshot_generation.unwrap_or(0),
        crate::protocol::endpoint::EndpointCoreState {
            boot_id: "b1".into(),
            revision: 1,
            focused_remote_terminal: false,
            background_terminals: vec![
                crate::protocol::endpoint::EndpointCoreBackgroundTerminal {
                    address: "prod/t9".into(),
                    label: "codex".into(),
                    cwd: "/srv".into(),
                    machine: Some("prod".into()),
                    status: AgentStatus::Blocked,
                    parent: None,
                    peeking: false,
                },
                crate::protocol::endpoint::EndpointCoreBackgroundTerminal {
                    address: "t10".into(),
                    label: "shell".into(),
                    cwd: "/tmp".into(),
                    machine: None,
                    status: AgentStatus::Idle,
                    parent: None,
                    peeking: true,
                },
            ],
            machines: vec![
                crate::protocol::endpoint::EndpointCoreMachine {
                    name: "prod".into(),
                    host: "prod.local".into(),
                    state: "connected".into(),
                    temporary: false,
                },
                crate::protocol::endpoint::EndpointCoreMachine {
                    name: "dev".into(),
                    host: "dev.local".into(),
                    state: "offline".into(),
                    temporary: false,
                },
            ],
        },
    ));

    let click = |rect: Rect| {
        RawInputEvent::Mouse(crossterm::event::MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: rect.x,
            row: rect.y,
            modifiers: KeyModifiers::empty(),
        })
    };

    // Tabs 分段展示当前 tab 的多窗格列表及 split/zoom 快捷动作。
    state.mode = ClientShellMode::Navigate;
    state.mobile_switcher_tab = MobileSwitcherTab::Tabs;
    let tabs_frame = state.compose(48, 24).expect("tabs switcher");
    let tabs_text = (0..tabs_frame.height)
        .map(|y| display_row_text(&tabs_frame, y))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(tabs_text.contains("panes"), "{tabs_text}");
    assert!(tabs_text.contains("worker"), "{tabs_text}");
    assert!(tabs_text.contains("[split]"), "{tabs_text}");
    assert!(tabs_text.contains("[zoom]"), "{tabs_text}");

    let split_rect = state
        .hits
        .mobile_targets
        .iter()
        .find_map(|(r, t)| matches!(t, ClientMobileTarget::SplitPane).then_some(*r))
        .expect("split target");
    let split_out = state.handle_raw_events(vec![click(split_rect)]);
    assert!(split_out.actions.iter().any(|action| matches!(
        action,
        ClientShellAction::Endpoint { request, .. }
            if matches!(&request.method, crate::api::schema::Method::PaneSplit(_))
    )));

    // Bg 分段展示远端 🌐 与本机游离态终端，支持 peek 和 keep。
    state.mode = ClientShellMode::Navigate;
    state.mobile_switcher_tab = MobileSwitcherTab::Background;
    let bg_frame = state.compose(48, 24).expect("bg switcher");
    let bg_text = (0..bg_frame.height)
        .map(|y| display_row_text(&bg_frame, y))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        bg_text.contains(&format!("{badge} prod/codex")),
        "{bg_text}"
    );
    assert!(bg_text.contains("[peek]"), "{bg_text}");
    assert!(bg_text.contains("[hide]"), "{bg_text}");
    assert!(bg_text.contains("[keep]"), "{bg_text}");

    let keep_rect = state
        .hits
        .mobile_targets
        .iter()
        .find_map(|(r, t)| {
            matches!(t, ClientMobileTarget::CoreBackgroundKeep { address } if address == "prod/t9")
                .then_some(*r)
        })
        .expect("keep target");
    let keep_cell_idx =
        usize::from(keep_rect.y) * usize::from(bg_frame.width) + usize::from(keep_rect.x);
    assert_eq!(bg_frame.cells[keep_cell_idx].symbol, "[");
    let keep_out = state.handle_raw_events(vec![click(keep_rect)]);
    assert!(!keep_out.requests.is_empty());

    // More 分段展示 herdr-core machines，已连接发送 OpenOnMachine，未连接发送 ConnectMachine。
    state.mode = ClientShellMode::Navigate;
    state.mobile_switcher_tab = MobileSwitcherTab::More;
    let more_frame = state.compose(48, 24).expect("more switcher");
    let more_text = (0..more_frame.height)
        .map(|y| display_row_text(&more_frame, y))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(more_text.contains("herdr-core"), "{more_text}");
    assert!(more_text.contains("prod"), "{more_text}");
    assert!(more_text.contains("dev"), "{more_text}");

    let dev_rect = state
        .hits
        .mobile_targets
        .iter()
        .find_map(|(r, t)| {
            matches!(t, ClientMobileTarget::CoreMachine { machine, connected: false } if machine == "dev")
                .then_some(*r)
        })
        .expect("dev core machine target");
    let dev_out = state.handle_raw_events(vec![click(dev_rect)]);
    assert!(!dev_out.requests.is_empty());
}
