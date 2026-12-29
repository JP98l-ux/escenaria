# Development

Requires Windows 10 or later (x64). Escenaria is built with the GNU toolchain: install Rust's `stable-x86_64-pc-windows-gnu` and [WinLibs](https://winlibs.com/) (MinGW-w64, it provides `gcc` and `windres`) and put its `bin` on `PATH`. Release builds also need `fxc.exe`, from the Windows SDK.

```powershell
cargo +stable-x86_64-pc-windows-gnu run --release
cargo +stable-x86_64-pc-windows-gnu test --workspace   # includes UI tests in a headless window (run them in debug)
./scripts/package-windows.ps1       # build dist/Escenaria-X.Y.Z-windows-x64.zip (portable)
./scripts/make-icon.ps1             # regenerate the icons from resources/icon.svg (needs ffmpeg and Edge)
sh ./scripts/licenses.sh            # regenerate THIRD_PARTY_LICENSES.md after changing dependencies
```

The platform layer is in `crates/platform/src/windows/` (Direct3D 11, Media Foundation, WASAPI, Windows.Graphics.Capture, WebView2, DPAPI). Things to know:

- **WebView2Loader.dll** must sit next to `escenaria.exe`: browser sources load it from there at runtime (never from the working directory). `crates/platform/build.rs` copies it into `target/<profile>/` and the packaging script puts it in the zip. Without it everything else works. The WebView2 runtime itself ships with Windows 10/11.
- **Icon and version info** are compiled from `build.rs` with `windres`; the DPI-aware manifest comes from GPUI. With the MSVC toolchain the app builds without icon (untested).
- **Stream keys and tokens** are encrypted with DPAPI for the current Windows user (`dpapi:` prefix in the config file).
- **Notifications can't be hidden from captures**: Windows.Graphics.Capture can't exclude windows from a monitor capture. Users turn on Do not disturb instead.
- **Downscaling** a source to less than half its size can show moiré on fine lines: the Lanczos filter in the shader covers reductions of up to 2×.
- The zip is not code-signed: SmartScreen warns the first time it is opened.

## Platform credentials

Twitch and YouTube sign-in need OAuth apps of your own. They are not in the code, so a fork can't present itself as this app. Put them in `.env.local` (ignored by git); `build.rs` embeds them at compile time:

```sh
ESCENARIA_TWITCH_CLIENT_ID=...
ESCENARIA_YOUTUBE_CLIENT_ID=...
ESCENARIA_YOUTUBE_CLIENT_SECRET=...
```

Environment variables with the same names work too, at build time or at run time. If you create `.env.local` after a build, `touch build.rs`.

- **Twitch**: register an app at [dev.twitch.tv/console/apps](https://dev.twitch.tv/console/apps) with client type **Public** (`http://localhost` works as redirect URL). Sign-in uses the OAuth device code flow.
- **YouTube**: create an OAuth client of type **Desktop app** in [Google Cloud Console](https://console.cloud.google.com/apis/credentials), enable **YouTube Data API v3** and add your account as a test user. The secret of a desktop client is not confidential. It can also be set in **Settings → Stream**. The live chat is polled (5 quota units per request, 10,000 a day by default): every 4 s while busy, up to 12 s when quiet.

## Releases

1. Set the new version in `Cargo.toml` and build once so `Cargo.lock` follows it.
2. Check that `ESCENARIA_TWITCH_CLIENT_ID` is in `.env.local` (see above): the packaging script refuses to build without it.
3. Run `./scripts/package-windows.ps1`. It leaves the zip and its SHA-256 in `dist/`.
4. Commit, tag the commit `vX.Y.Z` and create a GitHub release with both files.

## Diagnostics

The app logs to `%LOCALAPPDATA%\Escenaria\Logs\escenaria.log` (`ESCENARIA_LOG_DIR` to change it): streams starting and stopping, every destination's connections and reconnections, adaptive bitrate changes, devices and captures that reopen, and the exact thread and location of a crash. `ESCENARIA_CONFIG_DIR` uses an alternative settings folder.

`ESCENARIA_FAULTS=gpu-lost=<seconds>` simulates losing the GPU that many seconds after the app starts, to rehearse recovery.

End-to-end test without the UI (composites, encodes, records and streams):

```powershell
cargo run -- --selftest --secs 5 rtmp://127.0.0.1:1935/live
cargo run -- --selftest --list    # detected displays, windows, cameras and microphones
$env:ESCENARIA_FRAME_TIMINGS = 1; cargo run --release -- --selftest --1080p60 --secs 10   # per-frame timings
```

Release builds are windowed apps without a console of their own: these modes write to the terminal that launched them.

Selftest options: `--hevc`, `--software`, `--flv`, `--camera`, `--mic`, `--display`, `--window <id>`, `--video <path>`, `--browser <url>`, `--effects`, `--vertical`, `--late-vertical`, `--preview-vertical`, `--transition`, `--snapshot <file.png>`.

Long-running tests:

```sh
cargo test --locked day_long_recording -- --ignored                        # 26 h of accelerated recording index
cargo test --locked repeated_publications_release_native_sessions -- --ignored   # 50 stream/record start-stops
cargo test --release ui_frame_costs -- --ignored --nocapture               # CPU per window repaint
```

## How it stays light

- Screen capture, compositing and hardware encoding share Direct3D 11 textures: the compositor writes NV12, the format the encoder takes. The preview is read back to memory at its on-screen size.
- An unchanged scene isn't recomposited; a still web page doesn't count as a change.
- Expensive work only exists while used: the vertical encoder and each web page. Captures that wait off screen drop to a minimum frame rate, and unused cameras stop.
- The preview pauses when the window is hidden. Window panels are cached views, so neither preview frames nor meters rebuild them (`vendor/gpui-pre` carries two GPUI performance patches, see its `MIDULIVE.md`).
- Text, countdowns and chat messages are rasterized with Direct2D and DirectWrite, off the compositing thread.
- Own RTMP/RTMPS client and MP4/FLV muxers, no ffmpeg. Each destination writes straight from the shared packet buffer.
- Chat clients and dropped destinations sleep until there is something to do.

## Architecture

```
src/
  config.rs            persistent settings (scenes, sources, destinations, output)
  i18n.rs              English / Spanish UI text
  engine/
    core.rs            compositing thread (two canvases, transitions), encoding, adaptive bitrate, stats
    compositor.rs      Direct3D 11 → NV12 compositing (masks, borders, shadows)
    browser.rs         browser source (offscreen WebView2)
    devices.rs         screen, window, camera and microphone capture
    system_audio.rs    system audio (all of it or only some apps), with the music apart if asked
    video_encoder.rs   Media Foundation (H.264 / HEVC)
    enhanced.rs        Twitch Enhanced Broadcasting (multitrack Enhanced RTMP)
    audio.rs           mixer and AAC (Media Foundation)
    rtmp.rs, flv.rs    RTMP(S) client, FLV / AMF0
    output.rs          multistream fan-out with reconnection
    recorder.rs        MP4 / FLV recording
    replay.rs          last seconds in memory, saved as a clip (attached to an encoder by core/clips.rs)
  twitch/              OAuth (device code), Helix API, IRC chat, chat commands
  youtube/             OAuth (PKCE, local port), Data API, chat polling
  ui/                  GPUI interface
vendor/gpui-pre/       GPUI 0.3.12 with performance patches (see its MIDULIVE.md)
crates/platform/       safe wrappers over the Windows APIs: all `unsafe` FFI lives here
```

The app crate has no `unsafe` code: `src/main.rs` declares `#![forbid(unsafe_code)]`. Everything that needs it (Win32 and COM calls, COM callbacks, frame memory) lives in `crates/platform`, with a `SAFETY` comment on every block (`cargo clippy -p escenaria-platform -- -W clippy::undocumented_unsafe_blocks`).

## Translations

Every visible string carries both languages next to the code that uses it: `tr("Escenas", "Scenes")` for fixed text and `trf!("{n} fuentes", "{n} sources")` for formatted text. Tests run in Spanish. Logs and the `--selftest` / `--import-obs` command-line output are not translated.

## Third-party licenses

[`THIRD_PARTY_LICENSES.md`](../THIRD_PARTY_LICENSES.md) lists the licenses of every Rust crate in the app, the Lucide icons (ISC), the WebView2 loader (BSD-3-Clause) and the trademark notice for platform logos; the packaging script puts it in the zip. Regenerate it with `./scripts/licenses.sh` (needs `cargo install --locked cargo-about --version 0.9.3 --features cli`). `vendor/gpui-pre` is a copy of GPUI (Apache-2.0) with the changes described in its `MIDULIVE.md`.
