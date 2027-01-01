import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import { NotariumApp } from '@notarium/package-client';
import { createMockDataPort } from '@notarium/package-client/mock';
import '@notarium/package-client/style.css';

const element = document.getElementById('root');
if (!element) {
  throw new Error('Missing application root.');
}

const root = createRoot(element);
const dataPort = createMockDataPort();

window.desktop.getCapabilities().then(
  () =>
    root.render(
      <StrictMode>
        <NotariumApp platform="desktop" routing="hash" dataPort={dataPort} />
      </StrictMode>,
    ),
  (error: unknown) =>
    root.render(
      <p role="alert">
        {error instanceof Error ? error.message : 'Desktop initialization failed.'}
      </p>,
    ),
);
