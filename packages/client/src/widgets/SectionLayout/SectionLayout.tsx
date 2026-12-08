import { Fragment, type ReactElement, type ReactNode } from 'react';
import { Divider, NavItem, NavList, type NavItemProps } from '@docouno/unica';
import styles from './SectionLayout.module.css';

export interface SectionNavItem {
  readonly id: string;
  readonly label: string;
  readonly icon?: NavItemProps['icon'];
  readonly count?: number;
}

export interface SectionNavGroup {
  readonly id: string;
  readonly ariaLabel: string;
  readonly items: readonly SectionNavItem[];
}

/**
 * Reusable in-page two-column layout shared by User Settings, Space Management,
 * and future sectioned workspaces (such as Agents): a sticky left scope rail
 * beside the active content panel inside a single centered stage column, with
 * no outer AppShellAside chrome.
 */
export function SectionLayout({
  groups,
  activeId,
  onSelect,
  sectionTabs,
  children,
}: {
  readonly groups?: readonly SectionNavGroup[];
  readonly activeId?: string;
  readonly onSelect?: (id: string) => void;
  readonly sectionTabs?: ReactNode;
  readonly children: ReactNode;
}): ReactElement {
  const visibleGroups = (groups ?? []).filter((g) => g.items.length > 0);
  const hasRail = visibleGroups.length > 0;

  return (
    <div className={styles.outer}>
      <div className={styles.inner}>
        {sectionTabs && <div className={styles.sectionTabs}>{sectionTabs}</div>}
        <div className={`${styles.body} ${!hasRail ? styles.bodyNoRail : ''}`}>
          {hasRail && (
            <div className={styles.rail} data-testid="section-layout-rail">
              {visibleGroups.map((group, index) => (
                <Fragment key={group.id}>
                  {index > 0 && (
                    <div className={styles.groupSep} aria-hidden="true">
                      <Divider />
                    </div>
                  )}
                  <NavList
                    aria-label={group.ariaLabel}
                    value={activeId ?? null}
                    onActivate={(value) => onSelect?.(value)}
                  >
                    {group.items.map((item) => (
                      <NavItem
                        key={item.id}
                        value={item.id}
                        label={item.label}
                        {...(item.icon ? { icon: item.icon } : {})}
                        {...(item.count !== undefined ? { count: item.count } : {})}
                      />
                    ))}
                  </NavList>
                </Fragment>
              ))}
            </div>
          )}
          <section className={styles.panel}>{children}</section>
        </div>
      </div>
    </div>
  );
}
