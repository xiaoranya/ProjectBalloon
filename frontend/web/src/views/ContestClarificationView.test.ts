import { flushPromises, mount } from '@vue/test-utils';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import ContestClarificationView from './ContestClarificationView.vue';

const mocks = vi.hoisted(() => ({
  listProblems: vi.fn(),
  listMine: vi.fn(),
  listPublic: vi.fn(),
  ask: vi.fn(),
  subscribe: vi.fn(),
  success: vi.fn(),
}));
vi.mock('../api/contest', () => ({ contestApi: { listProblems: mocks.listProblems } }));
vi.mock('../api/clarifications', () => ({
  clarificationApi: { listMine: mocks.listMine, listPublic: mocks.listPublic, ask: mocks.ask },
}));
vi.mock('../realtime/contest-events', () => ({ subscribeContestEvents: mocks.subscribe }));
vi.mock('vue-router', () => ({ useRoute: () => ({ params: { contestId: '7' } }) }));
vi.mock('element-plus', async (importOriginal) => {
  const actual = await importOriginal<typeof import('element-plus')>();
  return { ...actual, ElMessage: { success: mocks.success } };
});

const clarification = {
  id: 9,
  contestId: 7,
  teamId: 3,
  teamName: 'Sensitive Team',
  scope: 'GENERAL',
  problemId: null,
  problemAlias: null,
  question: 'Is the input sorted?',
  status: 'ANSWERED',
  reply: 'No.',
  replyVisibility: 'PRIVATE',
  askedByUserId: 44,
  repliedByUserId: 55,
  repliedAt: '2026-07-20T08:03:00Z',
  convertedAnnouncementId: null,
  createdAt: '2026-07-20T08:00:00Z',
  updatedAt: '2026-07-20T08:03:00Z',
  version: 1,
};

const publicClarification = {
  id: 11,
  contestId: 7,
  scope: 'PROBLEM',
  problemId: 2,
  problemAlias: 'A',
  question: 'May we assume 32-bit integers?',
  reply: 'Yes.',
  repliedAt: '2026-07-20T09:03:00Z',
  createdAt: '2026-07-20T09:00:00Z',
  updatedAt: '2026-07-20T09:03:00Z',
};

describe('ContestClarificationView', () => {
  beforeEach(() => {
    mocks.listProblems.mockResolvedValue([{ problemId: 2, alias: 'A', title: 'Balloons' }]);
    mocks.listMine.mockResolvedValue([clarification]);
    mocks.listPublic.mockResolvedValue([publicClarification]);
    mocks.subscribe.mockReturnValue({ stop: vi.fn() });
  });
  afterEach(() => vi.clearAllMocks());

  it('reuses contestApi.listProblems and subscribes only to the team stream', async () => {
    const wrapper = mount(ContestClarificationView);
    await flushPromises();

    expect(mocks.listProblems).toHaveBeenCalledWith(7);
    expect(mocks.listMine).toHaveBeenCalledWith(7);
    expect(mocks.listPublic).toHaveBeenCalledWith(7);
    expect(mocks.subscribe).toHaveBeenCalledWith(
      expect.objectContaining({
        contestId: 7,
        scope: 'TEAM',
        eventTypes: ['CLARIFICATION_UPDATED'],
      }),
    );
    expect(wrapper.text()).toContain('我的问题');
  });

  it('does not expose staff-only team and user identifiers', async () => {
    const wrapper = mount(ContestClarificationView);
    await flushPromises();

    expect(wrapper.text()).toContain('Is the input sorted?');
    expect(wrapper.text()).toContain('No.');
    expect(wrapper.text()).not.toContain('Sensitive Team');
    expect(wrapper.text()).not.toContain('44');
    expect(wrapper.text()).not.toContain('55');
  });

  it('renders public clarifications with a public badge, without duplicating own rows', async () => {
    const wrapper = mount(ContestClarificationView);
    await flushPromises();

    expect(wrapper.text()).toContain('公开答疑');
    expect(wrapper.text()).toContain('May we assume 32-bit integers?');
    expect(wrapper.text()).toContain('Yes.');

    // A public reply that is also in listMine renders once, under 我的问题.
    mocks.listPublic.mockResolvedValue([{ ...publicClarification, id: 9 }]);
    const deduplicated = mount(ContestClarificationView);
    await flushPromises();
    expect(deduplicated.html().split('Is the input sorted?').length - 1).toBe(1);
    expect(deduplicated.text()).not.toContain('May we assume 32-bit integers?');
  });

  it('submits the exact problem-scoped DTO', async () => {
    mocks.ask.mockResolvedValue({
      ...clarification,
      id: 10,
      scope: 'PROBLEM',
      problemId: 2,
      problemAlias: 'A',
    });
    const wrapper = mount(ContestClarificationView);
    await flushPromises();
    const radios = wrapper.findAll('input[type="radio"]');
    await radios[1].setValue(true);
    await flushPromises();
    const select = wrapper.findAllComponents({ name: 'ElSelect' })[0];
    await select.setValue(2);
    await wrapper.find('textarea').setValue('  Need a hint?  ');
    await wrapper.find('form').trigger('submit');
    await flushPromises();

    expect(mocks.ask).toHaveBeenCalledWith(7, {
      scope: 'PROBLEM',
      problemId: 2,
      question: 'Need a hint?',
    });
    expect(mocks.success).toHaveBeenCalledWith('问题已提交');
  });
});
