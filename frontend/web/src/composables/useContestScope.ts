import { ref } from 'vue';
import { useRoute, useRouter } from 'vue-router';
import { contestApi } from '../api/contest';
import type { ContestResponse } from '../api/types';
import { numericQueryId } from '../utils/route-params';

/**
 * Which contest a staff workspace opens on: the `?contestId=` from the link when
 * the account can actually see that contest, otherwise the newest one.
 *
 * Seven views used to open-code this exact three-line block, each with its own
 * idea of whether a 404-able id should survive (P3-087).
 */
export function resolveContestSelection(
  contests: readonly ContestResponse[],
  requested: number | undefined | null,
): number | null {
  if (requested !== undefined && requested !== null) {
    if (contests.some((contest) => contest.id === requested)) return requested;
  }
  return contests[0]?.id ?? null;
}

/**
 * The shared "which contest am I working on" scope: the visible contest list, the
 * current selection, and the query-string sync every workspace view repeats.
 *
 * View-specific state resets and data loading stay in the view — only the parts
 * that were copy-pasted belong here.
 */
export interface LoadContestOptions {
  /**
   * Seed the selection from `?contestId=` (default). Operator-only panels whose
   * contest is not part of the link (host script, live control) pass `false` and
   * always start on the newest contest.
   */
  honorQuery?: boolean;
}

export function useContestScope() {
  const route = useRoute();
  const router = useRouter();
  const contests = ref<ContestResponse[]>([]);
  const contestId = ref<number | null>(null);

  /** Loads the list and seeds the selection from `?contestId=`. Returns the id. */
  async function loadContests(options: LoadContestOptions = {}): Promise<number | null> {
    const page = await contestApi.listContests();
    contests.value = page.content;
    contestId.value = resolveContestSelection(
      contests.value,
      options.honorQuery === false ? null : numericQueryId(route.query.contestId),
    );
    return contestId.value;
  }

  /** Switches contest and mirrors the choice into `?contestId=`, keeping other params. */
  async function selectContest(
    next: number | null,
    extraQuery: Record<string, string | undefined> = {},
  ): Promise<void> {
    contestId.value = next;
    await router.replace({
      query: {
        ...route.query,
        contestId: next === null ? undefined : String(next),
        ...extraQuery,
      },
    });
  }

  return { contests, contestId, loadContests, selectContest };
}
