use std::{collections::BTreeMap, fmt::Display, ops::Deref};

use niri_ipc::{Event, Window as NiriWindow, WindowLayout, Workspace};

/// The toplevel window set within Niri, updated via the Niri event stream.
#[derive(Debug)]
pub struct WindowSet(Option<Inner>);

impl WindowSet {
    /// Creates a new window set.
    pub fn new() -> Self {
        Self(None)
    }

    /// Updates the window set based on the given [`niri_ipc::Event`].
    #[tracing::instrument(level = "TRACE", skip(self))]
    pub fn with_event(&mut self, event: Event, only_current_workspace: bool) -> Option<Snapshot> {
        // This is mildly annoying, because Niri actually has the same state within it and could
        // easily send it on each event, but we have to replicate Niri's own logic and hope we get
        // it right.
        match event {
            Event::WindowsChanged { windows } => match self.0.take() {
                Some(Inner::WorkspacesOnly(workspaces)) => {
                    self.0 = Some(Inner::Ready(Niri::new(windows, workspaces)));
                }
                Some(Inner::WindowsOnly(_)) | None => {
                    self.0 = Some(Inner::WindowsOnly(windows));
                }
                Some(Inner::Ready(mut state)) => {
                    state.replace_windows(windows);
                    self.0 = Some(Inner::Ready(state));
                }
            },
            Event::WorkspacesChanged { workspaces } => match self.0.take() {
                Some(Inner::WindowsOnly(windows)) => {
                    self.0 = Some(Inner::Ready(Niri::new(windows, workspaces)));
                }
                Some(Inner::WorkspacesOnly(_)) | None => {
                    self.0 = Some(Inner::WorkspacesOnly(workspaces));
                }
                Some(Inner::Ready(mut state)) => {
                    state.replace_workspaces(workspaces);
                    self.0 = Some(Inner::Ready(state));
                }
            },
            Event::WindowClosed { id } => {
                if let Some(Inner::Ready(state)) = &mut self.0 {
                    state.remove_window(id);
                } else {
                    tracing::warn!(%self, "unexpected state for WindowClosed event");
                }
            }
            Event::WindowOpenedOrChanged { window } => {
                if let Some(Inner::Ready(state)) = &mut self.0 {
                    state.upsert_window(window);
                } else {
                    tracing::warn!(%self, "unexpected state for WindowOpenedOrChanged event");
                }
            }
            Event::WindowFocusChanged { id } => {
                if let Some(Inner::Ready(state)) = &mut self.0 {
                    state.set_focus(id);
                } else {
                    tracing::warn!(%self, "unexpected state for WindowFocusChanged event");
                }
            }
            Event::WorkspaceActivated { id, .. } => {
                if let Some(Inner::Ready(state)) = &mut self.0 {
                    state.set_active_workspace(id)
                } else {
                    eprintln!("unexpected state {self:?} for WorkspaceActivated event");
                }
            }
            Event::WindowLayoutsChanged { changes } => {
                if let Some(Inner::Ready(state)) = &mut self.0 {
                    for (window_id, layout) in changes.into_iter() {
                        state.update_window_layout(window_id, layout);
                    }
                }
            }
            _ => {}
        }

        if let Some(Inner::Ready(state)) = &self.0 {
            Some(state.snapshot(only_current_workspace))
        } else {
            None
        }
    }
}

impl Display for WindowSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match &self.0 {
                Some(Inner::Ready(_)) => "ready",
                Some(Inner::WindowsOnly(_)) => "windows only",
                Some(Inner::WorkspacesOnly(_)) => "workspaces only",
                None => "uninitialised",
            }
        )
    }
}

/// The inner state machine as we establish a new event stream.
///
/// Niri guarantees that we will get [`niri_ipc::Event::WindowsChanged`] and
/// [`niri_ipc::Event::WorkspacesChanged`] events at the start of the stream before getting any
/// update events, but not which order they'll come in, so we have to handle that as we build up
/// the window set.
#[derive(Debug)]
enum Inner {
    WindowsOnly(Vec<NiriWindow>),
    WorkspacesOnly(Vec<Workspace>),
    Ready(Niri),
}

/// The Niri state, as best as we can reconstruct it based on the event stream.
#[derive(Debug)]
struct Niri {
    windows: BTreeMap<u64, NiriWindow>,
    workspaces: BTreeMap<u64, Workspace>,
}

impl Niri {
    fn new(windows: Vec<NiriWindow>, workspaces: Vec<Workspace>) -> Self {
        let mut niri = Niri {
            windows: Default::default(),
            workspaces: Default::default(),
        };

        niri.replace_workspaces(workspaces);
        niri.replace_windows(windows);

        niri
    }

    fn remove_window(&mut self, id: u64) {
        self.windows.remove(&id);
    }

    fn replace_windows(&mut self, windows: Vec<NiriWindow>) {
        self.windows = windows
            .into_iter()
            .map(|window| (window.id, window))
            .collect();
    }

    fn replace_workspaces(&mut self, workspaces: Vec<Workspace>) {
        self.workspaces = workspaces.into_iter().map(|ws| (ws.id, ws)).collect();
    }

    fn set_focus(&mut self, id: Option<u64>) {
        // We have to manually patch up the window is_focused values.
        for window in self.windows.values_mut() {
            window.is_focused = Some(window.id) == id;
        }
    }
    
    fn set_active_workspace(&mut self, id: u64) {
        let Some(active) = self.workspaces.get(&id) else {
            return;
        };
        let output = active.output.clone();
        for workspace in self.workspaces.values_mut() {
            if workspace.output == output {
                workspace.is_active = workspace.id == id;
            }
        }
    }

    fn update_window_layout(&mut self, window_id: u64, layout: WindowLayout) {
        if let Some(window) = self.windows.get_mut(&window_id) {
            window.layout = layout;
        } else {
            tracing::warn!(window_id, ?layout, "got window layout for unknown window");
        }
    }

    fn upsert_window(&mut self, window: NiriWindow) {
        // Ensure that we update other windows if the new window is focused.
        if window.is_focused {
            self.windows.values_mut().for_each(|window| {
                window.is_focused = false;
            })
        }

        self.windows.insert(window.id, window);
    }

    /// Create a snapshot of the current window state, ordered by workspace index.
    fn snapshot(&self, only_current_workspace: bool) -> Snapshot {
        struct WindowWorkspace<'a> {
            window: &'a NiriWindow,
            workspace: &'a Workspace,
        }

        let mut wws: Vec<_> = self
            .windows
            .values()
            .filter_map(|window| {
                if let Some(ws_id) = window.workspace_id {
                    if let Some(workspace) = self.workspaces.get(&ws_id) {
                        return if only_current_workspace && !workspace.is_active {
                            None
                        } else {
                            Some(WindowWorkspace { window, workspace })
                        };
                    }
                }
                None
            })
            .collect();
        wws.sort_by(|a, b| {
            // Compare by workspace ID first, then window position, then window ID as a last
            // fallback.
            a.workspace
                .idx
                .cmp(&b.workspace.idx)
                .then_with(|| {
                    let a_pos = a.window.layout.pos_in_scrolling_layout.unwrap_or_default();
                    let b_pos = b.window.layout.pos_in_scrolling_layout.unwrap_or_default();

                    // Compare by column index, then tile index within the column.
                    a_pos.0.cmp(&b_pos.0).then_with(|| a_pos.1.cmp(&b_pos.1))
                })
                .then_with(|| a.window.id.cmp(&b.window.id))
        });

        wws.into_iter()
            .map(|ww| Window {
                window: ww.window.clone(),
                output: ww.workspace.output.clone(),
            })
            .collect()
    }
}

/// A snapshot of current toplevel windows, ordered by workspace index.
pub type Snapshot = Vec<Window>;

#[derive(Debug, Clone)]
pub struct Window {
    window: NiriWindow,
    output: Option<String>,
}

impl Window {
    pub fn output(&self) -> Option<&str> {
        self.output.as_deref()
    }
}

impl Deref for Window {
    type Target = NiriWindow;

    fn deref(&self) -> &Self::Target {
        &self.window
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workspace(id: u64, output: &str, active: bool) -> Workspace {
        Workspace {
            id,
            idx: id as u8,
            name: None,
            output: Some(output.into()),
            is_urgent: false,
            is_active: active,
            is_focused: false,
            active_window_id: None,
        }
    }

    fn window(id: u64) -> NiriWindow {
        NiriWindow {
            id,
            workspace_id: Some(id),
            title: None,
            app_id: None,
            pid: None,
            is_focused: false,
            is_floating: false,
            is_urgent: false,
            focus_timestamp: None,
            layout: WindowLayout {
                pos_in_scrolling_layout: None,
                tile_size: (1., 1.),
                window_size: (1, 1),
                tile_pos_in_workspace_view: None,
                window_offset_in_tile: (0., 0.),
            },
        }
    }

    fn ids(snapshot: Snapshot) -> Vec<u64> {
        snapshot.iter().map(|w| w.id).collect()
    }

    #[test]
    fn activation_only_changes_the_target_output() {
        let mut set = WindowSet::new();
        let windows = Event::WindowsChanged {
            windows: vec![window(1), window(2), window(3)],
        };
        let workspaces = Event::WorkspacesChanged {
            workspaces: vec![
                workspace(1, "A", true),
                workspace(2, "A", false),
                workspace(3, "B", true),
            ],
        };
        set.with_event(windows, true);
        assert_eq!(ids(set.with_event(workspaces, true).unwrap()), [1, 3]);

        let mut activate = |id, filter| {
            let event = Event::WorkspaceActivated { id, focused: false };
            ids(set.with_event(event, filter).unwrap())
        };
        assert_eq!(activate(2, true), [2, 3]);
        assert_eq!(activate(1, false), [1, 2, 3]);
    }

    #[test]
    fn switching_to_an_empty_workspace_and_back() {
        let mut set = WindowSet::new();
        let workspaces = Event::WorkspacesChanged {
            workspaces: vec![workspace(1, "A", true), workspace(2, "A", false)],
        };
        let windows = Event::WindowsChanged {
            windows: vec![window(1)],
        };
        set.with_event(workspaces, true);
        set.with_event(windows, true);
        let mut activate = |id| {
            let event = Event::WorkspaceActivated { id, focused: true };
            ids(set.with_event(event, true).unwrap())
        };
        assert!(activate(2).is_empty());
        assert_eq!(activate(1), [1]);
    }
}
