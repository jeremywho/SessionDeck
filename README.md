# SessionDeck

A Windows app for running **Claude Code and Codex CLI sessions side by side**: a session list on the
left, the sessions themselves in tabs on the right. Each session runs in its own small host process
with a real ConPTY, so the app can be closed, rebuilt or crash and every session keeps running; on
relaunch the tabs reattach with their scrollback intact. After a reboot, the sessions the app last
saw alive are resumed automatically.

.NET 10 · WPF + [WPF-UI](https://github.com/lepoco/wpfui) · xterm.js in one WebView2.

Grew out of [ClaudeSessionMonitor](https://github.com/jeremywho/ClaudeSessionMonitor), whose
session list this keeps; the terminal side borrows the pty-host idea from Vibeflow-Commodore.

## What it does

- **Start** a Claude or Codex session in a tab (buttons under the list), or open a dialog for
  folder, model, effort and a first prompt. **Adopt** a session already running elsewhere.
- **Tabs are just views.** Closing a tab leaves the session running; the row keeps it. The row's
  hover X, or "Close & end session" on a tab, ends it.
- **Status without touching your config.** Each launch passes per-session hook settings on the
  command line (`--settings` for Claude, `-c hooks.*` for Codex), so rows show idle / busy /
  waiting the moment it changes. `~/.claude/settings.json` and `~/.codex/config.toml` are never edited.
- **Restart on update.** When a CLI has updated itself underneath a session, the session is
  resumed on the new version once it has sat idle a while and is not the tab in front. Any session
  can be restarted from its row or tab menu.
- **Terminal look** follows Windows Terminal: CaskaydiaCove NF, 12 pt, Campbell, opacity over an
  acrylic backdrop; Shift+Enter / Ctrl+Enter insert a newline, Ctrl+Backspace deletes a word.
- **Auto-update.** The app checks its GitHub releases on launch and every 30 minutes (through the
  `gh` CLI) and offers a one-click swap when a newer release exists.

## Building and releasing

```
dotnet build SessionDeck.csproj -c Release
dotnet test Tests/SessionDeck.Tests.csproj
```

Releases are cut from the Actions tab: **Release → Run workflow → tag** (e.g. `v0.3.0`). The
workflow publishes a self-contained single-file `SessionDeck-<tag>.exe` and creates the release the
updater looks for. `tools/` holds the scripts used to drive and capture the app during development.

## The window
A compact ~500px card, **sorted attention-first** (Error → Awaiting → Working → Completed → Idle),
then **most-recently-changed first within each group**, re-sorting live as states change:

| Glyph | State | Claude status | Meaning |
|---|---|---|---|
| 🔴 red disc + ! | **Error** | *(transcript)* | last turn hit an API error (rate-limit, etc.) — hover the row for the message |
| 🟠 amber ring | **Awaiting** | `waiting` | blocked on you (permission / input) |
| 🔵 blue play badge | **Working** | `busy` / `shell` | actively running — including background shell/lane work while the agent "holds" |
| 🔵 blue ring + pip | **Scheduled** | `scheduled` | the turn ended, but a wake-up, cron entry, monitor or background command it armed will bring it back — not waiting on you |
| 🟢 green disc + ✓ | **Completed** | `idle` | finished its turn, ready for you |
| ⚪ slate ring | **Idle** | *(other)* | fallback for any unrecognized status |

**Error** is read from the transcript (a synthetic `isApiErrorMessage` turn), not the registry — which
still reports `idle` — and it clears itself when the session's next real turn lands.

Each row shows the session **name**, a **model pill**, the **Context %** (colored by fullness: amber >
70, red > 85 — matching the omc status-line thresholds), and **Idle** time humanized (`42m`, `1h 5m`).

The **model pill** carries a colored provider mark plus the short model name — **✳ Opus 5**, **✳ Fable
5**, **✳ Opus 4.8** (clay = Claude Code) or **◆ Sol** (green = Codex). Codex also reports a **reasoning
effort**, which trails the model in dimmer text (**◆ Sol ultra**); Claude Code doesn't record one in its
transcript, so Claude pills show the model alone. Hover the pill for the full model id.

**Hover a row's Idle column** for the rest — model, context tokens, status, last tool, folder,
provider/PID/Id/version (and the API-error text when it's in that state). A session running **subagents** shows a small
**⚙ N** badge after its name — how many are working right now (hover for the total spawned this
session). Headless **Codex** work a Claude session started — the codex plugin's "Codex Companion Task"
second opinions, and `codex exec` runs — counts into that same badge rather than appearing as rows of
its own, since those threads have no terminal to click into. Claude's own **background** sessions (what
`/tr:pr` spawns) fold in the same way. If which session started it can't be determined, it isn't listed
at all: the list only holds sessions you can actually open; its slot is reserved on every row, so the model pills stay in a straight column whether or
not agents are running. A footer shows the live count (hover for the Claude/Codex split) and a color
legend.

Below that, the **usage bar**: the active Claude account on the left, and one fill-behind meter per
plan limit on the right — the Claude ones (**5h**, **Week**, and any model-scoped limit), then
**Codex**. When Claude is routed through local CPA, the address and Claude meters follow the account
CPA is currently serving; otherwise they use the directly signed-in Claude account. Hover any meter
for what it is, when it resets, and — for Codex — the plan and how old the reading is.

The **title bar** holds a **settings** gear (opens the Settings window) and an **always-on-top pin**
(accents when active), beside the min/max/close buttons. The Dark/Light Fluent theme is chosen in
Settings and remembered.

A **new-session launcher** floats over the lower right of the session list, one row per CLI, each led
by its provider mark. In both rows the left group opens a **new window** and the right group a **new
tab** in the terminal you used last; each appends that CLI's flags from Settings.

- **✳ Claude** — four buttons: plain and named in each group (the **rename** icon prompts first and
  passes `--name`).
- **◆ Codex** — two buttons, plain only. `codex` has **no name argument** — it rejects one outright —
  because a Codex thread is named from inside the TUI once it's running, so the named variants have no
  Codex equivalent.

## Columns
The four columns above are the default. **Right-click any column header** to show/hide extra fields
(raw Status, PID, Id, context tokens, Last Tool, CWD, Version). Column visibility, order, and width
are all remembered.

## Pull requests column
A deck column listing your open pull requests (the `gh` user's), split into Live and Draft: CI
state, conflicts, what each needs next, how long it has been open, unpushed or uncommitted work in
its local worktree, and which live Claude and Codex sessions are working on it (click a session to
jump to its tab). Stacked PRs nest under the PR they build on; PRs with identical titles collapse
into one row. It is added once on first launch; remove it from its strip's menu, or add it back
from any column's `+` menu. It needs the GitHub CLI signed in (`gh auth login`) and only reads.

## Chat sessions
A Claude session can open as a conversation instead of a terminal: click a column's `+` (or
right-click it and pick **New Claude**; the first group is chats; the group under **Terminal** opens the same agents in a
terminal), or tick **Chat view** in the New session dialog. A click anywhere in a chat, or on its
tab or its row in the list, puts the cursor in its message box. Replies render as
markdown with coloured code, a run of tool calls folds to one line, a thought folds to a line that
says what it is about, an edit shows as a diff, and
permission requests, questions and plans appear as cards with buttons (a plan is approved into the
mode you pick; a permission can be allowed for the rest of the session when Claude offers that). Enter sends, Shift+Enter adds a line, Esc or **Stop** interrupts, and Up on the top row of the box brings back earlier messages (Down on the bottom row goes forward again; anywhere else they move the cursor, a wrapped line included). Typing `/` lists the
session's commands (arrows to move, Tab to complete, Enter to run); the model, effort and permission
mode under the message box change the running session; a pasted image is attached and sent with
the message. Typing `/resume` lists the other conversations in the session's folder, whether a chat or a
terminal session had them (type to filter, Enter to open): the chat moves to the one you pick, in
the same tab. Scrolled up in a chat, a round button above the message box takes you back to the latest message; a dot on it means something new came below. Drag the thin line at either edge of the conversation (it shows when the pointer is over the
pane) to make the text wider or narrower; double-click it to go back. A subagent is a line of its
own that says what it is doing now and opens to its
calls. **Load earlier messages** at the top reads back through the whole conversation, a page at a
time. A message you have typed and not sent is kept if the session restarts under it, and after an
update a chat left idle restarts itself onto the new build with its model, mode and effort. It is an ordinary Claude
session underneath: it shows in the list with the same states, survives a deck restart, and comes
back after a reboot with its conversation. The phone app opens a chat as the same conversation
(Return adds a line there and the button sends; `+` attaches an image) and can start one from its
`+` menu, where the chats are listed first. A dashboard that runs on the deck's computer and listens only there can be
read on the phone, at home or away: name it in `phone-page.json` in the deck's data folder (`{ "name": "Usage", "url":
"http://127.0.0.1:9000/", "paths": ["/api/usage"] }`, where `paths` are what the page fetches from its own server) and
the phone's session list gets a button that opens it. It is read-only there: the page's own buttons are out of reach.
Swiping a session left in the phone's list closes and ends it, as **Close & end session**
does on the desktop; one that is still working or waiting for an answer is asked about first. Codex has a chat too (**New Codex** in the same menu, or **Chat view** with Codex picked): the
same pane over Codex's app server, with its models and efforts, approvals as cards, file changes as
diffs, and `/resume` over the folder's Codex conversations. A Codex chat either asks before each
command and file change or has full access, as your Codex flags say; it has no sandbox mode.
Antigravity and OpenCode have chats as well (**New AGY** and **New OpenCode**), over each
agent's own Agent Client Protocol server: the pickers show that agent's models, efforts and modes,
and diffs and `/resume` work the same. An OpenCode chat asks when OpenCode's own permission settings
say to, as cards, and its "always allow" lasts for the folder, not just the session. An AGY chat
does not ask: it is started with `--dangerously-skip-permissions`, as AGY terminals here are. An AGY
command shows as what it is for, in AGY's own words, with the command itself under it when you open
the row (in chats started after v0.5.117 was installed). Two
more things differ in both: a message sent while the agent is working waits for the turn to end,
and the whole conversation is loaded at once rather than a page at a time. Claude
chats need the native `claude.exe` and use the default login; Codex chats need `codex.exe`, AGY
chats `agy.exe`, and OpenCode chats `opencode` on the path. A chat shows when things were said: a quiet line where the conversation starts and wherever it picks up
after an hour or on a new day, and under the last message, from a minute after the chat goes quiet, how long ago that was ("Last message
3 days ago, Saturday 4:52 PM"). While a chat is at work and nothing new has come for a minute (a command that
takes a while), the line that says it is working says since when ("Working… last activity 4 minutes ago,
9:52 AM"). Hover one of your own messages for its exact time. Math a model writes as LaTeX (`$O(n^k)$`,
`\(…\)`, `$$…$$`, `\[…\]`) is drawn as math, on the desktop and the phone; prices and shell variables written with a `$` are left alone. A table too wide for the pane (on a phone, most
tables of text) keeps its columns at a width they can be read at and scrolls sideways; the edge it is cut at fades. Claude and Codex keep every
message's time, so it is there for old conversations too. Antigravity keeps them in its own files, where
Session Deck reads them when a chat is reopened; for OpenCode the times are there for what was said while
the session's host has been running. A subagent an AGY chat starts is shown as Claude's are: a row for it,
with what it is doing now and, opened, each of its steps; the session counts as scheduled while one is
still at work. A long AGY or OpenCode conversation offers **Load earlier messages** at its top, as the
others do.
A new Claude chat starts on the CLI's **Default** model (not on the model `/model` last saved in your
Claude settings), unless you picked one or your deck flags name one; the picker under the message box
changes it for that chat. When your Claude settings name an advisor model, a chat consults it as a
terminal session does, and each consult shows as an **Advisor** line in the conversation.
When a `claude-heretic` wrapper script is on the path (Claude Code pointed at another endpoint and
model, with a config folder of its own), the `+` menu also has **New Claude Heretic** as a chat and
under **Terminal**. Those sessions always run with `--dangerously-skip-permissions`, keep to the
wrapper through restarts, reboots and `/resume`, and show as "Claude as heretic". In any chat `/rename a name` names
the session at once without a turn: the name goes to the agent where it keeps names (Claude,
Codex) and is kept by Session Deck where it does not (AGY, OpenCode). The desktop and the phone show the
same chat the same way whenever each was opened, mid-reply included; a chat started before the update that
brought this says so above its message box until it is restarted. A link an agent writes to a file it made (`file:///C:/…` or `C:/…`) opens that
file from the deck: pictures, video, pages, documents and source in their usual program, anything that could
run shown in its folder instead. In an AGY chat `/skills` lists the
commands and skills Antigravity offers and `/skills reload` has it read them from disk again, so a skill
written while the chat is open shows up and can be used without restarting it; neither is a turn. (An edit
to a skill you already have needs no reload: Antigravity reads a skill when it is used.) An AGY chat running
`/swarm` shows its roster card and board posts inline, and `/swarm board` (or **Alt+S**, or **Open board**)
opens a live read-only Swarm Board over the chat — on both desktop and phone — with the plan's **Overview**
and workstreams, a searchable/filterable **Board** (with channels and clickable `#seq` jumps), and **Members**
with a read-only transcript view for each worker (`Esc` goes back and closes).

## Docking
Right-click the tray icon → **Dock to** → an edge or corner, and the window **snaps there on the
monitor it's currently on** (multi-monitor aware). Edges become a full-height sidebar (pair with the
pin to keep it above other windows; drag the inner border to set the width). It's a **one-shot snap** —
the window's position/size is remembered on close, so it reopens where you left it; there's no sticky
"dock mode" or re-snapping. It floats over other windows (doesn't *reserve* space).

## Behavior
- **System tray** — double-click the tray icon to open; closing the window hides it back to the tray.
  Right-click for the (Fluent) menu: **Open**, **Settings…**, **Restore sessions…**, **Toggle theme**,
  **Dock to** (edge/corner), and **Exit**.
- **Double-click a row** → bring that session's terminal window + tab to the foreground. Rows
  highlight on hover (with a hand cursor) to show they're clickable.
- **Ctrl + mouse wheel** zooms the content larger/smaller (like browser zoom) without resizing the
  window; **Ctrl + 0** resets to 100%. Remembered.
- **Bounded background refresh** — session discovery runs off the UI thread at most every 5s, with
  overlapping passes dropped. Busy heartbeat streams cannot create a scan backlog — no hooks and no
  config changes.
- Settings persist to `%APPDATA%\SessionDeck\settings.json`; unhandled errors are logged to
  `%TEMP%\sessiondeck-error.log`.
- A known cause of slow tab switches: any program that reads the deck's window through UI Automation (a
  screen reader, but also tools that only look at the focused control) makes the embedded browser keep an
  accessibility tree for the page until Session Deck is restarted, and each tab switch then costs a few
  hundred milliseconds more. Until v0.5.119 Session Deck did this to itself about a minute after it
  started or restarted a session; since v0.5.120 it has no background UI Automation at all (it reads
  another terminal's tabs only when you ask it to focus a session there). Restarting Session Deck clears
  it; nothing prevents another program from doing it yet.
- Slow background scans are recorded in the bounded
  `%TEMP%\sessiondeck-performance.log` for troubleshooting.
- `--list` / `--windows` headless modes dump the session list / focus mapping to `%TEMP%`.

## Install & updates
The released exe is **self-installing**. Run it once from anywhere and it copies itself to
**`%LOCALAPPDATA%\Programs\SessionDeck\`** (per-user — no admin), drops a Start Menu
shortcut, and relaunches from there. That per-user location is the whole trick to **seamless
auto-update**: the app can rewrite its own exe without a UAC prompt.

Once installed it checks GitHub Releases in the background — on launch, every 30 minutes, and whenever
you open the window, so the button is there when you'd actually look for it (repeated opens are
debounced so they can't respawn `gh`). Auth goes through the **`gh` CLI**, so it works against the
private repo with **no token baked into the app**.
When a newer release is found it silently downloads + stages it, then a **↻ button appears in the
title bar**. Click it to restart into the new version — near-instant, since all state (settings,
window position, columns, the live list) is already on disk. If a freshly-updated build crash-loops
on startup, it automatically **rolls back** to the previous exe.

Auto-update is dormant unless the app runs from its install dir, so a `bin\` dev build never
self-installs or self-updates. (Test hooks: `SD_INSTALL_DIR` redirects the install dir,
`SD_NO_INSTALL=1` skips self-install, `SD_FAKE_UPDATE=<tag>` forces the update button.)

## Session restore
The app keeps `%APPDATA%\SessionDeck\active-sessions.json` in sync with the live interactive
sessions of **both** CLIs (snapshot-on-change). If the machine crashes or reboots, that file still holds
whatever was running — so on the next launch the app offers a **restore picker**: a checklist of the
sessions that were running but aren't now, each marked with its provider, reopening the selected ones in
new Windows Terminal windows in their original folders:

| | Reopened with |
|---|---|
| **✳ Claude** | `claude --resume <id> --name <name>` |
| **◆ Codex** | `codex resume <id>` — no `--name`, because on Codex's side the name already belongs to the thread |

Also available any time from the tray (**Restore sessions…**).

Only sessions **you were sitting in front of** are recorded: Claude's `interactive` kind and Codex's TUI.
A `codex exec` thread is a headless one-shot fired by a script or an agent, so reopening one in a terminal
would restart somebody's automation rather than restore your work.

**Settings** — from the title-bar gear or the tray (**Settings…**) — holds the **theme** (Dark/Light),
**Show in taskbar** (turn off to live in the tray only), **Run at login** (on by default; registers the
installed exe under `HKCU\...\CurrentVersion\Run` — dev builds never touch it), and a flags box **per CLI**:
**Claude flags** appended to every new or resumed Claude session (e.g. `--dangerously-skip-permissions`)
and **Codex flags** appended to every new or resumed Codex one, which defaults to
`--dangerously-bypass-approvals-and-sandbox` so a session launched from a button is usable without
babysitting it. Clear the box if you'd rather it didn't — that sticks, and isn't re-added.
They're separate because the two CLIs share no flag spelling — one field for both would hand `codex` an
argument it exits on.

## Build / run
Requires .NET SDK 10.

    dotnet build -c Release
    bin\Release\net10.0-windows\SessionDeck.exe

To produce a distributable single `.exe` (self-contained, no .NET install needed, ~74 MB):

    dotnet publish SessionDeck.csproj -c Release -r win-x64 --self-contained true `
      -p:PublishSingleFile=true -p:IncludeNativeLibrariesForSelfExtract=true `
      -p:EnableCompressionInSingleFile=true -o bin\publish

(Drop `--self-contained true` for a ~6.5 MB build that needs the .NET 10 Desktop Runtime installed.)

## Releasing
Releases are **manual** (never on push). Go to **Actions → Release → Run workflow**, enter a tag
(e.g. `v1.0.0`), and run it — it publishes the self-contained `.exe`, signs it (if a cert is
configured), and attaches it to a new GitHub Release. See `.github/workflows/release.yml`.

**Signing / SmartScreen:** the exe ships **unsigned** until a code-signing cert is wired up. To sign,
add secrets `SIGNING_CERT_BASE64` (base64 of a `.pfx`) and `SIGNING_CERT_PASSWORD` — signing then runs
automatically. To remove the SmartScreen *"unknown publisher"* warning **immediately** you need a
**trusted** cert (EV, Azure Trusted Signing, or one that already has reputation); a plain OV cert signs
the file but may still warn until reputation builds. For a cloud/HSM cert (Azure Trusted Signing,
DigiCert KeyLocker), swap the workflow's *Sign the exe* step for that provider's action.

## How it works

### Claude Code
- **Discovery:** `~/.claude/sessions/<PID>.json` — one heartbeat file per live session, validated
  against a live process whose name starts with `claude` (tolerates Claude Code's self-update renaming
  the running `claude.exe` → `claude.exe.old.<ts>`, while still guarding against PID reuse). `status`
  is one of `busy`, `idle`, `waiting`, `shell`.
- **Detail:** tails `~/.claude/projects/<slug>/<sessionId>.jsonl` for token usage, model, last tool,
  and the Claude-set title — but only re-reads a transcript when its mtime/size changed since the last
  scan (an unchanged, idle session costs just a `stat`).
- **Refresh:** a non-overlapping background scan starts at most every 5s. Claude heartbeat writes do
  not directly trigger scans, preventing sustained activity from flooding the WPF dispatcher.
- **Focus:** asks the session's own console what its title is (by attaching to it), then finds the tab
  wearing that title across the host process's windows, selects it, foregrounds the window, and moves
  keyboard focus into the terminal pane so you can type straight away. If two sessions happen to share
  a title, it briefly stamps a unique marker on one to tell them apart, then restores it. All of this
  is needed because Windows Terminal spreads tabs across several windows under a single process, and
  nothing maps a tab back to the process running inside it. (`--windows` dumps the mapping.)

### Codex
Codex publishes **no live registry** — there's only an append-only rollout log per thread at
`~/.codex/sessions/YYYY/MM/DD/rollout-<ts>-<id>.jsonl`. And `codex resume` **appends to the original
file**, so the filename, the day folder, and the mtime all lie about what's running now: the thread you
started last week can be the one live in front of you.

- **Discovery / liveness:** a running Codex holds its rollout file **open**, so the app asks the OS who
  that is — the **Restart Manager** API (`RmGetList`, the same non-admin call installers use for "close
  these apps first"), which returns the owning `codex.exe` PID. That's also what gives Codex rows a real
  PID, so double-click-to-focus works exactly as it does for Claude. The call costs ~50ms, so it runs on
  a budgeted background thread; the UI scan just reads the resulting map. New/growing rollouts are
  prioritized, and known owners are rechecked in small rotating batches rather than one large burst.
- **Detail:** `turn_context` → model + reasoning effort · `token_count` → context tokens and the model's
  own context window (so Codex rows are a percentage of *their* window, not the Claude default) ·
  `task_started` / `task_complete` → Working / Completed · tool calls → last tool.
- **Plan usage:** `rate_limits`, which Codex stamps onto **every** `token_count` record — so the Codex
  meter costs no API call, no credentials, and no cache to second-guess (the Claude meter needs all
  three). Read from live sessions as they run, and seeded at startup from the most recent rollout so
  the number is there before you start a Codex session, not after. Codex reports no severity of its
  own, so the pill's color uses the same 70/85 thresholds as Context %.
- **Names:** `~/.codex/session_index.jsonl`, falling back to the session's first message.
- **Subagents:** each Codex subagent is a rollout of its own, tied to its session by the header's
  `session_id` (which is the **root** thread at any nesting depth), and rolled up into the same **⚙ N**
  badge Claude's Task agents use.
- **Refresh:** the 5s poll, deliberately without a `FileSystemWatcher` — Codex writes to the rollout tree
  continuously while a turn runs, and every one of those events would trigger a re-read.

## Project layout
- `Program.cs` — entry point (single-instance; `--list` / `--windows` headless modes).
- `App.cs` — WPF application shell, the (WPF) tray icon + menu, and the theme-palette swap.
- `SessionsWindow.xaml` / `.xaml.cs` — the Fluent window (status-glyph template, grid, title-bar
  controls, live sort, header-right-click column menu).
- `SessionScanner.cs` — reads the registry and enriches each session from its transcript (mtime-cached).
- `CodexScanner.cs` — the same job for `~/.codex`, where liveness has to be derived rather than read.
- `FileHolders.cs` — "which process has this file open?" via Restart Manager (how Codex liveness is answered).
- `SessionInfo.cs` — data model. `SessionRow.cs` — observable row VM (derives the display state).
- `SessionState.cs` — the display states (incl. **Error**) + the Claude-status → state mapping.
- `WindowActivator.cs` / `Native.cs` / `TabSelector.cs` — focus + Windows Terminal tab selection.
- `Installer.cs` / `Updater.cs` — per-user self-install to LocalAppData + `gh`-based auto-update.
- `Themes/Dark.xaml`, `Themes/Light.xaml` — design-token brushes, swapped on theme toggle.
- `SessionRegistry.cs` / `SavedSession.cs` — persist the live set for crash/reboot restore.
- `SessionLauncher.cs` — reopen a session (`wt … claude --resume …`).
- `RestoreWindow.xaml` / `.xaml.cs` — restore picker. `SettingsWindow.xaml` / `.xaml.cs` — settings dialog.
- `app.ico` — coral starburst app/tray icon.
- `Settings.cs`, `Converters.cs`.

## Known limitations
- **`idle` shows as green "Completed".** Claude has no "done" status — an idle session has finished
  its turn and is ready for you, so it gets the green glyph. The pulsing **amber Awaiting** is the
  one that means "blocked on you."
- **Focus matches by tab title** — relies on each session having a distinct title (`/rename` or
  Claude's auto-title). Identical/empty titles may be ambiguous; it then falls back to a window-title
  match and refuses to focus the wrong window rather than guess.
- **Context % is approximate for Claude:** the true per-session context-window size is only handed to
  Claude Code *statusline* commands, not to a standalone app — so it's computed against a fixed **1M**
  (the max-context model these sessions always run). Codex rows are exact, because Codex writes
  `model_context_window` into every rollout.
- **Codex liveness lags by up to a few seconds.** With no registry to watch, it's resolved by a
  background probe rather than a file event, so a session that just started (or just exited) can take a
  pass or two to appear/disappear.
- **The Codex meter is only as fresh as your last Codex turn.** It's read from the rollout rather than
  polled, so with no Codex running it holds the last reading (its age is in the tooltip). The Claude
  meters are polled and therefore current.
- **A Codex session isn't listed until its first turn.** An idle Codex TUI writes no rollout, and the
  rollout is the only thing there is to discover.
- Reads undocumented internal files; the schema may change between CLI versions. Parsing is isolated in
  `SessionScanner` and `CodexScanner`, so a schema change is a one-file fix.

## Ideas / next
- AppBar docking (reserve screen space, taskbar-style) instead of floating.
- A Codex **resume-last / picker** button (`codex resume --last`), which has no Claude counterpart.
- Quick filter box (incl. by provider); cumulative token totals.
