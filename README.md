<p align="center">
  <img src="docs/icon.png" width="128" height="128" alt="Escenaria icon">
</p>

<h1 align="center">Escenaria</h1>

<p align="center">
  <b>Go live everywhere at once. Native on Windows.</b><br>
  A native alternative to OBS, written in Rust.
</p>

<p align="center">
  <a href="../../releases/latest"><b>Download</b></a>
  &nbsp;·&nbsp;
  <a href="docs/GUIDE.md">Guide</a>
  &nbsp;·&nbsp;
  <a href="docs/DEVELOPMENT.md">Build from source</a>
</p>

> **Based on Midulive by midudev (https://github.com/midudev/midulive).** Escenaria is an independent, modified version of [Midulive](https://github.com/midudev/midulive) for Windows. It is not the official app and is not endorsed by its author.

## Features

- **Multistream** to YouTube, Twitch, Kick, Instagram, TikTok, X or any RTMP server. Encoded once, sent everywhere; a dropped destination reconnects on its own. Short on upload? Send one stream to [your own relay or a multistream service](docs/RELAY.md).
- **Horizontal and vertical at the same time**: a second 9:16 canvas with its own layout for TikTok, Instagram and YouTube Shorts.
- **Twitch and YouTube built in**: sign in and the stream key sets itself. Both chats in one panel, stream title and category without leaving the app, Twitch Enhanced Broadcasting.
- **Sources**: screen, window, camera, mic, images, video, text, countdowns, web pages and on-screen chat.
- **Recording** to MP4 with its own quality, separate from the stream, or reusing the stream's video with no second encode. The file stays playable even if your PC loses power.
- **Clips**: save the last 30, 60 or 120 seconds with a key, even from inside a game. Optional, and it reuses the video already encoded.
- **Per-app audio**: capture only the apps you choose, each with its own volume, instead of everything your PC plays.
- **Built for long streams**: adaptive bitrate when your upload struggles, and cameras, mics and captures that recover by themselves.
- In **English and Spanish**.

## How it works

Capture (Windows.Graphics.Capture), compositing (Direct3D 11) and hardware encoding (Media Foundation) share GPU textures. When nothing on screen changes, nothing is redrawn. No Electron, no ffmpeg; web page sources use the WebView2 runtime that ships with Windows.

## Install

Requires Windows 10 or later (x64).

1. Download the latest `Escenaria-…-windows-x64.zip` from [Releases](../../releases/latest).
2. Extract it anywhere (don't run it from inside the zip) and open `escenaria.exe`. Keep `WebView2Loader.dll` next to it: web page sources need it.
3. Add your stream keys in **Settings → Stream** (`Ctrl+,`) and hold **Start Streaming**.

The app is not code-signed, so SmartScreen may warn you the first time: **More info → Run anyway**, only if you downloaded it from this repository. Escenaria tells you when there is a new version and what it brings; it only updates if you accept. Versions before 0.4.0 are updated by replacing the folder. Your settings are kept elsewhere.

**En español:** [guía de instalación paso a paso](docs/INSTALAR.md) y [tu propio relay gratis en Oracle Cloud](docs/RELAY-ORACLE.md).

## Build from source

```powershell
git clone https://github.com/JP98l-ux/escenaria.git
cd escenaria
cargo +stable-x86_64-pc-windows-gnu run --release
```

The toolchain it needs is described in [Development](docs/DEVELOPMENT.md). Signing in to Twitch or YouTube needs your own app credentials in `.env.local`: see [Platform credentials](docs/DEVELOPMENT.md#platform-credentials).

## Thanks

To [OBS Studio](https://obsproject.com) and everyone who has built it over the years. For more than a decade they have made live streaming free and open for everyone, and their work is the bar every streaming app is measured against. Escenaria is an independent project that shares no code with OBS Studio, but it owes a lot to the path they opened. Thank you.

## License

Escenaria is free software under the [GNU GPL v3](LICENSE), like the Midulive code it is built from (Copyright © 2026 Miguel Ángel Durán, midudev), with two [additional terms](NOTICE.md):

- **Credit**: anything built from Midulive, this app included, must say *"Based on Midulive by midudev"* in its About window.
- **Name and icon**: forks need their own name and icon. See [TRADEMARKS.md](TRADEMARKS.md).

Third-party notices are in [THIRD_PARTY_LICENSES.md](THIRD_PARTY_LICENSES.md). Platform logos are trademarks of their owners.
