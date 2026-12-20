export const appOrigin = 'app://local';
export const nativeDevelopmentOrigin = 'http://localhost:5173';
export type SidecarOrigin = typeof appOrigin | typeof nativeDevelopmentOrigin;

export function selectRenderer(
  packaged: boolean,
  devURL: string | undefined,
  compose: boolean,
): {
  url: string;
  development: URL | undefined;
  nativeOrigin: SidecarOrigin;
} {
  if (packaged || devURL === undefined) {
    return { url: `${appOrigin}/index.html`, development: undefined, nativeOrigin: appOrigin };
  }
  const development = URL.parse(devURL);
  if (
    !development ||
    development.protocol !== 'http:' ||
    development.username ||
    development.password ||
    !['localhost', '127.0.0.1', '[::1]'].includes(development.hostname)
  ) {
    throw new Error('Development requires a local HTTP renderer origin.');
  }
  if (!compose && development.origin !== nativeDevelopmentOrigin) {
    throw new Error(`Native development requires the ${nativeDevelopmentOrigin} renderer origin.`);
  }
  return { url: development.href, development, nativeOrigin: nativeDevelopmentOrigin };
}

export function isTrustedRendererURL(candidate: string, expected: string): boolean {
  try {
    const target = new URL(candidate);
    const renderer = new URL(expected);
    if (target.username || target.password) {
      return false;
    }
    if (renderer.protocol === 'http:') {
      return target.protocol === 'http:' && target.origin === renderer.origin;
    }
    return (
      `${renderer.protocol}//${renderer.host}` === appOrigin &&
      `${target.protocol}//${target.host}` === appOrigin
    );
  } catch {
    return false;
  }
}
