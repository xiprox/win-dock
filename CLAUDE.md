# win-dock

A macOS-style dock that replaces the Windows 11 taskbar, in Rust (`windows` crate 0.61,
Windows.UI.Composition for drawing). A debug build keeps its runtime files (log, pins,
settings, the taskbar setting it restores) in `state/`; a release build keeps them in
`%LOCALAPPDATA%\win-dock\`.

## Working on it

- The user uses this PC while we work: never send synthetic mouse or keyboard input.
  Check visuals with screenshots; `win-dock --poke overflow|mixer|menu|calendar|start|preview|peek`
  opens a pop-up without taking focus (it closes itself). Typing into Start can be tested by
  posting WM_CHAR to its window (class `WinDockStart`), which touches nothing else.
- The dock loads `win_dock_hook.dll` (hook/lib.rs, embedded in the exe) into explorer's taskbar
  thread; explorer keeps a copy loaded until it next runs a hook, so each build writes its own
  file under `state\hook\`.
- The running dock locks `target\debug\win-dock.exe`: `win-dock --quit`, build, start it
  again. `win-dock --restore` brings the taskbar back after a hard kill.
- `tools\showcase.ps1` retakes `.github/readme/dock.png`, the README's image, from the running dock.
- Releases are packed with Velopack (`vpk` in `.github/workflows/release.yml`, the same version as
  the `velopack` crate): an installer and update packages. A debug build isn't installed, so it
  never checks for updates, and its "Start with Windows" entry is separate from the installed one.

## Committing

- Commits follow [Conventional Commits](https://www.conventionalcommits.org/), because
  release-please reads them to choose the next version and write `CHANGELOG.md`.
  A `feat:` or `fix:` title becomes a changelog line, so it says what changed for someone using
  the dock: `feat: peek at a window from its preview`. `docs:`, `ci:`, `build:`, `refactor:` and
  `chore:` cover the rest and make no release on their own.
- Write commit messages to a file and `git commit -F` it: PowerShell mangles quotes in `-m`.
- Commit locally, and push only when the user asks: they batch pushes, so each push doesn't
  update the release PR.
- Nothing personal in the tree, because the repository is public: no username, home folder path,
  machine name or email address in any file. Before committing, run this in PowerShell; no output
  means none was found:

  ```powershell
  git grep -inE --untracked "$env:USERNAME|$env:COMPUTERNAME|$(git config user.email)"
  ```

  It can't see inside images, so check screenshots by eye before adding them.

## Compacting

When the user says "let's compact", reply with one code block that says what the compaction should keep, and leave out `/compact` itself.
Claude can't start a compaction, so the user types `/compact` and pastes the block after it.
