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

`ctx` is the command message:

- `ctx:edit(text)` / `ctx:reply(text)` — edit the command message /
  send a new one. Markup supported: `<b>`, `<code>`, `<blockquote>`,
  `<tg-emoji emoji-id="...">`.
- `ctx:delete()` — delete the command message.
- `ctx:args()` — text after the command.
- `ctx:chat_id()` / `ctx:sender_id()` — Bot-API dialog ids.

Globals:

- `tg.send_message(chat_id, text)` — send a message to a chat id
  (markup as above).
- `tg.send_file(chat_id, path, caption)` — send a file from disk.
  Only files inside the userbot working directory, max 20 MiB;
  config/session/db files are refused with a Lua error.
- `http.get(url)` / `http.post(url, body)` — returns the response
  body as a string, or `nil, err`. 10s timeout, 1 MiB response limit.
- `db.get(module, key)` / `db.set(module, key, value)` — persistent
  JSON storage (`db.json` next to the binary, atomic writes,
  chmod 600). Values: strings, numbers, booleans, tables.
  Setting `nil` deletes the key.

`os`, `io`, `package`, `require`, `loadfile`, `dofile`, `debug` are
removed from the module environment, so a downloaded module cannot
shell out or read arbitrary files. See `modules/example.lua`.

### Module safety limits

A bad module cannot hang or crash the userbot:

- **5 seconds** of Lua execution per command (and per module load),
  enforced with an mlua instruction hook — an infinite loop is
  interrupted with an error edited into the command message.
- **32 MiB** Lua memory limit per module state.
- Lua errors and Rust panics inside a command are caught; the error
  is reported in chat and logged, the process keeps running.
- `http.get/post`: 10s timeout, 1 MiB response cap.
  `tg.send_file`: 20 MiB cap, working-directory sandbox.

## `.dlm` and Python (Hikka/Heroku) modules — honest limits

`.dlm <url>`, or `.dlm` replied to a document, accepts:

- `.lua` modules — syntax-checked, saved to `modules_dir`, loaded live;
- simple `.py` Hikka/Heroku modules — translated to Lua **only** if
  the module is a `*Mod` class with `*cmd` methods made of simple
  statements: `message.edit/reply/delete`, `utils.answer`, string
  variables and `+` concatenation, `args = utils.get_args_raw(...)` /
  `utils.get_args(...)` (incl. `args[0]`), f-strings over known
  variables, simple `requests.get/post` and `aiohttp` GET forms
  (mapped to `http.get/post`), and `self.db.get/set` /
  `self.config[...]` (mapped to `db.get/set`). On success the reply
  says the module was converted from Python to Lua and loaded.

Everything else is rejected with a concrete reason in the reply:
Telethon/hikkatl API calls, inline forms/buttons, media
download/upload, watchers, lifecycle hooks, arbitrary imports,
control flow or arbitrary expressions. No Python code is ever
executed. Translated modules are saved as `.lua` in `modules_dir`
and shown by `.modules`/`.help`; `.unload <name>` unloads dynamic
modules too.

