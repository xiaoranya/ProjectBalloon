import type { CredentialResult } from './model';

/**
 * The one copy of the generated team passwords lives in the page memory and
 * leaves through these two paths only (copy / CSV download) — never through
 * storage (P3-087).
 */
export function credentialCsv(credentials: readonly CredentialResult[]): string {
  const rows = credentials.map((row) => [
    row.inputIndex + 1,
    row.teamName,
    row.username,
    row.initialPassword,
    row.teamId,
    row.userId,
  ]);
  return [['inputIndex', 'teamName', 'username', 'initialPassword', 'teamId', 'userId'], ...rows]
    .map((row) => row.map((value) => `"${String(value ?? '').replaceAll('"', '""')}"`).join(','))
    .join('\n');
}

export function credentialFileName(now: Date = new Date()): string {
  return `team-accounts-${now.toISOString().slice(0, 10)}.csv`;
}

/** Downloads the credentials through a temporary object URL. */
export function downloadCredentialCsv(credentials: readonly CredentialResult[]): void {
  const url = URL.createObjectURL(
    new Blob([`\uFEFF${credentialCsv(credentials)}`], { type: 'text/csv;charset=utf-8' }),
  );
  const link = document.createElement('a');
  link.href = url;
  link.download = credentialFileName();
  link.click();
  URL.revokeObjectURL(url);
}
