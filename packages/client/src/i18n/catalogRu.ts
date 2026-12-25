import ruChat from './locales/ru/chat.json' with { type: 'json' };
import ruAgents from './locales/ru/agents.json' with { type: 'json' };
import ruAuth from './locales/ru/auth.json' with { type: 'json' };
import ruCommon from './locales/ru/common.json' with { type: 'json' };
import ruDashboard from './locales/ru/dashboard.json' with { type: 'json' };
import ruEditor from './locales/ru/editor.json' with { type: 'json' };
import ruFeed from './locales/ru/feed.json' with { type: 'json' };
import ruManagement from './locales/ru/management.json' with { type: 'json' };
import ruReader from './locales/ru/reader.json' with { type: 'json' };
import ruSettings from './locales/ru/settings.json' with { type: 'json' };
import ruShell from './locales/ru/shell.json' with { type: 'json' };
import ruSpotlight from './locales/ru/spotlight.json' with { type: 'json' };
import ruTrash from './locales/ru/trash.json' with { type: 'json' };
import ruUnica from './locales/ru/unica.json' with { type: 'json' };
import ruViews from './locales/ru/views.json' with { type: 'json' };
import { flattenCatalogTree, type FlatCatalog } from './catalog.js';

export const RAW_RU_CATALOG = {
  chat: ruChat,
  agents: ruAgents,
  auth: ruAuth,
  common: ruCommon,
  shell: ruShell,
  dashboard: ruDashboard,
  editor: ruEditor,
  feed: ruFeed,
  spotlight: ruSpotlight,
  reader: ruReader,
  settings: ruSettings,
  management: ruManagement,
  trash: ruTrash,
  unica: ruUnica,
  views: ruViews,
} as const;

export const FLAT_RU_CATALOG: FlatCatalog = flattenCatalogTree(RAW_RU_CATALOG);
