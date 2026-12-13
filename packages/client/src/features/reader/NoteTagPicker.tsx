import {
  Button,
  IconButton,
  Input,
  Listbox,
  Popover,
  PopoverBody,
  PopoverClose,
  PopoverContent,
  PopoverHeader,
  PopoverTitle,
  PopoverTrigger,
  Stack,
} from '@docouno/unica';
import { Search, Plus } from 'lucide-react';
import { useRef, useState, type Ref, type KeyboardEvent, type ReactElement } from 'react';
import { useI18n } from '../../i18n/index.js';
import type { TagFacetEntry } from '../../data/types.js';
import { tagCandidates } from './tagCandidates.js';
import styles from './MetaPanel.module.css';

function blockRepeatedActivation(e: KeyboardEvent<HTMLElement>): void {
  if (e.repeat && (e.key === 'Enter' || e.key === ' ')) {
    e.preventDefault();
  }
}

export function NoteTagPicker({
  catalog,
  assigned,
  addRef,
  onAssign,
}: {
  readonly catalog: readonly TagFacetEntry[];
  readonly assigned: readonly string[];
  readonly addRef: Ref<HTMLButtonElement>;
  readonly onAssign: (tag: string) => boolean;
}): ReactElement {
  const { t } = useI18n();
  const [query, setQuery] = useState('');
  const search = useRef<HTMLInputElement>(null);
  const { options, create, searching } = tagCandidates(query, catalog, assigned);
  function assign(tag: string): boolean {
    if (!onAssign(tag)) {
      return false;
    }
    setQuery('');
    return true;
  }
  return (
    <Popover onOpenChange={() => setQuery('')}>
      <PopoverTrigger asChild ref={addRef}>
        <IconButton
          size="s"
          tone="neutral"
          variant="ghost"
          aria-label={t('reader.inspector.addTagButton')}
          title={t('reader.inspector.addTagButton')}
          icon={Plus}
          data-testid="meta-tags-add"
          onKeyDown={blockRepeatedActivation}
        />
      </PopoverTrigger>
      <PopoverContent size="s" width="s" side="bottom" align="end">
        <PopoverHeader>
          <PopoverTitle>{t('reader.inspector.assignTags')}</PopoverTitle>
          <PopoverClose aria-label={t('reader.inspector.closeTags')} />
        </PopoverHeader>
        <PopoverBody>
          <Stack gap={8}>
            <Input
              ref={search}
              size="s"
              type="search"
              aria-label={t('reader.inspector.searchTagsPlaceholder')}
              placeholder={t('reader.inspector.searchTagsPlaceholder')}
              iconLeft={Search}
              value={query}
              onChange={(event) => setQuery(event.currentTarget.value)}
              onKeyDown={(event) => {
                if (event.key === 'Enter' && !event.nativeEvent.isComposing) {
                  event.preventDefault();
                }
              }}
            />
            <Listbox
              className={styles.tagResults}
              aria-label={t('reader.inspector.availableTags')}
              size="s"
              options={options}
              emptyState={
                searching ? t('reader.inspector.noMatchingTags') : t('reader.inspector.allAssigned')
              }
              value={null}
              messages={{ selectionAnnouncement: () => '' }}
              onKeyDown={blockRepeatedActivation}
              onValueChange={(id) => {
                const option = options.find((item) => item.value === id);
                if (option) {
                  assign(option.label);
                }
              }}
            />
            {create && (
              <Button
                size="s"
                variant="ghost"
                tone="neutral"
                onKeyDown={blockRepeatedActivation}
                onClick={() => {
                  if (assign(create)) {
                    search.current?.focus();
                  }
                }}
              >
                {t('reader.inspector.createTagOption', { tag: create })}
              </Button>
            )}
          </Stack>
        </PopoverBody>
      </PopoverContent>
    </Popover>
  );
}
