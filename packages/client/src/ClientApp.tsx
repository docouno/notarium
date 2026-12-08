import type { ReactElement } from 'react';
import type { Greeting } from '@notarium/package-api-contract';
import type { ThemePreset } from '@docouno/unica';
import { NotariumApp, type ClientRoutingMode } from './app/NotariumApp.js';
import type { WorkspaceDataPort } from './data/ports.js';

export interface ClientApi {
  greet(name: string): Promise<Greeting>;
}

export interface ClientAppProps {
  readonly api?: ClientApi;
  readonly platform: string;
  readonly routing?: ClientRoutingMode;
  readonly initialEntries?: readonly string[];
  readonly defaultTheme?: ThemePreset;
  readonly dataPort: WorkspaceDataPort;
}

/**
 * Shared client entry consumed by both `apps/web` and `apps/desktop`.
 */
export function ClientApp({
  platform,
  routing,
  initialEntries,
  defaultTheme,
  dataPort,
}: ClientAppProps): ReactElement {
  const resolvedRouting: ClientRoutingMode =
    routing ?? (platform === 'desktop' ? 'hash' : 'browser');

  return (
    <NotariumApp
      platform={platform}
      routing={resolvedRouting}
      dataPort={dataPort}
      {...(initialEntries ? { initialEntries } : {})}
      {...(defaultTheme ? { defaultTheme } : {})}
    />
  );
}
