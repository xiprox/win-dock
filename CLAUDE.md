# rust-dock

A macOS-style dock that replaces the Windows 11 taskbar, in Rust (`windows` crate 0.61,
Windows.UI.Composition for drawing). Runtime files live in `state/` (log, pins, taskbar
setting); nothing is written elsewhere.

## Working on it

- The user uses this PC while we work: never send synthetic mouse or keyboard input.
  Check visuals with screenshots; `rust-dock --poke overflow|mixer|menu|preview` opens a
  pop-up without taking focus (it closes itself).
- The running dock locks `target\debug\rust-dock.exe`: `rust-dock --quit`, build, start it
  again. `rust-dock --restore` brings the taskbar back after a hard kill.
- Write commit messages to a file and `git commit -F` it: PowerShell mangles quotes in `-m`.

## Compacting

When the user says "let's compact", reply with one code block that says what the compaction should keep, and leave out `/compact` itself.
Claude can't start a compaction, so the user types `/compact` and pastes the block after it.
