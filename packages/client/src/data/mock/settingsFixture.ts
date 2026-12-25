import type {
  DeclaredField,
  ModelProviderConfig,
  PersonalAccessToken,
  SpaceMember,
  TelemetrySettings,
  UserPreferences,
  UserProfile,
} from '../types.js';

export const INITIAL_USER_PREFERENCES: UserPreferences = {
  readingSize: 'm',
  readingFont: 'inter',
  editorMode: 'wysiwym',
  codeTheme: 'frost',
  keyboardPreset: 'notarium',
};

export const INITIAL_USER_PROFILE: UserProfile = {
  displayName: 'Alex Rivera',
  username: 'alex',
  email: 'alex@notarium.local',
  admin: true,
  aboutMarkdown: [
    'Staff systems engineer working on storage internals, search indexing, and desktop reliability.',
    '',
    '- Prefer concise, factual answers backed by file paths and measurements.',
    '- Flag trade-offs explicitly before irreversible schema or API changes.',
    '- Keep public docs and commit messages in English.',
  ].join('\n'),
};

export const INITIAL_TOKENS: readonly PersonalAccessToken[] = [
  {
    id: 'pat-cli',
    name: 'Local CLI sync',
    prefix: 'ntrm_8f4c',
    scope: 'write',
    createdAt: '2026-10-14T09:15:00Z',
    lastUsedAt: '2026-12-06T02:10:00Z',
    expiresAt: '2027-04-14T09:15:00Z',
  },
  {
    id: 'pat-ci',
    name: 'CI architecture publisher',
    prefix: 'ntrm_2a91',
    scope: 'read',
    createdAt: '2026-11-02T14:40:00Z',
    lastUsedAt: '2026-12-05T19:00:00Z',
    expiresAt: null,
  },
];

export const INITIAL_PROVIDERS: readonly ModelProviderConfig[] = [
  {
    id: 'prov-onnx',
    name: 'Local ONNX Runtime',
    kind: 'local',
    configured: true,
    enabled: true,
    defaultModel: 'bge-small-en-v1.5-int8',
    endpoint: 'in-process (load-dynamic)',
  },
  {
    id: 'prov-anthropic',
    name: 'Anthropic',
    kind: 'cloud',
    configured: true,
    enabled: true,
    defaultModel: 'claude-sonnet-4-5',
  },
  {
    id: 'prov-openai',
    name: 'OpenAI',
    kind: 'cloud',
    configured: false,
    enabled: false,
    defaultModel: 'gpt-5-mini',
  },
];

export const INITIAL_TELEMETRY: TelemetrySettings = {
  detailedEnabled: false,
  compactRetentionDays: 90,
  detailedRetentionDays: 30,
};

export const INITIAL_SPACE_ALIASES: Record<string, readonly string[]> = {
  engineering: ['platform-eng', 'core'],
  personal: [],
};

export const INITIAL_SPACE_MEMBERS: Record<string, readonly SpaceMember[]> = {
  engineering: [
    {
      id: 'mem-alex',
      name: 'Alex Rivera',
      username: 'alex',
      email: 'alex@notarium.local',
      role: 'owner',
      joinedAt: '2026-08-01T10:00:00Z',
      isSelf: true,
    },
    {
      id: 'mem-marcus',
      name: 'Marcus Chen',
      username: 'mchen',
      email: 'marcus@notarium.local',
      role: 'editor',
      joinedAt: '2026-08-12T15:30:00Z',
    },
    {
      id: 'mem-elena',
      name: 'Elena Rostova',
      username: 'erostova',
      email: 'elena@notarium.local',
      role: 'editor',
      joinedAt: '2026-09-04T11:20:00Z',
    },
    {
      id: 'mem-priya',
      name: 'Priya Nair',
      username: 'pnair',
      email: 'priya@notarium.local',
      role: 'reader',
      joinedAt: '2026-10-19T08:45:00Z',
    },
  ],
  personal: [],
};

export const INITIAL_DECLARED_FIELDS: Record<string, readonly DeclaredField[]> = {
  engineering: [
    {
      id: 'fld-status',
      key: 'status',
      label: 'Status',
      type: 'enum',
      values: ['draft', 'in-review', 'accepted', 'deprecated'],
      optionTones: {
        draft: 'neutral',
        'in-review': 'warning',
        accepted: 'success',
        deprecated: 'danger',
      },
      card: true,
      required: false,
    },
    {
      id: 'fld-owner',
      key: 'owner',
      label: 'Owner',
      type: 'user',
      required: false,
    },
    {
      id: 'fld-area',
      key: 'area',
      label: 'Area',
      type: 'enum',
      values: ['storage', 'search', 'collab', 'web', 'desktop'],
      card: true,
      required: false,
    },
    {
      id: 'fld-review-by',
      key: 'review_by',
      label: 'Review by',
      type: 'date',
      required: false,
    },
  ],
  personal: [
    {
      id: 'fld-pers-kind',
      key: 'kind',
      label: 'Kind',
      type: 'enum',
      values: ['journal', 'reading', 'idea'],
      optionTones: {
        journal: 'info',
        reading: 'neutral',
        idea: 'success',
      },
      card: true,
      required: false,
    },
  ],
};
