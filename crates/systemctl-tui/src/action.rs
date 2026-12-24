use crate::{
  components::home::{Mode, UserFilter},
  journal::LogEntry,
  systemd::{ServiceList, UnitFile, UnitId, UnitRuntimeInfo},
  unit_details::UnitDetailsLookup,
};

#[derive(Debug, Clone)]
pub enum Action {
  Quit,
  Render,
  DebouncedRender,
  SpinnerTick,
  Resize(u16, u16),
  ToggleShowLogger,
  RefreshServices,
  RefreshUnitFiles,
  RefreshUnitRuntimeInfo(UnitId),
  RefreshStatusFilterMenu,
  // Look up every unit's user, origin and timer schedules
  RefreshUnitDetails,
  // The same for only the units that haven't been looked up yet
  LookUpNewUnits,
  // With `report_error`, tells the user if the lookup failed, rather than only logging it
  SetUnitDetails { lookup: UnitDetailsLookup, report_error: bool },
  SetUserFilter(UserFilter),
  TogglePackageUnits,
  SetServices(ServiceList),
  SetUnitFiles(Vec<UnitFile>),
  EnterMode(Mode),
  EnterError(String),
  ServicesRefreshFailed(String),
  CancelTask,
  // The task shown by `Mode::Processing` succeeded
  FinishTask,
  ToggleHelp,
  SetUnitFilePath { unit: UnitId, path: Result<String, String> },
  SetUnitRuntimeInfo { unit: UnitId, info: Box<UnitRuntimeInfo> },
  CopyUnitFilePath,
  SetLogs { unit: UnitId, logs: Vec<LogEntry> },
  AppendLogLines { unit: UnitId, lines: Vec<LogEntry> },
  StartService(UnitId),
  StopService(UnitId),
  RestartService(UnitId),
  ReloadUnit(UnitId),
  DaemonReload(UnitId),
  EnableService(UnitId),
  DisableService { unit: UnitId, runtime: bool },
  MaskUnit(UnitId),
  UnmaskUnit { unit: UnitId, runtime: bool },
  ResetFailedUnit(UnitId),
  KillService(UnitId, String),
  ScrollUp(u16),
  ScrollDown(u16),
  ScrollToTop,
  ScrollToBottom,
  ToggleLogOrder,
  // `systemctl edit` the unit: a drop-in override, or (with `full`) the whole unit file
  EditUnit { unit: UnitId, full: bool },
  // `systemctl cat` the unit (its file plus any drop-ins) in a pager
  ViewUnit(UnitId),
  OpenLogsInPager { logs: Vec<String> },
  Noop,
}

impl Action {
  /// Whether [`App`](crate::app::App) carries this out itself, as it needs the terminal. All others
  /// go to `Home::dispatch`. Keep this in step with the `match` in `App::run`.
  pub fn is_for_app(&self) -> bool {
    matches!(self, Action::Quit | Action::Render | Action::DebouncedRender | Action::Noop | Action::Resize(..))
      || self.opens_program()
  }

  /// Whether this opens an editor or pager, which takes the terminal over
  pub fn opens_program(&self) -> bool {
    matches!(self, Action::EditUnit { .. } | Action::ViewUnit(_) | Action::OpenLogsInPager { .. })
  }
}
