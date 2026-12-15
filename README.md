# win-dock

A macOS-style dock that replaces the Windows 11 taskbar, written in Rust.

![The dock at the bottom of the screen, with the Start button's menu of system tools open on the left and the volume mixer's per-app sliders open on the right](.github/readme/dock.png)

## What it does

- **Your apps.**
  The dock takes its pins from the Windows taskbar, and each time it starts, pins added or removed on the taskbar since follow.
  Drag an icon to move it, and drop a shortcut, a program, or an app from Start's list onto the dock to pin it there.
  A dot under an icon means the app is running, a bar means it's in front, and an orange dot means it wants your attention.
- **Window previews.**
  Hover an app to see live thumbnails of its windows.
  Rest on a thumbnail to peek at that window, click it to switch, or click its × or middle-click it to close it.
  Buttons apps put under their thumbnails, such as a music player's play and skip, show under the image and work.
- **The tray.**
  The notification area's icons sit in the dock, and the chevron opens the rest.
  Drag an icon between the two to choose where it lives, or along the others to put them in your own order; the order stays when apps restart.
  Badges apps put on their taskbar buttons, such as Discord's unread count, show on their dock icons, and so do their progress bars, such as a download's or a file copy's.
- **A volume mixer.**
  Click the volume icon for a slider per app playing sound, and one for everything.
  Click an app's icon in the mixer to mute it.
- **A calendar.**
  Click the clock for a month view right above it, in your locale's language and first day of the week.
  Scroll or use the arrows to change months, and click the month's name to come back to today.
  A Notifications tile above the month opens Windows' notification center, and the count of unread notifications shows next to the clock.
- **Start.**
  Click Start or tap the Windows key, and the dock becomes a search bar, with a box of apps above it: your Start pins, or, as you type, the apps that match.
  All apps, at the bottom of the box, lists every app instead, for clicking around.
  Enter opens the top match, and Ctrl+Enter opens it as administrator.
  Start learns from what you pick: open Chrome from "ch" once, and "ch" finds Chrome first after that.
  Right-click an app to pin it to Start or to the dock, and use the power button for lock, sleep, restart, and shut down.
  Right-clicking Start opens system tools, power options, and the dock's own options.
- **Quick Settings.**
  The network icon opens Windows' Quick Settings.
- **Staying out of the way.**
  Auto-hide slides the dock off the screen until the cursor reaches the bottom edge under it.
  Drag the dock's top edge to resize it, or lock its size from the right-click menu.
  The dock steps aside for fullscreen games and videos.
  To see it over one (for the time, say), tap the Windows key twice: Start opens and closes, and the dock stays up until you press a key or click in the game, or for 5 seconds with the cursor away from it.
  It shows in Task View (Win+Tab) too.

## How to install it

win-dock runs on Windows 11 (x64).

1. Download `win-dock-win-Setup.exe` from the [latest release](https://github.com/xiprox/win-dock/releases/latest).
2. Run it.
   It isn't signed, so the first time, Windows SmartScreen stops it: click "More info", then "Run anyway".
   It installs the dock for your account only, with no admin rights needed, and starts it: the taskbar disappears and the dock takes its place.
3. To bring the taskbar back, right-click Start or an empty spot on the dock and choose "Quit dock and restore the taskbar".
   The dock is in Start as win-dock, to start it again.

The dock starts with Windows, as soon as you sign in; turn that off with "Start with Windows" in its right-click menu.
It updates itself: it looks for a new release now and then and downloads it in the background, then applies it the next time it starts, or right away from "Restart to update" in its menu.
To remove it, uninstall win-dock from Settings > Apps > Installed apps; the taskbar comes back.

The release also has the plain `win-dock.exe`, which runs without installing (no updates, and it doesn't start with Windows unless you turn that on).
If the dock ever stops without restoring the taskbar, run `win-dock --restore` from a terminal.

## How it works

- **The taskbar** stays in Windows, hidden: the dock sets it to auto-hide and hides its window while the dock runs, and puts both back when it quits, even after a crash.
- **The tray** works because the dock creates a window of the taskbar's own class, `Shell_TrayWnd`, ahead of explorer's.
  Apps' notification icons and taskbar-button calls (badges, progress) reach the dock first, and the dock passes everything on to explorer, so nothing is lost.
  Apps that started before the dock keep sending badges to explorer's taskbar, so the dock loads a small hook into that explorer thread, which passes them on to the dock while it runs; the same hook catches notification icons sent to explorer while one of Windows' own flyouts is open.
  Apps that ask where the taskbar is, to place a window next to it, get the dock's band.
- **Drawing** uses Windows.UI.Composition, with Direct2D and DirectWrite for icons and text, and the desktop window manager for live thumbnails.
- **Files**: the dock is installed in `%LOCALAPPDATA%\win-dock\`, and keeps its log, pins, Start pins, tray icon order, what Start learned, settings, and the taskbar setting it restores there too.
  The only thing it sends off your machine is the update check, which asks GitHub for the latest release.
- **Installing and updates** go through [Velopack](https://velopack.io).

These flags are for a terminal:

| Flag | What it does |
| --- | --- |
| `--quit` | Asks the running dock to quit, which restores the taskbar |
| `--restore` | Brings the taskbar back after the dock was killed |
| `--keep-taskbar` | Runs the dock beside the taskbar instead of replacing it |
| `--no-tray` | Leaves the notification area to explorer |
| `--list` | Prints every top-level window and why it is or isn't in the dock |
| `--pins` | Prints the pins, after syncing them with the taskbar's |
| `--autostart on`, `off` | Turns "Start with Windows" on or off; without a word it says how it stands |
| `--poke <pop-up>` | Opens `menu`, `mixer`, `calendar`, `start`, `overflow`, `preview`, or `peek` in the running dock without taking focus, for screenshots |
| `--showcase <words>` | Leaves apps, tray icons, and mixer rows whose name or program path contains one of the comma-separated words out of the running dock, for screenshots; without words it brings them back |

## Known limits

- The dock lives on the primary monitor only.
- Quick Settings and the notification center are Windows' own, so they open where Windows puts them.
- Start finds apps only, not files, settings, or web results.
- Thumbnail buttons drawn from an image list rather than icons show as blank buttons.
- The calendar shows the month only, without your events.
- On Windows 11 before 24H2, starting `win-dock.exe` from Explorer also opens a console window.
- It's a prototype: expect rough edges.

## How to build it

With stable Rust installed, run this from the repository's root:

```powershell
cargo build --release
```

Running it replaces your taskbar, so quit it with `win-dock --quit` before rebuilding.
A debug build keeps its files in `state\` in the repository instead of `%LOCALAPPDATA%`.
`tools\showcase.ps1` retakes the image at the top of this page from the running dock, and its `-Hide` parameter lists the apps to leave out.

## License

[MIT](LICENSE)
