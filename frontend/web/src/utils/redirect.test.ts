import { describe, expect, it } from 'vitest';
import { matchesAllowedPrefix } from './redirect';

describe('matchesAllowedPrefix', () => {
  it('accepts the prefix itself and paths below it', () => {
    expect(matchesAllowedPrefix('/contests', ['/contests'])).toBe(true);
    expect(matchesAllowedPrefix('/contests/3?tab=problems', ['/contests'])).toBe(true);
  });

  it('rejects neighbours that only share the prefix characters', () => {
    expect(matchesAllowedPrefix('/contests-legacy', ['/contests'])).toBe(false);
    expect(matchesAllowedPrefix('/practice', ['/contests'])).toBe(false);
  });

  it('rejects absolute, protocol-relative and relative targets', () => {
    expect(matchesAllowedPrefix('https://evil.example/contests', ['/contests'])).toBe(false);
    expect(matchesAllowedPrefix('//evil.example/contests', ['/contests'])).toBe(false);
    expect(matchesAllowedPrefix('/\\evil.example', ['/'])).toBe(false);
    expect(matchesAllowedPrefix('contests', ['/contests'])).toBe(false);
    expect(matchesAllowedPrefix('', ['/contests'])).toBe(false);
  });
});
