import type {
  ParticipationType,
  TeamBatchImportRequest,
  TeamMemberRequest,
} from '../../api/team-import';
import { translate as t } from '../../i18n';
import { randomId } from '../../utils/browser';

/**
 * Draft model behind the team-import screen: the JSON in the textarea, the
 * editable rows beside it, and the per-batch request rows all describe the same
 * team, so the normalising and validating rules live here instead of inside the
 * 666-line view (P3-087).
 */

export interface MemberDraft extends TeamMemberRequest {
  clientId: string;
}

export interface TeamDraft {
  clientId: string;
  name: string;
  school: string;
  seatNo: string;
  groupName: string;
  star: boolean;
  username: string;
  initialPassword: string;
  members: MemberDraft[];
}

export interface BatchResult {
  number: number;
  range: string;
  idempotencyKey: string;
  status: 'PENDING' | 'SUCCESS' | 'FAILED' | 'SKIPPED';
  batchId: string;
  message: string;
}

export interface CredentialResult {
  inputIndex: number;
  teamName: string;
  username: string;
  initialPassword: string;
  teamId: number;
  userId: number | null;
}

/** Teams are submitted in independent atomic batches of at most this size. */
export const TEAM_IMPORT_BATCH_SIZE = 100;

export function blankMember(): MemberDraft {
  return { clientId: randomId(), name: '', email: null, phone: null, roleName: null };
}

export function blankTeam(): TeamDraft {
  return {
    clientId: randomId(),
    name: '',
    school: '',
    seatNo: '',
    groupName: '',
    star: false,
    username: '',
    initialPassword: '',
    members: [],
  };
}

function text(value: unknown): string {
  return typeof value === 'string' ? value : '';
}

function nullable(value: string): string | null {
  return value.trim() || null;
}

export function normalizeTeam(value: unknown): TeamDraft {
  const row = value && typeof value === 'object' ? (value as Record<string, unknown>) : {};
  const members = Array.isArray(row.members) ? row.members : [];
  return {
    clientId: randomId(),
    name: text(row.name),
    school: text(row.school),
    seatNo: text(row.seatNo),
    groupName: text(row.groupName),
    star: row.star === true,
    username: text(row.username),
    initialPassword: text(row.initialPassword),
    members: members.map((value) => {
      const member = value && typeof value === 'object' ? (value as Record<string, unknown>) : {};
      return {
        clientId: randomId(),
        name: text(member.name),
        email: nullable(text(member.email)),
        phone: nullable(text(member.phone)),
        roleName: nullable(text(member.roleName)),
      };
    }),
  };
}

/** JSON text → drafts. Throws when the payload is not a non-empty array. */
export function parseDrafts(source: string): TeamDraft[] {
  const parsed: unknown = JSON.parse(source);
  if (!Array.isArray(parsed) || parsed.length === 0)
    throw new Error(t('请输入至少一支队伍的 JSON 数组'));
  return parsed.map(normalizeTeam);
}

/** Drafts → JSON text, without the client-only ids. */
export function serializeDrafts(drafts: readonly TeamDraft[]): string {
  return JSON.stringify(
    drafts.map(({ clientId: _id, members, ...team }) => ({
      ...team,
      members: members.map(({ clientId: _memberId, ...member }) => member),
    })),
    null,
    2,
  );
}

export function exampleDraftsJson(): string {
  return JSON.stringify(
    [
      {
        name: 'Alpha',
        school: 'Example University',
        seatNo: 'A-01',
        groupName: 'Regional',
        star: false,
        username: 'alpha-team',
        initialPassword: 'ChangeMe123!',
        members: [{ name: 'Alice', email: 'alice@example.com', phone: '', roleName: t('队员') }],
      },
    ],
    null,
    2,
  );
}

/** Field-level problems for one team; empty means the row may be submitted. */
export function teamErrors(team: TeamDraft): string[] {
  const errors: string[] = [];
  if (!team.name.trim()) errors.push(t('队名必填'));
  if (team.name.trim().length > 255) errors.push(t('队名最多 255 字符'));
  if (!/^[A-Za-z0-9._-]{3,64}$/.test(team.username.trim()))
    errors.push(t('登录名需为 3–64 位字母、数字、点、下划线或横线'));
  if (team.initialPassword.length < 8 || team.initialPassword.length > 128)
    errors.push(t('初始密码需为 8–128 字符'));
  if (team.groupName.trim().length > 128) errors.push(t('分组最多 128 字符'));
  return errors;
}

/** Rows the backend contract actually accepts for one atomic batch. */
export function requestRows(chunk: readonly TeamDraft[]): TeamBatchImportRequest['teams'] {
  return chunk.map((team) => ({
    name: team.name.trim(),
    school: nullable(team.school),
    seatNo: nullable(team.seatNo),
    groupName: nullable(team.groupName),
    star: team.star,
    username: team.username.trim().toLowerCase(),
    initialPassword: team.initialPassword,
  }));
}

export function plannedBatchCount(drafts: readonly TeamDraft[]): number {
  return Math.ceil(drafts.length / TEAM_IMPORT_BATCH_SIZE);
}

export function chunkDrafts(drafts: readonly TeamDraft[]): TeamDraft[][] {
  return Array.from({ length: plannedBatchCount(drafts) }, (_, index) =>
    drafts.slice(index * TEAM_IMPORT_BATCH_SIZE, (index + 1) * TEAM_IMPORT_BATCH_SIZE),
  );
}

/** `prefix-part-N-uuid`, truncated so the whole key stays within 128 chars. */
export function makeBatchKey(prefix: string, batchNumber: number): string {
  const suffix = `-part-${batchNumber}-${randomId()}`;
  return `${prefix.slice(0, 128 - suffix.length)}${suffix}`;
}

export function participationTypeOf(contestId: number | null, value: ParticipationType) {
  return contestId === null ? null : value;
}
