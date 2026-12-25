import { getOwnFieldTone, getOwnString } from '../../data/safeRecord.js';
import type { DeclaredField, FeedGroup, FieldOptionTone, NoteSummary } from '../../data/types.js';
import { formatIsoDay, type TranslateFn } from '../../i18n/index.js';

export interface PresentedCardField {
  readonly key: string;
  readonly fieldLabel: string;
  readonly value: string;
  readonly tone: FieldOptionTone;
}

export function resolveCardFields(
  note: NoteSummary,
  declarations: readonly DeclaredField[],
): readonly PresentedCardField[] {
  if (!note.fields) {
    return [];
  }
  const out: PresentedCardField[] = [];
  for (const field of declarations) {
    if (!field.card) {
      continue;
    }
    const raw = getOwnString(note.fields, field.key);
    if (!raw) {
      continue;
    }
    const tone: FieldOptionTone = getOwnFieldTone(field.optionTones, raw) ?? 'neutral';
    out.push({
      key: field.key,
      fieldLabel: field.label,
      value: raw,
      tone,
    });
  }
  return out;
}

export function resolveNoteSnippet(note: NoteSummary, t: TranslateFn): string {
  if (note.viewSummary) {
    if (note.viewSummary.viewCount && note.viewSummary.viewCount > 1) {
      return t('feed.card.viewSummaryMulti', {
        views: note.viewSummary.viewCount,
        columns: note.viewSummary.columns,
        cards: note.viewSummary.cards,
      });
    }
    return t('feed.card.viewSummary', {
      columns: note.viewSummary.columns,
      cards: note.viewSummary.cards,
    });
  }
  return note.excerpt;
}

export function formatFeedGroupHeading(
  group: FeedGroup,
  key: string,
  bcp47: string,
  t: TranslateFn,
): string {
  if (!key) {
    return t('feed.groups.undated');
  }
  if (group === 'day') {
    return formatIsoDay(key, bcp47);
  }
  if (group === 'week') {
    const match = /^(\d{4})-W(\d{2})$/.exec(key);
    if (match && match[1] && match[2]) {
      return t('feed.groups.weekLabel', {
        week: Number.parseInt(match[2], 10),
        year: match[1],
      });
    }
    return key;
  }
  if (group === 'month') {
    const ts = Date.parse(`${key}-15T00:00:00Z`);
    if (!Number.isNaN(ts)) {
      return new Intl.DateTimeFormat(bcp47, {
        month: 'long',
        year: 'numeric',
        timeZone: 'UTC',
      }).format(new Date(ts));
    }
  }
  return key;
}
