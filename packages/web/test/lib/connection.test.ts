/**
 * The wiring between the socket and the rest of the app.
 *
 * `socket.test.ts` owns the transport and `transcript.test.ts` owns what a frame
 * means. What is left — and what is only testable here — is the handful of
 * decisions this module makes on the way between them: which frame a switch
 * sends, when the cursor is written, when a dropped connection is worth
 * interrupting the user over, and what happens to a message typed while the
 * socket is down.
 */

import { beforeEach, describe, expect, it, vi } from 'vitest';

import {
  CLOSE_SIGNED_OUT,
  MAX_CLIENT_FRAME_BYTES,
  type ClientMessage,
  type ServerMessage,
} from '@darkwire/protocol';

import { useApprovalsStore } from '@/state/approvals.js';
import { useTurnStore } from '@/state/turn.js';
import {
  approveTool,
  closeConnection,
  onConnectionNotice,
  type ConnectionNotice,
  regenerateTurn,
  editMessage,
  onServerMessage,
  onSignedOut,
  openConnection,
  resumeConnection,
  sendUserMessage,
  stopJob,
  stopTurn,
  switchSession,
} from '@/lib/connection.js';

class FakeSocket {
  static readonly opened: FakeSocket[] = [];

  readonly sent: ClientMessage[] = [];
  onopen: (() => void) | null = null;
  onclose: ((event: { readonly code: number }) => void) | null = null;
  onerror: (() => void) | null = null;
  onmessage: ((event: { data: unknown }) => void) | null = null;

  constructor(readonly url: string) {
    FakeSocket.opened.push(this);
  }

  send(data: string): void {
    this.sent.push(JSON.parse(data) as ClientMessage);
  }

  close(): void {
    this.onclose?.({ code: 1000 });
  }
}

const socket = (): FakeSocket => {
  const instance = FakeSocket.opened.at(-1);
  if (instance === undefined) throw new Error('nothing dialled');
  return instance;
};

/** Distributes over the union, which a bare `Omit` would collapse. */
type Unsequenced<T> = T extends unknown ? Omit<T, 'seq'> : never;

let seq = 0;

function deliver(frame: Unsequenced<ServerMessage>): void {
  const stamped =
    frame.type === 'connected' ||
    frame.type === 'pong' ||
    frame.type === 'error'
      ? frame
      : { ...frame, seq: (seq += 1) };
  socket().onmessage?.({ data: JSON.stringify(stamped) });
}

const START = {
  type: 'turn.start',
  sessionKey: 'web:1',
  turnId: 't1',
  agentId: 'default',
  model: 'm',
  provider: 'p',
} as const;

/** What the module sent after the handshake every socket opens with. */
function spoken(): unknown[] {
  return socket().sent.filter(
    (frame) => (frame as { type: string }).type !== 'session.resume',
  );
}

function open(sessionKey: string | undefined = 'web:1'): void {
  openConnection(sessionKey);
  socket().onopen?.();
}

/** What the module asked the app to tell the person, in order. */
let notices: ConnectionNotice[] = [];

beforeEach(() => {
  seq = 0;
  FakeSocket.opened.length = 0;
  vi.stubGlobal('WebSocket', FakeSocket);
  notices = [];
  onConnectionNotice((notice) => notices.push(notice));
});

describe('opening', () => {
  it('dials the session the URL named, on the page’s own origin', () => {
    open('web:7');

    expect(socket().url).toBe(
      `ws://${globalThis.location.host}/ws?session=web%3A7`,
    );
    expect(useTurnStore.getState().sessionKey).toBe('web:7');
  });

  it('opens with a resume from 0, which the server attaches it by', () => {
    open('web:1');

    // Nothing on screen yet: the server answers with the running turn, and
    // REST supplies the stored history.
    expect(socket().sent).toEqual([
      { type: 'session.resume', sessionKey: 'web:1', lastSeq: 0 },
    ]);
  });

  it('resumes a reconnect from the last frame it applied', () => {
    open('web:1');
    deliver(START);
    deliver({ type: 'assistant.delta', turnId: 't1', text: 'hi' });

    socket().onopen?.();

    expect(socket().sent.at(-1)).toEqual({
      type: 'session.resume',
      sessionKey: 'web:1',
      lastSeq: 2,
    });
  });

  it('resumes in the epoch its cursor was counted in', () => {
    open('web:1');
    deliver({
      type: 'connected',
      epoch: 'e.7',
      workspaceId: 'default',
      protocolVersion: 2,
      sessionKey: 'web:1',
      serverTimeMs: 0,
      lastSeq: 0,
    });
    deliver(START);

    socket().onopen?.();

    expect(socket().sent.at(-1)).toEqual({
      type: 'session.resume',
      sessionKey: 'web:1',
      lastSeq: 1,
      epoch: 'e.7',
    });
  });

  it('takes the session the server minted when the URL named none', () => {
    openConnection(undefined);
    socket().onopen?.();
    deliver({
      type: 'connected',
      epoch: 'e.0',
      workspaceId: 'default',
      protocolVersion: 2,
      sessionKey: 'web:minted',
      serverTimeMs: 0,
      lastSeq: 0,
    });

    expect(useTurnStore.getState().sessionKey).toBe('web:minted');
  });
});

describe('switching', () => {
  it('resumes rather than switches, so a live turn is picked up', () => {
    open('web:1');

    switchSession('web:2');

    // The hub's resume *is* a switch that also replays. `session.switch` would
    // arrive at a running turn and show nothing until the next token.
    expect(socket().sent.at(-1)).toEqual({
      type: 'session.resume',
      sessionKey: 'web:2',
      lastSeq: 0,
    });
    expect(useTurnStore.getState().sessionKey).toBe('web:2');
  });

  it('does nothing when it is already there', () => {
    open('web:1');

    switchSession('web:1');

    expect(spoken()).toEqual([]);
  });

  it('does nothing when the URL catches up with a session the server minted', () => {
    // A tab opened without `?session=` is attached to a key the server chose,
    // and the route then writes that key into the URL. Reading that as a switch
    // would resume a session already being watched, and the ring would
    // re-deliver frames this client had just applied.
    openConnection(undefined);
    socket().onopen?.();
    deliver({
      type: 'connected',
      epoch: 'e.0',
      workspaceId: 'default',
      protocolVersion: 2,
      sessionKey: 'web:minted',
      serverTimeMs: 0,
      lastSeq: 0,
    });

    switchSession('web:minted');

    expect(socket().sent).toEqual([]);
  });

  it('drops what the old session sent until the new one speaks', () => {
    open('web:1');
    deliver(START);
    switchSession('web:2');
    const cursor = useTurnStore.getState().lastSeq;

    // Still in flight when the resume reached the server. Deltas name no
    // session, so only the order tells them apart.
    deliver({ type: 'assistant.delta', turnId: 't1', text: 'old words' });
    deliver({
      type: 'session.status',
      workspaceId: 'default',
      sessionKey: 'web:1',
      busy: true,
      queueDepth: 0,
    });

    expect(useTurnStore.getState()).toMatchObject({
      transcript: [],
      busy: false,
      lastSeq: cursor,
    });

    deliver({
      type: 'session.status',
      workspaceId: 'default',
      sessionKey: 'web:2',
      busy: true,
      queueDepth: 0,
    });
    deliver({ type: 'assistant.delta', turnId: 't2', text: 'new words' });

    expect(useTurnStore.getState().busy).toBe(true);
    expect(useTurnStore.getState().transcript).toMatchObject([
      { kind: 'turn', id: 't2' },
    ]);
  });

  it('still tells its subscribers what the old session said', () => {
    const seen: string[] = [];
    open('web:1');
    deliver(START);
    switchSession('web:2');
    const off = onServerMessage((message) => seen.push(message.type));

    deliver({
      type: 'turn.end',
      turnId: 't1',
      stopReason: 'complete',
      iterations: 1,
    });
    off();

    expect(seen).toEqual(['turn.end']);
    expect(useTurnStore.getState().transcript).toEqual([]);
  });

  it('drops a turn’s error from the old session, but not the connection’s', () => {
    open('web:1');
    deliver(START);
    switchSession('web:2');

    deliver({
      type: 'error',
      code: 'provider_error',
      message: 'the old turn failed',
      retryable: true,
      turnId: 't1',
    });
    deliver({
      type: 'error',
      code: 'internal',
      message: 'it broke',
      retryable: false,
    });

    expect(useTurnStore.getState().transcript).toEqual([]);
    expect(notices).toHaveLength(1);
  });

  it('ignores a connected frame for a session it is not on', () => {
    open('web:1');

    deliver({
      type: 'connected',
      epoch: 'e.0',
      workspaceId: 'default',
      protocolVersion: 2,
      sessionKey: 'web:9',
      serverTimeMs: Date.now(),
      lastSeq: 0,
    });

    expect(useTurnStore.getState().sessionKey).toBe('web:1');
  });

  it('ignores a status for a session it is not on', () => {
    open('web:1');

    deliver({
      type: 'session.status',
      workspaceId: 'default',
      sessionKey: 'web:9',
      busy: true,
      queueDepth: 0,
    });

    expect(useTurnStore.getState().busy).toBe(false);
  });

  it('redials when the socket is down rather than buffering the switch', () => {
    open('web:1');
    socket().onclose?.({ code: 1006 });

    switchSession('web:2');

    // Buffering it would leave the UI showing a session the server is not
    // sending events for.
    expect(FakeSocket.opened).toHaveLength(2);
    expect(socket().url).toContain('web%3A2');
  });
});

describe('speaking', () => {
  it('sends a message with an idempotency key and shows it immediately', () => {
    open('web:1');

    sendUserMessage('hello', [
      {
        mimeType: 'image/png',
        path: 'uploads/ab12cd34-shot.png',
        name: 'shot.png',
      },
    ]);

    const sent = spoken()[0];
    expect(sent).toMatchObject({
      type: 'user.message',
      sessionKey: 'web:1',
      content: 'hello',
      // The workspace path, not a signed URL: the server reads the bytes off
      // disk when it builds the request, long after a token would have expired.
      attachments: [
        {
          mimeType: 'image/png',
          path: 'uploads/ab12cd34-shot.png',
          name: 'shot.png',
        },
      ],
      clientMessageId: expect.any(String),
    });
    expect(useTurnStore.getState().transcript[0]).toMatchObject({
      kind: 'user',
      pending: true,
    });
  });

  it('refuses to send before there is a session to send on', () => {
    openConnection(undefined);

    expect(sendUserMessage('hello')).toBe(false);
    stopTurn();

    expect(socket().sent).toEqual([]);
    expect(useTurnStore.getState().transcript).toEqual([]);
  });

  it('stops the running turn', () => {
    open('web:1');

    stopTurn();

    expect(spoken()).toEqual([{ type: 'turn.stop', sessionKey: 'web:1' }]);
  });

  it('stops a background job by its id', () => {
    open('web:1');

    stopJob('2');

    expect(spoken()).toEqual([
      { type: 'job.stop', sessionKey: 'web:1', id: '2' },
    ]);
  });

  it('sends what is typed during a run to that run', () => {
    open('web:1');
    deliver({
      type: 'session.status',
      workspaceId: 'default',
      sessionKey: 'web:1',
      busy: true,
      queueDepth: 0,
    });

    expect(sendUserMessage('be brief')).toBe(true);

    expect(socket().sent.at(-1)).toEqual({
      type: 'turn.steer',
      sessionKey: 'web:1',
      content: 'be brief',
      clientMessageId: expect.any(String),
    });
    // A bubble that says it is waiting on the turn, not on a send.
    expect(useTurnStore.getState().transcript.at(-1)).toMatchObject({
      kind: 'user',
      pending: true,
      steering: true,
    });
  });

  it('queues a message with a file during a run, since a steer carries none', () => {
    open('web:1');
    deliver({
      type: 'session.status',
      workspaceId: 'default',
      sessionKey: 'web:1',
      busy: true,
      queueDepth: 0,
    });

    sendUserMessage('look at this', [
      { mimeType: 'image/png', path: 'uploads/a.png', name: 'a.png' },
    ]);

    expect(socket().sent.at(-1)).toMatchObject({ type: 'user.message' });
  });

  it('names the turn it stops once it has seen that turn start', () => {
    open('web:1');
    deliver(START);

    stopTurn();

    // A click that lands as `t1` ends must not stop the queued turn after it.
    expect(spoken()).toEqual([
      { type: 'turn.stop', sessionKey: 'web:1', turnId: 't1' },
    ]);
  });

  it('regenerates the last turn, or one that is named', () => {
    open('web:1');

    regenerateTurn();
    regenerateTurn(3);

    expect(spoken()).toEqual([
      { type: 'turn.regenerate', sessionKey: 'web:1' },
      { type: 'turn.regenerate', sessionKey: 'web:1', seq: 3 },
    ]);
  });

  it('keeps the question on screen while the turn it started is re-run', () => {
    open('web:1');
    // The stored question and the answer it produced, as a fetch would supply
    // them. Regenerating deletes both server-side, so anything still on screen
    // afterwards is there because this client put it there.
    useTurnStore.getState().mergeHistory([
      {
        id: 'm1',
        sessionKey: 'web:1',
        seq: 3,
        createdAtMs: 0,
        turnId: 't1',
        message: {
          role: 'user',
          content: [{ type: 'text', text: 'why is the sky blue?' }],
        },
      },
    ]);

    regenerateTurn(3);

    const frame = socket().sent.at(-1);
    expect(frame).toMatchObject({
      type: 'turn.regenerate',
      sessionKey: 'web:1',
      seq: 3,
    });
    expect(frame).toHaveProperty('clientMessageId');

    // Still there, and pending — the row it came from is about to be deleted.
    expect(useTurnStore.getState().transcript).toMatchObject([
      { kind: 'user', text: 'why is the sky blue?', pending: true },
    ]);
  });

  it('does not lose the question to the truncation the server announces', () => {
    open('web:1');
    useTurnStore.getState().mergeHistory([
      {
        id: 'm1',
        sessionKey: 'web:1',
        seq: 3,
        createdAtMs: 0,
        turnId: 't1',
        message: {
          role: 'user',
          content: [{ type: 'text', text: 'why is the sky blue?' }],
        },
      },
    ]);

    regenerateTurn(3);
    // What `#rewind` broadcasts: the question is deleted, and mid-regenerate the
    // surviving tail is empty. Rebuilding from it is what used to lose the
    // message — storage never lost it, the client did.
    deliver({
      type: 'session.truncated',
      sessionKey: 'web:1',
      upToSeq: 2,
      messages: [],
    });

    expect(useTurnStore.getState().transcript).toMatchObject([
      { kind: 'user', text: 'why is the sky blue?', pending: true },
    ]);
  });

  it('edits a message and shows the replacement before the server answers', () => {
    open('web:1');

    editMessage(3, 'a better question');

    const [frame] = spoken();
    expect(frame).toMatchObject({
      type: 'user.edit',
      sessionKey: 'web:1',
      seq: 3,
      content: 'a better question',
    });
    // The optimistic bubble, so the composer clearing is not the only feedback.
    expect(useTurnStore.getState().transcript).toMatchObject([
      { kind: 'user', text: 'a better question', pending: true },
    ]);
  });

  it('records an approval answer locally before the round trip', () => {
    open('web:1');
    deliver({
      type: 'turn.start',
      sessionKey: 'web:1',
      turnId: 't1',
      agentId: 'default',
      model: 'm',
      provider: 'p',
    });
    deliver({
      type: 'tool.call',
      turnId: 't1',
      callId: 'c1',
      name: 'exec',
      args: {},
      risk: 'exec',
    });
    deliver({
      type: 'tool.approvalRequest',
      turnId: 't1',
      callId: 'c1',
      name: 'exec',
      args: {},
      risk: 'exec',
      expiresAtMs: 1_000,
    });

    approveTool('c1', true, 'session');

    expect(socket().sent.at(-1)).toEqual({
      type: 'tool.approve',
      callId: 'c1',
      approved: true,
      scope: 'session',
    });
    // The gate is the server's; the acknowledgement is ours, and it happens on
    // the click rather than on the echo.
    const turn = useTurnStore
      .getState()
      .transcript.find((item) => item.kind === 'turn');
    const tool =
      turn?.kind === 'turn'
        ? turn.parts.find((part) => part.kind === 'tool')
        : undefined;
    expect(tool?.kind === 'tool' ? tool.approval?.answered : undefined).toBe(
      'approved',
    );
  });

  it('sends a rule with an approval, and reopens the prompt when it is refused', () => {
    open('web:1');
    deliver({
      type: 'turn.start',
      sessionKey: 'web:1',
      turnId: 't1',
      agentId: 'default',
      model: 'm',
      provider: 'p',
    });
    deliver({
      type: 'tool.approvalRequest',
      turnId: 't1',
      callId: 'c1',
      name: 'exec',
      args: { argv: ['ls'] },
      risk: 'exec',
      expiresAtMs: 1_000,
      command: { argv: ['ls'], shell: false },
    });

    const rule = { action: 'allow' as const, argv: ['ls', '*'] };
    approveTool('c1', true, 'session', rule);
    expect(socket().sent.at(-1)).toEqual({
      type: 'tool.approve',
      callId: 'c1',
      approved: true,
      scope: 'session',
      rule,
    });

    deliver({
      type: 'error',
      code: 'bad_request',
      message: 'The rule does not cover this command.',
      retryable: false,
      callId: 'c1',
    });
    const turn = useTurnStore
      .getState()
      .transcript.find((item) => item.kind === 'turn');
    const tool =
      turn?.kind === 'turn'
        ? turn.parts.find((part) => part.kind === 'tool')
        : undefined;
    expect(tool?.kind === 'tool' ? tool.approval : undefined).toMatchObject({
      answered: undefined,
      error: 'The rule does not cover this command.',
    });
  });
});

describe('listening', () => {
  it('hands every frame to its subscribers, and stops on unsubscribe', () => {
    const seen: string[] = [];
    open('web:1');
    const off = onServerMessage((message) => seen.push(message.type));

    deliver({ type: 'pong', serverTimeMs: 1 });
    off();
    deliver({ type: 'pong', serverTimeMs: 2 });

    expect(seen).toEqual(['pong']);
  });

  it('reports an error with no turn to render it on', () => {
    open('web:1');

    deliver({
      type: 'error',
      code: 'internal',
      message: 'it broke',
      retryable: false,
    });

    expect(notices).toEqual([{ kind: 'serverError', message: 'it broke' }]);
  });

  it('says nothing about an error that belongs to a turn', () => {
    open('web:1');
    deliver({
      type: 'turn.start',
      sessionKey: 'web:1',
      turnId: 't1',
      agentId: 'default',
      model: 'm',
      provider: 'p',
    });

    deliver({
      type: 'error',
      code: 'provider_error',
      message: 'upstream said no',
      retryable: true,
      turnId: 't1',
    });

    // It renders on the turn. A toast as well would be the same news twice.
    expect(notices).toEqual([]);
  });

  it('reports an unreadable frame rather than silently missing events', () => {
    open('web:1');

    socket().onmessage?.({ data: '{"type":"assistant.delta"}' });

    expect(notices[0]).toMatchObject({ kind: 'unreadable' });
  });
});

describe('a message too large to send', () => {
  it('is refused before it is drawn or sent', () => {
    open('web:1');
    deliver({
      type: 'connected',
      epoch: 'e.0',
      workspaceId: 'default',
      protocolVersion: 2,
      sessionKey: 'web:1',
      serverTimeMs: 0,
      lastSeq: 0,
    });

    const sent = sendUserMessage('x'.repeat(MAX_CLIENT_FRAME_BYTES));

    // Past the server's cap the socket would close, and a kept message would
    // close the next one too. The text stays in the box.
    expect(sent).toBe(false);
    expect(
      socket().sent.filter((frame) => frame.type === 'user.message'),
    ).toEqual([]);
    expect(useTurnStore.getState().transcript).toEqual([]);
    expect(notices).toEqual([
      { kind: 'tooLarge', limitBytes: MAX_CLIENT_FRAME_BYTES },
    ]);
  });
});

describe('resuming', () => {
  it('counts from the server’s number again after a restart', () => {
    open('web:1');
    deliver(START);

    deliver({
      type: 'connected',
      epoch: 'e.0',
      workspaceId: 'default',
      protocolVersion: 2,
      sessionKey: 'web:1',
      serverTimeMs: Date.now(),
      lastSeq: 0,
    });
    deliver({
      type: 'session.replay',
      epoch: 'e.0',
      sessionKey: 'web:1',
      complete: false,
    });

    // The next resume asks from a seq this server did send.
    expect(useTurnStore.getState().lastSeq).toBe(2);
  });

  it('keeps only what storage cannot describe after an incomplete replay', () => {
    open('web:1');
    deliver(START);
    deliver({ type: 'assistant.delta', turnId: 't1', text: 'done' });
    deliver({
      type: 'turn.end',
      turnId: 't1',
      stopReason: 'complete',
      iterations: 1,
    });

    deliver({
      type: 'session.replay',
      epoch: 'e.0',
      sessionKey: 'web:1',
      complete: false,
    });

    // The finished turn goes: storage brings it back, or does not, if it was
    // cleared while this page was away.
    expect(useTurnStore.getState().transcript).toEqual([]);
  });
});

describe('being signed out', () => {
  it('tells its listeners, and dials again only when resumed', () => {
    const heard = vi.fn();
    onSignedOut(heard);
    open('web:1');

    socket().onclose?.({ code: CLOSE_SIGNED_OUT });

    expect(heard).toHaveBeenCalledTimes(1);
    expect(useTurnStore.getState().connection).toBe('closed');
    // Not a dropped connection, so nothing says it is reconnecting.
    expect(notices).toEqual([]);
    expect(FakeSocket.opened).toHaveLength(1);

    resumeConnection();
    expect(FakeSocket.opened).toHaveLength(2);
  });
});

describe('losing the connection', () => {
  it('says so once, on the way down from open', () => {
    open('web:1');
    deliver({ type: 'pong', serverTimeMs: 1 });

    socket().onclose?.({ code: 1006 });

    expect(notices).toEqual([{ kind: 'lost' }]);
    expect(useTurnStore.getState().connection).toBe('reconnecting');
  });

  it('says nothing when it never got there in the first place', () => {
    openConnection('web:1');
    socket().onclose?.({ code: 1006 });

    // A socket that reconnects six times over a lunch break should not leave
    // six toasts stacked up.
    expect(notices).toEqual([]);
  });

  it('goes quiet on close', () => {
    open('web:1');

    closeConnection();

    expect(useTurnStore.getState().connection).toBe('closed');
  });
});

describe('the list of waiting approvals', () => {
  const WAITING = {
    type: 'approvals.pending' as const,
    approvals: [
      { sessionKey: 'web:2', callId: 'c1', name: 'exec', expiresAtMs: 9 },
    ],
  };

  it('takes the list from any session, including during a switch', () => {
    open('web:1');
    switchSession('web:3');

    // Every session's list, so it is not dropped like the old session's frames.
    deliver(WAITING);

    expect(useApprovalsStore.getState().pending).toEqual(WAITING.approvals);
  });

  it('replaces the list with each frame', () => {
    open('web:1');
    deliver(WAITING);

    deliver({ type: 'approvals.pending', approvals: [] });

    expect(useApprovalsStore.getState().pending).toEqual([]);
  });

  it('forgets the list when the socket drops, until the next attach says it again', () => {
    open('web:1');
    deliver(WAITING);

    socket().onclose?.({ code: 1006 });

    expect(useApprovalsStore.getState().pending).toEqual([]);
  });

  it('forgets the list on close', () => {
    open('web:1');
    deliver(WAITING);

    closeConnection();

    expect(useApprovalsStore.getState().pending).toEqual([]);
  });

  it('keeps the list when the socket reports it is open', () => {
    open('web:1');
    deliver(WAITING);

    socket().onopen?.();

    expect(useApprovalsStore.getState().pending).toEqual(WAITING.approvals);
  });
});
