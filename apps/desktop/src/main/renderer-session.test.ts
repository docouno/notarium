// @vitest-environment node
import { EventEmitter } from 'node:events';
import { mkdir, mkdtemp, readFile, rm, symlink, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import type { Session, WebContents, WebFrameMain } from 'electron';
import { expect, it, vi } from 'vitest';
import {
  contentSecurityPolicy,
  createMainFrameGuard,
  expectedHttpMethod,
  installRendererAccess,
  registerRendererProtocol,
} from './renderer-session.js';
import type { SidecarChild, SidecarConnection } from './sidecar-child.js';

it('withdraws the frame privilege when an about:blank child can borrow its attribution', () => {
  const mainFrame = { url: 'app://local/index.html', parent: null, frames: [] as WebFrameMain[] };
  const primary = mainFrame as unknown as WebFrameMain;
  const child = { url: 'about:blank', parent: primary, frames: [] } as unknown as WebFrameMain;
  const contents = Object.assign(new EventEmitter(), {
    mainFrame: primary,
    isDestroyed: () => false,
  });
  const guard = createMainFrameGuard(contents as unknown as WebContents, mainFrame.url);
  contents.emit('frame-created', {}, { frame: primary });
  expect(guard(primary)).toBe(true);
  expect(guard(child)).toBe(false);
  mainFrame.frames.push(child);
  expect(guard(primary)).toBe(false);
  contents.emit('frame-created', {}, { frame: child });
  mainFrame.frames.length = 0;
  expect(guard(primary)).toBe(false);
});

it('permits only the selected sidecar port and the development HMR destination', () => {
  const endpoint = 'http://127.0.0.1:43981';
  const packaged = contentSecurityPolicy(undefined, endpoint);
  expect(packaged).toContain(`connect-src 'self' ${endpoint} ws://127.0.0.1:43981`);
  expect(packaged).toContain("script-src 'self';");
  expect(packaged).toContain("frame-src 'none';");
  expect(packaged).not.toContain('localhost');
  const development = contentSecurityPolicy(new URL('http://localhost:5173/'), endpoint);
  expect(development).toContain(
    `connect-src 'self' ws://localhost:5173 ${endpoint} ws://127.0.0.1:43981`,
  );
  const ipv6Development = contentSecurityPolicy(new URL('http://[::1]:5173/'), undefined);
  expect(ipv6Development).toContain("connect-src 'self'");
  expect(ipv6Development).not.toContain('ws://[::1]:5173');
  expect(ipv6Development).not.toContain('[::1]');
  expect(contentSecurityPolicy(undefined, undefined)).toContain("connect-src 'self'");
});

it('admits only the two scoped HTTP entry points', () => {
  const endpoint = 'http://127.0.0.1:43981';
  const method = (path: string) => expectedHttpMethod(new URL(path, endpoint));
  expect(method('/api/greeting?name=Ada+%26+Bob')).toBe('GET');
  expect(method('/api/greeting?name=')).toBe('GET');
  expect(method('/api/greeting')).toBeUndefined();
  expect(method('/api/greeting?name=Ada&name=Bob')).toBeUndefined();
  expect(method(`/api/greeting?name=${'A'.repeat(81)}`)).toBeUndefined();
  expect(method('/api/greeting?name=Ada&extra=true')).toBeUndefined();
  expect(method('/api/v1/auth/ws-ticket')).toBe('POST');
  expect(method('/api/v1/auth/ws-ticket?extra=true')).toBeUndefined();
  expect(method('/api/v1/arbitrary')).toBeUndefined();
});

type BeforeRequestDetails = { url: string; initiatorOrigin?: string };
type BeforeRequestResponse = { cancel?: boolean };
type BeforeRequestListener = (
  details: BeforeRequestDetails,
  callback: (response: BeforeRequestResponse) => void,
) => void;

type BeforeSendHeadersDetails = {
  url: string;
  method: string;
  resourceType: string;
  initiatorOrigin?: string;
  webContentsId?: number;
  frame?: WebFrameMain | null;
  requestHeaders: Record<string, string>;
};
type BeforeSendHeadersResponse = {
  cancel?: boolean;
  requestHeaders?: Record<string, string>;
};
type BeforeSendHeadersListener = (
  details: BeforeSendHeadersDetails,
  callback: (response: BeforeSendHeadersResponse) => void,
) => void;

type HeadersReceivedDetails = {
  url: string;
  resourceType: string;
  statusCode: number;
  responseHeaders?: Record<string, string[]>;
};
type HeadersReceivedResponse = {
  cancel?: boolean;
  responseHeaders?: Record<string, string[]>;
};
type HeadersReceivedListener = (
  details: HeadersReceivedDetails,
  callback: (response: HeadersReceivedResponse) => void,
) => void;

type PermissionCheckListener = (
  webContents: WebContents | null,
  permission: string,
  requestingOrigin: string,
  details: { isMainFrame: boolean },
) => boolean;

type PermissionRequestListener = (
  webContents: WebContents,
  permission: string,
  callback: (granted: boolean) => void,
  details: { isMainFrame: boolean; requestingUrl: string },
) => void;

type ProtocolHandler = (request: Request) => Response | Promise<Response>;

function createMockSession() {
  let onBeforeRequestListener: BeforeRequestListener | undefined;
  let onBeforeSendHeadersListener: BeforeSendHeadersListener | undefined;
  let onHeadersReceivedListener: HeadersReceivedListener | undefined;
  let permissionCheckListener: PermissionCheckListener | undefined;
  let permissionRequestListener: PermissionRequestListener | undefined;
  const protocols = new Map<string, ProtocolHandler>();

  const session = {
    webRequest: {
      onBeforeRequest: (listener: BeforeRequestListener) => {
        onBeforeRequestListener = listener;
      },
      onBeforeSendHeaders: (listener: BeforeSendHeadersListener) => {
        onBeforeSendHeadersListener = listener;
      },
      onHeadersReceived: (listener: HeadersReceivedListener) => {
        onHeadersReceivedListener = listener;
      },
    },
    setPermissionCheckHandler: (listener: PermissionCheckListener) => {
      permissionCheckListener = listener;
    },
    setPermissionRequestHandler: (listener: PermissionRequestListener) => {
      permissionRequestListener = listener;
    },
    protocol: {
      handle: (scheme: string, handler: ProtocolHandler) => {
        protocols.set(scheme, handler);
      },
    },
    fetch: async (url: string, init?: { method?: string }) => {
      const data = await readFile(fileURLToPath(url), 'utf-8');
      return new Response(init?.method === 'HEAD' ? null : data, {
        status: 200,
        headers: {
          'Content-Type': url.toLowerCase().endsWith('.html') ? 'text/html' : 'text/javascript',
        },
      });
    },
  };

  return {
    session: session as unknown as Session,
    beforeRequest(details: BeforeRequestDetails): BeforeRequestResponse {
      let result: BeforeRequestResponse = {};
      expect(onBeforeRequestListener).toBeDefined();
      onBeforeRequestListener?.(details, (response) => {
        result = response;
      });
      return result;
    },
    beforeSendHeaders(details: BeforeSendHeadersDetails): BeforeSendHeadersResponse {
      let result: BeforeSendHeadersResponse = {};
      expect(onBeforeSendHeadersListener).toBeDefined();
      onBeforeSendHeadersListener?.(details, (response) => {
        result = response;
      });
      return result;
    },
    headersReceived(details: HeadersReceivedDetails): HeadersReceivedResponse {
      let result: HeadersReceivedResponse = {};
      expect(onHeadersReceivedListener).toBeDefined();
      onHeadersReceivedListener?.(details, (response) => {
        result = response;
      });
      return result;
    },
    checkPermission(
      webContents: WebContents | null,
      permission: string,
      requestingOrigin: string,
      isMainFrame: boolean,
    ): boolean {
      expect(permissionCheckListener).toBeDefined();
      return (
        permissionCheckListener?.(webContents, permission, requestingOrigin, { isMainFrame }) ??
        false
      );
    },
    requestPermission(
      webContents: WebContents,
      permission: string,
      requestingUrl: string,
      isMainFrame: boolean,
    ): boolean {
      expect(permissionRequestListener).toBeDefined();
      const callback = vi.fn<(granted: boolean) => void>();
      permissionRequestListener?.(webContents, permission, callback, {
        isMainFrame,
        requestingUrl,
      });
      expect(callback).toHaveBeenCalledOnce();
      return callback.mock.calls[0]?.[0] ?? false;
    },
    protocolHandler(scheme: string): ProtocolHandler {
      const handler = protocols.get(scheme);
      expect(handler).toBeDefined();
      if (!handler) {
        throw new Error(`Missing protocol handler for ${scheme}.`);
      }
      return handler;
    },
  };
}

it('injects the sidecar bearer only for trusted main-frame endpoints and permissions', () => {
  const endpoint = 'http://127.0.0.1:43981';
  const wsEndpoint = 'ws://127.0.0.1:43981';
  const rendererURL = 'app://local/index.html';
  const rendererOrigin = 'app://local';
  const authorization = 'Bearer test-sidecar-token';
  const policy = contentSecurityPolicy(undefined, endpoint);
  const mainFrame = { url: rendererURL, parent: null, frames: [] as WebFrameMain[] };
  const primary = mainFrame as unknown as WebFrameMain;
  const child = { url: rendererURL, parent: primary, frames: [] } as unknown as WebFrameMain;
  const contentsEmitter = Object.assign(new EventEmitter(), {
    id: 7,
    mainFrame: primary,
    isDestroyed: () => false,
  });
  const contents = contentsEmitter as unknown as WebContents;
  const otherContents = { id: 8 } as unknown as WebContents;

  let activeConnection: SidecarConnection | undefined = { endpoint, authorization };
  const sidecar: SidecarChild = {
    ready: Promise.resolve(endpoint),
    connection: () => activeConnection,
    stop: () => Promise.resolve({ code: 0, signal: null }),
  };

  const mock = createMockSession();
  const trustedMainFrame = createMainFrameGuard(contents, rendererURL);
  installRendererAccess(mock.session, {
    contents,
    trustedMainFrame,
    rendererURL,
    development: undefined,
    endpoint,
    sidecar,
    policy,
  });

  const greetingUrl = `${endpoint}/api/greeting?name=Ada`;
  const ticketUrl = `${endpoint}/api/v1/auth/ws-ticket`;
  const spaceId = 'sp_0123456789abcdef0123456789abcdef';
  const noteId = 'nt_0123456789abcdef0123456789abcdef';
  const collabUrl = `${wsEndpoint}/api/v1/spaces/${spaceId}/notes/${noteId}/collab`;

  // Trusted main-frame XHR requests receive Bearer injection.
  expect(mock.beforeRequest({ url: greetingUrl, initiatorOrigin: rendererOrigin })).toEqual({
    cancel: false,
  });
  const greetingHeaders = mock.beforeSendHeaders({
    url: greetingUrl,
    method: 'GET',
    resourceType: 'xhr',
    initiatorOrigin: rendererOrigin,
    webContentsId: 7,
    frame: primary,
    requestHeaders: { Origin: rendererOrigin },
  });
  expect(greetingHeaders.cancel).toBeUndefined();
  expect(greetingHeaders.requestHeaders?.Authorization).toBe(authorization);

  const ticketHeaders = mock.beforeSendHeaders({
    url: ticketUrl,
    method: 'POST',
    resourceType: 'xhr',
    initiatorOrigin: rendererOrigin,
    webContentsId: 7,
    frame: primary,
    requestHeaders: { Origin: rendererOrigin, 'Content-Type': 'application/json' },
  });
  expect(ticketHeaders.cancel).toBeUndefined();
  expect(ticketHeaders.requestHeaders?.Authorization).toBe(authorization);

  // Redirects are cancelled to prevent forwarding injected headers; 304 and 200 are allowed.
  for (const statusCode of [301, 302, 307, 308]) {
    const response = mock.headersReceived({ url: greetingUrl, resourceType: 'xhr', statusCode });
    expect(response).toEqual({ cancel: true });
  }
  const notModified = mock.headersReceived({
    url: greetingUrl,
    resourceType: 'xhr',
    statusCode: 304,
  });
  expect(notModified).toEqual({});
  const okResponse = mock.headersReceived({
    url: greetingUrl,
    resourceType: 'xhr',
    statusCode: 200,
  });
  expect(okResponse).toEqual({});

  // OPTIONS preflights pass without Bearer when matching the expected method, and fail otherwise.
  expect(
    mock.beforeSendHeaders({
      url: greetingUrl,
      method: 'OPTIONS',
      resourceType: 'xhr',
      initiatorOrigin: rendererOrigin,
      requestHeaders: { Origin: rendererOrigin, 'Access-Control-Request-Method': 'GET' },
    }),
  ).toEqual({ cancel: false });
  expect(
    mock.beforeSendHeaders({
      url: ticketUrl,
      method: 'OPTIONS',
      resourceType: 'xhr',
      initiatorOrigin: rendererOrigin,
      requestHeaders: { Origin: rendererOrigin, 'Access-Control-Request-Method': 'POST' },
    }),
  ).toEqual({ cancel: false });
  expect(
    mock.beforeSendHeaders({
      url: greetingUrl,
      method: 'OPTIONS',
      resourceType: 'xhr',
      initiatorOrigin: rendererOrigin,
      requestHeaders: { Origin: rendererOrigin, 'Access-Control-Request-Method': 'POST' },
    }),
  ).toEqual({ cancel: true });

  // WebSocket collab upgrades pass without Bearer injection; malformed ws URLs are cancelled.
  expect(mock.beforeRequest({ url: collabUrl, initiatorOrigin: rendererOrigin })).toEqual({
    cancel: false,
  });
  const wsResult = mock.beforeSendHeaders({
    url: collabUrl,
    method: 'GET',
    resourceType: 'webSocket',
    initiatorOrigin: rendererOrigin,
    webContentsId: 7,
    frame: primary,
    requestHeaders: { Origin: rendererOrigin },
  });
  expect(wsResult).toEqual({ cancel: false });
  expect(wsResult.requestHeaders).toBeUndefined();
  expect(
    mock.beforeSendHeaders({
      url: `${collabUrl}?token=leak`,
      method: 'GET',
      resourceType: 'webSocket',
      initiatorOrigin: rendererOrigin,
      webContentsId: 7,
      frame: primary,
      requestHeaders: { Origin: rendererOrigin },
    }),
  ).toEqual({ cancel: true });

  // Navigations, non-XHR resources, subframes, foreign webContents, other ports and
  // pre-existing Authorization headers are denied without injecting the bearer.
  for (const resourceType of ['mainFrame', 'subFrame', 'script']) {
    expect(
      mock.beforeSendHeaders({
        url: greetingUrl,
        method: 'GET',
        resourceType,
        initiatorOrigin: rendererOrigin,
        webContentsId: 7,
        frame: primary,
        requestHeaders: { Origin: rendererOrigin },
      }),
    ).toEqual({ cancel: true });
  }
  expect(
    mock.beforeSendHeaders({
      url: greetingUrl,
      method: 'GET',
      resourceType: 'xhr',
      initiatorOrigin: rendererOrigin,
      webContentsId: 7,
      frame: child,
      requestHeaders: { Origin: rendererOrigin },
    }),
  ).toEqual({ cancel: true });
  expect(
    mock.beforeSendHeaders({
      url: greetingUrl,
      method: 'GET',
      resourceType: 'xhr',
      initiatorOrigin: rendererOrigin,
      webContentsId: 99,
      frame: primary,
      requestHeaders: { Origin: rendererOrigin },
    }),
  ).toEqual({ cancel: true });

  const otherPortUrl = 'http://127.0.0.1:43982/api/greeting?name=Ada';
  expect(mock.beforeRequest({ url: otherPortUrl, initiatorOrigin: rendererOrigin })).toEqual({
    cancel: true,
  });
  expect(
    mock.beforeSendHeaders({
      url: otherPortUrl,
      method: 'GET',
      resourceType: 'xhr',
      initiatorOrigin: rendererOrigin,
      webContentsId: 7,
      frame: primary,
      requestHeaders: { Origin: rendererOrigin },
    }),
  ).toEqual({});

  for (const authHeader of ['Authorization', 'authorization']) {
    expect(
      mock.beforeSendHeaders({
        url: greetingUrl,
        method: 'GET',
        resourceType: 'xhr',
        initiatorOrigin: rendererOrigin,
        webContentsId: 7,
        frame: primary,
        requestHeaders: { Origin: rendererOrigin, [authHeader]: 'Bearer spoofed' },
      }),
    ).toEqual({ cancel: true });
  }

  // Permission checks and requests allow only loopback-network from the trusted main frame.
  expect(mock.checkPermission(contents, 'loopback-network', rendererURL, true)).toBe(true);
  expect(mock.requestPermission(contents, 'loopback-network', rendererURL, true)).toBe(true);
  expect(mock.checkPermission(contents, 'local-network', rendererURL, true)).toBe(false);
  expect(mock.requestPermission(contents, 'local-network', rendererURL, true)).toBe(false);
  expect(mock.checkPermission(contents, 'loopback-network', rendererURL, false)).toBe(false);
  expect(mock.requestPermission(contents, 'loopback-network', rendererURL, false)).toBe(false);
  expect(mock.checkPermission(contents, 'loopback-network', 'https://evil.example/', true)).toBe(
    false,
  );
  expect(mock.requestPermission(contents, 'loopback-network', 'https://evil.example/', true)).toBe(
    false,
  );
  expect(mock.checkPermission(otherContents, 'loopback-network', rendererURL, true)).toBe(false);
  expect(mock.checkPermission(null, 'loopback-network', rendererURL, true)).toBe(false);

  // Revoking the sidecar connection immediately blocks requests, bearer injection and permissions.
  activeConnection = undefined;
  expect(mock.beforeRequest({ url: greetingUrl, initiatorOrigin: rendererOrigin })).toEqual({
    cancel: true,
  });
  expect(
    mock.beforeSendHeaders({
      url: greetingUrl,
      method: 'GET',
      resourceType: 'xhr',
      initiatorOrigin: rendererOrigin,
      webContentsId: 7,
      frame: primary,
      requestHeaders: { Origin: rendererOrigin },
    }),
  ).toEqual({ cancel: true });
  expect(mock.checkPermission(contents, 'loopback-network', rendererURL, true)).toBe(false);
  expect(mock.requestPermission(contents, 'loopback-network', rendererURL, true)).toBe(false);

  // Once a subframe is created, even the main frame loses access and loopback permission.
  activeConnection = { endpoint, authorization };
  contentsEmitter.emit('frame-created', {}, { frame: child });
  expect(
    mock.beforeSendHeaders({
      url: greetingUrl,
      method: 'GET',
      resourceType: 'xhr',
      initiatorOrigin: rendererOrigin,
      webContentsId: 7,
      frame: primary,
      requestHeaders: { Origin: rendererOrigin },
    }),
  ).toEqual({ cancel: true });
  expect(mock.checkPermission(contents, 'loopback-network', rendererURL, true)).toBe(false);
});

it('enforces development origin, bearer isolation and CSP replacement', () => {
  const endpoint = 'http://127.0.0.1:43981';
  const development = new URL('http://localhost:5173/');
  const rendererURL = development.href;
  const rendererOrigin = development.origin;
  const authorization = 'Bearer dev-sidecar-token';
  const policy = contentSecurityPolicy(development, endpoint);
  const mainFrame = { url: rendererURL, parent: null, frames: [] as WebFrameMain[] };
  const primary = mainFrame as unknown as WebFrameMain;
  const contentsEmitter = Object.assign(new EventEmitter(), {
    id: 11,
    mainFrame: primary,
    isDestroyed: () => false,
  });
  const contents = contentsEmitter as unknown as WebContents;

  const sidecar: SidecarChild = {
    ready: Promise.resolve(endpoint),
    connection: () => ({ endpoint, authorization }),
    stop: () => Promise.resolve({ code: 0, signal: null }),
  };

  const mock = createMockSession();
  const trustedMainFrame = createMainFrameGuard(contents, rendererURL);
  installRendererAccess(mock.session, {
    contents,
    trustedMainFrame,
    rendererURL,
    development,
    endpoint,
    sidecar,
    policy,
  });

  const devScriptUrl = 'http://localhost:5173/src/main.tsx';
  const devHmrUrl = 'ws://localhost:5173/?token=hmr';
  const greetingUrl = `${endpoint}/api/greeting?name=Ada`;

  // Development HTTP and HMR WebSocket origins pass while third-party origins are blocked.
  expect(mock.beforeRequest({ url: devScriptUrl, initiatorOrigin: rendererOrigin })).toEqual({});
  expect(mock.beforeRequest({ url: devHmrUrl, initiatorOrigin: rendererOrigin })).toEqual({});
  expect(
    mock.beforeRequest({ url: 'https://evil.example/script.js', initiatorOrigin: rendererOrigin }),
  ).toEqual({ cancel: true });
  expect(
    mock.beforeRequest({
      url: 'http://127.0.0.1:5173/src/main.tsx',
      initiatorOrigin: rendererOrigin,
    }),
  ).toEqual({ cancel: true });
  expect(mock.beforeRequest({ url: greetingUrl, initiatorOrigin: rendererOrigin })).toEqual({
    cancel: false,
  });

  // Development and HMR requests never receive the sidecar bearer; sidecar requests still do.
  const devHttpHeaders = mock.beforeSendHeaders({
    url: devScriptUrl,
    method: 'GET',
    resourceType: 'script',
    initiatorOrigin: rendererOrigin,
    webContentsId: 11,
    frame: primary,
    requestHeaders: { Origin: rendererOrigin },
  });
  expect(devHttpHeaders).toEqual({});

  const devHmrHeaders = mock.beforeSendHeaders({
    url: devHmrUrl,
    method: 'GET',
    resourceType: 'webSocket',
    initiatorOrigin: rendererOrigin,
    webContentsId: 11,
    frame: primary,
    requestHeaders: { Origin: rendererOrigin },
  });
  expect(devHmrHeaders).toEqual({});

  const sidecarHeaders = mock.beforeSendHeaders({
    url: greetingUrl,
    method: 'GET',
    resourceType: 'xhr',
    initiatorOrigin: rendererOrigin,
    webContentsId: 11,
    frame: primary,
    requestHeaders: { Origin: rendererOrigin },
  });
  expect(sidecarHeaders.cancel).toBeUndefined();
  expect(sidecarHeaders.requestHeaders?.Authorization).toBe(authorization);

  // Trusted mainFrame responses strip case-variant CSP headers and enforce the strict policy.
  const mainFrameHeaders = mock.headersReceived({
    url: rendererURL,
    resourceType: 'mainFrame',
    statusCode: 200,
    responseHeaders: {
      'content-security-policy': ['default-src *'],
      'Content-Security-Policy': ["script-src 'unsafe-eval'"],
      'CONTENT-SECURITY-POLICY': ['object-src *'],
      'X-Dev-Server': ['vite'],
    },
  });
  expect(mainFrameHeaders).toEqual({
    responseHeaders: {
      'X-Dev-Server': ['vite'],
      'Content-Security-Policy': [policy],
    },
  });

  // Non-mainFrame and untrusted URL responses are left untouched.
  expect(
    mock.headersReceived({
      url: devScriptUrl,
      resourceType: 'script',
      statusCode: 200,
      responseHeaders: { 'content-security-policy': ['default-src *'] },
    }),
  ).toEqual({});
  expect(
    mock.headersReceived({
      url: 'https://evil.example/',
      resourceType: 'mainFrame',
      statusCode: 200,
      responseHeaders: { 'content-security-policy': ['default-src *'] },
    }),
  ).toEqual({});
  expect(
    mock.headersReceived({
      url: 'http://127.0.0.1:5173/',
      resourceType: 'mainFrame',
      statusCode: 200,
      responseHeaders: { 'content-security-policy': ['default-src *'] },
    }),
  ).toEqual({});
});

it('serves in-root HTML with CSP via app:// and blocks traversal or POST', async () => {
  const base = await mkdtemp(join(tmpdir(), 'notarium-renderer-protocol-'));
  try {
    const rendererRoot = join(base, 'renderer');
    await mkdir(join(rendererRoot, 'subdir'), { recursive: true });
    await writeFile(join(rendererRoot, 'index.html'), '<!doctype html><title>ok</title>');
    await writeFile(join(rendererRoot, 'UPPER.HTML'), '<!doctype html><title>upper</title>');
    await writeFile(join(rendererRoot, 'app.js'), 'console.log("ok");');
    await writeFile(join(base, 'secret.txt'), 'outside-root');
    await symlink(join(base, 'secret.txt'), join(rendererRoot, 'escape.html'));

    const policy = contentSecurityPolicy(undefined, 'http://127.0.0.1:43981');
    const mock = createMockSession();
    await registerRendererProtocol(mock.session, rendererRoot, policy);
    const handle = mock.protocolHandler('app');

    const rootResponse = await handle(new Request('app://local/'));
    expect(rootResponse.status).toBe(200);
    expect(rootResponse.headers.get('Content-Security-Policy')).toBe(policy);
    expect(await rootResponse.text()).toContain('<title>ok</title>');

    const headResponse = await handle(new Request('app://local/index.html', { method: 'HEAD' }));
    expect(headResponse.status).toBe(200);
    expect(headResponse.headers.get('Content-Security-Policy')).toBe(policy);

    const upperResponse = await handle(new Request('app://local/UPPER.HTML'));
    expect(upperResponse.status).toBe(200);
    expect(upperResponse.headers.get('Content-Security-Policy')).toBe(policy);

    const scriptResponse = await handle(new Request('app://local/app.js'));
    expect(scriptResponse.status).toBe(200);
    expect(scriptResponse.headers.get('Content-Security-Policy')).toBeNull();

    for (const forbidden of [
      'app://evil/index.html',
      'app://local/%2e%2e%2fsecret.txt',
      'app://local/escape.html',
      'app://local/subdir',
    ]) {
      const response = await handle(new Request(forbidden));
      expect(response.status, forbidden).toBe(403);
    }

    const postResponse = await handle(new Request('app://local/index.html', { method: 'POST' }));
    expect(postResponse.status).toBe(405);

    const missingResponse = await handle(new Request('app://local/missing.html'));
    expect(missingResponse.status).toBe(404);
  } finally {
    await rm(base, { recursive: true, force: true });
  }
});

it('declares a baseline meta CSP in renderer index.html without frame-ancestors', async () => {
  const html = await readFile(resolve(import.meta.dirname, '../renderer/index.html'), 'utf-8');
  const match = /<meta\s+http-equiv="Content-Security-Policy"\s+content="([^"]+)"\s*\/>/.exec(html);
  expect(match?.[1]).toBeDefined();
  const metaPolicy = match?.[1] ?? '';
  expect(metaPolicy).toContain("default-src 'self'");
  expect(metaPolicy).toContain("script-src 'self' 'unsafe-inline'");
  expect(metaPolicy).toContain("script-src-attr 'none'");
  expect(metaPolicy).toContain("object-src 'none'");
  expect(metaPolicy).toContain("frame-src 'none'");
  expect(metaPolicy).toContain("form-action 'none'");
  expect(metaPolicy).toContain(
    "connect-src 'self' http://127.0.0.1:* ws://127.0.0.1:* ws://localhost:*",
  );
  expect(html).not.toContain('[::1]');
  expect(metaPolicy).not.toContain('frame-ancestors');
});
