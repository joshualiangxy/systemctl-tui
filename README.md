# systemctl-tui

[![Crates.io](https://img.shields.io/crates/v/systemctl-tui.svg)](https://crates.io/crates/systemctl-tui)

A fast, simple TUI for interacting with [systemd](https://en.wikipedia.org/wiki/Systemd) units and their logs.
<img width="1800" height="1222" alt="image" src="https://github.com/user-attachments/assets/924d3cf2-cac6-474b-9127-756520fede6d" />

`systemctl-tui` can quickly browse service and timer status and logs, manage services and timers, and view/edit unit files. It aims to do a small number of things well.

## Install

Note: this project only works on Linux (WSL works _if_ you [have systemd enabled](https://devblogs.microsoft.com/commandline/systemd-support-is-now-available-in-wsl/)). Binaries are published for x64 and ARM64 in the [GitHub releases](https://github.com/rgwood/systemctl-tui/releases), and [distro packages](#distro-packages) are available.

### Binary Release

Automated install/update (don't forget to always verify what you're piping into bash):

```sh
curl https://raw.githubusercontent.com/rgwood/systemctl-tui/master/install.sh | bash
```
The script installs the downloaded binary to `$HOME/.local/bin` by default, but it can be changed by setting the `DIR` environment variable.

### Debian/Ubuntu

`.deb` packages (with no dependencies) are published in the [GitHub releases](https://github.com/rgwood/systemctl-tui/releases). Download the one for your architecture and install it with:

```sh
sudo apt install ./systemctl-tui_*.deb
```

### Rust

If you'd rather build from scratch you will need [Rust installed](https://rustup.rs/). Then either:

1. Run `cargo install systemctl-tui --locked`
2. Clone the repo and run `cargo build --release` to get a release binary at `target/release/systemctl-tui`

### Distro Packages

<details>
  <summary>Packaging status</summary>

[![Packaging status](https://repology.org/badge/vertical-allrepos/systemctl-tui.svg)](https://repology.org/project/systemctl-tui/versions)

</details>

#### Arch Linux

`systemctl-tui` can be installed from the [official repositories](https://archlinux.org/packages/extra/x86_64/systemctl-tui/):

```sh
pacman -S systemctl-tui
```

#### Nix

[A Nix package](https://search.nixos.org/packages?query=systemctl-tui) is available and can be installed as follows:

```sh
nix-shell -p systemctl-tui
```

#### Optional:

1. Alias `systemctl-tui` to `st` for quick access
2. Create a symlink so `systemctl-tui` can be used with sudo:

```sh
sudo ln -s ~/.cargo/bin/systemctl-tui /usr/bin/systemctl-tui
```

### Shell completions

`systemctl-tui completions <shell>` prints a completion script for bash, zsh, fish, nushell, elvish or PowerShell. For example:

```sh
# bash
systemctl-tui completions bash > ~/.local/share/bash-completion/completions/systemctl-tui

# zsh (make sure ~/.zfunc is in your fpath before compinit runs)
systemctl-tui completions zsh > ~/.zfunc/_systemctl-tui

# fish
systemctl-tui completions fish > ~/.config/fish/completions/systemctl-tui.fish

# nushell (then add `source ~/.config/nushell/completions/systemctl-tui.nu` to your config.nu)
mkdir ~/.config/nushell/completions
systemctl-tui completions nushell | save -f ~/.config/nushell/completions/systemctl-tui.nu
```

## About this fork

This is a fork of [rgwood/systemctl-tui](https://github.com/rgwood/systemctl-tui) that starts with the units you wrote yourself. It adds:

- [Filtering by user and origin](#whose-units-are-listed)
- [Services and their timers in one row](#timers)
- Vim-style search: the keys work on the unit list from the start, and `/` opens a search on the bottom line. `Enter` keeps the search and goes back to the list, `Esc` clears it

The packages and install commands above are the original's. To install the fork, run:

```sh
cargo install --locked --git https://github.com/joshualiangxy/systemctl-tui systemctl-tui
```

## Whose units are listed

At first the list has only units that run as you, and leaves out units that came with packages. Its title says how many are hidden.

- Press `u` to choose another user, or all of them. Besides you and the user you're showing, the menu has only users with units to show, so to find those that only packages' units run as, press `p` first.
  - System units run as root unless their unit file says otherwise. Unit templates (hidden unless you turn them on with `f`) always count as root's, or as yours for user units.
  - For other users, you only see system units that run as them. To see those they run with `systemctl --user`, run systemctl-tui as that user.
  - With `sudo` you are root, so the list starts with root's units. To start with your own system units, add `--user <your name>`.
- Press `p` to show or hide package units: those that aren't from a file someone put in `/etc/systemd`, `/usr/local/lib/systemd` or `~/.config/systemd`. That includes units that systemd generates.

To start with other choices, pass `--user` and `--packages`:

```sh
# Root's units, without those from packages
systemctl-tui --user root

# All system services and timers, and your own user ones
systemctl-tui --user all --packages
```

Searching, `--scope`, `--filter` and `--limit-units` only look at the units these leave in, so add `--user all --packages` to also find units of packages and other users.

## Timers

A service with a timer is one row, with the schedule beside its name: `daily 08:00`, `Mon 13:00`, `every 1d`. `(off)` means that the timer isn't running. The details pane has the full schedule and the next and last runs, and the service's menu (`enter`) also has commands to start, stop, enable, disable, edit and view the timer.

A timer has its own row, marked `[T]`, when the unit it starts isn't listed.

## Filtering by status

Press `f` to filter the unit list by type, activation, enablement and load state. To start with a filter already applied, pass `--filter`:

```sh
# Your own failed units
systemctl-tui --filter failed

# Failed services and timers of packages and other users too
systemctl-tui --user all --packages --filter failed

# The same, but only timers
systemctl-tui --user all --packages --filter failed,timers
```

Within each category, only the statuses you list are shown. Categories you don't mention keep their defaults. This pairs nicely with an alias, like `alias stf='systemctl-tui --user all --packages --filter failed'`.

## Remote hosts

`systemctl-tui --host user@hostname` and `systemctl-tui --remote` manage a remote machine over SSH, no remote install needed.

The remote host needs `systemd-stdio-bridge` (part of the core systemd package on all major distros; verified working on systemd 249 and 255, and the flags we use exist back to at least systemd 239) and `journalctl`. Viewing user-scope services requires a running user manager on the remote host (an active session, or lingering enabled via `loginctl enable-linger`). Editing unit files remotely is not supported yet.

## Credits

- Inspired by the truly wonderful [Lazygit](https://github.com/jesseduffield/lazygit)
- [`sysz`](https://github.com/joehillen/sysz) is so cool
- Used [`ratatui-template`](https://github.com/kdheepak/ratatui-template/) to get started
- systemd code partially taken from [`servicer`](https://github.com/servicer-labs/servicer)
