# Multistream Relay

By default Escenaria opens one connection per platform, so every destination adds to your upload: three at 6 Mbps need about 18 Mbps. With a relay, your PC uploads **one** stream to a server of your own, which forwards it to Twitch, Kick and YouTube without re-encoding.

It is optional. Use it if your upload can't carry every destination and you have (or can rent) a small Linux server.

- Twitch, Kick and YouTube get the same video: H.264, at the bitrate of the strictest one.
- Vertical destinations, Instagram, TikTok, X and custom servers still go out directly from your PC.
- Twitch Enhanced Broadcasting doesn't go through the relay.

## Set up the server

You need a Debian or Ubuntu server with a public IP, enough monthly traffic (it sends one copy per platform) and SSH access with a private key **without a passphrase**. Use one that isn't already running nginx for something else.

1. Copy the installer to the server, from a clone of this repository, and run it there:

   ```powershell
   scp -i C:\path\to\relay.key scripts/relay/install-relay.sh user@server:
   ssh -t -i C:\path\to\relay.key user@server "bash install-relay.sh"
   ```

   It installs nginx with its RTMP module, ffmpeg and jq. At the end it prints the ingest URL and the stream key: keep them private.
2. Open **TCP port 1935** in the server's firewall and in your hosting provider's panel.
3. In an SSH session, save the key of each platform (it's asked for hidden) and turn it on:

   ```sh
   relay clave twitch
   relay on twitch
   ```

   The names are `twitch`, `kick` and `youtube`. Kick gives each account its server URL: if yours is different, set it with `relay url kick rtmps://…/app/`.

## Set up Escenaria

In **Settings → Stream → Multistream Relay**, fill in:

| Field | Value |
| --- | --- |
| Server | The server's IP or domain |
| SSH user | The user you installed it with |
| Path to the private SSH key | The key file on your PC |
| Ingest URL | The one the installer printed, with your server's IP or domain |
| Relay stream key | The one the installer printed |

Press **Connect**: the platforms appear with their switches. Then turn on **Stream via relay** and start streaming as usual. Changes to the switches apply the next time you start.

Try it first with Twitch's **Test mode** in that same panel: nobody sees the stream, and you can check it in [Twitch Inspector](https://inspector.twitch.tv).

## Commands on the server

| Command | What it does |
| --- | --- |
| `relay` | What is on and what is live now |
| `relay on` / `relay off <platform>` | Turn a platform on or off (`todas` for all) |
| `relay clave <platform>` | Change a platform's stream key |
| `relay entrada` | Change the key Escenaria uses to reach the relay |
| `relay logs [platform]` | Latest errors, with keys hidden |

## Security

- Anyone with the ingest URL and the relay stream key can stream to your channels. If they leak, change the key with `relay entrada`.
- The link from your PC to the relay is plain `rtmp://`: the key and the video travel unencrypted.
- Platform keys are stored on the server in `/opt/relay/destinos.json`, readable only by your user and nginx.
- An older relay keeps accepting any stream key until you set one with `relay entrada`.
