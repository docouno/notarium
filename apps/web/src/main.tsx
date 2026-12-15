import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import { NotariumApp } from '@notarium/package-client';
import { createMockDataPort } from '@notarium/package-client/mock';
import '@notarium/package-client/style.css';

const element = document.getElementById('root');
if (!element) {
  throw new Error('Missing application root.');
}

const dataPort = createMockDataPort();

createRoot(element).render(
  <StrictMode>
    <NotariumApp platform="web" routing="browser" dataPort={dataPort} />
  </StrictMode>,
);
