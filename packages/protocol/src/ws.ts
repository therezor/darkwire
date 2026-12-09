/**
 * The WebSocket protocol.
 *
 * Both directions are discriminated unions on `type`, so a handler is an
 * exhaustive switch and adding a message without handling it is a type error.
 * Event names are spelled out rather than abbreviated: a wire format that
 * re-derives shapes from single-letter keys inline saves bytes that the
 * WebSocket layer's compression would have saved anyway, and costs the
 * discriminator.
 *
 * ## Sequencing
 *
 * Every server event that belongs to a turn carries a monotonic `seq`, unique
 * per session and never reused. A reconnecting tab sends
 * `session.resume { lastSeq }` and the server replays everything after it from
 * the ring buffer, so a page refresh mid-stream
 * rebuilds the in-flight turn instead of losing it. Session-scoped rather than
 * turn-scoped because the client needs one cursor, not one per turn.
 *
 * Connection-level events (`connected`, `pong`, `error`) carry no `seq` — they
 * are not part of any session's replayable history.
 *
 * ## Who accumulates
 *
 * The server emits deltas and the client accumulates them. The server never
 * holds a running copy of the response text, because a server-side buffer that
 * has to be reset at the right moment makes the server stateful about what each
 * client has rendered. The only server-side state is the replay buffer, which is
 * append-only.
 */

import { z } from 'zod';

import {
  ApprovalScopeSchema,
  CommandPolicySchema,
  ExecRuleSchema,
  ToolDefinitionSchema,
  ToolRiskSchema,
} from './tools.js';
import {
  ClipSchema,
  DeliveredSchema,
  FilePartSchema,
  ImagePartSchema,
  StepStatsSchema,
  StopReasonSchema,
  StoredMessageSchema,
  UsageSchema,
} from './messages.js';

/** Version of the wire protocol. Bumped on any breaking envelope change. */
export const PROTOCOL_VERSION = 2 as const;

/**
 * The close code for a socket whose login was revoked.
 *
 * In the 4000 range, which RFC 6455 leaves to applications. The client reads
 * it as "sign in again" rather than as a drop to reconnect from.
 */
export const CLOSE_SIGNED_OUT = 4401;

/**
 * The largest frame the server reads, in bytes of UTF-8. A larger one closes
 * the socket. The server's `MAX_FRAME_BYTES` in `routes/ws.rs` is the same
 * number.
 */
export const MAX_CLIENT_FRAME_BYTES = 8 * 1024 * 1024;

// Client → server

/**
 * An upload attached to a message: a file in the workspace, named by its path.
 *
 * The path, and only the path. Accepting "signed URL *or* workspace-relative
 * path" is the ambiguity that breaks attachments: the web sends a signed URL,
 * the server puts it where a provider would try to fetch it, and
 * `/api/media/<token>` means nothing outside this origin — and expires ten
 * minutes later even here. A path is stable, resolvable by the file tools, and
 * signable on demand when a browser needs to draw it.
 */
export const AttachmentSchema = z.object({
  mimeType: z.string().min(1),
  /** Workspace-relative, as returned by `POST /api/files/upload`. */
  path: z.string().min(1),
  name: z.string().optional(),
  sizeBytes: z.number().int().nonnegative().optional(),
});
export type Attachment = z.infer<typeof AttachmentSchema>;

/**
 * The most files one message may carry.
 *
 * A bound on the *count*, which the upload route's byte limit is not: every
 * attachment is read and inlined into the provider request on every iteration
 * of the turn, so a frame naming one small image a few thousand times costs
 * nothing to send and expands to thousands of base64 blocks in one body. Twenty
 * is far past what a person attaches to a message and far short of what hurts.
 */
export const MAX_ATTACHMENTS = 20;

const AttachmentsSchema = z
  .array(AttachmentSchema)
  .max(MAX_ATTACHMENTS)
  .default([]);

export const PingMessageSchema = z.object({
  type: z.literal('ping'),
});

export const UserMessageRequestSchema = z.object({
  type: z.literal('user.message'),
  sessionKey: z.string().min(1),
  content: z.string(),
  attachments: AttachmentsSchema,
  agentId: z.string().optional(),
  /**
   * The workspace to create the session in, for a session that does not have
   * one yet. A session that exists keeps its own.
   */
  workspaceId: z.string().min(1).optional(),
  /**
   * Client-generated idempotency key. Lets a retry after a dropped socket avoid
   * appending the same user turn twice.
   */
  clientMessageId: z.string().optional(),
});

/**
 * Stop the in-flight turn. Threads through to the single cancellation token that
 * reaches the provider fetch, the running tool and the child process. One
 * cancellation mechanism, so there is no path where the loop stops but the
 * `exec` child keeps running.
 */
export const StopTurnMessageSchema = z.object({
  type: z.literal('turn.stop'),
  sessionKey: z.string().min(1),
  /**
   * The turn to stop. A running turn with another id is left alone, and a
   * queued one with this id is withdrawn. Absent stops whatever is running.
   */
  turnId: z.string().min(1).optional(),
});

export const NewSessionMessageSchema = z.object({
  type: z.literal('session.new'),
  /** Server generates one when absent. */
  sessionKey: z.string().optional(),
  /**
   * Which workspace to create the conversation in. Defaults to `default`.
   *
   * Only ever *creates*: a session that already exists keeps the workspace it
   * was born in, whatever this says.
   */
  workspaceId: z.string().min(1).optional(),
  agentId: z.string().optional(),
});

/**
 * Deliberately carries no workspace.
 *
 * Switching to an existing session moves you to *its* workspace, and the hub
 * reports which one on the `session.status` that follows. Letting a client name
 * one here would let the UI's idea of the current workspace and the session's
 * own disagree, with the files on screen belonging to neither.
 */
export const SwitchSessionMessageSchema = z.object({
  type: z.literal('session.switch'),
  sessionKey: z.string().min(1),
});

/** Reconnect handshake: replay everything after `lastSeq`. */
export const ResumeSessionMessageSchema = z.object({
  type: z.literal('session.resume'),
  sessionKey: z.string().min(1),
  lastSeq: z.number().int().nonnegative(),
  /**
   * The epoch `lastSeq` was counted in, from `connected`, `session.replay` or
   * `socket.synced`. A server that has since rebuilt the session's state counts
   * from zero again, so a different epoch is a gap whatever the numbers say.
   */
  epoch: z.string().min(1).optional(),
});

/** The longest `clipChars` a socket may ask for. */
export const MAX_CLIP_CHARS = 1_048_576;

/** The longest coalescing window a socket may ask for, in milliseconds. */
export const MAX_COALESCE_MS = 2_000;

/** How a socket is sent a subagent's run. */
export const SubagentViewSchema = z.enum([
  /** Every event, deltas included. */
  'full',
  /** Its turn, tool calls, results, approvals and errors; no deltas. */
  'summary',
]);
export type SubagentView = z.infer<typeof SubagentViewSchema>;

/**
 * What one socket is sent, for a client with little memory or a slow link.
 *
 * Set on the upgrade (`/ws?clipChars=…`) and changed with `socket.configure`.
 * Every field defaults to what a browser gets, and a socket that names none
 * is sent exactly what a browser is. A view never renumbers: the frames a
 * socket gets are a subset of the session's, under their own `seq`.
 */
export const SocketViewSchema = z.object({
  /**
   * Strings longer than this, in UTF-16 units, keep their head and tail and
   * are listed in the frame's `clipped`. 0 clips nothing.
   */
  clipChars: z.number().int().nonnegative().max(MAX_CLIP_CHARS).default(0),
  /** Adjacent deltas of one stream are merged for this long. 0 sends each. */
  coalesceMs: z.number().int().nonnegative().max(MAX_COALESCE_MS).default(0),
  /** Whether `reasoning.delta` is sent. */
  reasoning: z.boolean().default(true),
  subagents: SubagentViewSchema.default('full'),
  /**
   * Only what changes state: acks, turn boundaries, approvals, status, errors,
   * notifications and the `session.*` frames. For an app that is not on
   * screen. A cursor collected in the background does not account for the
   * deltas it skipped, so resume from `lastSeq: 0` after one.
   */
  background: z.boolean().default(false),
  /** `tools.changed` without its definitions; read `GET /api/tools`. */
  elideTools: z.boolean().default(false),
});
export type SocketView = z.infer<typeof SocketViewSchema>;

/**
 * Changes this socket's view. Each field present replaces the current one;
 * the rest stay. Answered with `socket.synced`.
 */
export const ConfigureSocketMessageSchema = z.object({
  type: z.literal('socket.configure'),
  clipChars: z.number().int().nonnegative().max(MAX_CLIP_CHARS).optional(),
  coalesceMs: z.number().int().nonnegative().max(MAX_COALESCE_MS).optional(),
  reasoning: z.boolean().optional(),
  subagents: SubagentViewSchema.optional(),
  background: z.boolean().optional(),
  elideTools: z.boolean().optional(),
});

/** Answer to a `tool.approvalRequest`. */
export const ToolApproveMessageSchema = z.object({
  type: z.literal('tool.approve'),
  callId: z.string().min(1),
  approved: z.boolean(),
  scope: ApprovalScopeSchema.default('once'),
  /**
   * An `exec` rule to save on the agent with this approval. The server
   * refuses one that does not cover the pending call, and the call stays
   * parked for another answer.
   */
  rule: ExecRuleSchema.optional(),
});

/**
 * Mid-turn steering. The loop reads it at the start of its next step and
 * *continues* rather than breaking, so guidance that arrives while the model is
 * composing its final answer still lands instead of being dropped.
 *
 * Never lost: a steer the running turn does not read, or one sent when no turn
 * is running, becomes the next turn instead, acked under `clientMessageId`.
 */
export const SteerMessageSchema = z.object({
  type: z.literal('turn.steer'),
  sessionKey: z.string().min(1),
  content: z.string().min(1),
  /** Echoed on the `steer` frame, or on the `message.ack` if it is queued. */
  clientMessageId: z.string().optional(),
});

/**
 * Re-run a turn, discarding the answer it produced.
 *
 * Over the socket rather than REST because it *starts a turn*, and every turn
 * goes through the hub so that the one-at-a-time rule, the FIFO queue, the
 * approval gate and the event stream all apply. A REST endpoint that started a
 * turn would be a second door into the loop, and would have to return before
 * anything it started had streamed.
 */
export const RegenerateMessageSchema = z.object({
  type: z.literal('turn.regenerate'),
  sessionKey: z.string().min(1),
  /**
   * Where to re-run from. A user message is asked again. An assistant message
   * is dropped with everything after it, and the loop continues from the
   * history before it with no new question. Absent means the most recent
   * question.
   */
  seq: z.number().int().positive().optional(),
  /**
   * Here for the same reason it is on `user.edit`: re-running deletes the
   * question and the loop writes it back, so the client has to put the bubble
   * up itself meanwhile. This is the id the `message.ack` echoes, and without it
   * that bubble has nothing to reconcile against and sits on "Sending…".
   */
  clientMessageId: z.string().optional(),
});

/**
 * Replace a message and re-run from it.
 *
 * One frame rather than a truncate call followed by `user.message`: the two
 * halves are a single user intent, and splitting them leaves a window in which
 * another tab's queued message lands in the gap between them.
 */
export const EditMessageSchema = z.object({
  type: z.literal('user.edit'),
  sessionKey: z.string().min(1),
  /** Must address a `user` message; the hub refuses anything else. */
  seq: z.number().int().positive(),
  content: z.string(),
  attachments: AttachmentsSchema,
  agentId: z.string().optional(),
  clientMessageId: z.string().optional(),
});

/**
 * Summarise the conversation into a new session that opens with the summary.
 *
 * Refused while a turn runs or waits. Every tab on the session follows it to
 * the new one, which is announced by `session.compacted`.
 */
export const CompactSessionMessageSchema = z.object({
  type: z.literal('session.compact'),
  sessionKey: z.string().min(1),
  /** What the summary should keep or leave out, in the user's words. */
  instructions: z.string().optional(),
});

/** Stop a background job this session started. */
export const StopJobMessageSchema = z.object({
  type: z.literal('job.stop'),
  sessionKey: z.string().min(1),
  /** The job, as `session.status` lists it. */
  id: z.string().min(1),
});

export const ClientMessageSchema = z.discriminatedUnion('type', [
  PingMessageSchema,
  UserMessageRequestSchema,
  RegenerateMessageSchema,
  EditMessageSchema,
  StopTurnMessageSchema,
  NewSessionMessageSchema,
  SwitchSessionMessageSchema,
  ResumeSessionMessageSchema,
  ToolApproveMessageSchema,
  SteerMessageSchema,
  CompactSessionMessageSchema,
  StopJobMessageSchema,
  ConfigureSocketMessageSchema,
]);
export type ClientMessage = z.infer<typeof ClientMessageSchema>;

// Server → client

/** Sequence number carried by every session-scoped server event. */
const seq = z.number().int().nonnegative();

export const ConnectedEventSchema = z.object({
  type: z.literal('connected'),
  protocolVersion: z.literal(PROTOCOL_VERSION),
  sessionKey: z.string(),
  serverTimeMs: z.number().int().nonnegative(),
  /** Last `seq` the server has emitted, so a fresh client knows where it is. */
  lastSeq: seq,
  /** What `lastSeq` is counted in. See `session.resume`. */
  epoch: z.string().min(1),
  /**
   * The workspace this connection landed in.
   *
   * Here so a reconnecting tab — or one opening a link to someone else's
   * session — learns which workspace it is looking at without a REST round
   * trip, and can move its own switcher to match. Absent for a session with no
   * row yet: it is in no workspace until its first message, and the switcher
   * keeps the user's own choice.
   */
  workspaceId: z.string().min(1).optional(),
  /** The view this socket was given, when it asked for one. */
  view: SocketViewSchema.optional(),
});

export const PongEventSchema = z.object({
  type: z.literal('pong'),
  serverTimeMs: z.number().int().nonnegative(),
});

/**
 * Typed error codes, never substring-sniffed. Deriving a code by searching
 * response *content* for "429" or "overloaded" means a model that legitimately
 * writes about rate limiting triggers a retry.
 */
export const ErrorCodeSchema = z.enum([
  'unauthorized',
  'bad_request',
  'not_found',
  'rate_limited',
  'provider_error',
  'tool_error',
  'config_invalid',
  /**
   * No provider and model are configured, so no turn can run.
   *
   * Distinct from `config_invalid`: nothing is wrong with the settings, they
   * are merely incomplete, and the client's response is to offer setup rather
   * than to report a fault. Every other route works in this state.
   */
  'not_configured',
  'session_busy',
  'internal',
]);
export type ErrorCode = z.infer<typeof ErrorCodeSchema>;

export const ErrorEventSchema = z.object({
  type: z.literal('error'),
  code: ErrorCodeSchema,
  message: z.string(),
  retryable: z.boolean().default(false),
  /** Present when the error is scoped to a turn rather than the connection. */
  turnId: z.string().optional(),
  /** Present when the error answers a `tool.approve` for this call. */
  callId: z.string().optional(),
  /**
   * Present when the error refuses a message this client sent, under the id it
   * sent it with. The message was not taken, so nothing will ack it.
   */
  clientMessageId: z.string().optional(),
});

export const MessageAckEventSchema = z.object({
  type: z.literal('message.ack'),
  seq,
  sessionKey: z.string().min(1),
  messageId: z.string().min(1),
  clientMessageId: z.string().optional(),
});

/** The session was mid-turn; the message runs when the current one finishes. */
export const MessageQueuedEventSchema = z.object({
  type: z.literal('message.queued'),
  seq,
  sessionKey: z.string().min(1),
  queueDepth: z.number().int().positive(),
});

/** A result the server posted, as the turn it opened reports it. */
export const PostedSchema = z.object({
  text: z.string(),
  from: DeliveredSchema,
});
export type Posted = z.infer<typeof PostedSchema>;

export const TurnStartEventSchema = z.object({
  type: z.literal('turn.start'),
  seq,
  sessionKey: z.string().min(1),
  turnId: z.string().min(1),
  /**
   * The `seq` of the user message that started this turn.
   *
   * Also on `turn.end`, and reported *here* because a turn that fails never
   * reaches its end. Without it a failed turn had no storage address, so the
   * client could offer no way to re-run it — the failure line said "sending the
   * message again may work" and gave the reader nothing to press. Known by the
   * time this event is emitted, since the user message is appended first.
   */
  firstSeq: z.number().int().positive().optional(),
  /**
   * Which agent is running the turn.
   *
   * Reported per turn rather than looked up from the session, for the same
   * reason `model` and `provider` are: a session can be moved to another agent,
   * and a transcript that relabelled its history would be describing turns that
   * never happened.
   */
  agentId: z.string(),
  model: z.string(),
  provider: z.string(),
  /**
   * The result that opened this turn, when the server posted it. Every other
   * turn's question is drawn by the tab that asked it.
   */
  posted: PostedSchema.optional(),
  /** Strings shortened for this socket. See `SocketView.clipChars`. */
  clipped: z.array(ClipSchema).optional(),
});

/** A chunk of the assistant's answer. Clients append; the server never resends. */
export const AssistantDeltaEventSchema = z.object({
  type: z.literal('assistant.delta'),
  seq,
  turnId: z.string().min(1),
  text: z.string(),
});

/** Reasoning/thinking stream, rendered in its own collapsible block. */
export const ReasoningDeltaEventSchema = z.object({
  type: z.literal('reasoning.delta'),
  seq,
  turnId: z.string().min(1),
  text: z.string(),
});

export const ToolCallEventSchema = z.object({
  type: z.literal('tool.call'),
  seq,
  turnId: z.string().min(1),
  callId: z.string().min(1),
  name: z.string().min(1),
  /** Parsed args when valid JSON; the raw string otherwise. */
  args: z.unknown(),
  risk: ToolRiskSchema,
  /** Strings shortened for this socket. See `SocketView.clipChars`. */
  clipped: z.array(ClipSchema).optional(),
});

/**
 * Liveness for a long-running tool, emitted every 15 s while it runs so the UI
 * can show that a slow `exec` hasn't hung.
 */
export const ToolProgressEventSchema = z.object({
  type: z.literal('tool.progress'),
  seq,
  turnId: z.string().min(1),
  callId: z.string().min(1),
  elapsedMs: z.number().int().nonnegative(),
  message: z.string().optional(),
});

export const ToolResultEventSchema = z.object({
  type: z.literal('tool.result'),
  seq,
  turnId: z.string().min(1),
  callId: z.string().min(1),
  ok: z.boolean(),
  content: z.string(),
  truncated: z.boolean().default(false),
  durationMs: z.number().int().nonnegative(),
  /** Strings shortened for this socket. See `SocketView.clipChars`. */
  clipped: z.array(ClipSchema).optional(),
});

/** Blocks the call until a matching `tool.approve` arrives or the policy times out. */
export const ToolApprovalRequestEventSchema = z.object({
  type: z.literal('tool.approvalRequest'),
  seq,
  turnId: z.string().min(1),
  callId: z.string().min(1),
  name: z.string().min(1),
  args: z.unknown(),
  risk: ToolRiskSchema,
  expiresAtMs: z.number().int().nonnegative(),
  /** What the command rules made of the call, for a tool that has them. */
  command: CommandPolicySchema.optional(),
  /** Strings shortened for this socket. See `SocketView.clipChars`. */
  clipped: z.array(ClipSchema).optional(),
});

/**
 * Advisory notices. `prompt_injection` is the important one: detection is
 * **non-destructive**. Replacing a matched tool result with a warning banner
 * means reading this project's own security documentation silently wipes the
 * output and leaves the model hallucinating around the hole. The content passes
 * through intact, the nonce delimiters do the actual defending, and this event
 * raises a badge in the UI.
 */
export const NoticeKindSchema = z.enum([
  'prompt_injection',
  'degraded',
  'truncated_history',
  'provider_fallback',
  'approval_denied',
  /**
   * The session is bound to an agent that no longer resolves, so the turn ran
   * on `default` instead.
   *
   * A notice rather than an error because the turn *happened*: an agent id is
   * user-authored and can be deleted at any moment, and refusing every
   * conversation that named one would make a config edit break work that has
   * nothing to do with it. The binding is deliberately left alone, so
   * re-creating the agent silently restores every conversation waiting for it —
   * which is why this repeats each turn rather than firing once.
   *
   * Worth stating plainly, because the notice is the only thing that says it:
   * `default` may allow tools the departed agent did not, so this widens what
   * the turn could do rather than narrowing it.
   */
  'agent_fallback',
  /**
   * The model called a tool on an agent whose `toolsEnabled` is off.
   *
   * Separate from `approval_denied`, which it would otherwise be filed under,
   * because nothing was denied: the agent's permission map still says `allow`
   * and would run the call the moment this agent is pointed at a model that can
   * take a tool list. What happened is that the model invented a call it was
   * never offered — the request carried no `tools` at all — so the notice is
   * about a capability, not about a decision anyone made.
   */
  'tools_disabled',
  /**
   * The model stopped at its output token limit, so the answer or a tool call
   * is cut short.
   */
  'length_cut',
  /**
   * The agent the turn runs on was deleted, switched off or stopped building
   * while the turn ran, so the turn stopped.
   */
  'agent_removed',
  /**
   * The conversation was near the end of its window, so it was summarised into
   * a new session before this message ran there.
   */
  'compacted',
]);
export type NoticeKind = z.infer<typeof NoticeKindSchema>;

export const NoticeEventSchema = z.object({
  type: z.literal('notice'),
  seq,
  kind: NoticeKindSchema,
  message: z.string(),
  turnId: z.string().optional(),
  callId: z.string().optional(),
});

export const TurnEndEventSchema = z.object({
  type: z.literal('turn.end'),
  seq,
  turnId: z.string().min(1),
  stopReason: StopReasonSchema,
  usage: UsageSchema.optional(),
  iterations: z.number().int().nonnegative().default(0),
  /**
   * Wall time from the first append to this event.
   *
   * Deliberately *not* the divisor for tokens/s. It spans
   * the model load, prompt eval, every tool call and every approval wait, and
   * dividing tokens by all of it reports a generation speed that mostly
   * measures things that were not generation. `generationMs` is the divisor;
   * this is still what a person means by "how long did that take", and
   * `turnRate` falls back to it when there is no window.
   */
  elapsedMs: z.number().int().nonnegative().optional(),
  /**
   * Time the model spent emitting tokens, summed over the requests this turn
   * made. Absent when nothing could be measured — see `turnRate`.
   */
  generationMs: z.number().int().nonnegative().optional(),
  /**
   * The completion tokens produced inside `generationMs`. Deliberately not the
   * turn's `usage.completionTokens` — see `turnRate`.
   */
  generationTokens: z.number().int().nonnegative().optional(),
  /**
   * Turn start to the first token anyone saw: the preamble, queueing, weight
   * loading and prompt eval. Measured from the turn rather than from the
   * request, so it can be read against `elapsedMs`.
   */
  firstTokenMs: z.number().int().nonnegative().optional(),
  /**
   * The `seq` of the user message that started this turn, and of the last
   * message it appended.
   *
   * `firstSeq` is what regenerate and edit address, so reporting it here is
   * what lets a message become editable the instant its turn ends — without it
   * the client would have to refetch history to learn the seq of something it
   * just watched being written.
   */
  firstSeq: z.number().int().positive().optional(),
  lastSeq: z.number().int().positive().optional(),
});

/**
 * One step of a turn was written: a model call and the tools it asked for.
 *
 * The seqs are what make a step addressable before its turn ends. Every row
 * up to `lastSeq` is committed, so a branch can be taken there while the turn
 * goes on. Emitted only after rows are written, so both are always present.
 * Absent from `NestedAgentEventSchema`: a subagent's steps belong to a session
 * nobody is reading, and its rows carry their stats regardless.
 */
export const StepEndEventSchema = z.object({
  type: z.literal('step.end'),
  seq,
  turnId: z.string().min(1),
  firstSeq: z.number().int().positive(),
  lastSeq: z.number().int().positive(),
  /** What the step cost. The same figures its assistant row stores. */
  stats: StepStatsSchema,
  /** When the step's assistant row was written. The same time the row stores. */
  createdAtMs: z.number().int().nonnegative(),
  /** Turn start to now, so a clock that was not running can catch up. */
  turnElapsedMs: z.number().int().nonnegative(),
});

/**
 * Everything a turn emits, minus the `seq` the transport owns.
 *
 * Built by omitting `seq` from the schemas above rather than by restating them,
 * so a field added to `tool.call` is a field a nested `tool.call` carries with
 * no second edit. `subagent.event` itself is **not** a member: nesting deeper
 * than one level works by forwarding, not by wrapping a wrapper — see below.
 */
export const NestedAgentEventSchema = z.discriminatedUnion('type', [
  TurnStartEventSchema.omit({ seq: true }),
  AssistantDeltaEventSchema.omit({ seq: true }),
  ReasoningDeltaEventSchema.omit({ seq: true }),
  ToolCallEventSchema.omit({ seq: true }),
  ToolProgressEventSchema.omit({ seq: true }),
  ToolResultEventSchema.omit({ seq: true }),
  ToolApprovalRequestEventSchema.omit({ seq: true }),
  NoticeEventSchema.omit({ seq: true }),
  TurnEndEventSchema.omit({ seq: true }),
  // Already unsequenced — see `UNSEQUENCED_SERVER_EVENTS`.
  ErrorEventSchema,
]);
export type NestedAgentEvent = z.infer<typeof NestedAgentEventSchema>;

/**
 * One event from a subagent's own turn, addressed to the card it belongs under.
 *
 * A wrapper rather than an optional `parentCallId` on every event, and the
 * difference is which mistakes are possible. An optional field would let every
 * existing consumer keep compiling while quietly doing the wrong thing — the
 * channel projection would fold a subagent's `assistant.delta`s into the reply
 * it sends to a chat app, and nothing would say so. A new member of the union is
 * one case in an exhaustive switch, so every consumer is *made* to decide.
 *
 * Three fields carry the addressing, and each answers a question the others
 * cannot:
 *
 *  - **`turnId` is always the root turn**, in the transcript a person is
 *    reading. Rewritten on the way up at every level, so a client never has to
 *    know how deep it is to find the turn this belongs to.
 *  - **`parentSessionKey` + `parentCallId` are where it nests.** A `callId` is
 *    the model's and is only unique within one assistant message, so a parent
 *    and its subagent can mint the same one; composing it with the session that
 *    emitted it is unique at any depth and needs no id rewriting.
 *  - **`sessionKey` is the subagent's own session**, which is a real row. It is
 *    what a client fetches to show this run again after a reload, when the
 *    parent's stored history holds only the delegating tool result.
 *
 * Depth beyond one level works by **forwarding**: a loop that receives a
 * `subagent.event` from its own subagent re-emits it with `turnId` rewritten and
 * nothing else touched, because `parentSessionKey`/`parentCallId` already name
 * the grandchild's delegating call. That is why the payload is not recursive —
 * a `z.lazy` self-reference would have to survive `z.toJSONSchema` in both
 * directions for the OpenAPI document, and buys nothing here.
 */
export const SubagentEventSchema = z.object({
  type: z.literal('subagent.event'),
  seq,
  turnId: z.string().min(1),
  parentSessionKey: z.string().min(1),
  parentCallId: z.string().min(1),
  /** The subagent that produced the inner event. */
  agentId: z.string().min(1),
  /** Its label, so a card can name it without resolving the id. */
  label: z.string().default(''),
  sessionKey: z.string().min(1),
  /** 1 for a subagent of the session's own agent. */
  depth: z.number().int().positive(),
  event: NestedAgentEventSchema,
});

/**
 * How much of the context window the next request would use, restated whenever
 * the history grows.
 *
 * Refreshing only on `turn.end` would move the bar under the composer once a
 * turn. A turn that calls twenty tools appends tens of thousands of tokens
 * before it ends, and "why did it forget what I said" is asked *during* that
 * turn, not after it.
 *
 * Session-scoped rather than turn-scoped, and deliberately so: it describes the
 * conversation, not the turn that happened to grow it. It carries no `turnId`
 * for that reason, which is also what keeps it out of the client's set of
 * events that grow a turn — replaying one onto a finished turn is a no-op
 * rather than a duplicate.
 *
 * The numbers are `describeContext`'s, the same ones
 * `GET /api/sessions/:key/context` returns and the CLI's `/context` prints.
 * That is a requirement, not a coincidence: a bar and a panel that disagree
 * about the same conversation are worse than a bar that is late.
 *
 * Emitted by the root loop only. A subagent's context belongs to the child's
 * session, and a delegation that filled *its* window says nothing about the
 * conversation the operator is looking at — which is why this is absent from
 * `NestedAgentEventSchema` below.
 */
export const ContextUsageEventSchema = z.object({
  type: z.literal('context.usage'),
  seq,
  sessionKey: z.string().min(1),
  estimatedTokens: z.number().int().nonnegative(),
  contextWindowTokens: z.number().int().positive(),
  /**
   * Section name to tokens — `systemPrompt`, `tools`, `messages`,
   * `runtimeBlock`. A record rather than a fixed object, matching
   * `SessionContextResponseSchema`, so the two are consumed by the same
   * `summariseContext` and a new section is not a wire change.
   */
  breakdown: z.record(z.string(), z.number()).default({}),
  /**
   * Whether the figures are calibrated against the provider's count of an
   * earlier request in this conversation. False means a character estimate.
   */
  measured: z.boolean().default(false),
});

/** A background job that has not finished. */
export const RunningJobSchema = z.object({
  /** The job's number in its session. */
  id: z.string().min(1),
  /** The command, shortened. */
  label: z.string(),
  startedAtMs: z.number().int().nonnegative(),
});
export type RunningJob = z.infer<typeof RunningJobSchema>;

export const SessionStatusEventSchema = z.object({
  type: z.literal('session.status'),
  seq,
  sessionKey: z.string().min(1),
  busy: z.boolean(),
  queueDepth: z.number().int().nonnegative().default(0),
  /** The session's workspace, restated on every switch. Absent with no row. */
  workspaceId: z.string().min(1).optional(),
  turnId: z.string().optional(),
  /** Background jobs this session started that are still running. */
  jobs: z.array(RunningJobSchema).optional(),
});

export const SessionResetEventSchema = z.object({
  type: z.literal('session.reset'),
  seq,
  sessionKey: z.string().min(1),
});

/**
 * The answer to `session.resume`, ahead of any frames it replays.
 *
 * `complete: true`: the frames after `lastSeq` follow. `false`, which is also
 * the answer to a fresh attach (`lastSeq: 0`): the client fetches the stored
 * history itself, and when `resumingTurnId` is set the running turn's frames
 * follow, in full, and define that turn.
 */
export const SessionReplayEventSchema = z.object({
  type: z.literal('session.replay'),
  seq,
  sessionKey: z.string().min(1),
  complete: z.boolean().default(true),
  resumingTurnId: z.string().min(1).optional(),
  /** What this session's `seq` is counted in. See `session.resume`. */
  epoch: z.string().min(1),
});

/**
 * A suffix of the conversation was dropped — by a regenerate, an edit, or a
 * truncation from another client.
 *
 * Carries the stored tail rather than only the cut point, so a client rebuilds
 * from one frame instead of racing a refetch against the turn that is about to
 * start. Sequenced, so it reaches every attached tab and enters the replay
 * ring: a second window watching the same conversation corrects itself with no
 * code of its own.
 */
export const SessionTruncatedEventSchema = z.object({
  type: z.literal('session.truncated'),
  seq,
  sessionKey: z.string().min(1),
  /** Everything after this `seq` is gone. */
  upToSeq: z.number().int().nonnegative(),
  messages: z.array(StoredMessageSchema),
});

/**
 * The conversation was summarised into `continuedKey`, which carries on from
 * here. Sequenced on the old session, so a tab that was away when it happened
 * learns of it from the replay and follows.
 */
export const SessionCompactedEventSchema = z.object({
  type: z.literal('session.compacted'),
  seq,
  sessionKey: z.string().min(1),
  continuedKey: z.string().min(1),
});

export const NotificationEventSchema = z.object({
  type: z.literal('notification'),
  seq,
  id: z.string().min(1),
  title: z.string(),
  body: z.string(),
  level: z.enum(['info', 'success', 'warning', 'error']).default('info'),
  createdAtMs: z.number().int().nonnegative(),
  sessionKey: z.string().optional(),
  /** Set when raised by an automation run. */
  jobId: z.string().optional(),
  /** Strings shortened for this socket. See `SocketView.clipChars`. */
  clipped: z.array(ClipSchema).optional(),
});

/** A tool call parked until somebody answers it. */
export const PendingApprovalSchema = z.object({
  /** The conversation, so a subagent's prompt names its parent. */
  sessionKey: z.string().min(1),
  callId: z.string().min(1),
  /** The tool. */
  name: z.string().min(1),
  expiresAtMs: z.number().int().nonnegative(),
});
export type PendingApproval = z.infer<typeof PendingApprovalSchema>;

/**
 * Every approval waiting on an answer, in every session. Sent to every tab on
 * each change and on attach, so a tab can say a session it is not showing
 * needs somebody. Each frame is the whole list.
 */
export const ApprovalsPendingEventSchema = z.object({
  type: z.literal('approvals.pending'),
  seq,
  approvals: z.array(PendingApprovalSchema),
});

/** Tool list changed — an MCP server reconnected, or an extension loaded/unloaded. */
export const ToolsChangedEventSchema = z.object({
  type: z.literal('tools.changed'),
  seq,
  tools: z.array(ToolDefinitionSchema),
  /** The socket asked for no definitions, so `tools` is empty. */
  elided: z.boolean().optional(),
});

/** Mid-turn steering echoed back so every tab shows what was injected. */
/**
 * Steering, the moment the loop writes it into the turn. Sent by the loop
 * rather than on receipt, so it lands in the transcript where the model read
 * it.
 */
export const SteerEventSchema = z.object({
  type: z.literal('steer'),
  seq,
  sessionKey: z.string().min(1),
  turnId: z.string().min(1),
  content: z.string(),
  /** The `turn.steer` that sent it, so the sender's pending bubble can go. */
  clientMessageId: z.string().optional(),
  /** Set when the server posted this as a result, not a person typing it. */
  from: DeliveredSchema.optional(),
  /** Strings shortened for this socket. See `SocketView.clipChars`. */
  clipped: z.array(ClipSchema).optional(),
});

/**
 * Where a socket stands after `socket.configure`, and the frame that says so.
 *
 * Stamped with the session's current `seq`, as `session.replay` is: every
 * frame the old view let through up to it has been sent, so a client's cursor
 * may move to it.
 */
export const SocketSyncedEventSchema = z.object({
  type: z.literal('socket.synced'),
  seq,
  sessionKey: z.string().min(1),
  epoch: z.string().min(1),
  view: SocketViewSchema,
});

export const ServerMessageSchema = z.discriminatedUnion('type', [
  ConnectedEventSchema,
  PongEventSchema,
  ErrorEventSchema,
  MessageAckEventSchema,
  MessageQueuedEventSchema,
  TurnStartEventSchema,
  AssistantDeltaEventSchema,
  ReasoningDeltaEventSchema,
  ToolCallEventSchema,
  ToolProgressEventSchema,
  ToolResultEventSchema,
  ToolApprovalRequestEventSchema,
  NoticeEventSchema,
  TurnEndEventSchema,
  StepEndEventSchema,
  SubagentEventSchema,
  ContextUsageEventSchema,
  SessionStatusEventSchema,
  SessionResetEventSchema,
  SessionReplayEventSchema,
  SessionTruncatedEventSchema,
  SessionCompactedEventSchema,
  NotificationEventSchema,
  ApprovalsPendingEventSchema,
  ToolsChangedEventSchema,
  SteerEventSchema,
  SocketSyncedEventSchema,
]);
export type ServerMessage = z.infer<typeof ServerMessageSchema>;
export type ServerMessageType = ServerMessage['type'];

/** Server events that are not part of a session's replayable history. */
export const UNSEQUENCED_SERVER_EVENTS = [
  'connected',
  'pong',
  'error',
] as const;

/**
 * Narrows to the events a replay buffer stores. Used by the WS hub to decide
 * what to retain, and by the reconnect tests to assert nothing sequenced is
 * dropped.
 */
export function isSequencedServerMessage(
  message: ServerMessage,
): message is Extract<ServerMessage, { seq: number }> {
  return !(UNSEQUENCED_SERVER_EVENTS as readonly string[]).includes(
    message.type,
  );
}

/**
 * Re-exported so channels can build content parts without importing two
 * modules. `FilePartSchema` is the one a channel reaches for now: an
 * attachment is a workspace file, and `ImagePartSchema` survives for the
 * request-time form that `materialiseAttachments` produces.
 */
export { FilePartSchema, ImagePartSchema };
