//! Application state and input handling.

use crate::contexts;
use crate::docker::{self, Item, StatsSample, View};
use crate::mark;
use bollard::Docker;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use futures::StreamExt;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use tokio::sync::mpsc::UnboundedSender;
use tokio::task::AbortHandle;

const LOG_CAP: usize = 5000;
/// columns moved per ←/→ press
const HSTEP: usize = 8;

/// The tab order for h/l navigation and the header tab bar.
pub const TABS: [View; 9] = [
    View::Containers,
    View::Compose,
    View::Services,
    View::Stacks,
    View::Nodes,
    View::Images,
    View::Volumes,
    View::Networks,
    View::Contexts,
];

/// Turn a raw bollard/transport error into an actionable one-liner.
fn humanize_error(e: &str) -> String {
    if e.contains("permission denied") && e.contains("docker.sock") {
        format!("{e}  — 远程用户无 docker socket 权限,请将其加入 docker 组")
    } else if e.contains("raw stream connection") || e.contains("SendRequest") || e.contains("Connect") {
        format!(
            "{e}  — SSH 到该 context 失败(确认 `ssh`/`docker --context` 可用; \
             若 ~/.ssh/config 有 ControlMaster yes,d9cker 会自动兼容)"
        )
    } else {
        e.to_string()
    }
}

/// The one way a connection failure becomes user-visible text.
fn conn_warning(name: &str, err: &str) -> String {
    format!("⚠ context '{name}': {err}")
}

/// Parse a human size like "119.3MB" / "6379" into a byte count for sorting.
fn parse_size(s: &str) -> Option<f64> {
    let s = s.trim();
    let end = s
        .char_indices()
        .find(|(_, c)| c.is_ascii_alphabetic())
        .map(|(i, _)| i)
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(end);
    let num: f64 = num.trim().parse().ok()?;
    let mult = match unit.trim().to_ascii_uppercase().as_str() {
        "" | "B" => 1.0,
        "KB" | "K" | "KIB" => 1024.0,
        "MB" | "M" | "MIB" => 1024f64.powi(2),
        "GB" | "G" | "GIB" => 1024f64.powi(3),
        "TB" | "T" | "TIB" => 1024f64.powi(4),
        _ => return None,
    };
    Some(num * mult)
}

/// Smart cell comparison: size-aware, then numeric, then case-insensitive text.
fn cmp_cells(a: &str, b: &str) -> Ordering {
    if let (Some(x), Some(y)) = (parse_size(a), parse_size(b)) {
        return x.partial_cmp(&y).unwrap_or(Ordering::Equal);
    }
    a.to_lowercase().cmp(&b.to_lowercase())
}

/// Messages flowing from background tasks back into the UI loop.
#[derive(Debug)]
pub enum Msg {
    Data {
        view: View,
        arg: String,
        items: Vec<Item>,
    },
    Meta {
        swarm: String,
        compose: usize,
    },
    LogLine(String),
    LogEnded,
    Stats(StatsSample),
    VolumeSizes(HashMap<String, i64>),
    Inspect(String),
    Error(String),
    Info(String),
    /// status-line update without a list refresh (batch progress ticks)
    Status(String),
    BatchDone {
        verb: String,
        summary: String,
        remove_marks: Vec<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Table,
    Peek,
    Logs,
    Inspect,
    Stats,
    Help,
}

/// A destructive action awaiting y/n confirmation.
pub enum PendingAction {
    Delete {
        view: View,
        id: String,
        label: String,
    },
    Batch {
        verb: String, // "delete" | "stop" | "restart" | "start" | "pull"
        view: View,
        targets: Vec<mark::Target>,
    },
    /// One compose project op behind a confirm (single `down`).
    ComposeRun {
        verb: String,
        project: String,
        files: Vec<String>,
    },
    /// Marked compose projects (m/M/U/T) behind one confirm.
    ComposeBatch {
        verb: String, // "up" | "down" | "stop" | "start" | "restart" | "pull"
        targets: Vec<ComposeTarget>,
    },
    PruneImages,
    /// ≈ `docker system prune -a` (no volumes).
    SystemPrune,
}

/// One marked compose project: the project label plus the config files
/// recorded on its containers (needed to re-run `compose` against it).
pub struct ComposeTarget {
    pub project: String,
    pub files: Vec<String>,
}

pub struct Confirm {
    pub prompt: String,
    pub action: PendingAction,
}

pub struct App {
    pub tx: UnboundedSender<Msg>,
    /// None while disconnected (startup connect failed); the TUI then only
    /// offers the Contexts view until Enter reconnects.
    /// Invariant: `conn_error.is_some() ⟺ docker.is_none()`.
    pub docker: Option<Docker>,
    /// Full `⚠ …` status line while `docker == None` (see the invariant on
    /// `docker`), kept so periodic refresh can re-show it instead of
    /// clearing the footer.
    pub conn_error: Option<String>,
    pub should_quit: bool,

    pub context: String,
    pub swarm: String,
    pub compose_projects: usize,

    pub view: View,
    pub items: Vec<Item>,
    pub marked: HashSet<String>,
    pub selected: usize,
    pub loading: bool,

    pub mode: Mode,
    pub prev_mode: Mode,
    pub status: String,

    pub filter: String,
    pub filtering: bool,
    pub command: String,
    pub commanding: bool,
    pub confirm: Option<Confirm>,

    pub drill_service: String,
    pub drill_stack: String,
    prev_view: View,

    /// visible content rows, refreshed each frame from the terminal size
    pub page_size: usize,
    /// index of the first visible row — keeps the selection on screen
    pub voffset: usize,
    pub hscroll: usize,
    pub sort_col: Option<usize>,
    pub sort_desc: bool,
    /// Containers view: include exited/stopped (docker ps -a) or running only.
    pub show_all: bool,
    vol_sizes: HashMap<String, i64>,

    pub logs: Vec<String>,
    pub log_title: String,
    pub log_follow: bool,
    pub log_scroll: usize, // scrollback lines from the bottom; 0 == pinned
    pub log_filter: String,
    pub log_searching: bool,
    pub log_wrap: bool,
    log_task: Option<AbortHandle>,

    pub inspect_lines: Vec<String>,
    pub inspect_title: String,
    pub inspect_scroll: usize,

    pub stats: Option<StatsSample>,
    pub stats_title: String,
    stats_task: Option<AbortHandle>,

    pending_exec: Option<String>,
    pending_attach: Option<String>,
    pending_edit: Option<(String, String)>, // (engine host, file path)
}

impl App {
    pub async fn new(tx: UnboundedSender<Msg>, context: String) -> anyhow::Result<Self> {
        // A failed connect no longer aborts startup: enter the disconnected
        // state (Contexts view + ⚠ status) and let the user switch/retry.
        let (docker, conn_error) =
            match contexts::resolve_host(&context).and_then(|host| docker::connect(&host)) {
                Ok(d) => (Some(d), None),
                Err(e) => (None, Some(conn_warning(&context, &e.to_string()))),
            };
        let disconnected = conn_error.is_some();
        let status = conn_error.clone().unwrap_or_else(|| "Loading…".into());
        Ok(App {
            tx,
            docker,
            conn_error,
            should_quit: false,
            context,
            swarm: String::new(),
            compose_projects: 0,
            view: if disconnected { View::Contexts } else { View::Containers },
            items: Vec::new(),
            marked: HashSet::new(),
            selected: 0,
            loading: !disconnected,
            mode: Mode::Table,
            prev_mode: Mode::Table,
            status,
            filter: String::new(),
            filtering: false,
            command: String::new(),
            commanding: false,
            confirm: None,
            drill_service: String::new(),
            drill_stack: String::new(),
            prev_view: View::Containers,
            page_size: 20,
            voffset: 0,
            hscroll: 0,
            sort_col: None,
            sort_desc: false,
            show_all: false,
            vol_sizes: HashMap::new(),
            logs: Vec::new(),
            log_title: String::new(),
            log_follow: true,
            log_scroll: 0,
            log_filter: String::new(),
            log_searching: false,
            log_wrap: false,
            log_task: None,
            inspect_lines: Vec::new(),
            inspect_title: String::new(),
            inspect_scroll: 0,
            stats: None,
            stats_title: String::new(),
            stats_task: None,
            pending_exec: None,
            pending_attach: None,
            pending_edit: None,
        })
    }

    // ---- data plumbing -------------------------------------------------

    fn fetch_arg(&self) -> String {
        match self.view {
            View::Contexts => self.context.clone(),
            View::ServiceTasks => self.drill_service.clone(),
            View::StackTasks => self.drill_stack.clone(),
            View::Containers if self.show_all => "all".to_string(),
            _ => String::new(),
        }
    }

    fn half_page(&self) -> usize {
        (self.page_size / 2).max(1)
    }

    /// Scroll the window just enough that the selected row stays visible.
    fn ensure_visible(&mut self) {
        let h = self.page_size.max(1);
        if self.selected < self.voffset {
            self.voffset = self.selected;
        } else if self.selected >= self.voffset + h {
            self.voffset = self.selected + 1 - h;
        }
    }

    /// Disconnect-warning footer text: the stored connect error, or (if the
    /// invariant `conn_error.is_some() ⟺ docker.is_none()` is ever violated)
    /// a generic hint.
    fn conn_status_text(&self) -> String {
        self.conn_error
            .clone()
            .unwrap_or_else(|| "⚠ not connected — Enter on a context to connect".into())
    }

    /// Show the disconnect warning in the footer.
    fn set_conn_status(&mut self) {
        self.status = self.conn_status_text();
    }

    /// Clone the live connection, or (while disconnected) set the warning
    /// status and return None. All daemon-touching verbs go through this.
    fn docker_or_warn(&mut self) -> Option<Docker> {
        match &self.docker {
            Some(d) => Some(d.clone()),
            None => {
                self.set_conn_status();
                None
            }
        }
    }

    pub fn refresh(&mut self) {
        self.loading = true;
        let tx = self.tx.clone();
        let Some(docker) = self.docker.clone() else {
            self.refresh_disconnected();
            return;
        };
        let view = self.view;
        let arg = self.fetch_arg();
        tokio::spawn(async move {
            let msg = match docker::list(&docker, view, &arg).await {
                Ok(items) => Msg::Data { view, arg, items },
                Err(e) => Msg::Error(format!("{}: {}", view.title(), e)),
            };
            let _ = tx.send(msg);
        });
    }

    /// `docker == None` branch of refresh: the Contexts table is read from
    /// disk, everything else just re-shows the stored connect error.
    fn refresh_disconnected(&mut self) {
        self.loading = false;
        if self.view == View::Contexts {
            let arg = self.fetch_arg();
            let _ = self.tx.send(Msg::Data {
                view: View::Contexts,
                arg: arg.clone(),
                items: docker::list_contexts(&arg),
            });
            return;
        }
        self.set_conn_status();
    }

    pub fn refresh_meta(&self) {
        let tx = self.tx.clone();
        let Some(docker) = self.docker.clone() else { return };
        tokio::spawn(async move {
            let swarm = docker::swarm_state(&docker).await;
            let compose = docker::compose_count(&docker).await;
            let _ = tx.send(Msg::Meta { swarm, compose });
        });
    }

    fn fetch_volume_sizes(&self) {
        let tx = self.tx.clone();
        let Some(docker) = self.docker.clone() else { return };
        tokio::spawn(async move {
            let sizes = docker::volume_sizes(&docker).await;
            let _ = tx.send(Msg::VolumeSizes(sizes));
        });
    }

    /// Overlay cached df sizes onto the Volumes SIZE column (index 2).
    fn apply_volume_sizes(&mut self) {
        if self.view != View::Volumes {
            return;
        }
        for it in &mut self.items {
            if let Some(cell) = it.cells.get_mut(2) {
                *cell = match self.vol_sizes.get(&it.name) {
                    Some(s) if *s >= 0 => docker::human_size(*s),
                    _ => "?".to_string(),
                };
            }
        }
    }

    pub fn on_msg(&mut self, msg: Msg) {
        match msg {
            Msg::Data { view, arg, items } => {
                let fresh = view == self.view && arg == self.fetch_arg();
                if fresh {
                    // remember the highlighted resource so the cursor doesn't
                    // jump when the list is replaced by a refresh
                    let sel_id = self.selected_item().map(|it| it.id.clone());
                    self.items = items;
                    mark::retain_existing(&mut self.marked, &self.items);
                    self.loading = false;
                    if self.view == View::Volumes {
                        self.apply_volume_sizes();
                    }
                    match sel_id {
                        Some(id) => {
                            let vis = self.visible_indices();
                            self.selected = vis
                                .iter()
                                .position(|&i| self.items[i].id == id)
                                .unwrap_or_else(|| self.selected.min(vis.len().saturating_sub(1)));
                            self.snap_off_header();
                            self.ensure_visible();
                        }
                        None => self.clamp_selection(),
                    }
                    // Clear stale status so the footer falls back to key
                    // hints — but keep the connect warning while disconnected.
                    self.status = self.conn_error.clone().unwrap_or_default();
                }
            }
            Msg::Meta { swarm, compose } => {
                self.swarm = swarm;
                self.compose_projects = compose;
                if self.compose_projects == 0 && self.view == View::Compose {
                    self.switch_view(View::Containers);
                }
                // context has no swarm: don't strand the user on a swarm-only view
                if self.swarm != "active"
                    && matches!(
                        self.view,
                        View::Services
                            | View::Nodes
                            | View::ServiceTasks
                            | View::Stacks
                            | View::StackTasks
                    )
                {
                    self.switch_view(View::Containers);
                }
            }
            Msg::LogLine(chunk) => {
                for line in chunk.split('\n') {
                    self.logs.push(line.to_string());
                }
                if self.logs.len() > LOG_CAP {
                    let drop = self.logs.len() - LOG_CAP;
                    self.logs.drain(0..drop);
                }
                if self.log_follow {
                    self.log_scroll = 0;
                }
            }
            Msg::LogEnded => {
                if self.mode == Mode::Logs {
                    self.status = "— log stream ended —".into();
                }
            }
            Msg::Stats(sample) => {
                if self.mode == Mode::Stats {
                    self.stats = Some(sample);
                }
            }
            Msg::VolumeSizes(sizes) => {
                self.vol_sizes = sizes;
                self.apply_volume_sizes();
                self.status = format!("volume sizes updated ({})", self.vol_sizes.len());
            }
            Msg::Inspect(text) => {
                self.inspect_lines = text.lines().map(|l| l.to_string()).collect();
            }
            Msg::Error(e) => {
                self.loading = false;
                let status = format!("⚠ {}", humanize_error(&e));
                if status != self.status {
                    self.status = status;
                }
            }
            Msg::Info(m) => {
                self.status = m;
                if self.mode == Mode::Table {
                    self.refresh();
                }
            }
            Msg::Status(m) => self.status = m,
            Msg::BatchDone {
                verb,
                summary,
                remove_marks,
            } => {
                // delete: drop succeeded ids; lifecycle leaves marks alone
                if verb == "delete" {
                    for id in remove_marks {
                        self.marked.remove(&id);
                    }
                }
                self.status = summary;
                self.refresh();
                // stopping containers/down-ing projects changes the meta
                // picture too (Compose tab visibility, swarm tabs)
                self.refresh_meta();
            }
        }
    }

    // ---- selection -----------------------------------------------------

    pub fn visible_indices(&self) -> Vec<usize> {
        let mut idx: Vec<usize> = if self.filter.is_empty() {
            (0..self.items.len()).collect()
        } else {
            let needle = self.filter.to_lowercase();
            self.items
                .iter()
                .enumerate()
                .filter(|(_, it)| it.cells.iter().any(|c| c.to_lowercase().contains(&needle)))
                .map(|(i, _)| i)
                .collect()
        };
        if let Some(col) = self.sort_col {
            idx.sort_by(|&i, &j| {
                let a = self.items[i]
                    .cells
                    .get(col)
                    .map(String::as_str)
                    .unwrap_or("");
                let b = self.items[j]
                    .cells
                    .get(col)
                    .map(String::as_str)
                    .unwrap_or("");
                let ord = cmp_cells(a, b);
                if self.sort_desc {
                    ord.reverse()
                } else {
                    ord
                }
            });
        }
        idx
    }

    fn clamp_selection(&mut self) {
        let n = self.visible_indices().len();
        if n == 0 {
            self.selected = 0;
        } else if self.selected >= n {
            self.selected = n - 1;
        }
        let max_off = n.saturating_sub(self.page_size.max(1));
        self.voffset = self.voffset.min(max_off);
        self.snap_off_header();
        self.ensure_visible();
    }

    pub fn selected_item(&self) -> Option<&Item> {
        self.visible_indices()
            .get(self.selected)
            .and_then(|&i| self.items.get(i))
    }

    fn move_sel(&mut self, delta: isize) {
        let vis = self.visible_indices();
        let n = vis.len();
        if n == 0 {
            return;
        }
        let dir = if delta >= 0 { 1 } else { -1 };
        let mut pos = (self.selected as isize + delta).clamp(0, n as isize - 1);
        // step over non-selectable group headers in the direction of travel
        let is_hdr = |p: isize| self.items[vis[p as usize]].header;
        while (0..n as isize).contains(&pos) && is_hdr(pos) {
            pos += dir;
        }
        if !(0..n as isize).contains(&pos) {
            // ran off the edge onto headers — back off the other way
            pos = (self.selected as isize + delta).clamp(0, n as isize - 1);
            while (0..n as isize).contains(&pos) && is_hdr(pos) {
                pos -= dir;
            }
        }
        if (0..n as isize).contains(&pos) {
            self.selected = pos as usize;
            self.ensure_visible();
        }
    }

    /// Move `selected` off a group-header row (headers aren't selectable):
    /// search forward from the current row, then backward.
    fn snap_off_header(&mut self) {
        let vis = self.visible_indices();
        let n = vis.len();
        if n == 0 {
            return;
        }
        let start = self.selected.min(n - 1);
        if !self.items[vis[start]].header {
            self.selected = start;
            return;
        }
        for (p, &i) in vis.iter().enumerate().skip(start) {
            if !self.items[i].header {
                self.selected = p;
                return;
            }
        }
        for (p, &i) in vis.iter().enumerate().take(start).rev() {
            if !self.items[i].header {
                self.selected = p;
                return;
            }
        }
    }

    fn visible_markable_ids(&self) -> Vec<String> {
        let vis = self.visible_indices();
        mark::ids_at(&self.items, &vis)
    }

    fn toggle_mark_selected(&mut self) {
        let Some(it) = self.selected_item() else { return };
        if it.header {
            return;
        }
        let id = it.id.clone();
        mark::toggle_mark(&mut self.marked, &id);
        self.move_sel(1);
    }

    fn mark_all_visible(&mut self) {
        let ids = self.visible_markable_ids();
        mark::mark_ids(&mut self.marked, ids);
    }

    fn unmark_all(&mut self) {
        self.marked.clear();
    }

    fn invert_visible_marks(&mut self) {
        let ids = self.visible_markable_ids();
        mark::invert_marks(&mut self.marked, ids);
    }

    // ---- navigation ----------------------------------------------------

    pub fn switch_view(&mut self, view: View) {
        self.view = view;
        self.marked.clear();
        self.selected = 0;
        self.items.clear();
        self.filter.clear();
        self.filtering = false;
        self.sort_col = None;
        self.sort_desc = false;
        self.hscroll = 0;
        self.voffset = 0;
        self.refresh();
        if view == View::Volumes && self.vol_sizes.is_empty() {
            self.fetch_volume_sizes();
        }
    }

    fn drill_into_service(&mut self) {
        if let Some(it) = self.selected_item() {
            self.drill_service = it.name.clone();
            self.prev_view = self.view;
            self.view = View::ServiceTasks;
            self.marked.clear();
            self.selected = 0;
            self.items.clear();
            self.filter.clear();
            self.filtering = false;
            self.sort_col = None;
            self.sort_desc = false;
            self.status = format!("tasks of {}", self.drill_service);
            self.refresh();
        }
    }

    /// Drill from a stack into the services that make it up
    /// (`docker stack services <name>`).
    fn drill_into_stack(&mut self) {
        if let Some(it) = self.selected_item() {
            self.drill_stack = it.name.clone();
            self.prev_view = self.view;
            self.view = View::StackTasks;
            self.marked.clear();
            self.selected = 0;
            self.items.clear();
            self.filter.clear();
            self.filtering = false;
            self.sort_col = None;
            self.sort_desc = false;
            self.status = format!("services of {}", self.drill_stack);
            self.refresh();
        }
    }

    /// Jump from a compose project to the containers that belong to it.
    fn open_compose_project(&mut self) {
        let Some(it) = self.selected_item() else {
            return;
        };
        let proj = it.name.clone();
        self.view = View::Containers;
        self.marked.clear();
        self.selected = 0;
        self.items.clear();
        self.sort_col = None;
        self.sort_desc = false;
        self.filtering = false;
        self.filter = proj.clone();
        self.show_all = true; // a project's stopped containers matter too
        self.refresh();
        self.status = format!("compose project: {proj}");
    }

    fn switch_context(&mut self) {
        let Some(it) = self.selected_item() else {
            return;
        };
        let name = it.name.clone();
        match contexts::resolve_host(&name).and_then(|h| docker::connect(&h)) {
            Ok(d) => {
                self.docker = Some(d);
                self.conn_error = None;
                self.context = name.clone();
                self.swarm.clear();
                self.vol_sizes.clear();
                if let Err(e) = contexts::save_last_context(&name) {
                    self.status = format!("switched to '{name}' (persist failed: {e})");
                } else {
                    self.status = format!("switched to context '{name}'");
                }
                self.refresh_meta();
                self.switch_view(View::Containers);
            }
            Err(e) => {
                let msg = conn_warning(&name, &e.to_string());
                // While already disconnected, keep the freshest error so the
                // periodic refresh re-shows the last attempted context; while
                // connected the old context still works, so conn_error stays
                // None (invariant: conn_error.is_some() ⟺ docker.is_none()).
                if self.docker.is_none() {
                    self.conn_error = Some(msg.clone());
                }
                self.status = msg;
            }
        }
    }

    // ---- logs ----------------------------------------------------------

    fn start_logs(&mut self) {
        if !matches!(
            self.view,
            View::Containers | View::Services | View::ServiceTasks | View::StackTasks
        ) {
            self.status = "logs: select a container or service".into();
            return;
        }
        let Some(it) = self.selected_item() else {
            return;
        };
        let id = it.id.clone();
        let title = it.name.clone();
        let Some(docker) = self.docker_or_warn() else {
            return;
        };
        let stream = docker::log_stream(&docker, self.view, &id, 500);
        self.open_logs(title, stream);
    }

    /// Follow the merged logs of every container in the selected compose
    /// project — the native stand-in for `docker compose logs -f` (the
    /// project is just a container label, so fan out and merge client-side).
    fn start_compose_logs(&mut self) {
        if self.view != View::Compose {
            self.status = "L: only in Compose (logs)".into();
            return;
        }
        let Some(it) = self.selected_item() else {
            return;
        };
        let project = it.id.clone();
        let Some(docker) = self.docker_or_warn() else {
            return;
        };
        let stream = docker::compose_log_stream(&docker, &project, 500);
        self.open_logs(format!("compose:{project}"), stream);
    }

    /// Common tail of both log entrypoints: abort any previous stream, reset
    /// the viewer, enter Logs mode, and forward lines into the app loop.
    fn open_logs(
        &mut self,
        title: String,
        mut stream: futures::stream::BoxStream<'static, String>,
    ) {
        self.stop_logs();
        self.logs.clear();
        self.log_scroll = 0;
        self.log_follow = true;
        self.log_filter.clear();
        self.log_searching = false;
        self.hscroll = 0;
        self.log_title = title;
        self.mode = Mode::Logs;

        let tx = self.tx.clone();
        let handle = tokio::spawn(async move {
            while let Some(line) = stream.next().await {
                if tx.send(Msg::LogLine(line)).is_err() {
                    return;
                }
            }
            let _ = tx.send(Msg::LogEnded);
        });
        self.log_task = Some(handle.abort_handle());
    }

    /// Log lines matching the active in-log search filter.
    pub fn filtered_logs(&self) -> Vec<&String> {
        if self.log_filter.is_empty() {
            self.logs.iter().collect()
        } else {
            let needle = self.log_filter.to_lowercase();
            self.logs
                .iter()
                .filter(|l| l.to_lowercase().contains(&needle))
                .collect()
        }
    }

    fn save_logs(&mut self) {
        let name: String = self
            .log_title
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let base = if name.is_empty() {
            "logs".to_string()
        } else {
            name
        };
        let path = format!("d9cker-{base}.log");
        match std::fs::write(&path, self.logs.join("\n")) {
            Ok(()) => self.status = format!("saved {} lines -> {}", self.logs.len(), path),
            Err(e) => self.status = format!("⚠ save: {e}"),
        }
    }

    fn stop_logs(&mut self) {
        if let Some(h) = self.log_task.take() {
            h.abort();
        }
    }

    // ---- live stats ----------------------------------------------------

    fn start_stats(&mut self) {
        if self.view != View::Containers {
            self.status = "stats: only for containers".into();
            return;
        }
        let Some(it) = self.selected_item() else {
            return;
        };
        let id = it.id.clone();
        let title = it.name.clone();
        let Some(docker) = self.docker_or_warn() else {
            return;
        };
        let mut stream = docker::stats_stream(&docker, &id);

        self.stats = None;
        self.stats_title = title;
        self.mode = Mode::Stats;

        let tx = self.tx.clone();
        let handle = tokio::spawn(async move {
            while let Some(sample) = stream.next().await {
                if tx.send(Msg::Stats(sample)).is_err() {
                    return;
                }
            }
        });
        self.stats_task = Some(handle.abort_handle());
    }

    fn stop_stats(&mut self) {
        if let Some(h) = self.stats_task.take() {
            h.abort();
        }
    }

    // ---- inspect -------------------------------------------------------

    fn start_inspect(&mut self) {
        if self.view == View::Compose {
            self.view_compose_file();
            return;
        }
        let Some(kind) = self.view.inspect_type() else {
            self.status = "inspect: not available here".into();
            return;
        };
        let (title, id) = match self.selected_item() {
            Some(it) => (it.name.clone(), it.id.clone()),
            None => return,
        };
        let Some(docker) = self.docker_or_warn() else {
            return;
        };
        self.inspect_lines = vec!["loading…".into()];
        self.inspect_title = title;
        self.inspect_scroll = 0;
        self.hscroll = 0;
        self.mode = Mode::Inspect;
        let tx = self.tx.clone();
        let kind = kind.to_string();
        tokio::spawn(async move {
            let msg = match docker::inspect(&docker, &kind, &id).await {
                Ok(text) => Msg::Inspect(text),
                Err(e) => Msg::Error(format!("inspect: {e}")),
            };
            let _ = tx.send(msg);
        });
    }

    // ---- compose file: view / edit -------------------------------------

    fn view_compose_file(&mut self) {
        let Some(path) = self.selected_compose_file() else {
            self.status = "no compose file recorded for this project".into();
            return;
        };
        let host = match contexts::resolve_host(&self.context) {
            Ok(h) => h,
            Err(e) => {
                self.status = format!("⚠ {e}");
                return;
            }
        };
        self.inspect_lines = vec!["loading…".into()];
        self.inspect_title = path.clone();
        self.inspect_scroll = 0;
        self.mode = Mode::Inspect;
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let msg = match contexts::read_file(&host, &path).await {
                Ok(text) => Msg::Inspect(text),
                Err(e) => Msg::Error(format!("read {path}: {e}")),
            };
            let _ = tx.send(msg);
        });
    }

    fn request_edit_compose(&mut self) {
        let Some(path) = self.selected_compose_file() else {
            self.status = "no compose file recorded for this project".into();
            return;
        };
        match contexts::resolve_host(&self.context) {
            Ok(host) => self.pending_edit = Some((host, path)),
            Err(e) => self.status = format!("⚠ {e}"),
        }
    }

    // ---- container lifecycle -------------------------------------------

    fn action(&mut self, verb: &str) {
        if self.view != View::Containers {
            self.status = format!("{verb}: only in Containers view");
            return;
        }
        if !self.marked.is_empty() && matches!(verb, "stop" | "start" | "restart") {
            let targets = mark::resolve_targets(&self.marked, &self.items);
            if targets.is_empty() {
                mark::retain_existing(&mut self.marked, &self.items);
                self.status = format!("{verb}: marked rows gone — marks cleared");
                return;
            }
            let n = targets.len();
            self.confirm = Some(Confirm {
                prompt: format!("{verb} {n} containers"),
                action: PendingAction::Batch {
                    verb: verb.to_string(),
                    view: self.view,
                    targets,
                },
            });
            return;
        }
        let Some(it) = self.selected_item() else {
            return;
        };
        self.run_action(verb.to_string(), it.id.clone(), it.name.clone());
    }

    fn run_action(&mut self, verb: String, id: String, label: String) {
        let Some(docker) = self.docker_or_warn() else {
            return;
        };
        self.status = format!("{verb} {label}…");
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let msg = match docker::container_action(&docker, &verb, &id).await {
                Ok(()) => Msg::Info(format!("{verb} {label} ✓")),
                Err(e) => Msg::Error(format!("{verb} {label}: {e}")),
            };
            let _ = tx.send(msg);
        });
    }

    // ---- delete / scale / prune ----------------------------------------

    fn delete_selected(&mut self) {
        let noun = match self.view {
            View::Containers => "container",
            View::Images => "image",
            View::Volumes => "volume",
            View::Networks => "network",
            _ => {
                self.status = "delete: not available here".into();
                return;
            }
        };
        if !self.marked.is_empty() {
            let targets = mark::resolve_targets(&self.marked, &self.items);
            if targets.is_empty() {
                mark::retain_existing(&mut self.marked, &self.items);
                self.status = "delete: marked rows gone — marks cleared".into();
                return;
            }
            let n = targets.len();
            let plural = if n == 1 {
                noun
            } else {
                match noun {
                    "container" => "containers",
                    "image" => "images",
                    "volume" => "volumes",
                    "network" => "networks",
                    other => other,
                }
            };
            self.confirm = Some(Confirm {
                prompt: format!("remove {n} {plural}"),
                action: PendingAction::Batch {
                    verb: "delete".into(),
                    view: self.view,
                    targets,
                },
            });
            return;
        }
        let Some(it) = self.selected_item() else {
            return;
        };
        self.confirm = Some(Confirm {
            prompt: format!("remove {noun} '{}'", it.name),
            action: PendingAction::Delete {
                view: self.view,
                id: it.id.clone(),
                label: it.name.clone(),
            },
        });
    }

    fn run_delete(&mut self, view: View, id: String, label: String) {
        let Some(docker) = self.docker_or_warn() else {
            return;
        };
        self.status = format!("removing {label}…");
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let msg = match docker::delete(&docker, view, &id).await {
                Ok(()) => Msg::Info(format!("removed {label} ✓")),
                Err(e) => Msg::Error(format!("remove {label}: {e}")),
            };
            let _ = tx.send(msg);
        });
    }

    fn run_batch(&mut self, verb: String, view: View, targets: Vec<mark::Target>) {
        let n = targets.len();
        let Some(docker) = self.docker_or_warn() else {
            return;
        };
        self.status = format!("{verb} 0/{n}…");
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let mut ok = 0usize;
            let mut first_err: Option<String> = None;
            let mut succeeded_ids = Vec::new();
            for (i, t) in targets.iter().enumerate() {
                if verb == "pull" {
                    let _ = tx.send(Msg::Status(format!("pull {}/{n} {}…", i + 1, t.label)));
                }
                let res = if verb == "delete" {
                    docker::delete(&docker, view, &t.id).await
                } else if verb == "pull" {
                    docker::pull_image(&docker, &t.label).await.map(|_| ())
                } else {
                    docker::container_action(&docker, &verb, &t.id).await
                };
                match res {
                    Ok(()) => {
                        ok += 1;
                        succeeded_ids.push(t.id.clone());
                    }
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(format!("{}: {e}", t.label));
                        }
                    }
                }
            }
            let fail = n - ok;
            let summary = if fail == 0 {
                format!("{verb} {ok}/{n} ✓")
            } else {
                format!(
                    "{verb} {ok}/{n} ✓ ({fail} failed{})",
                    first_err
                        .as_ref()
                        .map(|e| format!(": {e}"))
                        .unwrap_or_default()
                )
            };
            let remove_marks = if verb == "delete" {
                succeeded_ids
            } else {
                Vec::new()
            };
            let _ = tx.send(Msg::BatchDone {
                verb,
                summary,
                remove_marks,
            });
        });
    }

    // ---- compose lifecycle (CLI fork, see docker::compose_action) -------

    /// Enter/stopped-project verbs for the Compose view. Marks non-empty →
    /// one confirm, then sequential CLI runs per project; otherwise the
    /// selected project (single `down` confirms, the rest run right away).
    fn compose_action(&mut self, verb: &str) {
        if self.view != View::Compose {
            self.status = format!("{verb}: only in Compose view");
            return;
        }
        if !self.marked.is_empty() {
            let targets: Vec<ComposeTarget> = self
                .items
                .iter()
                .filter(|it| self.marked.contains(&it.id))
                .map(|it| ComposeTarget {
                    project: it.id.clone(),
                    files: docker::compose_files(it),
                })
                .collect();
            if targets.is_empty() {
                mark::retain_existing(&mut self.marked, &self.items);
                self.status = format!("{verb}: marked rows gone — marks cleared");
                return;
            }
            if verb == "up" {
                // without a recorded file, compose would fall back to
                // ./compose.yaml in d9cker's cwd — refuse instead
                if let Some(t) = targets.iter().find(|t| t.files.is_empty()) {
                    self.status = format!("up: no compose file recorded for '{}'", t.project);
                    return;
                }
            }
            let n = targets.len();
            self.confirm = Some(Confirm {
                prompt: format!("{verb} {n} projects"),
                action: PendingAction::ComposeBatch {
                    verb: verb.to_string(),
                    targets,
                },
            });
            return;
        }
        let Some(it) = self.selected_item() else {
            return;
        };
        let files = docker::compose_files(it);
        let project = it.id.clone();
        if verb == "up" && files.is_empty() {
            self.status = format!("up: no compose file recorded for '{project}'");
            return;
        }
        if verb == "down" {
            self.confirm = Some(Confirm {
                prompt: format!("down '{project}'"),
                action: PendingAction::ComposeRun {
                    verb: "down".into(),
                    project,
                    files,
                },
            });
            return;
        }
        self.run_compose(verb.to_string(), project, files);
    }

    fn run_compose(&mut self, verb: String, project: String, files: Vec<String>) {
        if self.docker_or_warn().is_none() {
            return;
        }
        let host = match contexts::resolve_host(&self.context) {
            Ok(h) => h,
            Err(e) => {
                self.status = format!("⚠ {e}");
                return;
            }
        };
        let context = self.context.clone();
        self.status = format!("{verb} {project}…");
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let msg = match docker::compose_action(&context, &host, &verb, &project, &files).await
            {
                // BatchDone (not Info): it also triggers refresh_meta, so the
                // Compose tab hides itself once `down` empties the engine
                Ok(()) => {
                    let summary = format!("{verb} {project} ✓");
                    Msg::BatchDone {
                        verb,
                        summary,
                        remove_marks: Vec::new(),
                    }
                }
                Err(e) => Msg::Error(format!("{verb} {project}: {e}")),
            };
            let _ = tx.send(msg);
        });
    }

    fn run_compose_batch(&mut self, verb: String, targets: Vec<ComposeTarget>) {
        let n = targets.len();
        if self.docker_or_warn().is_none() {
            return;
        }
        let host = match contexts::resolve_host(&self.context) {
            Ok(h) => h,
            Err(e) => {
                self.status = format!("⚠ {e}");
                return;
            }
        };
        let context = self.context.clone();
        self.status = format!("{verb} 0/{n}…");
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let mut ok = 0usize;
            let mut first_err: Option<String> = None;
            for (i, t) in targets.iter().enumerate() {
                let _ = tx.send(Msg::Status(format!("{verb} {}/{n} {}…", i + 1, t.project)));
                match docker::compose_action(&context, &host, &verb, &t.project, &t.files).await {
                    Ok(()) => ok += 1,
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(format!("{}: {e}", t.project));
                        }
                    }
                }
            }
            let fail = n - ok;
            let summary = if fail == 0 {
                format!("{verb} {ok}/{n} ✓")
            } else {
                format!(
                    "{verb} {ok}/{n} ✓ ({fail} failed{})",
                    first_err
                        .as_ref()
                        .map(|e| format!(": {e}"))
                        .unwrap_or_default()
                )
            };
            let _ = tx.send(Msg::BatchDone {
                verb,
                summary,
                remove_marks: Vec::new(),
            });
        });
    }

    fn scale(&mut self, delta: i64) {
        if self.view != View::Services {
            self.status = "scale: only for services".into();
            return;
        }
        let Some(it) = self.selected_item() else {
            return;
        };
        let name = it.name.clone();
        let Some(docker) = self.docker_or_warn() else {
            return;
        };
        self.status = format!("scaling {name}…");
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let msg = match docker::scale_service(&docker, &name, delta).await {
                Ok(m) => Msg::Info(m),
                Err(e) => Msg::Error(format!("scale: {e}")),
            };
            let _ = tx.send(msg);
        });
    }

    fn request_prune(&mut self) {
        self.confirm = Some(Confirm {
            prompt: "prune all dangling images".into(),
            action: PendingAction::PruneImages,
        });
    }

    fn request_sysprune(&mut self) {
        self.confirm = Some(Confirm {
            prompt: "SYSTEM prune -a: unused containers/networks/images + build cache (NOT volumes)"
                .into(),
            action: PendingAction::SystemPrune,
        });
    }

    /// `:pull` — batch-pull marked images, or the current row if none marked.
    /// Downloads a fresh copy of repo:tag only; running containers keep the
    /// image they were created from until recreated.
    fn request_pull(&mut self) {
        if self.view != View::Images {
            self.status = "pull: only in Images view".into();
            return;
        }
        if !self.marked.is_empty() {
            let targets = mark::resolve_targets(&self.marked, &self.items);
            if targets.is_empty() {
                mark::retain_existing(&mut self.marked, &self.items);
                self.status = "pull: marked rows gone — marks cleared".into();
                return;
            }
            let n = targets.len();
            self.confirm = Some(Confirm {
                prompt: format!("pull {n} image(s)? (download only, containers unaffected)"),
                action: PendingAction::Batch {
                    verb: "pull".into(),
                    view: self.view,
                    targets,
                },
            });
            return;
        }
        let Some(it) = self.selected_item() else {
            return;
        };
        if it.header || it.name.starts_with("<none>") {
            self.status = "pull: untagged image has no repo:tag to pull".into();
            return;
        }
        self.confirm = Some(Confirm {
            prompt: format!("pull '{}'? (download only, containers unaffected)", it.name),
            action: PendingAction::Batch {
                verb: "pull".into(),
                view: self.view,
                targets: vec![mark::Target {
                    id: it.id.clone(),
                    label: it.name.clone(),
                }],
            },
        });
    }

    fn do_prune_images(&mut self) {
        let Some(docker) = self.docker_or_warn() else {
            return;
        };
        self.status = "pruning dangling images…".into();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let msg = match docker::prune_images(&docker).await {
                Ok(m) => Msg::Info(m),
                Err(e) => Msg::Error(format!("prune: {e}")),
            };
            let _ = tx.send(msg);
        });
    }

    fn do_system_prune(&mut self) {
        let Some(docker) = self.docker_or_warn() else {
            return;
        };
        self.status = "system prune -a…".into();
        let tx = self.tx.clone();
        tokio::spawn(async move {
            let msg = match docker::system_prune_all(&docker).await {
                Ok(m) => Msg::Info(m),
                Err(e) => Msg::Error(format!("sysprune: {e}")),
            };
            let _ = tx.send(msg);
        });
    }

    // ---- exec ----------------------------------------------------------

    /// Consumed by the main loop, which suspends the TUI and runs `docker exec`.
    pub fn take_pending_exec(&mut self) -> Option<String> {
        self.pending_exec.take()
    }

    pub fn take_pending_attach(&mut self) -> Option<String> {
        self.pending_attach.take()
    }

    pub fn take_pending_edit(&mut self) -> Option<(String, String)> {
        self.pending_edit.take()
    }

    /// First config file recorded for the selected compose project.
    fn selected_compose_file(&self) -> Option<String> {
        let it = self.selected_item()?;
        let raw = it.cells.get(3)?;
        let first = raw.split(',').next()?.trim();
        (!first.is_empty()).then(|| first.to_string())
    }

    // ---- key handling --------------------------------------------------

    /// Tabs visible for the current context. Services/Nodes are swarm-only, so
    /// they disappear on a non-swarm engine. (Unknown-yet == show, to avoid a
    /// flicker while `docker info` is still in flight.)
    pub fn tabs(&self) -> Vec<View> {
        let swarm = self.swarm.is_empty() || self.swarm == "active";
        let compose = self.compose_projects > 0;
        TABS.iter()
            .copied()
            .filter(|v| match v {
                View::Services | View::Nodes | View::Stacks => swarm,
                View::Compose => compose,
                _ => true,
            })
            .collect()
    }

    fn tab_index(&self) -> usize {
        let tabs = self.tabs();
        tabs.iter()
            .position(|v| *v == self.view)
            .unwrap_or_else(|| {
                // drill-down views highlight the tab they descend from
                let parent = match self.view {
                    View::ServiceTasks => View::Services,
                    View::StackTasks => View::Stacks,
                    _ => return 0,
                };
                tabs.iter().position(|v| *v == parent).unwrap_or(0)
            })
    }

    fn next_view(&mut self) {
        let tabs = self.tabs();
        let i = (self.tab_index() + 1) % tabs.len();
        self.switch_view(tabs[i]);
    }

    fn prev_view(&mut self) {
        let tabs = self.tabs();
        let i = (self.tab_index() + tabs.len() - 1) % tabs.len();
        self.switch_view(tabs[i]);
    }

    /// Leave any text-input sub-mode (filter / command / log search).
    fn exit_inputs(&mut self) {
        self.commanding = false;
        self.command.clear();
        self.filtering = false;
        self.filter.clear();
        self.log_searching = false;
    }

    fn cycle_sort(&mut self) {
        // grouped views (headers + members) have a fixed ordering; sorting would
        // scramble the groups, so it's disabled whenever headers are present
        if self.items.iter().any(|it| it.header) {
            self.status = "sort disabled in grouped view".into();
            return;
        }
        let ncols = self.view.columns().len();
        self.sort_col = match self.sort_col {
            None => Some(0),
            Some(c) if c + 1 < ncols => Some(c + 1),
            Some(_) => None, // wrap back to unsorted (original order)
        };
    }

    pub fn handle_key(&mut self, key: KeyEvent) {
        // global quit
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.stop_logs();
            self.should_quit = true;
            return;
        }

        // manual refresh of the current view (esp. for non-auto-refresh views)
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('r') {
            if self.mode == Mode::Table {
                self.refresh();
                if self.view == View::Volumes {
                    self.fetch_volume_sizes();
                }
            }
            return;
        }

        // destructive confirmation intercepts everything
        if self.confirm.is_some() {
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') => {
                    if let Some(c) = self.confirm.take() {
                        match c.action {
                            PendingAction::Delete { view, id, label } => {
                                self.run_delete(view, id, label)
                            }
                            PendingAction::Batch { verb, view, targets } => {
                                self.run_batch(verb, view, targets)
                            }
                            PendingAction::ComposeRun { verb, project, files } => {
                                self.run_compose(verb, project, files)
                            }
                            PendingAction::ComposeBatch { verb, targets } => {
                                self.run_compose_batch(verb, targets)
                            }
                            PendingAction::PruneImages => self.do_prune_images(),
                            PendingAction::SystemPrune => self.do_system_prune(),
                        }
                    }
                }
                KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => self.confirm = None,
                _ => {}
            }
            return;
        }

        // Tab / Shift-Tab switch tabs from anywhere and drop any text-input
        // sub-mode — the escape hatch that `/` search was missing.
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab) {
            self.exit_inputs();
            if self.mode != Mode::Table {
                self.stop_logs();
                self.stop_stats();
                self.mode = Mode::Table;
            }
            if key.code == KeyCode::Tab {
                self.next_view();
            } else {
                self.prev_view();
            }
            return;
        }

        // text-input overlays
        if self.commanding {
            self.command_key(key.code);
            return;
        }
        if self.filtering {
            self.filter_key(key.code);
            return;
        }

        // help is global — reachable from any mode, returns to where you were
        if key.code == KeyCode::Char('?') && !self.log_searching && self.mode != Mode::Help {
            self.prev_mode = self.mode;
            self.mode = Mode::Help;
            return;
        }

        match self.mode {
            Mode::Table => self.table_key(key.code),
            Mode::Peek => {
                if matches!(
                    key.code,
                    KeyCode::Esc | KeyCode::Char('q') | KeyCode::Char('p') | KeyCode::Enter
                ) {
                    self.mode = Mode::Table;
                }
            }
            Mode::Logs => self.logs_key(key.code),
            Mode::Inspect => self.inspect_key(key.code),
            Mode::Stats => self.stats_key(key.code),
            Mode::Help => self.mode = self.prev_mode,
        }
    }

    fn table_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Char('q') => self.should_quit = true,
            KeyCode::Char('j') | KeyCode::Down => self.move_sel(1),
            KeyCode::Char('k') | KeyCode::Up => self.move_sel(-1),
            KeyCode::Char('d') => self.move_sel(self.half_page() as isize),
            KeyCode::Char('u') => {
                if self.view == View::Compose {
                    self.compose_action("up");
                } else {
                    self.move_sel(-(self.half_page() as isize));
                }
            }
            KeyCode::PageDown => self.move_sel(self.page_size as isize),
            KeyCode::PageUp => self.move_sel(-(self.page_size as isize)),
            KeyCode::Char('g') | KeyCode::Home => {
                self.selected = 0;
                self.voffset = 0;
                self.snap_off_header();
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.selected = self.visible_indices().len().saturating_sub(1);
                self.snap_off_header();
                self.ensure_visible();
            }
            // digit keys follow the tab-bar order (TABS) so they always match
            KeyCode::Char(c @ '1'..='9') => {
                let tabs = self.tabs();
                if let Some(&v) = tabs.get(c as usize - '1' as usize) {
                    self.switch_view(v);
                }
            }
            KeyCode::Char(':') => {
                self.commanding = true;
                self.command.clear();
            }
            KeyCode::Char('/') => {
                self.filtering = true;
                self.filter.clear();
            }
            KeyCode::Enter => match self.view {
                View::Compose => self.open_compose_project(),
                View::Contexts => self.switch_context(),
                View::Stacks => self.drill_into_stack(),
                View::Services => self.drill_into_service(),
                View::Containers | View::ServiceTasks | View::StackTasks => self.start_logs(),
                _ => {}
            },
            // h / l switch tabs (vim-style); ←/→ scroll the table horizontally
            KeyCode::Char('l') => self.next_view(),
            KeyCode::Char('h') => self.prev_view(),
            KeyCode::Char('C') => self.switch_view(View::Contexts),
            KeyCode::Right => self.hscroll += HSTEP,
            KeyCode::Left => self.hscroll = self.hscroll.saturating_sub(HSTEP),
            KeyCode::Char('i') => self.start_inspect(),
            KeyCode::Char('e') => match self.view {
                View::Containers => {
                    if let Some(it) = self.selected_item() {
                        self.pending_exec = Some(it.id.clone());
                    }
                }
                View::Compose => self.request_edit_compose(),
                _ => self.status = "e: exec (Containers) / edit (Compose)".into(),
            },
            KeyCode::Char('t') => self.start_stats(),
            KeyCode::Char('m') => self.toggle_mark_selected(),
            KeyCode::Char('M') => self.mark_all_visible(),
            KeyCode::Char('U') => self.unmark_all(),
            KeyCode::Char('T') => self.invert_visible_marks(),
            KeyCode::Char('a') => {
                if self.view == View::Containers {
                    self.show_all = !self.show_all;
                    self.selected = 0;
                    self.refresh();
                } else {
                    self.status = "a: only in Containers (all/running)".into();
                }
            }
            KeyCode::Char('s') => match self.view {
                View::Compose => self.compose_action("stop"),
                _ => self.action("stop"),
            },
            KeyCode::Char('r') => match self.view {
                View::Compose => self.compose_action("restart"),
                _ => self.action("restart"),
            },
            KeyCode::Char('S') => match self.view {
                View::Compose => self.compose_action("start"),
                _ => self.action("start"),
            },
            KeyCode::Char('p') => {
                if self.selected_item().is_some() {
                    self.mode = Mode::Peek;
                }
            }
            KeyCode::Char('x') => self.delete_selected(),
            KeyCode::Char('D') => {
                if self.view == View::Compose {
                    self.compose_action("down");
                } else {
                    self.status = "D: only in Compose (down)".into();
                }
            }
            KeyCode::Char('P') => {
                if self.view == View::Compose {
                    self.compose_action("pull");
                } else {
                    self.status = "P: only in Compose (pull)".into();
                }
            }
            KeyCode::Char('L') => self.start_compose_logs(),
            KeyCode::Char('+') | KeyCode::Char('=') => self.scale(1),
            KeyCode::Char('-') => self.scale(-1),
            KeyCode::Char('A') => {
                if self.view == View::Containers {
                    if let Some(it) = self.selected_item() {
                        self.pending_attach = Some(it.id.clone());
                    }
                }
            }
            KeyCode::Char('o') => self.cycle_sort(),
            KeyCode::Char('O') => self.sort_desc = !self.sort_desc,
            KeyCode::Esc => {
                if matches!(self.view, View::ServiceTasks | View::StackTasks) {
                    self.switch_view(self.prev_view);
                } else if !self.filter.is_empty() {
                    self.filter.clear();
                    self.clamp_selection();
                }
            }
            _ => {}
        }
    }

    fn command_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Char(c) => self.command.push(c),
            KeyCode::Backspace => {
                self.command.pop();
            }
            KeyCode::Enter => {
                self.run_command();
                self.commanding = false;
                self.command.clear();
            }
            KeyCode::Esc => {
                self.commanding = false;
                self.command.clear();
            }
            _ => {}
        }
    }

    fn run_command(&mut self) {
        match self.command.trim().to_lowercase().as_str() {
            "co" | "container" | "containers" | "ps" => self.switch_view(View::Containers),
            "im" | "image" | "images" => self.switch_view(View::Images),
            "svc" | "service" | "services" => self.switch_view(View::Services),
            "no" | "node" | "nodes" => self.switch_view(View::Nodes),
            "st" | "stack" | "stacks" => self.switch_view(View::Stacks),
            "ctx" | "context" | "contexts" => self.switch_view(View::Contexts),
            "q" | "quit" => self.should_quit = true,
            "pull" => self.request_pull(),
            "prune" => self.request_prune(),
            "sysprune" => self.request_sysprune(),
            "pause" => self.action("pause"),
            "unpause" => self.action("unpause"),
            "" => {}
            other => self.status = format!("unknown command ':{other}'"),
        }
    }

    fn filter_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Char(c) => {
                self.filter.push(c);
                self.selected = 0;
                self.voffset = 0;
            }
            KeyCode::Backspace => {
                self.filter.pop();
                self.clamp_selection();
            }
            KeyCode::Enter => self.filtering = false,
            KeyCode::Esc => {
                self.filtering = false;
                self.filter.clear();
                self.clamp_selection();
            }
            _ => {}
        }
    }

    fn logs_key(&mut self, code: KeyCode) {
        // in-log search input
        if self.log_searching {
            match code {
                KeyCode::Char(c) => {
                    self.log_filter.push(c);
                    self.log_scroll = 0;
                }
                KeyCode::Backspace => {
                    self.log_filter.pop();
                }
                KeyCode::Enter => self.log_searching = false,
                KeyCode::Esc => {
                    self.log_searching = false;
                    self.log_filter.clear();
                }
                _ => {}
            }
            return;
        }
        match code {
            KeyCode::Esc | KeyCode::Char('q') => {
                if !self.log_filter.is_empty() {
                    self.log_filter.clear();
                } else {
                    self.stop_logs();
                    self.mode = Mode::Table;
                }
            }
            KeyCode::Char('/') => {
                self.log_searching = true;
                self.log_filter.clear();
                self.log_follow = false;
            }
            KeyCode::Char('w') => self.log_wrap = !self.log_wrap,
            KeyCode::Right => self.hscroll += HSTEP,
            KeyCode::Left => self.hscroll = self.hscroll.saturating_sub(HSTEP),
            KeyCode::Char('s') => self.save_logs(),
            KeyCode::Char('f') => {
                self.log_follow = !self.log_follow;
                if self.log_follow {
                    self.log_scroll = 0;
                }
            }
            KeyCode::Char('k') | KeyCode::Up => {
                self.log_follow = false;
                self.log_scroll += 1;
            }
            KeyCode::Char('j') | KeyCode::Down => {
                self.log_scroll = self.log_scroll.saturating_sub(1);
                if self.log_scroll == 0 {
                    self.log_follow = true;
                }
            }
            KeyCode::Char('u') | KeyCode::PageUp => {
                let step = if code == KeyCode::PageUp {
                    self.page_size
                } else {
                    self.half_page()
                };
                self.log_follow = false;
                self.log_scroll += step;
            }
            KeyCode::Char('d') | KeyCode::PageDown => {
                let step = if code == KeyCode::PageDown {
                    self.page_size
                } else {
                    self.half_page()
                };
                self.log_scroll = self.log_scroll.saturating_sub(step);
                if self.log_scroll == 0 {
                    self.log_follow = true;
                }
            }
            KeyCode::Char('g') | KeyCode::Home => {
                self.log_follow = false;
                self.log_scroll = self.logs.len();
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.log_follow = true;
                self.log_scroll = 0;
            }
            _ => {}
        }
    }

    fn stats_key(&mut self, code: KeyCode) {
        if matches!(code, KeyCode::Esc | KeyCode::Char('q')) {
            self.stop_stats();
            self.mode = Mode::Table;
        }
    }

    fn inspect_key(&mut self, code: KeyCode) {
        match code {
            KeyCode::Esc | KeyCode::Char('q') => self.mode = Mode::Table,
            KeyCode::Char('j') | KeyCode::Down => self.inspect_scroll += 1,
            KeyCode::Char('k') | KeyCode::Up => {
                self.inspect_scroll = self.inspect_scroll.saturating_sub(1)
            }
            KeyCode::Right => self.hscroll += HSTEP,
            KeyCode::Left => self.hscroll = self.hscroll.saturating_sub(HSTEP),
            KeyCode::Char('d') => self.inspect_scroll += self.half_page(),
            KeyCode::Char('u') => {
                self.inspect_scroll = self.inspect_scroll.saturating_sub(self.half_page())
            }
            KeyCode::PageDown => self.inspect_scroll += self.page_size,
            KeyCode::PageUp => {
                self.inspect_scroll = self.inspect_scroll.saturating_sub(self.page_size)
            }
            KeyCode::Char('g') | KeyCode::Home => self.inspect_scroll = 0,
            KeyCode::Char('G') | KeyCode::End => {
                self.inspect_scroll = self.inspect_lines.len().saturating_sub(1)
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{cmp_cells, parse_size, App, Msg, View};
    use crate::docker;
    use crate::test_util::{EnvGuard, ENV_LOCK};
    use std::cmp::Ordering;
    use tokio::sync::mpsc::unbounded_channel;

    /// Point "default" at a nonexistent socket so connect always fails eagerly.
    /// The returned guard restores env on drop; hold it for the whole test.
    fn force_bad_docker_host() -> EnvGuard {
        EnvGuard::apply(&[
            ("DOCKER_HOST", Some("unix:///nonexistent-d9cker-test.sock")),
            ("DOCKER_CONFIG", Some("/nonexistent-d9cker-test-config")),
            ("DOCKER_CONTEXT", None),
        ])
    }

    /// App in the disconnected state. Callers must hold ENV_LOCK and keep the
    /// env guard from force_bad_docker_host() alive.
    async fn disconnected_app() -> (App, tokio::sync::mpsc::UnboundedReceiver<Msg>) {
        let (tx, rx) = unbounded_channel();
        let app = App::new(tx, "default".to_string()).await.unwrap();
        assert!(app.docker.is_none(), "fixture must be disconnected");
        (app, rx)
    }

    #[tokio::test]
    async fn app_new_disconnected_enters_contexts_view() {
        let _guard = ENV_LOCK.lock().await;
        let _env = force_bad_docker_host();
        let (app, _rx) = disconnected_app().await;
        let e = app.conn_error.expect("startup error captured");
        assert!(e.starts_with("⚠ context 'default'"), "got: {e}");
        assert!(
            e.contains("Socket not found") || e.contains("nonexistent-d9cker-test.sock"),
            "got: {e}"
        );
        assert_eq!(app.view, View::Contexts);
        assert!(!app.loading);
        assert_eq!(app.status, e);
    }

    #[tokio::test]
    async fn disconnected_refresh_contexts_lists_without_daemon() {
        let _guard = ENV_LOCK.lock().await;
        let _env = force_bad_docker_host();
        let (mut app, mut rx) = disconnected_app().await;
        app.refresh();
        match rx.recv().await {
            Some(Msg::Data {
                view: View::Contexts,
                items,
                ..
            }) => {
                assert!(items.iter().any(|i| i.name == "default"));
            }
            other => panic!("expected Contexts data, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn disconnected_refresh_other_views_only_warns() {
        let _guard = ENV_LOCK.lock().await;
        let _env = force_bad_docker_host();
        let (mut app, mut rx) = disconnected_app().await;
        app.view = View::Containers;
        app.refresh();
        let r = tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv()).await;
        assert!(r.is_err(), "must not emit a daemon fetch: {r:?}");
        assert!(!app.loading, "spinner must not hang");
        assert!(app.status.starts_with("⚠"));
    }

    #[tokio::test]
    async fn disconnected_data_keeps_warning_status() {
        let _guard = ENV_LOCK.lock().await;
        let _env = force_bad_docker_host();
        let (mut app, _rx) = disconnected_app().await;
        let arg = app.fetch_arg();
        let view = app.view;
        app.on_msg(Msg::Data { view, arg, items: vec![] });
        assert_eq!(app.status, app.conn_error.clone().unwrap());
    }

    #[tokio::test]
    async fn docker_or_warn_sets_status_when_disconnected() {
        let _guard = ENV_LOCK.lock().await;
        let _env = force_bad_docker_host();
        let (mut app, _rx) = disconnected_app().await;
        assert!(app.docker_or_warn().is_none());
        assert!(app.status.starts_with("⚠"));
        // invariant-violating state (docker None AND conn_error None): the
        // fallback text must still show, exactly as conn_status_text produces.
        app.conn_error = None;
        app.status.clear();
        app.docker_or_warn();
        assert_eq!(app.status, app.conn_status_text());
        assert!(app.status.contains("not connected"));
    }

    #[test]
    fn parse_size_units() {
        assert_eq!(parse_size("6379"), Some(6379.0));
        assert_eq!(parse_size("1KB"), Some(1024.0));
        assert_eq!(parse_size("119.3MB"), Some(119.3 * 1024.0 * 1024.0));
        assert!(parse_size("1.5GB").unwrap() > parse_size("900MB").unwrap());
        assert_eq!(parse_size("latest"), None);
    }

    #[test]
    fn cmp_size_aware() {
        // GB sorts above MB numerically, not lexically
        assert_eq!(cmp_cells("1.5GB", "900MB"), Ordering::Greater);
        assert_eq!(cmp_cells("119.3MB", "1.5GB"), Ordering::Less);
    }

    #[test]
    fn cmp_text_case_insensitive() {
        assert_eq!(cmp_cells("Redis", "alpine"), Ordering::Greater); // 'r' > 'a'
        assert_eq!(cmp_cells("exited", "running"), Ordering::Less);
    }

    #[test]
    fn sort_orders_indices() {
        // emulate visible_indices sort over a column of size strings
        let col = ["119.3MB", "1.5GB", "12.4MB", "900MB"];
        let mut idx: Vec<usize> = (0..col.len()).collect();
        idx.sort_by(|&i, &j| cmp_cells(col[i], col[j]));
        let sorted: Vec<&str> = idx.iter().map(|&i| col[i]).collect();
        assert_eq!(sorted, ["12.4MB", "119.3MB", "900MB", "1.5GB"]);
    }

    /// Write a fake context `name` (meta.json) pointing at `host` into the
    /// given (temp) DOCKER_CONFIG dir.
    fn write_fake_context(config_dir: &std::path::Path, name: &str, host: &str) {
        let meta_dir = config_dir.join("contexts").join("meta").join(name);
        std::fs::create_dir_all(&meta_dir).unwrap();
        std::fs::write(
            meta_dir.join("meta.json"),
            format!(
                r#"{{"Name":"{name}","Metadata":{{"Description":"test"}},"Endpoints":{{"docker":{{"Host":"{host}"}}}}}}"#
            ),
        )
        .unwrap();
    }

    #[tokio::test]
    async fn failed_switch_while_disconnected_refreshes_error() {
        let _guard = ENV_LOCK.lock().await;
        // Writable temp DOCKER_CONFIG so we can register a fake context.
        let dir = std::env::temp_dir().join(format!("d9cker-app-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_fake_context(&dir, "deadbeef", "unix:///nonexistent-deadbeef.sock");
        let _env = EnvGuard::apply(&[
            ("DOCKER_HOST", Some("unix:///nonexistent-d9cker-test.sock")),
            ("DOCKER_CONFIG", Some(dir.to_str().unwrap())),
            ("DOCKER_CONTEXT", None),
        ]);

        let (mut app, _rx) = disconnected_app().await;
        let startup_err = app.conn_error.clone().unwrap();
        assert!(
            startup_err.contains("context 'default'"),
            "got: {startup_err}"
        );

        // Seed the Contexts table locally (disk store, not daemon).
        let items = docker::list_contexts("default");
        app.selected = items.iter().position(|i| i.name == "deadbeef").unwrap();
        let arg = app.fetch_arg();
        let view = app.view;
        app.on_msg(Msg::Data { view, arg, items });

        // Enter on deadbeef: connect fails; while disconnected, conn_error must
        // reflect the *attempted* context so the 3s ticker re-shows the fresh one.
        app.switch_context();
        let e = app.conn_error.clone().unwrap();
        assert!(e.contains("⚠ context 'deadbeef'"), "got: {e}");
        assert!(app.status.contains("⚠ context 'deadbeef'"));

        // cleanup
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The connected half of the invariant: a failed switch while connected
    /// must NOT set conn_error (docker stays Some — the old context still works).
    #[tokio::test]
    async fn failed_switch_while_connected_keeps_conn_error_none() {
        let _guard = ENV_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!("d9cker-conn-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_fake_context(&dir, "deadbeef", "unix:///nonexistent-deadbeef.sock");
        // tcp:// endpoints connect lazily (no probe), so App::new yields a live
        // Docker handle even with no daemon behind it.
        let _env = EnvGuard::apply(&[
            ("DOCKER_HOST", Some("tcp://127.0.0.1:1")),
            ("DOCKER_CONFIG", Some(dir.to_str().unwrap())),
            ("DOCKER_CONTEXT", None),
        ]);

        let (tx, _rx) = unbounded_channel();
        let mut app = App::new(tx, "default".to_string()).await.unwrap();
        assert!(app.docker.is_some(), "lazy tcp connect");
        assert!(app.conn_error.is_none());

        // Enter on deadbeef (nonexistent unix socket): connect fails eagerly.
        app.view = View::Contexts;
        let items = docker::list_contexts("default");
        app.selected = items.iter().position(|i| i.name == "deadbeef").unwrap();
        let arg = app.fetch_arg();
        let view = app.view;
        app.on_msg(Msg::Data { view, arg, items });
        app.switch_context();

        assert!(app.conn_error.is_none());
        assert!(app.docker.is_some(), "old context still connected");
        assert!(app.status.contains("⚠ context 'deadbeef'"));

        // cleanup
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Recovery path: a successful switch from the disconnected state clears
    /// the error, reconnects, and lands on Containers (lazy tcp:// handle
    /// stands in for a live daemon).
    #[tokio::test]
    async fn switch_context_success_from_disconnected_recovers() {
        let _guard = ENV_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!("d9cker-recover-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        write_fake_context(&dir, "livectx", "tcp://127.0.0.1:1");
        let _env = EnvGuard::apply(&[
            ("DOCKER_HOST", Some("unix:///nonexistent-d9cker-test.sock")),
            ("DOCKER_CONFIG", Some(dir.to_str().unwrap())),
            ("DOCKER_CONTEXT", None),
            // save_last_context writes here; keep it off the real ~/.config.
            ("XDG_CONFIG_HOME", Some(dir.to_str().unwrap())),
        ]);

        let (mut app, _rx) = disconnected_app().await;
        assert!(app.conn_error.is_some());

        // Seed the Contexts table and switch to livectx.
        let items = docker::list_contexts("default");
        app.selected = items.iter().position(|i| i.name == "livectx").unwrap();
        let arg = app.fetch_arg();
        let view = app.view;
        app.on_msg(Msg::Data { view, arg, items });
        app.switch_context();

        assert!(app.conn_error.is_none());
        assert!(app.docker.is_some());
        assert_eq!(app.context, "livectx");
        assert_eq!(app.view, View::Containers);

        // cleanup
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- compose lifecycle actions --------------------------------------

    use crate::docker::Item;

    fn compose_row(name: &str, files: &str) -> Item {
        Item {
            id: name.into(),
            name: name.into(),
            cells: vec![name.into(), "running(2)".into(), "2/2".into(), files.into()],
            ..Default::default()
        }
    }

    /// Point App at the Compose view and seed its rows locally (no daemon).
    fn seed_compose(app: &mut App, items: Vec<Item>) {
        app.view = View::Compose;
        let arg = app.fetch_arg();
        let view = app.view;
        app.on_msg(Msg::Data { view, arg, items });
    }

    fn press(app: &mut App, c: char) {
        use crossterm::event::{KeyCode, KeyEvent};
        app.handle_key(KeyEvent::from(KeyCode::Char(c)));
    }

    #[tokio::test]
    async fn compose_stop_disconnected_warns_without_confirm() {
        let _guard = ENV_LOCK.lock().await;
        let _env = force_bad_docker_host();
        let (mut app, _rx) = disconnected_app().await;
        seed_compose(&mut app, vec![compose_row("shop", "/x/compose.yaml")]);
        app.compose_action("stop");
        assert!(app.confirm.is_none());
        assert!(app.status.starts_with("⚠"), "got: {}", app.status);
    }

    #[tokio::test]
    async fn compose_batch_stop_confirms_then_gate_warns() {
        let _guard = ENV_LOCK.lock().await;
        let _env = force_bad_docker_host();
        let (mut app, _rx) = disconnected_app().await;
        seed_compose(
            &mut app,
            vec![compose_row("shop", "/x/shop.yml"), compose_row("api", "/x/api.yml")],
        );
        app.marked.insert("shop".into());
        app.marked.insert("api".into());

        app.compose_action("stop");
        let c = app.confirm.as_ref().expect("confirm dialog");
        assert_eq!(c.prompt, "stop 2 projects");
        assert!(
            matches!(&c.action, super::PendingAction::ComposeBatch { verb, .. } if verb == "stop")
        );

        // y: the batch runner stops at the disconnected gate (no daemon)
        press(&mut app, 'y');
        assert!(app.confirm.is_none());
        assert!(app.status.starts_with("⚠"), "got: {}", app.status);
    }

    #[tokio::test]
    async fn compose_up_without_files_refuses() {
        let _guard = ENV_LOCK.lock().await;
        let _env = force_bad_docker_host();
        let (mut app, _rx) = disconnected_app().await;
        seed_compose(&mut app, vec![compose_row("shop", "")]);

        // single path
        app.compose_action("up");
        assert!(app.confirm.is_none());
        assert_eq!(app.status, "up: no compose file recorded for 'shop'");

        // batch path refuses for the same reason
        app.marked.insert("shop".into());
        app.compose_action("up");
        assert_eq!(app.status, "up: no compose file recorded for 'shop'");
        assert!(app.confirm.is_none());
    }

    #[tokio::test]
    async fn compose_down_single_confirms_and_runs_when_connected() {
        let _guard = ENV_LOCK.lock().await;
        // Temp DOCKER_CONFIG so the spawned `docker --context default` in the
        // background task resolves to DOCKER_HOST (dead port), never the
        // developer's real daemon.
        let dir = std::env::temp_dir().join(format!("d9cker-compose-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _env = EnvGuard::apply(&[
            ("DOCKER_HOST", Some("tcp://127.0.0.1:1")),
            ("DOCKER_CONFIG", Some(dir.to_str().unwrap())),
            ("DOCKER_CONTEXT", None),
        ]);
        let (tx, mut rx) = unbounded_channel();
        let mut app = App::new(tx, "default".to_string()).await.unwrap();
        assert!(app.docker.is_some(), "lazy tcp connect");
        seed_compose(&mut app, vec![compose_row("shop", "/x/compose.yaml")]);

        app.compose_action("down");
        let c = app.confirm.as_ref().expect("confirm dialog");
        assert_eq!(c.prompt, "down 'shop'");
        assert!(matches!(c.action, super::PendingAction::ComposeRun { .. }));

        press(&mut app, 'y');
        assert!(app.confirm.is_none());
        assert_eq!(app.status, "down shop…");

        // the background CLI run reports back; a dead daemon can only fail,
        // and compose can't touch anything with /x/compose.yaml nonexistent
        let got =
            tokio::time::timeout(std::time::Duration::from_secs(15), rx.recv())
                .await
                .expect("background compose reports a result");
        assert!(matches!(got, Some(Msg::Error(_))), "got: {got:?}");

        // cleanup
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn compose_stale_marks_cleared() {
        let _guard = ENV_LOCK.lock().await;
        let _env = force_bad_docker_host();
        let (mut app, _rx) = disconnected_app().await;
        seed_compose(&mut app, vec![compose_row("shop", "/x/compose.yaml")]);
        app.marked.insert("ghost".into());
        app.compose_action("stop");
        assert!(app.marked.is_empty(), "stale mark dropped");
        assert!(app.status.contains("marked rows gone"));
        assert!(app.confirm.is_none());
    }

    #[tokio::test]
    async fn compose_verbs_refused_outside_compose_and_u_still_pages() {
        let _guard = ENV_LOCK.lock().await;
        let _env = force_bad_docker_host();
        let (mut app, _rx) = disconnected_app().await;
        app.view = View::Containers;
        app.compose_action("up");
        assert_eq!(app.status, "up: only in Compose view");

        // `u` keeps its half-page-up binding outside the Compose view
        let arg = app.fetch_arg();
        let view = app.view;
        app.on_msg(Msg::Data {
            view,
            arg,
            items: vec![
                Item { id: "a".into(), name: "a".into(), cells: vec!["a".into()], ..Default::default() },
                Item { id: "b".into(), name: "b".into(), cells: vec!["b".into()], ..Default::default() },
                Item { id: "c".into(), name: "c".into(), cells: vec!["c".into()], ..Default::default() },
            ],
        });
        app.selected = 2;
        app.page_size = 2; // half-page = 1 row
        press(&mut app, 'u');
        assert_eq!(app.selected, 1, "half-page up from 2");
    }

    #[tokio::test]
    async fn compose_logs_disconnected_warns_and_stays_in_table() {
        let _guard = ENV_LOCK.lock().await;
        let _env = force_bad_docker_host();
        let (mut app, _rx) = disconnected_app().await;
        seed_compose(&mut app, vec![compose_row("shop", "/x/compose.yaml")]);
        press(&mut app, 'L');
        assert_eq!(app.mode, super::Mode::Table);
        assert!(app.logs.is_empty());
        assert!(app.status.starts_with("⚠"), "got: {}", app.status);
    }

    #[tokio::test]
    async fn compose_logs_connected_opens_log_mode_and_stream_ends() {
        let _guard = ENV_LOCK.lock().await;
        let dir = std::env::temp_dir().join(format!("d9cker-clog-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let _env = EnvGuard::apply(&[
            ("DOCKER_HOST", Some("tcp://127.0.0.1:1")),
            ("DOCKER_CONFIG", Some(dir.to_str().unwrap())),
            ("DOCKER_CONTEXT", None),
        ]);
        let (tx, mut rx) = unbounded_channel();
        let mut app = App::new(tx, "default".to_string()).await.unwrap();
        assert!(app.docker.is_some(), "lazy tcp connect");
        seed_compose(&mut app, vec![compose_row("shop", "/x/compose.yaml")]);

        press(&mut app, 'L');
        assert_eq!(app.mode, super::Mode::Logs);
        assert_eq!(app.log_title, "compose:shop");
        assert!(app.log_follow);

        // dead daemon: the container listing fails, the merged stream ends
        let got =
            tokio::time::timeout(std::time::Duration::from_secs(15), rx.recv())
                .await
                .expect("log task reports back");
        assert!(matches!(got, Some(Msg::LogEnded)), "got: {got:?}");

        // cleanup
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn compose_logs_refused_outside_compose() {
        let _guard = ENV_LOCK.lock().await;
        let _env = force_bad_docker_host();
        let (mut app, _rx) = disconnected_app().await;
        app.view = View::Containers;
        press(&mut app, 'L');
        assert_eq!(app.mode, super::Mode::Table);
        assert_eq!(app.status, "L: only in Compose (logs)");
    }
}
