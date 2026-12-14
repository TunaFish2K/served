use std::{future::Future, path::PathBuf};

use anyhow::Result;
use crossterm::event::{KeyCode, KeyModifiers};
use tokio::task::JoinHandle;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::protocol::{Service, ServiceState, WatchEvent};

pub(super) fn is_help_key(key: KeyCode) -> bool {
    matches!(key, KeyCode::Char('?' | '？'))
}

pub(super) fn display_path(directory: &str) -> String {
    std::env::var("HOME")
        .ok()
        .and_then(|home| {
            if directory == home {
                Some("~".to_owned())
            } else {
                directory
                    .strip_prefix(&format!("{home}/"))
                    .map(|rest| format!("~/{rest}"))
            }
        })
        .unwrap_or_else(|| directory.to_owned())
}

pub(super) fn state_name(state: &ServiceState) -> &'static str {
    match state {
        ServiceState::Starting => "starting",
        ServiceState::Running => "running",
        ServiceState::Restarting => "restarting",
        ServiceState::Stopped => "stopped",
        ServiceState::Failed => "failed",
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum StateFilter {
    #[default]
    All,
    Running,
    Issues,
    Stopped,
}

impl StateFilter {
    pub(super) fn next(self) -> Self {
        match self {
            Self::All => Self::Running,
            Self::Running => Self::Issues,
            Self::Issues => Self::Stopped,
            Self::Stopped => Self::All,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Running => "running",
            Self::Issues => "issues",
            Self::Stopped => "stopped",
        }
    }

    pub(super) fn matches(self, state: &ServiceState) -> bool {
        match self {
            Self::All => true,
            Self::Running => matches!(state, ServiceState::Running),
            Self::Issues => matches!(
                state,
                ServiceState::Failed | ServiceState::Restarting | ServiceState::Starting
            ),
            Self::Stopped => matches!(state, ServiceState::Stopped),
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) enum SortOrder {
    #[default]
    Name,
    State,
}

impl SortOrder {
    pub(super) fn toggle(self) -> Self {
        match self {
            Self::Name => Self::State,
            Self::State => Self::Name,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Name => "name",
            Self::State => "state",
        }
    }
}

fn state_rank(state: &ServiceState) -> u8 {
    match state {
        ServiceState::Failed => 0,
        ServiceState::Restarting => 1,
        ServiceState::Starting => 2,
        ServiceState::Running => 3,
        ServiceState::Stopped => 4,
    }
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut chars = haystack.chars();
    for target in needle.chars() {
        if !chars.any(|ch| ch == target) {
            return false;
        }
    }
    true
}

fn match_service(service: &Service, query: &str) -> Option<u8> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Some(0);
    }
    let name = service.name.to_lowercase();
    let path = display_path(&service.directory).to_lowercase();
    let state = state_name(&service.state);
    let mut worst_tier = 0_u8;
    for token in trimmed.split_whitespace() {
        let token = token.to_lowercase();
        let tier = if let Some(expected) = token.strip_prefix("state:") {
            if expected.is_empty() {
                0
            } else if expected == "issues" {
                if StateFilter::Issues.matches(&service.state) {
                    0
                } else {
                    return None;
                }
            } else if state.starts_with(expected) {
                0
            } else {
                return None;
            }
        } else if name.starts_with(&token) {
            0
        } else if name.contains(&token) {
            1
        } else if path.contains(&token) {
            2
        } else if is_subsequence(&token, &name) {
            3
        } else {
            return None;
        };
        worst_tier = worst_tier.max(tier);
    }
    Some(worst_tier)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LifecycleAction {
    Disable,
    Restart,
    Start,
    Stop,
}

impl LifecycleAction {
    pub(super) fn progress_notice(self, name: &str, exit_when_complete: bool) -> String {
        let action = match self {
            Self::Disable => "disabling",
            Self::Restart => "restarting",
            Self::Start => "starting",
            Self::Stop => "stopping",
        };
        let exit = if exit_when_complete {
            "; quitting when complete"
        } else {
            ""
        };
        format!("{action} {name}...{exit}")
    }

    fn success_notice(self, name: &str) -> String {
        let action = match self {
            Self::Disable => "disabled",
            Self::Restart => "restarted",
            Self::Start => "started",
            Self::Stop => "stopped",
        };
        format!("{action} {name}")
    }

    fn error_notice(self, name: &str, error: impl std::fmt::Display) -> String {
        let action = match self {
            Self::Disable => "disable",
            Self::Restart => "restart",
            Self::Start => "start",
            Self::Stop => "stop",
        };
        format!("{action} {name}: {error}")
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Tone {
    Accent,
    Success,
    Warning,
    Error,
}

#[derive(Clone, Debug)]
pub(super) struct Notice {
    pub(super) text: String,
    pub(super) tone: Tone,
}
impl Notice {
    pub(super) fn new(text: impl Into<String>, tone: Tone) -> Self {
        Self {
            text: text.into(),
            tone,
        }
    }
}

pub(super) struct LifecycleOutcome {
    pub(super) succeeded: bool,
    pub(super) notice: String,
}

pub(super) struct PendingLifecycleAction {
    action: LifecycleAction,
    name: String,
    task: JoinHandle<Result<()>>,
}

impl PendingLifecycleAction {
    pub(super) fn spawn<F>(action: LifecycleAction, name: String, future: F) -> Self
    where
        F: Future<Output = Result<()>> + Send + 'static,
    {
        Self {
            action,
            name,
            task: tokio::spawn(future),
        }
    }

    pub(super) fn is_finished(&self) -> bool {
        self.task.is_finished()
    }

    pub(super) fn progress_notice(&self, exit_when_complete: bool) -> String {
        self.action.progress_notice(&self.name, exit_when_complete)
    }

    pub(super) async fn finish(self) -> LifecycleOutcome {
        match self.task.await {
            Ok(Ok(())) => LifecycleOutcome {
                succeeded: true,
                notice: self.action.success_notice(&self.name),
            },
            Ok(Err(error)) => LifecycleOutcome {
                succeeded: false,
                notice: self.action.error_notice(&self.name, error),
            },
            Err(error) => LifecycleOutcome {
                succeeded: false,
                notice: self
                    .action
                    .error_notice(&self.name, format!("background task failed: {error}")),
            },
        }
    }
}

pub(super) struct CrashLogPrompt {
    pub(super) warning: String,
    pub(super) path: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CrashPromptAction {
    Open,
    Cancel,
    Ignore,
}

pub(super) fn crash_prompt_action(code: &KeyCode) -> CrashPromptAction {
    match code {
        KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => CrashPromptAction::Open,
        KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc => CrashPromptAction::Cancel,
        _ => CrashPromptAction::Ignore,
    }
}

pub(super) struct HistoryView {
    pub(super) id: String,
    pub(super) content: String,
    pub(super) offset: u64,
    pub(super) eof: bool,
    pub(super) total_lines: u64,
    pub(super) scroll: u64,
}

impl HistoryView {
    pub(super) fn new(id: String) -> Self {
        Self {
            id,
            content: String::new(),
            offset: 0,
            eof: false,
            total_lines: 0,
            scroll: 0,
        }
    }
}

/// One action catalog drives menus, accelerators and contextual help.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ServiceAction {
    Attach,
    Start,
    Stop,
    Restart,
    Edit,
    History,
    Disable,
}

impl ServiceAction {
    pub(super) const ALL: [Self; 7] = [
        Self::Attach,
        Self::Start,
        Self::Stop,
        Self::Restart,
        Self::Edit,
        Self::History,
        Self::Disable,
    ];

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Attach => "Attach",
            Self::Start => "Start",
            Self::Stop => "Stop",
            Self::Restart => "Restart",
            Self::Edit => "Edit",
            Self::History => "History",
            Self::Disable => "Disable",
        }
    }

    pub(super) fn key(self) -> char {
        match self {
            Self::Attach => 'a',
            Self::Start => 's',
            Self::Stop => 'x',
            Self::Restart => 'r',
            Self::Edit => 'e',
            Self::History => 'h',
            Self::Disable => 'd',
        }
    }

    pub(super) fn from_key(key: KeyCode) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|action| key == KeyCode::Char(action.key()))
    }

    pub(super) fn lifecycle(self) -> Option<LifecycleAction> {
        match self {
            Self::Start => Some(LifecycleAction::Start),
            Self::Stop => Some(LifecycleAction::Stop),
            Self::Restart => Some(LifecycleAction::Restart),
            Self::Disable => Some(LifecycleAction::Disable),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(super) enum Page {
    #[default]
    Services,
    Actions {
        selected: usize,
        scroll: usize,
    },
    ConfirmDisable {
        confirm: bool,
        menu: Option<(usize, usize)>,
    },
}

pub(super) struct Reader {
    pub(super) tone: Tone,
    pub(super) title: String,
    pub(super) content: String,
    pub(super) scroll: usize,
}

impl Reader {
    pub(super) fn new(title: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            tone: Tone::Accent,
            title: title.into(),
            content: content.into(),
            scroll: 0,
        }
    }

    pub(super) fn error(title: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            tone: Tone::Error,
            ..Self::new(title, content)
        }
    }

    pub(super) fn key(&mut self, key: KeyCode, page_rows: usize) {
        scroll_key(&mut self.scroll, key, page_rows);
    }
}

pub(super) fn scroll_key(scroll: &mut usize, key: KeyCode, page_rows: usize) {
    match key {
        KeyCode::Up | KeyCode::Char('k') => *scroll = scroll.saturating_sub(1),
        KeyCode::Down | KeyCode::Char('j') => *scroll = scroll.saturating_add(1),
        KeyCode::PageUp => *scroll = scroll.saturating_sub(page_rows.max(1)),
        KeyCode::PageDown => *scroll = scroll.saturating_add(page_rows.max(1)),
        KeyCode::Home | KeyCode::Char('g') => *scroll = 0,
        KeyCode::End | KeyCode::Char('G') => *scroll = usize::MAX,
        _ => {}
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Intent {
    None,
    Quit,
    Act(ServiceAction, String),
}

#[derive(Default)]
pub(super) struct MainUi {
    pub(super) services: Vec<Service>,
    pub(super) selected: usize,
    pub(super) list_scroll: usize,
    pub(super) search: String,
    pub(super) search_cursor: usize,
    pub(super) search_editing: bool,
    pub(super) state_filter: StateFilter,
    pub(super) sort_order: SortOrder,
    pub(super) active_service: Option<String>,
    pub(super) page: Page,
    pub(super) help: Option<Reader>,
    pub(super) message: Option<Reader>,
    pub(super) initial_loading: bool,
    pub(super) unavailable: Option<String>,
    pub(super) notice: Option<(Notice, std::time::Instant)>,
    pub(super) viewport: (u16, u16),
}

impl MainUi {
    pub(super) fn complete_refresh(&mut self, result: Result<Vec<Service>>) {
        self.initial_loading = false;
        match result {
            Ok(services) => self.refresh(services),
            Err(error) => self.unavailable = Some(error.to_string()),
        }
    }

    pub(super) fn apply_watch_event(&mut self, event: WatchEvent) {
        match event {
            WatchEvent::ServiceUpdated { service } => {
                let mut next = self.services.clone();
                if let Some(existing) = next.iter_mut().find(|item| item.name == service.name) {
                    *existing = service;
                } else {
                    next.push(service);
                    next.sort_by(|left, right| left.name.cmp(&right.name));
                }
                self.initial_loading = false;
                self.refresh(next);
            }
            WatchEvent::ServiceRemoved { name } => {
                let mut next = self.services.clone();
                next.retain(|item| item.name != name);
                self.initial_loading = false;
                self.refresh(next);
            }
            WatchEvent::ManagerClosing { reason } => {
                self.initial_loading = false;
                self.unavailable = Some(format!("manager closing ({reason:?}); reconnecting"));
            }
        }
    }

    pub(super) fn has_active_filter(&self) -> bool {
        !self.search.trim().is_empty() || self.state_filter != StateFilter::All
    }

    pub(super) fn has_view_bar(&self) -> bool {
        self.search_editing
            || !self.search.is_empty()
            || self.state_filter != StateFilter::All
            || self.sort_order != SortOrder::Name
    }

    pub(super) fn visible_indices(&self) -> Vec<usize> {
        let query = self.search.trim();
        let filtering = !query.is_empty() || self.state_filter != StateFilter::All;
        if !filtering && self.sort_order == SortOrder::Name {
            return (0..self.services.len()).collect();
        }
        let mut matched: Vec<(usize, u8)> = self
            .services
            .iter()
            .enumerate()
            .filter(|(_, service)| self.state_filter.matches(&service.state))
            .filter_map(|(index, service)| match_service(service, query).map(|tier| (index, tier)))
            .collect();
        if !query.is_empty() {
            matched.sort_by(|&(ai, at), &(bi, bt)| {
                let a = &self.services[ai];
                let b = &self.services[bi];
                at.cmp(&bt)
                    .then_with(|| match self.sort_order {
                        SortOrder::Name => std::cmp::Ordering::Equal,
                        SortOrder::State => state_rank(&a.state).cmp(&state_rank(&b.state)),
                    })
                    .then_with(|| a.name.cmp(&b.name))
                    .then_with(|| ai.cmp(&bi))
            });
        } else if self.sort_order == SortOrder::State {
            matched.sort_by(|&(ai, _), &(bi, _)| {
                let a = &self.services[ai];
                let b = &self.services[bi];
                state_rank(&a.state)
                    .cmp(&state_rank(&b.state))
                    .then_with(|| a.name.cmp(&b.name))
                    .then_with(|| ai.cmp(&bi))
            });
        }
        matched.into_iter().map(|(index, _)| index).collect()
    }

    pub(super) fn visible_service(&self, visible_index: usize) -> Option<&Service> {
        let visible = self.visible_indices();
        visible
            .get(visible_index)
            .and_then(|&index| self.services.get(index))
    }

    pub(super) fn selected_service(&self) -> Option<&Service> {
        if !matches!(self.page, Page::Services) {
            if let Some(service) = self
                .active_service
                .as_deref()
                .and_then(|name| self.services.iter().find(|s| s.name == name))
            {
                return Some(service);
            }
        }
        self.visible_service(self.selected)
    }

    pub(super) fn clamp_list_scroll(&mut self, visible_len: usize, rows: usize) {
        let rows = rows.max(1);
        if visible_len == 0 {
            self.selected = 0;
            self.list_scroll = 0;
            return;
        }
        self.selected = self.selected.min(visible_len - 1);
        let max_scroll = visible_len.saturating_sub(rows);
        self.list_scroll = self
            .list_scroll
            .min(max_scroll)
            .min(self.selected)
            .max(self.selected.saturating_sub(rows - 1));
    }

    fn sync_selection(&mut self, previous_name: Option<&str>, rows: usize) {
        let visible = self.visible_indices();
        let matched = previous_name.and_then(|name| {
            visible
                .iter()
                .position(|&index| self.services[index].name == name)
        });
        self.selected =
            matched.unwrap_or_else(|| self.selected.min(visible.len().saturating_sub(1)));
        self.clamp_list_scroll(visible.len(), rows);
    }

    pub(super) fn refresh(&mut self, services: Vec<Service>) {
        let on_subpage = !matches!(self.page, Page::Services);
        let current_name = if on_subpage {
            self.active_service
                .clone()
                .or_else(|| self.selected_service().map(|s| s.name.clone()))
        } else {
            self.selected_service().map(|s| s.name.clone())
        };
        let exists = current_name
            .as_deref()
            .is_some_and(|name| services.iter().any(|s| s.name == name));
        if current_name.is_some() && !exists {
            self.page = Page::Services;
            self.active_service = None;
        }
        self.initial_loading = false;
        self.services = services;
        self.unavailable = None;
        let visible = self.visible_indices();
        let matched = current_name.as_deref().and_then(|name| {
            visible
                .iter()
                .position(|&index| self.services[index].name == name)
        });
        self.selected =
            matched.unwrap_or_else(|| self.selected.min(visible.len().saturating_sub(1)));
        if visible.is_empty() {
            self.list_scroll = 0;
        } else {
            self.list_scroll = self.list_scroll.min(self.selected);
        }
    }

    pub(super) fn notice(&self, now: std::time::Instant) -> Option<&Notice> {
        self.notice
            .as_ref()
            .filter(|(_, until)| now < *until)
            .map(|(notice, _)| notice)
    }

    fn move_list(&mut self, next: usize, visible_len: usize, rows: usize) {
        if visible_len == 0 {
            self.selected = 0;
            self.list_scroll = 0;
            return;
        }
        self.selected = next.min(visible_len - 1);
        self.clamp_list_scroll(visible_len, rows);
    }

    fn search_prev_boundary(&self) -> usize {
        self.search[..self.search_cursor]
            .grapheme_indices(true)
            .next_back()
            .map(|(idx, _)| idx)
            .unwrap_or(0)
    }

    fn search_next_boundary(&self) -> usize {
        self.search[self.search_cursor..]
            .grapheme_indices(true)
            .nth(1)
            .map(|(idx, _)| self.search_cursor + idx)
            .unwrap_or(self.search.len())
    }

    fn handle_search_key(&mut self, key: KeyCode, modifiers: KeyModifiers, rows: usize) {
        let ctrl = modifiers.contains(KeyModifiers::CONTROL);
        let alt = modifiers.contains(KeyModifiers::ALT);
        let visible_len = self.visible_indices().len();
        match key {
            KeyCode::Esc => {
                let prev = self.selected_service().map(|s| s.name.clone());
                self.search_editing = false;
                self.search.clear();
                self.search_cursor = 0;
                self.sync_selection(prev.as_deref(), rows);
            }
            KeyCode::Enter => {
                self.search_editing = false;
            }
            KeyCode::Up => {
                self.move_list(self.selected.saturating_sub(1), visible_len, rows);
            }
            KeyCode::Down => {
                self.move_list(self.selected.saturating_add(1), visible_len, rows);
            }
            KeyCode::Char('p') if ctrl => {
                self.move_list(self.selected.saturating_sub(1), visible_len, rows);
            }
            KeyCode::Char('n') if ctrl => {
                self.move_list(self.selected.saturating_add(1), visible_len, rows);
            }
            KeyCode::PageUp => {
                self.move_list(self.selected.saturating_sub(rows.max(1)), visible_len, rows);
            }
            KeyCode::PageDown => {
                self.move_list(self.selected.saturating_add(rows.max(1)), visible_len, rows);
            }
            KeyCode::Left => {
                self.search_cursor = self.search_prev_boundary();
            }
            KeyCode::Right => {
                self.search_cursor = self.search_next_boundary();
            }
            KeyCode::Home => {
                self.search_cursor = 0;
            }
            KeyCode::End => {
                self.search_cursor = self.search.len();
            }
            KeyCode::Backspace => {
                if self.search_cursor > 0 {
                    let prev_service = self.selected_service().map(|s| s.name.clone());
                    let start = self.search_prev_boundary();
                    self.search.replace_range(start..self.search_cursor, "");
                    self.search_cursor = start;
                    self.sync_selection(prev_service.as_deref(), rows);
                }
            }
            KeyCode::Delete => {
                if self.search_cursor < self.search.len() {
                    let prev_service = self.selected_service().map(|s| s.name.clone());
                    let end = self.search_next_boundary();
                    self.search.replace_range(self.search_cursor..end, "");
                    self.sync_selection(prev_service.as_deref(), rows);
                }
            }
            KeyCode::Char('u') if ctrl => {
                if !self.search.is_empty() {
                    let prev_service = self.selected_service().map(|s| s.name.clone());
                    self.search.clear();
                    self.search_cursor = 0;
                    self.sync_selection(prev_service.as_deref(), rows);
                }
            }
            KeyCode::Char('w') if ctrl => {
                if self.search_cursor > 0 {
                    let prev_service = self.selected_service().map(|s| s.name.clone());
                    let prefix = &self.search[..self.search_cursor];
                    let trimmed = prefix.trim_end();
                    let start = trimmed
                        .rfind(char::is_whitespace)
                        .map(|idx| idx + trimmed[idx..].chars().next().map_or(0, char::len_utf8))
                        .unwrap_or(0);
                    self.search.replace_range(start..self.search_cursor, "");
                    self.search_cursor = start;
                    self.sync_selection(prev_service.as_deref(), rows);
                }
            }
            KeyCode::Char(c) if !ctrl && !alt && !c.is_control() => {
                let prev_service = self.selected_service().map(|s| s.name.clone());
                self.search.insert(self.search_cursor, c);
                self.search_cursor += c.len_utf8();
                self.sync_selection(prev_service.as_deref(), rows);
            }
            _ => {}
        }
    }

    #[cfg(test)]
    pub(super) fn key(&mut self, key: KeyCode, pending: bool, rows: usize) -> Intent {
        self.key_event(key, KeyModifiers::NONE, pending, rows)
    }

    pub(super) fn key_event(
        &mut self,
        key: KeyCode,
        modifiers: KeyModifiers,
        pending: bool,
        rows: usize,
    ) -> Intent {
        if let Some(help) = &mut self.help {
            if matches!(key, KeyCode::Esc | KeyCode::Char('q')) || is_help_key(key) {
                self.help = None;
            } else {
                help.key(key, rows);
            }
            return Intent::None;
        }
        if let Some(message) = &mut self.message {
            if matches!(key, KeyCode::Esc | KeyCode::Char('q')) {
                self.message = None;
            } else {
                message.key(key, rows);
            }
            return Intent::None;
        }
        if matches!(self.page, Page::Services) && self.search_editing {
            self.handle_search_key(key, modifiers, rows);
            return Intent::None;
        }
        if is_help_key(key) {
            let (title, keys) = match self.page {
                Page::Services => (
                    "Help / services",
                    "↑↓ / j k  Select service\npgup / pgdn  Move by a page\nctrl+u / ctrl+d  Move by half a page\nhome / g, end / G  First / last service\n/  Search by name, path, or state:\nf  Cycle state filter (all / running / issues / stopped)\no  Sort by name or state\nenter  Open actions\nesc  Clear filter or quit\nq  Quit from main",
                ),
                Page::Actions { .. } => (
                    "Help / actions",
                    "↑↓ / j k  Select action\nenter  Run selected action\npgup / pgdn  Move by a page\nhome / end  First / last action\nesc / q  Back from actions",
                ),
                Page::ConfirmDisable { .. } => (
                    "Help / disable",
                    "↑↓ / j k  Select Cancel or Disable\nenter  Confirm selection\nesc / q  Cancel",
                ),
            };
            let mut text = format!("{keys}\nctrl+c  Quit; wait for pending action");
            if matches!(self.page, Page::Actions { .. }) {
                if let Some(service) = self.selected_service() {
                    if service.name.width() > 24 || service.directory.width() > 40 {
                        text.push_str(&format!(
                            "\n\nService: {}\nDirectory: {}",
                            service.name, service.directory
                        ));
                    }
                }
            }
            if pending {
                text.push_str("\n\nOperation in progress: further actions are blocked.");
            }
            if let Some(error) = &self.unavailable {
                text.push_str(&format!("\n\nManager unavailable; data is stale:\n{error}"));
            }
            self.help = Some(Reader::new(title, text));
            return Intent::None;
        }
        if self.initial_loading {
            return if matches!(key, KeyCode::Esc | KeyCode::Char('q')) {
                Intent::Quit
            } else {
                Intent::None
            };
        }
        let ctrl = modifiers.contains(KeyModifiers::CONTROL);
        let alt = modifiers.contains(KeyModifiers::ALT);
        let mut action = None;
        match &mut self.page {
            Page::Services => {
                let visible_len = self.visible_indices().len();
                match key {
                    KeyCode::Esc => {
                        if self.has_active_filter() {
                            let prev = self.selected_service().map(|s| s.name.clone());
                            self.search.clear();
                            self.search_cursor = 0;
                            self.state_filter = StateFilter::All;
                            self.sync_selection(prev.as_deref(), rows);
                        } else {
                            return Intent::Quit;
                        }
                    }
                    KeyCode::Char('q') if !ctrl && !alt => return Intent::Quit,
                    KeyCode::Char('/') if !ctrl && !alt && !self.services.is_empty() => {
                        self.search_editing = true;
                        self.search_cursor = self.search.len();
                    }
                    KeyCode::Char('f') if !ctrl && !alt && !self.services.is_empty() => {
                        let prev = self.selected_service().map(|s| s.name.clone());
                        self.state_filter = self.state_filter.next();
                        self.sync_selection(prev.as_deref(), rows);
                    }
                    KeyCode::Char('o') if !ctrl && !alt && !self.services.is_empty() => {
                        let prev = self.selected_service().map(|s| s.name.clone());
                        self.sort_order = self.sort_order.toggle();
                        self.sync_selection(prev.as_deref(), rows);
                    }
                    KeyCode::Up | KeyCode::Char('k') if !ctrl && !alt => {
                        self.move_list(self.selected.saturating_sub(1), visible_len, rows);
                    }
                    KeyCode::Down | KeyCode::Char('j') if !ctrl && !alt => {
                        self.move_list(self.selected.saturating_add(1), visible_len, rows);
                    }
                    KeyCode::PageUp => {
                        self.move_list(
                            self.selected.saturating_sub(rows.max(1)),
                            visible_len,
                            rows,
                        );
                    }
                    KeyCode::PageDown => {
                        self.move_list(
                            self.selected.saturating_add(rows.max(1)),
                            visible_len,
                            rows,
                        );
                    }
                    KeyCode::Char('u') if ctrl => {
                        self.move_list(
                            self.selected.saturating_sub((rows / 2).max(1)),
                            visible_len,
                            rows,
                        );
                    }
                    KeyCode::Char('d') if ctrl => {
                        self.move_list(
                            self.selected.saturating_add((rows / 2).max(1)),
                            visible_len,
                            rows,
                        );
                    }
                    KeyCode::Home | KeyCode::Char('g') if !ctrl && !alt => {
                        self.move_list(0, visible_len, rows);
                    }
                    KeyCode::End | KeyCode::Char('G') if !ctrl && !alt => {
                        self.move_list(visible_len.saturating_sub(1), visible_len, rows);
                    }
                    KeyCode::Enter => {
                        if let Some(name) = self.selected_service().map(|s| s.name.clone()) {
                            self.active_service = Some(name);
                            self.page = Page::Actions {
                                selected: 0,
                                scroll: 0,
                            };
                        }
                    }
                    _ if !ctrl && !alt => action = ServiceAction::from_key(key),
                    _ => {}
                }
            }
            Page::Actions { selected, scroll } => match key {
                KeyCode::Esc | KeyCode::Char('q') => {
                    let prev = self.active_service.take();
                    self.page = Page::Services;
                    self.sync_selection(prev.as_deref(), rows);
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    *selected = selected.saturating_sub(1);
                    *scroll = (*scroll).min(*selected);
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    *selected = (*selected + 1).min(ServiceAction::ALL.len() - 1);
                    *scroll = selected.saturating_sub(rows.saturating_sub(1));
                }
                KeyCode::Enter => action = Some(ServiceAction::ALL[*selected]),
                KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End => {
                    *selected = match key {
                        KeyCode::PageUp => selected.saturating_sub(rows.max(1)),
                        KeyCode::PageDown => selected
                            .saturating_add(rows.max(1))
                            .min(ServiceAction::ALL.len() - 1),
                        KeyCode::Home => 0,
                        KeyCode::End => ServiceAction::ALL.len() - 1,
                        _ => unreachable!(),
                    };
                    *scroll = (*scroll)
                        .min(*selected)
                        .max(selected.saturating_sub(rows.saturating_sub(1)));
                }
                _ if !ctrl && !alt => action = ServiceAction::from_key(key),
                _ => {}
            },
            Page::ConfirmDisable { confirm, menu } => match key {
                KeyCode::Esc | KeyCode::Char('q') => {
                    if let Some((selected, scroll)) = *menu {
                        self.page = Page::Actions {
                            selected,
                            scroll: scroll.max(selected.saturating_sub(rows.saturating_sub(1))),
                        };
                    } else {
                        let prev = self.active_service.take();
                        self.page = Page::Services;
                        self.sync_selection(prev.as_deref(), rows);
                    }
                }
                KeyCode::Up | KeyCode::Char('k') => *confirm = false,
                KeyCode::Down | KeyCode::Char('j') => *confirm = true,
                KeyCode::Enter if *confirm => {
                    if !pending && self.unavailable.is_none() {
                        if let Some(name) = self.selected_service().map(|s| s.name.clone()) {
                            self.active_service = None;
                            self.page = Page::Services;
                            self.sync_selection(Some(&name), rows);
                            return Intent::Act(ServiceAction::Disable, name);
                        }
                    }
                }
                KeyCode::Enter => {
                    if let Some((selected, scroll)) = *menu {
                        self.page = Page::Actions {
                            selected,
                            scroll: scroll.max(selected.saturating_sub(rows.saturating_sub(1))),
                        };
                    } else {
                        let prev = self.active_service.take();
                        self.page = Page::Services;
                        self.sync_selection(prev.as_deref(), rows);
                    }
                }
                _ => {}
            },
        }
        if !pending && self.unavailable.is_none() {
            if let (Some(action), Some(service)) = (action, self.selected_service()) {
                let name = service.name.clone();
                let editable = service.config_file.is_some();
                if action == ServiceAction::Edit && !editable {
                    self.message = Some(Reader::new(
                        "Edit unavailable",
                        "Run services have no editable configuration.",
                    ));
                } else if action == ServiceAction::Disable {
                    self.active_service = Some(name);
                    self.page = Page::ConfirmDisable {
                        confirm: false,
                        menu: match self.page {
                            Page::Actions { selected, scroll } => Some((selected, scroll)),
                            _ => None,
                        },
                    };
                } else {
                    return Intent::Act(action, name);
                }
            }
        }
        Intent::None
    }
}
