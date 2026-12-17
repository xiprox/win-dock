# Changelog

## [0.4.1](https://github.com/xiprox/win-dock/compare/v0.4.0...v0.4.1) (2026-12-17)


### Bug Fixes

* icons and text come back after a display or driver change ([3995cbc](https://github.com/xiprox/win-dock/commit/3995cbc0cddb146b6f480f50f540ccd664b9d6bf))

## [0.4.0](https://github.com/xiprox/win-dock/compare/v0.3.1...v0.4.0) (2026-12-15)


### Features

* reorder tray icons by dragging them, in the dock and the overflow ([25ad53e](https://github.com/xiprox/win-dock/commit/25ad53e6c8cc6d6ba8a3aaabfd2a01863885130e))
* tap the Windows key twice over a fullscreen game to see the dock ([0856e42](https://github.com/xiprox/win-dock/commit/0856e4267a6158525f40778ab22d4883345bd85b))
* the dock shows in Task View ([54fcb5a](https://github.com/xiprox/win-dock/commit/54fcb5a6df71a16c14544168787c897d5c4a94d2))
* the dock slides away when a peek over a fullscreen app ends ([c09378e](https://github.com/xiprox/win-dock/commit/c09378ee07541c8791bd906a182391ba435fb002))

## [0.3.1](https://github.com/xiprox/win-dock/compare/v0.3.0...v0.3.1) (2026-12-13)


### Bug Fixes

* start the dock the moment you sign in, not after every other startup app ([0521258](https://github.com/xiprox/win-dock/commit/0521258c8359416938547211cd1e89bf568fb798))

## [0.3.0](https://github.com/xiprox/win-dock/compare/v0.2.0...v0.3.0) (2026-12-12)


### Features

* a dot on Start while an update is waiting ([dabb329](https://github.com/xiprox/win-dock/commit/dabb329c4f09c592beffcfd528f0ce36c1bfc2d2))
* an installer, automatic updates, and starting with Windows ([bc350ea](https://github.com/xiprox/win-dock/commit/bc350ea642024856f47e080798cf1fabbc71d49b))


### Bug Fixes

* an icon an app removes leaves the open tray overflow at once ([ce5af4e](https://github.com/xiprox/win-dock/commit/ce5af4e88a99c30b3ef6639a5a2e1c6a3f051ca1))
* the dock no longer hides for explorer's own invisible windows ([1bf2a8e](https://github.com/xiprox/win-dock/commit/1bf2a8e1d2ab2a7727eb5c50ebfd7130d6b87f2a))

## [0.2.0](https://github.com/xiprox/win-dock/compare/v0.1.0...v0.2.0) (2026-12-12)


### Features

* a Notifications tile above the calendar ([6826ae6](https://github.com/xiprox/win-dock/commit/6826ae6ea4f1075d638d9de158037a0548609d71))
* a Start box that fits its content, with an empty state and All apps ([0e107cf](https://github.com/xiprox/win-dock/commit/0e107cf1152d2dadd13e2d93da1b1e2b81f95ddc))
* open previews on hover intent ([25e79b4](https://github.com/xiprox/win-dock/commit/25e79b43d8829c9211fbe9dc71ec484a0f356721))
* open the dock's own Start, with app search that learns ([bf38d14](https://github.com/xiprox/win-dock/commit/bf38d1452b364e76720d6ef5ace5486bbb669c15))
* open the preview about twice as fast ([075f4e4](https://github.com/xiprox/win-dock/commit/075f4e4c60fa4b90a4deb06dc3a15d1cd7bc559c))
* previews after a short hold, a hover pill that glides across the tray, quick clicks count ([57f187c](https://github.com/xiprox/win-dock/commit/57f187c912a29b833ce7cf1262e638f4dc5e358a))
* show apps' taskbar progress on their dock icons ([36e612e](https://github.com/xiprox/win-dock/commit/36e612e8415b628fba0d1759b6f8f0e36573817b))
* show apps' thumbnail buttons in window previews ([80e4070](https://github.com/xiprox/win-dock/commit/80e40707e39d8c0296a2b1c2b29fbae046c925e8))
* show the unread notification count next to the clock ([8671f51](https://github.com/xiprox/win-dock/commit/8671f51389e065ee4bd93ea524bd9e8d018da97b))
* smoother transitions: badges pop, pop-ups and highlights fade out ([e3e09c1](https://github.com/xiprox/win-dock/commit/e3e09c1880493705b65d8ad7c4ed872fdeaaced2))
* the clock opens the dock's own calendar ([5605fd8](https://github.com/xiprox/win-dock/commit/5605fd8a540835b9bd5a734d1bc25034e267d78c))
* the hover label grows into the window preview ([241ce9e](https://github.com/xiprox/win-dock/commit/241ce9e7353fafcb57695b33797d856fca898f48))


### Bug Fixes

* honor apps hiding or restoring their dock icon with DeleteTab and AddTab ([c95d158](https://github.com/xiprox/win-dock/commit/c95d158c17a0d56bc73c01712489b08812f3b53a))
* keep app badges across dock restarts ([927cae7](https://github.com/xiprox/win-dock/commit/927cae7867c9d74dd0a2a84a628f4856ae7bec60))
* keep Start open when the Windows key opens it ([8710e47](https://github.com/xiprox/win-dock/commit/8710e476b0b302b444f054b8f43051b01de1a262))
* rank an app by its initials before a later word's start ([4747297](https://github.com/xiprox/win-dock/commit/47472974256666d1d5fc7dbbc70279d0eb9d9921))
* show badges from apps that started before the dock ([ebd0dcf](https://github.com/xiprox/win-dock/commit/ebd0dcf90d0027fdeebe77b2cdef90eac55b4f40))
* smooth All apps scrolling, the right Enter pick, and closing Start beside it ([cd60654](https://github.com/xiprox/win-dock/commit/cd60654980e54fd0dc5e84d06bef45a4b917cb13))
* smoother, quicker Start that keeps fast typing and a hover that follows the mouse ([4fe677c](https://github.com/xiprox/win-dock/commit/4fe677c8f50908db6f8863e8109c58218ef2742f))
* tell apps where the dock is, and keep tray icons sent to explorer ([01815de](https://github.com/xiprox/win-dock/commit/01815de0835e0996c32f4b73eda8e7f453f2e3aa))

## 0.1.0 (2026-12-12)


### Features

* keep a release build's files in %LOCALAPPDATA%\win-dock ([9dbf529](https://github.com/xiprox/win-dock/commit/9dbf5299dc97701c6dc39732838bf6bcc977f64c))
* leave chosen apps out of screenshots with --showcase ([1d3119d](https://github.com/xiprox/win-dock/commit/1d3119d11ddc534f03145bb2824a6710fc75cff3))
* start without a console window from Explorer ([2fa91de](https://github.com/xiprox/win-dock/commit/2fa91ded0dbaa010538456e2d6024d439e6695f9))
