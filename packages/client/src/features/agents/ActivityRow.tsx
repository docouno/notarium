import { Collapsible, CollapsibleContent, CollapsibleTrigger, Icon } from '@docouno/unica';
import { ChevronRight } from 'lucide-react';
import { useId, type ReactElement, type ReactNode } from 'react';
import styles from './Activity.module.css';

interface ActivityRowProps {
  readonly label: ReactNode;
  readonly supporting?: ReactNode;
  readonly signal?: ReactNode;
  readonly meta: ReactNode;
  readonly media?: ReactNode;
  readonly session?: boolean;
  readonly actions?: ReactNode;
  readonly children?: ReactNode;
  readonly 'data-testid': string;
  readonly 'data-error'?: string | undefined;
}

// The disclosure, session menu and destination links are sibling targets.
// A static activity has no click handler and never gets a disclosure fill.
export function ActivityRow({
  label,
  supporting,
  signal,
  meta,
  media,
  session,
  actions,
  children,
  ...data
}: ActivityRowProps): ReactElement {
  const id = useId();
  const expands = Boolean(children);
  const description = [supporting && id + '-context', signal && id + '-outcome', id + '-time']
    .filter(Boolean)
    .join(' ');
  const header = (
    <div className={styles.activityHead}>
      {expands && (
        <CollapsibleTrigger asChild aria-labelledby={id} aria-describedby={description}>
          <button className={styles.toggle} type="button">
            <Icon icon={ChevronRight} usage="slot" size="m" className={styles.caret} />
          </button>
        </CollapsibleTrigger>
      )}
      <div className={styles.summary}>
        <div className={styles.activityTitle} id={id}>
          {media && <span className={styles.media}>{media}</span>}
          <span>{label}</span>
        </div>
        {signal && (
          <span id={id + '-outcome'} className={styles.signal}>
            {signal}
          </span>
        )}
        <span id={id + '-time'} className={styles.time}>
          {meta}
        </span>
      </div>
      {supporting && (
        <div id={id + '-context'} className={styles.supporting}>
          {supporting}
        </div>
      )}
      {actions && <div className={styles.menu}>{actions}</div>}
    </div>
  );
  return (
    <li {...data} className={styles.entry} data-session={session || undefined}>
      {expands ? (
        <Collapsible lazyMount>
          {header}
          <CollapsibleContent padded={false}>
            <div className={session ? styles.sessionBody : styles.details}>{children}</div>
          </CollapsibleContent>
        </Collapsible>
      ) : (
        header
      )}
    </li>
  );
}
