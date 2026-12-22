//! Facts about units that systemd's unit lists leave out: the user each unit runs as, whether its
//! file was written for this machine, and what each timer starts and when.

use std::collections::{HashMap, HashSet};

use anyhow::{bail, Context, Result};
use log::warn;

use crate::{
  ssh,
  systemd::{parse_timer_schedules, UnitId, UnitScope},
};

/// What [`get_unit_details`] finds out about one unit.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnitDetails {
  /// Name of the user the unit runs as. A timer runs nothing itself, so it takes the user of the
  /// unit it starts.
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
const LOCAL_UNIT_DIRS: [&str; 3] = ["/etc/systemd/system/", "/etc/systemd/user/", "/.config/systemd/user/"];

/// The user this program manages units as: the local user, or the one logged in to the `--host`.
///
/// # Errors
///
/// Fails if `id` can't be run or doesn't print a name.
pub fn current_user() -> Result<String> {
  let output = ssh::host_command("id", &["-un"]).output().context("could not run `id`")?;
  let user = String::from_utf8_lossy(&output.stdout).trim().to_string();
  if !output.status.success() || user.is_empty() {
    bail!("could not look up the current user: {}", String::from_utf8_lossy(&output.stderr).trim());
  }
  Ok(user)
}

/// Look up the details of many units at once. Every unit in `units` is in the result, with default
/// details if systemd knows nothing about it (as for templates, which it can't inspect).
///
/// `current_user` is who the user manager's units run as.
///
/// # Errors
///
/// Fails if `systemctl` can't be run, or prints nothing for the units it was asked about.
pub fn get_unit_details(units: &[UnitId], current_user: &str) -> Result<HashMap<UnitId, UnitDetails>> {
  let mut shown = Vec::new();
  // Ask both managers at the same time, as each can take around half a second
  std::thread::scope(|threads| {
    let lookups = [UnitScope::Global, UnitScope::User].map(|scope| {
      let names: Vec<&str> =
        units.iter().filter(|u| u.scope == scope && !u.is_template()).map(|u| u.name.as_str()).collect();
      threads.spawn(move || show_units(scope, &names).map(|units| (scope, units)))
    });
    for lookup in lookups {
      shown.push(lookup.join().expect("looking up units doesn't panic")?);
    }
    anyhow::Ok(())
  })?;

  let all_shown = || shown.iter().flat_map(|(_, units)| units);
  let user_names = resolve_numeric_users(all_shown().map(|unit| unit.user.as_str()));
  let local_files = local_files(all_shown().map(|unit| unit.fragment_path.as_str()));

  let mut details: HashMap<UnitId, UnitDetails> = units.iter().map(|id| (id.clone(), UnitDetails::default())).collect();
  for (scope, units) in &shown {
    let default_user = match scope {
      UnitScope::Global => "root",
      UnitScope::User => current_user,
    };
    let run_as = |unit: &ShownUnit| {
      let user = user_names.get(&unit.user).unwrap_or(&unit.user);
      if user.is_empty() { default_user } else { user }.to_string()
    };
    let user_by_name: HashMap<&str, String> =
      units.iter().flat_map(|unit| unit.names.iter().map(|name| (name.as_str(), run_as(unit)))).collect();

    for unit in units {
      let triggered_user = unit.triggers.as_deref().and_then(|name| user_by_name.get(name));
      let unit_details = UnitDetails {
        run_as: triggered_user.cloned().unwrap_or_else(|| run_as(unit)),
        is_local: local_files.contains(&unit.fragment_path),
        triggers: unit.triggers.clone(),
        schedules: unit.schedules.clone(),
      };
      // A unit can be listed under an alias, so record it under each of its names
      for name in &unit.names {
        details.insert(UnitId { name: name.clone(), scope: *scope }, unit_details.clone());
      }
    }
  }
  Ok(details)
}

/// One unit from `systemctl show`, before its user and file are looked up.
#[derive(Debug, Default, PartialEq, Eq)]
struct ShownUnit {
  names: Vec<String>,
  user: String,
  fragment_path: String,
  triggers: Option<String>,
  schedules: Vec<String>,
}

fn show_units(scope: UnitScope, names: &[&str]) -> Result<Vec<ShownUnit>> {
  if names.is_empty() {
    return Ok(vec![]);
  }
  let mut args = vec!["--quiet", "show", "-p", "Names,User,FragmentPath,Unit,TimersCalendar,TimersMonotonic"];
  if scope == UnitScope::User {
    args.insert(0, "--user");
  }
  args.push("--");
  args.extend(names);

  let output = ssh::host_command("systemctl", &args).output().context("could not run `systemctl show`")?;
  let units = parse_shown_units(&String::from_utf8_lossy(&output.stdout));
  let stderr = String::from_utf8_lossy(&output.stderr);
  if units.is_empty() {
    bail!("`systemctl show` returned no units: {}", stderr.trim());
  }
  // One bad name fails the command, but the other units are still printed
  if !output.status.success() {
    warn!("`systemctl show` skipped some units: {}", stderr.trim());
  }
  Ok(units)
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
          "Unit" if !value.is_empty() => unit.triggers = Some(value.to_string()),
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
  let uids: HashSet<&str> =
    users.filter(|user| !user.is_empty() && user.bytes().all(|byte| byte.is_ascii_digit())).collect();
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
  match ssh::host_command("readlink", &args).output() {
    Ok(output) => {
      let targets = String::from_utf8_lossy(&output.stdout);
      candidates
        .iter()
        .zip(targets.lines())
        .filter(|(_, target)| is_local_file(target))
        .map(|(path, _)| path.to_string())
        .collect()
    },
    Err(error) => {
      warn!("Could not check where unit files link to: {error}");
      candidates.into_iter().map(String::from).collect()
    },
  }
}

/// Whether a unit file in one of the [`LOCAL_UNIT_DIRS`], with its symlinks followed, is someone's
/// own. Links into `/usr` are a package's unit under another name, and `/dev/null` is a masked one.
/// Links elsewhere count, as people keep their unit files in dotfiles repositories.
fn is_local_file(target: &str) -> bool {
  !target.starts_with("/usr/") && !target.starts_with("/lib/") && target != "/dev/null"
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
          triggers: Some("backup.service".into()),
          schedules: vec!["OnCalendar=*-*-* 08:00:00".into(), "OnBootSec=15min".into()],
          ..Default::default()
        },
      ]
    );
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
  fn maps_user_ids_to_names() {
    let users = parse_passwd("alice:x:1000:1000::/home/alice:/bin/bash\nrpc:x:32:32::/:/usr/bin/nologin\n");
    assert_eq!(users, HashMap::from([("1000".into(), "alice".into()), ("32".into(), "rpc".into())]));
  }

  #[test]
  fn links_to_package_files_and_masks_are_not_local() {
    for (target, expected) in [
      ("/etc/systemd/system/backup.service", true),
      ("/home/alice/dotfiles/systemd/backup.service", true),
      ("/usr/lib/systemd/system/bluetooth.service", false),
      ("/lib/systemd/system/bluetooth.service", false),
      ("/dev/null", false),
    ] {
      assert_eq!(is_local_file(target), expected, "{target}");
    }
  }
}
