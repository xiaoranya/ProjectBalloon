import { apiRequest } from './client';
import type {
  ContestResponse,
  ContestProblem,
  PageResponse,
  ScoreboardResponse,
  SubmissionDetail,
  SubmissionSummary,
  SubmitResponse,
} from './types';

export const contestApi = {
  listContests(page = 0, size = 50): Promise<PageResponse<ContestResponse>> {
    return apiRequest(`/api/contests?page=${page}&size=${size}&sort=startAt,desc`);
  },

  getContest(contestId: number): Promise<ContestResponse> {
    return apiRequest(`/api/contests/${contestId}`);
  },

  listProblems(contestId: number, lang?: string): Promise<ContestProblem[]> {
    const query = lang ? `?lang=${encodeURIComponent(lang)}` : '';
    return apiRequest(`/api/contests/${contestId}/problems${query}`);
  },

  submit(
    contestId: number,
    problemId: number,
    language: string,
    source: File,
    idempotencyKey?: string,
  ): Promise<SubmitResponse> {
    const form = new FormData();
    form.append('metadata', JSON.stringify({ problemId, language }));
    form.append('source', source, source.name);
    return apiRequest(`/api/contests/${contestId}/submissions`, {
      method: 'POST',
      body: form,
      ...(idempotencyKey ? { headers: { 'Idempotency-Key': idempotencyKey } } : {}),
    });
  },

  listSubmissions(contestId: number, page = 0): Promise<PageResponse<SubmissionSummary>> {
    return apiRequest(
      `/api/contests/${contestId}/submissions?page=${page}&size=30&sort=submittedAt,desc`,
    );
  },

  getSubmission(contestId: number, submissionId: number): Promise<SubmissionDetail> {
    return apiRequest(`/api/contests/${contestId}/submissions/${submissionId}`);
  },

  getScoreboard(contestId: number): Promise<ScoreboardResponse> {
    return apiRequest(`/api/contests/${contestId}/scoreboard`);
  },
};
