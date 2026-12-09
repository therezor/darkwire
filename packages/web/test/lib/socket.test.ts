/**
 * The transport, driven with a fake socket.
 *
 * Everything worth testing here is a *schedule* or a *decision about a frame*,
 * and both are exactly what a real WebSocket makes untestable: a server that
 * drops a connection at the right moment, a delay that is supposed to grow, a
 * frame the schema should refuse. So `create` and `random` are injected, the
 * timers are fake, and the assertions are about behaviour that would otherwise
 * only be observable by watching a browser for twenty seconds.
 */

import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import {
  CLOSE_SIGNED_OUT,
  type ClientMessage,
  type ServerMessage,
} from '@darkwire/protocol';

import {
  ReconnectingSocket,
  socketUrl,
  type ReconnectingSocketOptions,
  type SocketLike,
} from '@/lib/socket.js';

/** A socket that does exactly what it is told and remembers what it was sent. */
class FakeSocket implements SocketLike {
  static readonly opened: FakeSocket[] = [];

  readonly sent: string[] = [];
  onopen: (() => void) | null = null;
  onclose: ((event: { readonly code: number }) => void) | null = null;
  onerror: (() => void) | null = null;
  onmessage: ((event: { data: unknown }) => void) | null = null;
  closed = false;

  constructor(readonly url: string) {
    FakeSocket.opened.push(this);
  }

  send(data: string): void {
    this.sent.push(data);
  }

  close(): void {
    this.closed = true;
  }

  /** What a browser does when the handshake succeeds. */
  open(): void {
    this.onopen?.();
  }

  deliver(message: unknown): void {
    this.onmessage?.({
      data: typeof message === 'string' ? message : JSON.stringify(message),
    });
  }

  /** The connection went away, with the code the browser reports. */
  drop(code = 1006): void {
    this.closed = true;
    this.onclose?.({ code });
  }
}

const CONNECTED: ServerMessage = {
  type: 'connected',
  epoch: 'e.0',
  workspaceId: 'default',
  protocolVersion: 2,
  sessionKey: 'web:1',
  serverTimeMs: 0,
  lastSeq: 0,
};

interface Harness {
  readonly socket: ReconnectingSocket;
  readonly messages: ServerMessage[];
  readonly statuses: string[];
  readonly invalid: string[];
}

function harness(
  options: {
    readonly onOpen?: ReconnectingSocketOptions['onOpen'];
    readonly onSignedOut?: () => void;
  } = {},
): Harness {
  const messages: ServerMessage[] = [];
  const statuses: string[] = [];
  const invalid: string[] = [];

  const socket = new ReconnectingSocket({
    url: () => 'ws://host/ws',
    onMessage: (message) => messages.push(message),
    onStatus: (status) => statuses.push(status),
    onInvalidFrame: (reason) => invalid.push(reason),
    create: (url) => new FakeSocket(url),
    // Dead centre of the ±25% band, so the assertions are on the schedule
    // rather than on a random number.
    random: () => 0.5,
    delays: [100, 400],
    ...(options.onOpen ? { onOpen: options.onOpen } : {}),
    ...(options.onSignedOut ? { onSignedOut: options.onSignedOut } : {}),
  });

  return { socket, messages, statuses, invalid };
}

const latest = (): FakeSocket => {
  const socket = FakeSocket.opened.at(-1);
  if (socket === undefined) throw new Error('No socket was opened');
  return socket;
};

beforeEach(() => {
  FakeSocket.opened.length = 0;
  vi.useFakeTimers();
});

afterEach(() => {
  vi.useRealTimers();
});

describe('socketUrl', () => {
  it('follows the page from http to ws and https to wss', () => {
    expect(
      socketUrl(undefined, { protocol: 'http:', host: 'a:3000' } as Location),
    ).toBe('ws://a:3000/ws');
    expect(
      socketUrl(undefined, { protocol: 'https:', host: 'a' } as Location),
    ).toBe('wss://a/ws');
  });

  it('encodes the session, because a key contains a colon', () => {
    expect(
      socketUrl('web:1', { protocol: 'http:', host: 'a' } as Location),
    ).toBe('ws://a/ws?session=web%3A1');
  });
});

describe('the reconnecting socket', () => {
  it('reports connecting, then open, and parses what arrives', () => {
    const { socket, messages, statuses } = harness();
    socket.open();

    expect(statuses).toEqual(['connecting']);
    latest().open();
    latest().deliver(CONNECTED);

    expect(statuses).toEqual(['connecting', 'open']);
    expect(messages).toEqual([CONNECTED]);
  });

  it('drops a frame the schema refuses and keeps the connection', () => {
    const { socket, messages, invalid } = harness();
    socket.open();
    latest().open();

    latest().deliver({ type: 'assistant.delta' });
    latest().deliver('{not json');
    latest().deliver(CONNECTED);

    // A server this client cannot read is a bug worth reporting, not a reason
    // to lose the frames that are fine.
    expect(invalid).toHaveLength(2);
    expect(messages).toEqual([CONNECTED]);
    expect(socket.status).toBe('open');
  });

  it('backs off on a schedule, and repeats the last delay', () => {
    const { socket, statuses } = harness();
    socket.open();
    latest().open();

    latest().drop();
    expect(statuses.at(-1)).toBe('reconnecting');
    expect(FakeSocket.opened).toHaveLength(1);

    vi.advanceTimersByTime(100);
    expect(FakeSocket.opened).toHaveLength(2);

    // The second attempt never opened, so the counter did not reset.
    latest().drop();
    vi.advanceTimersByTime(399);
    expect(FakeSocket.opened).toHaveLength(2);
    vi.advanceTimersByTime(1);
    expect(FakeSocket.opened).toHaveLength(3);

    // Past the end of the table the last delay repeats rather than growing.
    latest().drop();
    vi.advanceTimersByTime(400);
    expect(FakeSocket.opened).toHaveLength(4);
  });

  it('resets the schedule on a frame, not on the handshake', () => {
    const { socket } = harness();
    socket.open();

    // A server that accepts a socket and immediately drops it. Resetting on
    // `open` would redial this at full speed forever.
    latest().open();
    latest().drop();
    vi.advanceTimersByTime(100);
    latest().open();
    latest().drop();
    vi.advanceTimersByTime(100);
    expect(FakeSocket.opened).toHaveLength(2);

    vi.advanceTimersByTime(300);
    expect(FakeSocket.opened).toHaveLength(3);

    // A frame proves the connection works, so the next drop starts over.
    latest().open();
    latest().deliver(CONNECTED);
    latest().drop();
    vi.advanceTimersByTime(100);
    expect(FakeSocket.opened).toHaveLength(4);
  });

  it('buffers what is sent while it is down, and flushes in order', () => {
    const { socket } = harness();
    socket.open();

    expect(socket.send({ type: 'ping' })).toBe(false);
    expect(socket.send({ type: 'turn.stop', sessionKey: 'web:1' })).toBe(false);
    expect(socket.buffered).toBe(2);

    latest().open();

    expect(
      latest().sent.map(
        (frame) => (JSON.parse(frame) as { type: string }).type,
      ),
    ).toEqual(['ping', 'turn.stop']);
    expect(socket.buffered).toBe(0);
  });

  it('drops the oldest once the buffer is full', () => {
    const { socket } = harness();
    socket.open();

    for (let index = 0; index < 40; index += 1) {
      socket.send({
        type: 'turn.steer',
        sessionKey: 'web:1',
        content: String(index),
      });
    }

    expect(socket.buffered).toBe(32);
    latest().open();

    const first = JSON.parse(latest().sent[0] ?? '{}') as { content: string };
    // The newest frame is the one the user just produced; the oldest goes.
    expect(first.content).toBe('8');
  });

  it('lets the handshake jump the queue', () => {
    const { socket } = harness({
      onOpen: (send) => {
        send({ type: 'session.resume', sessionKey: 'web:1', lastSeq: 4 });
      },
    });
    socket.open();
    socket.send({ type: 'ping' });
    latest().open();

    // A resume that arrived behind the messages it was meant to contextualise
    // would be a resume the server answers after replaying nothing.
    expect(
      latest().sent.map(
        (frame) => (JSON.parse(frame) as { type: string }).type,
      ),
    ).toEqual(['session.resume', 'ping']);
  });

  it('stays closed after close(), and drops what was buffered', () => {
    const { socket, statuses } = harness();
    socket.open();
    latest().open();
    socket.send({ type: 'ping' });

    socket.close();

    expect(latest().closed).toBe(true);
    expect(socket.buffered).toBe(0);
    expect(statuses.at(-1)).toBe('closed');

    // Our own close must not look like a dropped connection.
    vi.advanceTimersByTime(10_000);
    expect(FakeSocket.opened).toHaveLength(1);
  });

  it('redials immediately on request, without waiting for the schedule', () => {
    const { socket } = harness();
    socket.open();
    latest().open();
    latest().drop();

    socket.reconnectNow();
    expect(FakeSocket.opened).toHaveLength(2);
  });

  it('treats a URL the browser refuses as a failed attempt', () => {
    const statuses: string[] = [];
    const socket = new ReconnectingSocket({
      url: () => 'not a url',
      onMessage: () => undefined,
      onStatus: (status) => statuses.push(status),
      create: () => {
        throw new TypeError('bad url');
      },
      random: () => 0.5,
      delays: [50],
    });

    socket.open();

    // On the schedule rather than wedged in `connecting` forever.
    expect(statuses).toEqual(['connecting', 'reconnecting']);
    socket.close();
  });

  it('re-buffers a frame the socket rejected mid-write', () => {
    const { socket } = harness();
    socket.open();
    latest().open();

    const dying = latest();
    vi.spyOn(dying, 'send').mockImplementation(() => {
      throw new Error('socket closed');
    });

    expect(socket.send({ type: 'ping' })).toBe(true);
    // Held for the next connection rather than lost between two checks.
    expect(socket.buffered).toBe(1);
  });

  it('waits for a login after the server signs it out', () => {
    const signedOut = vi.fn();
    const { socket, statuses } = harness({ onSignedOut: signedOut });
    socket.open();
    latest().open();

    latest().drop(CLOSE_SIGNED_OUT);

    expect(signedOut).toHaveBeenCalledTimes(1);
    expect(statuses.at(-1)).toBe('closed');
    // Redialling would only be refused until someone signs in again.
    vi.advanceTimersByTime(60_000);
    socket.reconnectNow();
    expect(FakeSocket.opened).toHaveLength(1);

    socket.send({ type: 'ping' });
    socket.resume();
    expect(FakeSocket.opened).toHaveLength(2);
    latest().open();
    expect(latest().sent).toHaveLength(1);
  });

  it('ignores a resume when it was not signed out', () => {
    const { socket } = harness();
    socket.open();
    latest().open();

    socket.resume();
    latest().drop();
    socket.resume();

    expect(FakeSocket.opened).toHaveLength(1);
  });

  it('ignores a late event from a socket it has already replaced', () => {
    const { socket, messages } = harness();
    socket.open();
    const first = latest();
    first.open();

    socket.reconnectNow();
    first.deliver(CONNECTED);

    expect(messages).toEqual([]);
  });
});

describe('a connection that dies without saying so', () => {
  const message: ClientMessage = {
    type: 'user.message',
    sessionKey: 'web:1',
    content: 'hello',
    attachments: [],
    clientMessageId: 'c1',
  };
  const typesSent = (socket: FakeSocket): string[] =>
    socket.sent.map((frame) => (JSON.parse(frame) as { type: string }).type);

  it('sends a message again on the next connection until it is acked', () => {
    const { socket } = harness();
    socket.open();
    const first = latest();
    first.open();

    // Written into a connection that was already dead. No error, no echo.
    expect(socket.send(message)).toBe(true);
    first.drop();
    vi.advanceTimersByTime(100);
    latest().open();

    expect(typesSent(latest())).toEqual(['user.message']);

    socket.acknowledge('c1');
    latest().drop();
    // The second attempt in a row waits the second delay.
    vi.advanceTimersByTime(400);
    expect(FakeSocket.opened).toHaveLength(3);
    latest().open();

    expect(typesSent(latest())).toEqual([]);
  });

  it('sends a steer again on the next connection until it is answered', () => {
    const steer: ClientMessage = {
      type: 'turn.steer',
      sessionKey: 'web:1',
      content: 'and keep it short',
      clientMessageId: 's1',
    };
    const { socket } = harness();
    socket.open();
    latest().open();

    expect(socket.send(steer)).toBe(true);
    latest().drop();
    vi.advanceTimersByTime(100);
    latest().open();
    expect(typesSent(latest())).toEqual(['turn.steer']);

    // The `steer` frame that names it is the answer.
    socket.acknowledge('s1');
    latest().drop();
    vi.advanceTimersByTime(400);
    latest().open();
    expect(typesSent(latest())).toEqual([]);
  });

  it('gives a message up after three connections with no ack', () => {
    // The ack went to a session this tab has left, so it never arrives here.
    const { socket } = harness();
    socket.open();
    latest().open();
    socket.send(message);
    for (let attempt = 0; attempt < 3; attempt += 1) {
      latest().drop();
      vi.advanceTimersByTime(1_000);
      latest().open();
    }

    const sentAcross = FakeSocket.opened.map(
      (one) => typesSent(one).filter((type) => type === 'user.message').length,
    );
    expect(sentAcross).toEqual([1, 1, 1, 0]);
  });

  it('holds a frame for a socket that is already closing', () => {
    const { socket } = harness();
    socket.open();
    const closing = latest();
    closing.open();
    Object.assign(closing, { readyState: 2 });

    socket.send({ type: 'turn.stop', sessionKey: 'web:1' });

    // The browser would have dropped it without an error.
    expect(closing.sent).toEqual([]);
    expect(socket.buffered).toBe(1);
  });

  it('pings a quiet connection and redials one that does not answer', () => {
    const { socket, statuses } = harness();
    socket.open();
    const silent = latest();
    silent.open();

    vi.advanceTimersByTime(20_000);
    expect(typesSent(silent)).toEqual(['ping']);

    vi.advanceTimersByTime(10_000);
    expect(statuses.at(-1)).toBe('reconnecting');
    expect(silent.closed).toBe(true);
    vi.advanceTimersByTime(100);
    expect(FakeSocket.opened).toHaveLength(2);
  });

  it('leaves a connection alone while frames keep arriving', () => {
    const { socket } = harness();
    socket.open();
    const busy = latest();
    busy.open();

    for (let second = 0; second < 60; second += 1) {
      vi.advanceTimersByTime(1_000);
      busy.deliver({ type: 'pong' });
    }

    expect(typesSent(busy)).toEqual([]);
    expect(FakeSocket.opened).toHaveLength(1);
  });
});
