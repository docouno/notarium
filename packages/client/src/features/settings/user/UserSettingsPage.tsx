import { Fragment, useMemo, type ReactElement } from 'react';
import { useNavigate, useParams } from 'react-router';
import { Divider, NavItem, NavList, SectionLayout, type NavItemProps } from '@docouno/unica';
import { Activity, CircleUser, Cpu, Info, Keyboard, Palette, ShieldCheck } from 'lucide-react';
import {
  parseUserSettingsTab,
  settingsRoute,
  type UserSettingsTab,
} from '../../../app/routePaths.js';
import { useI18n } from '../../../i18n/index.js';
import styles from '../SettingsTabs.module.css';
import { AboutTab } from './AboutTab.js';
import { AccountTab } from './AccountTab.js';
import { AppearanceTab } from './AppearanceTab.js';
import { KeyboardTab } from './KeyboardTab.js';
import { ProfileTab } from './ProfileTab.js';
import { ProvidersTab } from './ProvidersTab.js';
import { TelemetryTab } from './TelemetryTab.js';

interface SettingsNavGroup {
  readonly id: string;
  readonly ariaLabel: string;
  readonly items: readonly {
    readonly id: UserSettingsTab;
    readonly label: string;
    readonly icon: NavItemProps['icon'];
  }[];
}

export function UserSettingsPage(): ReactElement {
  const { tab } = useParams<{ tab?: string }>();
  const navigate = useNavigate();
  const { t } = useI18n();
  const active = parseUserSettingsTab(tab);

  const groups = useMemo<readonly SettingsNavGroup[]>(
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
    <div className={styles.stage}>
      <SectionLayout
        navigation={(close) => (
          <div className={styles.rail} data-testid="section-layout-rail">
            {groups.map((group, index) => (
              <Fragment key={group.id}>
                {index > 0 && (
                  <div className={styles.groupSep} aria-hidden="true">
                    <Divider />
                  </div>
                )}
                <NavList
                  aria-label={group.ariaLabel}
                  value={active}
                  onActivate={(value) => {
                    close();
                    Promise.resolve(navigate(settingsRoute(value as UserSettingsTab))).catch(
                      () => undefined,
                    );
                  }}
                >
                  {group.items.map((item) => (
                    <NavItem key={item.id} value={item.id} label={item.label} icon={item.icon} />
                  ))}
                </NavList>
              </Fragment>
            ))}
          </div>
        )}
      >
        {renderPanel()}
      </SectionLayout>
    </div>
  );
}
