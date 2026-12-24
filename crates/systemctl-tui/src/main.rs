use anyhow::Result;
use clap::{builder::PossibleValuesParser, builder::TypedValueParser, CommandFactory, Parser, Subcommand, ValueEnum};
use systemctl_tui::{
  app::App,
  components::home::{Home, LogOrder, PackageUnits, UnitStatus, UserFilter},
  remote_picker, ssh, systemd, unit_details,
  utils::{get_data_dir, initialize_logging, initialize_panic_handler, version},
};

// Define the command line arguments structure
#[derive(Parser, Debug)]
#[command(version = version(), about = "A simple TUI for systemd units")]
struct Args {
  #[command(subcommand)]
  command: Option<Commands>,
  /// The scope of the services to display. Defaults to "all" normally and "global" on WSL
  ///
  /// Only units that `--user` and `--packages` leave in are shown, so add `--user all --packages` to
  /// see all the services and timers in that scope.
  #[clap(short, long)]
  scope: Option<Scope>,
  /// Disable file logging (logs are enabled by default)
  #[arg(
    long,
      env = "SYSTEMCTL_TUI_NO_LOG",
      default_value_t = false,
      action = clap::ArgAction::SetTrue
    )]
  no_log: bool,
  /// Limit view to only these unit files
  ///
  /// Only units that `--user` and `--packages` leave in are shown, so add `--user all --packages` to
  /// also see those of packages and other users.
  #[clap(short, long, default_values_t = ["*.service".to_string(), "*.timer".to_string()], num_args=1..)]
  limit_units: Vec<String>,
  /// Manage a remote host over SSH (e.g. user@hostname). Requires systemd-stdio-bridge on the remote host.
  #[clap(long)]
  host: Option<String>,
  /// Choose a remote host from SSH config
  #[clap(short, long, conflicts_with = "host")]
  remote: bool,
  /// Start with the unit list filtered to these statuses, e.g. `--filter failed` or `--filter failed,timers`
  ///
  /// These are the same options as the filter popup (`f` in the TUI), and you can still change them
  /// there. Within each category (type, activation, enablement, load) only the listed statuses are
  /// shown; categories you don't mention keep their defaults. So `--filter failed` shows failed units
  /// of any type, and `--filter failed,timers` shows failed timers. `templates` and `not-found` units
  /// are hidden unless you list them.
  ///
  /// Only units that `--user` and `--packages` leave in are shown, so add `--user all --packages` to
  /// also see failed units of packages and other users.
  #[clap(
    short,
    long,
    value_delimiter = ',',
    value_parser = PossibleValuesParser::new(UnitStatus::ALL.map(|status| status.label()))
      .map(|label| UnitStatus::from_label(&label).expect("clap only accepts known labels")),
  )]
  filter: Vec<UnitStatus>,
  /// Only show units that run as this user, or `all`. Defaults to you (root with sudo; with
  /// `--host`, the user you log in as)
  ///
  /// You can still choose another user in the TUI (`u`). System units run as root unless their unit
  /// file says otherwise. For users other than you, only system units are shown: to see those they run
  /// with `systemctl --user`, run systemctl-tui as that user.
  #[clap(short, long, value_parser = parse_user_filter)]
  user: Option<UserFilter>,
  /// Also show units that came with packages, rather than only those written for this machine
  ///
  /// You can still show or hide them in the TUI (`p`). They include units that systemd generates.
  #[clap(short, long)]
  packages: bool,
  /// Order used to display service logs
  #[clap(long, value_enum, default_value_t = CliLogOrder::NewestFirst)]
  log_order: CliLogOrder,
}

#[derive(Subcommand, Debug)]
enum Commands {
  /// Show the path to the logs directory
  ShowLogsPath,
  /// Print a shell completion script, e.g. `systemctl-tui completions zsh > ~/.zfunc/_systemctl-tui`
  Completions {
    /// The shell to generate completions for
    shell: CompletionShell,
  },
}

/// `clap_complete::Shell` plus nushell, which lives in its own crate
#[derive(Debug, Clone, Copy, ValueEnum)]
enum CompletionShell {
  Bash,
  Elvish,
  Fish,
  Nushell,
  #[value(name = "powershell")]
  PowerShell,
  Zsh,
}

impl CompletionShell {
  fn generate(self, bin_name: &str, out: &mut dyn std::io::Write) {
    let mut cmd = Args::command();
    match self {
      CompletionShell::Bash => clap_complete::generate(clap_complete::Shell::Bash, &mut cmd, bin_name, out),
      CompletionShell::Elvish => clap_complete::generate(clap_complete::Shell::Elvish, &mut cmd, bin_name, out),
      CompletionShell::Fish => clap_complete::generate(clap_complete::Shell::Fish, &mut cmd, bin_name, out),
      CompletionShell::Nushell => clap_complete::generate(clap_complete_nushell::Nushell, &mut cmd, bin_name, out),
      CompletionShell::PowerShell => clap_complete::generate(clap_complete::Shell::PowerShell, &mut cmd, bin_name, out),
      CompletionShell::Zsh => clap_complete::generate(clap_complete::Shell::Zsh, &mut cmd, bin_name, out),
    }
  }
}

#[derive(Parser, Debug, ValueEnum, Clone)]
pub enum Scope {
  Global,
  User,
  All,
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliLogOrder {
  NewestFirst,
  OldestFirst,
}

impl From<CliLogOrder> for LogOrder {
  fn from(value: CliLogOrder) -> Self {
    match value {
      CliLogOrder::NewestFirst => LogOrder::NewestFirst,
      CliLogOrder::OldestFirst => LogOrder::OldestFirst,
    }
  }
}

fn parse_user_filter(user: &str) -> Result<UserFilter, String> {
  match user {
    "" => Err("give a user name, or `all`".into()),
    "all" => Ok(UserFilter::All),
    user => Ok(UserFilter::Only(user.into())),
  }
}

#[tokio::main]
async fn main() -> Result<()> {
  // Help users help me with bug reports by making sure they have stack traces
  if std::env::var("RUST_BACKTRACE").is_err() {
    std::env::set_var("RUST_BACKTRACE", "1");
  }

  let args = Args::parse();

  // Handle subcommands
  match args.command {
    Some(Commands::ShowLogsPath) => {
      let logs_path = get_data_dir()?;
      println!("{}", logs_path.display());
      return Ok(());
    },
    Some(Commands::Completions { shell }) => {
      shell.generate(env!("CARGO_BIN_NAME"), &mut std::io::stdout());
      return Ok(());
    },
    None => {
      // Default behavior - run the TUI
    },
  }

  let log_guard = initialize_logging(!args.no_log)?;
  initialize_panic_handler();

  // There's probably a nicer way to do this than defining the scope enum twice, but this is fine for now
  let scope = match args.scope {
    Some(Scope::Global) => systemd::Scope::Global,
    Some(Scope::User) => systemd::Scope::User,
    Some(Scope::All) => systemd::Scope::All,
    // So, WSL doesn't *really* support user services yet: https://github.com/microsoft/WSL/issues/8842
    // Revisit this if that changes
    None => {
      if is_wsl::is_wsl() {
        systemd::Scope::Global
      } else {
        systemd::Scope::All
      }
    },
  };

  // Connect before entering the TUI so SSH auth prompts (password, 2FA) work
  let host = if args.remote {
    match remote_picker::choose_remote_host()? {
      Some(host) => Some(host),
      // Cancelled with Esc/q/ctrl+c. Exit quietly, like fzf does
      None => std::process::exit(130),
    }
  } else {
    args.host
  };
  if let Some(host) = host {
    println!("Connecting to {host}...");
    if let Err(e) = ssh::init(host) {
      // ssh has already printed its own error to stderr
      eprintln!("{e}");
      std::process::exit(1);
    }
  }

  let home = Home::new(scope, &args.limit_units, args.log_order.into()).with_status_filter(&args.filter);
  let package_units = if args.packages { PackageUnits::Shown } else { PackageUnits::Hidden };
  let result = async {
    let current_user = unit_details::current_user()?;
    let user_filter = args.user.unwrap_or_else(|| UserFilter::Only(current_user.clone()));
    App::new(home.with_owner_filter(current_user, user_filter, package_units)).run().await
  }
  .await;
  ssh::teardown();
  result?;

  // Returning would wait for lookups that are still running, which can take seconds
  drop(log_guard); // writes out the log, which exiting doesn't
  std::process::exit(0)
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn default_unit_patterns_include_services_and_timers() {
    let args = Args::try_parse_from(["systemctl-tui"]).unwrap();
    assert_eq!(args.limit_units, ["*.service", "*.timer"]);
  }

  #[test]
  fn explicit_unit_patterns_replace_defaults() {
    let args = Args::try_parse_from(["systemctl-tui", "--limit-units", "*.timer"]).unwrap();
    assert_eq!(args.limit_units, ["*.timer"]);
  }

  #[test]
  fn generates_completions_for_every_shell() {
    for shell in CompletionShell::value_variants() {
      let mut script = Vec::new();
      shell.generate("systemctl-tui", &mut script);
      let script = String::from_utf8(script).unwrap();
      assert!(script.contains("--filter"), "{shell:?} completions should mention --filter");
    }
  }

  #[test]
  fn filter_defaults_to_empty() {
    let args = Args::try_parse_from(["systemctl-tui"]).unwrap();
    assert!(args.filter.is_empty());
  }

  #[test]
  fn filter_accepts_comma_separated_and_repeated_values() {
    let args = Args::try_parse_from(["systemctl-tui", "--filter", "failed,timers", "-f", "not-found"]).unwrap();
    assert_eq!(args.filter, [UnitStatus::Failed, UnitStatus::Timer, UnitStatus::NotFound]);
  }

  #[test]
  fn user_accepts_a_name_or_all() {
    let user = |args: &[&str]| Args::try_parse_from([&["systemctl-tui"], args].concat()).map(|args| args.user).ok();
    assert_eq!(user(&[]), Some(None));
    assert_eq!(user(&["--user", "alice"]), Some(Some(UserFilter::Only("alice".into()))));
    assert_eq!(user(&["-u", "all"]), Some(Some(UserFilter::All)));
    assert_eq!(user(&["--user", ""]), None);
  }

  #[test]
  fn filter_rejects_unknown_statuses() {
    assert!(Args::try_parse_from(["systemctl-tui", "--filter", "faild"]).is_err());
  }
}
