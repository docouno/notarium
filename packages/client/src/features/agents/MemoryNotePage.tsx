import { useMemo, type ReactElement } from 'react';
import { Link, useParams, useSearchParams } from 'react-router';
import {
  AppShellAside,
  Badge,
  Button,
  Empty,
  EmptyActions,
  EmptyDescription,
  EmptyMedia,
  EmptyTitle,
  FormField,
  FormFieldLabel,
  PropertyRow,
  Text,
  Textarea,
} from '@docouno/unica';
import { Brain } from 'lucide-react';
import { contextRoute } from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { formatCompactDate, useI18n } from '../../i18n/index.js';
import { useWorkspace } from '../../shell/WorkspaceContext.js';
import { MarkdownBody } from '../../markdown/MarkdownBody.js';
import { AgentsLayout } from './AgentsLayout.js';
import { useAgentsState } from './agentsContext.js';
import styles from './Abilities.module.css';

export function MemoryNotePage(): ReactElement {
  const { id = '' } = useParams<{ id: string }>();
  const [searchParams] = useSearchParams();
  const { dataVersion } = useWorkspace();
  const { memoryDraft, updateMemoryDraft } = useAgentsState();
  const port = useDataPort();
  const { t } = useI18n();

  const contextScope = searchParams.get('context') || 'personal';

  const memory = useMemo(() => {
    void dataVersion;
    return port.getMemoryNote(id);
  }, [dataVersion, id, port]);

  const isEditing = Boolean(memory && memoryDraft && memoryDraft.id === memory.id);

  if (!memory) {
    return (
      <AgentsLayout>
        <Empty size="m" data-testid="memory-not-found">
          <EmptyMedia icon={Brain} color="muted" />
          <EmptyTitle>{t('agents.memoryNote.notFoundTitle')}</EmptyTitle>
          <EmptyDescription>{t('agents.memoryNote.notFoundBody')}</EmptyDescription>
          <EmptyActions>
            <Button asChild size="s" variant="secondary">
              <Link to={contextRoute(contextScope)}>{t('agents.memoryNote.backToContext')}</Link>
            </Button>
          </EmptyActions>
        </Empty>
      </AgentsLayout>
    );
  }

  return (
    <AgentsLayout>
      <div className={styles.detailPage} data-testid="memory-note-page">
        {isEditing && memoryDraft ? (
          memoryDraft.preview ? (
            <div className={styles.docSurface} data-testid="memory-editor-preview">
              <MarkdownBody markdown={memoryDraft.bodyMarkdown} />
            </div>
          ) : (
            <div className={styles.editorSurface} data-testid="memory-editor-surface">
              <FormField>
                <FormFieldLabel>{t('agents.memoryNote.summaryLabel')}</FormFieldLabel>
                <Textarea
                  size="s"
                  rows={2}
                  value={memoryDraft.summary}
                  onChange={(event) => updateMemoryDraft({ summary: event.currentTarget.value })}
                  data-testid="memory-edit-summary"
                />
              </FormField>
              <FormField>
                <FormFieldLabel>{t('agents.abilities.editorBodyLabel')}</FormFieldLabel>
                <Textarea
                  size="m"
                  rows={16}
                  className={styles.markdownTextarea}
                  value={memoryDraft.bodyMarkdown}
                  onChange={(event) =>
                    updateMemoryDraft({ bodyMarkdown: event.currentTarget.value })
                  }
                  data-testid="memory-edit-body"
                />
              </FormField>
            </div>
          )
        ) : (
          <div className={styles.docSurface}>
            <div className={styles.healthStrip}>
              <Badge size="s" status="neutral">
                {memory.category}
              </Badge>
              {memory.muted && (
                <Badge size="s" status="warning">
                  {t('agents.memoryNote.statusMuted')}
                </Badge>
              )}
            </div>
            <MarkdownBody markdown={memory.bodyMarkdown} />
          </div>
        )}
      </div>
    </AgentsLayout>
  );
}

export function MemoryNoteAside({ memoryId }: { readonly memoryId: string }): ReactElement {
  const { dataVersion } = useWorkspace();
  const port = useDataPort();
  const { bcp47, t } = useI18n();

  const memory = useMemo(() => {
    void dataVersion;
    return port.getMemoryNote(memoryId);
  }, [dataVersion, memoryId, port]);

  return (
    <AppShellAside
      floatingHeader
      title={t('agents.memoryNote.asideHeading')}
      data-testid="memory-note-aside"
    >
      {memory ? (
        <div className={styles.propList}>
          <PropertyRow label={t('agents.memoryNote.fieldScope')}>
            <Text as="span" size="caption-l" color="secondary">
              {memory.scope === 'personal' ? t('agents.nav.personal') : memory.scope}
            </Text>
          </PropertyRow>
          <PropertyRow label={t('agents.memoryNote.fieldCategory')}>
            <Badge size="s" status="neutral">
              {memory.category}
            </Badge>
          </PropertyRow>
          <PropertyRow label={t('agents.memoryNote.fieldStatus')}>
            <Badge size="s" status={memory.muted ? 'warning' : 'success'}>
              {memory.muted
                ? t('agents.memoryNote.statusMuted')
                : t('agents.memoryNote.statusActive')}
            </Badge>
          </PropertyRow>
          <PropertyRow label={t('agents.memoryNote.fieldBudget')}>
            <Text as="span" size="caption-l" color="secondary">
              {t('agents.context.tokensShort', { tokens: memory.tokens })}
            </Text>
          </PropertyRow>
          <PropertyRow label={t('agents.memoryNote.fieldRecordedBy')}>
            <Text as="span" size="caption-l" color="secondary">
              {memory.recordedBy}
            </Text>
          </PropertyRow>
          <PropertyRow label={t('agents.memoryNote.fieldUpdated')}>
            <Text as="span" size="caption-l" color="secondary">
              {formatCompactDate(memory.updatedAt, bcp47, port.nowMs())}
            </Text>
          </PropertyRow>
        </div>
      ) : (
        <Text as="span" size="caption-l" color="muted">
          {t('agents.memoryNote.notFoundTitle')}
        </Text>
      )}
    </AppShellAside>
  );
}
