import { useMemo, type ReactElement } from 'react';
import { useNavigate, useParams } from 'react-router';
import { Activity, CircleUser, Cpu, Info, Keyboard, Palette, ShieldCheck } from 'lucide-react';
import {
  parseUserSettingsTab,
  settingsRoute,
  type UserSettingsTab,
} from '../../../app/routePaths.js';
import { useI18n } from '../../../i18n/index.js';
import {
  SectionLayout,
  type SectionNavGroup,
} from '../../../widgets/SectionLayout/SectionLayout.js';
import { AboutTab } from './AboutTab.js';
import { AccountTab } from './AccountTab.js';
import { AppearanceTab } from './AppearanceTab.js';
import { KeyboardTab } from './KeyboardTab.js';
import { ProfileTab } from './ProfileTab.js';
import { ProvidersTab } from './ProvidersTab.js';
import { TelemetryTab } from './TelemetryTab.js';

export function UserSettingsPage(): ReactElement {
  const { tab } = useParams<{ tab?: string }>();
  const navigate = useNavigate();
  const { t } = useI18n();
  const active = parseUserSettingsTab(tab);

  const groups = useMemo<readonly SectionNavGroup[]>(
    () => [
      {
        id: 'preferences',
        ariaLabel: t('settings.groups.preferences'),
        items: [
          { id: 'appearance', label: t('settings.tabs.appearance'), icon: Palette },
          { id: 'keyboard', label: t('settings.tabs.keyboard'), icon: Keyboard },
        ],
      },
      {
        id: 'account',
        ariaLabel: t('settings.groups.account'),
        items: [
          { id: 'profile', label: t('settings.tabs.profile'), icon: CircleUser },
          { id: 'account', label: t('settings.tabs.account'), icon: ShieldCheck },
          { id: 'providers', label: t('settings.tabs.providers'), icon: Cpu },
        ],
      },
      {
        id: 'system',
        ariaLabel: t('settings.groups.system'),
        items: [
          { id: 'telemetry', label: t('settings.tabs.telemetry'), icon: Activity },
          { id: 'about', label: t('settings.tabs.about'), icon: Info },
        ],
      },
    ],
    [t],
  );

  function renderPanel(): ReactElement {
    switch (active) {
      case 'appearance':
        return <AppearanceTab />;
      case 'keyboard':
        return <KeyboardTab />;
      case 'profile':
        return <ProfileTab />;
      case 'account':
        return <AccountTab />;
      case 'providers':
        return <ProvidersTab />;
      case 'telemetry':
        return <TelemetryTab />;
      case 'about':
        return <AboutTab />;
    }
  }

  return (
    <SectionLayout
      groups={groups}
      activeId={active}
      onSelect={(next) => {
        Promise.resolve(navigate(settingsRoute(next as UserSettingsTab))).catch(() => undefined);
      }}
    >
      {renderPanel()}
    </SectionLayout>
  );
}
