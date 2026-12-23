# Poltergeist

Poltergeist is the macOS driver behind [jevdrive](https://github.com/awesamarth/jevdrive): it reads apps and
browsers on your Mac and clicks and types in them, in the background or in front of you.

**It is a fork of [Cua Driver](https://github.com/trycua/cua) by [Cua](https://cua.ai)** (MIT). Nearly all of
its code is theirs, written mostly by Zane Chee ([@injaneity](https://github.com/injaneity)) and the Cua team. If you want a computer-use driver for your own agent, on macOS, Windows or Linux, use
[Cua Driver](https://github.com/trycua/cua) itself. Poltergeist is not made, endorsed or supported by Cua:
report Poltergeist problems to [jevdrive's issues](https://github.com/awesamarth/jevdrive/issues), not to Cua.

## What's different from Cua Driver

- Apple Silicon macOS only, installed and updated by `jevdrive setup`.
- Faster background clicks: a background press waits for the app to report itself active instead of a fixed
  80 ms (Calculator: ~113 ms to ~32 ms per click).
- Faster browser clicks: the open connection and the tab's exact id are the proof, so nothing is proven again
  before each action (median 69 ms to 15 ms on jevdrive's test tasks). Cua Driver re-checks the browser process,
  the connection's owner and every tab's window each time, and refuses if the window was moved; its version is
  the more cautious one.
- Finds the tab you are looking at from the browser's own tab strip (Chromium 150+) instead of window titles.
- Once you allow access to your browser, the connection stays until the browser or the driver quits, instead of
  closing after 30 idle minutes and asking again.
- Browser tools jevdrive uses: open and close exact tabs, list rendered links, reveal a link, a cheap page
  change mark, viewport-only page reads, clicks checked against the expected element.
- `get_window_state` also reports the app's focused window and focused element role.
- Much smaller: 32 tools and about 280,000 lines of Rust instead of 64 and 490,000. Gone are the Linux and
  Windows drivers, telemetry, updates, skills, extensions, screen and activity recording, local vision models,
  VNC, HTTP servers and cursor themes.
- Its own app name and bundle id (`Poltergeist.app`, `com.awesamarth.poltergeist`), so it never replaces or
  shares permissions with a Cua Driver install.

The fork follows Cua Driver releases: it is currently Cua Driver 0.81.2 plus the commits above
(`git log cua-driver-rs-v0.81.2..main`). The driver lives in [`libs/cua-driver`](libs/cua-driver); the rest of
this repository is upstream Cua, unchanged (see [README.cua.md](README.cua.md) and
[trycua/cua](https://github.com/trycua/cua)).

## License

MIT, like Cua Driver: [LICENSE.md](LICENSE.md) (Copyright (c) 2025 Cua AI, Inc.). Third-party notices:
[libs/cua-driver/rust/THIRD_PARTY_NOTICES.md](libs/cua-driver/rust/THIRD_PARTY_NOTICES.md). Poltergeist's own
changes are MIT too.
