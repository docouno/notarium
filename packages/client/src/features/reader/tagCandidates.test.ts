import { expect, it } from 'vitest';
import { tagCandidates } from './tagCandidates.js';

const catalog = ['rust ', 'Rust', 'rust /sdk', ' # ', ' #Guide ', 'guide'].map((tag) => ({
  tag,
  label: tag,
  count: 1,
  direct: 1,
}));

it('matches catalog parents and typed tags against the same assigned names', () => {
  for (const query of ['rust', ' # # #RuSt ', 'rust /sdk']) {
    const result = tagCandidates(query, catalog, ['rust', 'rust /sdk']);
    expect(result.options).toEqual([]);
    expect(result.create).toBeNull();
  }
});

it('offers one saved spelling and skips empty names when adding a tag', () => {
  const all = tagCandidates(' # # ', catalog, ['rust /sdk']);
  expect(all.options).toEqual([
    { value: 'rust', label: 'rust' },
    { value: 'Guide', label: 'Guide' },
  ]);
  expect(all.create).toBeNull();
  expect(all.searching).toBe(false);
  expect(tagCandidates('# guide', catalog, []).create).toBeNull();
  expect(tagCandidates(' # # New Topic ', catalog, []).create).toBe('New Topic');
});
