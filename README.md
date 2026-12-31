Устали от того что ваш аккаунт постоянно трогает вонючий питон?  
Представляем Elys-Rust модульный юзербот на раст.  
"Сто процентов не вайбкод"  
Чистый раст без утечек памяти и максимальная скорость.  
Поддержка питон модулей через конвертацию в Lua. Потому что зачем просто если можно больно?

# ElysRust

Modular Telegram userbot in Rust, inspired by Elys/Hikka/Heroku.
**Status: WIP.**

Stack: `grammers-client` / `grammers-session` / `grammers-mtsender`
(native MTProto), `tokio`, `mlua` (Lua 5.4, vendored) for modules,
`serde` + `toml` config. No OpenSSL, no Python runtime.
There is intentionally **no `.eval` / `.exec` command**.

## Build

Static musl binary is built in GitHub Actions
(`.github/workflows/release.yml`, target `x86_64-unknown-linux-musl`)
and published as a workflow artifact and a `build-N` pre-release.

Locally: `cargo build --release`.

## Run

Copy `config.example.toml` to `config.toml`, fill `api_id` / `api_hash`
(from my.telegram.org), then `./elys-rust`. On first run it asks for the
phone number and login code in the terminal. The grammers session is
stored in a SQLite file (`session_path`, chmod 600) and persisted
transactionally on every change.

`./elys-rust --help` / `--version` work without config and network.

## Commands (own outgoing messages, prefix from config, default `.`)

- `.ping` — edit message with round-trip latency
- `.info` — version, uptime, real RSS RAM in MB, module count
- `.help` — commands and module commands
- `.modules` — loaded modules
- `.unload <name>` — unload a module (file stays in modules dir)
- `.dlm <url>` — download and load a module (see below)
- `.dlm` as a reply to a `.lua`/`.py` document — load that file
- `.restart` — re-exec the process
- `.setup` — create own infrastructure like Elys: helper bot via
  BotFather, backup forum with a Backups topic, bot as admin, and a
  Telegram folder. Runs automatically on first start when no helper
  bot/forum is configured; backups and inline buttons then go
  through the own bot/forum (stored in `infra.toml`, chmod 600)
- `.settings` — base settings: prefix, rate limit, auto-backup period
  (defaults: prefix `.`, owner-only commands, 30 commands/min,
  auto-backup every 24h)

FLOOD_WAIT / FLOOD_PREMIUM_WAIT / SLOWMODE_WAIT are handled globally:
wait the requested time (+1s) and retry, up to 5 times.

## Lua modules

Files `*.lua` in `modules_dir` load at startup; `.dlm` loads more at
runtime without a restart. A module registers commands:

```lua
command("hello", function(ctx)
  ctx:edit("Hello, <b>" .. ctx:args() .. "</b>!")
end)
```

### Lua API

Modules have **full Hikka/Heroku-level access** to the account: the
full Lua stdlib (`os`, `io`, `package`, `require`) plus a synchronous
`tg.*` API backed by the grammers client. The LoaderRestrictor
warning at `.dlm` time is the gate; after that a module can do
anything the owner can do in Telegram. Only anti-hang guards remain
(see limits below).

Registration:

```lua
command("hello", function(ctx) ... end)
watcher(function(ctx) ... end)        -- every new message
client_ready(function(ctx) ... end)   -- once at load
```

`ctx` is the command/watcher message: `edit/reply/delete/react`,
`args/chat_id/sender_id/msg_id/text/date/outgoing/chat_type/
sender_name`, reply info (`reply_text/reply_sender_id/reply_id/
reply_has_media/reply_ttl/reply_file_ext`), `send_file/send_photo`,
`forward_to`, `pin`, `download_media`. Markup: `<b>`, `<code>`,
`<blockquote>`, `<tg-emoji emoji-id="...">`.

`tg.*` (chat/user args accept a numeric dialog id, `@username`, a
bare username, or `"me"`):

- Info/history: `me`, `resolve`, `user_info`, `chat_info`, `dialogs`,
  `history(chat, limit, offset_id)`, `get_message(s)`,
  `search(chat, query, limit)`, `search_global`, `participants`,
  `pinned`. Messages are tables `{id, chat_id, sender_id,
  sender_name, text, date, outgoing, reply_to_id, has_media,
  media_type, ttl, file_ext, views, pinned}`.
- Messages: `send_message`, `edit_message`, `delete_messages`,
  `forward`, `react` (`""` removes), `pin/unpin/unpin_all`,
  `mark_read`, `typing`.
- Media: `send_file/send_photo(chat, path_or_url, caption, reply_to)`
  (path inside the working dir, URL downloaded first; 20 MiB cap;
  config/session/db files refused), `download_media` into
  `downloads/`, `reupload_media`, `download_url`.
- Inline bots: `inline(bot, query, chat)` returns result tables;
  `inline_click(chat, result)` / `inline_send(chat, bot, query, i)`
  sends one.
- Moderation/account: `mute/unmute`, `ban/unban`, `kick`, `invite`,
  `report_spam`, `block/unblock`, `join_chat`, `leave_chat`.
- Background: `after(sec, fn)` / `every(sec, fn)` timers survive the
  command (keep state in `db`), `cancel_timer(id)`,
  `register_placeholder("ping_emoji", fn)`.
- Helpers: `sleep`, `reverse`, `calc` (safe arithmetic), `calendar`,
  `today`, `choice`, `randint`, `url_encode`, `uuid`, `now`,
  `slice` (Python-style), `format` (`{}` placeholders), `figlet`,
  `barcode_png` (Code128), `http_status`.

Globals: `http.get/post/request` (10s timeout, 1 MiB response cap),
`db.get/set` (persistent `db.json`, atomic writes, chmod 600),
`log(text)`. See `modules/example.lua` for the full reference.

### Module safety limits

A bad module cannot hang or crash the userbot:

- **5 seconds** of pure Lua execution per call (command, watcher,
  ready, timer, load), enforced with an mlua instruction hook.
  Time spent waiting on Telegram/HTTP/`tg.sleep` does not count.
- **32 MiB** Lua memory limit per module state.
- Lua errors and Rust panics inside a call are caught; the error is
  reported in chat and logged, the process keeps running.
- Per-call caps: history/search/participants/dialogs limits,
  20 MiB send/download-by-URL, 50 MiB media download, 1 MiB HTTP
  text responses. `debug` is unavailable (it could remove the
  deadline hook).

## `.dlm` and Python (Hikka/Heroku) modules

`.dlm <url>`, or `.dlm` replied to a document, accepts:

- `.lua` modules — saved to `modules_dir`, loaded live;
- `.py` Hikka/Heroku modules — translated to Lua (Python is never
  executed) and loaded live. Mapped surface: `*cmd` commands and
  `@loader.command()`, `watcher`, `client_ready`, placeholders
  (`ping_emoji`), `message.edit/reply/delete/react/respond`,
  `utils.answer/answer_file/get_args(_raw)`, reply media
  (`download_media`, `forward_to`, ttl), `client.inline_query` +
  result `.click()` / `.result.document`, `client.iter_messages`
  (incl. `search=`), `iter_participants`, `get_messages`,
  `get_entity`, `get_me`, `client.send_file/send_message`,
  `strings`/`self.config` (db-backed), f-strings, simple control
  flow, `requests`/`aiohttp`, `os.popen("curl ...")` mapped to
  `http`, `pyfiglet` and `python-barcode` (built-in equivalents),
  and raw TL `ReportSpam`/`Block`/`Unblock`/`JoinChannel`/
  `LeaveChannel` requests.

Anything unmapped is rejected with the concrete line or library in
the reply (e.g. an unknown third-party import, Hikka inline forms,
`subprocess`, other raw TL calls). Translated modules are saved as
`.lua` in `modules_dir` and shown by `.modules`/`.help`;
`.unload <name>` unloads them (watchers/timers included).

Known grammers 0.12 boundaries: no generic raw-TL invocation from
Lua (only the mapped calls above), inline results are re-queried at
click time, and there is no Hikka helper-bot inline-form system.
