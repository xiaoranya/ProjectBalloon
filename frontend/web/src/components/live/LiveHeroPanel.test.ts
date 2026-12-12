import { mount } from '@vue/test-utils';
import { afterEach, describe, expect, it, vi } from 'vitest';
import LiveHeroPanel from './LiveHeroPanel.vue';

describe('LiveHeroPanel', () => {
  afterEach(() => vi.useRealTimers());

  it('pulses when the key changes and clears the timeout on unmount', async () => {
    vi.useFakeTimers();
    const wrapper = mount(LiveHeroPanel, {
      props: { variant: 'freeze', title: '00:10:00', pulseKey: 'a' },
    });

    await wrapper.setProps({ pulseKey: 'b' });
    expect(wrapper.classes()).toContain('hero-pulse');
    expect(vi.getTimerCount()).toBe(1);

    // An unmounted panel used to keep the timeout alive until it fired, so a
    // re-mounting screen leaked one timer per scene (P3-100).
    wrapper.unmount();
    expect(vi.getTimerCount()).toBe(0);
  });
});
