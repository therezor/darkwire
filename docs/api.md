# API

REST and WebSocket on the same port as the UI. Default `http://127.0.0.1:3000`.

Every schema in this document exists twice: as a Zod object in `@darkwire/protocol`,
which is what the browser parses, and as the Rust type the server validates against. The
**OpenAPI 3.1 document is generated from the server's own route manifest and those Rust
types** — served at `/api/openapi.json` — rather than written by hand, because a document
with a source of its own is how a generated document starts lying.

Two gates keep the three honest. A test reflects over the Zod schema modules and fails if
an exported schema was not registered, so nothing can be added to the wire without
appearing in the description. And a per-schema drift test generates the Rust side of each
name and compares it against what the Zod side dumped, after normalising away the
spellings the two generators differ on for no reason — so a field, a bound, a default or
a variant that one side has and the other does not fails CI.

## Authentication

`POST /api/auth/login` with a username and password sets an `httpOnly; SameSite=Strict`
cookie named `darkwire_session`. There is **no token in the response body**.

A `Bearer` header is also accepted and wins over the cookie, for scripts. Browser clients
should send `credentials: 'same-origin'` and nothing else.

Three auth classes appear in the tables below:

| Class      | Means                                                                               |
| ---------- | ----------------------------------------------------------------------------------- |
| `public`   | No credential.                                                                      |
| `required` | Cookie or bearer, or the [trusted local client](configuration.md#serverlocaltrust). |
| `signed`   | An HMAC-signed, expiring URL rather than a session — for `<img>`.                   |

Errors are always `{ "error": { "code", "message", "details?" } }` with `code` drawn from
a fixed list: `unauthorized`, `bad_request`, `not_found`, `rate_limited`,
`provider_error`, `tool_error`, `config_invalid`, `not_configured`, `session_busy`,
`internal`.

Listing endpoints use cursor pagination, never offset.

## REST

### System

| Method | Path                | Auth       |
| ------ | ------------------- | ---------- |
| GET    | `/api/health`       | `public`   |
| GET    | `/api/status`       | `required` |
| GET    | `/api/openapi.json` | `required` |

### Auth and first-run setup

| Method | Path                  | Auth       | Notes                                                               |
| ------ | --------------------- | ---------- | ------------------------------------------------------------------- |
| POST   | `/api/auth/login`     | `public`   | Rate limited, and throttled in two scopes.                          |
| POST   | `/api/auth/logout`    | `required` |                                                                     |
| GET    | `/api/auth/me`        | `required` | `trusted: true` and `hasPassword` for the trusted local client.     |
| GET    | `/api/setup`          | `public`   | Whether the install is claimed. Never for the trusted local client. |
| POST   | `/api/setup/claim`    | `public`   | Takes the one-time console code.                                    |
| POST   | `/api/setup/password` | `required` | The wizard's first password and every later rotation.               |

Passwords are at least 12 characters. The username defaults to `darkwire`, is lower-cased by
the schema, and changing either revokes every other session.

### Settings

| Method | Path                        | Auth       | Notes                                                                                        |
| ------ | --------------------------- | ---------- | -------------------------------------------------------------------------------------------- |
| GET    | `/api/settings`             | `required` | Credentials never appear — only a `credentialsPresent` boolean per instance.                 |
| PATCH  | `/api/settings`             | `required` | Deep-partial. Also carries `renameAgents`. See [patch semantics](configuration.md#patching). |
| PUT    | `/api/settings/credentials` | `required` | **Write-only.** Nothing reads a key back out.                                                |
| POST   | `/api/settings/reload`      | `required` | Re-reads `config.yaml` from disk.                                                            |
| GET    | `/api/settings/schema`      | `required` | One subtree of a settings schema, annotated for a form. See below.                           |

`GET /api/settings/schema?of=&path=` answers `{ of, path, schema }`: the JSON Schema of the
settings tree (`of=config`, the default), a new automation job (`automationJob`) or an
environment definition (`environment`), at a JSON Pointer `path`. Every subschema is inline.
A map key or an array index in the path stands for any, so `/agents/list/x` is an agent
entry whether or not `x` exists. A path the schema does not reach is a 404.

`x-darkwire-*` keys annotate a node for a client that builds its form from the schema:

| Key                       | Meaning                                                                                                                                                                   |
| ------------------------- | ------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `x-darkwire-label`        | The `web.json` key the web labels the field with.                                                                                                                         |
| `x-darkwire-help`         | The `web.json` key of its hint.                                                                                                                                           |
| `x-darkwire-scale`        | What the label's unit is in the stored one: `1000` for a value stored in ms and labelled in seconds, `1024` for bytes labelled in KB, `60000` for ms labelled in minutes. |
| `x-darkwire-multiline`    | Text that runs to many lines, such as a prompt: an editor, not a one-line field.                                                                                          |
| `x-darkwire-instant`      | A time stored in epoch ms: shown and typed as a date and time in the install's `ui.timezone`.                                                                             |
| `x-darkwire-options`      | Where its choices come from: `agents`, `providers`, `models`, `tools`, `environments`, `workspaces`, `timezones` or `locales`.                                            |
| `x-darkwire-patch`        | `replace`: a patch sends this node whole. See [patching](configuration.md#patching).                                                                                      |
| `x-darkwire-null-deletes` | On a map: `null` for a key deletes that entry.                                                                                                                            |
| `x-darkwire-secret`       | The credential this node stands for, `{ namespace, key? }`. Absent `key` is the node's map key. Written through `PUT /api/settings/credentials`.                          |

### Providers and models

| Method | Path                  | Auth       | Notes                                    |
| ------ | --------------------- | ---------- | ---------------------------------------- |
| GET    | `/api/providers`      | `required` | Registry types and configured instances. |
| POST   | `/api/providers/test` | `required` | Checks an endpoint before it is saved.   |
| GET    | `/api/models`         | `required` | Per instance.                            |
| POST   | `/api/models/refresh` | `required` | Re-fetches the catalogue.                |

### Sessions

| Method               | Path                               | Auth       | Notes                                                                                       |
| -------------------- | ---------------------------------- | ---------- | ------------------------------------------------------------------------------------------- |
| GET / POST           | `/api/sessions`                    | `required` | Lists every origin. `origin` narrows to one, `excludeOrigin` drops one, `workspace` scopes. |
| GET / PATCH / DELETE | `/api/sessions/:key`               | `required` | `PATCH` renames, or moves the session to another agent or workspace.                        |
| GET / DELETE         | `/api/sessions/:key/messages`      | `required` | [The transcript](#the-transcript). `order=desc` reads from the end.                         |
| GET                  | `/api/sessions/:key/context`       | `required` | What would be sent to the model, and the token breakdown. `?summary=true`: totals only.     |
| GET                  | `/api/sessions/:key/turns`         | `required` | Per-turn stats: model, provider, iterations, stop reason, tokens. `turnId` reads one turn.  |
| GET                  | `/api/sessions/:key/calls/:callId` | `required` | [One tool call](#one-tool-call), whole or a slice at a time.                                |
| GET                  | `/api/sessions/:key/messages/:seq` | `required` | One row, or a slice of one string in it. [The transcript](#the-transcript).                 |
| GET / DELETE         | `/api/sessions/:key/tasks`         | `required` | The plan the session is running on, as the `todo` tool left it. `DELETE` empties it.        |
| POST                 | `/api/sessions/:key/branch`        | `required` | Forks the session at a message. While a turn runs, only up to its last finished step.       |

#### The transcript

`GET /api/sessions/:key/messages` pages oldest first, with `limit` and `cursor`. With
`order=desc` it pages newest first from the end, so a client can open a long conversation
at its last screen and read back from there. A cursor belongs to the order it was issued
for, and one sent with the other order is a `400`.

Two parameters make the rows smaller, for a client with little memory:

- `clip=N` clips each string longer than `N` UTF-16 units, as a socket's `clipChars` does,
  and lists each cut in the row's `clipped`. A clipped tool row comes out of the nonce
  envelope first, so its `chars` is the length of the result itself.
- `reasoning=false` leaves out an assistant row's `reasoning` and lists it in `clipped`,
  with its length, at `/message/reasoning`. `reasoningMs` stays.

`GET /api/sessions/:key/messages/:seq` answers with one row, and is the way back to what
was cut. `path` takes a `clipped` entry's path as it is, and `offset`, `limit` and `clip`
work as they do for [one tool call](#one-tool-call). A string's `total` equals the
`chars` its clip reported.

#### One tool call

`GET /api/sessions/:key/calls/:callId?turnId=` answers with one part of one call, whole.
It finds a call before it is stored: in the approval prompt that parked it, in the
running turn, or in the frames kept after it, then in storage.

| Parameter | Does                                                                                    |
| --------- | --------------------------------------------------------------------------------------- |
| `turnId`  | Required. The turn the call ran in. For a subagent's call, the subagent's own turn      |
| `part`    | `args` (the default) or `result`                                                        |
| `scope`   | The subagent session the call ran in. Absent for the conversation's own                 |
| `step`    | Which call under this id, counted from 0 in the turn. Absent is the last                |
| `path`    | A JSON Pointer into the args, a frame's `clipped` path less `/args`. Empty for a result |
| `offset`  | Where a string's slice starts, in UTF-16 units                                          |
| `limit`   | How long a string's slice may be, at most 1,048,576. Absent is the rest of it           |
| `clip`    | Clips each string in an answer that is not one string                                   |

When `path` names a string, the answer is a slice of it: `value`, `total`, `offset`, and
`nextOffset` until the end. A slice never splits a character. Anything else comes back
whole in `value`. `source` says where it was found: `approval`, `turn`, `ring` or
`storage`. A result comes out of its nonce envelope.

A call is stored when its step ends. A call the server cannot find while its
conversation runs a turn may not be stored yet: the turn outgrew what the server keeps in
memory. That answer is `409 session_busy`, to ask again once the step ends. Otherwise it
is a `404`.

### Agents, tools, environments

| Method | Path                          | Auth       | Notes                                                                       |
| ------ | ----------------------------- | ---------- | --------------------------------------------------------------------------- |
| GET    | `/api/agents`                 | `required` | **Read-only.** Agents are created and edited through `PATCH /api/settings`. |
| POST   | `/api/presets/preview`        | `required` | What a [preset](presets.md) would add. Writes nothing.                      |
| GET    | `/api/tools`                  | `required` | What is registered, with source and risk band.                              |
| GET    | `/api/environments`           | `required` | Installed environment definitions, with what each one weakens.              |
| PUT    | `/api/environments/:name`     | `required` | Installs or replaces one. Answers with the whole list.                      |
| DELETE | `/api/environments/:name`     | `required` | Uninstalls one. Refused while an enabled agent names it.                    |
| GET    | `/api/sandboxes`              | `required` | Live container instances, sharing and busy state.                           |
| POST   | `/api/sandboxes`              | `required` | Start, stop, restart, or health-check an instance.                          |
| GET    | `/api/mcp`                    | `required` | Each configured MCP server's live state. See below.                         |
| GET    | `/api/extensions`             | `required` | Every discovered extension, its state and its warnings.                     |
| POST   | `/api/extensions/:id/approve` | `required` | Records the digest of the files on disk **now**.                            |
| POST   | `/api/extensions/:id/revoke`  | `required` | Drops the approval. The files stay installed.                               |
| GET    | `/api/commands`               | `required` | The slash commands extensions contribute.                                   |
| POST   | `/api/commands/:id`           | `required` | Runs one. Answers with text, not a resource key.                            |

**The two extension writes are `POST`, not a settings patch, and not idempotent.** An
approval records the digest of the bytes on disk at that moment; putting it in
`config.yaml` would make it survive an edit to the very files it was about. Nothing about
either is safe to replay across such an edit, which is what rules out `PUT`.

**The environment writes are not a settings patch.** A definition is a file in the policy
directory rather than a branch of `config.yaml`, and that directory sits outside the
workspace jail so nothing a tool can write reaches it. These two routes are the only door
the browser has into it, and every save clears the same checks a hand-written file clears.

`GET /api/mcp` is read-only: a server is created, edited and deleted through
`PATCH /api/settings`, because it is configuration. What this route
carries is what the settings tree cannot — the state a server is actually in, the reason
it is not connected, and the URL an operator must visit when it wants authorizing. A
build with no MCP client answers `{"servers": []}` rather than a 501: it has no MCP
servers, which is the question being asked.

### Files

Everything resolves inside the workspace jail.

| Method       | Path                    | Auth       | Notes                                                                  |
| ------------ | ----------------------- | ---------- | ---------------------------------------------------------------------- |
| GET / DELETE | `/api/files`            | `required` | List a directory; delete an entry.                                     |
| POST         | `/api/files/upload`     | `required` |                                                                        |
| GET / PUT    | `/api/files/text`       | `required` | `PUT` takes `expectedModifiedAtMs` and refuses a stale write.          |
| POST         | `/api/files/directory`  | `required` |                                                                        |
| POST         | `/api/files/move`       | `required` | Rename and move.                                                       |
| POST         | `/api/files/signed-url` | `required` | Mints a short-lived media URL.                                         |
| GET          | `/api/media/:token`     | `signed`   | Serves the bytes. No session needed, expires by default in 10 minutes. |

### Workspaces

| Method         | Path                                | Auth       | Notes                                                    |
| -------------- | ----------------------------------- | ---------- | -------------------------------------------------------- |
| GET / POST     | `/api/workspaces`                   | `required` |                                                          |
| PATCH / DELETE | `/api/workspaces/:id`               | `required` | `PATCH` can rename the label or move the folder on disk. |
| POST           | `/api/workspaces/:id/sessions/move` | `required` | Moves sessions between workspaces.                       |

### Notifications

| Method | Path                          | Auth       |
| ------ | ----------------------------- | ---------- |
| GET    | `/api/notifications`          | `required` |
| POST   | `/api/notifications/read`     | `required` |
| POST   | `/api/notifications/:id/read` | `required` |
| DELETE | `/api/notifications/:id`      | `required` |
| DELETE | `/api/notifications`          | `required` |

### Automation

| Method | Path                            | Auth       | Notes                                            |
| ------ | ------------------------------- | ---------- | ------------------------------------------------ |
| GET    | `/api/automation/jobs`          | `required` | Every job. Unpaged.                              |
| POST   | `/api/automation/jobs`          | `required` | 201 with the job and its computed next run.      |
| GET    | `/api/automation/jobs/:id`      | `required` | So a deep link to the editor resolves.           |
| PATCH  | `/api/automation/jobs/:id`      | `required` | Recomputes the next run when the schedule moves. |
| DELETE | `/api/automation/jobs/:id`      | `required` | Cascades to the job's run history.               |
| POST   | `/api/automation/jobs/:id/run`  | `required` | **202** with a `pending` run — see below.        |
| GET    | `/api/automation/jobs/:id/runs` | `required` | Keyset-paged, newest first. Takes `clip`.        |

`POST .../run` answers **202, not 200**. A turn takes minutes, and a handler that awaited
one would hold the request open past every timeout between the browser and the server. The
run row comes back `pending`; its result arrives later as a notification, and the client
refreshes the run list. It is also the one route where a single HTTP call starts an
unbounded agent turn, so it carries its own rate limit.

The run list takes `clip=N` as [the transcript](#the-transcript) does: each of a run's
`output`, `error`, `skipReason` and `warnings` longer than `N` UTF-16 units keeps its head
and tail, and the run lists the cut in `clipped`. Its ids are never clipped. A run's
`output` is the agent's whole answer, so a client with little memory asks for a page of
runs clipped. The rest is in the run's session when it has one, and in the list read
without `clip`.

A cron expression the scheduler cannot honour is a **422 naming the field**, not a 500:
`parse_cron` answers with a `config` error, whose default mapping is a 500 because a config error
normally means the install is broken. Here it means the operator typed something.

The route table is a manifest that the router registers _from_ and the auth-matrix test
iterates over, so a route cannot exist without a declared auth class, and a manifest entry
with no handler is a type error.

---

## WebSocket

`GET /ws`, authenticated. A plain GET without an upgrade answers `426`. Optional query
parameters `?session=` and `?agent=`, and the [view](#a-sockets-view) parameters.

`PROTOCOL_VERSION` is `2`, sent in the `connected` frame.

### Client → server

| Type               | Does                                                                                                              |
| ------------------ | ----------------------------------------------------------------------------------------------------------------- |
| `ping`             | Answered with `pong`.                                                                                             |
| `user.message`     | Starts a turn. `content` is text; files ride in `attachments`. `workspaceId` creates a session with no row there. |
| `turn.steer`       | Guidance for the running turn. Runs as the next turn if that one never reads it.                                  |
| `turn.stop`        | Aborts. With `turnId`, only that turn, and withdrawn if still queued.                                             |
| `turn.regenerate`  | Re-runs from `seq`: a question is asked again; an answer is dropped and the turn continues from before it.        |
| `user.edit`        | Rewrites a user message and re-runs from it.                                                                      |
| `session.new`      | Starts a session.                                                                                                 |
| `session.switch`   | Rebinds this socket.                                                                                              |
| `session.resume`   | `{ lastSeq, epoch? }`: attaches the socket and replays what was missed. The first frame of every socket.          |
| `tool.approve`     | Answers an approval prompt, with a scope and an optional `exec` rule to save.                                     |
| `session.compact`  | Summarises the session into a new one, with optional `instructions`. Refused while a turn runs.                   |
| `socket.configure` | Changes this socket's [view](#a-sockets-view). Names only the fields it changes.                                  |
| `job.stop`         | Stops a background job this session started, by the `id` `session.status` lists.                                  |

### Server → client

Turn events: `turn.start` · `assistant.delta` · `reasoning.delta` · `tool.call` ·
`tool.progress` · `tool.result` · `tool.approvalRequest` · `notice` · `step.end` ·
`turn.end` · `subagent.event`

`step.end` closes one step: a model call and the tools it asked for. It goes out once the
step's rows are written, with their `firstSeq` and `lastSeq`, the step's `stats` (usage,
model, elapsed, generation time, first token), `createdAtMs` and `turnElapsedMs`. The
same `stats` are stored on the step's assistant row, and `createdAtMs` is that row's own,
so a reloaded transcript reads the same figures. A
call that wrote no row carries its figures onto the next one, so the steps of a turn
always add up to the turn. Only the root loop's steps reach the socket: a subagent's
seqs address its own session.

`tool.approvalRequest` carries `command` for a call to `exec`: the argv, whether it is a
shell, and the rule that decided it. A
`tool.approve` with a `rule` saves that rule on the agent before releasing the call. A
rule the server refuses comes back as an `error` carrying the `callId`, and the call stays
parked for another answer. See [Tools & permissions](tools.md#answering).

Session and connection: `connected` · `pong` · `error` · `message.ack` ·
`message.queued` · `context.usage` · `session.status` · `session.reset` ·
`session.replay` · `session.truncated` · `session.compacted` · `notification` ·
`approvals.pending` · `tools.changed` · `steer` · `socket.synced`

`approvals.pending` lists every tool call waiting for an answer, in every session:
`sessionKey` (the conversation, also for a subagent's call), `callId`, the tool's `name`
and `expiresAtMs`. Each frame is the whole list. It goes to every tab when a call is
parked, answered, expires or is cancelled, and to a tab when it attaches, after any
replay. A fresh tab is sent it only when the list is not empty.

`session.compacted` says the conversation carries on in `continuedKey`. It is sequenced on
the old session, so a tab that was away learns of it from the replay. By the time it
arrives the server has moved every connection on the old session to the new one.

`steer` comes from the loop, once it has written the guidance into the turn, so it
carries the `turnId` that read it and the sender's `clientMessageId`. A `turn.steer` the
running turn never reads is not echoed at all: it is acked as an ordinary message under
the same `clientMessageId` and runs as the next turn.

`context.usage` is filed here rather than with the turn events on purpose. It is emitted
at the end of every tool iteration and reports what the _next_ request would cost:
`estimatedTokens`, `contextWindowTokens`, `measured` and the same `breakdown`
`GET /api/sessions/:key/context` returns, from the same measurement. That prices the
encoded request rather than the stored records, so a field the wire never carries (an
assistant's `reasoning`, a tool's `risk`) is neither sent in that response nor counted in
the breakdown. `measured` is true when the figures are scaled by the provider's count of
an earlier request on the same model (`StepStats.calibration` on the newest assistant
row), and false for a character estimate. It carries no
`turnId`, because it describes the conversation rather than the turn that grew it, and it
is emitted by the root loop only: a subagent's window belongs to the child's session, and
reporting it would move a meter that is describing somebody else's history.

### Sequencing and replay

Every session-scoped server event carries a monotonic `seq`. A socket that names its
session opens with `session.resume { lastSeq }`, and the server attaches it by that frame:
it picks the frames to replay and queues them under the same lock that attaches the
socket, so no live frame can arrive ahead of the ones it missed. `lastSeq` is the last
frame the page applied: a reconnect asks for its gap, and a page with nothing on screen,
a fresh tab, a reload or a switch, asks with `0`.

`connected`, `pong` and `error` are the only unsequenced frames; they are addressed to one
client rather than to the session.

A seq counts within one **epoch**: the life of the session's state in this server. A
restart, or a session evicted and opened again, starts a new epoch and counts from 0
again. `connected`, `session.replay` and `socket.synced` carry the current `epoch`. A
client sends the one its cursor came from on `session.resume`, and a resume from another
epoch is answered `complete: false`, whatever the numbers say. A resume with no `epoch`
is taken at its word.

A socket that joins a session while a turn runs also gets that session's `session.status`,
stamped with the current `seq` rather than a new one, so a fresh tab offers Stop.
`connected` and `session.status` leave `workspaceId` out for a session that has no row
yet: it is in no workspace until its first message, and a client keeps its own choice
until then.

The answer is always a `session.replay` first, and it takes one of three shapes:

- **Covered by the ring** (a per-session buffer of 512 frames): `complete: true`, and the
  frames after `lastSeq` follow.
- **A fresh attach, or a gap past the ring, with a turn running**: `complete: false` and
  `resumingTurnId`, followed by that turn's own frames, in full. The server keeps the
  running turn whole from its `turn.start` (up to 16 MiB by default; adjacent deltas of one part are
  merged as they are kept, so length costs little and tool output is what spends it).
  Storage cannot describe a turn that has not finished; these frames can, including every
  nested `subagent.event`. The client drops whatever it held for that turn and rebuilds it
  from them.
- **Anything else**: `complete: false` and nothing after it.

On `complete: false` the client keeps only what storage cannot describe, an unfinished turn
and a pending bubble, and fetches the stored history to merge underneath. Dropping the
finished items is what keeps a `/clear` or an edit made while the page was away from
coming back. **512 frames is not many** (every nested delta of a delegation is one), so
the second shape is the ordinary outcome of reloading during a subagent. A turn whose log
outgrew its budget is not replayed, since a half-log would render a turn that began in the
middle; the page picks it up from the moment it attached, and refetches storage's whole
copy when the turn ends.

A client is still expected to render a `subagent.event` whose delegating `tool.call` it
never saw: the wrapper carries `agentId` and `label` so the card can name itself, and that
is what the fallback path leaves it with.

**The server emits deltas and the client accumulates.** The server never holds a second
copy of the answer text.

### A socket's view

A small client can ask for fewer and smaller frames. The view is set on the upgrade, as
query parameters, because a socket that names no session is attached before it sends
anything. Every field defaults to what a browser is sent, and a browser names none.

| Parameter    | Default | Does                                                                                 |
| ------------ | ------- | ------------------------------------------------------------------------------------ |
| `clipChars`  | `0`     | Clips each string past this many UTF-16 units. `0` is off; below 256 counts as 256   |
| `coalesceMs` | `0`     | Merges a run of deltas into one frame per window, at most 2,000 ms                   |
| `reasoning`  | `true`  | `false` leaves out `reasoning.delta`, a subagent's included                          |
| `subagents`  | `full`  | `summary` leaves out a subagent's deltas, and keeps its calls, results and approvals |
| `background` | `false` | `true` sends only frames that change state: no deltas, calls, results or progress    |
| `elideTools` | `false` | `true` sends `tools.changed` with an empty `tools` and `elided: true`                |

`connected` echoes the view the server accepted as `view`, after clamping. A client that
named one and finds no `view` there is on a server that ignored it.

**Clipping keeps the frame's shape.** A long string keeps its head and tail around the
same `… [K characters truncated] …` marker a tool result uses, and an object keeps every
key. The frame gains `clipped: [{ path, chars }]`, one JSON Pointer per string cut and its
length before the cut. A path into `argumentsJson` continues into the JSON that string
holds. It covers `tool.call`, `tool.approvalRequest`, `tool.result`, `turn.start`'s
`posted`, `steer`, `notification` bodies, the rows of `session.truncated` and the same
frames nested in a `subagent.event`. A stored tool row comes out of its nonce envelope
before it is clipped. An approval's `command` is never clipped, since it is
what the user approves. `clipped` is not `truncated`: truncated means the model saw the
cut too.

**A view never renumbers.** Each frame a socket is sent carries the seq the browser's copy
has, and a merged delta carries the last seq it covers. A run never merges across a frame
that was sent between its parts. So a socket's seqs are a subsequence of the session's,
and a cursor taken from them is a true cursor.

**Background state.** In background a socket is still sent `connected`, `pong`, `error`,
`message.ack`, `message.queued`, `steer`, `notice`, `turn.start`, `turn.end`, `step.end`,
`context.usage`, every `session.*` frame, `notification`, `approvals.pending`,
`tools.changed`, `tool.approvalRequest`, `socket.synced`, and a subagent's approval,
notice or error. It is not sent `assistant.delta`, `reasoning.delta`, `tool.call`,
`tool.progress`, `tool.result` or any other subagent frame. A resume from such a socket
counts as complete when only frames its view leaves out have fallen out of the ring.

`socket.configure` changes the view at a point in the stream. The server answers
`socket.synced { seq, sessionKey, epoch, view }`: every frame after `seq` follows the new
view. Leaving background is `socket.configure { background: false }`, then
`session.resume { lastSeq: 0 }`, which rebuilds a running turn from its log.

**The cursor rule.** A client advances its cursor on the frames it applies and on
`socket.synced`, not on `session.replay` or the status a greeting carries. A cursor is
good only under the view it was taken with: after a stretch in background, resume with
`lastSeq: 0`.

A socket with a view is sent a `session.status` or `approvals.pending` only when it
differs from the last one it was sent, until it resumes or switches session.

### Concurrency and backpressure

One session runs one turn at a time; further messages queue FIFO up to 8, and past that
the client gets `session_busy` rather than a silent drop. A steer the turn has not read yet
counts against the same 8. The refusal carries the message's `clientMessageId`, so the
sender knows which message was not taken and stops waiting for its ack.

The server reads at most 16 frames ahead of the hub per socket, each at most 8 MiB; past
that it stops reading and TCP pushes back on the sender. A socket that buffers more than
4 MiB of live frames (by default) is closed with code 1013. A client that cannot keep up is better told
than starved.
A resume's replay is counted against a budget of its own, room for one whole replay: twice
the turn log's size, plus the live budget. Both are set under
[`server.hub`](configuration.md#serverhub). Counting it
against the live budget closed the socket on any replay larger than 4 MiB, which the
client's next resume asked for again. A client that resumes over and over without reading
still reaches the cap and is closed with 1013.

A socket whose login is revoked is closed with code 4401 (`CLOSE_SIGNED_OUT`), after a
logout or a password change. The web client does not redial on 4401. It shows the login
overlay and dials again once someone signs in. A password change keeps the caller's own
sockets open, because they move to the session the change issues. With authentication
off no socket carries a login, so none is closed this way.

An agent event and a sequence number are the whole of a server message, which is what lets
the CLI, the browser and a channel consume identical events.
