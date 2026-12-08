import { useId, type ReactElement } from 'react';
import type { NoteCoverArt } from '../../data/types.js';
import styles from './NoteCoverGraphic.module.css';

/**
 * Offline-safe, theme-native architectural cover graphics for Feed cards and
 * Timeline gutter thumbnails. Uses only Unica semantic CSS custom properties.
 */
export function NoteCoverGraphic({
  art,
  className,
}: {
  readonly art: NoteCoverArt;
  readonly className?: string | undefined;
}): ReactElement {
  const patternId = useId();

  return (
    <div
      className={className ? `${styles.frame} ${className}` : styles.frame}
      data-art={art}
      aria-hidden="true"
    >
      <svg className={styles.svg} viewBox="0 0 320 180" preserveAspectRatio="xMidYMid slice">
        <defs>
          <pattern id={patternId} width="20" height="20" patternUnits="userSpaceOnUse">
            <path d="M 20 0 L 0 0 0 20" fill="none" className={styles.gridLine} />
          </pattern>
        </defs>
        <rect width="320" height="180" fill={`url(#${patternId})`} />

        {art === 'storage' && (
          <g>
            <rect x="34" y="42" width="72" height="96" rx="8" className={styles.box} />
            <rect x="124" y="30" width="72" height="120" rx="8" className={styles.boxAccent} />
            <rect x="214" y="54" width="72" height="72" rx="8" className={styles.box} />
            <line x1="106" y1="90" x2="124" y2="90" className={styles.connector} />
            <line x1="196" y1="90" x2="214" y2="90" className={styles.connector} />
            <rect x="46" y="60" width="48" height="8" rx="3" className={styles.bar} />
            <rect x="46" y="76" width="36" height="8" rx="3" className={styles.barMuted} />
            <rect x="136" y="52" width="48" height="10" rx="3" className={styles.barAccent} />
            <rect x="136" y="72" width="48" height="8" rx="3" className={styles.bar} />
            <rect x="136" y="88" width="40" height="8" rx="3" className={styles.barMuted} />
            <rect x="226" y="76" width="48" height="8" rx="3" className={styles.bar} />
            <rect x="226" y="92" width="34" height="8" rx="3" className={styles.barMuted} />
          </g>
        )}

        {art === 'search' && (
          <g>
            <circle cx="96" cy="92" r="46" className={styles.ringMuted} />
            <circle cx="96" cy="92" r="24" className={styles.ringAccent} />
            <circle cx="96" cy="92" r="5" className={styles.nodeAccent} />
            <circle cx="152" cy="54" r="5" className={styles.node} />
            <circle cx="204" cy="74" r="6" className={styles.nodeAccent} />
            <circle cx="182" cy="126" r="5" className={styles.node} />
            <circle cx="250" cy="112" r="5" className={styles.node} />
            <line x1="96" y1="92" x2="152" y2="54" className={styles.connector} />
            <line x1="152" y1="54" x2="204" y2="74" className={styles.connectorAccent} />
            <line x1="96" y1="92" x2="182" y2="126" className={styles.connector} />
            <line x1="204" y1="74" x2="182" y2="126" className={styles.connector} />
            <line x1="204" y1="74" x2="250" y2="112" className={styles.connectorAccent} />
          </g>
        )}

        {art === 'shell' && (
          <g>
            <rect x="30" y="24" width="260" height="132" rx="10" className={styles.box} />
            <rect x="30" y="24" width="260" height="24" rx="10" className={styles.headerBand} />
            <rect x="30" y="48" width="24" height="108" className={styles.railBand} />
            <rect x="54" y="48" width="66" height="108" className={styles.asideBand} />
            <rect x="136" y="64" width="84" height="10" rx="3" className={styles.barAccent} />
            <rect x="136" y="84" width="132" height="26" rx="6" className={styles.boxAccent} />
            <rect x="136" y="120" width="132" height="22" rx="6" className={styles.box} />
          </g>
        )}

        {art === 'failover' && (
          <g>
            <rect x="36" y="54" width="84" height="72" rx="8" className={styles.boxAccent} />
            <rect x="200" y="54" width="84" height="72" rx="8" className={styles.box} />
            <path d="M 120 78 Q 160 54 200 78" fill="none" className={styles.connectorAccent} />
            <path d="M 200 104 Q 160 128 120 104" fill="none" className={styles.connector} />
            <circle cx="56" cy="76" r="4" className={styles.nodeAccent} />
            <rect x="68" y="72" width="38" height="8" rx="3" className={styles.bar} />
            <rect x="52" y="92" width="52" height="8" rx="3" className={styles.barMuted} />
            <circle cx="220" cy="76" r="4" className={styles.node} />
            <rect x="232" y="72" width="38" height="8" rx="3" className={styles.bar} />
            <rect x="216" y="92" width="52" height="8" rx="3" className={styles.barMuted} />
          </g>
        )}

        {art === 'collab' && (
          <g>
            <rect x="44" y="34" width="144" height="112" rx="8" className={styles.box} />
            <rect x="60" y="54" width="90" height="8" rx="3" className={styles.bar} />
            <rect x="60" y="72" width="112" height="8" rx="3" className={styles.barMuted} />
            <rect x="60" y="90" width="76" height="8" rx="3" className={styles.barAccent} />
            <rect x="60" y="108" width="96" height="8" rx="3" className={styles.barMuted} />
            <circle cx="236" cy="64" r="18" className={styles.ringAccent} />
            <circle cx="236" cy="116" r="18" className={styles.ringMuted} />
            <line x1="188" y1="74" x2="218" y2="64" className={styles.connectorAccent} />
            <line x1="188" y1="106" x2="218" y2="116" className={styles.connector} />
          </g>
        )}
      </svg>
    </div>
  );
}
