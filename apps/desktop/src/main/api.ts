export function selectComposeTarget(
  packaged: boolean,
  value: string | undefined,
): string | undefined {
  if (packaged) {
    return undefined;
  }
  return parseComposeTarget(value);
}

export function parseComposeTarget(value: string | undefined): string | undefined {
  if (value === undefined) {
    return undefined;
  }
  // Check for a bare authority before URL normalization can remove a path.
  const url = /^https?:\/\/[^/\\@?#\s]+\/?$/i.test(value) && URL.parse(value);
  if (!url) {
    throw new Error('DEVKIT_API_TARGET must be an HTTP(S) origin without credentials.');
  }
  return url.origin;
}
