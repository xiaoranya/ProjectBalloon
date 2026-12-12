/**
 * Stack used by the display surfaces when no custom font is configured.
 *
 * Nothing is vendored in `public/` (no woff2 for Inter or Noto Serif SC), so
 * naming a webfont as the default only ever resolved to whatever the host had
 * installed — on an offline LAN box that was a silent fallback to the browser
 * default. Name the system stack explicitly instead (P3-090).
 */
export const DEFAULT_DISPLAY_FONT =
  "ui-sans-serif, system-ui, 'PingFang SC', 'Microsoft YaHei', sans-serif";
