import type { ReactElement } from 'react';
import { Network } from 'lucide-react';
import { UpcomingScreenPage } from '../upcoming/UpcomingScreenPage.js';

/**
 * Integration seam for the dedicated Knowledge Graph library.
 * Keeps the `/s/:space/graph` route and shell contract stable while the
 * standalone graph engine is built and wired in a later slice.
 */
export function GraphScreenSeam(): ReactElement {
  return (
    <UpcomingScreenPage
      icon={Network}
      titleKey="reader.upcoming.graphTitle"
      descriptionKey="reader.upcoming.graphBody"
    />
  );
}
