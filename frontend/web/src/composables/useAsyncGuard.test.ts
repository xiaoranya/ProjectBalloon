import { describe, expect, it } from 'vitest';
import { useAsyncGuard } from './useAsyncGuard';

describe('useAsyncGuard', () => {
  it('keeps only the newest generation current', () => {
    const guard = useAsyncGuard();
    const first = guard.begin();
    const second = guard.begin();
    expect(first()).toBe(false);
    expect(second()).toBe(true);
  });

  it('lets a detail fetch join the running generation', () => {
    const guard = useAsyncGuard();
    const list = guard.begin();
    const detail = guard.current();
    expect(list()).toBe(true);
    expect(detail()).toBe(true);
    guard.begin();
    expect(list()).toBe(false);
    expect(detail()).toBe(false);
  });

  it('invalidates in flight work without starting a new generation', () => {
    const guard = useAsyncGuard();
    const ticket = guard.begin();
    guard.invalidate();
    expect(ticket()).toBe(false);
    expect(guard.current()()).toBe(true);
  });
});
