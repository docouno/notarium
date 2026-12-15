import type { ReactElement, ReactNode } from 'react';
import { DataPortContext, type WorkspaceDataPort } from './ports.js';

export function DataPortProvider({
  port,
  children,
}: {
  readonly port: WorkspaceDataPort;
  readonly children: ReactNode;
}): ReactElement {
  return <DataPortContext value={port}>{children}</DataPortContext>;
}
