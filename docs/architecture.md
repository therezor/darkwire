# Architecture

One process, and one binary. It serves the agent, a REST API, a WebSocket and the UI —
compiled into the executable — on a single port, and writes to one SQLite file. Nothing in
it is heavy enough to justify a split-process topology and the
reconnect-and-fall-back-to-HTTP client that would need.

## The crates

Fourteen, plus the four TypeScript packages that stayed. Each crate has its own
tests and its own coverage bar.

| Crate                     | Does                                                                                                                              |
| ------------------------- | --------------------------------------------------------------------------------------------------------------------------------- |
| `darkwire-protocol`       | The wire types as serde + schemars, mirroring the zod schemas. No I/O.                                                            |
| `darkwire-i18n`           | i18next-compatible lookup over the shipped locale bundles, with typed key constants.                                              |
| `darkwire-core`           | Message types, `SessionStore`, `WorkspaceStore`, the message bus, logging, `Clock`, config loading, history windowing             |
| `darkwire-security`       | `WorkspaceJail`, `guard_exec`, the guarded fetch, the credential vault, nonce fencing, environment policy and extension approvals |
| `darkwire-providers`      | The provider registry, the `openai-chat` wire, SSE parsing, resilience, token counting                                            |
| `darkwire-tools`          | The `Tool` trait and registry, the built-in tools, the web seam, the `Environment` seam and the local runner                      |
| `darkwire-environment`    | The isolated environment service/client, its container backend and lifecycle pool, and the egress gateway                         |
| `darkwire-mcp`            | The MCP client, connection lifecycle and the bridge from a remote tool onto `Tool`                                                |
| `darkwire-agent`          | `AgentLoop`, the approval contract, prompt assembly, steering, subagents                                                          |
| `darkwire-channels`       | The `Channel` contract, `ChannelManager`, `TurnProjection` and the Telegram adapter                                               |
| `darkwire-extension-host` | Discovery, the approval check, the JSON-RPC subprocess host, and what an extension contributed                                    |
| `darkwire-runtime`        | The composition root: config → provider, jail, store, registry, one loop per agent                                                |
| `darkwire-server`         | axum: REST, the WebSocket hub, auth, the embedded UI, OpenAPI                                                                     |
| `darkwire-tui`            | A domain-free terminal toolkit: the terminal itself, key mapping, display-width text and widgets that render rows                 |
| `darkwire`                | **The binary.** Every command and flag, and the UI compiled into it.                                                              |

| Still TypeScript     | Does                                                 |
| -------------------- | ---------------------------------------------------- |
| `@darkwire/web`      | The React SPA                                        |
| `@darkwire/protocol` | Zod schemas → types, JSON Schema and OpenAPI         |
| `@darkwire/i18n`     | The i18next instance, locale negotiation, typed keys |
| `@darkwire/e2e`      | Playwright, plus the optional design-fidelity gate   |

**`protocol` and `i18n` exist twice on purpose.** The browser is the reason: it
parses those schemas on every response and every WebSocket frame, and it reads
those locale bundles at runtime, so the TypeScript copies are not build-time
artefacts that could be generated and thrown away. They stay the source of
truth, the Rust crates mirror them, and a per-schema JSON Schema drift gate
compares the two on every CI run — which is what keeps "mirror" a checkable
claim rather than an intention.

### Layering

```
{ protocol, i18n } → core → security → { providers, tools } → { mcp, agent, environment } ─┬→ runtime ──┐
                                                                              │            │
                     core → channels ──────→ extension-host ──────────────────┘            ├→ darkwire
                                                                                           │  (binary)
        { protocol, i18n } → web (TypeScript)          agent … → server ───────────────────┘
                             tui
```

`protocol`, `i18n` and `tui` declare no workspace dependency at all. `tui` is a
terminal toolkit that knows nothing about this application, which is why it sits
beside the roots rather than under them, and why only the binary reaches for it.

**`server` does not depend on `runtime`.** It takes a `ServerRuntime` trait and
the binary supplies the implementation, so the transport never names the
composition root — which is the same rule as "the agent must never reach back
into the HTTP server", applied one layer up.

Dependencies only run downward, and the rule is mechanical: a crate that does
not list another in its `[dependencies]` cannot `use` it. That is Cargo doing
what pnpm's isolated `node_modules` used to do — the manifests _are_ the layer
graph, and an undeclared import fails to compile rather than merely to lint.

One consequence is visible in the subagent design below: delegation lives in
`AgentLoop` rather than in a tool, because `darkwire-tools` sits underneath it
and a tool's context has no event sink.

## A turn

`AgentLoop::run(input, &token)` spawns the turn and hands back a `Turn`: a bounded stream
of `AgentEvent`, a completion carrying the `TurnResult`, and a guard. **Dropping the `Turn`
cancels the turn's token**, so abandoning the stream unwinds the turn through exactly the
path an explicit stop takes, and a consumer that stops reading stops the turn rather than
filling memory behind it. There is no `on_token` callback anywhere.

Per iteration, up to `maxToolIterations` (default 40):

1. **Check the cancellation token, then the wall clock.** `loopWallTimeoutMs` is checked
   at the _top_ of the iteration: a turn should not discover it is out of time halfway
   through a provider call.
2. **Drain the steering queue.** Anything the operator typed while the turn was running
   is appended as a user message, prefixed so the model can tell it apart from the
   original request, and reported with a `steer` frame once written. After the stop
   checks, so a turn that is ending never writes a correction it will not answer.
3. **Rebuild the runtime half of the prompt** and assemble the request as
   `[system] + history(sessionKey)`.
4. **Stream from the provider.** `assistant.delta` and `reasoning.delta` go out as they
   arrive; the terminal event carries the finished `ChatResult`.
5. **No tool calls** → append the assistant message and finish, unless steering arrived
   while the model was talking, in which case the loop continues.
6. **Tool calls** → authorize, execute, and append the assistant message and every tool
   result in one transaction.

`stopReason` is one of `complete`, `aborted`, `wall_timeout`, `max_iterations`, `error`.

**Steering is never lost.** A session's queue is open only while a turn on it can read
it: the loop opens it before the turn's task exists and closes it however the turn ends.
A push the queue refuses (no open turn, or 16 already waiting) goes back to the hub,
which runs the words as the next turn under the sender's `clientMessageId`. The hub also
tracks every steer it handed over until the loop's `steer` frame names it, and runs any
the turn ended without reading as the next turn too, past the queue bound, because they
were already accepted. A steer that arrives on the last allowed iteration is left for
the next turn rather than written into one that will not answer it.

**A continuation turn** is what regenerating one assistant message runs. The hub drops
that message and everything after it, then queues a turn carrying `continue_from`: the
seq of the question it answers. The loop writes no opening row, anchors its history
window on that question, and reports no `firstSeq`, because it asked nothing. It runs
under a new turn id, so it is a turn of its own in storage and on screen. Truncation
deletes the `turn_stats` row of every turn it took rows from: that row described the
whole run, and what is left is less than that.

An iteration that writes rows is a **step**. Its assistant row stores what that model
call cost (`stats`), written with the row rather than after it, so history stays
append-only and a fork copies the figures with the message. Once the rows are committed,
`step.end` reports their seqs. That is what makes a step addressable before its turn
ends: everything up to the last finished step is final, so a branch can be taken there
while the turn goes on. A call that wrote nothing (a tool call cut at the token limit,
with no text beside it) carries its figures onto the next row, so the steps always add
up to the turn.

### Invariants

These explain most of the surrounding design, and each one exists because its absence
caused a specific failure:

- **History is append-only.** A provider's prompt cache keys on an exact prefix, so no
  stored message is ever mutated. Regenerate and edit drop a _suffix_, which changes no
  prefix and is therefore allowed.
- **An error response is never appended.** A provider 400 in the transcript poisons the
  session forever — every subsequent turn replays it.
- **A denied or cancelled tool call still gets a `tool` message.** Providers reject an
  assistant turn whose `tool_calls` went unanswered, so a refusal is a _result_, not an
  omission.
- **Tool definitions and the turn's nonce are computed once per turn.** Recomputing them
  per iteration would rewrite the cached prompt prefix five or ten times a turn.
- **`messages[0]` is rewritten, not supplemented.** Two system messages is a shape some
  providers reject and others quietly reorder, and the ordering is what the cache depends on.
- **One cancellation mechanism.** A single `CancellationToken` threads from the request
  through the loop, the provider request, tool execution and any child process. A timeout
  is a `child_token()` of it, not a second mechanism.

### Events

Every event the loop yields is a server message minus its sequence number — the hub just
stamps a counter, and a test asserts that property rather than trusting it.

`turn.start` · `assistant.delta` · `reasoning.delta` · `tool.call` · `tool.progress` ·
`tool.approvalRequest` · `tool.result` · `notice` · `error` · `step.end` · `turn.end` ·
`subagent.event` · `context.usage`

`step.end` and `steer` sit outside `NestedAgentEvent` with `context.usage`. A
subagent's loop ends steps like any other, but its seqs address the child's session, so
the forwarding drops them. Nothing steers a subagent.

`tool.progress` is emitted on a fixed 15-second heartbeat while a tool runs, so a slow
command looks alive rather than hung.

`context.usage` is the one that is not about the turn. It goes out at the end of each
iteration, once the tool results are written, and reports what the next request would
cost: the same numbers `describe_context` gives the REST route and the CLI, measured from
the prompt the iteration already composed rather than from a second assembly. The
measurement runs through `wire_encode`, the module the transport builds its body
with, so the figures price the request rather than the stored records and nothing the
provider never receives is billed to the window. Only the
root loop emits it: a subagent measures its own session, which is not the one anybody is
reading, and `ContextUsageEvent` sits outside `NestedAgentEvent` so that is a compile
error rather than a convention.

**The figure is the provider's count once it has one.** The estimate is a character
heuristic (four UTF-16 units a token, about 1.4 characters a token for Han, kana and
Hangul, a fixed 1,800 per image, an attachment at the size the request will carry). After
every request the loop stores the provider's `prompt_tokens` beside its estimate of that
same request, as `calibration` on the step's `StepStats`. The meter multiplies every
section by the newest ratio for the agent's model, so right after a request the total is
the provider's own number, and what was added since is priced at the ratio it just
showed. The history trimmer budgets on the same scaled figure, so the meter and the
request agree. A sample is not stored when the provider reported nothing, when it claims
more cached tokens than it counted, when the retry ladder rewrote the request, or when
the ratio is outside a factor of four. The budget never believes a ratio below 0.75: a
server that truncates the prompt to a smaller context (Ollama's `num_ctx`) reports less
than it was sent, and the loop says so in a `truncated_history` notice instead of
growing the history to match. `measured` on the frame and on the REST response says
which kind of number it is.

`notice` is the loop telling the operator something without derailing the turn:
`prompt_injection`, `degraded`, `truncated_history`, `provider_fallback`,
`approval_denied`, `agent_fallback`, `tools_disabled`.

The hub retains what it emits in two structures, because a reconnect and a reload ask
different questions. The **replay ring** is bounded by a frame count and by 4 MiB of encoded
frames (both set under [`server.hub`](configuration.md#serverhub)), and answers "what did I miss since `seq`", across turns. The **turn log** holds the turn that is running, whole,
and answers "what has this turn done so far" — the one a reload asks, and the one no frame
budget can answer, since a delegation spends a frame per token of its subagent. It merges
adjacent deltas of the same part as it retains them, so its size follows the turn's output
rather than its frame count, and it is bounded in bytes. See
[API](api.md#sequencing-and-replay) for how the two are combined in a resume.

### History windowing

`history_window_start` runs three ordered steps: keep the last 500 messages, start at the
first `user` message, then align to a legal tool-call boundary. A tool result was cut once
already, when it was written: the dispatcher keeps the head and tail of anything over the
agent's `maxOutputChars` (default 8,192 UTF-16 units) with the middle marked.

The boundary alignment is the part that matters. A window that cuts through a tool
exchange leaves either an orphaned tool result or an unanswered tool call, and both are a
provider 400. Truncation is head-and-tail rather than head-only because the end of a
command's output is usually where the error is.

### Compaction

A conversation near the end of its window is summarised into a new session rather than
going on with its oldest turns left out of every request. `AgentLoop::compact` makes one
request with no tools and a system prompt of its own, over the history windowed to fit
beside that prompt and a summary cap of 4,096 tokens. Attachments go as their names, and
a trailing tool call with no result is dropped.

The new session has the old one's agent, workspace and origin, a title with
" (continued)" on the end, and `compactedFrom` in its metadata. It opens with the exchange
that happened: "Summarise the conversation so far" and the summary as the answer, so the
roles alternate and the summary is the first thing on screen. The old session is left as
it was.

In the hub, `/compact` and the automatic trigger share one path. It holds the same claim
a regenerate does, so it is refused while a turn runs or waits, and a message that
arrives meanwhile queues. When the summary lands, the hub sends `session.compacted` on the
old session, moves what queued to the new one, and moves every connection there. A
channel keeps publishing on the key it knows, so the channel manager follows the move and
Telegram rebinds its chat.

The trigger is a `user.message` on an idle session whose last `context.usage` was at 90%
of the window or more, on an agent with `autoCompact` on. Automation and subagent
sessions are never compacted, and a session the hub has no usage for yet, which is the
first message after a restart, waits for a turn to report one. A message queued behind a
running turn runs where it is. If the summary fails, the message runs on the old session
with a notice saying why.

## Subagents

An agent can be given other agents to delegate to. A subagent is not a different kind of
thing — it is an ordinary entry in `agents.list` that another entry points at, so a
researcher is configured, tested and used on its own, and being someone's subagent is a
relationship rather than a mode.

Each becomes a tool named `ask_<id>` (hyphens become underscores), taking a single
required `task` string. The tool _description_ is the operator's own guidance, which is
the part that decides when the model reaches for it.

- **Delegation lives in the loop, not in a tool.** A subagent's turn is a real turn on a
  real loop, and its events stream out wrapped in `subagent.event`.
- **It runs in a session of its own**, in the caller's workspace, linked through metadata
  the way a fork is. That session is excluded from the sidebar and deleted with its
  parent — and is what lets a reloaded transcript fetch the run back.
- **Depth is capped at 3, and cycles are refused** — both as a tool _result_ rather than
  an error, so the model can adapt instead of the turn dying.
- **Nesting forwards rather than recurses.** A grandchild's event is passed through with
  only its `turnId` rewritten, which keeps the wire schema non-recursive.
- **An approval inside a subagent bubbles to the operator** scoped to the session
  they are looking at, not to the delegation.
- **The timeout is the caller's** `subagentTimeoutMs`, composed as a `child_token()` of
  the caller's. It kills the child, not the parent turn.

## Background work

Two things report back into a conversation after the turn that started them: a
[background `exec`](tools.md#background-jobs) and a scheduled job an agent created. Both
go through one hub entry point, `SessionHub::post`, which follows the rule a person's
steer already does:

- **A running turn reads the result as a steer** before its next step. It carries its own
  header, so it gets no steering prefix, and the stored row's typed `from` marks it.
- **An idle session gets a queued turn**, which is how a result wakes the agent with
  nobody watching. The queued turn carries its own agent, workspace and channel, so it
  runs as its sender after the sender's connection has gone. An unread steer is re-queued
  the same way.
  That turn's `turn.start` carries the result as `posted`, so a watching tab draws it
  without fetching the transcript.
- **It is never refused for a full queue.** The job caps already bound how many there can
  be, and a dropped result is worse than a long queue.
- **It never wakes a session nobody owns.** A subagent's session is resolved to the
  conversation at the top of its lineage, and a scheduled run's session and a deleted one
  get nothing.

Background jobs live in a registry in the server, in memory only. Each job's token is a
`child_token()` of one root the server cancels on close, so there is still one
cancellation mechanism. `session.status` lists a session's running jobs, read from the
registry rather than copied into the hub's session state, which an LRU may evict.

## What is on disk

Two trees. `~/.darkwire`, or `$DARKWIRE_HOME`, holds what DarkWire owns; `~/DarkWire/workspaces`,
or `$DARKWIRE_WORKSPACES`, holds what you own. Directories are created `0700`.

Nothing under the first is inside a jail, so prompt injection has no route to the rules an
agent runs under. Each folder in the second **is** a jail root.

| Path                      | Contents                                                                                                             |
| ------------------------- | -------------------------------------------------------------------------------------------------------------------- |
| `config.yaml`             | The settings tree. Written atomically via a `0600` temp file and a rename.                                           |
| `darkwire.db`             | One SQLite file, one connection, one WAL.                                                                            |
| `vault.json`, `vault.key` | The encrypted credential vault.                                                                                      |
| `shared/<workspaceId>/`   | The layer agents in one folder share — **outside the jail**, so `write` cannot rewrite what an agent is told.        |
| `policy/environments/`    | Environment definitions. Outside every workspace, so injection cannot edit the policy the agent runs under.          |
| `runs/<containerId>/`     | Sandbox command transcripts. Outside every workspace — a symlink-planting escape was demonstrated before this moved. |
| `extensions/<id>/`        | Installed extensions. Approved by a digest over every byte, so state is written elsewhere.                           |
| `extension-data/<id>/`    | What an extension writes at runtime — a sibling of its install directory, never a child.                             |
| `logs/`                   | —                                                                                                                    |

And under the workspaces folder:

| Path       | Contents                                                              |
| ---------- | --------------------------------------------------------------------- |
| `default/` | The workspace every install has, and the one a session falls back to. |
| `<id>/`    | One folder per registered workspace, each a jail root of its own.     |

### The database

SQLite, compiled into the binary through `rusqlite`'s bundled amalgamation — no
prebuilds, no shared library to find, no compiler on the install path. That argument used
to come with an asterisk: `node:sqlite` was unflagged only in Node 22.13, so the
no-prebuilds claim was bought with a Node floor an operator had to meet. A single
executable has no floor at all, so what is left is the claim without the asterisk.

One `Connection` is shared by every store, behind a re-entrant lock, so all writes land in
one WAL and a store method that opens a transaction and then calls another store's method
cannot deadlock on itself. Every table is `STRICT`.

| Table                                            | Holds                                                             |
| ------------------------------------------------ | ----------------------------------------------------------------- |
| `sessions`                                       | Key, title, origin, agent, workspace, metadata, sequence counters |
| `messages`                                       | Append-only, `(session_key, seq)` unique, cascade-deleted         |
| `turn_stats`                                     | Per turn: model, provider, iterations, stop reason, token counts  |
| `workspaces`                                     | Id, name, timestamps, the default flag, metadata. No path column. |
| `auth_secrets`, `auth_sessions`, `auth_throttle` | Password, username, setup code, sessions, throttle counters       |
| `notifications`                                  | The bell and the archive, the newest 1,000                        |
| `extension_approvals`                            | The sha256 over every byte of each approved extension directory   |
| `automation_jobs`                                | Schedule and payload as JSON, plus the indexed `next_run_at_ms`   |
| `automation_runs`                                | One row per execution: status, output, warnings, session key      |

`seq` is both the ordering and the pagination cursor. Timestamps are not usable for
either, because a turn writing parallel tool results collides on them.

`sessions.origin` is `web`, `cli`, `telegram`, `automation`, `subagent`, or an extension id.
Session listing returns every origin unless a caller excludes one by name, and the sidebar
excludes `subagent`. Neither a subagent's nor a scheduled run's row is a conversation
someone had: each is one turn, started by a model. Run history trimming deletes the
sessions the scheduler minted, which is what keeps a job on a five-minute interval from
leaving about 105,000 of them a year.

A job's `schedule` and `payload` are JSON columns rather than a flat set of nullable ones.
They are discriminated unions, and the union exists precisely so `{kind: 'cron', atMs: 5}`
cannot be represented; spreading them into columns would rebuild that. `state` _is_
decomposed, because `next_run_at_ms` has to be indexable for the timer's due query. Run
history is trimmed per job rather than globally — one shared ceiling would let a busy job's
afternoon evict a nightly job's whole year.
