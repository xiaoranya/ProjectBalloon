/**
 * Landing-page guard for the `redirect` query parameter.
 *
 * `router.replace(redirect)` accepts any string, including protocol-relative
 * `//elsewhere` targets, so a crafted login link could bounce a signed-in user
 * off-site or into a surface their role cannot use. Both login views share this
 * predicate instead of open-coding prefix checks (P3-099).
 */
export function matchesAllowedPrefix(target: string, prefixes: Iterable<string>): boolean {
  // Must be a same-origin absolute path: reject `//host`, `/\host` and bare
  // relative targets.
  if (!target.startsWith('/') || target.startsWith('//') || target.startsWith('/\\')) return false;
  for (const prefix of prefixes) {
    if (target === prefix || target.startsWith(`${prefix}/`)) return true;
  }
  return false;
}
