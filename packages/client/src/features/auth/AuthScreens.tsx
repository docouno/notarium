import { useEffect, useState, type FormEvent, type ReactElement, type ReactNode } from 'react';
import { Link, useLocation, useNavigate } from 'react-router';
import {
  Alert,
  AlertDescription,
  Button,
  Card,
  CardBody,
  Divider,
  FormField,
  Icon,
  Input,
  Text,
  Title,
  TooltipProvider,
} from '@docouno/unica';
import { ArrowLeft, KeyRound, Lock, ShieldAlert, User } from 'lucide-react';
import {
  authAccessLostRoute,
  authInviteRoute,
  authLoginRoute,
  authSetupRoute,
  spaceRoute,
} from '../../app/routePaths.js';
import { useDataPort } from '../../data/ports.js';
import { useI18n } from '../../i18n/index.js';
import { BrandMark } from '../../widgets/BrandMark.js';
import styles from './AuthScreens.module.css';

const USERNAME_RE = /^[a-z0-9](?:[a-z0-9._-]*[a-z0-9])?$/;

function AuthFrame({
  icon,
  warningIcon = false,
  title,
  subtitle,
  testId,
  children,
}: {
  readonly icon?: ReactNode;
  readonly warningIcon?: boolean;
  readonly title: string;
  readonly subtitle?: string | undefined;
  readonly testId: string;
  readonly children: ReactNode;
}): ReactElement {
  const port = useDataPort();
  const { t } = useI18n();
  const location = useLocation();
  const defaultSpace = port.listSpaces()[0]?.slug ?? 'engineering';
  const currentKey = `${location.pathname}${location.hash}`;

  return (
    <TooltipProvider>
      <main className={styles.viewport} data-testid={testId}>
        <Card variant="outline" size="l" className={styles.card}>
          <CardBody className={styles.cardInner}>
            <header className={styles.header}>
              <div
                className={
                  warningIcon ? `${styles.markWrap} ${styles.markDanger}` : styles.markWrap
                }
                aria-hidden="true"
              >
                {icon ?? <BrandMark decorative size="l" />}
              </div>
              <Title as="h1" size="heading-m">
                {title}
              </Title>
              {subtitle && (
                <Text as="p" size="body-s" color="secondary">
                  {subtitle}
                </Text>
              )}
            </header>

            {children}
          </CardBody>
        </Card>

        {port.sourceKind === 'fixture' && (
          <nav
            className={styles.previewNav}
            aria-label={t('auth.previewBarLabel')}
            data-testid="auth-fixture-nav"
          >
            <Link
              to={authLoginRoute()}
              className={styles.previewLink}
              data-active={location.pathname === authLoginRoute() ? 'true' : undefined}
            >
              {t('auth.previewLogin')}
            </Link>
            <Link
              to={authSetupRoute()}
              className={styles.previewLink}
              data-active={location.pathname === authSetupRoute() ? 'true' : undefined}
            >
              {t('auth.previewSetup')}
            </Link>
            <Link
              to={authInviteRoute('invite')}
              className={styles.previewLink}
              data-active={currentKey === authInviteRoute('invite') ? 'true' : undefined}
            >
              {t('auth.previewInvite')}
            </Link>
            <Link
              to={authInviteRoute('reset')}
              className={styles.previewLink}
              data-active={currentKey === authInviteRoute('reset') ? 'true' : undefined}
            >
              {t('auth.previewReset')}
            </Link>
            <Link
              to={authInviteRoute('expired')}
              className={styles.previewLink}
              data-active={
                currentKey === authInviteRoute('expired') ||
                (location.pathname === authInviteRoute() && !location.hash)
                  ? 'true'
                  : undefined
              }
            >
              {t('auth.previewExpired')}
            </Link>
            <Link
              to={authAccessLostRoute()}
              className={styles.previewLink}
              data-active={location.pathname === authAccessLostRoute() ? 'true' : undefined}
            >
              {t('auth.previewAccessLost')}
            </Link>
            <Divider orientation="vertical" />
            <Link to={spaceRoute(defaultSpace)} className={styles.previewLink}>
              {t('auth.backToWorkspace')}
            </Link>
          </nav>
        )}
      </main>
    </TooltipProvider>
  );
}

export function LoginPage(): ReactElement {
  const port = useDataPort();
  const { t } = useI18n();
  const navigate = useNavigate();
  const defaultSpace = port.listSpaces()[0]?.slug ?? 'engineering';

  const [identifier, setIdentifier] = useState('');
  const [password, setPassword] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [errorField, setErrorField] = useState<'identifier' | 'password' | null>(null);

  const canSubmit = Boolean(identifier.trim() && password);

  const handleSubmit = (event: FormEvent): void => {
    event.preventDefault();
    if (!canSubmit) {
      return;
    }
    if (port.sourceKind !== 'fixture') {
      setError(t('auth.errorInvalidCredentials'));
      setErrorField('password');
      return;
    }
    const cleanId = identifier.trim().toLowerCase();
    if (cleanId === 'rate-limit') {
      setError(t('auth.errorRateLimited'));
      setErrorField('identifier');
      return;
    }
    if (password === 'wrong') {
      setError(t('auth.errorInvalidCredentials'));
      setErrorField('password');
      return;
    }
    setError(null);
    setErrorField(null);
    Promise.resolve(navigate(spaceRoute(defaultSpace))).catch(() => undefined);
  };

  return (
    <AuthFrame title={t('auth.loginTitle')} subtitle={t('auth.loginSubtitle')} testId="auth-login">
      <form className={styles.form} onSubmit={handleSubmit} noValidate>
        {error && (
          <Alert status="danger" size="s" data-testid="auth-error">
            <AlertDescription>{error}</AlertDescription>
          </Alert>
        )}

        <FormField
          label={t('auth.identifierLabel')}
          status={errorField === 'identifier' ? 'danger' : 'neutral'}
          required
        >
          <Input
            size="m"
            iconLeft={User}
            value={identifier}
            onChange={(e) => {
              setIdentifier(e.currentTarget.value);
              if (error) {
                setError(null);
                setErrorField(null);
              }
            }}
            placeholder={t('auth.identifierPlaceholder')}
            autoComplete="username"
            autoFocus
            spellCheck={false}
            data-testid="auth-identifier"
          />
        </FormField>

        <FormField
          label={t('auth.passwordLabel')}
          status={errorField === 'password' ? 'danger' : 'neutral'}
          required
        >
          <Input
            size="m"
            type="password"
            iconLeft={Lock}
            value={password}
            onChange={(e) => {
              setPassword(e.currentTarget.value);
              if (error) {
                setError(null);
                setErrorField(null);
              }
            }}
            placeholder={t('auth.passwordPlaceholder')}
            autoComplete="current-password"
            data-testid="auth-password"
          />
        </FormField>

        <Button
          type="submit"
          size="m"
          variant="primary"
          tone="accent"
          width="full"
          disabled={!canSubmit}
          data-testid="auth-submit"
        >
          {t('auth.signInAction')}
        </Button>
      </form>
    </AuthFrame>
  );
}

export function SetupPage(): ReactElement {
  const port = useDataPort();
  const { t } = useI18n();
  const navigate = useNavigate();
  const defaultSpace = port.listSpaces()[0]?.slug ?? 'engineering';

  const [username, setUsername] = useState('');
  const [displayName, setDisplayName] = useState('');
  const [password, setPassword] = useState('');
  const [confirm, setConfirm] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [errorField, setErrorField] = useState<'username' | 'password' | 'confirm' | null>(null);

  const canSubmit = Boolean(username.trim() && password && confirm);

  const handleSubmit = (event: FormEvent): void => {
    event.preventDefault();
    const cleanUser = username.trim().toLowerCase();
    if (cleanUser.length < 2 || cleanUser.length > 32 || !USERNAME_RE.test(cleanUser)) {
      setError(t('auth.errorUsernameInvalid'));
      setErrorField('username');
      return;
    }
    if (password.length < 8) {
      setError(t('auth.errorPasswordTooShort'));
      setErrorField('password');
      return;
    }
    if (password !== confirm) {
      setError(t('auth.errorPasswordMismatch'));
      setErrorField('confirm');
      return;
    }
    if (port.sourceKind !== 'fixture') {
      setError(t('auth.errorInvalidCredentials'));
      setErrorField(null);
      return;
    }
    setError(null);
    setErrorField(null);
    port.updateProfile({
      username: cleanUser,
      ...(displayName.trim() ? { displayName: displayName.trim() } : {}),
    });
    Promise.resolve(navigate(spaceRoute(defaultSpace))).catch(() => undefined);
  };

  return (
    <AuthFrame title={t('auth.setupTitle')} subtitle={t('auth.setupSubtitle')} testId="auth-setup">
      <form className={styles.form} onSubmit={handleSubmit} noValidate>
        {error && (
          <Alert status="danger" size="s" data-testid="auth-error">
            <AlertDescription>{error}</AlertDescription>
          </Alert>
        )}

        <FormField
          label={t('auth.usernameLabel')}
          description={t('auth.usernameHint')}
          status={errorField === 'username' ? 'danger' : 'neutral'}
          required
        >
          <Input
            size="m"
            iconLeft={User}
            value={username}
            onChange={(e) => {
              setUsername(e.currentTarget.value);
              if (error) {
                setError(null);
                setErrorField(null);
              }
            }}
            placeholder={t('auth.usernamePlaceholder')}
            autoComplete="username"
            autoFocus
            spellCheck={false}
            data-testid="auth-setup-username"
          />
        </FormField>

        <FormField label={t('auth.displayNameLabel')} optional={t('auth.optionalTag')}>
          <Input
            size="m"
            value={displayName}
            onChange={(e) => setDisplayName(e.currentTarget.value)}
            placeholder={t('auth.displayNamePlaceholder')}
            autoComplete="name"
            data-testid="auth-setup-display-name"
          />
        </FormField>

        <FormField
          label={t('auth.passwordLabel')}
          status={errorField === 'password' ? 'danger' : 'neutral'}
          required
        >
          <Input
            size="m"
            type="password"
            iconLeft={Lock}
            value={password}
            onChange={(e) => {
              setPassword(e.currentTarget.value);
              if (error) {
                setError(null);
                setErrorField(null);
              }
            }}
            placeholder={t('auth.newPasswordPlaceholder')}
            autoComplete="new-password"
            data-testid="auth-setup-password"
          />
        </FormField>

        <FormField
          label={t('auth.confirmPasswordLabel')}
          status={errorField === 'confirm' ? 'danger' : 'neutral'}
          required
        >
          <Input
            size="m"
            type="password"
            iconLeft={Lock}
            value={confirm}
            onChange={(e) => {
              setConfirm(e.currentTarget.value);
              if (error) {
                setError(null);
                setErrorField(null);
              }
            }}
            placeholder={t('auth.confirmPasswordPlaceholder')}
            autoComplete="new-password"
            data-testid="auth-setup-confirm"
          />
        </FormField>

        <Button
          type="submit"
          size="m"
          variant="primary"
          tone="accent"
          width="full"
          disabled={!canSubmit}
          data-testid="auth-setup-submit"
        >
          {t('auth.createAccountAction')}
        </Button>
      </form>
    </AuthFrame>
  );
}

export function InvitePage(): ReactElement {
  const port = useDataPort();
  const { t } = useI18n();
  const location = useLocation();
  const navigate = useNavigate();
  const defaultSpace = port.listSpaces()[0]?.slug ?? 'engineering';
  const isFixture = port.sourceKind === 'fixture';

  const incomingToken = location.hash.replace(/^#/, '').trim();
  const [trackedHash, setTrackedHash] = useState(location.hash);
  const [capturedToken, setCapturedToken] = useState(incomingToken);
  const [password, setPassword] = useState('');
  const [confirm, setConfirm] = useState('');
  const [error, setError] = useState<string | null>(null);
  const [errorField, setErrorField] = useState<'password' | 'confirm' | null>(null);

  if (trackedHash !== location.hash) {
    setTrackedHash(location.hash);
    if (incomingToken) {
      setCapturedToken(incomingToken);
    } else if (isFixture) {
      setCapturedToken('');
    }
    setPassword('');
    setConfirm('');
    setError(null);
    setErrorField(null);
  }

  // Scrub live one-time invite tokens from the browser address bar/history on mount.
  useEffect(() => {
    if (
      !isFixture &&
      location.hash &&
      typeof window !== 'undefined' &&
      window.history.replaceState
    ) {
      window.history.replaceState(null, '', `${location.pathname}${location.search}`);
    }
  }, [isFixture, location.hash, location.pathname, location.search]);

  const lowerToken = capturedToken.toLowerCase();
  const mode: 'invite' | 'reset' | 'expired' = !capturedToken
    ? 'expired'
    : isFixture && lowerToken === 'expired'
      ? 'expired'
      : isFixture && lowerToken === 'reset'
        ? 'reset'
        : 'invite';

  if (mode === 'expired') {
    return (
      <AuthFrame
        icon={<Icon icon={KeyRound} size="l" usage="slot" />}
        warningIcon
        title={t('auth.inviteDeadTitle')}
        subtitle={t('auth.inviteDeadBody')}
        testId="auth-invite-dead"
      >
        <div className={styles.actionsStack}>
          <Button asChild size="m" variant="secondary" width="full" iconLeft={ArrowLeft}>
            <Link to={authLoginRoute()}>{t('auth.signInAction')}</Link>
          </Button>
        </div>
      </AuthFrame>
    );
  }

  const isReset = mode === 'reset';
  const targetUser = isFixture
    ? isReset
      ? { username: 'alex', displayName: 'Alex Rivera' }
      : { username: 'elena', displayName: 'Elena Kovacs' }
    : { username: '', displayName: '' };

  const canSubmit = Boolean(password && confirm);

  const handleSubmit = (event: FormEvent): void => {
    event.preventDefault();
    if (password.length < 8) {
      setError(t('auth.errorPasswordTooShort'));
      setErrorField('password');
      return;
    }
    if (password !== confirm) {
      setError(t('auth.errorPasswordMismatch'));
      setErrorField('confirm');
      return;
    }
    if (!isFixture) {
      setError(t('auth.inviteDeadBody'));
      setErrorField(null);
      return;
    }
    setError(null);
    setErrorField(null);
    Promise.resolve(navigate(spaceRoute(defaultSpace))).catch(() => undefined);
  };

  return (
    <AuthFrame
      icon={<Icon icon={KeyRound} size="l" usage="slot" />}
      title={
        isReset ? t('auth.resetTitle') : t('auth.inviteTitle', { name: targetUser.displayName })
      }
      subtitle={
        isReset
          ? t('auth.resetSubtitle', { username: targetUser.username })
          : t('auth.inviteSubtitle', { username: targetUser.username })
      }
      testId="auth-invite"
    >
      <form className={styles.form} onSubmit={handleSubmit} noValidate>
        {error && (
          <Alert status="danger" size="s" data-testid="auth-error">
            <AlertDescription>{error}</AlertDescription>
          </Alert>
        )}

        <FormField
          label={t('auth.passwordLabel')}
          status={errorField === 'password' ? 'danger' : 'neutral'}
          required
        >
          <Input
            size="m"
            type="password"
            iconLeft={Lock}
            value={password}
            onChange={(e) => {
              setPassword(e.currentTarget.value);
              if (error) {
                setError(null);
                setErrorField(null);
              }
            }}
            placeholder={t('auth.newPasswordPlaceholder')}
            autoComplete="new-password"
            autoFocus
            data-testid="auth-invite-password"
          />
        </FormField>

        <FormField
          label={t('auth.confirmPasswordLabel')}
          status={errorField === 'confirm' ? 'danger' : 'neutral'}
          required
        >
          <Input
            size="m"
            type="password"
            iconLeft={Lock}
            value={confirm}
            onChange={(e) => {
              setConfirm(e.currentTarget.value);
              if (error) {
                setError(null);
                setErrorField(null);
              }
            }}
            placeholder={t('auth.confirmPasswordPlaceholder')}
            autoComplete="new-password"
            data-testid="auth-invite-confirm"
          />
        </FormField>

        <Button
          type="submit"
          size="m"
          variant="primary"
          tone="accent"
          width="full"
          disabled={!canSubmit}
          data-testid="auth-invite-submit"
        >
          {isReset ? t('auth.resetAction') : t('auth.inviteAction')}
        </Button>
      </form>
    </AuthFrame>
  );
}

export function SpaceLostScreen(): ReactElement {
  const port = useDataPort();
  const { t } = useI18n();
  const fallbackSpace = port.listSpaces()[0];

  return (
    <AuthFrame
      icon={<Icon icon={ShieldAlert} size="l" usage="slot" />}
      warningIcon
      title={fallbackSpace ? t('auth.accessLostTitle') : t('auth.accessLostNoSpacesTitle')}
      subtitle={fallbackSpace ? t('auth.accessLostBody') : t('auth.accessLostNoSpacesBody')}
      testId="auth-access-lost"
    >
      <div className={styles.actionsStack}>
        {fallbackSpace && (
          <Button asChild size="m" variant="primary" tone="accent" width="full">
            <Link to={spaceRoute(fallbackSpace.slug)}>
              {t('auth.accessLostSwitch', { space: fallbackSpace.name })}
            </Link>
          </Button>
        )}
        <Button asChild size="m" variant="secondary" width="full">
          <Link to={authLoginRoute()}>{t('auth.signOutAction')}</Link>
        </Button>
      </div>
    </AuthFrame>
  );
}
