import type { TagFacetEntry } from '../../data/types.js';

function tagName(raw: string): string {
  return raw.replace(/^[#\s]+/, '').trimEnd();
}

export function tagCandidates(
  query: string,
  catalog: readonly TagFacetEntry[],
  assigned: readonly string[],
): { options: { value: string; label: string }[]; create: string | null; searching: boolean } {
  const candidate = tagName(query);
  const term = candidate.toLowerCase();
  const searching = term.length > 0;
  const seen = new Set(assigned.map((tag) => tagName(tag).toLowerCase()));
  const options = [];
  // A catalog can contain intermediate paths such as "rust " from "rust /sdk".
  // Compare the values that would actually be saved, including for parent tags.
  for (const { tag } of catalog) {
    const name = tagName(tag);
    const key = name.toLowerCase();
    if (!key || seen.has(key) || !key.includes(term)) {
      continue;
    }
    seen.add(key);
    options.push({ value: name, label: name });
  }
  return { options, searching, create: searching && !seen.has(term) ? candidate : null };
}
