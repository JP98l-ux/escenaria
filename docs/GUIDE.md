# Escenaria guide

## Getting started

1. Open **Settings → Stream** (`Ctrl+,`), paste the stream key of each platform and turn it on. For Twitch and YouTube, **Connect** fills it in for you.
2. Add sources with **+** in the Sources panel. Drag them in the preview to move and resize (they snap to edges and center; hold `Shift` to resize freely).
3. Hold **Start Streaming** until it fills up (or press `Ctrl+Shift+S`). Stopping works the same way.

If a camera or microphone doesn't show up, check that desktop apps are allowed to use it in Windows **Settings → Privacy & security**.

## Shortcuts

| Keys | Action |
| --- | --- |
| `Ctrl+Shift+S` | Start / stop streaming |
| `Ctrl+Shift+R` | Start / stop recording |
| `Ctrl+1` … `Ctrl+9` | Switch scene |
| `Ctrl+,` | Settings |
| `Ctrl+Z` / `Ctrl+Shift+Z` | Undo / redo |
| `Ctrl+C` / `Ctrl+V` | Copy / paste a scene or source |
| Arrows | Nudge the selected source |
| `Ctrl++` / `Ctrl+-` | Chat text size |

## Destinations

| Platform | Where to find the key | Notes |
| --- | --- | --- |
| YouTube | **Connect to YouTube**, or YouTube Studio → Go live | Supports HEVC |
| Twitch | **Connect to Twitch**, or Creator Dashboard → Settings → Stream | Up to 8500 kbps. Enhanced Broadcasting optional |
| Kick | Dashboard → Settings → Stream URL & Key | Use the server URL Kick gives you |
| Instagram | instagram.com → Create → Live video | Vertical. Audio is sent at 44.1 kHz, as Instagram requires |
| TikTok | LIVE Studio / LIVE Producer | Needs RTMP access on your account; paste the server URL too |
| X | Media Studio → Producer → Sources | Requires Premium |

The **Destinations** switches work mid-stream: turning one on joins it right away, turning one off asks first and the rest keep streaming. A destination that drops retries after 1, 2, 4 and 8 s, then every 10 s.

To upload a single stream to your own server, or to a multistream service, and let it reach Twitch, Kick and YouTube, see [Multistream Relay](RELAY.md).

## Vertical canvas

Turn it on in **Settings → Video** (1080×1920, 720×1280 or 4:5). It has its own position, crop and visibility for every source, and is encoded separately. In **Settings → Stream**, pick which destinations get it (Instagram and TikTok switch to it automatically). The top bar switches which canvas the preview shows and edits. Recording always uses the main canvas.

**YouTube horizontal and vertical at once**: **Settings → Stream → Add YouTube vertical** creates a second YouTube output with its own key. It can go out as a separate live stream (YouTube shows it in the Shorts feed) or as part of the same one: in YouTube Studio's vertical preview, choose **Encoder** and that second key, then click **Go live** once both signals arrive. Chat follows both streams in the same panel, your messages go to both and viewer counts add up.

## Twitch

- **Connect to Twitch** (Settings → Stream → Twitch) opens the browser to authorize Escenaria; no password is ever typed in the app. The stream key, chat and stream info (title, category, tags, language) appear in the side panel.
- **Enhanced Broadcasting**: Twitch picks the qualities it wants for your computer; Escenaria encodes them all on the GPU and sends them over one connection. With **Dual Format** it also sends the vertical canvas.
- **Test mode**: Twitch receives the stream (Enhanced Broadcasting included) but doesn't publish it or notify followers. Check the result in Twitch Inspector.
- Chat moderation commands (`/ban`, `/slow`, `/raid`…) autocomplete as you type.
- **Separate the music** (Settings → Audio, needs system audio): music from the chosen app (Spotify by default) plays live, but isn't saved in recordings or in the Twitch VOD. The VOD part needs Enhanced Broadcasting, which sends Twitch a second audio track without the music; without it, the VOD keeps the music. Turn it on or off at any time, also mid-stream, or assign it to a mouse button or macro key.

## YouTube

**Connect to YouTube** (Settings → Stream → YouTube) signs in with your Google account, fills in the server and key, and adds the live chat to the side panel while a stream is live.

## Chat

- Click a message to show it on stream, with its author's picture and emojis. Click it again (or its ✕ in the preview) to hide it.
- The **Chat** source shows the latest Twitch and/or YouTube messages on the canvas, in one of several styles (bubbles, panel, transparent, light) with adjustable text, colors and spacing. Without a live chat, the preview shows sample messages that never go out on stream.
- Messages removed by moderators disappear from the canvas too.

## Effects and sources

- **Effects** for any source with an image: rounded or circular mask, border and shadow.
- **Scenes** switch with a cut, fade or fade through black, from 150 ms to 1.5 s.
- **Browser source**: any `http(s)` URL or local HTML file, with a transparent background and custom CSS, at 10–60 fps. It only runs while visible in some scene. Page audio is not captured.
- **Screen captures include Windows notifications**: turn on **Do not disturb** (Settings → System → Notifications) before you go live.

## Recording

`Ctrl+Shift+R` records to MP4 or FLV. By default the recording has its own hardware encode, with higher quality than the stream; choose **Same as stream** in the recording settings to reuse the stream's video with no second encode. The MP4 is finalized every few minutes, so a crash or power cut keeps everything up to that point. Recording stops cleanly if less than 2 GB of disk space is left.

### Clips

Turn on **Settings → Recording → Clips** to save the last 30, 60 or 120 seconds as an MP4 in the recordings folder. Use the **Save clip** button, a global shortcut (`Ctrl+Shift+F9` by default), a mouse button or a macro key. Off by default.

- **While streaming or recording** (recommended): reuses the video already encoded, so it only costs memory. The exception is streaming only through Twitch Enhanced Broadcasting, which needs one more encoder.
- **Always**: also works when you're not live, but keeps a video encoder running all the time (more GPU use, and battery on a laptop).

Memory depends on the bitrate and length: about 46 MB for 60 seconds at 6,000 kbps, and never more than 512 MB (very high bitrates give a shorter clip). The settings show the estimate for yours. A clip starts at a keyframe, so it can be a couple of seconds longer. The buffer starts over when it moves to another encoder, for example when you start or stop streaming or recording.

## Audio from chosen apps

**Settings → Audio → What to capture → Only the apps I choose** captures up to 6 apps instead of everything your PC plays. An app shows up in the list once it has opened audio. Each one gets its own volume, mute and meter in the mixer, and is picked up again if you close and reopen it; while it's closed, nothing else is captured in its place. An app opened by another one in the list (a game opened by Steam) already sounds through that one, so it isn't captured twice and follows its volume.

## Staying live

- **Adaptive bitrate**: if your upload can't keep up, the bitrate drops until the network recovers, then climbs back. A single slow destination drops frames without hurting the others.
- Cameras, microphones, screen and system audio captures reopen by themselves if Windows stops them or a device is unplugged. A lost encoder session is recreated without cutting the stream.
- **Pre-flight checks** warn about a muted or silent mic, a black source or a destination without a key.
- **Controls → Resync audio and video** flushes the send queues and restarts from a keyframe.
- The status bar shows GPU usage and whether compositing and encoding really run on the GPU and hardware. Click it for details and one-click fixes.

## Updates

On startup Escenaria asks GitHub for the latest release. If there is a newer one, a window shows what's new and you choose: update and restart, later, or skip that version. Nothing is installed without your permission, nor while you're streaming or recording. Every update is signed, and the app rejects any download whose signature doesn't match. Turn the check off, or run it yourself, in **Settings → General**.

## Importing from OBS

With Escenaria closed, in a terminal opened in its folder:

```powershell
Start-Process .\escenaria.exe "--import-obs --dry-run" -Wait -NoNewWindow   # preview
Start-Process .\escenaria.exe "--import-obs" -Wait -NoNewWindow             # import
```

`-Wait` holds the prompt until the report is finished.

Imports the active OBS profile and scene collection: canvas, encoder, bitrates, recording folder, stream service, Aitum Multistream outputs, microphone and the main canvas's scenes and sources. Your previous settings are backed up first, and a report lists anything without an equivalent. `--obs-dir <folder>` reads another OBS installation.

To add an overlay pack's scenes without touching anything else, use **Import scenes (OBS)…** in the Scenes panel and pick the pack's exported scene collection (`.json`). Its scenes are added after yours (repeated names get a number), and local pages that moved are looked up next to the `.json`. Game captures become a capture of the main display.

## Files

- Settings: `%APPDATA%\Escenaria\config.json`. Stream keys and tokens are encrypted for your Windows user: on another computer or account you have to enter them again.
- Coming from Midulive: the first time it opens, Escenaria copies Midulive's settings if it finds them. Midulive keeps its own.
- Log: `%LOCALAPPDATA%\Escenaria\Logs\escenaria.log`.
