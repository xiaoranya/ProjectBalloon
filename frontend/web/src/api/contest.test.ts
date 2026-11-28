import { beforeEach, describe, expect, it, vi } from 'vitest';
import { contestApi } from './contest';
import { clearCsrfToken } from './client';

function jsonResponse(body: unknown, status = 200) {
  return new Response(JSON.stringify(body), {
    status,
    headers: { 'content-type': 'application/json' },
  });
}

describe('contest API contract', () => {
  beforeEach(() => {
    clearCsrfToken();
    vi.stubGlobal('fetch', vi.fn());
  });

  it('uses contest-scoped submission detail URLs', async () => {
    vi.mocked(fetch).mockResolvedValueOnce(jsonResponse({ id: 9 }));

    await contestApi.getSubmission(7, 9);

    expect(fetch).toHaveBeenCalledWith(
      '/api/contests/7/submissions/9',
      expect.objectContaining({ method: 'GET' }),
    );
  });

  it('uses the Rust contest problem endpoint instead of the legacy overview endpoint', async () => {
    vi.mocked(fetch).mockResolvedValueOnce(jsonResponse([]));

    await contestApi.listProblems(7, 'zh-CN');

    expect(fetch).toHaveBeenCalledWith('/api/contests/7/problems?lang=zh-CN', expect.any(Object));
  });

  it('submits multipart with the Idempotency-Key header when a key is given', async () => {
    vi.mocked(fetch)
      .mockResolvedValueOnce(
        jsonResponse({ headerName: 'X-XSRF-TOKEN', parameterName: '_csrf', token: 'token' }),
      )
      .mockResolvedValueOnce(jsonResponse({ submissionId: 9 }))
      .mockResolvedValueOnce(jsonResponse({ submissionId: 10 }));

    const source = new File(['int main() {}'], 'main.cpp', { type: 'text/plain' });
    await contestApi.submit(7, 2, 'cpp', source, '0e2b1cf9-8b7a-4a10-9d20-6b5c6f3f1a2b');
    const [, withKey] = vi.mocked(fetch).mock.calls[1] as unknown as [
      string,
      RequestInit & { headers: Headers },
    ];
    expect(withKey.method).toBe('POST');
    expect((withKey.body as FormData).get('metadata')).toBe(
      JSON.stringify({ problemId: 2, language: 'cpp' }),
    );
    expect(withKey.headers.get('Idempotency-Key')).toBe('0e2b1cf9-8b7a-4a10-9d20-6b5c6f3f1a2b');

    // Without a key the header stays absent.
    await contestApi.submit(7, 2, 'cpp', source);
    const [, withoutKey] = vi.mocked(fetch).mock.calls[2] as unknown as [
      string,
      RequestInit & { headers: Headers },
    ];
    expect(withoutKey.headers.get('Idempotency-Key')).toBeNull();
  });
});
