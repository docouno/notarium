import {
  useMemo,
  useRef,
  useState,
  type ComponentType,
  type ReactElement,
  type ReactNode,
} from 'react';
import { Link } from 'react-router';
import { Code, Divider, IconButton, Tooltip } from '@docouno/unica';
import {
  AlertTriangle,
  Check,
  CheckCircle2,
  Copy,
  Info,
  OctagonAlert,
  type LucideProps,
} from 'lucide-react';
import { effectiveSlug, noteRoute } from '../app/routePaths.js';
import type { NoteSummary, ReadingFont, ReadingSize } from '../data/types.js';
import { useI18n } from '../i18n/index.js';
import { parseMarkdown, sanitizeMarkdownHref, type InlineNode } from './parseMarkdown.js';
import styles from './MarkdownBody.module.css';

type CalloutTone = 'info' | 'warning' | 'danger' | 'success';

const CALLOUT_ICONS: Record<CalloutTone, ComponentType<LucideProps>> = {
  info: Info,
  warning: AlertTriangle,
  danger: OctagonAlert,
  success: CheckCircle2,
};

function resolveWikiNote(target: string, notes: readonly NoteSummary[]): NoteSummary | null {
  const needle = target.trim().toLowerCase();
  if (!needle) {
    return null;
  }
  return (
    notes.find((n) => n.id.toLowerCase() === needle) ??
    notes.find((n) => n.title.toLowerCase() === needle) ??
    notes.find((n) => n.slug.toLowerCase() === needle) ??
    null
  );
}

export function CodeBlockFrame({
  language,
  code,
}: {
  readonly language?: string | undefined;
  readonly code: string;
}): ReactElement {
  const { t } = useI18n();
  const [copied, setCopied] = useState(false);

  const handleCopy = (): void => {
    const clipboard = navigator.clipboard;
    if (clipboard) {
      clipboard.writeText(code).catch(() => {});
    }
    setCopied(true);
    window.setTimeout(() => setCopied(false), 1600);
  };

  return (
    <div className={styles.codeFrame} data-testid="markdown-code-block">
      <div className={styles.codeHeader}>
        <span className={styles.codeLang}>{language || 'text'}</span>
        <Tooltip label={copied ? t('reader.note.copiedCode') : t('reader.note.copyCode')}>
          <IconButton
            size="s"
            variant="ghost"
            icon={copied ? Check : Copy}
            aria-label={copied ? t('reader.note.copiedCode') : t('reader.note.copyCode')}
            onClick={handleCopy}
          />
        </Tooltip>
      </div>
      <pre
        className={`${styles.codePre} unica-scrollbar unica-scrollbar--compact`}
        dir="ltr"
        tabIndex={0}
      >
        <code>{code}</code>
      </pre>
    </div>
  );
}

export interface MarkdownBodyProps {
  readonly markdown: string;
  readonly knownNotes?: readonly NoteSummary[];
  readonly readingSize?: ReadingSize;
  readonly readingFont?: ReadingFont;
  readonly onCreateFromGhost?: (target: string) => void;
  readonly renderNotaBlock?: (raw: string, index: number) => ReactNode;
  readonly testId?: string;
}

export function MarkdownBody({
  markdown,
  knownNotes = [],
  readingSize = 'm',
  readingFont = 'inter',
  onCreateFromGhost,
  renderNotaBlock,
  testId = 'markdown-body',
}: MarkdownBodyProps): ReactElement {
  const { t } = useI18n();
  const rootRef = useRef<HTMLDivElement>(null);
  const blocks = useMemo(() => parseMarkdown(markdown), [markdown]);

  const scrollToHeading = (fragment: string): void => {
    const id = fragment.replace(/^#/, '');
    if (!id || !rootRef.current) {
      return;
    }
    const target = rootRef.current.querySelector<HTMLElement>(`[id="${CSS.escape(id)}"]`);
    target?.scrollIntoView({ behavior: 'smooth', block: 'start' });
  };

  const renderInlines = (nodes: readonly InlineNode[], keyPrefix: string): ReactNode =>
    nodes.map((node, index) => {
      const key = `${keyPrefix}-${index}`;
      if (node.kind === 'text') {
        return node.text;
      }
      if (node.kind === 'code') {
        return (
          <Code key={key} className={styles.inlineCode}>
            {node.text}
          </Code>
        );
      }
      if (node.kind === 'strong') {
        return (
          <strong key={key} className={styles.strong}>
            {renderInlines(node.children, key)}
          </strong>
        );
      }
      if (node.kind === 'em') {
        return <em key={key}>{renderInlines(node.children, key)}</em>;
      }
      if (node.kind === 'del') {
        return (
          <del key={key} className={styles.deletedText}>
            {renderInlines(node.children, key)}
          </del>
        );
      }
      if (node.kind === 'wikilink') {
        const match = resolveWikiNote(node.target, knownNotes);
        if (match) {
          return (
            <Link
              key={key}
              to={noteRoute(match.id, effectiveSlug(match.slug, match.title))}
              className={styles.wikiLink}
              data-wiki={match.id}
            >
              {node.label}
            </Link>
          );
        }
        return (
          <Tooltip key={key} label={t('reader.inspector.ghostHint')}>
            <button
              type="button"
              className={styles.ghostLink}
              data-wiki-ghost={node.target}
              onClick={() => onCreateFromGhost?.(node.target)}
            >
              {node.label}
            </button>
          </Tooltip>
        );
      }
      const safeHref = sanitizeMarkdownHref(node.href);
      if (!safeHref) {
        return node.label;
      }
      if (safeHref.startsWith('#')) {
        return (
          <a
            key={key}
            href={safeHref}
            className={styles.externalLink}
            onClick={(event) => {
              event.preventDefault();
              scrollToHeading(safeHref);
            }}
          >
            {node.label}
          </a>
        );
      }
      if (safeHref.startsWith('/') && !safeHref.startsWith('//') && !safeHref.startsWith('/\\')) {
        return (
          <Link key={key} to={safeHref} className={styles.externalLink}>
            {node.label}
          </Link>
        );
      }
      return (
        <a
          key={key}
          href={safeHref}
          target="_blank"
          rel="noopener noreferrer"
          className={styles.externalLink}
        >
          {node.label}
        </a>
      );
    });

  return (
    <div
      ref={rootRef}
      className={styles.root}
      data-reading-size={readingSize}
      data-reading-font={readingFont}
      data-testid={testId}
    >
      {blocks.map((block, index) => {
        const key = `b-${index}`;
        if (block.kind === 'heading') {
          const HeadingTag =
            block.level === 1 ? 'h1' : block.level === 2 ? 'h2' : block.level === 3 ? 'h3' : 'h4';
          return (
            <HeadingTag key={key} id={block.id} className={styles.heading} data-level={block.level}>
              {renderInlines(block.inlines, key)}
            </HeadingTag>
          );
        }
        if (block.kind === 'paragraph') {
          return (
            <p key={key} className={styles.paragraph}>
              {renderInlines(block.inlines, key)}
            </p>
          );
        }
        if (block.kind === 'code') {
          return <CodeBlockFrame key={key} language={block.language} code={block.code} />;
        }
        if (block.kind === 'nota') {
          return renderNotaBlock ? (
            <div key={key}>{renderNotaBlock(block.raw, index)}</div>
          ) : (
            <CodeBlockFrame key={key} language="nota" code={block.raw} />
          );
        }
        if (block.kind === 'callout') {
          const CalloutIcon = CALLOUT_ICONS[block.tone];
          return (
            <aside
              key={key}
              className={styles.callout}
              data-tone={block.tone}
              data-testid="markdown-callout"
            >
              <span className={styles.calloutGlyph} aria-hidden="true">
                <CalloutIcon className={styles.calloutIcon} />
              </span>
              <div className={styles.calloutBody}>
                <div className={styles.calloutTitle}>{block.title}</div>
                <div className={styles.calloutDescription}>{renderInlines(block.inlines, key)}</div>
              </div>
            </aside>
          );
        }
        if (block.kind === 'quote') {
          return (
            <figure key={key} className={styles.quote} data-testid="markdown-quote">
              <blockquote className={styles.quoteText}>
                {renderInlines(block.inlines, key)}
              </blockquote>
              {block.attribution && (
                <figcaption className={styles.quoteAttribution}>
                  <cite>{block.attribution}</cite>
                </figcaption>
              )}
            </figure>
          );
        }
        if (block.kind === 'divider') {
          return <Divider key={key} />;
        }
        if (block.kind === 'table') {
          return (
            <div
              key={key}
              className={`${styles.tableWrap} unica-scrollbar unica-scrollbar--compact`}
              role="region"
              aria-label={t('reader.note.tableAria')}
              tabIndex={0}
            >
              <table className={styles.table} data-testid="markdown-table">
                <thead>
                  <tr>
                    {block.headers.map((cell, cIdx) => (
                      <th key={`${key}-h-${cIdx}`} scope="col">
                        {renderInlines(cell, `${key}-h-${cIdx}`)}
                      </th>
                    ))}
                  </tr>
                </thead>
                <tbody>
                  {block.rows.map((row, rIdx) => (
                    <tr key={`${key}-r-${rIdx}`}>
                      {row.map((cell, cIdx) => (
                        <td key={`${key}-c-${rIdx}-${cIdx}`}>
                          {renderInlines(cell, `${key}-c-${rIdx}-${cIdx}`)}
                        </td>
                      ))}
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          );
        }

        const hasChecks = block.items.some((item) => item.checked !== undefined);
        if (hasChecks) {
          return (
            <ul key={key} className={styles.checklist} data-testid="markdown-checklist">
              {block.items.map((item, itemIdx) => (
                <li
                  key={`${key}-chk-${itemIdx}`}
                  className={styles.checkItem}
                  data-checked={item.checked || undefined}
                >
                  <span className={styles.checkBox} aria-hidden="true">
                    {item.checked && <Check className={styles.checkGlyph} />}
                  </span>
                  <span className={item.checked ? styles.checkedText : undefined}>
                    {renderInlines(item.inlines, `${key}-chk-${itemIdx}`)}
                  </span>
                </li>
              ))}
            </ul>
          );
        }

        const ListTag = block.ordered ? 'ol' : 'ul';
        return (
          <ListTag key={key} className={block.ordered ? styles.orderedList : styles.bulletList}>
            {block.items.map((item, itemIdx) => (
              <li key={`${key}-li-${itemIdx}`} className={styles.listItem}>
                {renderInlines(item.inlines, `${key}-li-${itemIdx}`)}
              </li>
            ))}
          </ListTag>
        );
      })}
    </div>
  );
}
