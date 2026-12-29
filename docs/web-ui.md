# Web UI

React 19 and Vite, served by the same process as the agent. TanStack Router and Query,
Zustand for chat state, Radix for the headless primitives, Shiki for highlighting loaded
on demand.

<picture>
  <source media="(prefers-color-scheme: light)" srcset="screenshots/chat.light.png">
  <img alt="The chat view: a streaming answer with a highlighted code block, the session sidebar, and the context budget under the composer." src="screenshots/chat.dark.png">
</picture>

Every picture on this page and in the README is generated, not taken by hand:
`pnpm screenshots` boots the same harness the browser suite runs against and drives each
screen to the state worth showing. Two runs on one machine produce byte-identical files,
so a changed image in a diff means the UI changed. See
[Development](development.md#screenshots).

**No CSS framework.** Hand-written CSS in five cascade layers — `reset`, `base`,
`layout`, `components`, `screens` — declared in that order. A component names what it _is_
(`.tool-card`, `.sidebar__link`) and the stylesheet says what that looks like.

**No external asset, ever.** Fonts come from npm, icons are inline, and two tests enforce
it — one scanning the source, one running the whole app in a browser with every foreign
origin blocked. See [Security](security.md#privacy).

## Screens

| Route                             | What it is                                                           |
| --------------------------------- | -------------------------------------------------------------------- |
| `/`                               | A session nobody has spoken in yet.                                  |
| `/sessions`, `/sessions/:key`     | Session list, and one session. `/?session=` still forwards here.     |
| `/agents`, `/agents/:id`          | Agent list and editor.                                               |
| `/workspaces`, `/workspaces/:id`  | Workspace list and editor.                                           |
| `/automation`, `/automation/:id`  | Scheduled jobs, and one job's editor with its run history.           |
| `/files`                          | File browser. Without `?workspace=` it opens at the workspaces tree. |
| `/notifications`                  | The archive.                                                         |
| `/settings`                       | `?panel=` picks the tab.                                             |
| `/settings/providers/:instanceId` | One endpoint's editor.                                               |
| `/tokens`                         | Every design token and primitive on one page. Not in the nav.        |

The shell is two columns; below `md` the sidebar becomes a drawer rather than a narrowed
rail. The header carries the wordmark, a connection badge with a Reload action, the
notification bell and the theme switcher. The badge's menu also names the version the
server runs, so a tab left open across `darkwire update` says which build it is talking to.

The sidebar's session list is a **shortlist of the thirty most recent conversations**, and
a delegated run is not one of them — a subagent gets a session of its own, but it is a
step inside a conversation rather than a conversation someone had. Those rows are excluded
from this column only: `/sessions` lists every origin and badges the machine-started ones,
and a run is also reachable from the subagent card in the transcript that started it.

**The WebSocket hangs off the root route**, so moving between screens never redials it and
never drops a running turn.

## Chat

- Answers stream in; reasoning arrives in a separate collapsible block, and the block
  says `thinking…` for as long as it is still being written to, including on the
  iterations after the first, which used to go quiet.
- **Something is always moving while a turn runs.** The dots under the last message
  appear whenever the model is working and nothing on screen is: before the first token,
  and in the gap between one tool finishing and the next thing starting. On an agent that
  runs forty tools that gap is most of the turn, and it used to show a finished card and
  a Stop button and nothing else.
- **Messages.** A turn is one or more messages: a model call and the tool cards it asked
  for. Every message ends in the same short line, the last one included: how long it
  took, what it wrote and how fast (`3.1s · 171 out · 78 tok/s`). Nothing is added up
  for the turn. Hovering the line shows Copy, Regenerate, Branch and Info for that
  message alone. On a touch screen it shows one menu button instead. When a turn stops
  short, the reason leads its last line (`Stopped by you · 1.2s · 40 out · 33 tok/s`). A
  message that ended without its figures, or a turn that failed before it wrote
  anything, still gets a line with its actions.
- **Tool cards.** The calls a message made back to back share one list, a row each. A row
  shows the file, command or search rather than the arguments' JSON, with
  running/succeeded/failed status, progress ticks for slow calls, and a flag when output
  was truncated. Calls that write, run a command or reach the network carry a risk
  badge. A call read back from history has none, since history does not store it. A running call
  says so on the card itself rather than behind the disclosure, and shows the server's
  own sentence when a heartbeat carried one, so a call that has been going for a
  minute is not a one-line strip you have to click to learn anything about.
- **`ui.reasoning`** decides how much of the working out arrives: `collapsed` by default,
  `expanded`, or `hidden`, which stops it reaching either surface. It is install-wide and
  the terminal honours the same key; Settings → Account is where it is set.
- **Approval prompts** show the arguments before the call runs, and take Approve once /
  this session, or Deny. A standing permission is an agent setting, not a button here.
  See [Tools & permissions](tools.md#answering).
- **A waiting approval shows outside the chat too**, in any session. The tab title starts
  with "(1) Approve", counting the waiting calls, and blinks while you are in another tab
  or app. The tab icon gets a red dot, and the session gets a dot in the sidebar. All
  three clear when the call is answered, in any tab, or expires. Settings → Account →
  Notifications adds a desktop notification while the tab is in the background. It is
  stored in this browser, asks the browser for permission when switched on, and needs
  HTTPS or localhost.
- **Subagent cards** nest inside the call that started them, and survive a reload
  _during_ the delegation with everything the subagent had already written. The replay
  ring cannot do that on its own — it holds 512 frames and a subagent emits one per token
  — so the server keeps the running turn whole beside it and replays that instead,
  including every nested message; see [API](api.md#sequencing-and-replay). The bound is
  16 MiB, and a turn that outgrows it falls back to picking the run up from the moment the
  tab reattaches, then fills in the rest from storage when the turn ends.
- **Notices** badge prompt injection, degraded requests, provider fallback, truncated
  history, a denied approval, a fallback to another agent, and a turn that ran with tools
  switched off.
- **Result cards** are what a [background job](tools.md#background-jobs) or a scheduled
  job posts back. Nobody typed one, so it is drawn as a card naming the job and how it
  ended, with the output behind a click, and offers none of a message's actions. It is
  told apart by the message's typed `from`, never by its header text.
- **Message info**: when the message was written, the model the provider reported,
  tokens in, cached tokens and time to first token. The time is the server's, from the
  message's stored row, so a live message and a reloaded one show the same. First token
  is what a cold model load looks like. The rate on the line divides by generation time
  alone, so it stays steady across a cold and a warm run.
- Markdown with highlighted code blocks.

A tool card, expanded to show what the call returned:

<picture>
  <source media="(prefers-color-scheme: light)" srcset="screenshots/chat-tool-call.light.png">
  <img alt="A ls tool card, expanded to show the files it returned." src="screenshots/chat-tool-call.dark.png">
</picture>

An approval prompt. The turn is parked here — the arguments are on screen and nothing has
run yet:

<picture>
  <source media="(prefers-color-scheme: light)" srcset="screenshots/chat-approval.light.png">
  <img alt="An approval prompt for exec, showing the argv it would run, with Once, This session, Always allow and Deny." src="screenshots/chat-approval.dark.png">
</picture>

### Composer

- Auto-growing textarea measured with a mirror element, so it holds up under browser zoom.
- **Send ⇄ Stop follows the session status.** The composer stays usable while a turn
  runs rather than going grey.
- **Typing during a run reaches that run.** Enter sends the words to the running turn,
  which reads them before its next message. They appear in the transcript at that
  point as an ordinary message of yours, between the messages they came between. If the
  turn ends first, by finishing, hitting a cap, or being stopped, the words run as the
  next turn instead, so nothing is lost. A message with a file attached is queued as the
  next turn, since a steer carries none.
- **Attachments upload when you pick them**, not on send, so a large file is already there
  when you hit Enter.
- An agent picker, and a context budget strip.

### Slash commands

Type `/` in the composer and the completion list opens: arrow keys move, Enter or Tab
accepts, Escape closes. Focus never leaves the box, so the sentence you are part-way
through is never interrupted.

| Command              | What it does                                          |
| -------------------- | ----------------------------------------------------- |
| `/new`               | Starts a fresh session and goes to it                 |
| `/clear`             | Drops this session's transcript, keeping the session  |
| `/rename <title>`    | Retitles this session                                 |
| `/stop`              | Aborts the turn that is running                       |
| `/branch`            | Forks at your last message and continues in the fork  |
| `/compact [text]`    | Summarises this session into a new one and goes to it |
| `/agent <id>`        | Which agent this session runs on                      |
| `/model <id>`        | Which model this session's agent runs on              |
| `/effort <level>`    | How hard that agent is asked to think                 |
| `/temperature <0-2>` | The sampling temperature that agent sends             |

`/agent`, `/model` and `/effort` complete their argument as you type it, which is the
browser's answer to the terminal's arrow-key menu and Telegram's picker keyboard.
`/temperature` does not: its argument is a number in a range, which a list cannot
enumerate. A command that needs nothing further closes the list as soon as it is spelled
out, so `/stop` and Enter is one keypress.

The last three **edit the agent this session runs on, and save** — the same write the
Agents panel makes, against the same fields. There is no settings layer above an agent,
so the agent is the only place these live: the change follows it everywhere it runs, and
it survives a restart.

`/effort` lists its levels as you type, marks the one in force, and opens on it — so the
question "what is it now" is answered by the list rather than by going to the Agents
panel. `/temperature` does not list: its argument is a number in a range.

Both take `default`, which is not the same as a low setting. `/effort off` sends a
parameter asking the model not to think; `/effort default` sends no reasoning parameter
at all, which is the only thing that works against an endpoint that rejects the field.
`/temperature 0` is a value in the same way: it is not an absence.

`/compact` takes the rest of the line as instructions for the summary, such as "keep the
file names". Every tab on the conversation follows it to the new session, which opens
with the summary and links back to the conversation it continues. An agent with
**Summarise when nearly full** on does the same by itself when the window is 90% full. See
[Architecture](architecture.md#compaction).

Two read differently from the terminal, on purpose. `/new` takes no title — nothing is
stored until the first message, so there is nothing to title yet; use `/rename`.
`/branch` takes no ref — every message on screen carries its own Branch action, so the
only point a typed command usefully names is the last thing you said.

A message is only a command when it opens with a slash followed by nothing but lowercase
letters, so `/usr/bin/env is on the path` reaches the model as the sentence it is. A
message carrying an attachment is never a command either.

### Message actions

**Edit** a user message and re-run from the new wording. **Regenerate** any message the
model wrote: it and everything after it go, and the turn carries on from the history
before it, keeping the earlier tool results and asking nothing again. To redo a whole
turn, regenerate its first message or edit the question. **Branch** after any message
into a new session, leaving the original intact. **Info** for what a message cost.
**Copy** takes one message's text.

Edit and Regenerate are disabled mid-turn. Branch is not: it copies into a new session,
the running turn carries on, and the server only accepts a point the turn has already
finished, so a finished message can be branched from while the next one runs. Anything
needing a sequence number stays disabled until the message has landed.

### Task panel

The plan the agent is running on, above the composer, one row per task with the one in
hand marked apart from the rest. It appears when the agent's [`todo`](tools.md#todo) tool
first writes a list and disappears when the list is emptied.

It is fetched from `GET /api/sessions/:key/tasks` rather than read out of the transcript,
and that is the whole design decision. A `todo` call carries the list in its arguments, so
reading it there would be one fewer request — but emptying it from the terminal or a
chat app writes the store and leaves no tool call behind, and a panel built on the
transcript would go on showing a plan nothing is running. The transcript is used only as
the signal that the list has moved: the last top-level `todo` call that succeeded.

Top-level, because a subagent runs its own list on its own session, and its calls are
nested inside the delegating card rather than beside them.

**Clear** empties the list without touching the conversation, which is `ctrl-x` in `/tasks` at a
terminal. It is in the body rather than beside the heading because the heading is a
`summary`, and a `summary` is already a button: a second one inside it would have to
cancel the disclosure on every click to work at all.

### Background jobs strip

Below the task panel, one row per background job this conversation is running: the
command, how long it has run, and Stop. Stop ends the job, and its result still arrives as
a card, marked stopped. The strip disappears when the last job ends.

It is fed by `session.status`, which the server sends when a job starts or ends and on
every attach, so a reload sees what is still running and nothing polls. The running state
is covered by a component test, where it holds still; an e2e spec asserts only the result
card a job settles into.

### Context inspector

A bar showing the whole context window and where it went (system prompt, tool
definitions, session), with overflow stated in words rather than a clipped bar. It is
the same measurement the CLI's `/context` prints and `GET /api/sessions/:key/context`
returns, so all three agree.

**The strip reads at a glance: `41.2k of 65.5k · 63%`.** Counts are shortened to three
significant digits with the rule the terminal uses, and the window is shortened the same
way as the count, so `65.5k` rather than the model card's `64K`: two units on one line
would make 65,000 of 65,536 read as over. The exact figures are the button's accessible
name and the inspector's table. The percent never reads `100%` while the request still
fits. It turns amber at 80% and red at 95%. The figure carries no estimate mark: until
the model's first reply it is a character estimate, which the accessible name says as
"about", and after it the server scales the estimate by the provider's own count (see
[Architecture](architecture.md)).

**It moves while a turn runs.** The loop reports the figure at the end of every tool
iteration on a `context.usage` frame, and the strip takes the numbers straight off it
rather than refetching — the response carries the whole system prompt, every tool
definition and every windowed message, and pulling that back forty times in one turn to
move four integers is not a trade worth making. Opening the panel re-measures, because
that is the moment anyone reads the lists rather than the total.

This is the screen that answers "why did it forget what I said", and it used to answer it
one turn late: a twenty-message turn appends most of a window before it ends, which is
exactly when the question gets asked.

**It shows what is sent, and counts what is sent.** The panel prices every section as
the request body carries it — through the same encoder the provider is spoken to with —
so what a model never receives is neither listed nor billed. That is why an assistant's
reasoning is absent here while the transcript still shows it in the collapsible block
beside the answer: the wire has never carried it, and a dimmed copy of it on this screen
read as "this is in your window". A tool's risk band is the same rule seen from the
other side — badged in the list, because it decides whether a call needs approving, and
not in the figure, because no model has seen one.

One divergence is left, and it goes the other way: a file attachment is counted as the
reference the window holds, while the request carries the file's contents. A session
with large attachments therefore reads low. Expanding them to measure would mean reading
every attached file again at the end of every tool iteration, which is a real cost on a
long turn to move a bar.

<picture>
  <source media="(prefers-color-scheme: light)" srcset="screenshots/context.light.png">
  <img alt="The context inspector: 2,456 of 65,536 tokens, broken down into system prompt, tool registry entries, session and live state." src="screenshots/context.dark.png">
</picture>

## Files

Browse the workspace tree with filter and sort. Upload by button or drop. Create folders
and files, rename, move, delete with a confirm. Text editing with syntax highlighting, and
**save-conflict detection** — if the agent changed the file underneath you, the save is
refused rather than silently winning. Media previews go through short-lived signed URLs.

<picture>
  <source media="(prefers-color-scheme: light)" srcset="screenshots/files.light.png">
  <img alt="The file browser, listing the workspace tree." src="screenshots/files.dark.png">
</picture>

## Workspaces

Create one with a folder of its own choosing. Rename the label without moving the folder,
or move the folder on disk — which renames the directory and repoints the sessions.
Move sessions between workspaces. A workspace with sessions cannot be deleted
until they move.

A workspace is where a conversation's **files** live, not a drawer conversations are
filed under — so there is exactly one control for it, and the session list is never
scoped by it. The workspace picker sits beside the agent picker under the message box:
it names which workspace the open conversation's tools use, and moving it writes the
binding on the session. The move takes effect from the next turn — a turn already
running finishes in the workspace it started in.

The Files page opens at the directory every workspace's folder sits in, so all of them
are on screen at once and a row walks into one. That directory is a jail root for the
browser alone: an agent still gets one workspace's folder and cannot reach a sibling.
The `default` folder is the one row there with no Delete, because every session falls
back to it. The workspaces manager links into a single workspace by setting
`?workspace=` in the URL.

Which workspace a given turn actually ran in is recorded per turn and shown in the turn
details popover, because a conversation that has been moved spans more than one.

## Agents

Create, rename, enable, delete. Per agent: the model, provider, reasoning effort and
temperature; limits (output tokens, context window, messages per turn, tool timeout, turn
timeout); the **system prompt** on the screen and the other seven templates behind an
**Advanced prompt settings** disclosure, each with a warning for stray placeholders; the
**per-tool permission map**; the **container** selection, which decides where `exec` runs
and nothing about what the agent may call; the **network** block, which appears once a
container is chosen and shows its allow-list only under `allowlist`; and the **subagent
list**, each with its own description and permission.

**Install a preset** reads a [preset](presets.md) from a file or a link, shows every
prompt, permission and container in it, and adds them once you press Install.

Model and budget live on the agent, not in Settings — they are properties of an agent, and
an install with several agents has several answers.

## Automation

A page rather than a settings panel, in the nav above Settings, built out of the same CRUD
chrome as Agents and Workspaces: filter, sort, `DataList` rows, a kebab, a
[create route](#creating-things) and a confirm on delete. Per job: the schedule (once at a
time, on an interval, or on a cron expression, read in `ui.timezone`), what it does (a
fixed message, or a heartbeat that reads a task file and decides), the agent it runs on,
an optional pinned session key, and delivery.
Below it, the **run history** — each run's outcome, output, skip reason, error
and any warnings.

The scheduler's own switches are **not** here — enabled, catch-up on boot, concurrency and
how much history to keep per job are install-wide, and live in Settings → Automation. The
split is the one Agents already makes: the agents are a page, and only install-wide tool
settings sit in Settings.

A row reports where the last run **landed** and when the next one is due. Whether one is
in flight is not shown: the job list is fetched, not pushed, so keeping it honest would mean
polling. A run's notification links to the run's transcript, and a job an agent made also
posts its result into the conversation that made it.

## Creating things

Every CRUD screen follows one rule: **`New X` is a link to `/x/new`, not a dialog.** That
route renders the same component the editor renders, seeded from defaults instead of from
a stored row, plus whatever fields only exist at creation. Save writes and navigates to
the row it made; the editor's Save patches.

The rule exists because a dialog that creates on submit has to invent the settings to
create _with_ — a job got a message made from its name, an agent a copy of the default
one, a workspace a `mkdir`. Abandoning the editor you landed on left that invented row
behind. Nothing is written before Save now, so an abandoned create leaves nothing.

| Screen     | Route                     | Asked only at creation                                    |
| ---------- | ------------------------- | --------------------------------------------------------- |
| Automation | `/automation/new`         | —                                                         |
| Agents     | `/agents/new`             | The identifier, which follows the name until you type one |
| Workspaces | `/workspaces/new`         | The folder — a `mkdir` now, a `rename(2)` later           |
| Providers  | `/settings/providers/new` | The type, fixed for the life of an instance               |

Installing a preset is a page too, `/agents/new/preset`, and writes nothing before Install.
Duplicating an agent stays a direct create: it has a source to copy, so there is nothing
to fill in first.

## Settings

| Panel        | State                                                                                                                                                                       |
| ------------ | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| Providers    | Built. Add by type, save endpoint and key in one press, test the connection before saving, per-endpoint model catalogue, enable/disable, delete takes the key with it.      |
| Environments | Built. A list and an editor for the definitions on disk, plus the containers held open for them.                                                                            |
| Account      | Built. Language and timezone (install-wide) and theme (this browser only), then username and password together: requires the current password, revokes every other session. |
| Automation   | Built. The scheduler engine only: enabled, concurrency, catch-up on boot, run retention. **The jobs are a page.**                                                           |
| MCP servers  | Built. A list and an editor, each row joining what an operator configured to what came of it.                                                                               |
| Channels     | Built. Reach the same agent from a messaging app. The bot token goes to the vault, never to `config.yaml`.                                                                  |
| Extensions   | Built. Approve, withdraw and disable. **No editor** — an extension is a directory an operator put on the box, and a form would imply this screen could change it.           |

Every panel on that list is built, and a panel arrives on it once it has something to
configure. There are deliberately no placeholders naming a future phase: a settings
screen advertising a form an operator cannot open is one they check twice.

Approving is the only reversible action in Settings that asks first. It grants the code
the server's own access, so it goes through the confirm dialog with the sentence that
says so; a one-click toggle would make the digest gate decorative. Withdrawing does not
ask, because it takes access away and leaves the files where they are.

**Environments is the one panel that writes outside `config.yaml`.** A definition is a
file in the policy directory, which sits beside the workspace rather than inside it, so
nothing a tool can write reaches one. The editor opens on the five fields an operator
actually sets: the name, the image, what the image holds, memory and CPUs.

**An agent's prompts are one section.** Every template it owns is edited under Prompts,
in the order the model reads them: the identity is open, and the other six sit behind one
disclosure. Per-tool wording stays on its tool row, because there is one per tool and an
install can advertise twenty.

**The image box resolves a tag into a digest.** A definition must pin one, and finding it
meant `docker pull` and `docker image inspect` in a terminal. Type `node:22`, press
Resolve, and the digest lands in the box; the engine pulls first if it does not already
hold the image, which is why that press can take minutes and says whether it had to. The
rule does not move, and neither does the check: what is saved is still a digest.

**The rest of the definition is under Advanced, and it is editable.** The runtime, the
uid, the workdir, the hardening switches, the seccomp profile, the mounts, the devices,
the capabilities and the passed-through variable names all have controls, behind a
disclosure that is closed by default because nearly every visit is about the image and
the budget. They were a read-only readout once, and that was a door that looked locked
without being one: the route takes a whole definition, so the browser could already
write every one of these. What refuses a bad one is the server, which clears a save
exactly as it clears a hand-written file, and what it merely disapproves of comes back
as the weakened line at the top of the page.

**The form carries every field, rendered or not.** A form that dropped one would replace
a hand-written tmpfs or capability with a schema default on the first save, and nothing
would say so.

The warnings on a row — what hardening a definition weakens, whether a restricted
allow-list could be enforced in it — are resolved on the server, so the terminal and the
browser cannot describe one definition differently. They are the last saved state and
refresh on save. A file that did not parse still gets a row, named rather than opened:
deleting it is the way out, and there is nothing to load into a form.

Below it, the containers currently running. Stopping one is safe and is never gated: the
next command starts a fresh one from the same definition.

Each MCP row joins two requests — `GET /api/settings` for what was
configured, `GET /api/mcp` for what came of it — and settles on its own, because the
`tools.changed` frame a server connecting or dropping already produces is what
invalidates the status query. The reason a server is unreachable is on the row; the
warnings it raised about itself are in the editor, beside the fields that fix them.

## First run

Five steps: language → code → password → provider → model. Language first, because
everything after it is prose. The code and password are mandatory; the provider and model
are skippable, and skipping lands you in a working app — files, workspaces, settings and
notifications all work, and only the composer is disabled, with a link to the panel that
fixes it.

<picture>
  <source media="(prefers-color-scheme: light)" srcset="screenshots/setup.light.png">
  <img alt="The first-run wizard on its language step." src="screenshots/setup.dark.png">
</picture>

## Theme

Three states, not two: `dark`, `light` and `system` — following the OS is a real choice,
not the absence of one. The stored value is the _preference_; the resolution is stamped
onto the document by a blocking inline script before first paint, so there is no flash.

Dark-first, but **every end-to-end assertion runs twice**, once per scheme, because
reviewing only in dark is how a light theme ships broken.

## Design tokens

`styles/tokens.css` is the **only** file allowed to contain a raw colour or a `px`
literal. Every colour derives from a per-theme seed block in OKLCH — about two dozen
numbers — and the tokens are formulas over them. Every length is a `rem`, so browser zoom
works. Elevation is a surface plus a stroke; there is no shadow scale.

Three gates enforce it, run in CI as their own step because no single linter reads all
three, and they hold across CSS, TSX class strings and `index.html`:

1. **`no-px`** outside `tokens.css`
2. **`no-raw-color`** outside `tokens.css`
3. **`accent-position`** — `--accent` fills; `--accent-fg` is text, icons and strokes

Plus a contrast test that parses the real stylesheet in both themes and holds every
text-on-surface pairing to WCAG AA. A seed edit that darkens text past the line fails the
suite rather than shipping.

`/tokens` in the running app renders every token and primitive on one page, which is the
fastest way to see what a change did.

## Accessibility

Held by tests rather than by intent: at 200% font size every screen reflows without a
horizontal scrollbar and the composer stays usable; every screen fits a phone; every
keyboard stop takes a visible focus ring; dialogs trap focus, close on Escape and return
focus; every message action is reachable and named; and no theme is second-class — there
is no invisible text on any screen in either.

## Languages

The translation layer is complete and **English is the only shipped locale**. The JSON
bundle _is_ the type, so a misspelled key is a compile error, and errors carry a
translatable key across package boundaries.

Adding a language is a `locales/<tag>/` directory plus one entry in the supported list —
negotiation, plural handling and right-to-left detection already work.

## Working on it

Run `pnpm --filter @darkwire/web dev` for an edit-reload loop; Vite proxies `/api` and
`/ws` to a running `darkwire serve`.

**There is nothing to restart after a production UI build.** The bundle is compiled into
the binary, so a rebuild produces a new `darkwire` rather than moving files underneath a
running one — which removes the gotcha this paragraph used to warn about, where a fresh
`index.html` was served beside 404ing hashed assets and the result was a blank page that
looked like a crash and was not one. `--ui <dir>` serves a directory instead, and is the
escape hatch for working on the UI itself.

**How it is served.** The build writes a Brotli and a gzip copy beside every hashed file
under `assets/`, and the server sends the one the browser accepts (Brotli only reaches
HTTPS, so a plain-HTTP LAN install gets gzip). Those files are cached for a year, since
their names change with their contents. `index.html`, `boot.js` and the icon carry an
`ETag` and are revalidated on every load. A missing file under `assets/` is a 404 rather
than the shell, so a tab left open across an upgrade reports a missing chunk instead of a
script syntax error. Source maps stay out of the binary; `--ui` still serves them.
