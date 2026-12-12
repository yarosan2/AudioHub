# AudioHub for Windows

**Windows port of AudioHub — send an app's sound (or all PC sound) to Chromecast and AirPlay speakers,
including a cross-protocol stereo pair.**

This branch (`windows`) holds the Windows version, written in Rust. The macOS version lives on `main`.
The two share no code: this is a port of the same design, not a build of the Swift app.

## Features

- **Tray icon** (`AudioHub.exe`) with a menu: source, speakers, volume, speaker volume, stereo pair tuning,
  "silence on this computer", start at sign-in, log.
- **Source**: all computer sound (WASAPI loopback) or **one app** (process loopback, Windows 10 2004+;
  the app's whole process tree is captured).
- **Chromecast / Google Cast** speakers (Default Media Receiver, live WAV stream) and **AirPlay** speakers
  (RAOP, unencrypted; works with many AirPlay 2 speakers).
- **Cross-protocol stereo pair** — one AirPlay + one Chromecast speaker: left and right channels, aligned
  automatically from the speakers' own timing reports (about 30–40 s), with drift correction and fine tuning
  by ear.
- **Remembers the route** and restores it on launch, when the app starts again or the speaker comes back.
- **Silence on this computer**, two ways (tray menu "How to silence the app"):
  - send the routed app to a spare output device nobody listens to (e.g. an empty Realtek jack with jack
    detection turned off) — the rest of the computer's sound stays on the speakers;
  - or mute the computer's speakers as a whole (default; also used for "all sound").

  Everything is restored afterwards, also after a crash. Virtual cables (VB-Audio and the like) are never
  offered as that device: their output is usually someone's microphone.
- English, Russian and Ukrainian.
- Command line too: `audiohub-win.exe speakers | apps | route … | audio | unmute <app>`.

## Known limits

- One app (or all sound) at a time; not several apps to different speakers yet.
- An app can't simply be muted: Windows applies its mute and volume *before* process loopback, so the
  speakers would get silence. Hence the spare device (or muting the speakers).
- Moving an app to another device uses Windows' undocumented per-app endpoint interface (the same one
  EarTrumpet and the Settings app use).
- No installer or auto-update yet.

## Build

Rust (stable, MSVC toolchain) and the Windows SDK:

```
cargo build --release
```

Binaries: `target\release\AudioHub.exe` (tray) and `target\release\audiohub-win.exe` (command line).
Settings and log: `%APPDATA%\AudioHub`.

Development notes (in Russian): [PORT-NOTES.md](PORT-NOTES.md).
