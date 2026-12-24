use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use futures::Future;
use fuzzy_matcher::{skim::SkimMatcherV2, FuzzyMatcher};
use indexmap::IndexMap;
use itertools::Itertools;
use ratatui::{
  layout::{Constraint, Direction, Layout, Margin, Position, Rect},
  style::{Color, Modifier, Style},
  text::{Line, Span},
  widgets::{
    Block, BorderType, Borders, Clear, List, ListItem, ListState, Paragraph, Scrollbar, ScrollbarOrientation,
    ScrollbarState, Wrap,
  },
};
use tokio::{
  io::AsyncBufReadExt,
  sync::mpsc::{self, UnboundedSender},
  task::JoinHandle,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use tui_input::{backend::crossterm::EventHandler, Input};

use std::{
  collections::{HashMap, HashSet},
  process::Stdio,
  time::Duration,
};

use super::{block_title, logger::Logger, Component, Frame};
use crate::{
  action::Action,
  ansi::{AnsiColor, AnsiStyle},
  event::Event,
  format::{format_bytes, format_duration, format_systemd_timestamp, summarize_schedules},
  journal::{parse_json_log_line, LogEntry},
  systemd::{
    self, diagnose_missing_logs, parse_journalctl_error, Scope, UnitFile, UnitId, UnitKind, UnitRuntimeInfo, UnitScope,
    UnitWithStatus,
  },
  unit_details::{self, UnitDetails, UnitToLookUp},
};

#[derive(Debug, Default, Copy, Clone, PartialEq)]
pub enum Mode {
  #[default]
  ServiceList,
  /// Typing a search in the bottom line
  Search,
  Help,
  ActionMenu,
  Processing,
  Error,
  SignalMenu,
  StatusFilter,
  UserMenu,
  UnitExplanation,
  CommandPalette,
}

#[derive(Debug, Default, Copy, Clone, Eq, PartialEq)]
pub enum LogOrder {
  #[default]
  NewestFirst,
  OldestFirst,
}

#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash)]
pub enum UnitStatus {
  // Unit form
  Template,
  // Unit type
  Service,
  Timer,
  Other,
  // Activation state
  Active,
  Inactive,
  Failed,
  // Enablement state
  Enabled,
  Disabled,
  Static,
  Masked,
  // Load state
  Loaded,
  NotFound,
}

impl UnitStatus {
  pub const ALL: [UnitStatus; 13] = [
    UnitStatus::Template,
    UnitStatus::Service,
    UnitStatus::Timer,
    UnitStatus::Other,
    UnitStatus::Active,
    UnitStatus::Inactive,
    UnitStatus::Failed,
    UnitStatus::Enabled,
    UnitStatus::Disabled,
    UnitStatus::Static,
    UnitStatus::Masked,
    UnitStatus::Loaded,
    UnitStatus::NotFound,
  ];

  const NONE: [UnitStatus; 0] = [];

  /// Hidden by default on first run: templates aren't concrete units and
  /// not-found units are dangling references that can't be started.
  const DEFAULT_HIDDEN: [UnitStatus; 2] = [UnitStatus::Template, UnitStatus::NotFound];

  pub fn from_label(label: &str) -> Option<UnitStatus> {
    UnitStatus::ALL.into_iter().find(|status| status.label() == label)
  }

  fn default_visible() -> HashSet<UnitStatus> {
    UnitStatus::ALL.into_iter().filter(|s| !UnitStatus::DEFAULT_HIDDEN.contains(s)).collect()
  }

  /// The statuses to show for a `--filter` list. Within each category the filter mentions,
  /// only the listed statuses are shown; categories it doesn't mention keep their defaults.
  /// So `failed` means "failed units, of any type or enablement", and `failed,timers` means
  /// failed timers.
  fn visible_for_filter(filter: &[UnitStatus]) -> HashSet<UnitStatus> {
    let mut visible = UnitStatus::default_visible();
    for (_, members) in STATUS_CATEGORIES {
      if members.iter().any(|status| filter.contains(status)) {
        for status in *members {
          if filter.contains(status) {
            visible.insert(*status);
          } else {
            visible.remove(status);
          }
        }
      }
    }
    visible
  }

  pub fn label(&self) -> &'static str {
    match self {
      UnitStatus::Template => "templates",
      UnitStatus::Service => "services",
      UnitStatus::Timer => "timers",
      UnitStatus::Other => "other",
      UnitStatus::Active => "active",
      UnitStatus::Inactive => "inactive",
      UnitStatus::Failed => "failed",
      UnitStatus::Enabled => "enabled",
      UnitStatus::Disabled => "disabled",
      UnitStatus::Static => "static",
      UnitStatus::Masked => "masked",
      UnitStatus::Loaded => "loaded",
      UnitStatus::NotFound => "not-found",
    }
  }

  fn shortcut_key(&self) -> KeyCode {
    match self {
      UnitStatus::Template => KeyCode::Char('p'),
      UnitStatus::Service => KeyCode::Char('v'),
      UnitStatus::Timer => KeyCode::Char('t'),
      UnitStatus::Other => KeyCode::Char('o'),
      UnitStatus::Active => KeyCode::Char('c'),
      UnitStatus::Inactive => KeyCode::Char('i'),
      UnitStatus::Failed => KeyCode::Char('f'),
      UnitStatus::Enabled => KeyCode::Char('e'),
      UnitStatus::Disabled => KeyCode::Char('d'),
      UnitStatus::Static => KeyCode::Char('s'),
      UnitStatus::Masked => KeyCode::Char('m'),
      UnitStatus::Loaded => KeyCode::Char('l'),
      UnitStatus::NotFound => KeyCode::Char('u'),
    }
  }

  fn unit_kind_bucket(kind: UnitKind) -> UnitStatus {
    match kind {
      UnitKind::Service => UnitStatus::Service,
      UnitKind::Timer => UnitStatus::Timer,
      UnitKind::Other => UnitStatus::Other,
    }
  }

  /// Map a unit's ActiveState to a filter bucket. Transitional states
  /// (activating/deactivating) are momentary, so they get lumped into the
  /// nearest stable bucket rather than getting their own checkboxes.
  fn activation_bucket(state: &str) -> UnitStatus {
    match state {
      "active" | "reloading" => UnitStatus::Active,
      "failed" => UnitStatus::Failed,
      // inactive, activating, deactivating, maintenance
      _ => UnitStatus::Inactive,
    }
  }

  /// Map a unit's UnitFileState to a filter bucket. Unknown or future states
  /// return None, meaning the unit is never filtered out on enablement.
  fn enablement_bucket(state: &str) -> Option<UnitStatus> {
    match state {
      // alias/indirect/linked follow another unit's enablement, so "enabled"
      // is the closest fit
      "enabled" | "enabled-runtime" | "alias" | "indirect" | "linked" | "linked-runtime" => Some(UnitStatus::Enabled),
      // no [Install] section / not user-managed
      "static" | "generated" | "transient" => Some(UnitStatus::Static),
      "disabled" => Some(UnitStatus::Disabled),
      "masked" | "masked-runtime" => Some(UnitStatus::Masked),
      _ => None,
    }
  }

  /// Map a unit's LoadState to a filter bucket. A "masked" load state counts
  /// as loaded here; visibility of masked units is governed by the Masked
  /// enablement filter instead.
  fn load_bucket(state: &str) -> UnitStatus {
    match state {
      "not-found" | "bad-setting" | "error" => UnitStatus::NotFound,
      _ => UnitStatus::Loaded,
    }
  }
}

const STATUS_CATEGORIES: &[(&str, &[UnitStatus])] = &[
  ("Form", &[UnitStatus::Template]),
  ("Type", &[UnitStatus::Service, UnitStatus::Timer, UnitStatus::Other]),
  ("Activation", &[UnitStatus::Active, UnitStatus::Inactive, UnitStatus::Failed]),
  ("Enablement", &[UnitStatus::Enabled, UnitStatus::Disabled, UnitStatus::Static, UnitStatus::Masked]),
  ("Load", &[UnitStatus::Loaded, UnitStatus::NotFound]),
];

#[derive(Clone, Copy)]
pub struct Theme {
  pub primary: Color,   // Cyan (dark) / Blue (light) - used in help popup
  pub accent: Color,    // LightGreen (dark) / Green (light) - borders
  pub kbd: Color,       // Gray (dark, appears white-ish) / Blue (light) - keyboard shortcuts
  pub muted: Color,     // Gray (dark) / DarkGray (light)
  pub muted_alt: Color, // DarkGray (dark) / Reset (light)
}

impl Default for Theme {
  fn default() -> Self {
    Self::detect()
  }
}

impl Theme {
  pub fn detect() -> Self {
    let is_light = terminal_light::luma().is_ok_and(|luma| luma > 0.5);

    if is_light {
      Self {
        primary: Color::Blue,
        accent: Color::Green,
        kbd: Color::Blue,
        muted: Color::DarkGray,
        muted_alt: Color::Reset,
      }
    } else {
      Self {
        primary: Color::Cyan,
        accent: Color::LightGreen,
        kbd: Color::Gray, // appears white-ish when bold on dark terminals
        muted: Color::Gray,
        muted_alt: Color::DarkGray,
      }
    }
  }
}

/// Whose units to list, by the user each unit runs as.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum UserFilter {
  #[default]
  All,
  Only(String),
}

/// Whether to list units that nobody wrote for this machine: those that came with packages, and
/// those systemd generates.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum PackageUnits {
  #[default]
  Shown,
  Hidden,
}

/// A row of the units list
#[derive(Clone)]
pub struct MatchedUnit {
  pub unit: UnitWithStatus,
  /// Fuzzy match indices for highlighting
  pub match_indices: Vec<usize>,
  /// The timers that start this unit. Those that would be listed themselves are part of this row
  /// instead of having their own.
  pub timers: Vec<UnitTimer>,
}

impl MatchedUnit {
  pub fn new(unit: UnitWithStatus) -> Self {
    Self { unit, match_indices: vec![], timers: vec![] }
  }

  /// Whether the unit and each of its timers are enabled, which the commands offered for them depend on
  fn enablement_states(&self) -> Vec<(UnitId, Option<String>)> {
    let units = std::iter::once(&self.unit).chain(self.timers.iter().map(|timer| &timer.unit));
    units.map(|unit| (unit.id(), unit.enablement_state.clone())).collect()
  }

  /// When the unit's timers start it, shortened to fit in the list. `None` without timers.
  fn schedule_summary(&self) -> Option<String> {
    (!self.timers.is_empty()).then(|| self.timers.iter().map(UnitTimer::summary).join(", "))
  }
}

/// A timer that starts another unit
#[derive(Clone)]
pub struct UnitTimer {
  pub unit: UnitWithStatus,
  /// Its schedules as unit file directives, e.g. `OnCalendar=*-*-* 08:00:00`
  pub schedules: Vec<String>,
}

impl UnitTimer {
  fn summary(&self) -> String {
    let schedule = summarize_schedules(&self.schedules);
    if self.unit.is_active() {
      schedule
    } else if self.unit.is_failed() {
      format!("{schedule} (failed)")
    } else {
      format!("{schedule} (off)")
    }
  }
}

/// The unit whose logs and details to load, and the timers that start it
pub struct SelectedUnit {
  pub unit: UnitId,
  pub timers: Vec<UnitId>,
}

#[derive(Default)]
pub struct Home {
  pub scope: Scope,
  pub limit_units: Vec<String>,
  pub theme: Theme,
  pub logger: Logger,
  pub show_logger: bool,
  pub all_units: IndexMap<UnitId, UnitWithStatus>,
  pub filtered_units: StatefulList<MatchedUnit>,
  pub logs: Vec<LogEntry>,
  pub logs_scroll_offset: u16,
  /// Maximum wrapped-line scroll offset calculated during the most recent render.
  pub logs_max_scroll_offset: u16,
  pub log_order: LogOrder,
  /// Whether new entries should keep an oldest-first view pinned to the end.
  pub follow_logs: bool,
  /// Runtime info for the currently selected unit, fetched lazily after selection
  pub runtime_info: Option<UnitRuntimeInfo>,
  /// Runtime info for the timers that start the selected unit, fetched along with its own
  pub timer_info: HashMap<UnitId, UnitRuntimeInfo>,
  pub mode: Mode,
  pub previous_mode: Option<Mode>,
  pub filter_return_mode: Mode,
  pub input: Input,
  pub menu_items: StatefulList<MenuItem>,
  pub command_input: Input,
  pub command_items: StatefulList<CommandItem>,
  pub command_palette_return_mode: Mode,
  /// The unit selected when the command palette was opened, which its unit commands are for
  pub command_palette_unit: Option<UnitId>,
  pub cancel_token: Option<CancellationToken>,
  pub spinner_tick: u8,
  pub error_message: String,
  pub refresh_error_shown: bool,
  pub action_tx: Option<mpsc::UnboundedSender<Action>>,
  pub journalctl_tx: Option<std::sync::mpsc::Sender<SelectedUnit>>,
  pub fuzzy_matcher: SkimMatcherV2,
  pub filtered_statuses: HashSet<UnitStatus>,
  pub filter_cursor: usize,
  /// Whose units are listed
  pub user_filter: UserFilter,
  /// Whether units that nobody wrote for this machine are listed
  pub package_units: PackageUnits,
  /// Who the user manager's units run as
  pub current_user: String,
  /// Each unit's user, origin and timer schedules. `None` until they're first loaded, soon after
  /// startup.
  pub unit_details: Option<HashMap<UnitId, UnitDetails>>,
  /// How many lookups for `unit_details` haven't come back yet
  pub pending_details_lookups: usize,
  /// Whether `App` is about to open an editor or pager. Until it has closed or failed to open, keys
  /// and clicks are ignored: they were meant for it, and would act on the list instead.
  is_opening_program: bool,
  /// Number of units excluded by the filters (before fuzzy search), shown in the services panel
  /// title.
  pub hidden_count: usize,
  /// Inner (border-excluded) area of the logs panel, as of the most recent render.
  pub logs_panel_inner: Rect,
  /// Area of the services list panel, as of the most recent render.
  pub services_panel: Rect,
  /// Active mouse-drag text selection in the logs panel: (anchor, cursor), in absolute screen
  /// coordinates.
  pub logs_selection: Option<(Position, Position)>,
  /// Text extracted from the current `logs_selection`, computed at render time.
  pub selected_log_text: String,
  /// Most recent mouse position, in absolute screen coordinates.
  pub mouse_position: Position,
  /// Copyable fields in the details pane (rect on screen -> full text to copy), as of the most
  /// recent render.
  pub copyable_fields: Vec<(Rect, String)>,
  /// A transient toast message and when it was shown.
  pub toast: Option<(String, std::time::Instant)>,
  /// Screen rects of each filter item line in the status filter popup, paired with the filter
  /// index they correspond to, as of the most recent render. Empty when the popup isn't shown.
  pub filter_item_rects: Vec<(Rect, usize)>,
  /// Area of the status filter popup, as of the most recent render.
  pub filter_popup_rect: Rect,
  /// Screen rects of each item line in the action/signal menu popup, paired with the item
  /// index they correspond to, as of the most recent render. Empty when the popup isn't shown.
  pub menu_item_rects: Vec<(Rect, usize)>,
  /// Area of the action/signal menu popup, as of the most recent render.
  pub menu_popup_rect: Rect,
  /// Screen rects of each command in the command palette, paired with its index.
  pub command_item_rects: Vec<(Rect, usize)>,
  /// Area of the command palette popup, as of the most recent render.
  pub command_popup_rect: Rect,
  /// Screen rect of the clickable description in the details pane, as of the most recent render.
  /// `Some` only when the selected unit has a baked-in explanation.
  pub explanation_button_rect: Option<Rect>,
}

pub struct MenuItem {
  pub name: String,
  pub action: Action,
  pub key: Option<KeyCode>,
}

pub struct CommandItem {
  pub name: String,
  pub category: String,
  pub shortcut: String,
  pub actions: Vec<Action>,
}

impl CommandItem {
  fn new(
    name: impl Into<String>,
    category: impl Into<String>,
    shortcut: impl Into<String>,
    actions: Vec<Action>,
  ) -> Self {
    Self { name: name.into(), category: category.into(), shortcut: shortcut.into(), actions }
  }

  fn search_text(&self) -> String {
    format!("{} {} {}", self.name, self.category, self.shortcut)
  }
}

impl MenuItem {
  pub fn new(name: &str, action: Action, key: Option<KeyCode>) -> Self {
    Self { name: name.to_owned(), action, key }
  }

  pub fn key_string(&self) -> String {
    if let Some(key) = self.key {
      format!("{key}")
    } else {
      String::new()
    }
  }
}

pub struct StatefulList<T> {
  state: ListState,
  items: Vec<T>,
}

impl<T> Default for StatefulList<T> {
  fn default() -> Self {
    Self::with_items(vec![])
  }
}

impl<T> StatefulList<T> {
  pub fn with_items(items: Vec<T>) -> StatefulList<T> {
    StatefulList { state: ListState::default(), items }
  }

  #[allow(dead_code)]
  fn selected_mut(&mut self) -> Option<&mut T> {
    if self.items.is_empty() {
      return None;
    }
    match self.state.selected() {
      Some(i) => Some(&mut self.items[i]),
      None => None,
    }
  }

  fn selected(&self) -> Option<&T> {
    if self.items.is_empty() {
      return None;
    }
    match self.state.selected() {
      Some(i) => Some(&self.items[i]),
      None => None,
    }
  }

  fn next(&mut self) {
    if self.items.is_empty() {
      self.state.select(None);
      return;
    }
    let i = match self.state.selected() {
      Some(i) => {
        if i >= self.items.len().saturating_sub(1) {
          0
        } else {
          i + 1
        }
      },
      None => 0,
    };
    self.state.select(Some(i));
  }

  fn previous(&mut self) {
    if self.items.is_empty() {
      self.state.select(None);
      return;
    }
    let i = match self.state.selected() {
      Some(i) => {
        if i == 0 {
          self.items.len() - 1
        } else {
          i - 1
        }
      },
      None => 0,
    };
    self.state.select(Some(i));
  }

  fn select(&mut self, index: Option<usize>) {
    self.state.select(index);
  }

  fn unselect(&mut self) {
    self.state.select(None);
  }
}

impl Home {
  pub fn new(scope: Scope, limit_units: &[String], log_order: LogOrder) -> Self {
    let limit_units = limit_units.to_vec();
    let filtered_statuses = UnitStatus::default_visible();
    Self { scope, limit_units, filtered_statuses, filter_cursor: 0, log_order, follow_logs: true, ..Default::default() }
  }

  /// Start with the status filter set from `--filter`. The user can still change it in the UI.
  pub fn with_status_filter(mut self, filter: &[UnitStatus]) -> Self {
    if !filter.is_empty() {
      self.filtered_statuses = UnitStatus::visible_for_filter(filter);
    }
    self
  }

  /// Start with only `user`'s units, and with or without package units. The user can still change
  /// both in the UI.
  pub fn with_owner_filter(mut self, current_user: String, user: UserFilter, package_units: PackageUnits) -> Self {
    self.current_user = current_user;
    self.user_filter = user;
    self.package_units = package_units;
    self
  }

  fn reset_logs_viewport(&mut self) {
    self.follow_logs = true;
    self.logs_scroll_offset = match self.log_order {
      LogOrder::NewestFirst => 0,
      LogOrder::OldestFirst => u16::MAX,
    };
    self.clear_logs_selection();
  }

  fn logs_for_pager(&self) -> Vec<String> {
    match self.log_order {
      LogOrder::NewestFirst => self.logs.iter().rev().map(LogEntry::to_plain_string).collect(),
      LogOrder::OldestFirst => self.logs.iter().map(LogEntry::to_plain_string).collect(),
    }
  }

  fn unit_menu_items(&self) -> Vec<MenuItem> {
    let Some(selected) = self.filtered_units.selected() else {
      return Vec::new();
    };
    let is_template = selected.unit.is_template();
    let is_timer = selected.unit.kind() == UnitKind::Timer;
    let unit = selected.unit.id();
    let enablement = selected.unit.enablement_state.as_deref();
    let is_masked = matches!(enablement, Some("masked" | "masked-runtime"));
    let mut menu_items = if is_template {
      Vec::new()
    } else if is_timer {
      let mut items = Vec::new();
      if selected.unit.is_active() {
        items.push(MenuItem::new("Stop timer", Action::StopService(unit.clone()), Some(KeyCode::Char('t'))));
      } else if !is_masked {
        items.push(MenuItem::new("Start timer", Action::StartService(unit.clone()), Some(KeyCode::Char('s'))));
      }
      if selected.unit.is_failed() {
        items.push(MenuItem::new("Reset failed", Action::ResetFailedUnit(unit.clone()), Some(KeyCode::Char('f'))));
      }
      items
    } else {
      let mut items = Vec::new();
      match selected.unit.activation_state.as_str() {
        "active" | "reloading" => {
          items.push(MenuItem::new("Stop", Action::StopService(unit.clone()), Some(KeyCode::Char('t'))));
          if !is_masked {
            items.push(MenuItem::new("Restart", Action::RestartService(unit.clone()), Some(KeyCode::Char('r'))));
            if self.runtime_info.as_ref().is_some_and(|info| info.can_reload == Some(true)) {
              items.push(MenuItem::new("Reload", Action::ReloadUnit(unit.clone()), Some(KeyCode::Char('l'))));
            }
          }
          items.push(MenuItem::new("Kill", Action::EnterMode(Mode::SignalMenu), Some(KeyCode::Char('K'))));
        },
        "activating" => {
          items.push(MenuItem::new("Stop", Action::StopService(unit.clone()), Some(KeyCode::Char('t'))));
          items.push(MenuItem::new("Kill", Action::EnterMode(Mode::SignalMenu), Some(KeyCode::Char('K'))));
        },
        "failed" => {
          if !is_masked {
            items.push(MenuItem::new("Start", Action::StartService(unit.clone()), Some(KeyCode::Char('s'))));
          }
          items.push(MenuItem::new("Reset failed", Action::ResetFailedUnit(unit.clone()), Some(KeyCode::Char('f'))));
        },
        "deactivating" => {},
        _ if !is_masked => {
          items.push(MenuItem::new("Start", Action::StartService(unit.clone()), Some(KeyCode::Char('s'))));
        },
        _ => {},
      }
      items
    };

    match enablement {
      Some("enabled") => menu_items.push(MenuItem::new(
        if is_timer { "Disable timer" } else { "Disable" },
        Action::DisableService { unit: unit.clone(), runtime: false },
        Some(KeyCode::Char('d')),
      )),
      Some("enabled-runtime") => menu_items.push(MenuItem::new(
        if is_timer { "Disable timer" } else { "Disable" },
        Action::DisableService { unit: unit.clone(), runtime: true },
        Some(KeyCode::Char('d')),
      )),
      Some("disabled") => menu_items.push(MenuItem::new(
        if is_timer { "Enable timer" } else { "Enable" },
        Action::EnableService(unit.clone()),
        Some(KeyCode::Char('n')),
      )),
      Some("masked") => menu_items.push(MenuItem::new(
        "Unmask",
        Action::UnmaskUnit { unit: unit.clone(), runtime: false },
        Some(KeyCode::Char('u')),
      )),
      Some("masked-runtime") => menu_items.push(MenuItem::new(
        "Unmask",
        Action::UnmaskUnit { unit: unit.clone(), runtime: true },
        Some(KeyCode::Char('u')),
      )),
      _ => {},
    }
    if enablement.is_some_and(|state| !matches!(state, "masked" | "masked-runtime" | "generated" | "transient")) {
      menu_items.push(MenuItem::new("Mask", Action::MaskUnit(unit.clone()), Some(KeyCode::Char('m'))));
    }

    if is_timer && !is_template {
      if let Some(target) = self.runtime_info.as_ref().and_then(|info| info.triggered_unit.as_ref()) {
        let label = format!("Start {target} now");
        menu_items.push(MenuItem::new(
          &label,
          Action::StartService(UnitId { name: target.clone(), scope: unit.scope }),
          Some(KeyCode::Char('g')),
        ));
      }
    }

    for (index, timer) in selected.timers.iter().enumerate() {
      menu_items.extend(timer_menu_items(timer, selected.timers.len(), index));
    }

    if !is_template {
      menu_items.push(MenuItem::new(
        "Open logs in pager",
        Action::OpenLogsInPager { logs: self.logs_for_pager() },
        Some(KeyCode::Char('o')),
      ));
    }

    if let Some(Ok(_)) = &selected.unit.file_path {
      menu_items.push(MenuItem::new("Copy unit file path", Action::CopyUnitFilePath, Some(KeyCode::Char('c'))));
      let unit = selected.unit.id();
      // Editing on a remote host isn't supported yet, but viewing is
      if crate::ssh::remote_host().is_none() {
        menu_items.push(MenuItem::new(
          "Edit unit (drop-in override)",
          Action::EditUnit { unit: unit.clone(), full: false },
          Some(KeyCode::Char('e')),
        ));
        menu_items.push(MenuItem::new(
          "Edit full unit file",
          Action::EditUnit { unit: unit.clone(), full: true },
          Some(KeyCode::Char('E')),
        ));
      }
      menu_items.push(MenuItem::new("View unit file", Action::ViewUnit(unit), Some(KeyCode::Char('v'))));
    }

    menu_items
  }

  fn available_commands(&self) -> Vec<CommandItem> {
    let mut commands = Vec::new();

    // If another unit has been selected since the palette was opened, leave out what would act on it
    let selected = self.filtered_units.selected().filter(|row| Some(row.unit.id()) == self.command_palette_unit);
    if let Some(selected) = selected {
      let category = format!("Selected unit · {}", selected.unit.name);
      commands.extend(self.unit_menu_items().into_iter().map(|item| {
        let shortcut = item.key_string();
        CommandItem::new(item.name, category.clone(), shortcut, vec![item.action])
      }));
    }

    commands.extend([
      CommandItem::new("Search units", "Units", "/", vec![Action::EnterMode(Mode::Search)]),
      CommandItem::new("Filter units", "Units", "F2", vec![Action::EnterMode(Mode::StatusFilter)]),
      CommandItem::new("Choose whose units to show", "Units", "u", vec![Action::EnterMode(Mode::UserMenu)]),
      CommandItem::new(
        match self.package_units {
          PackageUnits::Shown => "Hide package units",
          PackageUnits::Hidden => "Show package units",
        },
        "Units",
        "p",
        vec![Action::TogglePackageUnits],
      ),
      CommandItem::new("Refresh units", "Units", "", vec![Action::RefreshServices, Action::RefreshUnitFiles]),
      CommandItem::new("Reverse log order", "Logs", "Ctrl+R", vec![Action::ToggleLogOrder, Action::Render]),
    ]);

    if let Some(unit) = selected.map(|row| row.unit.id()) {
      let manager = match unit.scope {
        UnitScope::Global => "system manager",
        UnitScope::User => "user manager",
      };
      commands.push(CommandItem::new(
        format!("Reload {manager} (daemon-reload)"),
        "Systemd",
        "",
        vec![Action::DaemonReload(unit)],
      ));
    }

    commands.extend([
      CommandItem::new("Toggle debug logger", "Application", "Ctrl+L", vec![Action::ToggleShowLogger]),
      CommandItem::new("Show help", "Application", "? / F1", vec![Action::ToggleHelp, Action::Render]),
      CommandItem::new("Quit", "Application", "q / Ctrl+Q", vec![Action::Quit]),
    ]);
    commands
  }

  /// Update the palette because its unit has changed, not because of a key. As in
  /// [`Self::fill_action_menu`], highlights nothing if the highlighted command is gone.
  fn update_open_command_palette(&mut self) {
    let highlighted = self.command_items.selected().map(|item| item.name.clone());
    self.refresh_command_palette();
    if self.command_items.selected().map(|item| &item.name) != highlighted.as_ref() {
      self.command_items.state.select(None);
    }
  }

  fn refresh_command_palette(&mut self) {
    let query = self.command_input.value();
    let previously_selected = self.command_items.selected().map(|item| item.name.clone());
    let mut commands = self.available_commands();

    if !query.is_empty() {
      let mut matches = commands
        .into_iter()
        .filter_map(|command| {
          self.fuzzy_matcher.fuzzy_match(&command.search_text(), query).map(|score| (score, command))
        })
        .collect_vec();
      matches.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
      commands = matches.into_iter().map(|(_, command)| command).collect();
    }

    let selected_index =
      previously_selected.and_then(|name| commands.iter().position(|command| command.name == name)).unwrap_or(0);
    self.command_items = StatefulList::with_items(commands);
    // Clicks go nowhere until the new ones are on screen
    self.command_item_rects.clear();
    if !self.command_items.items.is_empty() {
      self.command_items.state.select(Some(selected_index.min(self.command_items.items.len() - 1)));
    }
  }

  fn execute_selected_command(&self) -> Vec<Action> {
    let Some(command) = self.command_items.selected() else {
      return vec![];
    };
    let mut actions = vec![Action::EnterMode(self.command_palette_return_mode)];
    actions.extend(command.actions.clone());
    actions
  }

  pub fn set_units(&mut self, units: Vec<UnitWithStatus>) {
    self.all_units.clear();
    for unit_status in units.into_iter() {
      self.all_units.insert(unit_status.id(), unit_status);
    }
    self.refresh_filtered_units();
  }

  pub fn sort_units(&mut self) {
    self.all_units.sort_by(|_, a, _, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));
  }

  /// Merge unit file info (enablement state, file path) into existing units.
  /// Also adds units that aren't returned by ListUnits (e.g. disabled, static, masked).
  pub fn merge_unit_files(&mut self, unit_files: Vec<UnitFile>) {
    for unit_file in unit_files {
      let id = unit_file.id();
      if let Some(unit) = self.all_units.get_mut(&id) {
        // Update existing unit with enablement state and file path
        unit.enablement_state = Some(unit_file.enablement_state);
        unit.file_path = Some(Ok(unit_file.path));
      } else if unit_file.enablement_state != "generated" && unit_file.enablement_state != "alias" {
        // Add units not returned by ListUnits (disabled, static, masked, etc.)
        // Skip generated units - they're created dynamically by systemd generators and aren't user-manageable
        // Skip alias units - they're just symlinks to other units already in the list
        let new_unit = UnitWithStatus {
          name: unit_file.name,
          scope: unit_file.scope,
          description: String::new(),
          file_path: Some(Ok(unit_file.path)),
          load_state: "not-loaded".into(),
          activation_state: "inactive".into(),
          sub_state: "dead".into(),
          enablement_state: Some(unit_file.enablement_state),
        };
        self.all_units.insert(id, new_unit);
      }
    }
    self.sort_units();
    self.refresh_filtered_units();
  }

  // Update units in-place, then filter the list
  // This is inefficient but it's fast enough
  // (on gen 13 i7: ~100 microseconds to update, ~100 microseconds to filter)
  // revisit if needed
  pub fn update_units(&mut self, service_list: systemd::ServiceList) {
    let now = std::time::Instant::now();

    let refreshed_ids: std::collections::HashSet<UnitId> = service_list.units.iter().map(|u| u.id()).collect();

    for unit in service_list.units {
      if let Some(existing) = self.all_units.get_mut(&unit.id()) {
        existing.update(unit);
      } else {
        self.all_units.insert(unit.id(), unit);
      }
    }

    // ListUnits only returns *loaded* units. A unit missing from a scope we successfully
    // refreshed has been unloaded (e.g. a disabled unit unloads when it stops), so reset it
    // to the same state merge_unit_files uses for not-loaded units instead of showing its
    // last-known (stale) state forever.
    for (id, unit) in self.all_units.iter_mut() {
      if service_list.refreshed_scopes.contains(&unit.scope) && !refreshed_ids.contains(id) {
        unit.load_state = "not-loaded".into();
        unit.activation_state = "inactive".into();
        unit.sub_state = "dead".into();
      }
    }
    info!("Updated units in {:?}", now.elapsed());

    let has_new_units =
      self.unit_details.as_ref().is_some_and(|details| self.all_units.keys().any(|id| !details.contains_key(id)));
    if let (true, 0, Some(tx)) = (has_new_units, self.pending_details_lookups, &self.action_tx) {
      let _ = tx.send(Action::LookUpNewUnits);
    }

    let now = std::time::Instant::now();
    self.refresh_filtered_units();
    info!("Filtered units in {:?}", now.elapsed());
  }

  pub fn next(&mut self) {
    self.logs = vec![];
    self.runtime_info = None;
    self.timer_info.clear();
    self.filtered_units.next();
    self.get_logs();
    self.reset_logs_viewport();
  }

  pub fn previous(&mut self) {
    self.logs = vec![];
    self.runtime_info = None;
    self.timer_info.clear();
    self.filtered_units.previous();
    self.get_logs();
    self.reset_logs_viewport();
  }

  pub fn select(&mut self, index: Option<usize>, refresh_logs: bool) {
    if refresh_logs {
      self.logs = vec![];
      self.runtime_info = None;
      self.timer_info.clear();
    }
    self.filtered_units.select(index);
    if refresh_logs {
      self.get_logs();
      self.reset_logs_viewport();
    }
  }

  pub fn unselect(&mut self) {
    self.logs = vec![];
    self.runtime_info = None;
    self.timer_info.clear();
    self.filtered_units.unselect();
  }

  fn clear_logs_selection(&mut self) {
    self.logs_selection = None;
    self.selected_log_text.clear();
  }

  fn hovered_field(&self, pos: Position) -> Option<usize> {
    self.copyable_fields.iter().position(|(rect, _)| rect.contains(pos))
  }

  fn copy_with_toast(&mut self, text: &str) {
    crate::utils::copy_to_clipboard(text);
    let n = text.chars().count();
    self.show_toast(&format!("Copied {n} chars"));
  }

  fn show_toast(&mut self, msg: &str) {
    self.toast = Some((msg.to_string(), std::time::Instant::now()));
    if let Some(tx) = self.action_tx.clone() {
      tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(2100)).await;
        let _ = tx.send(Action::Render);
      });
    }
  }

  /// Draw the transient copy toast in the bottom-right corner. Must be called at the very end of
  /// `render` so nothing draws over it.
  fn render_toast(&mut self, f: &mut Frame<'_>) {
    if let Some((msg, shown_at)) = &self.toast {
      if shown_at.elapsed() < std::time::Duration::from_secs(2) {
        let area = f.area();
        let width = msg.len() as u16 + 2;
        if area.width > width && area.height > 1 {
          let toast_rect =
            Rect { x: area.right().saturating_sub(width), y: area.bottom().saturating_sub(1), width, height: 1 };
          let paragraph = Paragraph::new(Line::from(format!(" {msg} ")))
            .style(Style::default().fg(self.theme.accent).add_modifier(Modifier::REVERSED));
          f.render_widget(Clear, toast_rect);
          f.render_widget(paragraph, toast_rect);
        }
      } else {
        self.toast = None;
      }
    }
  }

  pub fn selected_service(&self) -> Option<UnitId> {
    self.filtered_units.selected().map(|m| m.unit.id())
  }

  pub fn get_logs(&mut self) {
    if let Some(selected) = self.filtered_units.selected() {
      let timers = selected.timers.iter().map(|timer| timer.unit.id()).collect();
      let selected = SelectedUnit { unit: selected.unit.id(), timers };
      if let Err(e) = self.journalctl_tx.as_ref().unwrap().send(selected) {
        warn!("Error sending unit name to journalctl thread: {}", e);
      }
    } else {
      self.logs = vec![];
    }
  }

  fn passes_status_filter(&self, unit: &UnitWithStatus) -> bool {
    let passes_form = !unit.is_template() || self.filtered_statuses.contains(&UnitStatus::Template);
    let passes_type = self.filtered_statuses.contains(&UnitStatus::unit_kind_bucket(unit.kind()));
    let passes_activation = self.filtered_statuses.contains(&UnitStatus::activation_bucket(&unit.activation_state));

    let passes_enablement = match unit.enablement_state.as_deref() {
      // Enablement state not loaded yet — don't filter on it
      None => true,
      Some(state) => match UnitStatus::enablement_bucket(state) {
        // Unknown state — don't filter on it
        None => true,
        Some(bucket) => self.filtered_statuses.contains(&bucket),
      },
    };

    let passes_load = self.filtered_statuses.contains(&UnitStatus::load_bucket(&unit.load_state));

    passes_form && passes_type && passes_activation && passes_enablement && passes_load
  }

  /// Units whose details aren't loaded yet only pass if neither filter is on. Otherwise every unit
  /// on the machine would flash up at startup.
  fn passes_owner_filter(&self, unit: &UnitId, user: &UserFilter) -> bool {
    let details = self.unit_details.as_ref().and_then(|details| details.get(unit));
    let passes_user = match user {
      UserFilter::All => true,
      UserFilter::Only(user) => details.is_some_and(|details| details.run_as == *user),
    };
    let passes_origin = match self.package_units {
      PackageUnits::Shown => true,
      PackageUnits::Hidden => details.is_some_and(|details| details.is_local),
    };
    passes_user && passes_origin
  }

  /// The rows to list for `user` before any search, and how many units the filters exclude. A timer
  /// is folded into the row of the unit it starts, if that unit is listed.
  fn listed_units(&self, user: &UserFilter) -> (Vec<MatchedUnit>, usize) {
    let visible: IndexMap<&UnitId, &UnitWithStatus> = self
      .all_units
      .iter()
      .filter(|(id, unit)| self.passes_status_filter(unit) && self.passes_owner_filter(id, user))
      .collect();

    let mut timers: HashMap<UnitId, Vec<UnitTimer>> = HashMap::new();
    let mut folded: HashSet<&UnitId> = HashSet::new();
    for (id, details) in self.unit_details.iter().flatten() {
      let Some((triggers, unit)) = details.triggers.as_ref().zip(self.all_units.get(id)) else { continue };
      let triggers = UnitId { name: triggers.clone(), scope: id.scope };
      if visible.contains_key(&triggers) {
        folded.insert(id);
        timers
          .entry(triggers)
          .or_default()
          .push(UnitTimer { unit: unit.clone(), schedules: details.schedules.clone() });
      }
    }

    let rows = visible
      .iter()
      .filter(|(id, _)| !folded.contains(*id))
      .map(|(id, unit)| {
        let mut timers = timers.remove(*id).unwrap_or_default();
        timers.sort_by(|a, b| a.unit.name.cmp(&b.unit.name));
        MatchedUnit { timers, ..MatchedUnit::new((*unit).clone()) }
      })
      .collect();
    (rows, self.all_units.len() - visible.len())
  }

  /// Handle an event and carry out the actions it leads to, so that the next key acts on the result.
  /// If they waited in the channel, a key typed quickly after `/` or `f` would still go to the list,
  /// where it could be a command. Returns the actions that are left for `App`.
  pub fn handle_event_now(&mut self, event: Option<Event>) -> Vec<Action> {
    if self.is_opening_program && matches!(event, Some(Event::Key(_) | Event::Mouse(_))) {
      return vec![];
    }
    let mut for_app = vec![];
    for action in self.handle_events(event) {
      // `App` logs the ones it gets
      if !action.is_for_app() {
        debug!("action: {action:?}");
      }
      for_app.extend(self.carry_out(action));
    }
    for_app
  }

  /// Carry out an action and any it leads to, without letting a key in between: one that closed a
  /// menu could be followed by an action to redraw that menu, which would open it again. Returns the
  /// actions that are left for `App`.
  pub fn carry_out(&mut self, action: Action) -> Vec<Action> {
    let mut next = Some(action);
    while let Some(action) = next {
      if action.is_for_app() {
        self.is_opening_program |= action.opens_program();
        return vec![action];
      }
      next = self.dispatch(action);
    }
    vec![]
  }

  /// Go back to the list once an editor or pager has closed. Returns the actions that are left for
  /// `App`.
  pub fn return_from_program(&mut self) -> Vec<Action> {
    self.is_opening_program = false;
    self.carry_out(Action::EnterMode(Mode::ServiceList))
  }

  /// Look up the user, origin and timer schedules of the units `wanted` picks.
  fn look_up_details(&mut self, wanted: impl Fn(&UnitId) -> bool, report_error: bool) {
    let units = self.all_units.iter().filter(|(id, _)| wanted(id)).map(|(id, unit)| UnitToLookUp {
      id: id.clone(),
      file_path: unit.file_path.as_ref().and_then(|path| path.as_ref().ok()).cloned(),
    });
    let units = units.collect_vec();
    let tx = self.action_tx.clone().unwrap();
    let current_user = self.current_user.clone();
    self.pending_details_lookups += 1;
    tokio::task::spawn_blocking(move || {
      let lookup = unit_details::get_unit_details(&units, &current_user);
      let _ = tx.send(Action::SetUnitDetails { lookup, report_error });
    });
  }

  /// Replace the open menu's items. Clicks go nowhere until the new ones are on screen.
  fn set_menu_items(&mut self, items: Vec<MenuItem>) {
    self.menu_items = StatefulList::with_items(items);
    self.menu_item_rects.clear();
  }

  /// List the selected unit's commands. Keeps the highlighted one if the menu is already open. If
  /// that one is gone, highlights nothing: Enter could be on its way, and mustn't run another one.
  fn fill_action_menu(&mut self) {
    let highlighted = self.menu_items.selected().map(|item| item.name.clone());
    let items = self.unit_menu_items();
    let index = if self.mode == Mode::ActionMenu {
      items.iter().position(|item| Some(&item.name) == highlighted.as_ref())
    } else {
      (!items.is_empty()).then_some(0)
    };
    self.set_menu_items(items);
    self.menu_items.state.select(index);
  }

  /// List the users to choose from. Keeps the selected one if the menu is already open. Otherwise,
  /// or if that one is gone, selects the one in use.
  fn fill_user_menu(&mut self) {
    let selected = match self.menu_items.selected().map(|item| &item.action) {
      Some(Action::SetUserFilter(user)) if self.mode == Mode::UserMenu => user.clone(),
      _ => self.user_filter.clone(),
    };
    let items = self.user_menu_items();
    let position =
      |wanted| items.iter().position(|item| matches!(&item.action, Action::SetUserFilter(user) if user == wanted));
    let index = position(&selected).or_else(|| position(&self.user_filter));
    self.set_menu_items(items);
    self.menu_items.state.select(index);
  }

  /// The menu of whose units to show: everyone, the current user, then the user chosen now and each
  /// other one with units to list under the other filters.
  fn user_menu_items(&self) -> Vec<MenuItem> {
    let others = self.unit_details.iter().flatten().map(|(_, details)| details.run_as.as_str());
    // Not among the units' users while those are loading, or if they have no units
    let chosen = match &self.user_filter {
      UserFilter::All => None,
      UserFilter::Only(user) => Some(user.as_str()),
    };
    let others = others.chain(chosen);
    let others = others.filter(|user| !user.is_empty() && *user != self.current_user).unique().sorted();
    let users = others.map(|user| UserFilter::Only(user.to_string()));
    [UserFilter::All, UserFilter::Only(self.current_user.clone())]
      .into_iter()
      .chain(users)
      .filter_map(|user| {
        let count = self.listed_units(&user).0.len();
        let always_offered =
          user == UserFilter::All || user == self.user_filter || user == UserFilter::Only(self.current_user.clone());
        (count > 0 || always_offered).then(|| {
          let name = match &user {
            UserFilter::All => "all users",
            UserFilter::Only(user) => user,
          };
          MenuItem::new(&format!("{name} ({count})"), Action::SetUserFilter(user.clone()), None)
        })
      })
      .collect()
  }

  fn clear_search(&mut self) {
    if !self.input.value().is_empty() {
      self.input.reset();
      self.refresh_filtered_units();
    }
  }

  /// Find out when timers run that weren't in the selected unit's row before. Selecting a unit does
  /// that for the timers it has by then, but others can join it: once details load, or as they start.
  fn look_up_added_timers(&self, before: &[&UnitTimer]) {
    let (Some(row), Some(tx)) = (self.filtered_units.selected(), &self.action_tx) else {
      return;
    };
    for timer in row.timers.iter().map(|timer| timer.unit.id()) {
      if !before.iter().any(|timer_before| timer_before.unit.id() == timer) {
        let _ = tx.send(Action::RefreshUnitRuntimeInfo(timer));
      }
    }
  }

  /// Open the selected unit's logs in the pager, once there are any to show.
  fn open_logs(&mut self) -> Vec<Action> {
    if self.logs.is_empty() {
      if self.filtered_units.selected().is_some() {
        self.show_toast("Logs are still loading");
      }
      return vec![Action::Render];
    }
    vec![Action::OpenLogsInPager { logs: self.logs_for_pager() }]
  }

  pub fn refresh_filtered_units(&mut self) {
    let previously_selected = self.filtered_units.selected().cloned();
    let previous_unit_ids: Vec<_> = self.filtered_units.items.iter().map(|m| m.unit.id()).collect();
    let search_value = self.input.value();
    let (listed_units, hidden_count) = self.listed_units(&self.user_filter);

    let matching: Vec<MatchedUnit> = if search_value.is_empty() {
      // No search - return all units without highlighting
      listed_units
    } else {
      // Fuzzy match with indices for highlighting
      let mut scored: Vec<(i64, MatchedUnit)> = listed_units
        .into_iter()
        .filter_map(|mut row| {
          let short_name = row.unit.short_name();
          let match_name = |unit: &UnitWithStatus| {
            self.fuzzy_matcher.fuzzy_indices(unit.short_name(), search_value).or_else(|| {
              // The suffix is intentionally hidden in the list, so only consider
              // it when the query explicitly looks like a full unit name. This
              // keeps ordinary queries such as "ser" from matching every service.
              search_value.contains('.').then(|| self.fuzzy_matcher.fuzzy_indices(&unit.name, search_value)).flatten()
            })
          };
          let (score, indices) = match_name(&row.unit).or_else(|| {
            // A timer in its unit's row can still be found by its own name, but there's nothing
            // to highlight
            row.timers.iter().filter_map(|timer| match_name(&timer.unit)).max().map(|(score, _)| (score, vec![]))
          })?;
          row.match_indices = indices.into_iter().filter(|&index| index < short_name.len()).collect();
          Some((score, row))
        })
        .collect();

      // Sort by score descending (best matches first)
      scored.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
      scored.into_iter().map(|(_, m)| m).collect()
    };
    self.hidden_count = hidden_count;

    let matching_unit_ids: Vec<_> = matching.iter().map(|m| m.unit.id()).collect();
    self.filtered_units.items = matching;

    // Keep the viewport stable when a background refresh only updates unit metadata.
    // If filtering changed the list itself, reset the offset so a stale offset from a
    // larger list cannot leave the first matches scrolled out of view.
    if matching_unit_ids != previous_unit_ids {
      *self.filtered_units.state.offset_mut() = 0;
    }

    // Select the same unit as before, or the row it moved to: a timer is part of its unit's row only
    // while that unit is listed. Failing that, select the first row.
    let selected_id = previously_selected.as_ref().map(|row| row.unit.id());
    let rows = &self.filtered_units.items;
    let same_unit = rows.iter().position(|row| Some(row.unit.id()) == selected_id);
    let moved_to = || {
      let previous = previously_selected.as_ref()?;
      rows.iter().position(|row| {
        let is_timer_of = |timers: &[UnitTimer], unit: &UnitWithStatus| timers.iter().any(|t| t.unit.id() == unit.id());
        is_timer_of(&row.timers, &previous.unit) || is_timer_of(&previous.timers, &row.unit)
      })
    };
    if same_unit.is_some() {
      self.select(same_unit, false);
      self.look_up_added_timers(&previously_selected.iter().flat_map(|row| &row.timers).collect_vec());
    } else if rows.is_empty() {
      self.unselect();
    } else {
      let index = moved_to().unwrap_or(0);
      self.select(Some(index), true);
    }

    // An open menu or palette is for the unit that was selected. Don't let it turn into another
    // unit's, but do update it if timers have joined or left the unit's row, or if it or they have
    // been enabled or disabled. Not if they have started or stopped, which can happen at any time:
    // with a unit that keeps restarting, commands would come and go while the user is choosing.
    if self.selected_service() == selected_id {
      let enablement = |row: &MatchedUnit| row.enablement_states();
      let has_changed = self.filtered_units.selected().map(enablement) != previously_selected.as_ref().map(enablement);
      if has_changed && self.mode == Mode::ActionMenu {
        self.fill_action_menu();
      } else if has_changed && self.mode == Mode::CommandPalette {
        self.update_open_command_palette();
      }
    } else {
      let is_unit_menu = |mode| matches!(mode, Mode::ActionMenu | Mode::SignalMenu);
      if is_unit_menu(self.mode) {
        self.mode = Mode::ServiceList;
      } else if self.mode == Mode::Help && self.previous_mode.is_some_and(is_unit_menu) {
        self.previous_mode = Some(Mode::ServiceList);
      } else if self.mode == Mode::CommandPalette {
        // Stays open, as the user may be typing in it and the rest would run as list commands
        self.update_open_command_palette();
      }
    }
  }

  fn start_service(&mut self, service: UnitId) {
    let cancel_token = CancellationToken::new();
    let future = systemd::start_service(service.clone(), cancel_token.clone());
    self.service_action(service, "Start".into(), cancel_token, future, false);
  }

  fn stop_service(&mut self, service: UnitId) {
    let cancel_token = CancellationToken::new();
    let future = systemd::stop_service(service.clone(), cancel_token.clone());
    self.service_action(service, "Stop".into(), cancel_token, future, false);
  }

  fn reload_unit(&mut self, service: UnitId) {
    let cancel_token = CancellationToken::new();
    let future = systemd::reload_unit(service.clone(), cancel_token.clone());
    self.service_action(service, "Reload".into(), cancel_token, future, false);
  }

  fn daemon_reload(&mut self, service: UnitId) {
    let cancel_token = CancellationToken::new();
    let future = systemd::daemon_reload(service.scope, cancel_token.clone());
    self.service_action(service, "Reload unit files".into(), cancel_token, future, true);
  }

  fn restart_service(&mut self, service: UnitId) {
    let cancel_token = CancellationToken::new();
    let future = systemd::restart_service(service.clone(), cancel_token.clone());
    self.service_action(service, "Restart".into(), cancel_token, future, false);
  }

  fn enable_service(&mut self, service: UnitId) {
    let cancel_token = CancellationToken::new();
    let future = systemd::enable_service(service.clone(), cancel_token.clone());
    self.service_action(service, "Enable".into(), cancel_token, future, true);
  }

  fn disable_service(&mut self, service: UnitId, runtime: bool) {
    let cancel_token = CancellationToken::new();
    let future = systemd::disable_service(service.clone(), runtime, cancel_token.clone());
    self.service_action(service, "Disable".into(), cancel_token, future, true);
  }

  fn mask_unit(&mut self, unit: UnitId) {
    let cancel_token = CancellationToken::new();
    let future = systemd::mask_unit(unit.clone(), cancel_token.clone());
    self.service_action(unit, "Mask".into(), cancel_token, future, true);
  }

  fn unmask_unit(&mut self, unit: UnitId, runtime: bool) {
    let cancel_token = CancellationToken::new();
    let future = systemd::unmask_unit(unit.clone(), runtime, cancel_token.clone());
    self.service_action(unit, "Unmask".into(), cancel_token, future, true);
  }

  fn reset_failed_unit(&mut self, unit: UnitId) {
    let cancel_token = CancellationToken::new();
    let future = systemd::reset_failed_unit(unit.clone(), cancel_token.clone());
    self.service_action(unit, "Reset failed state".into(), cancel_token, future, false);
  }

  fn is_status_filter_active(&self) -> bool {
    self.filtered_statuses.len() != UnitStatus::ALL.len()
  }

  /// The list's title, in at most `width` columns if that leaves room for a letter of the user's name.
  fn units_title(&self, width: u16) -> String {
    let filters_by_owner = self.user_filter != UserFilter::All || self.package_units == PackageUnits::Hidden;
    let note = if filters_by_owner && self.unit_details.is_none() {
      " (loading…)".to_string()
    } else if filters_by_owner || self.is_status_filter_active() {
      format!(" ({} hidden)", self.hidden_count)
    } else {
      String::new()
    };
    let UserFilter::Only(user) = &self.user_filter else {
      return format!("Units{note}");
    };
    let title = format!("Units for {user}{note}");
    if Line::from(title.as_str()).width() <= usize::from(width) {
      return title;
    }
    // Shorten the name rather than the note: half a number would look like another number
    let name_width = usize::from(width).saturating_sub(Line::from(note.as_str()).width()).max(2);
    format!("{}{note}", truncate_to_width(user, name_width as u16))
  }

  fn toggle_filtered_status(&mut self, status: UnitStatus) {
    if !self.filtered_statuses.remove(&status) {
      self.filtered_statuses.insert(status);
    }
  }

  fn service_action<Fut>(
    &mut self,
    service: UnitId,
    action_name: String,
    cancel_token: CancellationToken,
    action: Fut,
    refresh_unit_files: bool,
  ) where
    Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
  {
    let tx = self.action_tx.clone().unwrap();

    self.cancel_token = Some(cancel_token.clone());

    let tx_clone = tx.clone();
    let spinner_task = tokio::spawn(async move {
      let mut interval = tokio::time::interval(Duration::from_millis(200));
      loop {
        interval.tick().await;
        let _ = tx_clone.send(Action::SpinnerTick);
      }
    });

    // Leave the menu right away, so that pressing its key twice doesn't run the action twice
    self.mode = Mode::Processing;
    let _ = tx.send(Action::Render);
    tokio::spawn(async move {
      match action.await {
        Ok(_) => {
          info!("{} of {:?} service {} succeeded", action_name, service.scope, service.name);
          let _ = tx.send(Action::RefreshUnitRuntimeInfo(service.clone()));
          let _ = tx.send(Action::FinishTask);
        },
        // would be nicer to check the error type here, but this is easier
        Err(_) if cancel_token.is_cancelled() => {
          warn!("{} of {:?} service {} was cancelled", action_name, service.scope, service.name)
        },
        Err(e) => {
          error!("{} of {:?} service {} failed: {}", action_name, service.scope, service.name, e);
          let mut error_string = e.to_string();

          // With a remote host, what counts is the user logged in there
          if error_string.contains("AccessDenied") && crate::ssh::remote_host().is_none() {
            error_string.push('\n');
            error_string.push('\n');
            error_string.push_str(
              "Try running this tool with sudo. It then starts with root's own units: press u and p to show others.",
            );
          }

          let _ = tx.send(Action::EnterError(error_string));
        },
      }
      spinner_task.abort();
      let _ = tx.send(Action::RefreshServices);
      if refresh_unit_files {
        let _ = tx.send(Action::RefreshUnitFiles);
      }

      // Refresh a bit more frequently after a service action
      for _ in 0..3 {
        tokio::time::sleep(Duration::from_secs(1)).await;
        let _ = tx.send(Action::RefreshServices);
      }
    });
  }

  fn kill_service(&mut self, service: UnitId, signal: String) {
    let cancel_token = CancellationToken::new();
    let future = systemd::kill_service(service.clone(), signal.clone(), cancel_token.clone());
    self.service_action(service, format!("Kill with {}", signal), cancel_token, future, false);
  }
}

impl Component for Home {
  fn init(&mut self, tx: UnboundedSender<Action>) -> anyhow::Result<()> {
    self.action_tx = Some(tx.clone());
    // TODO find a better name for these. They're used to run any async data loading that needs to happen after the selection is changed,
    // not just journalctl stuff
    let (journalctl_tx, journalctl_rx) = std::sync::mpsc::channel::<SelectedUnit>();
    self.journalctl_tx = Some(journalctl_tx);

    // TODO: move into function
    tokio::task::spawn_blocking(move || {
      let mut last_follow_handle: Option<JoinHandle<()>> = None;

      loop {
        let mut selected: SelectedUnit = match journalctl_rx.recv() {
          Ok(selected) => selected,
          Err(_) => return,
        };

        // drain the channel, use the last value
        while let Ok(newer) = journalctl_rx.try_recv() {
          info!("Skipping logs for {}...", selected.unit.name);
          selected = newer;
        }
        let SelectedUnit { unit, timers } = selected;

        if let Some(handle) = last_follow_handle.take() {
          info!("Cancelling previous journalctl task");
          handle.abort();
        }

        // lazy debounce to avoid spamming journalctl on slow connections/systems
        std::thread::sleep(Duration::from_millis(100));

        // A template is a unit file used to create instances, not something systemd can
        // inspect or run directly. Avoid passing it to systemctl/journalctl: systemctl
        // rejects the name, while journalctl cannot tell us which instance the user meant.
        if unit.is_template() {
          let _ = tx.send(Action::SetLogs {
            unit: unit.clone(),
            logs: vec![LogEntry::plain(template_logs_message(&unit.name))],
          });
          let _ = tx.send(Action::Render);
          continue;
        }

        // get the unit file path + runtime info (one systemctl call for both)
        match systemd::get_unit_runtime_info(&unit) {
          Ok(info) => {
            let path = if info.fragment_path.is_empty() {
              Err("could not be determined".into())
            } else {
              Ok(info.fragment_path.clone())
            };
            let _ = tx.send(Action::SetUnitFilePath { unit: unit.clone(), path });
            let _ = tx.send(Action::SetUnitRuntimeInfo { unit: unit.clone(), info: Box::new(info) });
            let _ = tx.send(Action::Render);
          },
          Err(e) => {
            // Fix this!!! Set the path to an error enum variant instead of a string
            let _ =
              tx.send(Action::SetUnitFilePath { unit: unit.clone(), path: Err("could not be determined".into()) });
            let _ = tx.send(Action::Render);
            error!("Error getting unit info for {}: {}", unit.name, e);
          },
        }

        for timer in timers {
          refresh_runtime_info(&tx, timer);
        }

        // First, get the N lines in a batch
        info!("Getting logs for {}", unit.name);
        let start = std::time::Instant::now();

        let mut args = vec![
          "--quiet",
          "--output=json",
          "--output-fields=PRIORITY,MESSAGE,SYSLOG_IDENTIFIER,_COMM,_PID",
          "--lines=500",
          "-u",
        ];

        args.push(&unit.name);

        if unit.scope == UnitScope::User {
          args.push("--user");
        }

        match crate::ssh::host_command("journalctl", &args).output() {
          Ok(output) => {
            if output.status.success() {
              info!("Got logs for {} in {:?}", unit.name, start.elapsed());
              if let Ok(stdout) = std::str::from_utf8(&output.stdout) {
                let mut logs =
                  stdout.trim().lines().filter(|l| !l.is_empty()).flat_map(parse_json_log_line).collect_vec();

                if logs.is_empty() {
                  let diagnostic = diagnose_missing_logs(&unit);
                  logs = vec![LogEntry::plain(diagnostic.message())];
                }
                let _ = tx.send(Action::SetLogs { unit: unit.clone(), logs });
                let _ = tx.send(Action::Render);
              } else {
                warn!("Error parsing stdout for {}", unit.name);
              }
            } else {
              let stderr = String::from_utf8_lossy(&output.stderr);
              warn!("Error getting logs for {}: {}", unit.name, stderr);
              let diagnostic = parse_journalctl_error(&stderr);
              let _ =
                tx.send(Action::SetLogs { unit: unit.clone(), logs: vec![LogEntry::plain(diagnostic.message())] });
              let _ = tx.send(Action::Render);
            }
          },
          Err(e) => {
            warn!("Error getting logs for {}: {}", unit.name, e);
            let _ = tx.send(Action::SetLogs {
              unit: unit.clone(),
              logs: vec![LogEntry::plain(format!("Failed to run journalctl: {}", e))],
            });
            let _ = tx.send(Action::Render);
          },
        }

        // Then follow the logs
        // Splitting this into two commands is a bit of a hack that makes it easier to get the initial batch of logs
        // This does mean that we'll miss any logs that are written between the two commands, low enough risk for now
        let tx = tx.clone();
        last_follow_handle = Some(tokio::spawn(async move {
          let mut args = vec![
            "-u",
            &unit.name,
            "--output=json",
            "--output-fields=PRIORITY,MESSAGE,SYSLOG_IDENTIFIER,_COMM,_PID",
            "--follow",
            "--lines=0",
            "--quiet",
          ];
          if unit.scope == UnitScope::User {
            args.push("--user");
          }
          let mut command = crate::ssh::host_tokio_command("journalctl", &args);
          command.stdout(Stdio::piped());
          command.stderr(Stdio::piped());
          command.kill_on_drop(true);

          let mut child = match command.spawn() {
            Ok(child) => child,
            Err(e) => {
              error!("Failed to spawn journalctl: {:?}", e);
              return;
            },
          };

          let Some(stdout) = child.stdout.take() else { return };

          let reader = tokio::io::BufReader::new(stdout);
          let mut lines = reader.lines();
          // An Err on read (e.g. remote disconnect) just ends log following
          while let Ok(Some(line)) = lines.next_line().await {
            let _ = tx.send(Action::AppendLogLines { unit: unit.clone(), lines: parse_json_log_line(&line) });
            let _ = tx.send(Action::Render);
          }
        }));
      }
    });
    Ok(())
  }

  fn handle_key_events(&mut self, key: KeyEvent) -> Vec<Action> {
    if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('p') {
      return match self.mode {
        Mode::CommandPalette => vec![Action::EnterMode(self.command_palette_return_mode)],
        Mode::Search | Mode::ServiceList => vec![Action::EnterMode(Mode::CommandPalette)],
        _ => vec![],
      };
    }

    if self.mode == Mode::CommandPalette {
      return match key.code {
        KeyCode::Esc => vec![Action::EnterMode(self.command_palette_return_mode)],
        KeyCode::Down | KeyCode::Tab => {
          self.command_items.next();
          vec![Action::Render]
        },
        KeyCode::Up | KeyCode::BackTab => {
          self.command_items.previous();
          vec![Action::Render]
        },
        KeyCode::Enter => self.execute_selected_command(),
        KeyCode::Char('c' | 'q') if key.modifiers.contains(KeyModifiers::CONTROL) => vec![Action::Quit],
        _ => {
          let previous_query = self.command_input.value().to_owned();
          self.command_input.handle_event(&crossterm::event::Event::Key(key));
          if previous_query != self.command_input.value() {
            self.refresh_command_palette();
          }
          vec![Action::Render]
        },
      };
    }

    if key.modifiers.contains(KeyModifiers::CONTROL) {
      match key.code {
        KeyCode::Char('c') => return vec![Action::Quit],
        KeyCode::Char('q') => return vec![Action::Quit],
        KeyCode::Char('l') => return vec![Action::ToggleShowLogger],
        KeyCode::Char('r') => return vec![Action::ToggleLogOrder, Action::Render],
        // vim-style half-page scrolling
        KeyCode::Char('d') => return vec![Action::ScrollDown(10), Action::Render],
        KeyCode::Char('u') => return vec![Action::ScrollUp(10), Action::Render],
        // Don't let others act as the letter alone: ctrl+e, which scrolls in vim, would edit the
        // unit. In the search they edit the text.
        KeyCode::Char(_) if self.mode != Mode::Search => return vec![],
        _ => (),
      }
    }

    if matches!(key.code, KeyCode::Char('?')) || matches!(key.code, KeyCode::F(1)) {
      return vec![Action::ToggleHelp, Action::Render];
    }

    if matches!(key.code, KeyCode::F(2)) && matches!(self.mode, Mode::Search | Mode::ServiceList) {
      return vec![Action::EnterMode(Mode::StatusFilter)];
    }

    match key.code {
      KeyCode::PageDown => return vec![Action::ScrollDown(2), Action::Render],
      KeyCode::PageUp => return vec![Action::ScrollUp(2), Action::Render],
      KeyCode::Home => return vec![Action::ScrollToTop, Action::Render],
      KeyCode::End => return vec![Action::ScrollToBottom, Action::Render],
      _ => (),
    }

    match self.mode {
      Mode::ServiceList => match key.code {
        KeyCode::Esc if self.logs_selection.is_some() => {
          self.clear_logs_selection();
          vec![Action::Render]
        },
        KeyCode::Esc => {
          self.clear_search();
          vec![Action::Render]
        },
        KeyCode::Char('q') => vec![Action::Quit],
        KeyCode::Up | KeyCode::Char('k') => {
          self.previous();
          vec![Action::Render]
        },
        KeyCode::Down | KeyCode::Char('j') => {
          self.next();
          vec![Action::Render]
        },
        KeyCode::Char('/') => vec![Action::EnterMode(Mode::Search)],
        KeyCode::Char(c @ ('e' | 'E' | 'v')) => {
          if let Some(selected) = self.filtered_units.selected() {
            if let Some(Ok(_)) = &selected.unit.file_path {
              let unit = selected.unit.id();
              return vec![match c {
                'e' => Action::EditUnit { unit, full: false },
                'E' => Action::EditUnit { unit, full: true },
                _ => Action::ViewUnit(unit),
              }];
            }
          }
          vec![]
        },
        KeyCode::Char('o') => self.open_logs(),
        KeyCode::Char('u') => vec![Action::EnterMode(Mode::UserMenu)],
        KeyCode::Char('p') => vec![Action::TogglePackageUnits],
        KeyCode::Char('r') => {
          vec![Action::ToggleLogOrder, Action::Render]
        },
        KeyCode::Char('G') => {
          let last = self.filtered_units.items.len().saturating_sub(1);
          self.select(Some(last), true);
          vec![Action::Render]
        },
        KeyCode::Char('g') => {
          self.select(Some(0), true);
          vec![Action::Render]
        },
        KeyCode::Char('f') => vec![Action::EnterMode(Mode::StatusFilter)],
        KeyCode::Enter | KeyCode::Char(' ') => vec![Action::EnterMode(Mode::ActionMenu)],
        _ => vec![],
      },
      Mode::Help => match key.code {
        KeyCode::Esc | KeyCode::Enter => vec![Action::ToggleHelp],
        _ => vec![],
      },
      Mode::Error => match key.code {
        KeyCode::Esc | KeyCode::Enter => vec![Action::EnterMode(Mode::ServiceList)],
        _ => vec![],
      },
      Mode::UnitExplanation => match key.code {
        KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') => vec![Action::EnterMode(Mode::ServiceList)],
        _ => vec![],
      },
      Mode::Search => match key.code {
        KeyCode::Esc => {
          self.clear_search();
          vec![Action::EnterMode(Mode::ServiceList)]
        },
        KeyCode::Enter => vec![Action::EnterMode(Mode::ServiceList)],
        KeyCode::Down | KeyCode::Tab => {
          self.next();
          vec![Action::EnterMode(Mode::ServiceList)]
        },
        KeyCode::Up => {
          self.previous();
          vec![Action::EnterMode(Mode::ServiceList)]
        },
        _ => {
          let prev_search_value = self.input.value().to_owned();
          self.input.handle_event(&crossterm::event::Event::Key(key));

          // if the search value changed, filter the list
          if prev_search_value != self.input.value() {
            self.refresh_filtered_units();
          }
          vec![Action::Render]
        },
      },
      Mode::ActionMenu => match key.code {
        KeyCode::Esc => vec![Action::EnterMode(Mode::ServiceList)],
        KeyCode::Down | KeyCode::Char('j') => {
          self.menu_items.next();
          vec![Action::Render]
        },
        KeyCode::Up | KeyCode::Char('k') => {
          self.menu_items.previous();
          vec![Action::Render]
        },
        KeyCode::Enter | KeyCode::Char(' ') => match self.menu_items.selected() {
          Some(i) => vec![i.action.clone()],
          None => vec![Action::EnterMode(Mode::ServiceList)],
        },
        _ => {
          for item in self.menu_items.items.iter() {
            if let Some(key_code) = item.key {
              if key_code == key.code {
                return vec![item.action.clone()];
              }
            }
          }
          vec![]
        },
      },
      Mode::Processing => match key.code {
        KeyCode::Esc => vec![Action::CancelTask],
        _ => vec![],
      },
      Mode::SignalMenu => match key.code {
        KeyCode::Esc => vec![Action::EnterMode(Mode::ServiceList)],
        KeyCode::Down | KeyCode::Char('j') => {
          self.menu_items.next();
          vec![Action::Render]
        },
        KeyCode::Up | KeyCode::Char('k') => {
          self.menu_items.previous();
          vec![Action::Render]
        },
        KeyCode::Enter | KeyCode::Char(' ') => match self.menu_items.selected() {
          Some(i) => vec![i.action.clone()],
          None => vec![Action::EnterMode(Mode::ServiceList)],
        },
        _ => {
          for item in self.menu_items.items.iter() {
            if let Some(key_code) = item.key {
              if key_code == key.code {
                return vec![item.action.clone()];
              }
            }
          }
          vec![]
        },
      },
      Mode::UserMenu => match key.code {
        KeyCode::Esc => vec![Action::EnterMode(self.filter_return_mode)],
        KeyCode::Down | KeyCode::Char('j') => {
          self.menu_items.next();
          vec![Action::Render]
        },
        KeyCode::Up | KeyCode::Char('k') => {
          self.menu_items.previous();
          vec![Action::Render]
        },
        KeyCode::Enter | KeyCode::Char(' ') => {
          self.menu_items.selected().map(|item| item.action.clone()).into_iter().collect()
        },
        _ => vec![],
      },
      Mode::StatusFilter => match key.code {
        KeyCode::Esc => vec![Action::EnterMode(self.filter_return_mode)],
        KeyCode::Down | KeyCode::Char('j') => {
          if self.filter_cursor < UnitStatus::ALL.len() - 1 {
            self.filter_cursor += 1;
          } else {
            self.filter_cursor = 0;
          }
          vec![Action::Render]
        },
        KeyCode::Up | KeyCode::Char('k') => {
          if self.filter_cursor > 0 {
            self.filter_cursor -= 1;
          } else {
            self.filter_cursor = UnitStatus::ALL.len() - 1;
          }
          vec![Action::Render]
        },
        KeyCode::Enter | KeyCode::Char(' ') => {
          self.toggle_filtered_status(UnitStatus::ALL[self.filter_cursor]);
          vec![Action::RefreshStatusFilterMenu]
        },
        KeyCode::Char('a') => {
          self.filtered_statuses = UnitStatus::ALL.into_iter().collect();
          vec![Action::RefreshStatusFilterMenu]
        },
        KeyCode::Char('n') => {
          self.filtered_statuses = UnitStatus::NONE.into_iter().collect();
          vec![Action::RefreshStatusFilterMenu]
        },
        _ => {
          // Shortcut keys: toggle the matching filter directly
          for (i, status) in UnitStatus::ALL.iter().enumerate() {
            if status.shortcut_key() == key.code {
              self.filter_cursor = i;
              self.toggle_filtered_status(*status);
              return vec![Action::RefreshStatusFilterMenu];
            }
          }
          vec![]
        },
      },
      Mode::CommandPalette => unreachable!("command palette keys are handled before global shortcuts"),
    }
  }

  fn handle_mouse_events(&mut self, mouse: MouseEvent) -> Vec<Action> {
    // In modal/transient modes, mouse events shouldn't affect selection or scrolling.
    if matches!(self.mode, Mode::Processing) {
      return vec![];
    }

    let pos = Position::new(mouse.column, mouse.row);

    if self.mode == Mode::Help {
      return match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => vec![Action::ToggleHelp],
        _ => vec![],
      };
    }

    if self.mode == Mode::Error || self.mode == Mode::UnitExplanation {
      return match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => vec![Action::EnterMode(Mode::ServiceList)],
        _ => vec![],
      };
    }

    if self.mode == Mode::CommandPalette {
      let hovered_item = self.command_item_rects.iter().find(|(rect, _)| rect.contains(pos)).map(|(_, idx)| *idx);

      return match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
          if let Some(idx) = hovered_item {
            self.command_items.state.select(Some(idx));
            self.execute_selected_command()
          } else if !self.command_popup_rect.contains(pos) {
            vec![Action::EnterMode(self.command_palette_return_mode)]
          } else {
            vec![]
          }
        },
        MouseEventKind::Moved => {
          if let Some(idx) = hovered_item {
            if Some(idx) != self.command_items.state.selected() {
              self.command_items.state.select(Some(idx));
              return vec![Action::Render];
            }
          }
          vec![]
        },
        MouseEventKind::ScrollDown => {
          self.command_items.next();
          vec![Action::Render]
        },
        MouseEventKind::ScrollUp => {
          self.command_items.previous();
          vec![Action::Render]
        },
        _ => vec![],
      };
    }

    if matches!(self.mode, Mode::ActionMenu | Mode::SignalMenu | Mode::UserMenu) {
      let return_mode = if self.mode == Mode::UserMenu { self.filter_return_mode } else { Mode::ServiceList };
      let hovered_item = self.menu_item_rects.iter().find(|(rect, _)| rect.contains(pos)).map(|(_, idx)| *idx);

      return match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
          if let Some(idx) = hovered_item {
            self.menu_items.state.select(Some(idx));
            match self.menu_items.selected() {
              Some(i) => vec![i.action.clone()],
              None => vec![Action::EnterMode(return_mode)],
            }
          } else if !self.menu_popup_rect.contains(pos) {
            // Clicked outside the popup: close it, same as Escape.
            vec![Action::EnterMode(return_mode)]
          } else {
            vec![]
          }
        },
        MouseEventKind::Moved => {
          if let Some(idx) = hovered_item {
            if Some(idx) != self.menu_items.state.selected() {
              self.menu_items.state.select(Some(idx));
              return vec![Action::Render];
            }
          }
          vec![]
        },
        MouseEventKind::ScrollDown => {
          self.menu_items.next();
          vec![Action::Render]
        },
        MouseEventKind::ScrollUp => {
          self.menu_items.previous();
          vec![Action::Render]
        },
        _ => vec![],
      };
    }

    if self.mode == Mode::StatusFilter {
      let hovered_item = self.filter_item_rects.iter().find(|(rect, _)| rect.contains(pos)).map(|(_, idx)| *idx);

      return match mouse.kind {
        MouseEventKind::Down(MouseButton::Left) => {
          if let Some(idx) = hovered_item {
            self.filter_cursor = idx;
            self.toggle_filtered_status(UnitStatus::ALL[idx]);
            vec![Action::RefreshStatusFilterMenu]
          } else if !self.filter_popup_rect.contains(pos) {
            // Clicked outside the popup: close it, same as Escape.
            vec![Action::EnterMode(self.filter_return_mode)]
          } else {
            // Clicked inside the popup but not on an item (e.g. a category header).
            vec![]
          }
        },
        MouseEventKind::Moved => {
          if let Some(idx) = hovered_item {
            if idx != self.filter_cursor {
              self.filter_cursor = idx;
              return vec![Action::RefreshStatusFilterMenu];
            }
          }
          vec![]
        },
        MouseEventKind::ScrollDown => {
          if self.filter_cursor < UnitStatus::ALL.len() - 1 {
            self.filter_cursor += 1;
          } else {
            self.filter_cursor = 0;
          }
          vec![Action::RefreshStatusFilterMenu]
        },
        MouseEventKind::ScrollUp => {
          if self.filter_cursor > 0 {
            self.filter_cursor -= 1;
          } else {
            self.filter_cursor = UnitStatus::ALL.len() - 1;
          }
          vec![Action::RefreshStatusFilterMenu]
        },
        _ => vec![],
      };
    }

    fn clamp_into(rect: Rect, pos: Position) -> Position {
      if rect.width == 0 || rect.height == 0 {
        return Position::new(rect.x, rect.y);
      }
      let x = pos.x.clamp(rect.x, rect.x + rect.width - 1);
      let y = pos.y.clamp(rect.y, rect.y + rect.height - 1);
      Position::new(x, y)
    }

    match mouse.kind {
      MouseEventKind::Moved => {
        let explanation_rect = self.explanation_button_rect;
        let over_explanation = |p| explanation_rect.map(|r| r.contains(p)).unwrap_or(false);
        let was_hovering = (self.hovered_field(self.mouse_position), over_explanation(self.mouse_position));
        self.mouse_position = pos;
        let is_hovering = (self.hovered_field(pos), over_explanation(pos));
        if was_hovering != is_hovering {
          vec![Action::Render]
        } else {
          vec![]
        }
      },
      MouseEventKind::ScrollUp => {
        self.mouse_position = pos;
        self.clear_logs_selection();
        if self.services_panel.contains(pos) {
          // Stop at the top: scrolling often overshoots
          if self.filtered_units.state.selected() != Some(0) {
            self.previous();
          }
          vec![Action::Render]
        } else {
          vec![Action::ScrollUp(2), Action::Render]
        }
      },
      MouseEventKind::ScrollDown => {
        self.mouse_position = pos;
        self.clear_logs_selection();
        if self.services_panel.contains(pos) {
          self.next();
          vec![Action::Render]
        } else {
          vec![Action::ScrollDown(2), Action::Render]
        }
      },
      MouseEventKind::Down(MouseButton::Left) => {
        self.mouse_position = pos;
        if let Some(idx) = self.hovered_field(pos) {
          let text = self.copyable_fields[idx].1.clone();
          self.copy_with_toast(&text);
          return vec![Action::Render];
        }
        if let Some(rect) = self.explanation_button_rect {
          if rect.contains(pos) {
            return vec![Action::EnterMode(Mode::UnitExplanation)];
          }
        }
        if self.services_panel.contains(pos) && matches!(self.mode, Mode::ServiceList | Mode::Search) {
          let inner = self.services_panel.inner(Margin::new(1, 1));
          if inner.contains(pos) {
            let clicked_index = self.filtered_units.state.offset() + (pos.y - inner.y) as usize;
            if clicked_index < self.filtered_units.items.len() {
              let was_search = self.mode == Mode::Search;
              self.select(Some(clicked_index), true);
              let mut actions = vec![];
              if was_search {
                actions.push(Action::EnterMode(Mode::ServiceList));
              }
              actions.push(Action::Render);
              return actions;
            }
          }
          return vec![];
        }
        if self.logs_panel_inner.contains(pos) {
          self.logs_selection = Some((pos, pos));
        } else {
          self.clear_logs_selection();
        }
        vec![Action::Render]
      },
      MouseEventKind::Drag(MouseButton::Left) => {
        self.mouse_position = pos;
        if let Some((anchor, _)) = self.logs_selection {
          let clamped = clamp_into(self.logs_panel_inner, pos);
          self.logs_selection = Some((anchor, clamped));
        }
        vec![Action::Render]
      },
      MouseEventKind::Up(MouseButton::Left) => {
        self.mouse_position = pos;
        if let Some((anchor, cursor)) = self.logs_selection {
          if anchor != cursor && !self.selected_log_text.is_empty() {
            let text = self.selected_log_text.clone();
            self.copy_with_toast(&text);
          } else {
            self.clear_logs_selection();
          }
        }
        vec![Action::Render]
      },
      _ => vec![],
    }
  }

  fn dispatch(&mut self, action: Action) -> Option<Action> {
    match action {
      Action::ToggleShowLogger => {
        self.show_logger = !self.show_logger;
        return Some(Action::Render);
      },
      Action::EnterMode(mode) => {
        if mode == Mode::ActionMenu {
          self.filtered_units.selected()?;
          self.fill_action_menu();
        } else if mode == Mode::SignalMenu {
          {
            let selected = self.filtered_units.selected()?;
            let signals = vec![
              ("SIGTERM", KeyCode::Char('t')),
              ("SIGHUP", KeyCode::Char('h')),
              ("SIGINT", KeyCode::Char('i')),
              ("SIGQUIT", KeyCode::Char('q')),
              ("SIGKILL", KeyCode::Char('9')),
              ("SIGUSR1", KeyCode::Char('1')),
              ("SIGUSR2", KeyCode::Char('2')),
            ];

            let menu_items: Vec<MenuItem> = signals
              .into_iter()
              .map(|(name, key_code)| {
                MenuItem::new(name, Action::KillService(selected.unit.id(), name.to_string()), Some(key_code))
              })
              .collect();

            self.set_menu_items(menu_items);
            self.menu_items.state.select(Some(0));
          }
        } else if mode == Mode::UserMenu {
          self.fill_user_menu();
          self.filter_return_mode = self.mode;
        } else if mode == Mode::StatusFilter {
          self.filter_cursor = 0;
          self.filter_return_mode = self.mode;
        } else if mode == Mode::CommandPalette {
          self.command_palette_return_mode = self.mode;
          self.command_palette_unit = self.selected_service();
          self.command_input = Input::default();
          self.refresh_command_palette();
        }

        self.mode = mode;
        return Some(Action::Render);
      },
      Action::EnterError(err) => {
        tracing::error!(err);
        self.error_message = err;
        self.is_opening_program = false;
        return Some(Action::EnterMode(Mode::Error));
      },
      Action::ServicesRefreshFailed(err) => {
        // The refresh tick retries continuously (e.g. after a remote disconnect); show the modal
        // once rather than re-opening it every tick after the user dismisses it
        if !self.refresh_error_shown {
          self.refresh_error_shown = true;
          return Some(Action::EnterError(err));
        }
      },
      Action::ToggleHelp => {
        if self.mode != Mode::Help {
          self.previous_mode = Some(self.mode);
          self.mode = Mode::Help;
        } else {
          self.mode = self.previous_mode.unwrap_or_default();
          // Menus aren't updated while the help covers them
          match self.mode {
            Mode::ActionMenu => self.fill_action_menu(),
            Mode::UserMenu => self.fill_user_menu(),
            _ => (),
          }
        }
        return Some(Action::Render);
      },
      Action::CopyUnitFilePath => {
        if let Some(selected) = self.filtered_units.selected() {
          if let Some(Ok(file_path)) = &selected.unit.file_path {
            let file_path = file_path.clone();
            self.copy_with_toast(&file_path);
            return Some(Action::EnterMode(Mode::ServiceList));
          } else {
            return Some(Action::EnterError("No unit file path available".into()));
          }
        }
      },
      Action::SetUnitFilePath { unit, path } => {
        if let Some(unit) = self.all_units.get_mut(&unit) {
          unit.file_path = Some(path.clone());
        }
        self.refresh_filtered_units(); // copy the updated unit file path to the filtered list
      },
      Action::SetUnitRuntimeInfo { unit, info } => {
        let menu_relevant_info_changed = self
          .runtime_info
          .as_ref()
          .is_none_or(|current| current.triggered_unit != info.triggered_unit || current.can_reload != info.can_reload);
        let update_commands = menu_relevant_info_changed
          && self.filtered_units.selected().is_some_and(|selected| selected.unit.id() == unit);
        if let Some(selected) = self.filtered_units.selected() {
          if selected.unit.id() == unit {
            self.runtime_info = Some(*info);
          } else if selected.timers.iter().any(|timer| timer.unit.id() == unit) {
            self.timer_info.insert(unit, *info);
          }
        }
        if update_commands && self.mode == Mode::ActionMenu {
          return Some(Action::EnterMode(Mode::ActionMenu));
        } else if update_commands && self.mode == Mode::CommandPalette {
          self.update_open_command_palette();
          return Some(Action::Render);
        }
      },
      Action::SetLogs { unit, logs } => {
        if let Some(selected) = self.filtered_units.selected() {
          if selected.unit.id() == unit {
            self.logs = logs;
            self.reset_logs_viewport();
          }
        }
      },
      Action::AppendLogLines { unit, lines } => {
        if let Some(selected) = self.filtered_units.selected() {
          if selected.unit.id() == unit {
            self.logs.extend(lines);
            if self.log_order == LogOrder::OldestFirst && self.follow_logs {
              self.logs_scroll_offset = u16::MAX;
            }
          }
        }
      },
      Action::ScrollUp(offset) => {
        self.logs_scroll_offset = self.logs_scroll_offset.saturating_sub(offset);
        self.follow_logs = false;
        info!("scroll offset: {}", self.logs_scroll_offset);
        self.clear_logs_selection();
      },
      Action::ScrollDown(offset) => {
        self.logs_scroll_offset = self.logs_scroll_offset.saturating_add(offset).min(self.logs_max_scroll_offset);
        self.follow_logs =
          self.log_order == LogOrder::OldestFirst && self.logs_scroll_offset == self.logs_max_scroll_offset;
        info!("scroll offset: {}", self.logs_scroll_offset);
        self.clear_logs_selection();
      },
      Action::ScrollToTop => {
        self.logs_scroll_offset = 0;
        self.follow_logs = false;
        self.clear_logs_selection();
      },
      Action::ScrollToBottom => {
        // Clamped to the actual wrapped height at render time (see `render`).
        self.logs_scroll_offset = u16::MAX;
        self.follow_logs = true;
        self.clear_logs_selection();
      },
      Action::ToggleLogOrder => {
        self.log_order = match self.log_order {
          LogOrder::NewestFirst => LogOrder::OldestFirst,
          LogOrder::OldestFirst => LogOrder::NewestFirst,
        };
        self.reset_logs_viewport();
      },

      Action::StartService(service_name) => self.start_service(service_name),
      Action::StopService(service_name) => self.stop_service(service_name),
      Action::ReloadUnit(service_name) => self.reload_unit(service_name),
      Action::DaemonReload(service_name) => self.daemon_reload(service_name),
      Action::RestartService(service_name) => self.restart_service(service_name),
      Action::EnableService(service_name) => self.enable_service(service_name),
      Action::DisableService { unit, runtime } => self.disable_service(unit, runtime),
      Action::MaskUnit(unit) => self.mask_unit(unit),
      Action::UnmaskUnit { unit, runtime } => self.unmask_unit(unit, runtime),
      Action::ResetFailedUnit(unit) => self.reset_failed_unit(unit),
      Action::RefreshServices => {
        let tx = self.action_tx.clone().unwrap();
        let scope = self.scope;
        let limit_units = self.limit_units.to_vec();
        tokio::spawn(async move {
          match systemd::get_all_services(scope, &limit_units).await {
            Ok(units) => {
              let _ = tx.send(Action::SetServices(units));
            },
            Err(e) => {
              error!("Failed to get services: {:?}", e);
              let error_string = match crate::ssh::remote_host() {
                Some(ssh_host) => format!(
                  "Lost connection to {} (or systemd stopped responding):\n{}\n\nRestart systemctl-tui to reconnect.",
                  ssh_host.host, e
                ),
                None => {
                  format!("Failed to get services:\n{e}\n\nCheck that systemd is running, or try running this tool with sudo.")
                },
              };
              let _ = tx.send(Action::ServicesRefreshFailed(error_string));
            },
          }
        });
      },
      Action::SetServices(units) => {
        self.refresh_error_shown = false;
        self.update_units(units);
        return Some(Action::Render);
      },
      Action::RefreshUnitFiles => {
        let tx = self.action_tx.clone().unwrap();
        let scope = self.scope;
        let limit_units = self.limit_units.clone();
        tokio::spawn(async move {
          match systemd::get_unit_files(scope, &limit_units).await {
            Ok(unit_files) => {
              let _ = tx.send(Action::SetUnitFiles(unit_files));
            },
            Err(e) => {
              error!("Failed to get unit files: {:?}", e);
              let _ = tx.send(Action::RefreshUnitDetails);
            },
          }
        });
      },
      Action::RefreshUnitRuntimeInfo(unit) => {
        let tx = self.action_tx.clone().unwrap();
        tokio::task::spawn_blocking(move || refresh_runtime_info(&tx, unit));
      },
      Action::RefreshUnitDetails => self.look_up_details(|_| true, true),
      Action::LookUpNewUnits => {
        let known = self.unit_details.take().unwrap_or_default();
        // Nobody asked for this one, so an error popping up would only be in the way
        self.look_up_details(|id| !known.contains_key(id), false);
        self.unit_details = Some(known);
      },
      Action::SetUnitDetails { lookup, report_error } => {
        self.pending_details_lookups = self.pending_details_lookups.saturating_sub(1);
        let details = self.unit_details.get_or_insert_default();
        details.extend(lookup.known);
        if lookup.error.is_none() {
          details.extend(lookup.assumed);
        } else {
          // Don't replace what an earlier lookup found out
          for (id, assumed) in lookup.assumed {
            details.entry(id).or_insert(assumed);
          }
        }
        self.refresh_filtered_units();
        if self.mode == Mode::UserMenu {
          self.fill_user_menu();
        }
        if let Some(error) = lookup.error {
          error!("Failed to look up some units: {error}");
          if report_error {
            return Some(Action::EnterError(format!(
              "Couldn't read who some units run as, or their timers. Some may be missing, or listed under the wrong user.\n\nTo try again, close this with esc, then press ctrl+p and choose Refresh units.\n\n{error}"
            )));
          }
        }
        return Some(Action::Render);
      },
      Action::SetUserFilter(user) => {
        self.user_filter = user;
        self.refresh_filtered_units();
        return Some(Action::EnterMode(self.filter_return_mode));
      },
      Action::TogglePackageUnits => {
        self.package_units = match self.package_units {
          PackageUnits::Shown => PackageUnits::Hidden,
          PackageUnits::Hidden => PackageUnits::Shown,
        };
        self.refresh_filtered_units();
        return Some(Action::Render);
      },
      Action::RefreshStatusFilterMenu => {
        self.refresh_filtered_units();
        return Some(Action::Render);
      },
      Action::SetUnitFiles(unit_files) => {
        self.merge_unit_files(unit_files);
        if let Some(tx) = &self.action_tx {
          let _ = tx.send(Action::RefreshUnitDetails);
        }
        return Some(Action::Render);
      },
      Action::KillService(service_name, signal) => self.kill_service(service_name, signal),
      Action::SpinnerTick => {
        self.spinner_tick = self.spinner_tick.wrapping_add(1);
        return Some(Action::Render);
      },
      Action::FinishTask => {
        // The task may have been cancelled just before, and something else opened since
        if self.mode == Mode::Processing {
          self.mode = Mode::ServiceList;
        } else if self.mode == Mode::Help && self.previous_mode == Some(Mode::Processing) {
          self.previous_mode = Some(Mode::ServiceList);
        }
        return Some(Action::Render);
      },
      Action::CancelTask => {
        if let Some(cancel_token) = self.cancel_token.take() {
          cancel_token.cancel();
        }
        self.mode = Mode::ServiceList;
        return Some(Action::Render);
      },
      _ => (),
    }
    None
  }

  fn render(&mut self, f: &mut Frame<'_>, rect: Rect) {
    // Theme colors for adaptive light/dark support
    let theme = self.theme;

    fn span(s: &str, color: Color) -> Span<'_> {
      Span::styled(s, Style::default().fg(color))
    }

    let rect = if self.show_logger {
      let chunks = Layout::new(Direction::Vertical, Constraint::from_percentages([50, 50])).split(rect);

      self.logger.render(f, chunks[1]);
      chunks[0]
    } else {
      rect
    };

    let rects = Layout::new(Direction::Vertical, [Constraint::Fill(1), Constraint::Length(1)]).split(rect);
    let main_panel = rects[0];
    let help_line_rect = rects[1];

    // Helper for colouring based on the same logic as sysz
    // https://github.com/joehillen/sysz/blob/8da8e0dcbfde8d68fbdb22382671e395bd370d69/sysz#L69C1-L72C24
    //    Some units are colored based on state:
    //    green       active
    //    red         failed
    //    yellow      not-found
    fn unit_color(unit: &UnitWithStatus) -> Color {
      if unit.is_active() {
        Color::Green
      } else if unit.is_failed() {
        Color::Red
      } else if unit.is_not_found() {
        Color::Yellow
      } else {
        Color::Reset
      }
    }

    // Wide terminals have room for schedules beside long unit names
    let units_width = if main_panel.width >= 100 { 40 } else { 30 };
    let chunks =
      Layout::new(Direction::Horizontal, [Constraint::Min(units_width), Constraint::Percentage(100)]).split(main_panel);
    let right_panel = chunks[1];
    let row_width = usize::from(chunks[0].width.saturating_sub(2));

    let items: Vec<ListItem> = self
      .filtered_units
      .items
      .iter()
      .map(|m| {
        let color = unit_color(&m.unit);
        let name = m.unit.short_name();
        let kind_prefix = if m.unit.is_template() {
          "[@] "
        } else {
          match m.unit.kind() {
            UnitKind::Timer => "[T] ",
            UnitKind::Service | UnitKind::Other => "",
          }
        };

        let mut spans = vec![Span::styled(kind_prefix, Style::default().fg(theme.muted).add_modifier(Modifier::DIM))];
        if m.match_indices.is_empty() {
          spans.push(Span::styled(name, Style::default().fg(color)));
        } else {
          // Build spans with highlighted matched characters
          let mut last_end = 0;

          for &idx in &m.match_indices {
            if idx > last_end && idx <= name.len() {
              // Non-matched portion
              spans.push(Span::styled(&name[last_end..idx], Style::default().fg(color)));
            }
            // Matched character - bold + underlined
            if idx < name.len() {
              let char_end = name[idx..].chars().next().map(|c| idx + c.len_utf8()).unwrap_or(idx + 1);
              spans.push(Span::styled(
                &name[idx..char_end],
                Style::default().fg(color).add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
              ));
              last_end = char_end;
            }
          }

          if last_end < name.len() {
            spans.push(Span::styled(&name[last_end..], Style::default().fg(color)));
          }
        }

        if let Some(schedule) = m.schedule_summary() {
          let free_width = row_width.saturating_sub(Line::from(spans.clone()).width() + 1);
          let schedule = truncate_to_width(&schedule, free_width as u16);
          let gap = free_width.saturating_sub(Line::from(schedule.as_str()).width()) + 1;
          let color = if m.timers.iter().any(|timer| timer.unit.is_failed()) { Color::Red } else { theme.muted };
          spans.push(Span::raw(" ".repeat(gap)));
          spans.push(Span::styled(schedule, Style::default().fg(color).add_modifier(Modifier::DIM)));
        }
        ListItem::new(Line::from(spans))
      })
      .collect();

    // Borders and the padding of `block_title` take two columns each
    let units_title = self.units_title(chunks[0].width.saturating_sub(4));

    // Create a List from all list items and highlight the currently selected one
    let items = List::new(items)
      .block(
        Block::default()
          .borders(Borders::ALL)
          .border_type(BorderType::Rounded)
          .border_style(if self.mode == Mode::ServiceList {
            Style::default().fg(theme.accent)
          } else {
            Style::default()
          })
          .title(block_title(units_title)),
      )
      .highlight_style(Style::default().bg(Color::DarkGray).add_modifier(Modifier::BOLD));

    self.services_panel = chunks[0];

    f.render_stateful_widget(items, chunks[0], &mut self.filtered_units.state);

    let selected_item = self.filtered_units.selected();
    let is_remote = crate::ssh::remote_host().is_some();

    // Details rows: base unit facts on the left, runtime stats (fetched lazily on selection)
    // in a second column on wide terminals, or folded into a single "Runtime" row otherwise.
    let dim = Style::default().add_modifier(Modifier::DIM);
    let mut rows: Vec<(&str, Line)> = vec![];
    let mut stat_rows: Vec<(&str, Line)> = vec![];
    let mut explanation: Option<&'static str> = None;

    if let Some(m) = selected_item {
      rows.push(("Description", Line::from(m.unit.description.as_str())));
      explanation = crate::unit_descriptions::explain(&m.unit.name, m.unit.scope);

      let mut active_spans = if m.unit.is_template() {
        vec![Span::styled("template (not an instance)", dim)]
      } else {
        let active_color = match m.unit.activation_state.as_str() {
          "active" => Color::Green,
          "failed" => Color::Red,
          _ => Color::Reset,
        };
        vec![Span::styled(
          format!("{} ({})", m.unit.activation_state, m.unit.sub_state),
          Style::default().fg(active_color),
        )]
      };
      if !m.unit.is_template() {
        if let Some(info) = &self.runtime_info {
          if m.unit.activation_state == "failed" {
            if let Some(result) = info.result.as_deref().filter(|r| *r != "success") {
              let status =
                info.exec_main_status.filter(|&s| s != 0).map(|s| format!(", status={s}")).unwrap_or_default();
              active_spans.push(Span::styled(format!(" ({result}{status})"), Style::default().fg(Color::Red)));
            }
          }
          let since = if m.unit.activation_state == "active" {
            info.active_enter_timestamp.as_deref()
          } else {
            info.inactive_enter_timestamp.as_deref()
          };
          if let Some((absolute, relative)) = since.and_then(|timestamp| format_systemd_timestamp(timestamp, is_remote))
          {
            let relative = relative.map(|r| format!(" ({r})")).unwrap_or_default();
            active_spans.push(Span::styled(format!(" since {absolute}{relative}"), dim));
          }
        }
      }
      rows.push(("Active", Line::from(active_spans)));

      if m.unit.is_template() {
        rows.push(("Instance", Line::from(template_instance_example(&m.unit.name))));
      }

      // Enablement, scope, and any load problem share a line
      let enablement_state = m.unit.enablement_state.as_deref().unwrap_or("");
      let enablement_color = match enablement_state {
        "enabled" => Color::Green,
        "disabled" => Color::Yellow,
        "masked" | "masked-runtime" => Color::Red,
        _ => Color::Reset,
      };
      let scope = match m.unit.scope {
        UnitScope::Global => "global",
        UnitScope::User => "user",
      };
      let mut state_spans = vec![
        Span::styled(enablement_state, Style::default().fg(enablement_color)),
        Span::styled(format!(" · {scope}"), dim),
      ];
      if m.unit.load_state != "loaded" {
        let load_color = match m.unit.load_state.as_str() {
          "not-found" => Color::Yellow,
          "error" | "masked" | "bad-setting" => Color::Red,
          _ => Color::Reset,
        };
        state_spans.push(Span::styled(format!(" · {}", m.unit.load_state), Style::default().fg(load_color)));
      }
      rows.push(("Enablement", Line::from(state_spans)));

      rows.push((
        "Unit file",
        match &m.unit.file_path {
          Some(Ok(file_path)) => Line::from(file_path.as_str()),
          Some(Err(e)) => Line::from(Span::styled(e.as_str(), Style::default().fg(Color::Red))),
          None => Line::from(""),
        },
      ));

      for timer in &m.timers {
        let color = if timer.unit.is_active() {
          Color::Green
        } else if timer.unit.is_failed() {
          Color::Red
        } else {
          Color::Reset
        };
        let mut spans = vec![
          Span::raw(timer.unit.name.as_str()),
          Span::styled(format!(" · {}", timer.unit.activation_state), Style::default().fg(color)),
        ];
        if let Some(enablement) = &timer.unit.enablement_state {
          spans.push(Span::styled(format!(" · {enablement}"), dim));
        }
        rows.push(("Timer", Line::from(spans)));
        for schedule in &timer.schedules {
          rows.push(("Schedule", Line::from(schedule.as_str())));
        }
        if let Some(info) = self.timer_info.get(&timer.unit.id()) {
          rows.extend(trigger_rows(info, is_remote));
        }
      }

      if let Some(info) = &self.runtime_info {
        if let Some(pid) = info.main_pid {
          stat_rows.push(("PID", Line::from(pid.to_string())));
        }
        if let Some(memory) = info.memory_current {
          stat_rows.push(("Memory", Line::from(format_bytes(memory))));
        }
        if let Some(tasks) = info.tasks_current {
          stat_rows.push(("Tasks", Line::from(tasks.to_string())));
        }
        if let Some(cpu) = info.cpu_usage_nsec.filter(|&n| n > 0) {
          stat_rows.push(("CPU", Line::from(format_cpu_nsec(cpu))));
        }
        if let Some(restarts) = info.n_restarts.filter(|&n| n > 0) {
          stat_rows
            .push(("Restarts", Line::from(Span::styled(restarts.to_string(), Style::default().fg(Color::Yellow)))));
        }
        if m.unit.kind() == UnitKind::Timer {
          stat_rows.extend(trigger_rows(info, is_remote));
          if let Some(unit) = &info.triggered_unit {
            stat_rows.push(("Activates", Line::from(unit.as_str())));
          }
          for schedule in &info.timer_schedules {
            stat_rows.push(("Schedule", Line::from(schedule.as_str())));
          }
          if info.persistent == Some(true) {
            stat_rows.push(("Persistent", Line::from("yes")));
          }
          if let Some(delay) = &info.randomized_delay {
            if delay != "0" {
              stat_rows.push(("Random delay", Line::from(delay.as_str())));
            }
          }
          if let Some(accuracy) = &info.accuracy {
            stat_rows.push(("Accuracy", Line::from(accuracy.as_str())));
          }
        }
      }
    }

    fn label_width(rows: &[(&str, Line)]) -> u16 {
      rows.iter().map(|(label, _)| label.len() + 2).max().unwrap_or(0) as u16
    }

    fn value_width(rows: &[(&str, Line)]) -> u16 {
      rows.iter().map(|(_, value)| value.width()).max().unwrap_or(0) as u16
    }

    const MIN_DETAILS_VALUE_WIDTH: u16 = 20;
    const COLUMN_GAP: u16 = 2;

    let timer_details = selected_item.is_some_and(|m| m.unit.kind() == UnitKind::Timer);
    let details_inner_width = right_panel.width.saturating_sub(2);
    let stat_column_width = label_width(&stat_rows) + value_width(&stat_rows);
    let two_column_min_width = label_width(&rows) + MIN_DETAILS_VALUE_WIDTH + COLUMN_GAP + stat_column_width;
    let two_columns = !stat_rows.is_empty() && details_inner_width >= two_column_min_width;
    if !two_columns && !stat_rows.is_empty() {
      if timer_details {
        // Timer metadata is the main reason to select a timer. Keep it readable on
        // narrow terminals instead of folding the whole schedule into one clipped line.
        rows.append(&mut stat_rows);
      } else {
        // Narrow terminal: fold service stats into one line to save vertical space.
        let mut spans: Vec<Span> = vec![];
        for (i, (label, line)) in stat_rows.drain(..).enumerate() {
          if i > 0 {
            spans.push(Span::styled(" · ", dim));
          }
          spans.push(Span::styled(format!("{label} "), dim));
          spans.extend(line.spans);
        }
        rows.push(("Runtime", Line::from(spans)));
      }
    }

    fn split_labels_values<'a>(rows: Vec<(&'a str, Line<'a>)>) -> (Vec<Line<'a>>, Vec<Line<'a>>) {
      rows.into_iter().map(|(label, value)| (Line::from(format!("{label}: ")), value)).unzip()
    }

    // Size the details panel to its content instead of a fixed height
    let grid_height = rows.len().max(stat_rows.len()).max(1) as u16;
    // Always leave a few rows for logs. On tiny terminals the lower-priority
    // detail rows are clipped, which is more useful than hiding logs entirely.
    let max_details_height = right_panel.height.saturating_sub(4).max(3).min(right_panel.height);
    let details_height = (grid_height + 2).min(max_details_height);
    let right_panel =
      Layout::new(Direction::Vertical, [Constraint::Length(details_height), Constraint::Percentage(100)])
        .split(right_panel);
    let details_panel = right_panel[0];
    let logs_panel = right_panel[1];

    let details_block =
      Block::default().title(block_title("Details")).borders(Borders::ALL).border_type(BorderType::Rounded);
    let details_inner = details_block.inner(details_panel);
    f.render_widget(details_block, details_panel);

    let panes = if two_columns {
      Layout::new(
        Direction::Horizontal,
        [
          Constraint::Length(label_width(&rows)),
          Constraint::Fill(1),
          Constraint::Length(COLUMN_GAP),
          Constraint::Length(label_width(&stat_rows)),
          Constraint::Length(value_width(&stat_rows)),
        ],
      )
      .split(details_inner)
    } else {
      Layout::new(Direction::Horizontal, [Constraint::Length(label_width(&rows)), Constraint::Fill(1)])
        .split(details_inner)
    };

    // Every details value line (and runtime stat line) is hoverable and click-to-copy. Register
    // each rendered line's rect and text, bolding the hovered one.
    self.copyable_fields.clear();
    fn register_copyable_fields(
      values: &mut [Line],
      pane: Rect,
      mouse: Position,
      skip: Option<usize>,
      out: &mut Vec<(Rect, String)>,
    ) {
      for (i, line) in values.iter_mut().enumerate() {
        if i as u16 >= pane.height {
          break;
        }
        if skip == Some(i) {
          continue;
        }
        let text = line.spans.iter().map(|s| s.content.as_ref()).collect::<String>().trim().to_string();
        if text.is_empty() {
          continue;
        }
        let rect = Rect { x: pane.x, y: pane.y + i as u16, width: (line.width() as u16).min(pane.width), height: 1 };
        if rect.contains(mouse) {
          line.style = line.style.add_modifier(Modifier::BOLD);
        }
        out.push((rect, text));
      }
    }

    let (labels, mut values) = split_labels_values(rows);
    self.explanation_button_rect = None;
    let mut explanation_description = None;
    if explanation.is_some() && !values.is_empty() && panes[1].width > 0 {
      let (separator, hint) = match panes[1].width {
        1 => ("", "?"),
        2..=3 => (" ", "?"),
        _ => (" ", "[?]"),
      };
      let hint_width = Line::from(format!("{separator}{hint}")).width() as u16;
      let description_width = panes[1].width.saturating_sub(hint_width);
      let full_description = values[0].spans.iter().map(|s| s.content.as_ref()).collect::<String>();

      let description = truncate_to_width(&full_description, description_width);
      let description_width = Line::from(description.as_str()).width() as u16;
      let separator_width = Line::from(separator).width() as u16;
      let hint_width = Line::from(hint).width() as u16;
      let button_rect =
        Rect { x: panes[1].x + description_width + separator_width, y: panes[1].y, width: hint_width, height: 1 };
      let hovered = button_rect.contains(self.mouse_position);
      let mut hint_style = Style::default().fg(theme.accent).add_modifier(Modifier::UNDERLINED);
      if hovered {
        hint_style = hint_style.add_modifier(Modifier::BOLD | Modifier::REVERSED);
      }
      values[0] = Line::from(vec![Span::raw(description), Span::raw(separator), Span::styled(hint, hint_style)]);
      self.explanation_button_rect = Some(button_rect);
      explanation_description = Some((full_description, description_width));
    }

    let explanation_row = self.explanation_button_rect.map(|_| 0);
    if let Some((description, width)) = explanation_description {
      if width > 0 {
        let rect = Rect { x: panes[1].x, y: panes[1].y, width, height: 1 };
        if rect.contains(self.mouse_position) {
          values[0].spans[0].style = values[0].spans[0].style.add_modifier(Modifier::BOLD);
        }
        self.copyable_fields.push((rect, description));
      }
    }
    register_copyable_fields(&mut values, panes[1], self.mouse_position, explanation_row, &mut self.copyable_fields);
    f.render_widget(Paragraph::new(labels).alignment(ratatui::layout::Alignment::Right), panes[0]);
    f.render_widget(Paragraph::new(values), panes[1]);

    if two_columns {
      let (stat_labels, mut stat_values) = split_labels_values(stat_rows);
      register_copyable_fields(&mut stat_values, panes[4], self.mouse_position, None, &mut self.copyable_fields);
      f.render_widget(Paragraph::new(stat_labels).alignment(ratatui::layout::Alignment::Right), panes[3]);
      f.render_widget(Paragraph::new(stat_values), panes[4]);
    }

    let logs: Box<dyn Iterator<Item = &LogEntry>> = match self.log_order {
      LogOrder::NewestFirst => Box::new(self.logs.iter().rev()),
      LogOrder::OldestFirst => Box::new(self.logs.iter()),
    };
    let log_lines = logs
      .map(|entry| {
        // Colorize by syslog priority, like journalctl does in a terminal:
        // err and worse red, warnings yellow, debug dimmed.
        let content_style = match entry.priority {
          Some(p) if p <= 3 => Style::default().fg(Color::Red),
          Some(4) => Style::default().fg(Color::Yellow),
          Some(7) => Style::default().add_modifier(Modifier::DIM),
          _ => Style::default(),
        };
        let mut spans = Vec::new();
        if let Some(timestamp) = &entry.timestamp {
          spans.push(Span::styled(timestamp.as_str(), Style::default().add_modifier(Modifier::DIM)));
          spans.push(Span::raw(" "));
        }
        // Colors from the service itself win over the priority color
        let mut pos = 0;
        for run in &entry.styled_runs {
          spans.push(Span::styled(&entry.content[pos..run.range.start], content_style));
          spans.push(Span::styled(&entry.content[run.range.clone()], content_style.patch(ansi_to_style(run.style))));
          pos = run.range.end;
        }
        spans.push(Span::styled(&entry.content[pos..], content_style));
        Line::from(spans)
      })
      .collect_vec();

    let order_label = match self.log_order {
      LogOrder::NewestFirst => "newest first",
      LogOrder::OldestFirst => "oldest first",
    };
    let logs_unit = selected_item.map(|selected| selected.unit.name.as_str()).unwrap_or("unit");
    let paragraph = Paragraph::new(log_lines)
      .block(
        Block::default()
          .title(block_title(format!("Logs — {logs_unit} [{order_label}; ctrl+r to reverse]")))
          .borders(Borders::ALL)
          .border_type(BorderType::Rounded),
      )
      .style(Style::default())
      .wrap(Wrap { trim: true });

    // line_count wraps at the given width but includes the block's border rows in its count,
    // so wrap at the inner width and compare against the full panel height.
    let inner_width = logs_panel.width.saturating_sub(2);
    let total_lines = u16::try_from(paragraph.line_count(inner_width)).unwrap_or(u16::MAX);
    let max_offset = total_lines.saturating_sub(logs_panel.height);
    self.logs_max_scroll_offset = max_offset;
    self.logs_scroll_offset = if self.log_order == LogOrder::OldestFirst && self.follow_logs {
      max_offset
    } else {
      self.logs_scroll_offset.min(max_offset)
    };

    let paragraph = paragraph.scroll((self.logs_scroll_offset, 0));
    f.render_widget(paragraph, logs_panel);

    if max_offset > 0 {
      let viewport_height = logs_panel.height.saturating_sub(2) as usize;
      // ScrollbarState treats content_length - 1 as its maximum position, so describe the
      // possible scroll offsets here rather than passing the paragraph's total height.
      let scroll_positions = max_offset as usize + 1;
      let mut scrollbar_state = ScrollbarState::new(scroll_positions)
        .position(self.logs_scroll_offset as usize)
        .viewport_content_length(viewport_height);
      let scrollbar = Scrollbar::new(ScrollbarOrientation::VerticalRight).begin_symbol(None).end_symbol(None);
      f.render_stateful_widget(scrollbar, logs_panel.inner(Margin::new(0, 1)), &mut scrollbar_state);
    }

    // Inner area of the logs panel (border-excluded), used for mouse hit-testing and selection.
    self.logs_panel_inner = logs_panel.inner(Margin::new(1, 1));

    if let Some((anchor, cursor)) = self.logs_selection {
      let inner = self.logs_panel_inner;
      // Normalize selection ordering by (y, then x).
      let (start, end) = if (anchor.y, anchor.x) <= (cursor.y, cursor.x) { (anchor, cursor) } else { (cursor, anchor) };

      let buf = f.buffer_mut();
      let mut selected_rows: Vec<String> = Vec::new();

      if inner.width > 0 && inner.height > 0 {
        let left = inner.x;
        let right = inner.x + inner.width - 1;

        for y in start.y..=end.y {
          if y < inner.y || y >= inner.y + inner.height {
            continue;
          }

          let (row_start_x, row_end_x) = if start.y == end.y {
            (start.x.max(left), end.x.min(right))
          } else if y == start.y {
            (start.x.max(left), right)
          } else if y == end.y {
            (left, end.x.min(right))
          } else {
            (left, right)
          };

          if row_start_x > row_end_x {
            continue;
          }

          let mut row_text = String::new();
          for x in row_start_x..=row_end_x {
            if let Some(cell) = buf.cell_mut(Position::new(x, y)) {
              cell.modifier.insert(Modifier::REVERSED);
              row_text.push_str(cell.symbol());
            }
          }
          selected_rows.push(row_text.trim_end().to_string());
        }
      }

      self.selected_log_text = selected_rows.join("\n");
    }

    if self.mode == Mode::Help {
      let popup = f.area().centered(Constraint::Length(50), Constraint::Length(24));

      let primary = |s| Span::styled(s, Style::default().fg(theme.primary));
      let help_lines = vec![
        Line::from(Span::styled("Shortcuts", Style::default().add_modifier(Modifier::UNDERLINED))),
        Line::from(vec![primary("ctrl+C"), Span::raw(" or "), primary("ctrl+Q"), Span::raw(" to quit")]),
        Line::from(vec![primary("ctrl+P"), Span::raw(" opens all commands")]),
        Line::from(vec![primary("ctrl+L"), Span::raw(" toggles the logger pane")]),
        Line::from(vec![primary("ctrl+R"), Span::raw(" reverses the log order")]),
        Line::from(vec![primary("o"), Span::raw(" opens the logs in a pager")]),
        Line::from(vec![primary("PageUp"), Span::raw(" / "), primary("PageDown"), Span::raw(" scroll the logs")]),
        Line::from(vec![primary("Home"), Span::raw(" / "), primary("End"), Span::raw(" scroll to top/bottom")]),
        Line::from(vec![primary("Enter"), Span::raw(" or "), primary("Space"), Span::raw(" open unit commands")]),
        Line::from(vec![primary("f"), Span::raw(" / "), primary("F2"), Span::raw(" filter units")]),
        Line::from(vec![primary("u"), Span::raw(" choose whose units to show")]),
        Line::from(vec![primary("p"), Span::raw(" show/hide package units")]),
        Line::from(vec![primary("e"), Span::raw(" / "), primary("E"), Span::raw(" edit unit (drop-in / full file)")]),
        Line::from(vec![primary("v"), Span::raw(" view unit file and drop-ins")]),
        Line::from(vec![primary("?"), Span::raw(" / "), primary("F1"), Span::raw(" open this help pane")]),
        Line::from(vec![primary("mouse"), Span::raw(": drag to select+copy logs, wheel to scroll")]),
        Line::from(""),
        Line::from(Span::styled("Vim Style Shortcuts", Style::default().add_modifier(Modifier::UNDERLINED))),
        Line::from(vec![primary("j"), Span::raw(" / "), primary("k"), Span::raw(" navigate down/up")]),
        Line::from(vec![
          primary("/"),
          Span::raw(" search: "),
          primary("Enter"),
          Span::raw(" keeps it, "),
          primary("Esc"),
          Span::raw(" clears it"),
        ]),
        Line::from(vec![primary("g"), Span::raw(" / "), primary("G"), Span::raw(" jump to first/last unit")]),
        Line::from(vec![primary("ctrl+U"), Span::raw(" / "), primary("ctrl+D"), Span::raw(" scroll the logs")]),
      ];

      let name = env!("CARGO_PKG_NAME");
      let version = env!("CARGO_PKG_VERSION");
      let title = format!("Help for {name} v{version}");

      let paragraph = Paragraph::new(help_lines)
        .block(Block::default().title(block_title(title)).borders(Borders::ALL).border_type(BorderType::Rounded))
        .style(Style::default())
        .wrap(Wrap { trim: true });

      f.render_widget(Clear, popup);
      f.render_widget(paragraph, popup);
    }

    if self.mode == Mode::Error {
      let popup = f.area().centered(Constraint::Length(50), Constraint::Length(12));
      let error_lines = self.error_message.split('\n').map(Line::from).collect_vec();
      let paragraph = Paragraph::new(error_lines)
        .block(
          Block::default()
            .title(block_title("Error"))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(Color::Red)),
        )
        .wrap(Wrap { trim: true });

      f.render_widget(Clear, popup);
      f.render_widget(paragraph, popup);
    }

    if self.mode == Mode::UnitExplanation {
      let selected = self.filtered_units.selected();
      let text = selected.and_then(|s| crate::unit_descriptions::explain(&s.unit.name, s.unit.scope)).unwrap_or("");
      let title = selected.map(|s| format!("What is {}?", s.unit.name)).unwrap_or_else(|| "What is it?".to_string());

      let area = f.area();
      let popup_width = 64u16.min(area.width.saturating_sub(4)).max(20);
      let wrapped = word_wrap(text, popup_width.saturating_sub(4) as usize);
      let disclaimer = word_wrap(
        "Matched by unit name and scope; locally replaced units may differ.",
        popup_width.saturating_sub(4) as usize,
      );
      // leading blank + text + blank + disclaimer + blank + hint + 2 borders
      let popup_height = (wrapped.len() as u16 + disclaimer.len() as u16 + 6).min(area.height.saturating_sub(2));
      let popup = area.centered(Constraint::Length(popup_width), Constraint::Length(popup_height));

      let mut lines = vec![Line::from("")];
      lines.extend(wrapped.into_iter().map(Line::from));
      lines.push(Line::from(""));
      lines.extend(disclaimer.into_iter().map(|line| Line::from(Span::styled(line, dim))));
      lines.push(Line::from(""));
      lines.push(Line::from(Span::styled("Press esc to close", dim)));

      let paragraph = Paragraph::new(lines)
        .block(
          Block::default()
            .title(block_title(title))
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.accent))
            .padding(ratatui::widgets::Padding::horizontal(1)),
        )
        .wrap(Wrap { trim: true });

      f.render_widget(Clear, popup);
      f.render_widget(paragraph, popup);
    }

    let selected_unit_name = match self.filtered_units.selected() {
      Some(s) => &s.unit.name,
      None => "",
    };

    // Help line at the bottom

    // The command palette takes `?` as text
    let help_hint = if self.mode == Mode::CommandPalette { "" } else { "Help: ? | " };
    let version = format!(" {help_hint}v{}", env!("CARGO_PKG_VERSION"));

    let help_line_rects =
      Layout::new(Direction::Horizontal, [Constraint::Fill(1), Constraint::Length(version.len() as u16)])
        .split(help_line_rect);
    let help_rect = help_line_rects[0];
    let version_rect = help_line_rects[1];

    let help_line = match self.mode {
      Mode::Search => {
        Line::from(vec![Span::styled("/", Style::default().fg(theme.accent)), Span::raw(self.input.value())])
      },
      Mode::ServiceList => {
        // The search stays on the line it was typed in for as long as it applies
        let mut line = if self.input.value().is_empty() {
          Line::from(span("Search: /", theme.primary))
        } else {
          Line::from(vec![
            Span::styled(format!("/{}", self.input.value()), Style::default().fg(theme.accent)),
            span(" (clear: esc)", theme.primary),
          ])
        };
        let mut hints =
          vec!["Commands: enter", "Logs: o", "User: u", "Packages: p", "Filter: f", "Quit: q", "Palette: ctrl+p"];
        // Editing isn't supported in remote mode yet
        if crate::ssh::remote_host().is_none() {
          hints.push("Edit: e/E");
        }
        hints.push("View: v");
        // Most useful first, leaving out those that don't fit
        for hint in hints {
          let mut spans = vec![span(" | ", theme.primary), span(hint, theme.primary)];
          if hint.starts_with("Filter") && self.is_status_filter_active() {
            spans.push(Span::styled(" ●", Style::default().fg(theme.accent)));
          }
          let width = spans.iter().map(Span::width).sum::<usize>();
          if line.width() + width <= usize::from(help_rect.width) {
            line.spans.extend(spans);
          }
        }
        line
      },
      Mode::Help => Line::from(span("Close menu: <esc>", theme.primary)),
      Mode::ActionMenu => Line::from(span("Run command: <enter> | Close menu: <esc>", theme.primary)),
      Mode::Processing => Line::from(span("Cancel task: <esc>", theme.primary)),
      Mode::Error => Line::from(span("Close menu: <esc>", theme.primary)),
      Mode::UnitExplanation => Line::from(span("Close: <esc>", theme.primary)),
      Mode::UserMenu => Line::from(span("Choose: <enter> | Close: <esc>", theme.primary)),
      Mode::SignalMenu => Line::from(span("Send signal: <enter> | Close menu: <esc>", theme.primary)),
      Mode::StatusFilter => Line::from(span("Toggle: <space> | All: a | None: n | Close: <esc>", theme.primary)),
      Mode::CommandPalette => {
        Line::from(span("Run command: <enter> | Navigate: <up>/<down> | Close: <esc>", theme.primary))
      },
    };

    if self.mode == Mode::Search {
      // Keep the cursor in view when the search is longer than the line
      let cursor = self.input.visual_cursor() as u16 + 1;
      let scroll = cursor.saturating_sub(help_rect.width.saturating_sub(1));
      f.render_widget(Paragraph::new(help_line).scroll((0, scroll)), help_rect);
      if !help_rect.is_empty() {
        f.set_cursor_position((help_rect.x + cursor - scroll, help_rect.y));
      }
    } else {
      f.render_widget(help_line, help_rect);
    }
    f.render_widget(Line::from(version), version_rect);

    let title = match self.mode {
      Mode::SignalMenu => format!("Signals for {selected_unit_name}"),
      Mode::UserMenu => "Show units run by".to_string(),
      _ => format!("Commands for {selected_unit_name}"),
    };
    let mut min_width = block_title(title.as_str()).width() as u16 + 2; // title plus corners
    let item_width = self.menu_items.items.iter().map(|item| item.name.chars().count() as u16 + 5).max().unwrap_or(0);
    min_width = min_width.max(item_width);

    let popup_width = min_width.min(f.area().width);

    self.filter_item_rects.clear();
    self.menu_item_rects.clear();
    self.command_item_rects.clear();
    if self.mode == Mode::StatusFilter {
      // Custom grouped layout for the status filter popup
      let mut lines: Vec<Line> = Vec::new();
      let mut line_item_indices: Vec<Option<usize>> = Vec::new();
      let mut idx = 0;
      let full_height = STATUS_CATEGORIES.len() + UnitStatus::ALL.len() + 2;
      let compact = usize::from(f.area().height) < full_height;
      for (category_name, filters) in STATUS_CATEGORIES {
        if !compact {
          lines.push(Line::from(Span::styled(
            *category_name,
            Style::default().fg(theme.muted).add_modifier(Modifier::BOLD),
          )));
          line_item_indices.push(None);
        }
        for filter in *filters {
          let is_checked = self.filtered_statuses.contains(filter);
          let is_selected = idx == self.filter_cursor;

          let check_span =
            if is_checked { Span::styled("✓ ", Style::default().fg(theme.accent)) } else { Span::raw("  ") };
          let name_color = if is_checked { theme.accent } else { theme.muted };
          let name_span = Span::styled(format!("{:<12}", filter.label()), Style::default().fg(name_color));
          let key_span = Span::styled(format!("{}", filter.shortcut_key()), Style::default().fg(theme.primary));

          let line_spans = vec![Span::raw("  "), check_span, name_span, Span::raw(" "), key_span];
          if is_selected {
            lines.push(Line::from(line_spans).style(Style::default().bg(Color::DarkGray).add_modifier(Modifier::BOLD)));
          } else {
            lines.push(Line::from(line_spans));
          }
          line_item_indices.push(Some(idx));
          idx += 1;
        }
      }

      let filter_popup_width = 20u16.min(f.area().width);
      let height = lines.len() as u16 + 2;
      let popup = f.area().centered(Constraint::Length(filter_popup_width), Constraint::Length(height));
      self.filter_popup_rect = popup;

      for (i, item_idx) in line_item_indices.iter().enumerate() {
        if let Some(item_idx) = item_idx {
          let rect =
            Rect { x: popup.x + 1, y: popup.y + 1 + i as u16, width: popup.width.saturating_sub(2), height: 1 };
          self.filter_item_rects.push((rect, *item_idx));
        }
      }

      let paragraph = Paragraph::new(lines).block(
        Block::default()
          .borders(Borders::ALL)
          .border_type(BorderType::Rounded)
          .border_style(Style::default().fg(theme.accent))
          .title(block_title("Unit filters")),
      );

      f.render_widget(Clear, popup);
      f.render_widget(paragraph, popup);
    }

    if self.mode == Mode::CommandPalette {
      let area = f.area();
      let popup_width = 64.min(area.width).max(1);
      let categories = self.command_items.items.iter().map(|command| command.category.as_str()).unique().collect_vec();
      let category_count = categories.len();
      let grouped_line_count = self.command_items.items.len() + category_count;
      let show_categories =
        self.command_input.value().is_empty() && grouped_line_count.saturating_add(5) <= usize::from(area.height);

      let mut lines: Vec<(Line, Option<usize>)> = Vec::new();
      if self.command_items.items.is_empty() {
        lines.push((Line::from(Span::styled("  No matching commands", Style::default().fg(theme.muted))), None));
      } else if show_categories {
        for category in categories {
          let commands = self
            .command_items
            .items
            .iter()
            .enumerate()
            .filter(|(_, command)| command.category == category)
            .collect_vec();
          if commands.is_empty() {
            continue;
          }
          lines.push((
            Line::from(Span::styled(
              format!(" {category}"),
              Style::default().fg(theme.muted).add_modifier(Modifier::BOLD),
            )),
            None,
          ));
          for (index, command) in commands {
            lines.push((
              command_palette_line(
                command,
                self.command_items.state.selected() == Some(index),
                popup_width,
                theme,
                false,
              ),
              Some(index),
            ));
          }
        }
      } else {
        let show_inline_category = popup_width >= 50;
        for (index, command) in self.command_items.items.iter().enumerate() {
          lines.push((
            command_palette_line(
              command,
              self.command_items.state.selected() == Some(index),
              popup_width,
              theme,
              show_inline_category,
            ),
            Some(index),
          ));
        }
      }

      let desired_height = (lines.len() as u16).saturating_add(5);
      let popup_height = desired_height.min(area.height).max(1);
      let popup = area.centered(Constraint::Length(popup_width), Constraint::Length(popup_height));
      self.command_popup_rect = popup;

      let outer = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(theme.accent))
        .title(block_title("All commands"));
      f.render_widget(Clear, popup);
      f.render_widget(outer, popup);

      let inner = popup.inner(Margin::new(1, 1));
      let search_height = inner.height.min(3);
      let search_rect = Rect { x: inner.x, y: inner.y, width: inner.width, height: search_height };
      let search_width = search_rect.width.saturating_sub(2).max(1);
      let scroll = self.command_input.visual_scroll(search_width as usize);
      let search = Paragraph::new(self.command_input.value()).scroll((0, scroll as u16)).block(
        Block::default().borders(Borders::ALL).border_type(BorderType::Rounded).title(block_title("Search commands")),
      );
      f.render_widget(search, search_rect);

      let list_rect = Rect {
        x: inner.x,
        y: inner.y.saturating_add(search_height),
        width: inner.width,
        height: inner.height.saturating_sub(search_height),
      };
      let visible_lines = usize::from(list_rect.height);
      let selected_line =
        lines.iter().position(|(_, command_index)| *command_index == self.command_items.state.selected()).unwrap_or(0);
      let start = selected_line.saturating_sub(visible_lines.saturating_sub(1));
      for (row, (line, command_index)) in lines.into_iter().skip(start).take(visible_lines).enumerate() {
        let rect = Rect { x: list_rect.x, y: list_rect.y + row as u16, width: list_rect.width, height: 1 };
        f.render_widget(Paragraph::new(line), rect);
        if let Some(command_index) = command_index {
          self.command_item_rects.push((rect, command_index));
        }
      }

      if search_rect.width > 2 && search_rect.height > 2 {
        let cursor_x = search_rect.x + 1 + (self.command_input.cursor() as u16).saturating_sub(scroll as u16);
        f.set_cursor_position((cursor_x.min(search_rect.x + search_rect.width - 2), search_rect.y + 1));
      }
    }

    if matches!(self.mode, Mode::ActionMenu | Mode::SignalMenu | Mode::UserMenu) {
      let height = self.menu_items.items.len() as u16 + 2;
      let popup = f.area().centered(Constraint::Length(popup_width), Constraint::Length(height));
      self.menu_popup_rect = popup;

      let items: Vec<ListItem> = self
        .menu_items
        .items
        .iter()
        .map(|i| {
          let key_string = Span::styled(format!(" {:1} ", i.key_string()), Style::default().fg(theme.primary));
          let line = Line::from(vec![key_string, Span::raw(&i.name)]);
          ListItem::new(line)
        })
        .collect();
      let items = List::new(items)
        .block(
          Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(theme.accent))
            .title(block_title(title)),
        )
        .highlight_style(Style::default().bg(Color::DarkGray).add_modifier(Modifier::BOLD));

      let offset = self.menu_items.state.offset();
      for i in offset..self.menu_items.items.len() {
        let rect = Rect {
          x: popup.x + 1,
          y: popup.y + 1 + (i - offset) as u16,
          width: popup.width.saturating_sub(2),
          height: 1,
        };
        if popup.height > 2 && rect.y < popup.y + popup.height - 1 {
          self.menu_item_rects.push((rect, i));
        }
      }

      f.render_widget(Clear, popup);
      f.render_stateful_widget(items, popup, &mut self.menu_items.state);
    }

    if self.mode == Mode::Processing {
      let height = self.menu_items.items.len() as u16 + 2;
      let popup = f.area().centered(Constraint::Length(popup_width), Constraint::Length(height));

      static SPINNER_CHARS: &[char] = &['⣷', '⣯', '⣟', '⡿', '⢿', '⣻', '⣽', '⣾'];

      let spinner_char = SPINNER_CHARS[self.spinner_tick as usize % SPINNER_CHARS.len()];
      // TODO: make this a spinner
      let paragraph = Paragraph::new(vec![Line::from(format!("{spinner_char}"))])
        .block(
          Block::default()
            .title(block_title("Processing"))
            .border_type(BorderType::Rounded)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(theme.accent)),
        )
        .style(Style::default())
        .wrap(Wrap { trim: true });

      f.render_widget(Clear, popup);
      f.render_widget(paragraph, popup);
    }

    self.render_toast(f);
  }
}

/// Fetch a unit's runtime info and send it to the UI.
fn refresh_runtime_info(tx: &UnboundedSender<Action>, unit: UnitId) {
  match systemd::get_unit_runtime_info(&unit) {
    Ok(info) => {
      let _ = tx.send(Action::SetUnitRuntimeInfo { unit, info: Box::new(info) });
      let _ = tx.send(Action::Render);
    },
    Err(e) => error!("Failed to refresh runtime info for {}: {e}", unit.name),
  }
}

/// Details rows for when a timer next runs and last ran.
fn trigger_rows(info: &UnitRuntimeInfo, is_remote: bool) -> Vec<(&'static str, Line<'static>)> {
  [("Next trigger", &info.next_elapse), ("Last trigger", &info.last_trigger)]
    .into_iter()
    .filter_map(|(label, timestamp)| {
      let (absolute, relative) = format_systemd_timestamp(timestamp.as_deref()?, is_remote)?;
      let relative = relative.map(|r| format!(" ({r})")).unwrap_or_default();
      Some((label, Line::from(format!("{absolute}{relative}"))))
    })
    .collect()
}

/// Menu items for a timer in the row of the unit it starts. Names it only if the unit has several,
/// and gives only the first timer's items keys: the capitals of the same commands for the unit,
/// except for editing. That's `i` and `I`, as `E` already edits the unit's own full file.
fn timer_menu_items(timer: &UnitTimer, timer_count: usize, index: usize) -> Vec<MenuItem> {
  let unit = &timer.unit;
  let id = unit.id();
  let item = |command: &str, action: Action, key: char| {
    let name = if timer_count > 1 { format!("{command} {}", unit.name) } else { command.to_string() };
    MenuItem::new(&name, action, (index == 0).then_some(KeyCode::Char(key)))
  };

  let enablement = unit.enablement_state.as_deref();
  let masked_runtime = match enablement {
    Some("masked") => Some(false),
    Some("masked-runtime") => Some(true),
    _ => None,
  };
  let mut items = Vec::new();
  if unit.is_active() {
    items.push(item("Stop timer", Action::StopService(id.clone()), 'T'));
  } else if masked_runtime.is_none() {
    items.push(item("Start timer", Action::StartService(id.clone()), 'S'));
  }
  if unit.is_failed() {
    items.push(item("Reset failed timer", Action::ResetFailedUnit(id.clone()), 'F'));
  }
  match enablement {
    Some("enabled") => {
      items.push(item("Disable timer", Action::DisableService { unit: id.clone(), runtime: false }, 'D'));
    },
    Some("enabled-runtime") => {
      items.push(item("Disable timer", Action::DisableService { unit: id.clone(), runtime: true }, 'D'));
    },
    Some("disabled") => items.push(item("Enable timer", Action::EnableService(id.clone()), 'N')),
    _ => {},
  }
  if let Some(runtime) = masked_runtime {
    items.push(item("Unmask timer", Action::UnmaskUnit { unit: id.clone(), runtime }, 'U'));
  }
  if let Some(Ok(_)) = &unit.file_path {
    // Editing on a remote host isn't supported yet, but viewing is
    if crate::ssh::remote_host().is_none() {
      items.push(item("Edit timer (drop-in override)", Action::EditUnit { unit: id.clone(), full: false }, 'i'));
      items.push(item("Edit full timer file", Action::EditUnit { unit: id.clone(), full: true }, 'I'));
    }
    items.push(item("View timer file", Action::ViewUnit(id), 'V'));
  }
  items
}

/// Shorten text to fit a width, ending it with `…` if any is cut.
fn truncate_to_width(text: &str, width: u16) -> String {
  if width == 0 {
    return String::new();
  }
  if Line::from(text).width() <= width as usize {
    return text.to_string();
  }

  let mut truncated = String::new();
  let content_width = width.saturating_sub(1) as usize;
  for ch in text.chars() {
    truncated.push(ch);
    if Line::from(truncated.as_str()).width() > content_width {
      truncated.pop();
      break;
    }
  }
  truncated.push('…');
  truncated
}

/// Greedy word-wrap to a given column width. Returns one string per visual line. Words longer than
/// the width are placed on their own line and allowed to overflow (rare for prose). Width is
/// measured in chars, which matches display width for the plain English these descriptions use.
fn word_wrap(text: &str, width: usize) -> Vec<String> {
  let width = width.max(1);
  let mut lines: Vec<String> = Vec::new();
  let mut current = String::new();
  for word in text.split_whitespace() {
    if current.is_empty() {
      current.push_str(word);
    } else if current.chars().count() + 1 + word.chars().count() <= width {
      current.push(' ');
      current.push_str(word);
    } else {
      lines.push(std::mem::take(&mut current));
      current.push_str(word);
    }
  }
  if !current.is_empty() {
    lines.push(current);
  }
  lines
}

fn command_palette_line(
  command: &CommandItem,
  selected: bool,
  popup_width: u16,
  theme: Theme,
  show_category: bool,
) -> Line<'static> {
  let category = if show_category { format!(" {:<13}", format!("{}:", command.category)) } else { "  ".into() };
  let inner_width = usize::from(popup_width.saturating_sub(2));
  let shortcut_width = command.shortcut.chars().count();
  let name_width =
    inner_width.saturating_sub(category.chars().count()).saturating_sub(shortcut_width).saturating_sub(1);
  let name = command.name.chars().take(name_width).collect::<String>();
  let gap = inner_width
    .saturating_sub(category.chars().count())
    .saturating_sub(name.chars().count())
    .saturating_sub(shortcut_width)
    .max(1);

  let line = Line::from(vec![
    Span::styled(category, Style::default().fg(theme.muted)),
    Span::raw(name),
    Span::raw(" ".repeat(gap)),
    Span::styled(command.shortcut.to_string(), Style::default().fg(theme.kbd).add_modifier(Modifier::BOLD)),
  ]);
  if selected {
    line.style(Style::default().bg(Color::DarkGray).add_modifier(Modifier::BOLD))
  } else {
    line
  }
}

fn ansi_to_style(ansi: AnsiStyle) -> Style {
  let color = |color| match color {
    AnsiColor::Indexed(i) => Color::Indexed(i),
    AnsiColor::Rgb(r, g, b) => Color::Rgb(r, g, b),
  };
  let mut style = Style { fg: ansi.fg.map(color), bg: ansi.bg.map(color), ..Default::default() };
  for (enabled, modifier) in [
    (ansi.bold, Modifier::BOLD),
    (ansi.dim, Modifier::DIM),
    (ansi.italic, Modifier::ITALIC),
    (ansi.underline, Modifier::UNDERLINED),
    (ansi.reverse, Modifier::REVERSED),
    (ansi.strikethrough, Modifier::CROSSED_OUT),
  ] {
    if enabled {
      style = style.add_modifier(modifier);
    }
  }
  style
}

fn format_cpu_nsec(nsec: u64) -> String {
  if nsec < 1_000_000_000 {
    format!("{}ms", nsec / 1_000_000)
  } else {
    format_duration(nsec / 1_000_000_000)
  }
}

fn template_instance_example(template: &str) -> String {
  template.replacen("@.", "@INSTANCE.", 1)
}

fn template_logs_message(template: &str) -> String {
  format!(
    "{template} is a unit template, not a running service. Logs belong to concrete instances such as {}.",
    template_instance_example(template)
  )
}

#[cfg(test)]
mod tests {
  use super::*;
  use systemctl_ui_core::unit_details::UnitDetailsLookup;

  fn test_unit(name: &str) -> UnitWithStatus {
    UnitWithStatus {
      name: name.to_string(),
      scope: UnitScope::Global,
      description: String::new(),
      file_path: None,
      load_state: "loaded".to_string(),
      activation_state: "active".to_string(),
      sub_state: "running".to_string(),
      enablement_state: None,
    }
  }

  #[test]
  fn active_timer_actions_are_state_aware() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let mut timer = test_unit("backup.timer");
    timer.sub_state = "waiting".into();
    timer.enablement_state = Some("enabled".into());
    home.filtered_units = StatefulList::with_items(vec![MatchedUnit::new(timer)]);
    home.filtered_units.state.select(Some(0));
    home.runtime_info = Some(UnitRuntimeInfo { triggered_unit: Some("backup.service".into()), ..Default::default() });

    home.dispatch(Action::EnterMode(Mode::ActionMenu));

    let names = home.menu_items.items.iter().map(|item| item.name.as_str()).collect_vec();
    assert_eq!(names, ["Stop timer", "Disable timer", "Mask", "Start backup.service now", "Open logs in pager"]);
  }

  #[test]
  fn inactive_timer_can_be_armed_and_enabled() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let mut timer = test_unit("backup.timer");
    timer.activation_state = "inactive".into();
    timer.sub_state = "dead".into();
    timer.enablement_state = Some("disabled".into());
    home.filtered_units = StatefulList::with_items(vec![MatchedUnit::new(timer)]);
    home.filtered_units.state.select(Some(0));

    home.dispatch(Action::EnterMode(Mode::ActionMenu));

    let names = home.menu_items.items.iter().map(|item| item.name.as_str()).collect_vec();
    assert_eq!(names, ["Start timer", "Enable timer", "Mask", "Open logs in pager"]);
  }

  #[test]
  fn runtime_enabled_timer_uses_runtime_disable() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let mut timer = test_unit("backup.timer");
    timer.enablement_state = Some("enabled-runtime".into());
    let timer_id = timer.id();
    home.filtered_units = StatefulList::with_items(vec![MatchedUnit::new(timer)]);
    home.filtered_units.state.select(Some(0));

    home.dispatch(Action::EnterMode(Mode::ActionMenu));

    let disable = home.menu_items.items.iter().find(|item| item.name == "Disable timer").unwrap();
    assert!(matches!(
      &disable.action,
      Action::DisableService { unit, runtime: true } if unit == &timer_id
    ));
  }

  #[test]
  fn template_actions_offer_unit_file_operations_but_no_runtime_actions() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let mut template = test_unit("backup@.service");
    template.file_path = Some(Ok("/usr/lib/systemd/system/backup@.service".into()));
    template.enablement_state = Some("static".into());
    home.filtered_units = StatefulList::with_items(vec![MatchedUnit::new(template)]);
    home.filtered_units.state.select(Some(0));

    home.dispatch(Action::EnterMode(Mode::ActionMenu));

    let names = home.menu_items.items.iter().map(|item| item.name.as_str()).collect_vec();
    assert_eq!(
      names,
      ["Mask", "Copy unit file path", "Edit unit (drop-in override)", "Edit full unit file", "View unit file"]
    );
  }

  #[test]
  fn active_service_actions_reflect_reload_support() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let mut service = test_unit("example.service");
    service.enablement_state = Some("enabled".into());
    home.filtered_units = StatefulList::with_items(vec![MatchedUnit::new(service.clone())]);
    home.filtered_units.state.select(Some(0));

    home.runtime_info = Some(UnitRuntimeInfo { can_reload: Some(false), ..Default::default() });
    home.dispatch(Action::EnterMode(Mode::ActionMenu));
    let names = home.menu_items.items.iter().map(|item| item.name.as_str()).collect_vec();
    assert_eq!(names, ["Stop", "Restart", "Kill", "Disable", "Mask", "Open logs in pager"]);

    home.runtime_info = Some(UnitRuntimeInfo { can_reload: Some(true), ..Default::default() });
    home.dispatch(Action::EnterMode(Mode::ActionMenu));
    let names = home.menu_items.items.iter().map(|item| item.name.as_str()).collect_vec();
    assert_eq!(names, ["Stop", "Restart", "Reload", "Kill", "Disable", "Mask", "Open logs in pager"]);
    assert!(matches!(
      &home.menu_items.items[2].action,
      Action::ReloadUnit(unit) if unit == &service.id()
    ));
  }

  #[test]
  fn inactive_and_failed_service_actions_are_state_aware() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let mut service = test_unit("example.service");
    service.activation_state = "inactive".into();
    service.sub_state = "dead".into();
    service.enablement_state = Some("disabled".into());
    home.filtered_units = StatefulList::with_items(vec![MatchedUnit::new(service)]);
    home.filtered_units.state.select(Some(0));

    home.dispatch(Action::EnterMode(Mode::ActionMenu));
    let names = home.menu_items.items.iter().map(|item| item.name.as_str()).collect_vec();
    assert_eq!(names, ["Start", "Enable", "Mask", "Open logs in pager"]);

    home.filtered_units.items[0].unit.activation_state = "failed".into();
    home.filtered_units.items[0].unit.sub_state = "failed".into();
    home.dispatch(Action::EnterMode(Mode::ActionMenu));
    let names = home.menu_items.items.iter().map(|item| item.name.as_str()).collect_vec();
    assert_eq!(names, ["Start", "Reset failed", "Enable", "Mask", "Open logs in pager"]);
  }

  #[test]
  fn masked_units_are_visible_and_only_offer_unmask_as_a_unit_file_action() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let (journalctl_tx, _journalctl_rx) = std::sync::mpsc::channel();
    home.journalctl_tx = Some(journalctl_tx);
    let mut service = test_unit("masked-example.service");
    service.activation_state = "inactive".into();
    service.sub_state = "dead".into();
    service.enablement_state = Some("masked".into());
    let service_id = service.id();
    home.set_units(vec![service]);
    home.filtered_units.state.select(Some(0));

    assert_eq!(home.filtered_units.items.len(), 1);
    assert_eq!(home.filtered_units.items[0].unit.name, "masked-example.service");

    home.dispatch(Action::EnterMode(Mode::ActionMenu));
    let names = home.menu_items.items.iter().map(|item| item.name.as_str()).collect_vec();
    assert_eq!(names, ["Unmask", "Open logs in pager"]);
    assert!(matches!(
      &home.menu_items.items[0].action,
      Action::UnmaskUnit { unit, runtime: false } if unit == &service_id
    ));

    home.filtered_units.items[0].unit.enablement_state = Some("masked-runtime".into());
    home.dispatch(Action::EnterMode(Mode::ActionMenu));
    assert!(matches!(
      &home.menu_items.items[0].action,
      Action::UnmaskUnit { unit, runtime: true } if unit == &service_id
    ));
  }

  #[test]
  fn template_message_explains_instance_names() {
    assert_eq!(template_instance_example("backup@.service"), "backup@INSTANCE.service");
    assert_eq!(
      template_logs_message("backup@.service"),
      "backup@.service is a unit template, not a running service. Logs belong to concrete instances such as backup@INSTANCE.service."
    );
  }

  #[test]
  fn refreshing_unchanged_units_preserves_list_offset() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let units: Vec<_> = (0..10).map(|i| test_unit(&format!("unit-{i}.service"))).collect();

    for unit in &units {
      home.all_units.insert(unit.id(), unit.clone());
    }
    home.filtered_units.items = units.into_iter().map(MatchedUnit::new).collect();
    home.filtered_units.state.select(Some(6));
    *home.filtered_units.state.offset_mut() = 3;

    home.refresh_filtered_units();

    assert_eq!(home.filtered_units.state.offset(), 3);
  }

  #[test]
  fn refreshing_changed_units_resets_list_offset() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let units: Vec<_> = (0..10).map(|i| test_unit(&format!("unit-{i}.service"))).collect();

    for unit in &units {
      home.all_units.insert(unit.id(), unit.clone());
    }
    home.filtered_units.items = units.into_iter().map(MatchedUnit::new).collect();
    home.filtered_units.state.select(Some(6));
    *home.filtered_units.state.offset_mut() = 3;
    home.all_units.shift_remove(&test_unit("unit-0.service").id());

    home.refresh_filtered_units();

    assert_eq!(home.filtered_units.state.offset(), 0);
  }

  #[test]
  fn log_lines_are_colored_by_priority() {
    use ratatui::{backend::TestBackend, Terminal};

    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let unit = test_unit("cron.service");
    home.all_units.insert(unit.id(), unit.clone());
    home.filtered_units.items = vec![MatchedUnit::new(unit)];
    home.filtered_units.state.select(Some(0));
    home.logs = vec![
      LogEntry { priority: Some(3), ..LogEntry::plain("an error") },
      LogEntry { priority: Some(4), ..LogEntry::plain("a warning") },
      LogEntry { priority: Some(6), ..LogEntry::plain("plain info") },
    ];

    let backend = TestBackend::new(120, 40);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| home.render(f, f.area())).unwrap();

    let buffer = terminal.backend().buffer();
    let style_of = |needle: &str| {
      let area = *buffer.area();
      for y in 0..area.height {
        let row: String = (0..area.width).map(|x| buffer[(x, y)].symbol()).collect();
        if let Some(col) = row.find(needle) {
          return buffer[(col as u16, y)].style();
        }
      }
      panic!("{needle:?} not found in rendered buffer");
    };

    assert_eq!(style_of("an error").fg, Some(Color::Red));
    assert_eq!(style_of("a warning").fg, Some(Color::Yellow));
    assert_eq!(style_of("plain info").fg, Some(Color::Reset));
  }

  #[test]
  fn log_lines_render_ansi_styles_on_top_of_priority() {
    use ratatui::{backend::TestBackend, Terminal};

    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let unit = test_unit("cron.service");
    home.all_units.insert(unit.id(), unit.clone());
    home.filtered_units.items = vec![MatchedUnit::new(unit)];
    home.filtered_units.state.select(Some(0));
    let line = r#"{"MESSAGE":"before \u001b[92mgreen\u001b[0m after","PRIORITY":"3"}"#;
    home.logs = parse_json_log_line(line);

    let backend = TestBackend::new(120, 40);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal.draw(|f| home.render(f, f.area())).unwrap();

    let buffer = terminal.backend().buffer();
    let area = *buffer.area();
    let (row, col) = (0..area.height)
      .find_map(|y| {
        let row: String = (0..area.width).map(|x| buffer[(x, y)].symbol()).collect();
        row.find("before green after").map(|byte| (y, row[..byte].chars().count() as u16))
      })
      .expect("log line should render without escape sequences");

    assert_eq!(buffer[(col, row)].style().fg, Some(Color::Red));
    assert_eq!(buffer[(col + 7, row)].style().fg, Some(Color::Indexed(10)));
    // A reset goes back to the priority color, not the terminal default
    assert_eq!(buffer[(col + 13, row)].style().fg, Some(Color::Red));
  }

  #[test]
  fn log_order_controls_pager_order() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    home.logs = vec![LogEntry::plain("oldest"), LogEntry::plain("newest")];

    assert_eq!(home.logs_for_pager(), ["newest", "oldest"]);
    home.dispatch(Action::ToggleLogOrder);
    assert_eq!(home.logs_for_pager(), ["oldest", "newest"]);
  }

  #[test]
  fn scrolling_stops_oldest_first_log_following() {
    let mut home = Home::new(Scope::All, &[], LogOrder::OldestFirst);
    home.logs_scroll_offset = 20;
    home.logs_max_scroll_offset = 20;

    home.dispatch(Action::ScrollUp(5));
    assert_eq!(home.logs_scroll_offset, 15);
    assert!(!home.follow_logs);

    home.dispatch(Action::ScrollToBottom);
    assert_eq!(home.logs_scroll_offset, u16::MAX);
    assert!(home.follow_logs);
  }

  #[test]
  fn scrolling_to_bottom_resumes_oldest_first_log_following() {
    let mut home = Home::new(Scope::All, &[], LogOrder::OldestFirst);
    home.logs_scroll_offset = 15;
    home.logs_max_scroll_offset = 20;
    home.follow_logs = false;

    home.dispatch(Action::ScrollDown(5));

    assert_eq!(home.logs_scroll_offset, 20);
    assert!(home.follow_logs);
  }

  #[test]
  fn control_r_reverses_logs_while_search_has_focus() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    home.mode = Mode::Search;

    let actions = home.handle_key_events(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));

    assert!(matches!(actions.as_slice(), [Action::ToggleLogOrder, Action::Render]));
  }

  #[test]
  fn f2_filter_returns_focus_to_search() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    home.mode = Mode::Search;

    let actions = home.handle_key_events(KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE));
    let [open] = actions.as_slice() else {
      panic!("F2 should open the filter");
    };
    home.dispatch(open.clone());
    assert_eq!(home.mode, Mode::StatusFilter);

    let actions = home.handle_key_events(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    let [close] = actions.as_slice() else {
      panic!("Escape should close the filter");
    };
    assert!(matches!(close, Action::EnterMode(Mode::Search)));
  }

  #[test]
  fn f2_does_not_interrupt_processing() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    home.mode = Mode::Processing;

    assert!(home.handle_key_events(KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE)).is_empty());
  }

  #[test]
  fn command_palette_preserves_the_unit_search_and_return_mode() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    home.mode = Mode::Search;
    home.input = Input::default().with_value("ssh".into());

    let open_actions = home.handle_key_events(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
    let [open] = open_actions.as_slice() else {
      panic!("Ctrl+P should open the command palette");
    };
    home.dispatch(open.clone());

    assert_eq!(home.mode, Mode::CommandPalette);
    assert_eq!(home.command_palette_return_mode, Mode::Search);
    assert_eq!(home.input.value(), "ssh");
    assert_eq!(home.command_input.value(), "");
    assert_eq!(home.command_items.selected().map(|command| command.name.as_str()), Some("Search units"));

    let close_actions = home.handle_key_events(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    let [close] = close_actions.as_slice() else {
      panic!("Escape should close the command palette");
    };
    assert!(matches!(close, Action::EnterMode(Mode::Search)));
  }

  #[test]
  fn command_palette_fuzzy_search_finds_daemon_reload() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let unit = test_unit("cron.service");
    let unit_id = unit.id();
    home.filtered_units = StatefulList::with_items(vec![MatchedUnit::new(unit)]);
    home.filtered_units.state.select(Some(0));
    home.mode = Mode::ServiceList;
    home.dispatch(Action::EnterMode(Mode::CommandPalette));

    for character in "daemon".chars() {
      home.handle_key_events(KeyEvent::new(KeyCode::Char(character), KeyModifiers::NONE));
    }

    assert_eq!(home.command_input.value(), "daemon");
    assert_eq!(home.command_items.items.len(), 1);
    assert_eq!(home.command_items.items[0].name, "Reload system manager (daemon-reload)");

    let actions = home.handle_key_events(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(
      actions.as_slice(),
      [Action::EnterMode(Mode::ServiceList), Action::DaemonReload(selected)] if selected == &unit_id
    ));
  }

  #[test]
  fn all_commands_reuses_the_focused_unit_commands() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let mut unit = test_unit("cron.service");
    unit.enablement_state = Some("enabled".into());
    home.filtered_units = StatefulList::with_items(vec![MatchedUnit::new(unit)]);
    home.filtered_units.state.select(Some(0));
    home.runtime_info = Some(UnitRuntimeInfo { can_reload: Some(true), ..Default::default() });

    home.dispatch(Action::EnterMode(Mode::ActionMenu));
    let focused_commands =
      home.menu_items.items.iter().map(|item| (item.name.clone(), item.key_string())).collect_vec();

    home.dispatch(Action::EnterMode(Mode::ServiceList));
    home.dispatch(Action::EnterMode(Mode::CommandPalette));
    let all_commands = home
      .command_items
      .items
      .iter()
      .filter(|item| item.category == "Selected unit · cron.service")
      .map(|item| (item.name.clone(), item.shortcut.clone()))
      .collect_vec();

    assert_eq!(all_commands, focused_commands);
  }

  #[test]
  fn command_palette_handles_an_empty_result() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    home.mode = Mode::ServiceList;
    home.dispatch(Action::EnterMode(Mode::CommandPalette));
    home.command_input = Input::default().with_value("definitely-not-a-command".into());
    home.refresh_command_palette();

    assert!(home.command_items.items.is_empty());
    assert!(matches!(
      home.handle_key_events(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)).as_slice(),
      [Action::Render]
    ));
    assert!(home.handle_key_events(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)).is_empty());
  }

  #[test]
  fn command_palette_does_not_interrupt_processing() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    home.mode = Mode::Processing;

    assert!(home.handle_key_events(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL)).is_empty());
  }

  #[test]
  fn search_can_match_the_timer_suffix() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let (journalctl_tx, _journalctl_rx) = std::sync::mpsc::channel();
    home.journalctl_tx = Some(journalctl_tx);
    home.all_units.insert(test_unit("backup.service").id(), test_unit("backup.service"));
    home.all_units.insert(test_unit("backup.timer").id(), test_unit("backup.timer"));
    home.input = Input::default().with_value("backup.timer".to_string());

    home.refresh_filtered_units();

    assert_eq!(home.filtered_units.items.len(), 1);
    assert_eq!(home.filtered_units.items[0].unit.name, "backup.timer");
  }

  /// A system with units of three users: alice's (the current user), root's and ci's. Alice's
  /// `report` and root's `cleanup` have timers.
  fn owned_units(user: UserFilter, package_units: PackageUnits) -> Home {
    let mut home =
      Home::new(Scope::All, &[], LogOrder::NewestFirst).with_owner_filter("alice".into(), user, package_units);
    let (journalctl_tx, _journalctl_rx) = std::sync::mpsc::channel();
    home.journalctl_tx = Some(journalctl_tx);
    let mut details = HashMap::new();
    for (name, run_as, is_local, triggers) in [
      ("report.service", "alice", true, None),
      ("report-nightly.timer", "alice", true, Some("report.service")),
      ("web.service", "alice", true, None),
      ("ssh-agent.service", "alice", false, None),
      ("cleanup.service", "root", false, None),
      ("cleanup.timer", "root", false, Some("cleanup.service")),
      ("orphan.timer", "root", true, Some("gone.service")),
      ("runner.service", "ci", true, None),
    ] {
      let unit = test_unit(name);
      let schedules = if triggers.is_some() { vec!["OnCalendar=*-*-* 08:00:00".into()] } else { vec![] };
      details.insert(
        unit.id(),
        UnitDetails { run_as: run_as.into(), is_local, triggers: triggers.map(Into::into), schedules },
      );
      home.all_units.insert(unit.id(), unit);
    }
    home.dispatch(Action::SetUnitDetails {
      lookup: UnitDetailsLookup { known: details, ..Default::default() },
      report_error: true,
    });
    home
  }

  fn listed(home: &Home) -> Vec<String> {
    home
      .filtered_units
      .items
      .iter()
      .map(|row| match row.schedule_summary() {
        Some(schedule) => format!("{} ({schedule})", row.unit.name),
        None => row.unit.name.clone(),
      })
      .collect()
  }

  fn only(user: &str) -> UserFilter {
    UserFilter::Only(user.into())
  }

  #[test]
  fn owner_filters_combine() {
    use PackageUnits::{Hidden, Shown};
    for (user, package_units, expected, hidden) in [
      (only("alice"), Hidden, vec!["report.service (daily 08:00)", "web.service"], 5),
      (only("alice"), Shown, vec!["report.service (daily 08:00)", "web.service", "ssh-agent.service"], 4),
      (only("root"), Hidden, vec!["orphan.timer"], 7),
      (only("root"), Shown, vec!["cleanup.service (daily 08:00)", "orphan.timer"], 5),
      (
        UserFilter::All,
        Hidden,
        vec!["report.service (daily 08:00)", "web.service", "orphan.timer", "runner.service"],
        3,
      ),
    ] {
      let home = owned_units(user.clone(), package_units);
      assert_eq!(listed(&home), expected, "{user:?}, {package_units:?}");
      assert_eq!(home.hidden_count, hidden, "{user:?}, {package_units:?}");
    }
  }

  #[test]
  fn nothing_is_listed_until_owners_are_known() {
    let mut home = owned_units(only("alice"), PackageUnits::Hidden);
    home.unit_details = None;
    home.refresh_filtered_units();
    assert!(home.filtered_units.items.is_empty());
    assert_eq!(home.units_title(36), "Units for alice (loading…)");
  }

  #[test]
  fn a_failed_lookup_keeps_what_was_known() {
    let mut home = owned_units(only("alice"), PackageUnits::Hidden);
    let before = listed(&home);
    let guess = UnitDetails { run_as: "root".into(), ..Default::default() };
    let failed = UnitDetailsLookup {
      assumed: home.all_units.keys().map(|id| (id.clone(), guess.clone())).collect(),
      error: Some("connection lost".into()),
      ..Default::default()
    };

    let background = Action::SetUnitDetails { lookup: failed.clone(), report_error: false };
    assert!(matches!(home.dispatch(background), Some(Action::Render)));
    assert_eq!(listed(&home), before);

    // Refreshing tells the user each time it fails
    for _ in 0..2 {
      let refresh = Action::SetUnitDetails { lookup: failed.clone(), report_error: true };
      assert!(matches!(home.dispatch(refresh), Some(Action::EnterError(_))));
      assert_eq!(listed(&home), before);
    }
  }

  #[test]
  fn ctrl_with_a_letter_never_acts_as_the_letter() {
    let ctrl = |letter| KeyEvent::new(KeyCode::Char(letter), KeyModifiers::CONTROL);
    let modes = [
      Mode::ServiceList,
      Mode::ActionMenu,
      Mode::SignalMenu,
      Mode::UserMenu,
      Mode::StatusFilter,
      Mode::UnitExplanation,
      Mode::Help,
      Mode::Error,
    ];
    for mode in modes {
      let mut home = owned_units(only("alice"), PackageUnits::Hidden);
      home.carry_out(Action::EnterMode(mode));
      let works = ('a'..='z').filter(|&letter| !home.handle_key_events(ctrl(letter)).is_empty());
      let shortcuts = if mode == Mode::ServiceList { "cdlpqru" } else { "cdlqru" };
      assert_eq!(works.collect::<String>(), shortcuts, "{mode:?}");
    }

    let mut home = owned_units(only("alice"), PackageUnits::Hidden);
    home.mode = Mode::Search;
    home.input = Input::new("report".into()).with_cursor(0);
    home.handle_key_events(ctrl('e'));
    assert_eq!((home.input.value(), home.input.cursor()), ("report", 6));
  }

  #[test]
  fn user_menu_opened_while_loading_fills_in() {
    for help_over_it in [false, true] {
      let mut home = owned_units(only("alice"), PackageUnits::Hidden);
      let known = home.unit_details.take().unwrap();
      home.dispatch(Action::EnterMode(Mode::UserMenu));
      let names = |home: &Home| home.menu_items.items.iter().map(|item| item.name.clone()).collect_vec();
      assert_eq!(names(&home), ["all users (0)", "alice (0)"]);

      if help_over_it {
        press(&mut home, KeyCode::Char('?'));
      }
      home.dispatch(Action::SetUnitDetails {
        lookup: UnitDetailsLookup { known, ..Default::default() },
        report_error: true,
      });
      if help_over_it {
        press(&mut home, KeyCode::Esc);
      }

      assert_eq!(home.mode, Mode::UserMenu);
      assert_eq!(names(&home), ["all users (4)", "alice (2)", "ci (1)", "root (1)"]);
      assert_eq!(home.menu_items.state.selected(), Some(1));
      assert_eq!(home.filter_return_mode, Mode::ServiceList);
    }
  }

  #[test]
  fn user_menu_offers_the_user_chosen_with_an_option() {
    // Someone with units, and someone without
    for (user, once_loaded) in [("ci", "ci (1)"), ("nobody", "nobody (0)")] {
      let mut home = owned_units(only(user), PackageUnits::Hidden);
      let known = home.unit_details.take().unwrap();
      let highlighted = |home: &Home| home.menu_items.selected().unwrap().name.clone();

      home.dispatch(Action::EnterMode(Mode::UserMenu));
      assert_eq!(highlighted(&home), format!("{user} (0)"));

      let lookup = UnitDetailsLookup { known, ..Default::default() };
      home.dispatch(Action::SetUnitDetails { lookup, report_error: true });
      assert_eq!(highlighted(&home), once_loaded);
    }
  }

  #[test]
  fn timers_that_join_the_selected_row_are_looked_up_once() {
    let mut home = owned_units(only("alice"), PackageUnits::Hidden);
    let (action_tx, mut action_rx) = tokio::sync::mpsc::unbounded_channel();
    home.action_tx = Some(action_tx);
    assert_eq!(home.selected_service().unwrap().name, "report.service");
    let mut looked_up = || {
      let actions = std::iter::from_fn(|| action_rx.try_recv().ok());
      let timers = actions.filter_map(|action| match action {
        Action::RefreshUnitRuntimeInfo(unit) => Some(unit.name),
        _ => None,
      });
      timers.collect_vec()
    };

    // The row already has a timer
    let weekly = test_unit("report-weekly.timer");
    let nightly = home.unit_details.as_ref().unwrap()[&test_unit("report-nightly.timer").id()].clone();
    let lookup = UnitDetailsLookup { known: [(weekly.id(), nightly)].into(), ..Default::default() };
    home.all_units.insert(weekly.id(), weekly);
    home.dispatch(Action::SetUnitDetails { lookup, report_error: false });
    assert_eq!(home.filtered_units.selected().unwrap().timers.len(), 2);
    assert_eq!(looked_up(), ["report-weekly.timer"]);

    home.refresh_filtered_units();
    assert_eq!(looked_up(), [""; 0]);
  }

  #[test]
  fn timers_keep_their_own_row_when_their_service_is_not_listed() {
    let mut home = owned_units(only("alice"), PackageUnits::Hidden);
    home.filtered_statuses.remove(&UnitStatus::Service);
    home.refresh_filtered_units();
    assert_eq!(listed(&home), ["report-nightly.timer"]);
  }

  #[test]
  fn schedules_say_when_the_timer_is_not_running() {
    let mut home = owned_units(only("alice"), PackageUnits::Hidden);
    let timer = test_unit("report-nightly.timer").id();
    for (state, expected) in [("inactive", "daily 08:00 (off)"), ("failed", "daily 08:00 (failed)")] {
      home.all_units.get_mut(&timer).unwrap().activation_state = state.into();
      home.refresh_filtered_units();
      assert_eq!(home.filtered_units.items[0].schedule_summary().unwrap(), expected);
    }
  }

  #[test]
  fn searching_for_a_timer_finds_the_row_it_is_in() {
    let mut home = owned_units(only("alice"), PackageUnits::Hidden);
    for query in ["nightly", "report-nightly.timer"] {
      home.input = Input::default().with_value(query.to_string());
      home.refresh_filtered_units();
      assert_eq!(listed(&home), ["report.service (daily 08:00)"], "{query}");
      assert!(home.filtered_units.items[0].match_indices.is_empty());
    }
  }

  #[test]
  fn service_menu_includes_its_timer() {
    let mut home = owned_units(only("alice"), PackageUnits::Hidden);
    let timer = test_unit("report-nightly.timer").id();
    home.all_units.get_mut(&timer).unwrap().enablement_state = Some("enabled".into());
    home.refresh_filtered_units();

    home.dispatch(Action::EnterMode(Mode::ActionMenu));

    let items = home.menu_items.items.iter().map(|item| format!("{} {}", item.key_string(), item.name)).collect_vec();
    assert_eq!(items, ["t Stop", "r Restart", "K Kill", "T Stop timer", "D Disable timer", "o Open logs in pager"]);
    let actions = home.handle_key_events(KeyEvent::new(KeyCode::Char('T'), KeyModifiers::SHIFT));
    assert!(matches!(&actions[..], [Action::StopService(unit)] if *unit == timer));
  }

  #[test]
  fn user_menu_lists_users_with_units_and_applies_the_choice() {
    let mut home = owned_units(only("alice"), PackageUnits::Hidden);
    home.mode = Mode::Search;

    home.dispatch(Action::EnterMode(Mode::UserMenu));

    let names = home.menu_items.items.iter().map(|item| item.name.as_str()).collect_vec();
    assert_eq!(names, ["all users (4)", "alice (2)", "ci (1)", "root (1)"]);
    assert_eq!(home.menu_items.state.selected(), Some(1));

    home.handle_key_events(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    let actions = home.handle_key_events(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    for action in actions {
      let next = home.dispatch(action);
      assert!(matches!(next, Some(Action::EnterMode(Mode::Search))));
    }
    assert_eq!(listed(&home), ["runner.service"]);
  }

  #[test]
  fn package_units_can_be_toggled() {
    let mut home = owned_units(only("alice"), PackageUnits::Hidden);
    for expected in [3, 2] {
      home.dispatch(Action::TogglePackageUnits);
      assert_eq!(home.filtered_units.items.len(), expected);
    }
  }

  /// Press a key as the event handler does. Returns the actions left for `App`.
  fn press(home: &mut Home, key: KeyCode) -> Vec<Action> {
    home.handle_event_now(Some(Event::Key(KeyEvent::new(key, KeyModifiers::NONE))))
  }

  #[test]
  fn searching_starts_with_a_slash_and_escape_clears_it() {
    let mut home = owned_units(UserFilter::All, PackageUnits::Hidden);
    assert_eq!(home.mode, Mode::ServiceList);

    for key in "/web".chars() {
      press(&mut home, KeyCode::Char(key));
    }
    assert_eq!((home.mode, home.input.value()), (Mode::Search, "web"));

    // Enter goes back to the list with the search still applied
    press(&mut home, KeyCode::Enter);
    assert_eq!((home.mode, listed(&home)), (Mode::ServiceList, vec!["web.service".to_string()]));

    press(&mut home, KeyCode::Esc);
    assert_eq!((home.mode, home.input.value(), home.filtered_units.items.len()), (Mode::ServiceList, "", 4));

    press(&mut home, KeyCode::Char('/'));
    press(&mut home, KeyCode::Char('w'));
    press(&mut home, KeyCode::Esc);
    assert_eq!((home.mode, home.input.value(), home.filtered_units.items.len()), (Mode::ServiceList, "", 4));
  }

  #[test]
  fn j_and_k_wrap_around_without_starting_a_search() {
    let mut home = owned_units(UserFilter::All, PackageUnits::Hidden);
    home.select(Some(0), true);
    press(&mut home, KeyCode::Char('k'));
    assert_eq!((home.mode, home.filtered_units.state.selected()), (Mode::ServiceList, Some(3)));
    press(&mut home, KeyCode::Char('j'));
    assert_eq!((home.mode, home.filtered_units.state.selected()), (Mode::ServiceList, Some(0)));
  }

  /// Keys can arrive faster than `App` handles the actions sent to it
  #[test]
  fn keys_typed_right_after_opening_something_go_to_it() {
    let mut home = owned_units(UserFilter::All, PackageUnits::Hidden);

    press(&mut home, KeyCode::Char('f'));
    press(&mut home, KeyCode::Char('p'));
    assert_eq!((home.mode, home.package_units), (Mode::StatusFilter, PackageUnits::Hidden));
    press(&mut home, KeyCode::Esc);

    press(&mut home, KeyCode::Char('u'));
    press(&mut home, KeyCode::Down);
    press(&mut home, KeyCode::Enter);
    assert_eq!((home.mode, &home.user_filter), (Mode::ServiceList, &only("alice")));

    home.handle_event_now(Some(Event::Key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL))));
    let actions = press(&mut home, KeyCode::Char('q'));
    assert!(matches!(actions[..], [Action::Render]));
    assert_eq!((home.mode, home.command_input.value()), (Mode::CommandPalette, "q"));
    press(&mut home, KeyCode::Esc);

    press(&mut home, KeyCode::Enter);
    assert_eq!(home.mode, Mode::ActionMenu);
    press(&mut home, KeyCode::Char('?'));
    assert!(press(&mut home, KeyCode::Char('r')).is_empty());
    assert_eq!(home.mode, Mode::Help);
  }

  #[tokio::test]
  async fn unit_actions_leave_the_menu_right_away() {
    let mut home = owned_units(UserFilter::All, PackageUnits::Hidden);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    home.action_tx = Some(tx);
    press(&mut home, KeyCode::Enter);
    assert_eq!(home.mode, Mode::ActionMenu);

    let unit = test_unit("web.service").id();
    home.service_action(unit, "Test".into(), CancellationToken::new(), async { Ok(()) }, false);

    assert_eq!(home.mode, Mode::Processing);
    assert!(press(&mut home, KeyCode::Char('r')).is_empty());
  }

  #[test]
  fn late_details_do_not_reopen_a_closed_menu() {
    let mut home = owned_units(UserFilter::All, PackageUnits::Hidden);
    press(&mut home, KeyCode::Enter);
    let unit = home.filtered_units.selected().unwrap().unit.id();
    let info = Box::new(UnitRuntimeInfo { can_reload: Some(true), ..Default::default() });

    let left = home.carry_out(Action::SetUnitRuntimeInfo { unit, info });

    assert!(matches!(left[..], [Action::Render]), "nothing may be left that opens the menu: {left:?}");
    assert!(home.menu_items.items.iter().any(|item| item.name == "Reload"));
  }

  #[test]
  fn selection_follows_a_timer_into_its_units_row_and_back() {
    let mut home = owned_units(UserFilter::All, PackageUnits::Hidden);
    home.filtered_statuses.remove(&UnitStatus::Inactive);
    let service = test_unit("report.service").id();
    let set_state = |home: &mut Home, state: &str| {
      home.all_units.get_mut(&service).unwrap().activation_state = state.into();
      home.refresh_filtered_units();
    };
    let selected = |home: &Home| home.selected_service().unwrap().name;

    // Sorts first, so that falling back to the first row would show
    home.all_units.insert_before(0, test_unit("aaa.service").id(), test_unit("aaa.service"));
    home.unit_details.as_mut().unwrap().insert(
      test_unit("aaa.service").id(),
      UnitDetails { run_as: "alice".into(), is_local: true, ..Default::default() },
    );
    set_state(&mut home, "inactive");
    let timer = listed(&home).iter().position(|name| name == "report-nightly.timer");
    assert!(timer.is_some(), "the timer has its own row while its service isn't listed");
    home.select(timer, true);
    set_state(&mut home, "active");
    assert_eq!(selected(&home), "report.service");
    set_state(&mut home, "inactive");
    assert_eq!(selected(&home), "report-nightly.timer");
  }

  #[test]
  fn an_open_menu_closes_if_its_unit_is_no_longer_selected() {
    for (menu, over_it) in [(Mode::ActionMenu, None), (Mode::SignalMenu, None), (Mode::ActionMenu, Some('?'))] {
      let mut home = owned_units(UserFilter::All, PackageUnits::Hidden);
      home.carry_out(Action::EnterMode(menu));
      if let Some(key) = over_it {
        press(&mut home, KeyCode::Char(key));
      }

      // Nothing about the unit changed, so the menu stays
      home.refresh_filtered_units();
      assert!(home.mode == menu || home.previous_mode == Some(menu));

      let unit = home.selected_service().unwrap();
      home.all_units.shift_remove(&unit);
      home.refresh_filtered_units();
      if over_it.is_some() {
        press(&mut home, KeyCode::Esc);
      }
      assert_eq!(home.mode, Mode::ServiceList);
    }
  }

  #[test]
  fn the_palette_drops_unit_commands_if_another_unit_gets_selected() {
    let mut home = owned_units(UserFilter::All, PackageUnits::Hidden);
    let unit = home.selected_service().unwrap();
    home.carry_out(Action::EnterMode(Mode::CommandPalette));
    let categories =
      |home: &Home| home.command_items.items.iter().map(|item| item.category.clone()).unique().collect_vec();
    let unit_category = format!("Selected unit · {}", unit.name);
    assert_eq!(categories(&home), [&unit_category, "Units", "Logs", "Systemd", "Application"]);
    // As drawn before the unit goes away
    let last = home.command_items.items.len() - 1;
    home.command_popup_rect = Rect::new(0, 0, 40, 20);
    home.command_item_rects = vec![(Rect::new(1, 1, 30, 1), last)];

    home.all_units.shift_remove(&unit);
    home.refresh_filtered_units();

    assert_eq!(home.mode, Mode::CommandPalette);
    assert_eq!(categories(&home), ["Units", "Logs", "Application"]);
    let click =
      MouseEvent { kind: MouseEventKind::Down(MouseButton::Left), column: 2, row: 1, modifiers: KeyModifiers::NONE };
    assert!(home.handle_event_now(Some(Event::Mouse(click))).is_empty());
    for key in "stop".chars() {
      press(&mut home, KeyCode::Char(key));
      assert!(categories(&home).iter().all(|category| !category.starts_with("Selected unit") && category != "Systemd"));
    }
  }

  #[test]
  fn a_changed_enablement_state_rebuilds_the_menu_only_for_the_same_unit() {
    for (shows_disabled, expected) in [(true, Mode::ActionMenu), (false, Mode::ServiceList)] {
      let mut home = owned_units(UserFilter::All, PackageUnits::Hidden);
      if !shows_disabled {
        home.filtered_statuses.remove(&UnitStatus::Disabled);
      }
      home.carry_out(Action::EnterMode(Mode::ActionMenu));
      let unit = home.selected_service().unwrap();
      let file = UnitFile {
        name: unit.name.clone(),
        scope: unit.scope,
        enablement_state: "disabled".into(),
        path: format!("/etc/systemd/system/{}", unit.name),
      };

      home.carry_out(Action::SetUnitFiles(vec![file]));

      assert_eq!(home.mode, expected);
      assert_eq!(home.selected_service() == Some(unit), shows_disabled);
    }
  }

  #[test]
  fn an_open_menu_follows_changes_to_its_units_timers() {
    let mut home = owned_units(UserFilter::All, PackageUnits::Hidden);
    let details = home.unit_details.take().unwrap();
    home.package_units = PackageUnits::Shown;
    home.refresh_filtered_units();
    let report = home.filtered_units.items.iter().position(|row| row.unit.name == "report.service");
    home.select(report, true);
    home.carry_out(Action::EnterMode(Mode::ActionMenu));
    home.menu_items.state.select(home.menu_items.items.iter().position(|item| item.name == "Kill"));
    let timer_commands = |home: &Home| {
      let names = home.menu_items.items.iter().map(|item| item.name.clone());
      names.filter(|name| name.contains("timer")).collect_vec()
    };
    assert_eq!(timer_commands(&home), [""; 0]);

    // The menu was opened before the details loaded
    let lookup = UnitDetailsLookup { known: details, ..Default::default() };
    home.carry_out(Action::SetUnitDetails { lookup, report_error: true });
    assert_eq!(timer_commands(&home), ["Stop timer"]);
    assert_eq!(home.menu_items.selected().unwrap().name, "Kill");

    for (state, command) in [("enabled", "Disable timer"), ("disabled", "Enable timer")] {
      home.carry_out(Action::SetUnitFiles(vec![UnitFile {
        name: "report-nightly.timer".into(),
        scope: UnitScope::Global,
        enablement_state: state.into(),
        path: "/etc/systemd/system/report-nightly.timer".into(),
      }]));
      assert!(timer_commands(&home).iter().any(|name| name == command), "{state}: {:?}", timer_commands(&home));
    }

    // While the help covers the menu, it changes once that closes
    home.menu_items.state.select(home.menu_items.items.iter().position(|item| item.name == "Kill"));
    press(&mut home, KeyCode::Char('?'));
    home.all_units.shift_remove(&test_unit("report-nightly.timer").id());
    home.refresh_filtered_units();
    press(&mut home, KeyCode::Esc);
    assert_eq!(home.mode, Mode::ActionMenu);
    assert_eq!(timer_commands(&home), [""; 0]);
    assert_eq!(home.menu_items.selected().unwrap().name, "Kill");
  }

  #[test]
  fn the_open_palette_gains_commands_once_the_units_info_loads() {
    let mut home = owned_units(only("alice"), PackageUnits::Hidden);
    let unit = home.selected_service().unwrap();
    home.carry_out(Action::EnterMode(Mode::CommandPalette));
    let offers_reload = |home: &Home| home.command_items.items.iter().any(|item| item.name == "Reload");
    press(&mut home, KeyCode::Down);
    let highlighted = |home: &Home| home.command_items.selected().unwrap().name.clone();
    let before = highlighted(&home);
    assert!(!offers_reload(&home));

    let info = Box::new(UnitRuntimeInfo { can_reload: Some(true), ..Default::default() });
    home.carry_out(Action::SetUnitRuntimeInfo { unit, info });

    assert_eq!(home.mode, Mode::CommandPalette);
    assert!(offers_reload(&home));
    assert_eq!(highlighted(&home), before);
  }

  #[test]
  fn keys_are_ignored_while_an_editor_or_pager_opens() {
    let mut home = owned_units(only("alice"), PackageUnits::Hidden);
    let unit = home.selected_service().unwrap();
    home.all_units.get_mut(&unit).unwrap().file_path = Some(Ok("/etc/systemd/system/report.service".into()));
    home.refresh_filtered_units();
    let key = |home: &mut Home, key| {
      home.handle_event_now(Some(Event::Key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::NONE))))
    };

    // It closes, or fails to open
    let endings: [fn(&mut Home) -> Vec<Action>; 2] =
      [Home::return_from_program, |home| home.carry_out(Action::EnterError("no pager".into()))];
    for (end, mode) in endings.into_iter().zip([Mode::ServiceList, Mode::Error]) {
      home.mode = Mode::ServiceList;
      assert!(matches!(key(&mut home, 'v')[..], [Action::ViewUnit(_)]));
      for ignored in ['q', 'e', 'f'] {
        assert!(key(&mut home, ignored).is_empty(), "{ignored}");
      }
      assert_eq!(home.mode, Mode::ServiceList);
      // The rest goes on
      assert!(matches!(home.handle_event_now(Some(Event::Resize(80, 24)))[..], [Action::Resize(80, 24)]));

      end(&mut home);
      assert_eq!(home.mode, mode);
      key(&mut home, '?');
      assert_eq!(home.mode, Mode::Help);
    }
  }

  /// Enter could be pressed just as the command goes away
  #[test]
  fn an_update_never_highlights_another_command() {
    for screen in [Mode::ActionMenu, Mode::CommandPalette] {
      let mut home = owned_units(UserFilter::All, PackageUnits::Hidden);
      let unit = home.selected_service().unwrap();
      let set_enablement = |home: &mut Home, state: &str| {
        home.carry_out(Action::SetUnitFiles(vec![UnitFile {
          name: unit.name.clone(),
          scope: unit.scope,
          enablement_state: state.into(),
          path: format!("/etc/systemd/system/{}", unit.name),
        }]));
      };
      let enter = |home: &mut Home| home.handle_key_events(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
      set_enablement(&mut home, "enabled");
      home.carry_out(Action::EnterMode(screen));
      let menu_index = home.menu_items.items.iter().position(|item| item.name == "Disable");
      home.menu_items.state.select(menu_index);
      let palette_index = home.command_items.items.iter().position(|item| item.name == "Disable");
      home.command_items.state.select(palette_index);
      assert!(enter(&mut home).iter().any(|action| matches!(action, Action::DisableService { .. })), "{screen:?}");

      // Nor does the next update, with nothing highlighted
      for state in ["disabled", "enabled", "disabled"] {
        set_enablement(&mut home, state);
        assert_eq!(home.mode, screen);
        let actions = enter(&mut home);
        assert!(
          actions.iter().all(|action| matches!(action, Action::EnterMode(_))),
          "{screen:?}, {state}: {actions:?}"
        );
      }

      // The first one is a key away
      press(&mut home, KeyCode::Down);
      let index =
        if screen == Mode::ActionMenu { home.menu_items.state.selected() } else { home.command_items.state.selected() };
      assert_eq!(index, Some(0), "{screen:?}");
    }
  }

  #[test]
  fn the_open_palette_follows_changes_to_its_units_timers() {
    let mut home = owned_units(UserFilter::All, PackageUnits::Hidden);
    let report = home.filtered_units.items.iter().position(|row| row.unit.name == "report.service");
    home.select(report, true);
    home.carry_out(Action::EnterMode(Mode::CommandPalette));
    let offers_timer = |home: &Home| home.command_items.items.iter().any(|item| item.name == "Stop timer");
    assert!(offers_timer(&home));

    home.all_units.shift_remove(&test_unit("report-nightly.timer").id());
    home.refresh_filtered_units();

    assert!(!offers_timer(&home));
  }

  #[test]
  fn a_long_user_name_does_not_cut_off_the_hidden_count() {
    let mut home = owned_units(only("systemd-journal-remote"), PackageUnits::Hidden);
    home.hidden_count = 387;
    // The panel's widths at 120 and 80 columns
    let titles = [36, 26].map(|width| home.units_title(width));
    assert_eq!(titles, ["systemd-journal-remote (387 hidden)", "systemd-jour… (387 hidden)"]);
    home.user_filter = only("alice");
    let titles = [36, 26].map(|width| home.units_title(width));
    assert_eq!(titles, ["Units for alice (387 hidden)", "alice (387 hidden)"]);
  }

  #[test]
  fn a_finished_task_closes_only_its_own_screen() {
    let mut home = owned_units(UserFilter::All, PackageUnits::Hidden);
    for (mode, expected) in [(Mode::Processing, Mode::ServiceList), (Mode::Search, Mode::Search)] {
      home.mode = mode;
      home.carry_out(Action::FinishTask);
      assert_eq!(home.mode, expected);
    }

    // Closing the help doesn't go back to waiting for the finished task
    home.mode = Mode::Processing;
    press(&mut home, KeyCode::Char('?'));
    home.carry_out(Action::FinishTask);
    assert_eq!(home.mode, Mode::Help);
    press(&mut home, KeyCode::Esc);
    assert_eq!(home.mode, Mode::ServiceList);
  }

  #[test]
  fn scrolling_up_stops_at_the_first_unit() {
    let mut home = owned_units(UserFilter::All, PackageUnits::Hidden);
    home.services_panel = Rect::new(0, 0, 40, 20);
    home.select(Some(1), true);
    for _ in 0..3 {
      home.handle_mouse_events(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 5,
        row: 5,
        modifiers: KeyModifiers::NONE,
      });
      assert_eq!((home.mode, home.filtered_units.state.selected()), (Mode::ServiceList, Some(0)));
    }
  }

  #[test]
  fn logs_open_once_loaded() {
    let mut home = owned_units(only("alice"), PackageUnits::Hidden);
    let key = KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE);
    assert!(matches!(&home.handle_key_events(key)[..], [Action::Render]));

    home.logs = vec![LogEntry::plain("started")];
    assert!(matches!(&home.handle_key_events(key)[..], [Action::OpenLogsInPager { logs }] if logs == &["started"]));
  }

  #[test]
  fn search_does_not_match_an_invisible_suffix() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    home.all_units.insert(test_unit("backup.service").id(), test_unit("backup.service"));
    home.all_units.insert(test_unit("backup.timer").id(), test_unit("backup.timer"));
    home.input = Input::default().with_value("timer".to_string());

    home.refresh_filtered_units();

    assert!(home.filtered_units.items.is_empty());
  }

  /// Unit names left in the list after applying a `--filter` to a fixed set of units
  fn names_with_filter(filter: &[UnitStatus]) -> Vec<String> {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst).with_status_filter(filter);
    let (journalctl_tx, _journalctl_rx) = std::sync::mpsc::channel();
    home.journalctl_tx = Some(journalctl_tx);
    for (name, activation_state, load_state) in [
      ("web.service", "active", "loaded"),
      ("broken.service", "failed", "loaded"),
      ("backup.timer", "active", "loaded"),
      ("stuck.timer", "failed", "loaded"),
      ("gone.service", "inactive", "not-found"),
      ("backup@.service", "inactive", "loaded"),
    ] {
      let mut unit = test_unit(name);
      unit.activation_state = activation_state.into();
      unit.load_state = load_state.into();
      home.all_units.insert(unit.id(), unit);
    }
    home.refresh_filtered_units();
    home.filtered_units.items.iter().map(|item| item.unit.name.clone()).sorted().collect()
  }

  #[test]
  fn empty_cli_filter_keeps_the_default_filter() {
    assert_eq!(names_with_filter(&[]), ["backup.timer", "broken.service", "stuck.timer", "web.service"]);
  }

  #[test]
  fn cli_filter_narrows_only_the_categories_it_mentions() {
    // Activation is narrowed to failed; type is untouched, so both services and timers show up
    assert_eq!(names_with_filter(&[UnitStatus::Failed]), ["broken.service", "stuck.timer"]);
  }

  #[test]
  fn cli_filter_combines_categories_with_and() {
    assert_eq!(names_with_filter(&[UnitStatus::Failed, UnitStatus::Timer]), ["stuck.timer"]);
  }

  #[test]
  fn cli_filter_combines_statuses_in_one_category_with_or() {
    assert_eq!(
      names_with_filter(&[UnitStatus::Active, UnitStatus::Failed, UnitStatus::Service]),
      ["broken.service", "web.service"]
    );
  }

  #[test]
  fn cli_filter_can_show_units_that_are_hidden_by_default() {
    assert_eq!(names_with_filter(&[UnitStatus::NotFound]), ["gone.service"]);
    assert_eq!(
      names_with_filter(&[UnitStatus::Template]),
      ["backup.timer", "backup@.service", "broken.service", "stuck.timer", "web.service"]
    );
  }

  #[test]
  fn status_labels_round_trip() {
    for status in UnitStatus::ALL {
      assert_eq!(UnitStatus::from_label(status.label()), Some(status));
    }
  }

  #[test]
  fn templates_are_hidden_from_normal_browsing_but_instances_are_not() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let (journalctl_tx, _journalctl_rx) = std::sync::mpsc::channel();
    home.journalctl_tx = Some(journalctl_tx);
    for name in ["backup@.service", "backup.service", "getty@tty1.service"] {
      let unit = test_unit(name);
      home.all_units.insert(unit.id(), unit);
    }

    home.refresh_filtered_units();

    let names = home.filtered_units.items.iter().map(|item| item.unit.name.as_str()).collect_vec();
    assert_eq!(names, ["backup.service", "getty@tty1.service"]);
  }

  #[test]
  fn search_respects_the_template_filter() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let (journalctl_tx, _journalctl_rx) = std::sync::mpsc::channel();
    home.journalctl_tx = Some(journalctl_tx);
    let template = test_unit("backup@.service");
    home.all_units.insert(template.id(), template);
    home.input = Input::default().with_value("backup@".to_string());

    home.refresh_filtered_units();

    assert!(home.filtered_units.items.is_empty());
  }

  #[test]
  fn template_filter_adds_templates_to_normal_browsing() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let (journalctl_tx, _journalctl_rx) = std::sync::mpsc::channel();
    home.journalctl_tx = Some(journalctl_tx);
    for name in ["backup.service", "backup@.service"] {
      let unit = test_unit(name);
      home.all_units.insert(unit.id(), unit);
    }
    home.toggle_filtered_status(UnitStatus::Template);

    home.refresh_filtered_units();

    let names = home.filtered_units.items.iter().map(|item| item.unit.name.as_str()).collect_vec();
    assert_eq!(names, ["backup.service", "backup@.service"]);
  }

  #[test]
  fn late_timer_metadata_rebuilds_the_open_action_menu() {
    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let mut timer = test_unit("backup.timer");
    timer.enablement_state = Some("enabled".into());
    let timer_id = timer.id();
    home.filtered_units = StatefulList::with_items(vec![MatchedUnit::new(timer)]);
    home.filtered_units.state.select(Some(0));
    home.dispatch(Action::EnterMode(Mode::ActionMenu));
    assert!(!home.menu_items.items.iter().any(|item| item.name.contains("backup.service")));
    let disable_index = home.menu_items.items.iter().position(|item| item.name == "Disable timer").unwrap();
    home.menu_items.state.select(Some(disable_index));

    let follow_up = home.dispatch(Action::SetUnitRuntimeInfo {
      unit: timer_id,
      info: Box::new(UnitRuntimeInfo { triggered_unit: Some("backup.service".into()), ..Default::default() }),
    });
    home.dispatch(follow_up.expect("the unit commands should be rebuilt"));

    assert!(home.menu_items.items.iter().any(|item| item.name == "Start backup.service now"));
    assert_eq!(home.menu_items.selected().map(|item| item.name.as_str()), Some("Disable timer"));
  }

  #[test]
  fn timer_next_trigger_uses_an_absolute_timestamp() {
    use ratatui::{backend::TestBackend, Terminal};

    let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
    let timer = test_unit("backup.timer");
    home.filtered_units = StatefulList::with_items(vec![MatchedUnit::new(timer)]);
    home.filtered_units.state.select(Some(0));
    let next = chrono::Local::now() + chrono::Duration::hours(2);
    let expected_absolute = next.format("%Y-%m-%d %H:%M").to_string();
    home.runtime_info = Some(UnitRuntimeInfo {
      next_elapse: Some(next.format("%a %Y-%m-%d %H:%M:%S %Z").to_string()),
      ..Default::default()
    });

    let mut terminal = Terminal::new(TestBackend::new(120, 40)).unwrap();
    terminal.draw(|frame| home.render(frame, frame.area())).unwrap();
    let rendered = format!("{}", terminal.backend());

    assert!(rendered.contains("Next trigger"));
    assert!(rendered.contains(&expected_absolute));
  }

  mod snapshots {
    //! Snapshot tests of `Home`'s rendering, using `insta` + ratatui's `TestBackend`.
    //!
    //! These build a `Home` directly (no live systemd/D-Bus/async runtime) and feed it
    //! fake unit data, so everything here is deterministic. `spinner_tick` is pinned to 0
    //! and `toast` is left `None` to avoid time-dependence.

    use ratatui::{backend::TestBackend, Terminal};

    use super::*;

    fn unit(name: &str, activation_state: &str, sub_state: &str, load_state: &str) -> UnitWithStatus {
      UnitWithStatus {
        name: name.to_string(),
        scope: UnitScope::Global,
        description: format!("{name} description"),
        file_path: Some(Ok(format!("/etc/systemd/system/{name}"))),
        load_state: load_state.to_string(),
        activation_state: activation_state.to_string(),
        sub_state: sub_state.to_string(),
        enablement_state: Some("enabled".to_string()),
      }
    }

    /// A `Home` populated with a handful of units covering varied statuses, and no
    /// time-dependent fields set (so renders are deterministic across runs).
    fn fixture() -> Home {
      let mut home = Home::new(Scope::All, &[], LogOrder::NewestFirst);
      // `get_logs` (triggered by selection changes) sends unit ids down this channel to a
      // background thread that shells out to `journalctl`. Give it a receiver so the sends
      // succeed, but never drain it - we don't want to spawn a real journalctl process.
      let (journalctl_tx, _journalctl_rx) = std::sync::mpsc::channel();
      home.journalctl_tx = Some(journalctl_tx);

      let units = vec![
        unit("cron.service", "active", "running", "loaded"),
        unit("docker.service", "active", "running", "loaded"),
        unit("nginx.service", "inactive", "dead", "loaded"),
        unit("bad-config.service", "failed", "failed", "loaded"),
        unit("backup.timer", "active", "waiting", "loaded"),
        unit("ssh.service", "active", "running", "loaded"),
        unit("old-thing.service", "inactive", "dead", "not-found"),
      ];
      home.set_units(units);
      home.filtered_units.state.select(Some(0));

      // Deterministic: no spinner animation, no toast timing.
      home.spinner_tick = 0;
      home.toast = None;

      home
    }

    fn render(home: &mut Home, width: u16, height: u16) -> Terminal<TestBackend> {
      let backend = TestBackend::new(width, height);
      let mut terminal = Terminal::new(backend).unwrap();
      terminal.draw(|f| home.render(f, f.area())).unwrap();
      terminal
    }

    fn timer_fixture() -> Home {
      let mut home = fixture();
      let timer_index = home.filtered_units.items.iter().position(|item| item.unit.name == "backup.timer").unwrap();
      home.filtered_units.state.select(Some(timer_index));
      home.runtime_info = Some(UnitRuntimeInfo {
        triggered_unit: Some("backup.service".into()),
        timer_schedules: vec!["OnBootSec=10min".into(), "OnUnitActiveSec=2h".into()],
        persistent: Some(true),
        randomized_delay: Some("5min".into()),
        accuracy: Some("1min".into()),
        ..Default::default()
      });
      home
    }

    #[test]
    fn services_list_120x40() {
      let mut home = fixture();
      let terminal = render(&mut home, 120, 40);
      insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn services_list_tiny_40x15() {
      let mut home = fixture();
      let terminal = render(&mut home, 40, 15);
      insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn search_line_handles_narrow_terminals() {
      let mut home = fixture();
      let mut terminal = Terminal::new(TestBackend::new(120, 15)).unwrap();
      home.mode = Mode::Search;
      home.input = Input::default().with_value("a-long-unit-name".to_string());
      for height in [15, 2, 1, 0, 15] {
        for width in [120].into_iter().chain((0..=40).rev()).chain([120]) {
          terminal.backend_mut().resize(width, height);
          terminal.draw(|frame| home.render(frame, frame.area())).unwrap();
          let cursor = terminal.get_cursor_position().unwrap();
          if height > 0 && width == 120 {
            assert_eq!(cursor, Position::new(17, height - 1));
          }
          if height > 0 && width > 0 {
            assert!(cursor.x < width && cursor.y < height, "cursor {cursor} on {width}x{height}");
          }
        }
      }
    }

    #[test]
    fn search_kept_after_enter() {
      let mut home = fixture();
      home.input = Input::default().with_value("ssh".to_string());
      home.refresh_filtered_units();
      let terminal = render(&mut home, 120, 12);
      insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn timer_details_120x40() {
      let mut home = timer_fixture();
      let terminal = render(&mut home, 120, 40);
      insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn timer_details_80x24() {
      let mut home = timer_fixture();
      let terminal = render(&mut home, 80, 24);
      insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn unit_with_timer() {
      for (name, width, height) in [("unit_with_timer_120x20", 120, 20), ("unit_with_timer_60x20", 60, 20)] {
        let mut home = owned_units(only("alice"), PackageUnits::Shown);
        home.mode = Mode::ServiceList;
        let terminal = render(&mut home, width, height);
        insta::assert_snapshot!(name, terminal.backend());
      }
    }

    #[test]
    fn user_menu_open() {
      let mut home = owned_units(only("alice"), PackageUnits::Hidden);
      home.mode = Mode::ServiceList;
      home.dispatch(Action::EnterMode(Mode::UserMenu));
      let terminal = render(&mut home, 120, 20);
      insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn filter_popup_tiny_40x15() {
      let mut home = fixture();
      home.dispatch(Action::EnterMode(Mode::StatusFilter));
      let terminal = render(&mut home, 40, 15);
      insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn search_mode_with_query() {
      let mut home = fixture();
      home.mode = Mode::Search;
      home.input = Input::default().with_value("ssh".to_string());
      home.refresh_filtered_units();
      let terminal = render(&mut home, 120, 40);
      insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn action_menu_open() {
      let mut home = fixture();
      home.dispatch(Action::EnterMode(Mode::ActionMenu));
      let terminal = render(&mut home, 120, 40);
      insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn command_palette_open() {
      let mut home = fixture();
      home.mode = Mode::ServiceList;
      home.dispatch(Action::EnterMode(Mode::CommandPalette));
      let terminal = render(&mut home, 120, 40);
      insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn command_palette_tiny_40x15() {
      let mut home = fixture();
      home.mode = Mode::ServiceList;
      home.dispatch(Action::EnterMode(Mode::CommandPalette));
      let terminal = render(&mut home, 40, 15);
      insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn help_screen() {
      let mut home = fixture();
      home.mode = Mode::Help;
      let terminal = render(&mut home, 120, 40);
      insta::assert_snapshot!(terminal.backend());
    }

    #[test]
    fn error_state() {
      let mut home = fixture();
      home.error_message = "Failed to connect to systemd:\nUnit dbus not found".to_string();
      home.mode = Mode::Error;
      let terminal = render(&mut home, 120, 40);
      insta::assert_snapshot!(terminal.backend());
    }
  }
}
