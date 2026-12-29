use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use ratatui::layout::Direction;
use tokio::sync::{mpsc, Notify};

use crate::events::AppEvent;
use crate::layout::{Node, PaneId, TileLayout};
use crate::pane::{PaneLaunchEnv, PaneState};
use crate::render_signal::RenderSignal;
use crate::terminal::{TerminalId, TerminalRuntime, TerminalRuntimeRegistry, TerminalState};

use super::floating::{FloatingLayer, FloatingPane, FloatingRect};

pub(crate) type DetachedPane = (PaneId, TerminalId);

pub(crate) struct MovedPane {
    pub pane_id: PaneId,
    pub pane_state: PaneState,
}

pub struct NewPane {
    pub pane_id: PaneId,
    pub terminal: TerminalState,
    pub runtime: TerminalRuntime,
}

enum SplitCommand<'a> {
    Shell {
        command: &'a str,
        launch_env: &'a PaneLaunchEnv,
    },
    Argv {
        argv: &'a [String],
        launch_env: &'a PaneLaunchEnv,
    },
}

pub struct Tab {
    pub custom_name: Option<String>,
    pub number: usize,
    /// Identity source for this tab's pane tree.
    pub root_pane: PaneId,
    pub layout: TileLayout,
    /// Pane viewport state — always present, testable without PTYs.
    pub panes: HashMap<PaneId, PaneState>,
    #[cfg(test)]
    pub runtimes: HashMap<PaneId, TerminalRuntime>,
    pub zoomed: bool,
    /// Panes drawn above `layout`. Their ids live in `panes` but not in `layout`.
    pub floating: FloatingLayer,
    pub events: mpsc::Sender<AppEvent>,
    pub(crate) render_notify: Arc<Notify>,
    pub(crate) render_dirty: Arc<RenderSignal>,
}

impl Tab {
    // Tab construction threads pane runtime geometry, host context, and render hooks.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        number: usize,
        initial_cwd: PathBuf,
        rows: u16,
        cols: u16,
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        host_terminal_appearance: Option<crate::terminal_theme::HostAppearance>,
        shell_config: crate::pane::PaneShellConfig<'_>,
        launch_env: &PaneLaunchEnv,
        events: mpsc::Sender<AppEvent>,
        render_notify: Arc<Notify>,
        render_dirty: Arc<RenderSignal>,
    ) -> std::io::Result<(Self, TerminalState, TerminalRuntime)> {
        Self::new_with_runtime(
            number,
            initial_cwd,
            rows,
            cols,
            scrollback_limit_bytes,
            host_terminal_theme,
            host_terminal_appearance,
            shell_config,
            launch_env,
            events,
            render_notify,
            render_dirty,
            None,
        )
    }

    // Command tab construction mirrors the shell tab runtime arguments.
    #[allow(clippy::too_many_arguments)]
    pub fn new_argv_command(
        number: usize,
        initial_cwd: PathBuf,
        rows: u16,
        cols: u16,
        argv: &[String],
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        host_terminal_appearance: Option<crate::terminal_theme::HostAppearance>,
        launch_env: &PaneLaunchEnv,
        events: mpsc::Sender<AppEvent>,
        render_notify: Arc<Notify>,
        render_dirty: Arc<RenderSignal>,
    ) -> std::io::Result<(Self, TerminalState, TerminalRuntime)> {
        Self::new_with_runtime(
            number,
            initial_cwd,
            rows,
            cols,
            scrollback_limit_bytes,
            host_terminal_theme,
            host_terminal_appearance,
            crate::pane::PaneShellConfig::new("", crate::config::ShellModeConfig::NonLogin),
            launch_env,
            events,
            render_notify,
            render_dirty,
            Some(argv),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_runtime(
        number: usize,
        initial_cwd: PathBuf,
        rows: u16,
        cols: u16,
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        host_terminal_appearance: Option<crate::terminal_theme::HostAppearance>,
        shell_config: crate::pane::PaneShellConfig<'_>,
        launch_env: &PaneLaunchEnv,
        events: mpsc::Sender<AppEvent>,
        render_notify: Arc<Notify>,
        render_dirty: Arc<RenderSignal>,
        argv: Option<&[String]>,
    ) -> std::io::Result<(Self, TerminalState, TerminalRuntime)> {
        let (layout, root_id) = TileLayout::new();
        let runtime = if let Some(argv) = argv {
            TerminalRuntime::spawn_argv_command(
                root_id,
                rows,
                cols,
                initial_cwd.clone(),
                argv,
                launch_env,
                crate::pane::AgentDetection::Enabled,
                scrollback_limit_bytes,
                host_terminal_theme,
                host_terminal_appearance,
                events.clone(),
                render_notify.clone(),
                render_dirty.clone(),
            )?
        } else {
            TerminalRuntime::spawn(
                root_id,
                rows,
                cols,
                initial_cwd.clone(),
                scrollback_limit_bytes,
                host_terminal_theme,
                host_terminal_appearance,
                shell_config,
                launch_env,
                events.clone(),
                render_notify.clone(),
                render_dirty.clone(),
            )?
        };

        let terminal_id = TerminalId::alloc();
        let terminal_cwd = if initial_cwd.as_os_str().is_empty() {
            runtime.follow_cwd().unwrap_or(initial_cwd)
        } else {
            initial_cwd
        };
        let remote_machine = runtime.herdr_core_machine().map(str::to_owned);
        let terminal = match argv {
            Some(argv) => TerminalState::new(terminal_id.clone(), terminal_cwd)
                .with_launch_argv(argv.to_vec())
                .with_remote_machine(remote_machine),
            None => TerminalState::new(terminal_id.clone(), terminal_cwd)
                .with_remote_machine(remote_machine),
        };
        let mut panes = HashMap::new();
        panes.insert(root_id, PaneState::new(terminal_id));

        Ok((
            Self {
                custom_name: None,
                number,
                root_pane: root_id,
                layout,
                panes,
                #[cfg(test)]
                runtimes: HashMap::new(),
                zoomed: false,
                floating: FloatingLayer::default(),
                events,
                render_notify,
                render_dirty,
            },
            terminal,
            runtime,
        ))
    }

    pub fn is_auto_named(&self) -> bool {
        self.custom_name.is_none()
    }

    pub fn set_custom_name(&mut self, name: String) {
        self.custom_name = Some(name);
    }

    pub fn clear_custom_name(&mut self) {
        self.custom_name = None;
    }

    pub fn split_focused_command(
        &mut self,
        direction: Direction,
        rows: u16,
        cols: u16,
        cwd: Option<PathBuf>,
        command: &str,
        launch_env: &PaneLaunchEnv,
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        host_terminal_appearance: Option<crate::terminal_theme::HostAppearance>,
    ) -> std::io::Result<NewPane> {
        self.split_pane_with_runtime(
            self.focused_pane(),
            true,
            direction,
            None,
            rows,
            cols,
            cwd,
            scrollback_limit_bytes,
            host_terminal_theme,
            host_terminal_appearance,
            crate::pane::PaneShellConfig::new("", crate::config::ShellModeConfig::NonLogin),
            launch_env,
            Some(SplitCommand::Shell {
                command,
                launch_env,
            }),
        )
    }

    /// Split `target` with a shell pane. Focus moves to the new pane only when
    /// `focus_new_pane` is set; a spawn failure rolls the layout back without
    /// touching focus or its history.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn split_pane_shell(
        &mut self,
        target: PaneId,
        focus_new_pane: bool,
        direction: Direction,
        ratio: Option<f32>,
        rows: u16,
        cols: u16,
        cwd: Option<PathBuf>,
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        host_terminal_appearance: Option<crate::terminal_theme::HostAppearance>,
        shell_config: crate::pane::PaneShellConfig<'_>,
        launch_env: &PaneLaunchEnv,
    ) -> std::io::Result<NewPane> {
        self.split_pane_with_runtime(
            target,
            focus_new_pane,
            direction,
            ratio,
            rows,
            cols,
            cwd,
            scrollback_limit_bytes,
            host_terminal_theme,
            host_terminal_appearance,
            shell_config,
            launch_env,
            None,
        )
    }

    /// Split `target` with an argv-command pane. Same focus contract as
    /// `split_pane_shell`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn split_pane_argv(
        &mut self,
        target: PaneId,
        focus_new_pane: bool,
        direction: Direction,
        ratio: Option<f32>,
        rows: u16,
        cols: u16,
        cwd: Option<PathBuf>,
        argv: &[String],
        launch_env: &PaneLaunchEnv,
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        host_terminal_appearance: Option<crate::terminal_theme::HostAppearance>,
    ) -> std::io::Result<NewPane> {
        self.split_pane_with_runtime(
            target,
            focus_new_pane,
            direction,
            ratio,
            rows,
            cols,
            cwd,
            scrollback_limit_bytes,
            host_terminal_theme,
            host_terminal_appearance,
            crate::pane::PaneShellConfig::new("", crate::config::ShellModeConfig::NonLogin),
            launch_env,
            Some(SplitCommand::Argv { argv, launch_env }),
        )
    }

    // Split construction threads geometry, host context, launch policy, and command state.
    #[allow(clippy::too_many_arguments)]
    fn split_pane_with_runtime(
        &mut self,
        target: PaneId,
        focus_new_pane: bool,
        direction: Direction,
        ratio: Option<f32>,
        rows: u16,
        cols: u16,
        cwd: Option<PathBuf>,
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        host_terminal_appearance: Option<crate::terminal_theme::HostAppearance>,
        shell_config: crate::pane::PaneShellConfig<'_>,
        launch_env: &PaneLaunchEnv,
        command: Option<SplitCommand<'_>>,
    ) -> std::io::Result<NewPane> {
        // Floating panes have no split tree; splitting one opens a sibling
        // floating pane, the same way zellij treats new panes in the floating layer.
        if self.floating.contains(target) {
            return self.spawn_floating_pane(
                focus_new_pane,
                rows,
                cols,
                cwd,
                scrollback_limit_bytes,
                host_terminal_theme,
                host_terminal_appearance,
                shell_config,
                launch_env,
                command,
            );
        }
        let Some(new_id) = self
            .layout
            .split_pane(target, direction, ratio.unwrap_or(0.5))
        else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "split target pane is not in the layout",
            ));
        };
        let spawned = self.spawn_pane_terminal(
            new_id,
            rows,
            cols,
            cwd,
            scrollback_limit_bytes,
            host_terminal_theme,
            host_terminal_appearance,
            shell_config,
            launch_env,
            command,
        );
        let (terminal, runtime) = match spawned {
            Ok(spawned) => spawned,
            Err(err) => {
                self.layout.close_pane(new_id);
                return Err(err);
            }
        };
        if focus_new_pane {
            self.layout.focus_pane(new_id);
            self.floating.hide();
        }
        self.panes
            .insert(new_id, PaneState::new(terminal.id.clone()));
        self.zoomed = false;
        Ok(NewPane {
            pane_id: new_id,
            terminal,
            runtime,
        })
    }

    /// Open an explicit argv command in a new floating pane on top of this tab's floating layer.
    // 参数列表与现有 create_floating_pane_shell 保持对称。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_floating_pane_argv(
        &mut self,
        focus_new_pane: bool,
        rows: u16,
        cols: u16,
        cwd: Option<PathBuf>,
        argv: &[String],
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        host_terminal_appearance: Option<crate::terminal_theme::HostAppearance>,
        shell_config: crate::pane::PaneShellConfig<'_>,
        launch_env: &PaneLaunchEnv,
    ) -> std::io::Result<NewPane> {
        self.spawn_floating_pane(
            focus_new_pane,
            rows,
            cols,
            cwd,
            scrollback_limit_bytes,
            host_terminal_theme,
            host_terminal_appearance,
            shell_config,
            launch_env,
            Some(SplitCommand::Argv { argv, launch_env }),
        )
    }

    /// Open a shell in a new floating pane on top of this tab's floating layer.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn create_floating_pane_shell(
        &mut self,
        focus_new_pane: bool,
        rows: u16,
        cols: u16,
        cwd: Option<PathBuf>,
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        host_terminal_appearance: Option<crate::terminal_theme::HostAppearance>,
        shell_config: crate::pane::PaneShellConfig<'_>,
        launch_env: &PaneLaunchEnv,
    ) -> std::io::Result<NewPane> {
        self.spawn_floating_pane(
            focus_new_pane,
            rows,
            cols,
            cwd,
            scrollback_limit_bytes,
            host_terminal_theme,
            host_terminal_appearance,
            shell_config,
            launch_env,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_floating_pane(
        &mut self,
        focus_new_pane: bool,
        rows: u16,
        cols: u16,
        cwd: Option<PathBuf>,
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        host_terminal_appearance: Option<crate::terminal_theme::HostAppearance>,
        shell_config: crate::pane::PaneShellConfig<'_>,
        launch_env: &PaneLaunchEnv,
        command: Option<SplitCommand<'_>>,
    ) -> std::io::Result<NewPane> {
        let new_id = PaneId::alloc();
        let (terminal, runtime) = self.spawn_pane_terminal(
            new_id,
            rows,
            cols,
            cwd,
            scrollback_limit_bytes,
            host_terminal_theme,
            host_terminal_appearance,
            shell_config,
            launch_env,
            command,
        )?;
        let rect = self.floating.next_rect();
        self.floating.insert(
            FloatingPane {
                id: new_id,
                rect,
                pinned: false,
            },
            focus_new_pane,
        );
        self.panes
            .insert(new_id, PaneState::new(terminal.id.clone()));
        self.zoomed = false;
        Ok(NewPane {
            pane_id: new_id,
            terminal,
            runtime,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_pane_terminal(
        &self,
        pane_id: PaneId,
        rows: u16,
        cols: u16,
        cwd: Option<PathBuf>,
        scrollback_limit_bytes: usize,
        host_terminal_theme: crate::terminal_theme::TerminalTheme,
        host_terminal_appearance: Option<crate::terminal_theme::HostAppearance>,
        shell_config: crate::pane::PaneShellConfig<'_>,
        launch_env: &PaneLaunchEnv,
        command: Option<SplitCommand<'_>>,
    ) -> std::io::Result<(TerminalState, TerminalRuntime)> {
        let actual_cwd =
            cwd.unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| "/".into()));
        let launch_argv = if let Some(SplitCommand::Argv { argv, .. }) = &command {
            Some((*argv).to_vec())
        } else {
            None
        };
        let runtime = match command {
            Some(SplitCommand::Shell {
                command,
                launch_env,
            }) => TerminalRuntime::spawn_shell_command(
                pane_id,
                rows,
                cols,
                actual_cwd.clone(),
                command,
                launch_env,
                crate::pane::AgentDetection::Enabled,
                scrollback_limit_bytes,
                host_terminal_theme,
                host_terminal_appearance,
                self.events.clone(),
                self.render_notify.clone(),
                self.render_dirty.clone(),
            ),
            Some(SplitCommand::Argv { argv, launch_env }) => TerminalRuntime::spawn_argv_command(
                pane_id,
                rows,
                cols,
                actual_cwd.clone(),
                argv,
                launch_env,
                crate::pane::AgentDetection::Enabled,
                scrollback_limit_bytes,
                host_terminal_theme,
                host_terminal_appearance,
                self.events.clone(),
                self.render_notify.clone(),
                self.render_dirty.clone(),
            ),
            None => TerminalRuntime::spawn(
                pane_id,
                rows,
                cols,
                actual_cwd.clone(),
                scrollback_limit_bytes,
                host_terminal_theme,
                host_terminal_appearance,
                shell_config,
                launch_env,
                self.events.clone(),
                self.render_notify.clone(),
                self.render_dirty.clone(),
            ),
        }?;
        let terminal_id = TerminalId::alloc();
        let terminal_cwd = if actual_cwd.as_os_str().is_empty() {
            runtime.follow_cwd().unwrap_or(actual_cwd)
        } else {
            actual_cwd
        };
        let remote_machine = runtime.herdr_core_machine().map(str::to_owned);
        let terminal = match launch_argv {
            Some(argv) => TerminalState::new(terminal_id, terminal_cwd)
                .with_launch_argv(argv)
                .with_remote_machine(remote_machine),
            None => {
                TerminalState::new(terminal_id, terminal_cwd).with_remote_machine(remote_machine)
            }
        };
        Ok((terminal, runtime))
    }

    #[cfg(test)]
    pub fn close_focused(&mut self) -> Option<DetachedPane> {
        let pane_id = self.focused_pane();
        self.detach_pane(pane_id)
    }

    pub fn close_pane(&mut self, pane_id: PaneId) -> Option<DetachedPane> {
        self.detach_pane(pane_id)
    }

    pub fn remove_pane(&mut self, pane_id: PaneId) -> Option<DetachedPane> {
        self.detach_pane(pane_id)
    }

    pub(crate) fn from_existing_pane(
        number: usize,
        custom_name: Option<String>,
        moved: MovedPane,
        events: mpsc::Sender<AppEvent>,
        render_notify: Arc<Notify>,
        render_dirty: Arc<RenderSignal>,
    ) -> Self {
        let mut panes = HashMap::new();
        let pane_id = moved.pane_id;
        panes.insert(pane_id, moved.pane_state);
        Self {
            custom_name,
            number,
            root_pane: pane_id,
            layout: TileLayout::from_saved(Node::Pane(pane_id), pane_id),
            panes,
            #[cfg(test)]
            runtimes: HashMap::new(),
            zoomed: false,
            floating: FloatingLayer::default(),
            events,
            render_notify,
            render_dirty,
        }
    }

    pub(crate) fn swap_panes(&mut self, first: PaneId, second: PaneId) -> bool {
        self.layout.swap_panes(first, second)
    }

    pub(crate) fn from_existing_runtime(
        number: usize,
        root_id: PaneId,
        terminal_id: TerminalId,
        events: mpsc::Sender<AppEvent>,
        render_notify: Arc<Notify>,
        render_dirty: Arc<RenderSignal>,
    ) -> Self {
        let mut panes = HashMap::new();
        panes.insert(root_id, PaneState::new(terminal_id));
        Self {
            custom_name: None,
            number,
            root_pane: root_id,
            layout: TileLayout::from_saved(Node::Pane(root_id), root_id),
            panes,
            #[cfg(test)]
            runtimes: HashMap::new(),
            zoomed: false,
            floating: FloatingLayer::default(),
            events,
            render_notify,
            render_dirty,
        }
    }

    pub(crate) fn split_pane_with_existing_runtime(
        &mut self,
        target: PaneId,
        new_pane_id: PaneId,
        direction: Direction,
        terminal_id: TerminalId,
        focus: bool,
    ) -> bool {
        if self.floating.contains(target) {
            return self.add_floating_pane_with_existing_runtime(
                new_pane_id,
                terminal_id,
                None,
                false,
                focus,
            );
        }
        if !self
            .layout
            .insert_pane_near(target, new_pane_id, direction, 0.5, focus)
        {
            return false;
        }
        if focus {
            self.floating.hide();
        }
        self.panes.insert(new_pane_id, PaneState::new(terminal_id));
        self.zoomed = false;
        true
    }

    pub(crate) fn add_floating_pane_with_existing_runtime(
        &mut self,
        new_pane_id: PaneId,
        terminal_id: TerminalId,
        geometry: Option<FloatingRect>,
        pinned: bool,
        focus: bool,
    ) -> bool {
        if self.panes.contains_key(&new_pane_id) {
            return false;
        }
        let rect = geometry.unwrap_or_else(|| self.floating.next_rect());
        self.floating.insert(
            FloatingPane {
                id: new_pane_id,
                rect,
                pinned,
            },
            focus,
        );
        self.panes.insert(new_pane_id, PaneState::new(terminal_id));
        self.zoomed = false;
        true
    }

    pub(crate) fn take_pane_for_move(&mut self, pane_id: PaneId) -> Option<MovedPane> {
        if !self.panes.contains_key(&pane_id) {
            return None;
        }
        // The last pane leaves with its whole tab; the caller drops the tab.
        if self.pane_count() > 1 && !self.remove_from_structure(pane_id) {
            return None;
        }

        let pane_state = self.panes.remove(&pane_id)?;
        self.zoomed = false;
        Some(MovedPane {
            pane_id,
            pane_state,
        })
    }

    pub(crate) fn insert_existing_pane(
        &mut self,
        target_pane_id: PaneId,
        moved: MovedPane,
        direction: Direction,
        ratio: f32,
        focus: bool,
    ) -> Result<PaneId, MovedPane> {
        if !self
            .layout
            .insert_pane_near(target_pane_id, moved.pane_id, direction, ratio, focus)
        {
            return Err(moved);
        }
        if focus {
            self.floating.hide();
        }
        let pane_id = moved.pane_id;
        self.panes.insert(pane_id, moved.pane_state);
        self.zoomed = false;
        Ok(pane_id)
    }

    fn detach_pane(&mut self, pane_id: PaneId) -> Option<DetachedPane> {
        if self.pane_count() <= 1 || !self.remove_from_structure(pane_id) {
            return None;
        }
        let pane = self.panes.remove(&pane_id)?;
        self.zoomed = false;
        Some((pane_id, pane.attached_terminal_id))
    }

    /// Take `pane_id` out of the split tree or the floating layer while the
    /// tab keeps at least one tiled pane. Closing the last tiled pane promotes
    /// the top floating pane into the tiled layout instead of losing the tab.
    fn remove_from_structure(&mut self, pane_id: PaneId) -> bool {
        if self.floating.remove(pane_id).is_some() {
            return true;
        }
        if !self.layout.pane_ids().contains(&pane_id) {
            return false;
        }
        if self.layout.pane_count() > 1 {
            let next_root = self.promoted_root_if_needed(pane_id);
            self.layout.close_pane(pane_id);
            if let Some(next_root) = next_root {
                self.root_pane = next_root;
            }
            return true;
        }
        let Some(promoted) = self.floating.top().map(|pane| pane.id) else {
            return false;
        };
        self.floating.remove(promoted);
        self.layout = TileLayout::from_saved(Node::Pane(promoted), promoted);
        self.root_pane = promoted;
        tracing::info!(
            closed = pane_id.raw(),
            promoted = promoted.raw(),
            "promoted floating pane after last tiled pane closed"
        );
        true
    }

    fn promoted_root_if_needed(&self, closing: PaneId) -> Option<PaneId> {
        if self.root_pane != closing {
            return None;
        }
        self.layout.pane_ids().into_iter().find(|id| *id != closing)
    }

    /// The pane that receives keyboard input: the top floating pane while the
    /// floating layer is shown, otherwise the focused tiled pane.
    pub fn focused_pane(&self) -> PaneId {
        self.floating
            .focused_pane()
            .unwrap_or_else(|| self.layout.focused())
    }

    pub fn is_floating(&self, pane_id: PaneId) -> bool {
        self.floating.contains(pane_id)
    }

    /// Every pane of the tab: tiled panes in layout order, then floating panes bottom to top.
    pub fn pane_ids(&self) -> Vec<PaneId> {
        let mut ids = self.layout.pane_ids();
        ids.extend(self.floating.panes().iter().map(|pane| pane.id));
        ids
    }

    pub fn pane_count(&self) -> usize {
        self.layout.pane_count() + self.floating.len()
    }

    /// Whether a viewer of this tab currently sees `pane_id` on screen.
    pub fn pane_is_visible(&self, pane_id: PaneId) -> bool {
        if !self.panes.contains_key(&pane_id) {
            return false;
        }
        let focused = self.focused_pane();
        if self.zoomed && self.floating.contains(focused) {
            return pane_id == focused;
        }
        if self.floating.contains(pane_id) {
            return self.floating.is_rendered(pane_id);
        }
        !self.zoomed || pane_id == focused
    }

    /// Move keyboard focus to `pane_id`. Focusing a floating pane raises it and
    /// shows the floating layer; focusing a tiled pane hides unpinned floating panes.
    pub fn focus_pane(&mut self, pane_id: PaneId) -> bool {
        if self.floating.focus(pane_id) {
            return true;
        }
        if !self.layout.pane_ids().contains(&pane_id) {
            return false;
        }
        self.layout.focus_pane(pane_id);
        self.floating.hide();
        true
    }

    /// Show or hide the floating layer. Hiding it while a floating pane is
    /// zoomed also ends the zoom, so the tiled pane does not appear zoomed.
    pub(crate) fn set_floating_visible(&mut self, visible: bool) -> bool {
        let was_visible = self.floating.is_visible();
        if visible {
            self.floating.show();
        } else {
            if self.zoomed && self.floating.focused_pane().is_some() {
                self.zoomed = false;
            }
            self.floating.hide();
        }
        was_visible != self.floating.is_visible()
    }

    /// Turn a tiled pane into the top floating pane. The tab must keep at
    /// least one tiled pane, so its last tiled pane cannot float.
    pub(crate) fn float_pane(&mut self, pane_id: PaneId) -> bool {
        if self.floating.contains(pane_id)
            || self.layout.pane_count() <= 1
            || !self.layout.pane_ids().contains(&pane_id)
        {
            return false;
        }
        let next_root = self.promoted_root_if_needed(pane_id);
        if !self.layout.close_pane(pane_id) {
            return false;
        }
        if let Some(next_root) = next_root {
            self.root_pane = next_root;
        }
        let rect = self.floating.next_rect();
        self.floating.insert(
            FloatingPane {
                id: pane_id,
                rect,
                pinned: false,
            },
            true,
        );
        self.zoomed = false;
        true
    }

    /// Put a floating pane back into the split tree next to the focused tiled
    /// pane and focus it there.
    pub(crate) fn embed_pane(&mut self, pane_id: PaneId) -> bool {
        if !self.floating.contains(pane_id) {
            return false;
        }
        let target = self.layout.focused();
        if !self
            .layout
            .insert_pane_near(target, pane_id, Direction::Horizontal, 0.5, true)
        {
            return false;
        }
        self.floating.remove(pane_id);
        self.floating.hide();
        self.zoomed = false;
        true
    }

    pub fn terminal_id(&self, pane_id: PaneId) -> Option<&TerminalId> {
        self.panes
            .get(&pane_id)
            .map(|pane| &pane.attached_terminal_id)
    }

    pub fn cwd_for_pane(
        &self,
        pane_id: PaneId,
        terminals: &HashMap<TerminalId, TerminalState>,
        terminal_runtimes: &TerminalRuntimeRegistry,
    ) -> Option<PathBuf> {
        let terminal_id = self.terminal_id(pane_id)?;
        terminal_runtimes
            .get(terminal_id)
            .and_then(|rt| rt.cwd())
            .or_else(|| {
                terminals
                    .get(terminal_id)
                    .map(|terminal| terminal.cwd.clone())
            })
    }

    pub fn foreground_cwd_for_pane(
        &self,
        pane_id: PaneId,
        terminal_runtimes: &TerminalRuntimeRegistry,
    ) -> Option<PathBuf> {
        let terminal_id = self.terminal_id(pane_id)?;
        terminal_runtimes
            .get(terminal_id)
            .and_then(|rt| rt.foreground_cwd())
    }
}
