import { createContext, use } from 'react';

export interface SpotlightContextValue {
  readonly open: boolean;
  readonly openSpotlight: () => void;
  readonly closeSpotlight: () => void;
  readonly toggleSpotlight: () => void;
}

export const SpotlightContext = createContext<SpotlightContextValue | null>(null);

export function useSpotlight(): SpotlightContextValue {
  const ctx = use(SpotlightContext);
  if (!ctx) {
    throw new Error('useSpotlight must be used inside SpotlightProvider.');
  }
  return ctx;
}
