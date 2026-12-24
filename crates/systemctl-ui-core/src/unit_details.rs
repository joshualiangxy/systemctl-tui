//! Facts about units that systemd's unit lists leave out: the user each unit runs as, whether its
//! file was written for this machine, and what each timer starts and when.

use std::collections::{HashMap, HashSet};

use anyhow::{anyhow, bail, Context, Result};
use log::warn;

use crate::{
  ssh,
  systemd::{parse_timer_schedules, UnitId, UnitScope},
};

/// A unit to look up with [`get_unit_details`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnitToLookUp {
  pub id: UnitId,
  /// Its unit file as systemd lists it, if known. Older versions of systemd (at least up to 245)
  /// describe a unit linked from elsewhere only by the file the link leads to, so this is needed to
  /// see that the link is local. It's also all there is to go by for units that systemd can't be asked
  /// about, such as templates.
  pub file_path: Option<String>,
}

/// The result of [`get_unit_details`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitDetailsLookup {
  /// Details as systemd gave them.
  pub known: HashMap<UnitId, UnitDetails>,
  /// Details that are partly a guess. Of the units systemd said nothing about, all there is to go by
  /// is their scope and unit file: templates, units that run nothing, and those `error` prevented from
  /// being looked up. For timers and paths whose unit `error` left out, only the user is a guess.
  pub assumed: HashMap<UnitId, UnitDetails>,
  /// Why some units couldn't be looked up.
  pub error: Option<String>,
}

/// What [`get_unit_details`] finds out about one unit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitDetails {
  /// Name of the user the unit runs as. A timer or path unit runs nothing itself, so it takes the
  /// user of the unit it starts. A template gets its scope's default user, whatever its file says.
  pub run_as: String,
  /// Whether the unit's file was written for this machine, rather than installed by a package or
  /// generated.
  pub is_local: bool,
  /// For timers, the unit it starts.
  pub triggers: Option<String>,
  /// For timers, its schedules as unit file directives, e.g. `OnCalendar=*-*-* 08:00:00`.
  pub schedules: Vec<String>,
}

/// Where people put unit files they write themselves. Packages also put symlinks here (to enable a
/// unit, or for its aliases), so a path in one of these isn't enough: see [`is_local_file`].
const LOCAL_UNIT_DIRS: [&str; 5] = [
  "/etc/systemd/system/",
  "/etc/systemd/user/",
  "/.config/systemd/user/",
  "/usr/local/lib/systemd/system/",
  "/usr/local/lib/systemd/user/",
];

/// The user this program manages units as: the local user, or the one logged in to the `--host`. By
/// number if the name can't be found, as when a directory service such as LDAP is down.
///
/// # Errors
///
/// Fails if `id` can't be run, or prints neither.
pub fn current_user() -> Result<String> {
  let output = ssh::host_command("id", &["-un"]).output().context("could not run `id`")?;
  let user = String::from_utf8_lossy(&output.stdout).trim().to_string();
  if !is_user(&user, output.status.success()) {
    bail!("could not look up the current user: {}", String::from_utf8_lossy(&output.stderr).trim());
  }
  Ok(user)
}

/// Whether what `id -un` printed is a user. Without a name to print, it prints the number and fails.
fn is_user(printed: &str, succeeded: bool) -> bool {
  !printed.is_empty() && (succeeded || is_user_id(printed))
}

fn is_user_id(user: &str) -> bool {
  !user.is_empty() && user.bytes().all(|byte| byte.is_ascii_digit())
}

/// How many units to ask systemd about in one command. Over SSH a command is a single argument to the
/// remote shell, which Linux limits to 128 KiB, and unit names can be 255 bytes long.
const UNITS_PER_COMMAND: usize = 200;

/// Look up the details of many units at once. The result has every unit in `units`, in `known` or
/// `assumed`, and no others.
///
/// `current_user` is who the user manager's units run as.
pub fn get_unit_details(units: &[UnitToLookUp], current_user: &str) -> UnitDetailsLookup {
  // Ask both managers at the same time, as asking takes most of the time
  let shown_by_scope = std::thread::scope(|threads| {
    [UnitScope::Global, UnitScope::User]
      .map(|scope| {
        let names: Vec<&str> =
          units.iter().filter(|u| u.id.scope == scope && can_be_shown(&u.id)).map(|u| u.id.name.as_str()).collect();
        (scope, threads.spawn(move || show_units_and_triggered(&names, |names| show_units(scope, names))))
      })
      .map(|(scope, lookup)| (scope, lookup.join().expect("looking up units doesn't panic")))
  });

  let all_shown = || shown_by_scope.iter().flat_map(|(_, (units, _))| units);
  let user_names = resolve_numeric_users(all_shown().map(|unit| unit.user.as_str()));
  let fragment_paths = all_shown().map(|unit| unit.fragment_path.as_str());
  let local_files = local_files(fragment_paths.chain(units.iter().filter_map(|unit| unit.file_path.as_deref())));
  let default_user = |scope| default_user(scope, current_user);

  let mut lookup = UnitDetailsLookup::default();
  for (scope, (shown, error)) in &shown_by_scope {
    let (known, assumed) = details_of_shown(*scope, shown, default_user(*scope), &user_names, &local_files);
    lookup.known.extend(known);
    lookup.assumed.extend(assumed);
    lookup.error = lookup.error.or_else(|| error.as_ref().map(|error| format!("{error:#}")));
  }
  add_unit_files(&mut lookup, units, current_user, &local_files);
  lookup
}

fn default_user(scope: UnitScope, current_user: &str) -> &str {
  match scope {
    UnitScope::Global => "root",
    UnitScope::User => current_user,
  }
}

/// Mark units whose own file is local, and assume details for those systemd said nothing about. Drops
/// the units that aren't in `units`: they were only looked up for the user of the timers that start
/// them, and without their own file, a local one could pass for a package's.
fn add_unit_files(
  lookup: &mut UnitDetailsLookup,
  units: &[UnitToLookUp],
  current_user: &str,
  local_files: &HashSet<String>,
) {
  let wanted: HashSet<&UnitId> = units.iter().map(|unit| &unit.id).collect();
  lookup.known.retain(|id, _| wanted.contains(id));
  lookup.assumed.retain(|id, _| wanted.contains(id));

  for unit in units {
    let is_local = unit.file_path.as_ref().is_some_and(|path| local_files.contains(path));
    if let Some(details) = lookup.known.get_mut(&unit.id).or_else(|| lookup.assumed.get_mut(&unit.id)) {
      details.is_local |= is_local;
    } else {
      let run_as = default_user(unit.id.scope, current_user).to_string();
      lookup.assumed.insert(unit.id.clone(), UnitDetails { run_as, is_local, ..Default::default() });
    }
  }
}

/// Whether to ask systemd about a unit. It can't inspect templates, and the types left out here run
/// nothing and start nothing on a schedule, so there's nothing to find out.
fn can_be_shown(unit: &UnitId) -> bool {
  !unit.is_template() && ![".device", ".scope", ".slice", ".target"].iter().any(|suffix| unit.name.ends_with(suffix))
}

/// Look up `names`, then any units they start that weren't among them, as those say who a timer's
/// work runs as. Gives up at the first error, and returns what it has so far.
fn show_units_and_triggered(
  names: &[&str],
  show: impl Fn(&[&str]) -> (Vec<ShownUnit>, Option<anyhow::Error>),
) -> (Vec<ShownUnit>, Option<anyhow::Error>) {
  let mut shown = Vec::new();
  for names in names.chunks(UNITS_PER_COMMAND) {
    let (units, error) = show(names);
    shown.extend(units);
    if error.is_some() {
      return (shown, error);
    }
  }
  let known: HashSet<&str> = shown.iter().flat_map(|unit| &unit.names).map(String::as_str).collect();
  let triggered: HashSet<String> =
    shown.iter().filter_map(|unit| unit.activates.clone()).filter(|name| !known.contains(name.as_str())).collect();
  let triggered: Vec<&str> = triggered.iter().map(String::as_str).collect();
  for names in triggered.chunks(UNITS_PER_COMMAND) {
    let (units, error) = show(names);
    shown.extend(units);
    if error.is_some() {
      return (shown, error);
    }
  }
  (shown, None)
}

/// Details of one scope's units, under each of their names, as a unit can be listed under an alias.
/// Those in the second map start a unit that isn't in `units`, so their user is a guess.
fn details_of_shown(
  scope: UnitScope,
  units: &[ShownUnit],
  default_user: &str,
  user_names: &HashMap<String, String>,
  local_files: &HashSet<String>,
) -> (HashMap<UnitId, UnitDetails>, HashMap<UnitId, UnitDetails>) {
  let run_as = |unit: &ShownUnit| {
    let user = user_names.get(&unit.user).unwrap_or(&unit.user);
    if user.is_empty() { default_user } else { user }.to_string()
  };
  let user_by_name: HashMap<&str, String> =
    units.iter().flat_map(|unit| unit.names.iter().map(|name| (name.as_str(), run_as(unit)))).collect();

  let (mut known, mut assumed) = (HashMap::new(), HashMap::new());
  for unit in units {
    let activated_user = unit.activates.as_deref().and_then(|name| user_by_name.get(name));
    let is_timer = unit.names.iter().any(|name| name.ends_with(".timer"));
    let details = if unit.activates.is_some() && activated_user.is_none() { &mut assumed } else { &mut known };
    let unit_details = UnitDetails {
      run_as: activated_user.cloned().unwrap_or_else(|| run_as(unit)),
      is_local: local_files.contains(&unit.fragment_path),
      triggers: unit.activates.clone().filter(|_| is_timer),
      schedules: unit.schedules.clone(),
    };
    for name in &unit.names {
      details.insert(UnitId { name: name.clone(), scope }, unit_details.clone());
    }
  }
  (known, assumed)
}

/// One unit from `systemctl show`, before its user and file are looked up.
#[derive(Debug, Default, PartialEq, Eq)]
struct ShownUnit {
  names: Vec<String>,
  user: String,
  fragment_path: String,
  /// The unit that a timer or path unit starts.
  activates: Option<String>,
  schedules: Vec<String>,
}

/// Look up units with one command, for up to [`UNITS_PER_COMMAND`] names. With an error, the units
/// are those systemctl printed before it: it stops at a name it can't use.
fn show_units(scope: UnitScope, names: &[&str]) -> (Vec<ShownUnit>, Option<anyhow::Error>) {
  let mut args = vec!["--quiet", "show", "-p", "Names,User,FragmentPath,Unit,TimersCalendar,TimersMonotonic"];
  if scope == UnitScope::User {
    args.insert(0, "--user");
  }
  args.push("--");
  args.extend(names);

  let output = match ssh::host_command("systemctl", &args).output() {
    Ok(output) => output,
    Err(error) => return (vec![], Some(anyhow::Error::new(error).context("could not run `systemctl show`"))),
  };
  let units = parse_shown_units(&String::from_utf8_lossy(&output.stdout));
  let error = (!output.status.success() || units.is_empty()).then(|| {
    let stderr = String::from_utf8_lossy(&output.stderr);
    anyhow!("`systemctl show` described {} of {} units: {}", units.len(), names.len(), stderr.trim())
  });
  (units, error)
}

/// Parse `systemctl show` output for several units, which it separates with blank lines.
fn parse_shown_units(output: &str) -> Vec<ShownUnit> {
  output
    .split("\n\n")
    .map(|block| {
      let mut unit = ShownUnit::default();
      for (key, value) in block.lines().filter_map(|line| line.split_once('=')) {
        match key {
          "Names" => unit.names = value.split_whitespace().map(unquote).collect(),
          "User" => unit.user = value.to_string(),
          "FragmentPath" => unit.fragment_path = value.to_string(),
          "Unit" if !value.is_empty() => unit.activates = Some(value.to_string()),
          "TimersCalendar" | "TimersMonotonic" => unit.schedules.extend(parse_timer_schedules(value)),
          _ => {},
        }
      }
      unit
    })
    .filter(|unit| !unit.names.is_empty())
    .collect()
}

/// Undo the quoting `systemctl show` applies to names with a backslash (`"app-a\\\\x2db.service"`).
fn unquote(name: &str) -> String {
  name.trim_matches('"').replace(r"\\", r"\")
}

/// Names for the users given as numbers (`User=1000`). Numbers without an account are left out.
fn resolve_numeric_users<'a>(users: impl Iterator<Item = &'a str>) -> HashMap<String, String> {
  let uids: HashSet<&str> = users.filter(|user| is_user_id(user)).collect();
  if uids.is_empty() {
    return HashMap::new();
  }
  let mut args = vec!["passwd"];
  args.extend(uids);
  match ssh::host_command("getent", &args).output() {
    Ok(output) => parse_passwd(&String::from_utf8_lossy(&output.stdout)),
    Err(error) => {
      warn!("Could not look up user names: {error}");
      HashMap::new()
    },
  }
}

/// Map user IDs to names from passwd lines (`name:password:uid:…`).
fn parse_passwd(output: &str) -> HashMap<String, String> {
  output
    .lines()
    .filter_map(|line| {
      let mut fields = line.split(':');
      let name = fields.next()?;
      let uid = fields.nth(1)?;
      Some((uid.to_string(), name.to_string()))
    })
    .collect()
}

/// Which of these unit files were written for this machine.
fn local_files<'a>(paths: impl Iterator<Item = &'a str>) -> HashSet<String> {
  let candidates: Vec<&str> = paths
    .filter(|path| LOCAL_UNIT_DIRS.iter().any(|dir| path.contains(dir)))
    .collect::<HashSet<_>>()
    .into_iter()
    .collect();
  if candidates.is_empty() {
    return HashSet::new();
  }
  // Runs on the remote host with `--host`, where the files are
  let mut args = vec!["-m", "--"];
  args.extend(&candidates);
  let targets = match ssh::host_command("readlink", &args).output() {
    Ok(output) if output.status.success() => String::from_utf8_lossy(&output.stdout).into_owned(),
    Ok(output) => {
      warn!("Could not check where unit files link to: {}", String::from_utf8_lossy(&output.stderr).trim());
      String::new()
    },
    Err(error) => {
      warn!("Could not check where unit files link to: {error}");
      String::new()
    },
  };
  pick_local_files(&candidates, &targets)
}

/// Which of `paths` are someone's own, given where each leads, one per line. Without a line for each,
/// takes them all, as it's better to show a package's unit than to hide one of the user's.
fn pick_local_files(paths: &[&str], targets: &str) -> HashSet<String> {
  let targets: Vec<&str> = targets.lines().collect();
  let are_known = targets.len() == paths.len();
  let is_local = |index: usize| !are_known || is_local_file(targets[index]);
  paths.iter().enumerate().filter(|(index, _)| is_local(*index)).map(|(_, path)| path.to_string()).collect()
}

/// Whether a unit file in one of the [`LOCAL_UNIT_DIRS`], with its symlinks followed, is someone's
/// own. Links into `/usr` are a package's unit under another name, except in `/usr/local`, which is
/// the administrator's. `/dev/null` is a masked unit. Links elsewhere count, as people keep their unit
/// files in dotfiles repositories.
fn is_local_file(target: &str) -> bool {
  let is_packaged = target.starts_with("/usr/") && !target.starts_with("/usr/local/");
  !is_packaged && !target.starts_with("/lib/") && target != "/dev/null"
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn parses_several_units() {
    let output = "\
Names=backup.service nightly.service
User=1000
FragmentPath=/etc/systemd/system/backup.service

Unit=backup.service
TimersCalendar={ OnCalendar=*-*-* 08:00:00 ; next_elapse=Wed 2026-12-23 08:00:00 +08 }
TimersMonotonic={ OnBootUSec=15min ; next_elapse=0 }
Names=backup.timer
FragmentPath=/etc/systemd/system/backup.timer
";
    assert_eq!(
      parse_shown_units(output),
      [
        ShownUnit {
          names: vec!["backup.service".into(), "nightly.service".into()],
          user: "1000".into(),
          fragment_path: "/etc/systemd/system/backup.service".into(),
          ..Default::default()
        },
        ShownUnit {
          names: vec!["backup.timer".into()],
          fragment_path: "/etc/systemd/system/backup.timer".into(),
          activates: Some("backup.service".into()),
          schedules: vec!["OnCalendar=*-*-* 08:00:00".into(), "OnBootSec=15min".into()],
          ..Default::default()
        },
      ]
    );
  }

  fn shown(name: &str, user: &str, activates: Option<&str>) -> ShownUnit {
    ShownUnit {
      names: vec![name.into()],
      user: user.into(),
      fragment_path: format!("/etc/systemd/system/{name}"),
      activates: activates.map(Into::into),
      ..Default::default()
    }
  }

  #[test]
  fn timers_and_paths_take_the_user_of_the_unit_they_start() {
    let units = [
      shown("report.service", "1000", None),
      shown("report.timer", "", Some("report.service")),
      shown("report.path", "", Some("report.service")),
      shown("cleanup.service", "", None),
    ];
    let user_names = HashMap::from([("1000".to_string(), "alice".to_string())]);
    let local_files = HashSet::from(["/etc/systemd/system/report.path".to_string()]);

    let (details, assumed) = details_of_shown(UnitScope::Global, &units, "root", &user_names, &local_files);

    assert!(assumed.is_empty());
    let summary = |name: &str| {
      let unit = &details[&UnitId { name: name.into(), scope: UnitScope::Global }];
      (unit.run_as.as_str(), unit.is_local, unit.triggers.as_deref())
    };
    assert_eq!(summary("report.service"), ("alice", false, None));
    assert_eq!(summary("report.timer"), ("alice", false, Some("report.service")));
    // Only timers have schedules to show
    assert_eq!(summary("report.path"), ("alice", true, None));
    assert_eq!(summary("cleanup.service"), ("root", false, None));
  }

  /// As when the connection drops before the service is looked up
  #[test]
  fn the_user_of_a_timer_is_a_guess_without_the_unit_it_starts() {
    let timer = shown("report.timer", "", Some("report.service"));
    let id = UnitId { name: "report.timer".into(), scope: UnitScope::Global };
    let local_files = HashSet::from([timer.fragment_path.clone()]);

    let (known, assumed) = details_of_shown(UnitScope::Global, &[timer], "root", &HashMap::new(), &local_files);

    assert!(known.is_empty());
    let triggers = Some("report.service".to_string());
    let expected = UnitDetails { run_as: "root".into(), is_local: true, triggers, ..Default::default() };
    assert_eq!(assumed, HashMap::from([(id.clone(), expected.clone())]));

    // Its unit file adds nothing, but mustn't take away what systemd did say
    let mut lookup = UnitDetailsLookup { assumed, ..Default::default() };
    add_unit_files(&mut lookup, &[UnitToLookUp { id: id.clone(), file_path: None }], "alice", &HashSet::new());
    assert_eq!(lookup.assumed, HashMap::from([(id, expected)]));
  }

  #[test]
  fn units_started_by_a_timer_are_looked_up_too() {
    let (units, error) = show_units_and_triggered(&["a.timer", "b.timer", "b.service"], |names| {
      let unit =
        |name: &&str| shown(name, "", name.strip_suffix(".timer").map(|name| format!("{name}.service")).as_deref());
      (names.iter().map(unit).collect(), None)
    });
    assert!(error.is_none());
    let names: Vec<&str> = units.iter().map(|unit| unit.names[0].as_str()).collect();
    assert_eq!(names, ["a.timer", "b.timer", "b.service", "a.service"]);
  }

  #[test]
  fn lookups_are_split_and_keep_what_came_before_an_error() {
    let names: Vec<String> = (0..450).map(|i| format!("{i}.service")).collect();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let (units, error) = show_units_and_triggered(&names, |names| {
      let before_failing = names.iter().take_while(|name| **name != "401.service");
      let units: Vec<ShownUnit> = before_failing.map(|name| shown(name, "", None)).collect();
      let error = (units.len() < names.len()).then(|| anyhow!("connection lost"));
      (units, error)
    });
    assert_eq!(units.len(), 401);
    assert_eq!(error.expect("the third command fails").to_string(), "connection lost");
  }

  #[test]
  fn files_count_as_local_unless_they_lead_to_a_package() {
    let paths = ["/etc/systemd/system/web.service", "/etc/systemd/system/dbus.service"];
    let links = "/etc/systemd/system/web.service\n/usr/lib/systemd/system/dbus-broker.service\n";
    assert_eq!(pick_local_files(&paths, links), HashSet::from([paths[0].to_string()]));
    // `readlink` failed
    assert_eq!(pick_local_files(&paths, "").len(), 2);
  }

  /// systemd 245 and older give the file in the dotfiles repository as the unit's
  #[test]
  fn a_unit_is_local_if_its_link_is() {
    let id = |name: &str| UnitId { name: name.into(), scope: UnitScope::Global };
    let link = "/etc/systemd/system/backup.service";
    let units = [
      UnitToLookUp { id: id("backup.service"), file_path: Some(link.into()) },
      UnitToLookUp { id: id("sshd.service"), file_path: Some("/usr/lib/systemd/system/sshd.service".into()) },
    ];
    let known = units.each_ref().map(|unit| (unit.id.clone(), UnitDetails::default()));
    let mut lookup = UnitDetailsLookup { known: known.into(), ..Default::default() };

    add_unit_files(&mut lookup, &units, "alice", &HashSet::from([link.to_string()]));

    assert_eq!(units.map(|unit| lookup.known[&unit.id].is_local), [true, false]);
    assert!(lookup.assumed.is_empty());
  }

  /// Otherwise a new timer's lookup would replace what's known about a service listed before
  #[test]
  fn only_the_units_asked_for_are_in_the_result() {
    let id = |name: &str| UnitId { name: name.into(), scope: UnitScope::Global };
    let shown = ["backup.timer", "backup.service"].map(|name| (id(name), UnitDetails::default()));
    let mut lookup = UnitDetailsLookup { known: shown.into(), ..Default::default() };

    let timer = UnitToLookUp { id: id("backup.timer"), file_path: None };
    add_unit_files(&mut lookup, &[timer], "alice", &HashSet::new());

    assert_eq!(lookup.known.into_keys().collect::<Vec<_>>(), [id("backup.timer")]);
    assert!(lookup.assumed.is_empty());
  }

  #[test]
  fn units_systemd_cannot_describe_get_default_details() {
    let unit = |name: &str, scope| UnitToLookUp { id: UnitId { name: name.into(), scope }, file_path: None };
    let units = [unit("backup@.service", UnitScope::Global), unit("notes@.service", UnitScope::User)];

    let lookup = get_unit_details(&units, "alice");

    assert!(lookup.known.is_empty());
    assert_eq!(lookup.error, None);
    let run_as = units.each_ref().map(|unit| lookup.assumed[&unit.id].run_as.as_str());
    assert_eq!(run_as, ["root", "alice"]);
  }

  #[test]
  fn unquotes_escaped_names() {
    let units = parse_shown_units("Names=\"app-a\\\\x2db.service\"\nUser=\n");
    assert_eq!(units[0].names, [r"app-a\x2db.service"]);
  }

  #[test]
  fn no_output_has_no_units() {
    assert_eq!(parse_shown_units(""), []);
  }

  #[test]
  fn the_current_user_can_be_a_number() {
    for (printed, succeeded, expected) in
      [("alice", true, true), ("12345", false, true), ("", false, false), ("", true, false), ("Welcome!", false, false)]
    {
      assert_eq!(is_user(printed, succeeded), expected, "{printed:?}, {succeeded}");
    }
  }

  #[test]
  fn maps_user_ids_to_names() {
    let users = parse_passwd("alice:x:1000:1000::/home/alice:/bin/bash\nrpc:x:32:32::/:/usr/bin/nologin\n");
    assert_eq!(users, HashMap::from([("1000".into(), "alice".into()), ("32".into(), "rpc".into())]));
  }

  #[test]
  fn links_to_package_files_and_masks_are_not_local() {
    for (target, expected) in [
      ("/etc/systemd/system/backup.service", true),
      ("/home/alice/dotfiles/systemd/backup.service", true),
      ("/usr/local/lib/backup/backup.service", true),
      ("/usr/local/lib/systemd/system/backup.service", true),
      ("/usr/lib/systemd/system/bluetooth.service", false),
      ("/lib/systemd/system/bluetooth.service", false),
      ("/dev/null", false),
    ] {
      assert_eq!(is_local_file(target), expected, "{target}");
    }
  }
}
