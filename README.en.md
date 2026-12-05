# Gluhar

[Русский](README.md)

Small Windows app. Lives in the tray, watches your Discord voice channel and rejoins it on its own
when your VPN blinks, the sound drops, and Discord doesn't notice.

You know the one: you're in voice over a VPN (AdGuard, say), the link hiccups for a second, and
suddenly you can't hear anyone. Discord still says "connected", the indicator is still green. The
only fix is to leave the channel and join again. Gluhar does that for you, usually in a fraction of
a second, and nobody really notices.

## How it works

By default, with no admin rights, Gluhar talks to the running Discord over its official local
channel (RPC) and watches voice from the inside:

- **watches the voice ping.** When the sound drops, the internal voice ping shoots up to the
  timeout even though the screen still says "connected". That's the tell;
- **checks the external address** over STUN: if the VPN switched the address or port, that's a
  reason to rejoin too;
- **doesn't twitch for nothing:** if someone talks during a lull and you can hear them, the rejoin
  is cancelled.

Once it catches a drop, Gluhar quietly cycles the voice channel (leave, then join back).

### Turbo (instant detection)

Optional. Turned on with a checkbox in settings, asks for administrator rights (UAC) once, off by
default.

In turbo Gluhar looks at the voice network traffic itself. While the link is alive, housekeeping
packets fly back and forth even in total silence. Drop the link and the incoming side dies, while
your client keeps shipping into a dead network. That "we send, nothing comes back" is the drop. It
catches it in about 4 seconds, an order faster than the normal mode. A quiet moment where everyone
just stops talking is not mistaken for a drop - tested.

## Panic key

You always hear the silence before any program does. So there's a hotkey, **Ctrl+Alt+R** by
default, that rejoins voice right away with no checks. Hit it the moment the sound dies and you're
back in the channel. The "Rejoin voice now" menu item does the same.

Change the key in settings by pressing the combo you want, e.g. `Ctrl+Shift+F5`.

## Tray and menu

Right-click the tray icon:

- healing on/off;
- rejoin voice now;
- show journal;
- start with Windows;
- settings.

The settings window is a plain black box: change the hotkey by pressing a key, a few checkboxes
(heal, show journal window, autostart, turbo), and the `client_id` / `client_secret` fields. The
live journal window is off by default and turns on with a checkbox there too.

Next to the app there's also a journal file `gluhar.log`, just in case. Every launch starts it
fresh, and within a session it's trimmed at 2 MB so it never grows forever.

## Install

1. Grab `Gluhar.exe` and `gluhar.json` from [Releases](../../releases), drop them in one folder.
2. Make your own Discord application (a couple of minutes, see [Discord application](#discord-application)
   below) and put its `client_id` into `gluhar.json` or the settings window. Without it Discord won't
   let you in.
3. Run `Gluhar.exe` - a tray icon shows up.
4. On first launch Discord pops a "… is requesting access" window - scroll down and hit
   **Authorize** once. It won't ask again.

### SmartScreen and antivirus

The exe isn't signed - that's normal for open source, signing costs money. Windows will probably
say "Unknown publisher": click "More info" -> "Run anyway". If your antivirus got nervous and
quarantined the file, pull it out of quarantine or add an exclusion.

The app is fully local. It doesn't phone home, it only reads Discord's voice traffic on your own
machine. Don't take my word for it - the source is open, build it yourself.

### Turbo

If you want it. Tick the "Turbo" checkbox in settings, confirm the one UAC prompt, the app restarts
with rights and from then on catches drops instantly.

## Discord application

`client_id` and `client_secret` are created once on the
[Discord Developer Portal](https://discord.com/developers/applications): New Application, copy the
Application ID into `client_id`, and optionally generate a secret for `client_secret`.

You can skip the secret entirely: turn on **Public Client** in the application and the login runs
over PKCE, leaving `client_secret` empty. For a public login that's the easier way.

## Key and safety

`client_id` is the application's ID, not your account password. Login runs over OAuth with PKCE:
the app never sees your Discord password and never sends it anywhere. The access token sits locally
in `gluhar-token.json` next to the app.

## Settings (`gluhar.json`)

The file sits next to the app and opens in plain Notepad. The main bits:

| Field | What it does | Default |
|------|-----------|--------------|
| `hotkey` | panic key | `Ctrl+Alt+R` |
| `heal` | heal (`true`) or just write the journal (`false`) | `true` |
| `turbo` | instant detection by traffic (needs UAC) | `false` |
| `show_monitor` | show the live journal window | `false` |
| `link.ping_hold_ms` | how long to hold a high ping before rejoining | `1500` |
| `link.ping_fast_ms` | ping at or above this - rejoin immediately | `2000` |
| `canary.gap_ms` | gap in network replies that counts as a drop | `6000` |
| `rejoin.max_per_window` | rejoin cap per `window_ms` | `3` |

Unknown fields are left alone, broken or missing ones fall back to defaults, and a corrupt file is
never overwritten.

## Build from source

```sh
cargo build --release                               # for the current system
cargo build --release --target x86_64-pc-windows-gnu # Windows exe
cargo test
```

Minimal dependencies: `tray-icon` and `windows-sys` on Windows, the core logic is plain Rust.

## License

MIT - see [LICENSE](LICENSE).
