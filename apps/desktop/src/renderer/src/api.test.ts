import { expect, it, vi } from 'vitest';
import type { DesktopBridge } from '../../bridge.js';
import { collabTicketPrefix, collabTicketTtlSeconds, isCollabPath } from '../../sidecar-wire.js';
import { greet, openSidecarCollab } from './api.js';
it('uses the specific desktop greeting bridge', async () => {
  let requested = '';
  await expect(
    greet('Ada', {
      getCapabilities: () => Promise.resolve({ apiEnabled: true }),
      greet: (name) => {
        requested = name;
        return Promise.resolve({ message: 'Hello, Ada!' });
      },
    }),
  ).resolves.toEqual({ message: 'Hello, Ada!' });
  expect(requested).toBe('Ada');
});

it('reports an unavailable API without falling back to Compose IPC', async () => {
  const bridge = {
    getCapabilities: () => Promise.resolve({ apiEnabled: false }),
    greet: vi.fn<DesktopBridge['greet']>(),
  };
  const fetcher = vi.fn<typeof fetch>();
  await expect(greet('Ada', bridge, fetcher)).rejects.toThrow('desktop API is not available');
  expect(bridge.greet).not.toHaveBeenCalled();
  expect(fetcher).not.toHaveBeenCalled();
});

const sidecarEndpoint = 'http://127.0.0.1:43981';
const scope = {
  spaceId: `sp_${'a'.repeat(32)}`,
  noteId: `nt_${'b'.repeat(32)}`,
};

function nativeBridge(): DesktopBridge {
  return {
    getCapabilities: () => Promise.resolve({ apiEnabled: true, sidecarEndpoint }),
    greet: () => Promise.reject(new Error('Unexpected fallback to Compose.')),
  };
}

it('requests the native greeting from the renderer with no exposed bearer', async () => {
  const fetcher = vi.fn<typeof fetch>(() =>
    Promise.resolve(new Response('{"message":"Hello, Ada!"}')),
  );
  await expect(greet('Ada', nativeBridge(), fetcher)).resolves.toEqual({ message: 'Hello, Ada!' });
  const signal = fetcher.mock.calls[0]?.[1]?.signal;
  expect(signal).toBeInstanceOf(AbortSignal);
  expect(fetcher).toHaveBeenCalledExactlyOnceWith(
    new URL(`${sidecarEndpoint}/api/greeting?name=Ada`),
    {
      cache: 'no-store',
      credentials: 'omit',
      headers: { accept: 'application/json' },
      redirect: 'error',
      signal,
    },
  );
});

it.each([scope])(
  'uses the core IDs in the ticket request and WebSocket protocols (%o)',
  async (scope) => {
    const ticket = 'A'.repeat(22);
    const fetcher = vi.fn<typeof fetch>(() =>
      Promise.resolve(new Response(JSON.stringify({ ticket, expires_in: collabTicketTtlSeconds }))),
    );
    const socket = new EventTarget() as WebSocket;
    const connect = vi.fn(() => socket);
    await expect(openSidecarCollab(scope, nativeBridge(), fetcher, connect)).resolves.toBe(socket);
    const signal = fetcher.mock.calls[0]?.[1]?.signal;
    expect(signal).toBeInstanceOf(AbortSignal);
    expect(fetcher).toHaveBeenCalledExactlyOnceWith(
      new URL(`${sidecarEndpoint}/api/v1/auth/ws-ticket`),
      {
        body: JSON.stringify({ space_id: scope.spaceId, note_id: scope.noteId }),
        cache: 'no-store',
        credentials: 'omit',
        headers: { 'content-type': 'application/json' },
        method: 'POST',
        redirect: 'error',
        signal,
      },
    );
    const path = `/api/v1/spaces/${scope.spaceId}/notes/${scope.noteId}/collab`;
    expect(isCollabPath(path)).toBe(true);
    expect(connect).toHaveBeenCalledExactlyOnceWith(`ws://127.0.0.1:43981${path}`, [
      'notarium.collab.v1',
      `${collabTicketPrefix}${ticket}`,
    ]);
  },
);

it.each([
  { ticket: 'x'.repeat(22), expires_in: collabTicketTtlSeconds },
  { ticket: 'A'.repeat(22), expires_in: collabTicketTtlSeconds + 1 },
])('rejects invalid ticket format or TTL (%o)', async (value) => {
  const fetcher = vi.fn<typeof fetch>().mockResolvedValue(new Response(JSON.stringify(value)));
  const connect = vi.fn();
  await expect(openSidecarCollab(scope, nativeBridge(), fetcher, connect)).rejects.toThrow(
    'invalid collaboration ticket',
  );
  expect(connect).not.toHaveBeenCalled();
});

it('rejects invalid document IDs before requesting a ticket', async () => {
  const fetcher = vi.fn<typeof fetch>();
  for (const invalid of [
    { spaceId: 'Az09_-bcDE12' },
    { spaceId: '0123456789abCDef' },
    { spaceId: 'A'.repeat(13) },
    { spaceId: `nt_${'a'.repeat(32)}` },
    { noteId: 'Az09_-bcDE12' },
    { noteId: '0123456789abCDef' },
    { noteId: 'z'.repeat(16) },
    { noteId: `nt_${'A'.repeat(32)}` },
  ]) {
    const { spaceId, noteId } = { ...scope, ...invalid };
    expect(isCollabPath(`/api/v1/spaces/${spaceId}/notes/${noteId}/collab`)).toBe(false);
    await expect(openSidecarCollab({ spaceId, noteId }, nativeBridge(), fetcher)).rejects.toThrow(
      'Invalid collaboration document identity',
    );
  }
  expect(fetcher).not.toHaveBeenCalled();
});
