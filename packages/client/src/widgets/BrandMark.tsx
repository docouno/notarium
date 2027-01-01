import type { ReactElement } from 'react';
import { defineGlyph, Icon, type GlyphSvgProps } from '@docouno/unica';

function NotariumBrainSvg({ children, ...props }: GlyphSvgProps): ReactElement {
  return (
    <svg {...props} viewBox="0 0 24 24" fill="none" stroke="currentColor" strokeWidth="1.9">
      {children}
      <path
        strokeLinecap="round"
        strokeLinejoin="round"
        d="M9.5 4.2A3.2 3.2 0 0 0 6.3 7.4v.4a3 3 0 0 0-2.1 2.86 3 3 0 0 0 1.2 2.4 3.2 3.2 0 0 0 1.3 5.54 3 3 0 0 0 2.8 1.2V4.2Z"
      />
      <path
        strokeLinecap="round"
        strokeLinejoin="round"
        d="M14.5 4.2a3.2 3.2 0 0 1 3.2 3.2v.4a3 3 0 0 1 2.1 2.86 3 3 0 0 1-1.2 2.4 3.2 3.2 0 0 1-1.3 5.54 3 3 0 0 1-2.8 1.2V4.2Z"
      />
      <path strokeLinecap="round" d="M9.5 9.5H7.2M14.5 9.5h2.3M9.5 14.5H7.8M14.5 14.5h1.7" />
    </svg>
  );
}

const NotariumMarkGlyph = defineGlyph(NotariumBrainSvg);

export function BrandMark({
  decorative = false,
  size = 'm',
}: {
  readonly decorative?: boolean;
  readonly size?: 's' | 'm' | 'l' | 'inherit';
}): ReactElement {
  return decorative ? (
    <Icon icon={NotariumMarkGlyph} usage="slot" size={size} />
  ) : (
    <Icon icon={NotariumMarkGlyph} size={size} aria-label="Notarium" />
  );
}
