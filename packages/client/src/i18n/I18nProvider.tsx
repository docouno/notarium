import {
  useCallback,
  useEffect,
  useMemo,
  useState,
  type ReactElement,
  type ReactNode,
} from 'react';
import { getLoadedCatalog, loadLocaleCatalog, type FlatCatalog } from './catalog.js';
import { createTranslator } from './engine.js';
import { I18nContext, type I18nContextValue } from './I18nContext.js';
import {
  DEFAULT_LOCALE,
  getLocaleMeta,
  LOCALE_STORAGE_KEY,
  resolveInitialLocale,
  type AppLocale,
} from './locales.js';

export function NotariumI18nProvider({
  defaultLocale = DEFAULT_LOCALE,
  children,
}: {
  readonly defaultLocale?: AppLocale;
  readonly children: ReactNode;
}): ReactElement {
  const [locale, setLocaleState] = useState<AppLocale>(() => resolveInitialLocale(defaultLocale));
  const [loadedCatalog, setLoadedCatalog] = useState<{
    readonly locale: AppLocale;
    readonly catalog: FlatCatalog | undefined;
  }>(() => ({
    locale,
    catalog: getLoadedCatalog(locale),
  }));

  useEffect(() => {
    if (getLoadedCatalog(locale)) {
      return;
    }
    let cancelled = false;
    loadLocaleCatalog(locale).then(
      (catalog) => {
        if (!cancelled) {
          setLoadedCatalog({ locale, catalog });
        }
      },
      () => undefined,
    );
    return () => {
      cancelled = true;
    };
  }, [locale]);

  const setLocale = useCallback((next: AppLocale) => {
    setLocaleState(next);
    try {
      window.localStorage.setItem(LOCALE_STORAGE_KEY, next);
    } catch {
      // Best-effort persistence.
    }
  }, []);

  const meta = getLocaleMeta(locale);

  useEffect(() => {
    const root = document.documentElement;
    root.lang = meta.code;
    root.dir = meta.dir;
  }, [meta.code, meta.dir]);

  const activeCatalog =
    loadedCatalog.locale === locale ? loadedCatalog.catalog : getLoadedCatalog(locale);
  const t = useMemo(() => createTranslator(locale, activeCatalog), [activeCatalog, locale]);

  const value = useMemo<I18nContextValue>(
    () => ({ locale, bcp47: meta.bcp47, setLocale, t }),
    [locale, meta.bcp47, setLocale, t],
  );

  return <I18nContext value={value}>{children}</I18nContext>;
}
