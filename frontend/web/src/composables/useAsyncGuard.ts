/**
 * Ordering guard for list loads that can overlap: a contest switch, a filter
 * change, or an SSE-triggered refresh can start a request while an older one is
 * still in flight, and the older response must not overwrite the newer state
 * (P3-087).
 *
 *   const guard = useAsyncGuard();
 *   async function load() {
 *     const isCurrent = guard.begin();
 *     const rows = await api.list();
 *     if (!isCurrent()) return;      // a newer load already took over
 *     rows.value = rows;
 *   }
 *
 * `current()` joins the generation that is already running (a detail fetch that
 * belongs to the same load), and `invalidate()` abandons everything in flight
 * without starting a request.
 */
export function useAsyncGuard() {
  let generation = 0;

  function ticket(): () => boolean {
    const mine = generation;
    return () => mine === generation;
  }

  /** Starts a new generation; every earlier ticket is stale from here on. */
  function begin(): () => boolean {
    generation += 1;
    return ticket();
  }

  /** Joins the current generation without bumping it. */
  function current(): () => boolean {
    return ticket();
  }

  /** Abandons the requests in flight (no new request is started). */
  function invalidate(): void {
    generation += 1;
  }

  return { begin, current, invalidate };
}
