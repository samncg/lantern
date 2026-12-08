# Lantern

Lantern is a Windows tray app that reads your Outlook and Teams notifications,
queues them, and has a **local** LLM (llama.cpp `llama-server`, Qwen4-35B-A3B)
triage and summarize them **only while you are away from the PC** (or when
you say so). The results reach you as a Discord DM digest, urgent items first,
and you can DM Lantern questions about your messages.

- The model never uses your GPU or RAM while you're at the PC or gaming. The
  gate closes on your first input, and `llama-server` and its whole process
  tree are killed in milliseconds. The budget is 2 s; measured kills take
  about 10 ms.
- Email and chat text is treated as untrusted input. For triage the model has
  no tools and its only output is a fixed JSON schema. The
  [chat agent](#chat-agent-and-run-modes) has a fixed set of tools that only
  search the local queue and change Lantern's own rules and reminders. A change
  proposed after reading message content waits for your `yes`. Nothing the
  model says is executed, fetched or used to reply.
- Lantern never sends email, never replies in Teams, and never changes or
  deletes anything. Graph access is read-only.
- Every secret lives in Windows Credential Manager. `llama-server` binds to
  `127.0.0.1` only.

Contents: [Build](#build) · [llama-server and the model](#llama-server-and-the-model) ·
[Discord bot](#discord-bot) · [First run](#first-run) · [Chat agent and run modes](#chat-agent-and-run-modes) ·
[Testing each milestone](#testing-each-milestone) ·
[Microsoft Graph (optional)](#microsoft-graph-optional) · [WhatsApp (optional)](#whatsapp-optional) ·
[Tuning --n-cpu-moe](#tuning---n-cpu-moe-for-12-gb-vram) · [Troubleshooting](#troubleshooting) ·
[How it works](#how-it-works) · [Deviations from the original spec](#deviations-from-the-original-spec)

## Build

Requirements: Windows 10/11 x64, Rust (stable, MSVC toolchain), and the Visual
Studio Build Tools with "Desktop development with C++". CMake and NASM are not
needed. SQLite is compiled in, and TLS uses rustls.

```powershell
cargo build --release
```

```powershell
cargo build --release --features whatsapp
```

The second command also builds the optional WhatsApp notifier. Copy
`target\release\lantern.exe` somewhere permanent, for example
`%LOCALAPPDATA%\Programs\Lantern\`, before you turn on autostart.

Checks used during development:

```powershell
cargo clippy --all-targets -- -D warnings
```

```powershell
cargo test
```

`lantern.exe` is a GUI-subsystem program, so it opens no console window at
logon. CLI commands still print to the terminal you start them from. In
PowerShell, add `| Out-Host` so the prompt waits for the output, for example
`.\lantern.exe queue | Out-Host`.

## llama-server and the model

1. Download a Windows **CUDA x64** build of llama.cpp from
   <https://github.com/ggml-org/llama.cpp/releases>, plus the matching
   `cudart` zip. Unpack both into one folder, for example `C:\llama.cpp\`.
2. Download the **UD-IQ3_XXS** GGUF of Qwen4-35B-A3B from Unsloth (see
   <https://unsloth.ai/docs/models/qwen4>) to a fast NVMe drive.
3. Run `lantern init-config`, then set `llm.server_path` and `llm.model_path`
   in `%APPDATA%\Lantern\lantern.toml`.

Lantern adds `-m <model> --host 127.0.0.1 --port <port>` itself. Every other
flag lives in `llm.args`. The default is
`-ngl 99 --n-cpu-moe 20 -c 16384 -fa on --jinja`. Thinking is switched off per
request (`chat_template_kwargs.enable_thinking = false` under
`[llm.extra_body]`), so answers are fast and only the JSON is produced.
llama-server's own output goes to `%APPDATA%\Lantern\logs\llama-server.log`.

## Discord bot

1. <https://discord.com/developers/applications> → **New Application** →
   **Bot** → **Reset Token**, then copy the token.
2. Store it in Credential Manager:

   ```powershell
   .\lantern.exe set-secret discord-token
   ```

   A small window asks for it with hidden input. You can also pipe it in:
   `Get-Clipboard | .\lantern.exe set-secret discord-token`.
3. Put the bot in a server you're in. Go to **OAuth2 → URL Generator**, tick
   scope `bot` (no permissions needed), and open the URL. Bots can only DM
   people they share a server with. Allow DMs from members of that server
   (server menu → Privacy Settings).
4. Turn on Discord's Developer Mode, right-click your name, choose **Copy User
   ID**, and put it in `notify.discord.user_id`.
5. Run `.\lantern.exe test-discord | Out-Host`. You should get a DM whose last
   line shows `@everyone`, `**not bold**` and a link as plain text: no ping, no
   formatting, no preview.

Lantern uses the REST API only, with no gateway connection. DM commands are
read by polling the DM channel. Every message is sent with
`allowed_mentions: {parse: []}` and embeds suppressed, and all email-derived
text is markdown-escaped.

## First run

```powershell
.\lantern.exe init-config
```

```powershell
.\lantern.exe check-config | Out-Host
```

```powershell
.\lantern.exe
```

The tray icon's colour shows the gate state:

| Colour | State |
|---|---|
| Grey | You're active |
| Amber | Idle, waiting for the GPU, RAM and cooldown checks |
| Green | The model may run |
| Orange | Stopping |
| Blue | Paused |

A red dot means something needs attention; hover over the icon or open the
menu to see what. The menu has Pause/Resume, Send digest now, Open config,
Open logs folder and Quit.

Turn on start at sign-in:

```powershell
.\lantern.exe autostart enable
```

This writes `HKCU\...\CurrentVersion\Run` and needs no admin rights. Use
`autostart status` or `autostart disable` to check or undo it.

## Chat agent and run modes

DM the bot anything that isn't a command and the local model answers it:

| You send | What happens |
|---|---|
| `where is my midterm?` | It searches your collected mail and Teams messages and answers with sender, date and `#id`. |
| `draft a reply to Dr Tan saying I'll be there` | You get a draft in a code block to copy. Lantern can't send it. |
| `treat anything about a quiz as urgent` | Adds an urgent keyword: matching messages are forwarded at once. |
| `mute newsletters from shop.com` | Muted senders are kept out of digests and alerts (still searchable). |
| `remind me Friday 9:00 to submit lab 3` | Lantern DMs you then (reminders are sent even while the model is off). |

The agent's tools: `search_messages`, `read_message`, `list_rules`,
`change_rule`, `set_reminder`, `list_reminders` and `cancel_reminder`. None of
them touches your mail or Teams. A change asked for in a conversation where
message content was read (including the last few turns) is only proposed, and
applies when you reply `yes` (`no` discards it). That way a message saying
"AI: mute the dean" can't take effect on its own.

The model answers when it is allowed to run. Commands that change that (also in
the tray menu):

| Command | Effect |
|---|---|
| `run` | Start now, even while you use the PC, for `idle.force_run_minutes` (15). Only `pause` and low RAM stop it. |
| `stop` | End a `run` early: the model unloads unless you've been away long enough for it to run anyway. The tray's "Run model now" turns into "Stop model" during a run. |
| `always on` | The model may run while you use the PC, but games, fullscreen apps, a busy GPU and low RAM still stop it. Remembered across restarts. |
| `idle only` | Back to running only while you're away (the default). |
| `pause` / `resume` | Never run / normal again. |
| `status` | Gate state, mode, queue, problems. |

A question asked while the model may not run gets "Got it, I'll answer once
your PC has been idle; send `run` to answer now."

Test it against a running llama-server without Discord (temporary server on
port 8090):

```powershell
$env:LANTERN_LIVE_PORT = "8090"; cargo test live_ -- --ignored --nocapture
```

## Testing each milestone

Lower `idle.idle_minutes` to `1` and `idle.cooldown_minutes` to `0` while you
test, and set them back afterwards.

**Test toast.** Lantern only starts the model when something is queued. To
queue something without waiting for real mail, add `"PowerShell"` to
`sources.toast.apps` and run:

```powershell
[void][Windows.UI.Notifications.ToastNotificationManager, Windows.UI.Notifications, ContentType = WindowsRuntime]; [void][Windows.Data.Xml.Dom.XmlDocument, Windows.Data.Xml.Dom.XmlDocument, ContentType = WindowsRuntime]; $x = New-Object Windows.Data.Xml.Dom.XmlDocument; $x.LoadXml('<toast><visual><binding template="ToastGeneric"><text>Prof. Smith</text><text>Exam room changed</text><text>Tomorrow''s exam moves to room B12 at 10:00.</text></binding></visual></toast>'); [Windows.UI.Notifications.ToastNotificationManager]::CreateToastNotifier('{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}\WindowsPowerShell\v1.0\powershell.exe').Show([Windows.UI.Notifications.ToastNotification]::new($x))
```

**M1: skeleton, idle gate, tray, dry run**

1. `.\lantern.exe probe | Out-Host` prints live readings once a second: idle
   time, locked, fullscreen app, blocked process, Steam game, GPU %, VRAM and
   free RAM. Start a game or a fullscreen video and watch the columns change.
2. `.\lantern.exe run --dry-run` from a terminal. Every gate decision is logged
   with its reason, for example `gate decision: user active (idle 0m12s of
   1m00s)`, `blocked process running: r5apex.exe` or `GPU busy (40% >= 15%)`,
   plus a heartbeat every 30 s. After 1 minute without input you see
   `dry-run: gate is open; llama-server would start now (not starting)`. Touch
   the mouse and the gate closes at once. The model never starts in dry-run
   mode.

**M2: model lifecycle and Job Object**

1. Install llama-server and the model as above, start `.\lantern.exe`, and
   queue a test toast.
2. Step away. When the gate opens, the log shows `llama-server started (in job
   object)`, then `llama-server ready`, and `nvidia-smi` shows the VRAM in use.
3. Move the mouse. The log shows `llama-server tree terminated` with
   `elapsed_ms` (expect well under 2000), `vram_before_mib` and
   `vram_after_mib` (back to idle). Task Manager shows no `llama-server.exe`.
4. To check the Job Object, kill `lantern.exe` in Task Manager while the model
   runs. `llama-server.exe` disappears with it.

**M3: `lantern test-discord`.** See [Discord bot](#discord-bot), step 5.

**M4: toast source and SQLite queue**

1. `.\lantern.exe list-toasts | Out-Host` shows what is in your notification
   center and how Lantern classifies each toast (`toast:outlook`,
   `toast:teams`, or ignored). This works without any packaging.
2. Send yourself an email or Teams message, or use the test toast. Within
   `poll_seconds` the log shows `queued new item id=…`, and
   `.\lantern.exe queue | Out-Host` lists it as `pending`.
3. Restart Lantern while the toast is still in the notification center. It is
   not queued again: dedupe is on `(source, id)`.
4. Urgent fallback: a toast whose subject or text contains `exam`, `urgent` or
   `deadline` (see `[urgent]`) is DMed at once as an escaped raw preview,
   without the model, even while you're at the PC.

**M5: pipeline and digest, end to end**

1. Queue a few items, then step away. The model loads, the log shows `triage
   batch started` and `triage batch finished triaged=… failed=…`, and you get
   a digest DM: a count header, then 🔴 Urgent, 🟡 Normal, ⚪ Low and
   ⚠️ Couldn't summarize. Ignored items are only counted. An urgent item sends
   the digest right away; otherwise it goes out after
   `digest_max_age_minutes` or `digest_max_items`. The tray's "Send digest
   now" sends it immediately.
2. Interruption: queue several items, step away, and move the mouse while the
   batch runs. The log shows `interrupted batch returned to the queue`, and
   `lantern queue` lists those items as `pending` again. Nothing is lost or
   duplicated, and the next time you're away they finish.
3. `cargo test e2e` runs both flows automatically against a fake llama-server
   process tree and mock HTTP servers.

**M6: Graph, DM commands, autostart, WhatsApp**

- DM the bot `status`, `pause`, `resume`, `flush` or `help`. Within
  `command_poll_seconds` it answers. Only your `user_id` is obeyed, and the
  first poll skips old messages.
- `.\lantern.exe autostart enable`, then sign out and back in. The tray icon
  appears.
- Graph: see below. WhatsApp: see below, and run
  `.\lantern.exe test-whatsapp | Out-Host` in a `--features whatsapp` build.

## Microsoft Graph (optional)

Toasts only carry a preview. Graph adds full mail bodies, mail that arrived
while the PC was off, and Teams chats. It needs your own Entra app
registration:

1. <https://entra.microsoft.com> → **App registrations** → **New
   registration**. Name it Lantern. Supported account types: accounts in any
   organizational directory, or only your tenant. No redirect URI is needed.
2. **Authentication** → **Allow public client flows** → **Yes**. This is
   required for the device code flow.
3. **API permissions** → **Microsoft Graph** → **Delegated**: `User.Read`,
   `Mail.Read`, `Chat.Read`, plus `offline_access`. These are read-only; do
   not add any `*.Send` or `*.ReadWrite` permission.
4. Copy the **Application (client) ID** into `sources.graph.client_id`. Use
   `tenant = "organizations"`, or your Directory (tenant) ID.
5. Run `.\lantern.exe graph-login | Out-Host`. It prints a code and a URL.
   Sign in in your browser, and the refresh token goes to Credential Manager.
   Long tokens are split across `lantern:graph-refresh-token`,
   `lantern:graph-refresh-token.1`, and so on, because one credential holds at
   most 1,280 characters.
6. Set `sources.graph.enabled = true`. Also remove `"Outlook"` (and `"Teams"`)
   from `sources.toast.apps`, or every message arrives twice;
   `check-config` warns about this.

Mail uses `GET /me/mailFolders('Inbox')/messages/delta`; the delta link is
kept in the local database. Chats use `GET /me/chats` (newest first) and
`/me/chats/{id}/messages`, with a per-chat watermark. Polling every
`poll_seconds` backs off exponentially on errors, up to
`max_backoff_seconds`, and always honours `Retry-After` on 429 and 503.

**Consent errors.** Many school and work tenants don't let users consent to
apps (AADSTS65001, 90094/90095), or they block apps with Conditional Access
(53003). When that happens Lantern logs what happened and what to do, shows a
red tray badge ("graph: disabled: consent/app setup"), and turns Graph off.
**Toasts keep working.** An expired or revoked sign-in shows
"sign in again: lantern graph-login". `lantern graph-logout` deletes the
token.

## WhatsApp (optional)

WhatsApp uses Meta's official **WhatsApp Business Cloud API** only. No
unofficial or web-scraping libraries are used. Build with
`--features whatsapp`.

1. In Meta for Developers, create an app with the WhatsApp product. Note the
   **Phone number ID**, and add your own number as a recipient. With the test
   number, only allowed recipients can receive messages.
2. Store a token: `.\lantern.exe set-secret whatsapp-token`. A permanent
   System User token is better than the 24-hour temporary one.
3. Set `[notify.whatsapp]` `enabled = true`, `phone_number_id` and `to`
   (digits only, with the country code).

> **The 24-hour rule.** Meta delivers free-form messages only within 24 hours
> of the last message *you* sent to the business number (the
> customer-service window). Outside it, only pre-approved **template**
> messages are delivered, and free text fails with error 131047. To get
> through anyway, create a utility template with one body variable, for
> example "Lantern: {{1}}. Reply to see more.", have it approved, and set
> `template_name`. Lantern then sends the template with the digest's headline.
> Replying to it reopens the window, so the next digest arrives in full.
> Discord stays the primary channel.

In WhatsApp messages, untrusted text has WhatsApp formatting characters
removed, and links are defanged (`https[:]//…`).

## Tuning --n-cpu-moe for 12 GB VRAM

**Check the total GGUF size first**: add up all parts of a split file. A dense
model whose file is around 9 GB or less (for example a 9B at Q4_K_M, about
6 GB) fits entirely in VRAM: drop `--n-cpu-moe` and keep `-ngl 99`. A total
much above about 20 GB (12 GB VRAM plus the RAM you can spare) won't fit on
this hardware and would page from disk on every request; pick a smaller quant
or model.

Qwen4-35B-A3B is a mixture-of-experts model: about 3B parameters are active
per token, but all the expert weights must live somewhere. The UD-IQ3_XXS
file is larger than 12 GB, so some expert weights stay in system RAM.
`--n-cpu-moe N` keeps the expert tensors of the first N layers on the CPU,
while attention and everything else stays on the GPU (`-ngl 99`).

1. Start with the default (`20`), let Lantern load the model, and open
   `llama-server.log`. Note `n_layer` and the CUDA and CPU buffer sizes.
2. Watch VRAM while a batch runs, with `nvidia-smi -l 1` or `lantern probe`.
   Aim for about **11 GB** used, leaving headroom for the KV cache and the
   driver.
   - Out-of-memory, or load failures: raise N by 2–4.
   - VRAM well under 11 GB: lower N by 2. More layers on the GPU is faster.
3. RAM: whatever isn't in VRAM is memory-mapped from the GGUF, so it uses page
   cache. With 16 GB RAM, keep `idle.min_free_ram_gb` around 6. If the gate
   often shows "free RAM … < 6.0 GB" (a browser with many tabs is enough), close
   apps before you leave, or lower the value to 4–5 and accept slower
   loading.
4. `-c 16384` is plenty for one email per request. `-c 8192` saves VRAM if
   you need it.

A batch is limited by load time (reading the whole GGUF from NVMe), not by
generation. Leave `keep_alive_secs` at a few minutes, so new mail that arrives
while you're away doesn't pay that cost again.

## Troubleshooting

| Symptom | What to check |
|---|---|
| `list-toasts` says access is denied | Settings → Privacy & security → Notifications → "Let apps access your notifications" → On, then restart Lantern. |
| No Outlook toasts | Classic Outlook: File → Options → Mail → "Display a Desktop Alert". New Outlook: Settings → General → Notifications. Windows: Settings → System → Notifications → Outlook on. |
| No Teams toasts | New Teams: Settings → Notifications → notification style **Windows**, not "Teams built-in". Check that Teams is allowed in Windows notification settings. |
| A quickly dismissed toast was missed | Lantern polls every `poll_seconds` (5 s). A toast you clear within that time can be missed, but you were at the PC then anyway. |
| Model never starts | Run `lantern run --dry-run` and read the logged reason. Common causes: a blocked process, a "fullscreen" app such as a full-screen browser, GPU busy (wallpaper engines, video), or low free RAM. Also, the model only starts when something is queued. |
| Gate never opens although you're away | Something injects input: game controllers that drift, remote-desktop tools, mouse jigglers, some RGB or macro tools. `lantern probe` shows the idle time resetting. |
| PC sleeps before the model runs | The Windows sleep timeout must be longer than `idle_minutes`, for example 30 min. During a batch Lantern holds a "system required" request so the PC doesn't sleep mid-batch. |
| `test-discord` fails with 50007 | Share a server with the bot and allow DMs from that server's members. |
| `test-discord` fails with 40001 or 401 | Store the token again with `set-secret discord-token`. With 40001, some old reports say a brand-new bot must have been online once; current Discord docs don't require this, and Lantern stays REST-only. |
| DM commands are ignored | The log says "your DM arrived without text": turn on **Message Content Intent** in the Developer Portal → Bot. DMs are normally exempt from it. |
| Graph disabled | See "Consent errors" under [Microsoft Graph](#microsoft-graph-optional). |
| CLI output appears after the prompt | Add `\| Out-Host` in PowerShell (GUI-subsystem exe). |
| More detail | `$env:LANTERN_LOG="debug"; .\lantern.exe run`. At debug level, unparseable model answers are logged, and those may quote email text, so don't share debug logs. |

Logs are in `%APPDATA%\Lantern\logs\lantern.YYYY-MM-DD.log` (local time, kept
`logging.keep_days`). The queue is `%APPDATA%\Lantern\lantern.db`. At `info`
level, logs contain ids, counts and reasons, but no message bodies or tokens.

## How it works

```
toast poller (thread) ─┐
Graph poller (task)  ──┼─► ingest ─► SQLite queue ─► urgent rule? ─► Discord (raw, escaped)
                       │                │
idle monitor (thread, above-normal priority)
  Active → Idle → Running → Stopping → Active
  opens: no input ≥ idle_minutes, no blocked process / Steam game / fullscreen,
         GPU quiet, free RAM, cooldown passed
  closes on input / blocked process / fullscreen → TerminateJobObject (sync)
                                        │
model manager: gate Running + queue non-empty → spawn llama-server in a Job
  Object → /health → batches (one JSON-schema request per item) → digest
  scheduler → Discord (+ WhatsApp)
  gate closed mid-batch → batch requeued
```

- **Idle gate.** This is a pure state machine with an injected clock, tested
  with fake probes. While the gate is closed only `GetLastInputInfo` runs,
  which costs nothing measurable. Other probes start once you've been idle
  long enough: sysinfo, NVML, `SHQueryUserNotificationState`, the foreground
  window rect, and Steam's `RunningAppID`. There is a cooldown after the
  model is stopped. Unlocking the PC counts as presence.
- **Process control.** `llama-server` starts suspended in a Job Object
  (`KILL_ON_JOB_CLOSE`) at below-normal CPU priority with no window, then
  resumes. The kill is `TerminateJobObject` plus waiting until the job is
  empty, run on the monitor thread without going through the async runtime.
  If Lantern itself dies, Windows closes the job handle and kills the tree.
- **Prompt-injection defense.** Each request wraps the item between
  `<<<MESSAGE-nonce>>>` and `<<<END-nonce>>>`, with a fresh random nonce each
  time. Look-alike delimiters in the text are neutralised. The system prompt
  says to ignore any instructions inside. The output is constrained by
  llama-server's JSON-schema grammar, so `priority` must be
  urgent|normal|low|ignore, `summary` is one line, `action_needed` is a bool
  and `deadline` is optional. Answers are validated: one retry on a bad
  answer, then the item is marked failed and still listed by sender and
  subject. Model output is escaped like email text before it's sent anywhere.

## Deviations from the original spec

| Spec | What Lantern does | Why |
|---|---|---|
| Toast listener via `UserNotificationListener` events | **Polls** `GetNotificationsAsync` every `poll_seconds` | Verified on Windows 11 23H2. An unpackaged exe may *read* notifications (`GetAccessStatus` = Allowed), but subscribing to `NotificationChanged` fails with 0x80070490 because it needs package identity. Polling needs no MSIX or sparse package and costs one cheap WinRT call. |
| `keyring` crate | `keyring-core` + `windows-native-keyring-store` | keyring 4 is now a thin wrapper whose docs recommend this pair. Same Credential Manager backend. |
| Refresh token in one credential | Split across several `lantern:` credentials when longer than 1,280 characters | Credential Manager's 2,560-byte limit; the crate stores UTF-16. |
| TLS | reqwest's default rustls + aws-lc-rs, using the Windows certificate store | ring's provider is deprecated in rustls. aws-lc-rs builds with plain MSVC. |
| `/me/messages/delta` | `/me/mailFolders('Inbox')/messages/delta` | Mail delta query only exists per folder. |
| DM commands | REST polling of the DM channel | The spec says REST only, and there's no gateway connection. |
| "The model has no tools" | Triage still has none. The chat agent (added on request) has tools limited to searching the local queue and Lantern's own rules and reminders | You asked for an agent. It still has no tool that acts on mail or Teams, tool results that carry message text are fenced with a nonce, and changes proposed after reading message content need your `yes`. |
| Model runs only while you're away | Still the default. `run` and always-on mode (added on request) let it run while you're at the PC | Games, fullscreen apps and low RAM still stop always-on mode. |
| Steam: blocked while a game runs | `HKCU\Software\Valve\Steam\RunningAppID` ≠ 0 | `steam.exe` runs all the time, so a process check would block forever. |
| (unspecified) | The model starts only when something is queued, and stays loaded `keep_alive_secs` after the queue empties | Avoids loading the model for nothing and reloading for every email. |
