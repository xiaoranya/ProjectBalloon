import { beforeEach, describe, expect, it, vi } from 'vitest';
import { nextTick } from 'vue';
import { resolveContestSelection, useContestScope } from './useContestScope';
import { contestApi } from '../api/contest';
import type { ContestResponse } from '../api/types';

const route = vi.hoisted(() => ({ query: {} as Record<string, string> }));
const replace = vi.hoisted(() => vi.fn(async () => undefined));

vi.mock('vue-router', () => ({
  useRoute: () => route,
  useRouter: () => ({ replace }),
}));
vi.mock('../api/contest', () => ({
  contestApi: { listContests: vi.fn() },
}));

function contest(id: number): ContestResponse {
  return { id, name: `Contest ${id}` } as ContestResponse;
}

describe('resolveContestSelection', () => {
  const contests = [contest(2), contest(9)];

  it('keeps a requested contest the account can see', () => {
    expect(resolveContestSelection(contests, 9)).toBe(9);
  });

  it('falls back to the newest contest for an unknown or missing id', () => {
    expect(resolveContestSelection(contests, 404)).toBe(2);
    expect(resolveContestSelection(contests, null)).toBe(2);
    expect(resolveContestSelection(contests, undefined)).toBe(2);
    expect(resolveContestSelection([], 9)).toBeNull();
  });
});

describe('useContestScope', () => {
  beforeEach(() => {
    route.query = {};
    replace.mockClear();
    vi.mocked(contestApi.listContests).mockResolvedValue({
      content: [contest(2), contest(9)],
      page: 0,
      size: 50,
      totalElements: 2,
      totalPages: 1,
    });
  });

  it('seeds the selection from the query string', async () => {
    route.query = { contestId: '9' };
    const scope = useContestScope();
    await expect(scope.loadContests()).resolves.toBe(9);
    expect(scope.contestId.value).toBe(9);
    expect(scope.contests.value).toHaveLength(2);
  });

  it('mirrors a switch into the query while keeping other parameters', async () => {
    route.query = { contestId: '2', status: 'PENDING' };
    const scope = useContestScope();
    await scope.loadContests();
    await nextTick();

    await scope.selectContest(9);
    expect(scope.contestId.value).toBe(9);
    expect(replace).toHaveBeenCalledWith({
      query: { contestId: '9', status: 'PENDING' },
    });
  });

  it('drops the parameter when the selection is cleared', async () => {
    const scope = useContestScope();
    await scope.loadContests();
    await scope.selectContest(null, { status: 'ALL' });
    expect(replace).toHaveBeenCalledWith({ query: { contestId: undefined, status: 'ALL' } });
  });
});
