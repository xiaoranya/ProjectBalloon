import { onScopeDispose, ref } from 'vue';
import {
  subscribeContestEvents,
  type ContestRealtimeOptions,
  type ContestRealtimeSubscription,
} from '../realtime/contest-events';

/**
 * One contest event stream per view, with the bookkeeping every workspace view
 * used to repeat: drop the previous subscription, expose the connection flag,
 * tear the stream down when the component goes away (P3-087).
 *
 * Call it in `setup` so the scope-dispose hook can own the teardown; a view that
 * reconnects (usually after a contest switch) just calls `connect` again.
 */
export function useContestRealtime() {
  const connected = ref(false);
  let subscription: ContestRealtimeSubscription | null = null;

  function stop(): void {
    subscription?.stop();
    subscription = null;
    connected.value = false;
  }

  /** Starts a stream, replacing whatever was subscribed before. */
  function connect(options: ContestRealtimeOptions): void {
    stop();
    subscription = subscribeContestEvents({
      ...options,
      onConnectionChange: (value) => {
        connected.value = value;
        options.onConnectionChange?.(value);
      },
    });
  }

  onScopeDispose(stop);

  return { connected, connect, stop };
}
