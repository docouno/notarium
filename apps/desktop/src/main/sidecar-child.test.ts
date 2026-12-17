// @vitest-environment node
import { spawn } from 'node:child_process';
import { EventEmitter } from 'node:events';
import { resolve } from 'node:path';
import { PassThrough } from 'node:stream';
import { expect, it, vi } from 'vitest';
import { parseReadyLine, sidecarExecutable, supervise } from './sidecar-child.js';

it('selects the deployment resource or a repository-local native profile', () => {
  const base = { resourcesPath: '/desktop/resources', appPath: '/repo/apps/desktop' };
  expect(
    sidecarExecutable({ ...base, packaged: true, platform: 'win32', profile: 'unrelated' }),
  ).toBe(resolve('/desktop/resources/notarium-sidecar.exe'));
  expect(sidecarExecutable({ ...base, packaged: false, platform: 'linux' })).toBe(
    resolve('/repo/apps/api/target/debug/notarium-sidecar'),
  );
  expect(
    sidecarExecutable({ ...base, packaged: false, platform: 'win32', profile: 'release' }),
  ).toBe(resolve('/repo/apps/api/target/release/notarium-sidecar.exe'));
  expect(() =>
    sidecarExecutable({ ...base, packaged: false, platform: 'linux', profile: '../custom' }),
  ).toThrow('profile');
});

it('checks the bounded frame, process identity and exact loopback address', () => {
  const ready = {
    schemaVersion: 1,
    status: 'ready',
    port: 49619,
    baseUrl: 'http://127.0.0.1:49619',
    pid: 42,
  };
  const encode = (value: object) => Buffer.from(JSON.stringify(value));
  expect(parseReadyLine(encode(ready), 42)).toBe(ready.baseUrl);
  for (const changed of [
    { port: 65536 },
    { port: 3.1 },
    { port: 0 },
    { status: 'starting' },
    { schemaVersion: 2 },
    { pid: 41 },
    { pid: '42' },
    { baseUrl: 'http://127.0.0.1:49619/' },
    { baseUrl: 'http://127.0.0.1:49619?query' },
    { baseUrl: 'http://localhost:49619' },
    { baseUrl: 'http://user@127.0.0.1:49619' },
    { junk: 'x'.repeat(4096) },
  ]) {
    expect(() => parseReadyLine(encode({ ...ready, ...changed }), 42)).toThrow('readiness');
  }
  expect(() => parseReadyLine(Buffer.from([0xff]), 42)).toThrow('readiness');
});

const childProgram = `
  const readline = require('node:readline');
  const mode = process.argv[1];
  const reader = readline.createInterface({ input: process.stdin });
  const keepAlive = mode === 'hang' || mode === 'malformed' || mode === 'startup-timeout';
  if (keepAlive) setInterval(() => {}, 1000);
  process.on('SIGTERM', () => {});
  reader.once('line', (line) => {
    const { token } = JSON.parse(line);
    if (Buffer.from(token, 'base64url').length !== 32 || process.argv.includes(token) || Object.values(process.env).includes(token)) {
      process.exit(4);
    }
    if (mode === 'startup-timeout') return;
    if (mode === 'early-exit') return process.exit(5);
    if (mode === 'malformed') return process.stdout.write('x'.repeat(4097));
    const ready = JSON.stringify({ schemaVersion: 1, status: 'ready', pid: process.pid, port: 43981, baseUrl: 'http://127.0.0.1:43981' });
    process.stdout.write(ready.slice(0, 11));
    setImmediate(() => process.stdout.write(ready.slice(11) + '\\n'));
  });
`;

function start(mode: string, startupTimeout = 2000) {
  const child = spawn(process.execPath, ['-e', childProgram, mode], {
    stdio: ['pipe', 'pipe', 'inherit'],
  });
  const token = Buffer.alloc(32, 17);
  // The Windows supervisor closes stdin for a graceful stop without sending a signal.
  const sidecar = supervise(child, token, 'win32', startupTimeout, 250);
  return { child, sidecar, token };
}

it('retains the launch pipe, then waits for a single graceful EOF shutdown', async () => {
  const { child, sidecar, token } = start('healthy');
  try {
    const endpoint = await sidecar.ready;
    expect(child.stdin.destroyed).toBe(false);
    expect(sidecar.connection()).toEqual({
      endpoint,
      authorization: `Bearer ${token.toString('base64url')}`,
    });
    const stopping = sidecar.stop();
    expect(sidecar.stop()).toBe(stopping);
    expect(sidecar.connection()).toBeUndefined();
    await stopping;
    expect(child.exitCode).toBe(0);
    expect(token.every((byte) => byte === 0)).toBe(true);
  } finally {
    await sidecar.stop();
  }
});

it('withdraws access and waits for forced termination after the grace period', async () => {
  const { child, sidecar } = start('hang');
  try {
    await sidecar.ready;
    await sidecar.stop();
    expect(sidecar.connection()).toBeUndefined();
    expect(child.signalCode).toBe('SIGKILL');
  } finally {
    await sidecar.stop();
  }
});

function startFakeSidecar(shutdownTimeout: number, platform: NodeJS.Platform) {
  const child = Object.assign(new EventEmitter(), {
    pid: 42,
    exitCode: null,
    signalCode: null,
    stdin: new PassThrough(),
    stdout: new PassThrough(),
    kill: vi.fn(),
  });
  const token = Buffer.alloc(32, 19);
  const sidecar = supervise(
    child as unknown as Parameters<typeof supervise>[0],
    token,
    platform,
    2000,
    shutdownTimeout,
  );
  child.stdout.write(
    '{"schemaVersion":1,"status":"ready","pid":42,"port":43981,"baseUrl":"http://127.0.0.1:43981"}\n',
  );
  return { child, sidecar, token };
}

it('allows a graceful exit at 2950 ms', async () => {
  vi.useFakeTimers();
  try {
    const { child, sidecar } = startFakeSidecar(3000, 'linux');
    await sidecar.ready;

    const stopping = sidecar.stop();
    setTimeout(() => child.emit('exit', 0, null), 2950);
    await vi.advanceTimersByTimeAsync(3100);

    await expect(stopping).resolves.toEqual({ code: 0, signal: null });
    expect(child.kill).toHaveBeenCalledExactlyOnceWith('SIGTERM');
  } finally {
    vi.useRealTimers();
  }
});

it('forces a hung sidecar at 3000 ms and rejects at 3100 ms without an exit', async () => {
  vi.useFakeTimers();
  try {
    const { child, sidecar } = startFakeSidecar(3000, 'linux');
    await sidecar.ready;

    const stopping = sidecar.stop();
    const observed = expect(stopping).rejects.toThrow('shutdown timed out');
    const finished = vi.fn();
    void stopping.then(finished, finished);

    await vi.advanceTimersByTimeAsync(2999);
    expect(child.kill).toHaveBeenCalledExactlyOnceWith('SIGTERM');
    await vi.advanceTimersByTimeAsync(1);
    expect(child.kill).toHaveBeenCalledTimes(2);
    expect(child.kill).toHaveBeenLastCalledWith('SIGKILL');

    await vi.advanceTimersByTimeAsync(99);
    expect(finished).not.toHaveBeenCalled();
    await vi.advanceTimersByTimeAsync(1);
    expect(finished).toHaveBeenCalledOnce();
    await observed;
  } finally {
    vi.useRealTimers();
  }
});

it.each(['delayed close', 'no close', 'forced exit', 'no exit', 'signal error'])(
  'bounds shutdown and destroys open stdio with %s',
  async (mode) => {
    vi.useFakeTimers();
    try {
      const { child, sidecar } = startFakeSidecar(250, mode === 'signal error' ? 'linux' : 'win32');
      await sidecar.ready;

      if (mode === 'signal error') {
        child.kill.mockImplementationOnce(() => {
          child.emit('error', new Error('Permission denied'));
          return false;
        });
      }
      const stopping = sidecar.stop();
      const observed =
        mode === 'no exit'
          ? expect(stopping).rejects.toThrow('shutdown timed out')
          : expect(stopping).resolves.toEqual(
              mode === 'forced exit'
                ? { code: null, signal: 'SIGKILL' }
                : { code: 7, signal: null },
            );
      if (mode === 'forced exit') {
        child.kill.mockImplementation(() => {
          setTimeout(() => child.emit('exit', null, 'SIGKILL'), 10);
          return true;
        });
      } else if (mode !== 'no exit') {
        setTimeout(() => child.emit('exit', 7, null), 10);
        if (mode === 'delayed close') {
          setTimeout(() => child.emit('close', 7, null), 1000);
        }
      }

      const finished = vi.fn();
      void stopping.then(finished, finished);
      await vi.advanceTimersByTimeAsync(350);
      expect(finished).toHaveBeenCalledOnce();
      await observed;
      expect(child.stdin.destroyed).toBe(true);
      expect(child.stdout.destroyed).toBe(true);
      if (mode === 'forced exit' || mode === 'no exit') {
        expect(child.kill).toHaveBeenCalledExactlyOnceWith('SIGKILL');
      } else if (mode === 'signal error') {
        expect(child.kill).toHaveBeenCalledExactlyOnceWith('SIGTERM');
      } else {
        expect(child.kill).not.toHaveBeenCalled();
      }
    } finally {
      vi.useRealTimers();
    }
  },
);

it.each([
  ['malformed', 'readiness'],
  ['early-exit', 'readiness'],
  ['startup-timeout', 'timed out'],
])('reaps a failed startup (%s)', async (mode, message) => {
  const { child, sidecar } = start(mode, mode === 'startup-timeout' ? 275 : 2000);
  try {
    await expect(sidecar.ready).rejects.toThrow(message);
  } finally {
    await sidecar.stop();
  }
  expect(sidecar.connection()).toBeUndefined();
  expect(child.exitCode !== null || child.signalCode !== null).toBe(true);
});

it('revokes the endpoint on an unexpected child exit after startup', async () => {
  const { child, sidecar } = start('healthy');
  try {
    await sidecar.ready;
    expect(sidecar.connection()).toBeDefined();
    const exited = new Promise<void>((resolve) => child.once('exit', () => resolve()));
    child.kill('SIGKILL');
    await exited;
    expect(sidecar.connection()).toBeUndefined();
  } finally {
    await sidecar.stop();
  }
});

it.each(['end', 'close'] as const)(
  'revokes the endpoint and zeroes the token when stdout emits %s after readiness',
  async (event) => {
    const { child, sidecar, token } = startFakeSidecar(250, 'linux');
    await sidecar.ready;
    expect(sidecar.connection()).toBeDefined();
    expect(token.some((byte) => byte !== 0)).toBe(true);

    const closed = new Promise<void>((resolve) => child.stdout.once(event, () => resolve()));
    if (event === 'end') {
      child.stdout.end();
    } else {
      child.stdout.destroy();
    }
    await closed;

    expect(sidecar.connection()).toBeUndefined();
    expect(token.every((byte) => byte === 0)).toBe(true);
    const stopping = sidecar.stop();
    child.emit('exit', 0, null);
    await stopping;
  },
);
