import { expect, it } from 'vitest';
import { requestGreeting } from '../greeting.js';
import { parseComposeTarget, selectComposeTarget } from './api.js';
it('uses the configured backend and encodes the name', async () => {
  let requested = '';
  const fetcher: typeof fetch = (input) => {
    requested = typeof input === 'string' ? input : input instanceof URL ? input.href : input.url;
    return Promise.resolve(new Response('{"message":"Hello!"}'));
  };
  await expect(requestGreeting('http://api:8080', 'Ada & Bob', fetcher)).resolves.toEqual({
    message: 'Hello!',
  });
  expect(requested).toBe('http://api:8080/api/greeting?name=Ada+%26+Bob');
});
it('rejects invalid names and backend failures', async () => {
  await expect(requestGreeting('http://api:8080', 42)).rejects.toThrow('name');
  await expect(
    requestGreeting('http://api:8080', 'Ada', () =>
      Promise.resolve(new Response('down', { status: 503 })),
    ),
  ).rejects.toThrow('503');
  await expect(
    requestGreeting('http://api:8080', 'Ada', () =>
      Promise.resolve(new Response('{"message":42}')),
    ),
  ).rejects.toThrow('invalid greeting');
});

it('distinguishes an unset Compose target from an invalid configuration', () => {
  expect(parseComposeTarget(undefined)).toBeUndefined();
  expect(parseComposeTarget('http://api:8080')).toBe('http://api:8080');
  expect(parseComposeTarget('https://backend.example/')).toBe('https://backend.example');
  expect(parseComposeTarget('http://API:8080')).toBe('http://api:8080');
  expect(parseComposeTarget('https://backend.example:443')).toBe('https://backend.example');
  expect(parseComposeTarget('http://[::1]:80/')).toBe('http://[::1]');
  for (const value of [
    '',
    'file:///tmp/api',
    'http://user:pass@api',
    'http://@api',
    'http://api/other',
    'http://api/other/..',
    'http://api/?query',
    'http://api#fragment',
    'http://api?',
    'http:api',
  ]) {
    expect(() => parseComposeTarget(value)).toThrow('DEVKIT_API_TARGET');
  }
});

it('ignores DEVKIT_API_TARGET in packaged mode while validating unpackaged mode', () => {
  for (const value of [
    undefined,
    'http://api:8080',
    'https://backend.example/',
    '',
    'http://user:pass@api',
    'http://api/other',
    'file:///tmp/api',
  ]) {
    expect(selectComposeTarget(true, value)).toBeUndefined();
  }
  expect(selectComposeTarget(false, undefined)).toBeUndefined();
  expect(selectComposeTarget(false, 'http://API:8080/')).toBe('http://api:8080');
  expect(() => selectComposeTarget(false, 'http://api/other')).toThrow('DEVKIT_API_TARGET');
});
