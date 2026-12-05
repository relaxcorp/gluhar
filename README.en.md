# Gluhar

[Русский](README.md)

A Windows tray app for one specific Discord problem. You're in a voice channel over a VPN, the VPN
blinks for a second, and you stop hearing people. Discord still says "Voice Connected", the ping is
green, and everyone can still hear you. You sit there in silence thinking the channel went quiet.
Discord recovers on its own after five or ten minutes; the only quick fix is to leave the channel
and join again.

Gluhar notices this and rejoins the channel for you.

The interface is in Russian for now. This page covers everything you need to find your way around.

## How it tells you went deaf

There are two modes.

**Normal**, no admin rights. Gluhar connects to Discord through its official local interface (RPC)
and watches the ping of the voice connection. When the sound dies the screen shows nothing, but
the internal voice ping goes to timeout a bit later. That's the signal to rejoin. The catch:
Discord updates that ping rarely, so it takes 10 to 20 seconds from the drop to the rejoin.

**Turbo**, needs admin rights. Gluhar watches Discord's own network packets. Even when nobody in the
channel is talking, your client and the voice server keep exchanging small housekeeping packets.
Link alive: the server answers. Link dead: your Discord keeps sending into the void and nothing
comes back. Four seconds of "we send, nothing comes back" is what Gluhar treats as a drop. A normal
pause in conversation doesn't count, because in silence your own client goes quiet too. Tested on
real drops in a channel of a dozen people: catches them in 4 seconds, ignores the pauses.

The rejoin itself takes about a second. Others in the channel will see and hear you leave and come
back.

## Requirements

- Windows 10 or 11.
- The Discord desktop app. The browser version won't do, it has no local interface.
- Your own application on the Discord Developer Portal. Sounds scary, takes five minutes, steps
  below.

## Install

1. Download `Gluhar.exe` and `gluhar.json` from [Releases](../../releases/latest) and put them in
   one folder, e.g. `C:\Gluhar`. Gluhar keeps its settings, log and login key next to itself, so
   Downloads isn't a great home for it.
2. Run `Gluhar.exe`. Windows may say "Unknown publisher": click "More info", then "Run anyway". The
   exe just isn't signed, signing costs money.
3. You don't have a Discord application yet, so Gluhar opens a setup note (in Russian, the steps
   are the same as below) and `gluhar.json` in Notepad. Make the application, paste the keys into
   the file, save it and press OK on the note.
4. Discord shows a window asking for access for your application. Scroll down and click
   "Authorize". Only once, after that Gluhar logs in by itself.

That's it, there's an icon in the tray. Join a voice channel and Gluhar keeps an eye on it.

## Discord application

Discord lets only the owner of an application use its local interface. One shared application for
everyone would have to go through Discord's review, so everyone makes their own. It's free.

1. Open [discord.com/developers/applications](https://discord.com/developers/applications) and log
   in with the same account you use in Discord on this computer.
2. New Application, any name (Gluhar, say), accept the terms, Create. Make it a personal
   application, not inside a Team, or Discord won't let you in without a tester list.
3. OAuth2 on the left. Under Redirects click Add Redirect and enter exactly `http://localhost`.
   Then Save Changes at the bottom.
4. On the same page copy the Client ID. Click Reset Secret and copy the Client Secret.
5. Paste both into `gluhar.json` between the quotes:

   ```json
   "discord": {
     "client_id": "your Client ID",
     "client_secret": "your Client Secret",
   ```

   Or use the settings window, it has the same two fields at the bottom.

Don't show the secret to anyone. It's a key to your application, not to your account, but there's
no reason to hand it out.

## Panic key

You'll hear the silence before any program does. So there's a hotkey, **Ctrl+Alt+R** by default:
press it and Gluhar rejoins right away, no checks. The tray item "Перезайти в войс сейчас" (rejoin
voice now) does the same.

Change it in the settings window: click the field and press the combo you want. Ctrl, Alt, Shift or
Win plus a letter, a digit or an F-key works, and F1-F24 work on their own too. If another program
already took the combo, the log says "не включился хоткей" (hotkey not registered), pick another.

## Turbo

The "Турбо" checkbox in settings. Gluhar restarts and asks for admin rights through UAC. Without
them Windows won't hand out the network events (ETW) the packets are counted from.

With Turbo on, UAC asks every time Gluhar starts, including autostart with Windows. Click "No" and
nothing breaks, Gluhar just runs in normal mode.

Turbo looks at `Discord.exe` processes, i.e. regular Discord. PTB and Canary are only covered by
normal mode for now.

## Tray menu

| Item | What it does |
|------|--------------|
| Лечить | heal; untick it and Gluhar only writes the log, touches nothing |
| Перезайти в войс сейчас | rejoin voice now, same as the hotkey |
| Настройки | settings: hotkey, checkboxes, Discord keys |
| Показать логи (окно) | live log window on top of everything |
| Открыть журнал | open `gluhar.log` in Notepad |
| Настройка Discord | the application setup note again |
| Запускать вместе с Windows | start with Windows |
| Выход | quit |

## Log

`gluhar.log` sits next to the app. It shows what Gluhar noticed and why it rejoined. Every launch
starts the file fresh (the previous one moves to `gluhar.old.log`), and within a session it never
grows past 2 MB.

If a rejoin was pointless or Gluhar slept through a drop, open an Issue with the log attached.

## What goes over the network

- The local channel to Discord on the same computer. That's how Gluhar sees the voice state and
  rejoins.
- `discord.com`, to get the login key and refresh it later.
- Public STUN servers from Google and Cloudflare. Gluhar asks them for its external address to
  notice when it changes after a VPN blink.

Nothing else, no stats. The login key lives in `gluhar-token.json` next to the app. Don't send that
file to anyone.

## Settings

The settings window is usually enough. For fine tuning there's `gluhar.json`, plain Notepad works:

| Field | What it does | Default |
|-------|--------------|---------|
| `hotkey` | panic key | `Ctrl+Alt+R` |
| `heal` | rejoin (`true`) or only write the log (`false`) | `true` |
| `turbo` | Turbo mode | `false` |
| `show_monitor` | show the live log window | `false` |
| `link.ping_hold_ms` | how long to tolerate a high ping before rejoining, ms | `1500` |
| `link.ping_fast_ms` | ping above this means rejoin right away, ms | `2000` |
| `canary.gap_ms` | how long STUN can stay silent before it counts as a drop, ms | `6000` |
| `rejoin.min_gap_ms` | minimum time between two automatic rejoins, ms | `20000` |
| `rejoin.max_per_window` | at most this many automatic rejoins per `rejoin.window_ms` | `3` per 5 minutes |

Gluhar leaves unknown fields alone, replaces broken values with defaults and never overwrites a
file it couldn't parse.

## When it doesn't work

- **The antivirus deleted the exe.** Restore it from quarantine and add an exclusion. If you don't
  trust it, build it yourself, see below.
- **No authorization window, `invalid_grant` in the log.** Almost always the redirect: the portal
  must have exactly `http://localhost`, no trailing slash.
- **`invalid_client` in the log.** Wrong Client ID or Client Secret. If you clicked Reset Secret
  again, the old secret is dead, you need the new one.
- **"Discord не найден" (Discord not found).** Discord isn't running, or it's the browser version.

## Build

```sh
cargo build --release --target x86_64-pc-windows-gnu
cargo test
```

On Windows plain `cargo build --release` is enough. On Linux you get a console build, used for
tests.

## License

MIT, see [LICENSE](LICENSE).
