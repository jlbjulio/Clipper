<p align="center"><img src="docs/banner.png" alt="Clipper: instant replay for Windows" width="100%"></p>

# Clipper

Clipper keeps the last 30 seconds of your game and its sound, and saves them as an MP4 when you press **Alt+G**. **Alt+F1** takes a screenshot. It sits next to the clock and stays out of your way: about 30 MB of memory in Task Manager and under 1% CPU while it records.

It is a small replacement for the Xbox Game Bar's "record what happened": one 5 MB program, no account, no overlay, no background services.

## What you get

- **Records your games, not your desktop.** Clipper finds the games installed from Steam, Epic, Riot, GOG, Ubisoft, EA and the Xbox app, plus every game Windows itself has recognized, and records the game's own window. Switch to a browser or Discord with Alt+Tab and the clip still shows the game. With no game open, nothing is recorded and the GPU stays idle.
- **Desktop recording when you want it.** Turn it on in settings and Clipper records the screen whenever no game is open, then goes back to the game when one starts.
- **Missing a game?** Add its program in settings and Clipper always treats it as one: a standalone download, an itch.io game, a private server.
- **Save the last 15 seconds to 10 minutes** with one shortcut, whenever something worth keeping just happened. Clips go to `Videos\Captures`, the same folder Windows uses.
- **Screenshots** of whatever the monitor you are using shows, saved as PNG next to your clips.
- **Works over full-screen games.** Clips and screenshots capture borderless and exclusive full-screen games, and a game that changes the screen resolution keeps its picture in the clip.
- **A quiet confirmation.** A small card shows "Clip saved" in the corner for two seconds. The mouse goes straight through it and the game keeps focus.
- **Game sound and your microphone**, in sync with the picture. Pick specific devices in settings, or leave them automatic to record every program's sound (Windows 11) and follow your default microphone.
- **Only the game's sound if you want it.** Leave Discord and music out of your game clips on Windows 11, or keep the game and your microphone on separate tracks for editing.
- **Clips named after the game**, optionally in a folder per game.
- **HDR screens look right.** Clips and screenshots of an HDR monitor keep their colours instead of coming out washed out.
- **Follows you across monitors.** Screenshots and desktop recording use the screen that holds the focused window.
- **Your choice of quality:** three presets, or a bitrate of your own in kbps. The bitrate is a target, not a fixed rate: busy scenes use it, still ones use far less.
- **Light on laptops with two graphics chips.** Clipper records with the power-saving GPU, so a dedicated card can stay asleep on the desktop.
- **Runs on any Windows PC.** It uses the GPU's video encoder when there is one, and falls back to software encoding at 30 fps when there is not.
- **Clips play everywhere:** H.264 and AAC in a standard MP4, ready for Discord, browsers and phones. Choose HEVC or AV1 for smaller files when your GPU supports them.
- **Stays up to date if you ask.** Check for a new version from the tray, or let Clipper check once a day. It only tells you; nothing installs by itself.

<p align="center"><img src="docs/notification.png" alt="The confirmation card: Clip saved, 30 s, 16 MB" width="425"></p>

## Install

1. Download `clipper.exe` from the [releases page](../../releases) and put it anywhere, for example `%LOCALAPPDATA%\Clipper`.
2. Run it. A record icon appears next to the clock and recording starts.
3. Right-click the icon for the menu, or left-click it for settings.

Clipper starts with Windows unless you turn that off in settings. To uninstall, choose **Quit Clipper** from the menu, delete the file, and optionally delete `%APPDATA%\Clipper` (settings and log).

## Shortcuts

| Action | Default |
| --- | --- |
| Save the last 30 seconds | `Alt+G` |
| Screenshot | `Alt+F1` |
| Pause or resume recording | `Alt+F9` |

Change them in settings: click a shortcut and press the new keys. If another app already uses a combination, Clipper still receives it.

## Settings

<p align="center"><img src="docs/settings.png" alt="Clipper settings window" width="560">&nbsp;&nbsp;<img src="docs/menu.png" alt="Tray menu" width="312"></p>

Clip length (with the disk space it takes), frame rate (30 or 60 fps), quality or a custom bitrate, video format, shortcuts, audio devices, game-only sound and separate tracks, games you added or want ignored, desktop recording, HDR conversion, which monitor to use when no window has focus, file names and folders, and update checks. Changes apply as soon as you save, without restarting.

## Where things go

| What | Location |
| --- | --- |
| Clips and screenshots | `Videos\Captures` (each can be changed) |
| Settings | `%APPDATA%\Clipper\config.ini` (plain text) |
| Log | `%APPDATA%\Clipper\clipper.log` |
| Replay buffer | `%TEMP%\Clipper`, one file sized for your clip length, rewritten as it records |

## Resource use

Measured on a laptop with an AMD Radeon integrated GPU and an NVIDIA RTX 3050, recording a 1920×1080 monitor at 60 fps:

| | Measured |
| --- | --- |
| Memory (Task Manager) | 28 to 32 MB |
| CPU | under 1% |
| GPU video encoder, while the screen changes | about 15% of the integrated GPU's encoder |
| GPU video encoder, on a still screen | nothing: a still screen produces no new frames |
| Dedicated NVIDIA card on the desktop | stays in its idle power state, about 5 W |

The video encoder is a separate part of the GPU from the one games draw with. At 30 fps it does half the work.

## Requirements

- Windows 10 version 2004 or later, or Windows 11.
- Windows 11 gets the most out of it: hides the yellow capture border where Windows allows it, records sound per program without depending on your speakers, and does less work on high-refresh screens.
- Any GPU. Hardware encoding is tested on AMD (VCN) and NVIDIA (NVENC). Intel Quick Sync uses the same Windows encoder interface but has not been tested yet. Without a hardware encoder, Clipper records at 30 fps on the CPU and uses more memory.

## How it works

- **Finding games:** Detects games from Steam, Epic, Riot, GOG, Ubisoft, EA, the Xbox app, Windows' Game Bar list and full-screen apps, while ignoring launchers, browsers and chat apps. Nothing is injected into the game.
- **Capture and encoding:** Records the game's own window (or your monitor for desktop recording) and encodes H.264, HEVC or AV1 with AAC sound on your GPU, falling back to CPU encoding when needed. Switching windows or changing resolution keeps recording continuously.
- **Audio:** Captures game or system sound and your microphone in sync with the video, without drift over long sessions.
- **Replay buffer:** Keeps the rolling buffer in a fixed-size temporary file on disk instead of RAM, so memory use stays low even for 10-minute clips.
- **Saving:** Copies the clip straight into an MP4 without re-encoding, cut to the requested length even on a still screen.

## Build

Requires Rust 1.92 or newer with the MSVC toolchain, and the Windows SDK (for the resource compiler).

```powershell
cargo build --release
# target\release\clipper.exe
```

### Tests

```powershell
cargo test --release          # config parsing, the replay buffer, the MP4 writer and the recorder
pwsh tests/e2e.ps1            # records real clips on this PC and checks them
```

The end-to-end script needs `ffmpeg` and `ffprobe` on `PATH` for its measurements. It plays a test video full screen for about three minutes, so leave the PC alone while it runs. It checks clip length, frame rate, bitrate, audio and video sync, screenshots, pause and resume, live settings reload, memory and CPU.

`cargo run --release --example fullscreen_test` opens an exclusive full-screen window that changes the display resolution, for testing capture of older games.

## License

Clipper is free software under the [GNU General Public License v3.0 or later](LICENSE): you can use, study, change and share it, and anything you distribute that is built on it must stay open under the same license.
