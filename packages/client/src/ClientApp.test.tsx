import { act, cleanup, configure, fireEvent, render, screen, within } from '@testing-library/react';
import { afterAll, afterEach, beforeAll, beforeEach, expect, it, vi } from 'vitest';
import { NotariumApp, type NotariumAppProps } from './app/NotariumApp.js';
import { createMockDataPort } from './data/mock/createMockDataPort.js';

const openJsdomDialogs = new WeakSet<Element>();
const originalShowModal =
  typeof HTMLDialogElement !== 'undefined'
    ? Object.getOwnPropertyDescriptor(HTMLDialogElement.prototype, 'showModal')
    : undefined;
const originalClose =
  typeof HTMLDialogElement !== 'undefined'
    ? Object.getOwnPropertyDescriptor(HTMLDialogElement.prototype, 'close')
    : undefined;
const originalMatches =
  typeof Element !== 'undefined'
    ? Object.getOwnPropertyDescriptor(Element.prototype, 'matches')
    : undefined;

beforeAll(() => {
  if (typeof HTMLDialogElement !== 'undefined') {
    Object.defineProperty(HTMLDialogElement.prototype, 'showModal', {
      configurable: true,
      value(this: HTMLDialogElement) {
        this.setAttribute('open', '');
        openJsdomDialogs.add(this);
      },
    });
    Object.defineProperty(HTMLDialogElement.prototype, 'close', {
      configurable: true,
      value(this: HTMLDialogElement) {
        this.removeAttribute('open');
        openJsdomDialogs.delete(this);
        this.dispatchEvent(new Event('close'));
      },
    });
  }
  if (typeof Element !== 'undefined' && originalMatches?.value) {
    const baseMatches = originalMatches.value as (this: Element, selector: string) => boolean;
    Object.defineProperty(Element.prototype, 'matches', {
      configurable: true,
      value(this: Element, selector: string): boolean {
        if (selector === ':modal') {
          return openJsdomDialogs.has(this);
        }
        return baseMatches.call(this, selector);
      },
    });
  }
});

afterAll(() => {
  if (typeof HTMLDialogElement !== 'undefined') {
    if (originalShowModal) {
      Object.defineProperty(HTMLDialogElement.prototype, 'showModal', originalShowModal);
    } else {
      Reflect.deleteProperty(HTMLDialogElement.prototype, 'showModal');
    }
    if (originalClose) {
      Object.defineProperty(HTMLDialogElement.prototype, 'close', originalClose);
    } else {
      Reflect.deleteProperty(HTMLDialogElement.prototype, 'close');
    }
  }
  if (typeof Element !== 'undefined' && originalMatches) {
    Object.defineProperty(Element.prototype, 'matches', originalMatches);
  }
});

function renderApp(
  initialEntries: readonly string[],
  extra?: Partial<Omit<NotariumAppProps, 'initialEntries' | 'routing'>>,
) {
  return render(
    <NotariumApp
      platform="web"
      routing="memory"
      initialEntries={initialEntries}
      dataPort={extra?.dataPort ?? createMockDataPort()}
      {...extra}
    />,
  );
}

beforeEach(() => {
  configure({ asyncUtilTimeout: 5000 });
  window.localStorage.clear();
  document.documentElement.removeAttribute('data-theme');
  document.documentElement.removeAttribute('data-unica-scrollbars');
  // jsdom lacks ResizeObserver (used by ActivityHeatmap), scrollIntoView, and native dialog showModal.
  class MockResizeObserver {
    observe() {}
    unobserve() {}
    disconnect() {}
  }
  vi.stubGlobal('ResizeObserver', MockResizeObserver);
  if (!HTMLElement.prototype.scrollIntoView) {
    HTMLElement.prototype.scrollIntoView = () => {};
  }
});

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

it('renders the Space Dashboard on frost-dark by default with zero network requests', () => {
  const fetchSpy = vi.spyOn(globalThis, 'fetch');
  renderApp(['/s/engineering']);

  expect(document.documentElement.getAttribute('data-theme')).toBe('frost-dark');
  expect(screen.getByTestId('home-dashboard')).toBeDefined();
  expect(document.documentElement.getAttribute('data-unica-scrollbars')).toBe('auto-hide');
  expect(screen.getByTestId('dash-surface-activity')).toBeDefined();
  const year = within(screen.getByTestId('activity-heatmap'));
  expect(year.queryByRole('radiogroup')).toBeNull();
  const days = year.getByRole('grid', { name: 'Activity by day' }).querySelectorAll('button');
  expect(days).toHaveLength(365);
  expect(year.getByText('369 changes in the last year')).toBeDefined();
  expect(screen.getByTestId('activity-timeline')).toBeDefined();
  const day = days[days.length - 1]!;
  fireEvent.click(day);
  expect(day.getAttribute('aria-pressed')).toBe('true');
  fireEvent.click(screen.getByTestId('clear-day-filter'));
  expect(day.getAttribute('aria-pressed')).toBe('false');
  expect(fetchSpy).not.toHaveBeenCalled();
});

it('keeps focus on the available day control at both ends of the activity year', () => {
  renderApp(['/s/engineering']);
  const year = screen.getByTestId('activity-heatmap');
  const entry = year.querySelector('button[tabindex="0"]')!;
  fireEvent.keyDown(entry, { key: 'End' });
  fireEvent.keyDown(document.activeElement!, { key: 'ArrowUp' });
  fireEvent.click(document.activeElement!);
  const next = within(year).getByRole('button', { name: 'Next day' });
  const previous = within(year).getByRole('button', { name: 'Previous day' });
  next.focus();
  fireEvent.click(next);
  expect(document.activeElement).toBe(previous);
  fireEvent.keyDown(entry, { key: 'Home' });
  fireEvent.keyDown(document.activeElement!, { key: 'ArrowDown' });
  fireEvent.click(document.activeElement!);
  previous.focus();
  fireEvent.click(previous);
  expect(document.activeElement).toBe(next);
});

it('switches between Activity, Projects, and Health surfaces and navigates into a project folder', () => {
  renderApp(['/s/engineering']);

  fireEvent.click(screen.getByTestId('dash-pill-projects'));
  expect(screen.getByTestId('dash-surface-projects')).toBeDefined();
  expect(screen.getByText('Core Architecture')).toBeDefined();

  fireEvent.click(screen.getByTestId('dash-pill-health'));
  expect(screen.getByTestId('dash-surface-health')).toBeDefined();
  expect(screen.getByTestId('dash-broken-links')).toBeDefined();
  expect(screen.getByTestId('dash-stale-links')).toBeDefined();
  expect(screen.getByTestId('dash-orphans')).toBeDefined();

  fireEvent.click(screen.getByTestId('dash-pill-projects'));
  fireEvent.click(screen.getByText('Core Architecture'));
  expect(screen.getByTestId('note-reader')).toBeDefined();
  expect(screen.getByRole('heading', { name: 'Architecture' })).toBeDefined();
  expect(screen.getByTestId('folder-children-summary')).toBeDefined();
});

it('shows all-clear Health and hides author scope toggle on solo personal space', () => {
  renderApp(['/s/personal']);

  expect(screen.queryByRole('radiogroup', { name: 'Activity author scope' })).toBeNull();
  fireEvent.click(screen.getByTestId('dash-pill-health'));
  expect(screen.getByText('Everything’s linked up')).toBeDefined();
});

it('opens global Spotlight with Ctrl+P, filters notes, and navigates on Enter', () => {
  renderApp(['/s/engineering']);

  fireEvent.keyDown(window, { ctrlKey: true, code: 'KeyP', key: 'p' });
  const input = screen.getByTestId('spotlight-input');
  expect(input).toBeDefined();

  fireEvent.change(input, { target: { value: 'Zstd CAS' } });
  const options = screen.getAllByTestId('spotlight-option');
  expect(options.length).toBeGreaterThan(0);

  fireEvent.keyDown(input, { key: 'Enter' });
  expect(screen.getByTestId('note-reader')).toBeDefined();
  expect(
    screen.getByRole('heading', { name: 'Canonical storage and Zstd CAS layout' }),
  ).toBeDefined();
});

it('renders User Settings without outer aside, switches tabs via SectionLayout, and updates theme live', async () => {
  renderApp(['/settings/appearance']);

  expect(await screen.findByTestId('settings-appearance')).toBeDefined();
  expect(screen.getByTestId('section-layout-rail')).toBeDefined();
  expect(screen.queryByTestId('space-switcher-trigger')).toBeNull();
  expect(screen.queryByTestId('theme-preset-trigger')).toBeNull();
  expect(screen.queryByRole('radio', { name: 'Pixel' })).toBeNull();
  expect(document.documentElement.getAttribute('data-theme')).toBe('frost-dark');

  fireEvent.click(screen.getByRole('radio', { name: 'Soft' }));
  expect(document.documentElement.getAttribute('data-theme')).toBe('soft-dark');

  fireEvent.click(screen.getByRole('radio', { name: 'Light' }));
  expect(document.documentElement.getAttribute('data-theme')).toBe('soft-light');
  expect(document.documentElement.getAttribute('data-unica-scrollbars')).toBe('auto-hide');

  // Verify all 4 reading size options (S / M / L / XL) are available and selectable.
  const xlSize = screen.getByRole('radio', { name: 'XL' });
  fireEvent.click(xlSize);
  expect((xlSize as HTMLInputElement).checked).toBe(true);

  fireEvent.click(screen.getByRole('button', { name: 'Profile' }));
  expect(screen.getByTestId('settings-profile')).toBeDefined();
  expect(screen.queryByTestId('profile-save')).toBeNull();

  fireEvent.change(screen.getByTestId('profile-display-name'), {
    target: { value: 'Alex Rivera (updated)' },
  });
  expect(screen.getByTestId('profile-save')).toBeDefined();

  fireEvent.click(screen.getByRole('button', { name: 'Keyboard' }));
  expect(screen.getByTestId('settings-keyboard')).toBeDefined();
});

it('renders Space Management without outer aside and switches sections cleanly', async () => {
  renderApp(['/s/engineering/management/members']);

  expect(await screen.findByTestId('management-members')).toBeDefined();
  expect(screen.getByTestId('section-layout-rail')).toBeDefined();
  expect(screen.queryByTestId('space-switcher-trigger')).toBeNull();
  expect(screen.getAllByTestId('member-row').length).toBe(4);

  fireEvent.click(screen.getByRole('button', { name: 'Declared fields' }));
  expect(screen.getByTestId('management-fields')).toBeDefined();
});

it('switches interface language live between English and lazy-loaded Russian including Unica chrome', async () => {
  renderApp(['/settings/appearance']);

  expect(await screen.findByRole('heading', { name: 'Appearance' })).toBeDefined();
  expect(document.documentElement.lang).toBe('en');

  fireEvent.click(screen.getByRole('radio', { name: 'Русский' }));
  expect(document.documentElement.lang).toBe('ru');
  expect(await screen.findByRole('heading', { name: 'Внешний вид' })).toBeDefined();

  fireEvent.click(screen.getByRole('button', { name: 'Клавиатура' }));
  expect(screen.getByRole('heading', { name: 'Клавиатура' })).toBeDefined();

  // Switch back to English cleanly.
  fireEvent.click(screen.getByRole('button', { name: 'Внешний вид' }));
  fireEvent.click(screen.getByRole('radio', { name: 'English' }));
  expect(document.documentElement.lang).toBe('en');
});

it('keeps visited folders open and respects explicit collapses during navigation', () => {
  renderApp(['/n/n-canon-cas/canonical-storage-and-zstd-cas-layout']);
  const folder = (name: string) =>
    screen.getByRole('treeitem', { name: new RegExp('^' + name + ',') });
  const expanded = (name: string) => folder(name).getAttribute('aria-expanded');
  expect(expanded('storage')).toBe('true');
  fireEvent.click(folder('notes'));
  expect(expanded('notes')).toBe('true');
  expect(expanded('storage')).toBe('true');
  fireEvent.click(folder('architecture'));
  expect(expanded('notes')).toBe('true');
  expect(expanded('storage')).toBe('true');
  fireEvent.keyDown(folder('notes'), { key: 'ArrowLeft' });
  fireEvent.click(folder('decisions'));
  expect(expanded('notes')).toBe('false');
  expect(expanded('storage')).toBe('true');
  fireEvent.click(screen.getByTestId('explorer-collapse-all'));
  expect(expanded('architecture')).toBe('false');
  fireEvent.click(folder('notes'));
  expect(expanded('notes')).toBe('true');
  expect(expanded('architecture')).toBe('false');
  expect(expanded('decisions')).toBe('false');
});

it('navigates to dedicated Favorites route with exclusive rail highlight and favorites-only aside', () => {
  renderApp(['/s/engineering']);

  const dashboardRail = screen.getByTestId('rail-dashboard');
  const favoritesRail = screen.getByTestId('rail-favorites');
  expect(dashboardRail.getAttribute('aria-current')).toBe('page');
  expect(favoritesRail.getAttribute('aria-current')).toBeNull();

  // Dashboard starts with Explorer scope trigger (Files / Projects), not Favorites heading.
  expect(screen.getByTestId('explorer-scope-trigger').getAttribute('title')).toBe(
    'Switch explorer view: Files / Projects',
  );
  expect(screen.queryByTestId('explorer-favorites-heading')).toBeNull();

  // Navigate to dedicated Favorites route.
  fireEvent.click(favoritesRail);
  expect(screen.getByTestId('favorites-page')).toBeDefined();
  const initialCount = screen.getAllByTestId('favorite-note-row').length;
  expect(initialCount).toBeGreaterThan(0);
  expect(screen.getByTestId('explorer-favorites-heading')).toBeDefined();
  expect(screen.queryByTestId('explorer-scope-trigger')).toBeNull();
  expect(favoritesRail.getAttribute('aria-current')).toBe('page');
  expect(dashboardRail.getAttribute('aria-current')).toBeNull();

  // Unstarring a favorite removes it immediately from the list.
  const unstarButtons = screen.getAllByRole('button', { name: /Remove from favorites:/i });
  const firstUnstar = unstarButtons[0];
  expect(firstUnstar).toBeDefined();
  if (firstUnstar) {
    fireEvent.click(firstUnstar);
  }
  expect(screen.getAllByTestId('favorite-note-row').length).toBe(initialCount - 1);
});

it('renders Feed grid and timeline with inspector filters, URL tag deep-link, and reset', async () => {
  renderApp(['/s/engineering/feed?tag=storage']);

  expect(await screen.findByTestId('feed-page')).toBeDefined();
  expect(await screen.findByTestId('feed-aside')).toBeDefined();
  expect(screen.getByTestId('feed-grid')).toBeDefined();

  const filteredCards = screen.getAllByTestId('feed-item');
  expect(filteredCards.length).toBeGreaterThan(0);
  expect(filteredCards.length).toBeLessThan(17);

  // Reset filters restores all notes in the space.
  fireEvent.click(screen.getByRole('button', { name: 'Clear filters' }));
  expect(screen.getAllByTestId('feed-item').length).toBe(17);

  // Switch to Timeline layout and group by Month.
  fireEvent.click(screen.getByRole('radio', { name: 'Timeline' }));
  expect(screen.getByTestId('feed-timeline')).toBeDefined();
  expect(screen.getAllByTestId('feed-item').length).toBe(17);

  fireEvent.click(screen.getByRole('radio', { name: 'Month' }));
  expect(screen.getAllByRole('heading', { level: 2 }).length).toBeGreaterThan(0);

  // Favorites live on their dedicated route rather than duplicating a Feed filter.
  expect(screen.queryByTestId('feed-favorite-filter')).toBeNull();
  expect(screen.getByTestId('feed-stats')).toBeDefined();
  expect(screen.getByTestId('feed-date-range')).toBeDefined();

  // Clicking anywhere on a folder row toggles the folder filter.
  fireEvent.click(screen.getByTestId('feed-folder-row-runbooks'));
  expect(screen.getAllByTestId('feed-item').length).toBeLessThan(17);
  expect(screen.getByRole('button', { name: 'Clear folder filter' })).toBeDefined();
  expect(screen.queryByRole('button', { name: 'Clear date filter' })).toBeNull();
  fireEvent.click(screen.getByTestId('feed-folder-row-runbooks'));
  expect(screen.getAllByTestId('feed-item').length).toBe(17);

  // Keyword filter narrows further and can be cleared.
  const searchInput = screen.getByTestId('feed-text-filter');
  fireEvent.change(searchInput, { target: { value: 'Zstd CAS' } });
  const narrowedCount = screen.getAllByTestId('feed-item').length;
  expect(narrowedCount).toBeGreaterThan(0);
  expect(narrowedCount).toBeLessThan(17);
});

it('resolves authored folder cover notes, durable /folder/:id links, lazy overview creation, and safe cover purge', () => {
  const port = createMockDataPort();
  const { unmount } = renderApp(['/folder/fld-arch'], { dataPort: port });

  // Durable /folder/:id resolves directly to the authored cover note.
  expect(screen.getByTestId('note-reader')).toBeDefined();
  expect(screen.getByRole('heading', { name: 'Architecture' })).toBeDefined();
  expect(screen.getByTestId('folder-page-badge')).toBeDefined();
  expect(screen.getByTestId('folder-children-summary')).toBeDefined();

  // Purging an authored cover note detaches pageNoteId so /folder/:id falls back to virtual folder instead of 404.
  port.purgeNote('n-arch-index');
  unmount();

  const afterPurge = renderApp(['/folder/fld-arch'], { dataPort: port });
  expect(screen.getByTestId('virtual-folder-page')).toBeDefined();
  expect(screen.getByRole('heading', { name: 'architecture' })).toBeDefined();
  afterPurge.unmount();

  // Virtual folder page renders virtual-folder-page without creating index.md until saved.
  renderApp(['/s/engineering/files/decisions']);

  expect(screen.getByTestId('virtual-folder-page')).toBeDefined();
  expect(screen.getByRole('heading', { name: 'decisions' })).toBeDefined();
  expect(screen.getByTestId('folder-children-summary')).toBeDefined();

  // Opening and cancelling draft does not materialize a cover note.
  fireEvent.click(screen.getByTestId('folder-add-overview'));
  expect(screen.getByTestId('folder-draft-editor')).toBeDefined();
  fireEvent.click(screen.getByRole('button', { name: 'Cancel' }));
  expect(screen.getByTestId('virtual-folder-page')).toBeDefined();

  // Saving draft materializes index.md and transitions to authored Folder Page.
  fireEvent.click(screen.getByTestId('folder-add-overview'));
  const textarea = screen.getByPlaceholderText(/Describe the purpose of this section/i);
  fireEvent.change(textarea, {
    target: { value: 'Architecture Decision Records for Notarium v1.' },
  });
  fireEvent.click(screen.getByRole('button', { name: 'Save folder page' }));

  expect(screen.getByTestId('note-reader')).toBeDefined();
  expect(screen.getByTestId('folder-page-badge')).toBeDefined();
  expect(screen.getByTestId('folder-children-summary')).toBeDefined();
});

it('keeps the original modification time when a trimmed owner edit changes nothing', () => {
  const dataPort = createMockDataPort();
  const update = vi.spyOn(dataPort, 'updateNoteField');
  renderApp(['/n/n-canon-cas'], { dataPort });
  const owner = within(screen.getByTestId('meta-field-owner'));
  for (const exit of ['enter', 'blur']) {
    fireEvent.click(owner.getByRole('button'));
    const input = owner.getByRole('textbox');
    fireEvent.change(input, { target: { value: '@alex ' } });
    if (exit === 'enter') {
      fireEvent.keyDown(input, { key: 'Enter' });
    } else {
      fireEvent.blur(input);
    }
    expect(owner.getByRole('button').textContent).toBe('@alex');
    expect(update).not.toHaveBeenCalled();
  }
});

it('discards an unfinished owner edit when a linked note has the same owner', async () => {
  const dataPort = createMockDataPort();
  const update = vi.spyOn(dataPort, 'updateNoteField');
  renderApp(['/n/n-canon-cas'], { dataPort });
  const panel = await screen.findByTestId('meta-panel');
  const owner = within(panel).getByTestId('meta-field-owner');
  fireEvent.click(within(owner).getByRole('button'));
  fireEvent.change(within(owner).getByRole('textbox'), { target: { value: 'draft' } });
  // Navigate without moving focus first, as browser history does.
  fireEvent.click(within(screen.getByTestId('links-list')).getByText(/Hybrid search/));
  await within(screen.getByTestId('note-reader')).findByRole('heading', { name: /Hybrid search/ });
  const target = within(screen.getByTestId('meta-field-owner'));
  expect(target.queryByRole('textbox')).toBeNull();
  expect(target.getByRole('button').textContent).toBe('@alex');
  expect(update).not.toHaveBeenCalled();
});

it('clears incompatible episode search filters when switching to writes and allows a full reset', async () => {
  renderApp(['/agents/activity/ses-active-storage?show=reads&retrieval=search&q=foo']);
  const page = within(await screen.findByTestId('activity-episode-page'));
  const aside = within(await screen.findByTestId('activity-aside'));
  fireEvent.click(page.getByRole('radio', { name: 'Writes' }));
  expect(aside.getByRole<HTMLInputElement>('checkbox', { name: 'Search' }).checked).toBe(false);
  expect(aside.getByPlaceholderText<HTMLInputElement>('Filter query text...').value).toBe('');
  fireEvent.click(aside.getByTestId('activity-aside-reset'));
  expect(aside.queryByTestId('activity-aside-reset')).toBeNull();
});

it('renders full Note Reader, Right Inspector (Graph/Meta/History + Links/Backlinks), Revision Diff, and Restore', () => {
  renderApp(['/n/n-backup-restore/restore-from-snapshot-backup']);

  // Rich Markdown note reader + right inspector mount cleanly with two-pane split.
  expect(screen.getByTestId('note-reader')).toBeDefined();
  expect(screen.getAllByTestId('markdown-code-block').length).toBeGreaterThanOrEqual(3);
  expect(screen.getAllByTestId('markdown-callout').length).toBeGreaterThanOrEqual(1);
  expect(screen.getAllByTestId('markdown-table').length).toBeGreaterThanOrEqual(1);
  expect(screen.getAllByTestId('markdown-checklist').length).toBeGreaterThanOrEqual(1);
  expect(screen.getByTestId('note-inspector')).toBeDefined();
  expect(screen.getByTestId('meta-panel')).toBeDefined();
  fireEvent.click(screen.getByTestId('inspector-tab-graph'));
  expect(screen.getByTestId('localgraph-placeholder')).toBeDefined();
  expect(screen.getByRole('separator', { name: 'Resize inspector panes' })).toBeDefined();
  expect(screen.getByTestId('links-list')).toBeDefined();

  // Switch bottom tab to Backlinks.
  fireEvent.click(screen.getByTestId('inspector-tab-backlinks'));
  expect(screen.getByTestId('backlinks-list')).toBeDefined();

  // Switch top tab to Meta: splitter remains mounted, inline text field expands on click and commits on Enter, tags support 1-click remove & + popover trigger.
  fireEvent.click(screen.getByTestId('inspector-tab-meta'));
  expect(screen.getByTestId('meta-panel')).toBeDefined();
  expect(screen.getByRole('separator', { name: 'Resize inspector panes' })).toBeDefined();
  fireEvent.click(within(screen.getByTestId('meta-field-owner')).getByRole('button'));
  const ownerInput = within(screen.getByTestId('meta-field-owner')).getByRole('textbox');
  fireEvent.change(ownerInput, { target: { value: '@sre-oncall' } });
  fireEvent.keyDown(ownerInput, { key: 'Enter' });
  expect(within(screen.getByTestId('meta-field-owner')).getByRole('button').textContent).toBe(
    '@sre-oncall',
  );
  expect(screen.getByTestId('meta-tags-add').getAttribute('aria-haspopup')).toBe('dialog');
  const initialTagCount = screen.getAllByTestId('meta-tag-pill').length;
  expect(initialTagCount).toBeGreaterThan(0);
  const firstRemove = within(screen.getByTestId('meta-tags-list')).getAllByRole('button', {
    name: /Remove tag #/i,
  })[0];
  expect(firstRemove).toBeDefined();
  if (firstRemove) {
    fireEvent.click(firstRemove);
  }
  expect(screen.getAllByTestId('meta-tag-pill').length).toBe(initialTagCount - 1);

  // Switch top tab to History, select v2, inspect Changes + Content, and restore.
  fireEvent.click(screen.getByTestId('inspector-tab-history'));
  const historyItems = screen.getAllByTestId('history-item');
  expect(historyItems.length).toBe(4);

  // Latest revision (v4) shows current version label and hides document header actions.
  fireEvent.click(historyItems[0]!);
  expect(screen.getByTestId('revision-banner')).toBeDefined();
  expect(screen.getByTestId('revision-view')).toBeDefined();
  expect(screen.getByTestId('history-diff')).toBeDefined();
  expect(screen.getByTestId('history-current')).toBeDefined();
  expect(screen.queryByTestId('note-edit-action')).toBeNull();

  // Switch to Content tab inside RevisionView.
  fireEvent.click(screen.getByRole('radio', { name: 'Content' }));
  expect(screen.getByTestId('history-content')).toBeDefined();

  // Select older revision (v2) and restore via confirmation modal.
  fireEvent.click(historyItems[2]!);
  expect(screen.getByTestId('history-restore')).toBeDefined();
  fireEvent.click(screen.getByTestId('history-restore'));
  fireEvent.click(screen.getByTestId('history-restore-confirm'));

  // Restoring appends v5 and returns to live note reader.
  expect(screen.getByTestId('note-reader')).toBeDefined();
  expect(screen.getAllByTestId('history-item').length).toBe(5);
});

it('creates a real note when clicking a ghost link and supports partial/gap revision honesty', () => {
  const { unmount } = renderApp(['/n/n-pg-failover/zero-downtime-postgresql-failover']);

  // Inspect gap revision v2 honestly.
  fireEvent.click(screen.getByTestId('inspector-tab-history'));
  const pgHistory = screen.getAllByTestId('history-item');
  expect(pgHistory.length).toBe(3);
  fireEvent.click(pgHistory[1]!);
  expect(screen.getByTestId('history-gap')).toBeDefined();
  fireEvent.click(screen.getByTestId('history-back'));
  expect(screen.getByTestId('note-reader')).toBeDefined();

  // Clicking a ghost link in Links panel materializes the note and opens it.
  const ghostButton = within(screen.getByTestId('links-list')).getByText(
    'WAL archive verification',
  );
  fireEvent.click(ghostButton);
  expect(screen.getByRole('heading', { name: 'WAL archive verification' })).toBeDefined();
  unmount();

  // Partial snapshot notice on n-canon-cas v2.
  renderApp(['/n/n-canon-cas/canonical-storage-and-zstd-cas-layout']);
  fireEvent.click(screen.getByTestId('inspector-tab-history'));
  const casHistory = screen.getAllByTestId('history-item');
  fireEvent.click(casHistory[2]!);
  expect(screen.getByTestId('history-partial')).toBeDefined();
  fireEvent.click(screen.getByTestId('history-back'));

  // Move to Trash via header overflow menu -> DeletedNoteView -> Restore.
  fireEvent.click(screen.getByTestId('note-more-actions'));
  fireEvent.click(screen.getByTestId('note-move-to-trash-action'));
  fireEvent.click(screen.getByTestId('note-trash-confirm'));
  expect(screen.getByTestId('deleted-note-view')).toBeDefined();
  fireEvent.click(screen.getByTestId('deleted-note-restore'));
  expect(screen.getByTestId('note-reader')).toBeDefined();
});

it('renders Agents Abilities library, Explorer datasets, unhealthy attachment warning, and inline edit', async () => {
  renderApp(['/agents']);

  // /agents redirects to /agents/abilities/roles with Agents Explorer and Filters aside.
  expect(await screen.findByTestId('ability-library-role')).toBeDefined();
  expect(await screen.findByTestId('agents-explorer-aside')).toBeDefined();
  expect(screen.getByTestId('agents-top-pills')).toBeDefined();
  expect(await screen.findByTestId('ability-library-aside')).toBeDefined();

  // Filter library by search query.
  const search = screen.getByTestId('ability-filter-search');
  fireEvent.change(search, { target: { value: 'Storage Architect' } });
  expect(screen.getByTestId('ability-card-role-storage-architect')).toBeDefined();
  expect(screen.queryByTestId('ability-card-role-rust-reviewer')).toBeNull();

  // Open Storage Architect detail -> shows unhealthy disabled skill alert & edit mode.
  fireEvent.click(screen.getByTestId('ability-card-role-storage-architect'));
  expect(await screen.findByTestId('ability-detail-page')).toBeDefined();
  expect(screen.getByTestId('ability-unhealthy-alert')).toBeDefined();
  expect(await screen.findByTestId('ability-detail-aside-view')).toBeDefined();

  fireEvent.click(screen.getByTestId('ability-detail-edit'));
  expect(screen.getByTestId('ability-editor-surface')).toBeDefined();
  expect(screen.getByTestId('ability-detail-aside-edit')).toBeDefined();
  fireEvent.change(screen.getByTestId('ability-edit-description'), {
    target: { value: 'Updated storage invariants role description.' },
  });
  fireEvent.click(screen.getByTestId('ability-edit-save'));
  expect(screen.getByTestId('ability-detail-aside-view')).toBeDefined();
  expect(screen.getByText('Updated storage invariants role description.')).toBeDefined();
});

it('changes pin and nested note priorities independently and retains the expanded set', async () => {
  const port = createMockDataPort();
  renderApp(['/agents/context/core-architecture?role=role-storage-architect'], { dataPort: port });
  const group = await screen.findByTestId('context-set-cset-storage-invariants');
  const title = within(group).getByRole('button', { name: 'Storage invariants', expanded: false });
  fireEvent.click(title);
  const links = () => within(group).getAllByRole('link');
  const project = () =>
    port
      .getContextScope('engineering', 'core-architecture', 'role-storage-architect')
      .layers.find((layer) => layer.id === 'project')!.entries;
  const [first, second, third] = links();
  function move(control: HTMLElement, direction: string, commit = true): void {
    act(() => control.focus());
    fireEvent.keyDown(control, { key: ' ', ctrlKey: true });
    fireEvent.keyDown(control, { key: direction });
    fireEvent.keyDown(control, { key: commit ? 'Enter' : 'Escape' });
  }
  move(first!, 'ArrowDown', false);
  expect(links()).toEqual([first, second, third]);
  move(first!, 'ArrowDown');
  expect(links()).toEqual([second, first, third]);
  expect(document.activeElement).toBe(first);
  const receipt = within(screen.getByTestId('context-layer-project'));
  expect(receipt.getByText(/to position 2 of 3$/)).toBeDefined();
  move(first!, 'ArrowDown');
  expect(links()).toEqual([second, third, first]);
  expect(receipt.getByText(/to position 3 of 3$/)).toBeDefined();
  move(first!, 'ArrowUp');
  expect(project()[3]?.kind).toBe('set');
  act(() => {
    port.trashNote('n-canon-cas');
  });
  expect(project()[2]?.kind).toBe('set');
  move(title, 'ArrowUp');
  expect(project()[1]?.kind).toBe('set');
  expect(receipt.getByText('Moved Storage invariants to position 2 of 3')).toBeDefined();
  expect(title.getAttribute('aria-expanded')).toBe('true');
  expect(document.activeElement).toBe(title);
  expect(links()).toEqual([second, first, third]);
  expect(
    port.reorderContextEntry(
      'project:core-architecture',
      'n-adr-rustls',
      'stale',
      'cset-storage-invariants',
    ),
  ).toBeNull();
  expect(links()).toEqual([second, first, third]);
});

it('shows the full context, filters by layer and opens Activity with Sessions & Diagnostics', async () => {
  renderApp(['/agents/context/core-architecture?role=role-storage-architect']);

  expect(await screen.findByTestId('context-page-core-architecture')).toBeDefined();
  expect(screen.getByTestId('context-budget-bar')).toBeDefined();
  expect(await screen.findByTestId('context-aside')).toBeDefined();
  const budget = within(screen.getByTestId('context-budget-bar'));
  const project = budget.getByRole('button', { name: /Project/ });
  const role = budget.getByRole('button', { name: /Role/ });
  expect(budget.queryAllByRole('button', { pressed: true })).toHaveLength(0);
  expect(screen.getByTestId('context-layer-role')).toBeDefined();
  expect(screen.getByTestId('context-layer-personal')).toBeDefined();
  expect(screen.getByTestId('context-set-cset-storage-invariants')).toBeDefined();
  expect(screen.getByTestId('context-memory-m-arch-cas')).toBeDefined();
  expect(
    within(screen.getByTestId('context-layer-project')).getAllByRole('meter').length,
  ).toBeGreaterThan(0);

  fireEvent.click(project);
  expect(project.getAttribute('aria-pressed')).toBe('true');
  expect(screen.queryByTestId('context-layer-role')).toBeNull();
  expect(screen.queryByTestId('context-layer-personal')).toBeNull();
  expect(screen.getByTestId('context-layer-project')).toBeDefined();
  fireEvent.click(project);
  expect(screen.getByTestId('context-layer-personal')).toBeDefined();
  fireEvent.click(role);
  expect(screen.queryByTestId('context-layer-project')).toBeNull();
  fireEvent.click(project);
  expect(budget.getAllByRole('button', { pressed: true })).toHaveLength(2);
  expect(screen.getByTestId('context-layer-role')).toBeDefined();
  expect(screen.getByTestId('context-layer-project')).toBeDefined();
  expect(screen.queryByTestId('context-layer-personal')).toBeNull();
  fireEvent.keyDown(project, { key: 'Escape' });
  expect(budget.queryAllByRole('button', { pressed: true })).toHaveLength(0);
  expect(screen.getByTestId('context-layer-project')).toBeDefined();

  // Navigate to Activity -> flat timeline, Sessions grouping, Diagnostics tab, and episode detail.
  fireEvent.click(screen.getByTestId('agents-pill-activity'));
  // Let React commit the lazy route before querying the new page in jsdom.
  await act(async () => {
    await vi.dynamicImportSettled();
  });
  expect(await screen.findByTestId('activity-page')).toBeDefined();
  expect(screen.getByTestId('activity-flat-timeline')).toBeDefined();
  const activityAside = within(await screen.findByTestId('activity-aside'));
  const query = activityAside.getByPlaceholderText('Filter query text...');
  const search = activityAside.getByRole('checkbox', { name: 'Search' });
  expect(query.compareDocumentPosition(search) & Node.DOCUMENT_POSITION_FOLLOWING).toBeTruthy();

  fireEvent.click(screen.getByRole('radio', { name: 'Sessions' }));
  expect(screen.getByTestId('activity-sessions-list')).toBeDefined();
  const firstSession = within(screen.getByTestId('activity-sessions-list'))
    .getAllByRole('button', { expanded: false })
    .find((button) => !button.hasAttribute('aria-haspopup'));
  expect(firstSession).toBeDefined();
  expect(screen.queryByTestId('activity-event-evt-01')).toBeNull();
  fireEvent.click(firstSession!);
  expect(firstSession!.getAttribute('aria-expanded')).toBe('true');
  const event = within(screen.getByTestId('activity-event-evt-01')).getByRole('button');
  fireEvent.click(event);
  expect(event.getAttribute('aria-expanded')).toBe('true');
  fireEvent.click(firstSession!);
  fireEvent.click(firstSession!);
  expect(event.getAttribute('aria-expanded')).toBe('true');
  expect(screen.getByTestId('activity-event-evt-01').contains(event)).toBe(true);
  fireEvent.click(screen.getByRole('radio', { name: 'No session' }));
  expect(screen.getByTestId('activity-outside-timeline')).toBeDefined();
  expect(screen.queryByTestId('activity-sessions-list')).toBeNull();

  // Switch right aside to Diagnostics tab and click a recurring problem to filter flat stream.
  fireEvent.click(screen.getByTestId('activity-aside-tab-diagnostics'));
  expect(screen.getByTestId('activity-diagnostics-panel')).toBeDefined();
  fireEvent.click(screen.getByTestId('diag-problem-item'));
  expect(screen.getByTestId('activity-flat-timeline')).toBeDefined();
  expect(screen.getByTestId('activity-active-filters')).toBeDefined();
  const filters = within(screen.getByTestId('activity-active-filters'));
  fireEvent.click(filters.getByRole('button', { name: 'Reset filters Failed' }));
  expect(filters.queryByRole('button', { name: 'Reset filters Failed' })).toBeNull();
});

it('renders Trash with recovery statuses, archived spaces, partial confirm on single/bulk, and honest deleted note views', async () => {
  const { unmount } = renderApp(['/s/engineering/trash']);

  expect(await screen.findByTestId('trash-page')).toBeDefined();
  expect(screen.getByTestId('trash-row-space:legacy-wiki')).toBeDefined();
  expect(screen.getByTestId('trash-row-note:n-trash-full')).toBeDefined();
  expect(screen.getByTestId('trash-row-note:n-trash-partial')).toBeDefined();
  expect(screen.getByTestId('trash-row-note:n-trash-opaque')).toBeDefined();
  expect(screen.getByTestId('trash-row-note:n-trash-gap')).toBeDefined();

  // Filter to unavailable items -> shows only opaque & gap.
  fireEvent.click(screen.getByRole('radio', { name: "Can't restore" }));
  expect(screen.queryByTestId('trash-row-note:n-trash-full')).toBeNull();
  expect(screen.getByTestId('trash-row-note:n-trash-opaque')).toBeDefined();
  expect(screen.getByTestId('trash-row-note:n-trash-gap')).toBeDefined();

  // Back to All -> select all triggers StickyActionBar with proper aria-label, and bulk restore requires partial confirm.
  fireEvent.click(screen.getByRole('radio', { name: 'All items' }));
  fireEvent.click(screen.getByTestId('trash-select-all'));
  const bulkBar = screen.getByTestId('trash-bulk-bar');
  expect(bulkBar.getAttribute('aria-label')).toContain('selected');
  fireEvent.click(screen.getByTestId('trash-bulk-restore'));
  expect(screen.getByTestId('trash-bulk-partial-confirm')).toBeDefined();
  fireEvent.click(screen.getByTestId('trash-bulk-partial-confirm'));
  expect(screen.queryByTestId('trash-row-note:n-trash-full')).toBeNull();
  expect(screen.queryByTestId('trash-row-note:n-trash-partial')).toBeNull();
  unmount();

  // Inspect opaque deleted note -> shows literal raw source, honest description, and disabled Restore button.
  const opaque = renderApp(['/n/n-trash-opaque']);
  expect(screen.getByTestId('deleted-note-view')).toBeDefined();
  expect(screen.getByTestId('deleted-source-body')).toBeDefined();
  expect(screen.getByTestId<HTMLButtonElement>('deleted-note-restore').disabled).toBe(true);
  opaque.unmount();

  // Inspect partial deleted note -> Restore opens partial confirmation alertdialog before restoring.
  renderApp(['/n/n-trash-partial']);
  fireEvent.click(screen.getByTestId('deleted-note-restore'));
  expect(screen.getByTestId('deleted-note-partial-confirm')).toBeDefined();
  fireEvent.click(screen.getByTestId('deleted-note-partial-confirm'));
  expect(screen.getByTestId('note-reader')).toBeDefined();
});

it('renders standalone Auth screens with validation, empty-hash expired handling, and fail-closed API mode', async () => {
  const { unmount } = renderApp(['/auth/login']);
  expect(await screen.findByTestId('auth-login')).toBeDefined();
  expect(screen.getByTestId('auth-fixture-nav')).toBeDefined();
  fireEvent.change(screen.getByTestId('auth-identifier'), { target: { value: 'alex' } });
  fireEvent.change(screen.getByTestId('auth-password'), { target: { value: 'wrong' } });
  fireEvent.click(screen.getByTestId('auth-submit'));
  expect(screen.getByTestId('auth-error')).toBeDefined();
  unmount();

  // Non-fixture API port fails closed and hides fixture preview switcher.
  const apiPort = { ...createMockDataPort(), sourceKind: 'api' as const };
  const apiLogin = renderApp(['/auth/login'], { dataPort: apiPort });
  expect(await screen.findByTestId('auth-login')).toBeDefined();
  expect(screen.queryByTestId('auth-fixture-nav')).toBeNull();
  fireEvent.change(screen.getByTestId('auth-identifier'), { target: { value: 'alex' } });
  fireEvent.change(screen.getByTestId('auth-password'), { target: { value: 'valid-pass' } });
  fireEvent.click(screen.getByTestId('auth-submit'));
  expect(screen.getByTestId('auth-error')).toBeDefined();
  apiLogin.unmount();

  const setup = renderApp(['/auth/setup']);
  expect(await screen.findByTestId('auth-setup')).toBeDefined();
  fireEvent.change(screen.getByTestId('auth-setup-username'), { target: { value: 'alex' } });
  fireEvent.change(screen.getByTestId('auth-setup-password'), { target: { value: 'short' } });
  fireEvent.change(screen.getByTestId('auth-setup-confirm'), { target: { value: 'short' } });
  fireEvent.click(screen.getByTestId('auth-setup-submit'));
  expect(screen.getByTestId('auth-error')).toBeDefined();
  setup.unmount();

  // Empty invite hash is treated as expired/dead link (never renders password form without a token).
  const emptyInvite = renderApp(['/auth/invite']);
  expect(await screen.findByTestId('auth-invite-dead')).toBeDefined();
  emptyInvite.unmount();

  const activeInvite = renderApp(['/auth/invite#invite']);
  expect(await screen.findByTestId('auth-invite')).toBeDefined();
  activeInvite.unmount();

  renderApp(['/auth/access-lost']);
  expect(await screen.findByTestId('auth-access-lost')).toBeDefined();
});

it('moves a folder with its cover, children and project while rejecting cycles', () => {
  const port = createMockDataPort();
  const updates = vi.fn();
  const unsubscribe = port.subscribe(updates);
  expect(port.moveFolder('engineering', 'fld-arch', 'fld-storage')).toBeNull();
  expect(port.moveFolder('engineering', 'fld-arch', 'fld-arch')).toBeNull();
  expect(port.moveFolder('engineering', 'fld-arch', 'fld-read')).toBeNull();
  expect(port.moveFolder('engineering', 'fld-arch', null)).toBeNull();
  expect(updates).not.toHaveBeenCalled();
  expect(port.moveFolder('engineering', 'fld-arch', 'fld-notes')?.path).toBe('notes/architecture');
  expect(updates).toHaveBeenCalledTimes(1);
  expect(port.getFolderById('fld-storage')?.folder.parentPath).toBe('notes/architecture');
  expect(port.getNote('n-canon-cas')?.filePath).toBe(
    'notes/architecture/storage/canonical-storage-and-zstd-cas-layout.md',
  );
  expect(port.getNote('n-arch-index')?.filePath).toBe('notes/architecture/index.md');
  expect(
    port.getDashboard('engineering')?.projects.find((p) => p.slug === 'core-architecture')?.path,
  ).toBe('notes/architecture');
  expect(port.moveFolder('engineering', 'fld-arch', null)?.path).toBe('architecture');
  expect(port.getNote('n-canon-cas')?.folderPath).toBe('architecture/storage');
  unsubscribe();
});

it('keeps focus and selection when moving a folder immediately after opening it', () => {
  const dataPort = createMockDataPort();
  renderApp(['/n/n-canon-cas/canonical-storage-and-zstd-cas-layout'], { dataPort });
  const tree = screen.getByRole('tree', { name: 'Engineering Files' });
  const storage = () => within(tree).getByRole('treeitem', { name: /^storage,/ });
  const source = storage();
  act(() => {
    source.focus();
    fireEvent.click(source);
    fireEvent.keyDown(source, { key: ' ', ctrlKey: true });
    // The top level sits above the first folder.
    fireEvent.keyDown(source, { key: 'ArrowUp' });
    fireEvent.keyDown(source, { key: 'ArrowUp' });
    fireEvent.keyDown(source, { key: 'Enter' });
  });
  expect(dataPort.getNote('n-canon-cas')?.folderPath).toBe('storage');
  expect(storage().getAttribute('aria-selected')).toBe('true');
  expect(storage().getAttribute('aria-expanded')).toBe('true');
  expect(document.activeElement).toBe(storage());
});

it('lets the explorer move a note out of a nested folder without changing its identity', () => {
  const dataPort = createMockDataPort();
  renderApp(['/n/n-canon-cas/canonical-storage-and-zstd-cas-layout'], { dataPort });
  const tree = screen.getByRole('tree', { name: 'Engineering Files' });
  const row = within(tree).getByRole('treeitem', { name: 'Canonical storage and Zstd CAS layout' });
  act(() => row.focus());
  fireEvent.keyDown(row, { key: ' ', ctrlKey: true });
  // The previous two visible entries are storage and its parent architecture.
  fireEvent.keyDown(row, { key: 'ArrowUp' });
  fireEvent.keyDown(row, { key: 'ArrowUp' });
  fireEvent.keyDown(row, { key: 'Enter' });
  expect(dataPort.getNote('n-canon-cas')?.filePath).toBe(
    'architecture/canonical-storage-and-zstd-cas-layout.md',
  );
  expect(
    within(tree)
      .getByRole('treeitem', { name: 'Canonical storage and Zstd CAS layout' })
      .getAttribute('aria-selected'),
  ).toBe('true');
});

it('renders Declarative Views (nota) in full-width workspace mode with live card move, Trash modal, and inline mode', () => {
  const { unmount } = renderApp(['/n/n-release-checklist/v1-0-release-readiness-checklist']);

  // Full-width workspace mode hides the right NoteInspector and mounts Board & Table tabs.
  expect(screen.getByTestId('note-reader-workspace')).toBeDefined();
  expect(screen.queryByTestId('note-inspector')).toBeNull();
  expect(screen.getByTestId('nota-board-view')).toBeDefined();
  expect(screen.getByTestId('nota-board-col-accepted')).toBeDefined();

  // The title link opens the note on Enter and picks it up on Space.
  const link = within(screen.getByTestId('nota-board-card-n-canon-cas')).getByRole('link');
  act(() => link.focus());
  for (const key of [' ', 'ArrowLeft', 'ArrowLeft', 'Enter']) {
    fireEvent.keyDown(link, { key });
  }
  expect(
    within(screen.getByTestId('nota-board-col-draft')).getByTestId('nota-board-card-n-canon-cas'),
  ).toBeDefined();

  // Switch to Table tab inside the same nota block.
  fireEvent.click(screen.getByTestId('nota-tab-table-1'));
  expect(screen.getByTestId('nota-table-view')).toBeDefined();

  // Standalone workspace nota note supports Move to Trash cleanly.
  fireEvent.click(screen.getByTestId('note-more-actions'));
  fireEvent.click(screen.getByTestId('note-move-to-trash-action'));
  expect(screen.getByTestId('note-trash-confirm')).toBeDefined();
  fireEvent.click(screen.getByTestId('note-trash-confirm'));
  expect(screen.getByTestId('deleted-note-view')).toBeDefined();
  unmount();

  // Inline embedded nota block inside Architecture folder page keeps prose + NoteInspector.
  renderApp(['/n/n-arch-index/architecture']);
  expect(screen.getByTestId('note-reader')).toBeDefined();
  expect(screen.getByTestId('note-inspector')).toBeDefined();
  expect(screen.getByTestId('nota-table-view')).toBeDefined();
});

it('focuses the destination when a keyboard move filters the card out of the board', async () => {
  const dataPort = createMockDataPort();
  const note = dataPort.getNote('n-release-checklist')!;
  dataPort.saveNote({
    ...note,
    fields: note.fields ?? {},
    markdown: note.markdown.replace(
      '  scope: space',
      '  scope: space\n  filter:\n    field: status=draft',
    ),
  });
  renderApp(['/n/n-release-checklist/v1-0-release-readiness-checklist?order=manual'], { dataPort });
  const board = within(screen.getByTestId('nota-board-view'));
  const link = within(board.getByTestId('nota-board-card-n-ci-shards')).getByRole('link');
  act(() => link.focus());
  for (const key of [' ', 'ArrowRight', 'ArrowRight', 'Enter']) {
    fireEvent.keyDown(link, { key });
  }

  expect(board.queryByTestId('nota-board-card-n-ci-shards')).toBeNull();
  const receipt = await board.findByText(/Moved to Accepted/);
  expect(receipt.getAttribute('role')).toBe('status');
  expect(document.activeElement).toBe(
    within(board.getByTestId('nota-board-col-accepted')).getByRole('heading'),
  );
  expect(receipt.textContent).not.toContain('position');
});

it('lets the workspace and embedded boards scroll directly', () => {
  const resize = new Set<() => void>();
  class BoardObserver {
    constructor(private readonly callback: ResizeObserverCallback) {}
    observe(target: Element) {
      if (target.getAttribute('data-testid') === 'nota-board-strip') {
        resize.add(this.notify);
      }
    }
    notify = () => this.callback([], this);
    unobserve() {
      resize.delete(this.notify);
    }
    disconnect() {
      resize.delete(this.notify);
    }
  }
  vi.stubGlobal('ResizeObserver', BoardObserver);
  function overflowBoard() {
    const board = screen.getByTestId('nota-board-view');
    const strip = within(board).getByTestId('nota-board-strip');
    // jsdom does not lay out the columns. Simulate the same overflow in both views.
    Object.defineProperties(strip, {
      clientWidth: { value: 680 },
      scrollWidth: { value: 916 },
    });
    vi.spyOn(strip.children[1]!, 'getBoundingClientRect').mockReturnValue(
      new DOMRect(232, 0, 220, 100),
    );
    act(() => resize.forEach((notify) => notify()));
    return { board, strip };
  }

  const workspace = renderApp(['/n/n-release-checklist/v1-0-release-readiness-checklist']);
  expect(
    within(overflowBoard().board).queryByRole('button', { name: 'Jump to column' }),
  ).toBeNull();
  workspace.unmount();

  renderApp(['/n/n-arch-index/architecture']);
  fireEvent.click(screen.getByTestId('nota-tab-board-1'));
  const { board, strip } = overflowBoard();
  expect(within(board).queryByRole('button', { name: 'Jump to column' })).toBeNull();
  expect(board.closest<HTMLElement>('[role="tabpanel"]')?.tabIndex).toBe(-1);
  expect(strip.tabIndex).toBe(0);
  expect(screen.getByTestId('board-order')).toBeDefined();
  expect(screen.getByTestId('board-options')).toBeDefined();
});

it('edits notes via @notarium/package-editor with Preview, kebab menu, dirty-draft guard on +, and revision save', async () => {
  renderApp(['/n/n-canon-cas/canonical-storage-and-zstd-cas-layout']);

  fireEvent.click(screen.getByTestId('note-edit-action'));
  expect(await screen.findByTestId('note-editor-surface')).toBeDefined();
  expect(await screen.findByTestId('editor-meta-aside')).toBeDefined();
  expect(screen.getByTestId('editor-statusbar')).toBeDefined();
  // Existing note keeps its overflow kebab menu while editing.
  expect(screen.getByTestId('note-more-actions')).toBeDefined();

  const textarea = screen.getByTestId<HTMLTextAreaElement>('note-editor-textarea');
  fireEvent.change(textarea, {
    target: { value: `${textarea.value}\n\nVerified offline round-trip note edit.` },
  });

  // Clicking Explorer `+` while dirty opens the discard confirmation dialog instead of silently wiping edits.
  fireEvent.click(screen.getByTestId('explorer-new-note'));
  expect(screen.getByTestId('editor-discard-confirm')).toBeDefined();
  fireEvent.click(screen.getByTestId('editor-discard-keep'));

  // Toggle Preview -> renders MarkdownBody cleanly, then back to Edit and Save.
  fireEvent.click(screen.getByTestId('editor-preview-toggle'));
  expect(screen.getByTestId('editor-preview-body')).toBeDefined();
  fireEvent.click(screen.getByTestId('editor-preview-toggle'));

  fireEvent.click(screen.getByTestId('editor-save-action'));
  expect(screen.getByTestId('note-reader')).toBeDefined();
  expect(screen.getByText(/Verified offline round-trip note edit\./)).toBeDefined();
});

it('ignores prototype-key field query params in Feed without crashing', async () => {
  renderApp(['/s/engineering/feed?field=toString:x&field=__proto__:polluted&field=constructor:1']);
  expect(await screen.findByTestId('feed-page')).toBeDefined();
});

it('handles global e, Preview Escape, and Preview Mod+S despite closed Unica dialogs in the DOM', async () => {
  renderApp(['/n/n-canon-cas/canonical-storage-and-zstd-cas-layout']);
  expect(screen.getByTestId('note-reader')).toBeDefined();

  // Global `e` opens the editor even though closed Spotlight/Modal <dialog> elements exist in DOM.
  fireEvent.keyDown(window, { key: 'e', code: 'KeyE' });
  expect(await screen.findByTestId('note-editor-surface')).toBeDefined();

  // Switch to Preview, then press Escape to exit clean draft.
  fireEvent.click(screen.getByTestId('editor-preview-toggle'));
  expect(screen.getByTestId('editor-preview-body')).toBeDefined();
  fireEvent.keyDown(window, { key: 'Escape', code: 'Escape' });
  expect(screen.getByTestId('note-reader')).toBeDefined();

  // Re-enter via `e`, edit, switch to Preview, and save via Mod+S.
  fireEvent.keyDown(window, { key: 'e', code: 'KeyE' });
  const textarea = await screen.findByTestId<HTMLTextAreaElement>('note-editor-textarea');
  fireEvent.change(textarea, {
    target: { value: `${textarea.value}\n\nSaved from preview shortcut.` },
  });
  fireEvent.click(screen.getByTestId('editor-preview-toggle'));
  expect(screen.getByTestId('editor-preview-body')).toBeDefined();
  fireEvent.keyDown(window, { key: 's', code: 'KeyS', ctrlKey: true });
  expect(screen.getByTestId('note-reader')).toBeDefined();
  expect(screen.getByText(/Saved from preview shortcut\./)).toBeDefined();

  // Opening Spotlight (an OPEN native <dialog open>) suppresses global `e`.
  fireEvent.keyDown(window, { key: 'p', code: 'KeyP', ctrlKey: true });
  expect(await screen.findByTestId('spotlight-input')).toBeDefined();
  fireEvent.keyDown(window, { key: 'e', code: 'KeyE' });
  expect(screen.queryByTestId('note-editor-surface')).toBeNull();
});

it('keeps a conversation and its draft when moving to the note inspector and back', async () => {
  const port = createMockDataPort();
  renderApp(['/s/engineering/chats/review'], { dataPort: port });
  const draft = await screen.findByRole('textbox', { name: 'Message' });
  fireEvent.change(draft, { target: { value: 'Keep my draft' } });
  fireEvent.click(screen.getByTestId('chat-dock'));
  await screen.findByTestId('chat-expand');
  expect(screen.getByTestId('note-reader')).toBeDefined();
  expect(await screen.findByDisplayValue('Keep my draft')).toBeDefined();
  fireEvent.click(screen.getByRole('button', { name: 'Apply edit' }));
  expect(port.getNote('n-backup-restore')?.markdown).toContain('Record the retention period');
  fireEvent.click(screen.getByTestId('chat-expand'));
  expect(await screen.findByDisplayValue('Keep my draft')).toBeDefined();
  expect(screen.getByText('Edit applied')).toBeDefined();
});

it('separates the evidence for an edit from approval of a future review', async () => {
  renderApp(['/s/engineering/chats/review'], { dataPort: createMockDataPort() });
  const evidence = await screen.findByRole('button', { name: 'Checked the list' });
  expect(evidence.getAttribute('aria-expanded')).toBe('false');
  expect(screen.queryByRole('button', { name: 'Start review' })).toBeNull();
  fireEvent.click(evidence);
  expect(evidence.getAttribute('aria-expanded')).toBe('true');
  expect(await screen.findByText('Checked all three items')).toBeDefined();
  fireEvent.click(screen.getByTestId('chat-dock'));
  expect(
    (await screen.findByRole('button', { name: 'Checked the list' })).getAttribute('aria-expanded'),
  ).toBe('true');
});

it('keeps the stopped state visible when the reader folds a running plan', async () => {
  renderApp(['/s/engineering/chats/plan'], { dataPort: createMockDataPort() });
  fireEvent.click(await screen.findByRole('button', { name: 'Start review' }));
  const plan = screen.getByRole('button', { name: /Plan.*0.*3/ });
  fireEvent.click(plan);
  fireEvent.click(screen.getByRole('button', { name: 'Stop response' }));
  expect(plan.getAttribute('aria-expanded')).toBe('false');
  expect(screen.getByText('Stopped', { selector: '.chat-plan-current span' })).toBeDefined();
  expect(screen.getByRole('button', { name: 'Run again' })).toBeDefined();
});

it('keeps the proposed plan pending while answering a separate question', async () => {
  renderApp(['/s/engineering/chats/plan'], { dataPort: createMockDataPort() });
  const draft = await screen.findByRole('textbox', { name: 'Message' });
  vi.useFakeTimers();
  try {
    fireEvent.change(draft, { target: { value: 'Summarize this note first' } });
    fireEvent.click(screen.getByRole('button', { name: 'Send message' }));
    act(() => {
      vi.advanceTimersByTime(2400);
    });
    expect(screen.getByRole('button', { name: /Plan.*0.*3/ })).toBeDefined();
    expect(screen.getByRole('button', { name: 'Stop response' })).toBeDefined();
  } finally {
    vi.useRealTimers();
  }
});

it('shows Current note on slugged note routes, drops trashed context chips, and suppresses c on chat pages', async () => {
  const port = createMockDataPort();
  renderApp(['/n/n-backup-restore/restore-from-snapshot-backup?chat=review'], { dataPort: port });
  expect(await screen.findByRole('button', { name: 'Remove Current note' })).toBeDefined();

  fireEvent.click(screen.getByTestId('chat-expand'));
  expect(
    await screen.findByRole('button', { name: 'Remove Restore from snapshot backup' }),
  ).toBeDefined();

  act(() => {
    port.trashNote('n-backup-restore');
  });
  expect(screen.queryByRole('button', { name: 'Remove Restore from snapshot backup' })).toBeNull();
  expect(screen.queryByRole('button', { name: /Remove n-backup-restore/ })).toBeNull();

  fireEvent.keyDown(window, { key: 'c', code: 'KeyC' });
  expect(screen.queryByTestId('note-editor-surface')).toBeNull();
});
