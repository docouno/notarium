import { Fragment, type ReactElement, type ReactNode } from 'react';

type TagRenderer = (content: string) => ReactNode;

const TAG_PATTERN = /<(\w+)>(.*?)<\/\1>/g;

/**
 * Safely renders translated strings containing curated inline tags such as
 * `<code>...</code>`, `<strong>...</strong>`, or `<em>...</em>` without
 * HTML string injection.
 */
export function RichText({
  template,
  components,
}: {
  readonly template: string;
  readonly components: Readonly<Record<string, TagRenderer>>;
}): ReactElement {
  const parts: ReactNode[] = [];
  let lastIndex = 0;

  for (const match of template.matchAll(TAG_PATTERN)) {
    const [full, tag, inner] = match;
    const index = match.index;
    if (index > lastIndex) {
      parts.push(template.slice(lastIndex, index));
    }
    const renderer = tag ? components[tag] : undefined;
    parts.push(
      renderer && inner !== undefined ? <Fragment key={index}>{renderer(inner)}</Fragment> : full,
    );
    lastIndex = index + full.length;
  }

  if (lastIndex < template.length) {
    parts.push(template.slice(lastIndex));
  }

  return <>{parts}</>;
}
