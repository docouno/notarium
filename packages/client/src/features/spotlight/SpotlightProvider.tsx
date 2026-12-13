import {
  useCallback,
  useEffect,
  useMemo,
  useState,
  type ReactElement,
  type ReactNode,
} from 'react';
import { useNavigate } from 'react-router';
import {
  Badge,
  CommandPalette,
  type CommandPaletteSelectDetail,
  CommandPaletteEmpty,
  CommandPaletteFooter,
  CommandPaletteGroup,
  CommandPaletteHint,
  CommandPaletteInput,
  CommandPaletteItem,
  CommandPaletteList,
  Empty,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  Kbd,
  KbdGroup,
} from '@docouno/unica';
import { FileText, Search } from 'lucide-react';
import { effectiveSlug, noteRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { formatCompactDate, useI18n } from '../../i18n/index.js';
import { highlightText } from './highlightText.js';
import { SpotlightContext, type SpotlightContextValue } from './spotlightContext.js';
import styles from './Spotlight.module.css';

function isEditableTarget(target: EventTarget | null): boolean {
  if (!(target instanceof HTMLElement)) {
    return false;
  }
  if (target.isContentEditable) {
    return true;
  }
  const tag = target.tagName;
  return tag === 'INPUT' || tag === 'TEXTAREA' || tag === 'SELECT';
}

function visibleNoteType(noteType: string | undefined): string | null {
  if (!noteType || noteType === 'note') {
    return null;
  }
  return noteType;
}

interface SpotlightRow {
  readonly id: string;
  readonly title: ReactNode;
  readonly meta: ReactNode;
  readonly snippet?: ReactNode;
  readonly trailing?: ReactNode;
  readonly onSelect: (detail: CommandPaletteSelectDetail) => void;
}

interface SpotlightSection {
  readonly key: string;
  readonly label: string;
  readonly items: readonly SpotlightRow[];
}

export function SpotlightProvider({
  space,
  dataVersion,
  children,
}: {
  readonly space: string;
  readonly dataVersion: number;
  readonly children: ReactNode;
}): ReactElement {
  const [open, setOpen] = useState(false);
  const [query, setQuery] = useState('');
  const navigate = useNavigate();
  const port = useDataPort();
  const { bcp47, t } = useI18n();

  const openSpotlight = useCallback(() => {
    setQuery('');
    setOpen(true);
  }, []);

  const closeSpotlight = useCallback(() => {
    setOpen(false);
  }, []);

  const toggleSpotlight = useCallback(() => {
    setOpen((current) => {
      if (!current) {
        setQuery('');
      }
      return !current;
    });
  }, []);

  // Capture-phase listener using physical KeyP so non-Latin layouts (e.g. RU) match Ctrl/Cmd+P.
  useEffect(() => {
    function onKeyDown(event: KeyboardEvent): void {
      if ((event.metaKey || event.ctrlKey) && !event.altKey && event.code === 'KeyP') {
        event.preventDefault();
        toggleSpotlight();
        return;
      }
      if (
        !open &&
        event.key === '/' &&
        !event.metaKey &&
        !event.ctrlKey &&
        !event.altKey &&
        !isEditableTarget(event.target)
      ) {
        event.preventDefault();
        openSpotlight();
      }
    }

    window.addEventListener('keydown', onKeyDown, true);
    return () => {
      window.removeEventListener('keydown', onKeyDown, true);
    };
  }, [open, openSpotlight, toggleSpotlight]);

  const sections = useMemo<readonly SpotlightSection[]>(() => {
    void dataVersion;
    const trimmed = query.trim();

    const makeOpenHandler =
      (id: string, slug: string, title: string) =>
      ({ modifiers }: CommandPaletteSelectDetail) => {
        const href = noteRoute(id, effectiveSlug(slug, title));
        setOpen(false);
        if (modifiers.meta || modifiers.ctrl) {
          window.open(href, '_blank', 'noopener,noreferrer');
          return;
        }
        Promise.resolve(navigate(href)).catch(() => undefined);
      };

    if (trimmed) {
      const hits = port.searchNotes(space, trimmed);
      const items: SpotlightRow[] = hits.map((hit) => {
        const typeLabel = visibleNoteType(hit.noteType);
        const dateText = formatCompactDate(hit.createdAt || hit.modifiedAt, bcp47, port.nowMs());
        return {
          id: hit.id,
          title: highlightText(hit.title, trimmed),
          meta: (
            <>
              <span>{dateText}</span>
              {hit.folderPath && (
                <>
                  <span className={styles.metaSeparator} aria-hidden="true">
                    ·
                  </span>
                  <span>{hit.folderPath}</span>
                </>
              )}
            </>
          ),
          snippet: highlightText(hit.snippet, trimmed),
          trailing: typeLabel ? (
            <Badge size="s" status="neutral">
              {typeLabel}
            </Badge>
          ) : undefined,
          onSelect: makeOpenHandler(hit.id, hit.slug, hit.title),
        };
      });
      return [{ key: 'notes', label: t('spotlight.sectionNotes'), items }];
    }

    const recents = port.getRecentNotes(space);
    const items: SpotlightRow[] = recents.map((item) => {
      const typeLabel = visibleNoteType(item.noteType);
      const dateText = formatCompactDate(item.createdAt || item.modifiedAt, bcp47, port.nowMs());
      return {
        id: item.id,
        title: item.title,
        meta: (
          <>
            <span>{dateText}</span>
            {item.folderPath && (
              <>
                <span className={styles.metaSeparator} aria-hidden="true">
                  ·
                </span>
                <span>{item.folderPath}</span>
              </>
            )}
          </>
        ),
        trailing: typeLabel ? (
          <Badge size="s" status="neutral">
            {typeLabel}
          </Badge>
        ) : undefined,
        onSelect: makeOpenHandler(item.id, item.slug, item.title),
      };
    });

    return [{ key: 'recent', label: t('spotlight.sectionRecent'), items }];
  }, [bcp47, dataVersion, navigate, port, query, space, t]);

  const contextValue = useMemo<SpotlightContextValue>(
    () => ({ open, openSpotlight, closeSpotlight, toggleSpotlight }),
    [open, openSpotlight, closeSpotlight, toggleSpotlight],
  );

  const trimmed = query.trim();
  const visibleSections = sections.filter((section) => section.items.length > 0);
  const isEmpty = visibleSections.length === 0;

  return (
    <SpotlightContext value={contextValue}>
      {children}
      <CommandPalette
        open={open}
        onOpenChange={setOpen}
        aria-label={t('spotlight.ariaLabel')}
        data-testid="spotlight-dialog"
      >
        <CommandPaletteInput
          icon={Search}
          value={query}
          onChange={(event) => setQuery(event.currentTarget.value)}
          onClear={() => setQuery('')}
          clearLabel={t('spotlight.clearSearch')}
          placeholder={t('spotlight.placeholder')}
          aria-label={t('spotlight.ariaLabel')}
          data-testid="spotlight-input"
        />

        <CommandPaletteList aria-label={t('spotlight.ariaLabel')} data-testid="spotlight-results">
          {isEmpty ? (
            <CommandPaletteEmpty data-testid="spotlight-empty">
              <Empty size="s">
                <EmptyMedia icon={Search} color="muted" />
                <EmptyTitle as="h3">
                  {trimmed ? t('spotlight.emptyNoMatchesTitle') : t('spotlight.emptyInitialTitle')}
                </EmptyTitle>
                <EmptyDescription>
                  {trimmed
                    ? t('spotlight.emptyNoMatchesBody', { query: trimmed })
                    : t('spotlight.emptyInitialBody')}
                </EmptyDescription>
              </Empty>
            </CommandPaletteEmpty>
          ) : (
            visibleSections.map((section) => (
              <CommandPaletteGroup key={section.key} label={section.label}>
                {section.items.map((item) => (
                  <CommandPaletteItem
                    key={item.id}
                    value={item.id}
                    icon={FileText}
                    title={item.title}
                    meta={item.meta}
                    description={item.snippet}
                    trailing={item.trailing}
                    onSelect={item.onSelect}
                    data-testid="spotlight-option"
                  />
                ))}
              </CommandPaletteGroup>
            ))
          )}
        </CommandPaletteList>

        <CommandPaletteFooter>
          <CommandPaletteHint>
            <KbdGroup separator="">
              <Kbd size="s">↑</Kbd>
              <Kbd size="s">↓</Kbd>
            </KbdGroup>
            <span>{t('spotlight.hintNavigate')}</span>
          </CommandPaletteHint>
          <CommandPaletteHint>
            <Kbd size="s">↵</Kbd>
            <span>{t('spotlight.hintOpen')}</span>
          </CommandPaletteHint>
          <CommandPaletteHint>
            <KbdGroup>
              <Kbd size="s">⌘</Kbd>
              <Kbd size="s">↵</Kbd>
            </KbdGroup>
            <span>{t('spotlight.hintNewTab')}</span>
          </CommandPaletteHint>
          <CommandPaletteHint align="end">
            <Kbd size="s">Esc</Kbd>
            <span>{t('spotlight.hintClose')}</span>
          </CommandPaletteHint>
        </CommandPaletteFooter>
      </CommandPalette>
    </SpotlightContext>
  );
}
