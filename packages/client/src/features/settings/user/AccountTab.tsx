import { useMemo, useState, type FormEvent, type ReactElement } from 'react';
import { Link } from 'react-router';
import {
  Alert,
  AlertDescription,
  AlertTitle,
  Avatar,
  Badge,
  Button,
  Code,
  FormField,
  IconButton,
  Input,
  Modal,
  ModalBody,
  ModalClose,
  ModalContent,
  ModalDescription,
  ModalFooter,
  ModalHeader,
  ModalTitle,
  Select,
  Table,
  TableBody,
  TableCell,
  TableContainer,
  TableHead,
  TableHeader,
  TableRow,
  Text,
  Tooltip,
  useToast,
} from '@docouno/unica';
import { Copy, KeyRound, LogOut, Plus, Trash2 } from 'lucide-react';
import { authLoginRoute } from '../../../app/routePaths.js';
import { useDataPort } from '../../../data/ports.js';
import type { PersonalAccessToken, TokenScope } from '../../../data/types.js';
import { formatIsoDay, formatTimeAgo, useI18n } from '../../../i18n/index.js';
import { useWorkspace } from '../../../shell/WorkspaceContext.js';
import { SettingsPageColumn, SettingsRowSlot, SettingsSection } from '../SettingsPrimitives.js';
import styles from '../SettingsTabs.module.css';

export function AccountTab(): ReactElement {
  const port = useDataPort();
  const { dataVersion } = useWorkspace();
  const toast = useToast();
  const { bcp47, t } = useI18n();

  const snapshot = useMemo(() => {
    void dataVersion;
    return port.getUserSettings();
  }, [dataVersion, port]);

  const scopeOptions = useMemo(
    () =>
      [
        { value: 'read', label: t('settings.account.scopeRead') },
        { value: 'write', label: t('settings.account.scopeWrite') },
        { value: 'admin', label: t('settings.account.scopeAdmin') },
      ] as const,
    [t],
  );

  const expiryOptions = useMemo(
    () =>
      [
        { value: '30', label: t('settings.account.expiry30') },
        { value: '90', label: t('settings.account.expiry90') },
        { value: '180', label: t('settings.account.expiry180') },
        { value: 'never', label: t('settings.account.expiryNever') },
      ] as const,
    [t],
  );

  const [currentPassword, setCurrentPassword] = useState('');
  const [newPassword, setNewPassword] = useState('');
  const [confirmPassword, setConfirmPassword] = useState('');

  const [tokenModalOpen, setTokenModalOpen] = useState(false);
  const [tokenName, setTokenName] = useState('');
  const [tokenScope, setTokenScope] = useState<TokenScope>('write');
  const [tokenExpiry, setTokenExpiry] = useState('90');
  const [mintedSecret, setMintedSecret] = useState<string | null>(null);
  const [revokeTarget, setRevokeTarget] = useState<PersonalAccessToken | null>(null);

  const passwordMismatch = confirmPassword.length > 0 && newPassword !== confirmPassword;
  const canUpdatePassword =
    currentPassword.length > 0 && newPassword.length >= 8 && newPassword === confirmPassword;

  function handleUpdatePassword(event?: FormEvent<HTMLFormElement>): void {
    event?.preventDefault();
    if (!canUpdatePassword) {
      return;
    }
    setCurrentPassword('');
    setNewPassword('');
    setConfirmPassword('');
    toast.show({
      title: t('settings.account.passwordToastTitle'),
      description: t('settings.account.passwordToastBody'),
      status: 'success',
    });
  }

  function handleCreateToken(): void {
    if (!tokenName.trim()) {
      return;
    }
    const expiresInDays = tokenExpiry === 'never' ? null : Number(tokenExpiry);
    const created = port.createToken({
      name: tokenName.trim(),
      scope: tokenScope,
      expiresInDays,
    });
    setMintedSecret(created.secret);
    setTokenName('');
    setTokenModalOpen(false);
    toast.show({
      title: t('settings.account.createdToastTitle'),
      description: t('settings.account.createdToastBody', { name: created.token.name }),
      status: 'success',
    });
  }

  return (
    <SettingsPageColumn
      title={t('settings.account.title')}
      description={t('settings.account.description')}
      testId="settings-account"
    >
      <SettingsSection title={t('settings.account.identitySection')}>
        <SettingsRowSlot>
          <div className={styles.identityRow}>
            <Avatar alt="" name={snapshot.profile.displayName} size="l" />
            <div className={styles.identityCopy}>
              <Text as="span" size="body-m" weight="semibold" color="primary">
                {snapshot.profile.displayName}
              </Text>
              <Text as="span" size="body-xs" color="muted">
                @{snapshot.profile.username} — {snapshot.profile.email}
              </Text>
            </div>
            {snapshot.profile.admin && (
              <Badge size="s" status="neutral">
                {t('common.status.admin')}
              </Badge>
            )}
            <Button
              asChild
              size="s"
              variant="secondary"
              iconLeft={LogOut}
              data-testid="account-sign-out"
            >
              <Link to={authLoginRoute()}>{t('auth.signOutAction')}</Link>
            </Button>
          </div>
        </SettingsRowSlot>
      </SettingsSection>

      <SettingsSection
        title={t('settings.account.passwordSection')}
        description={t('settings.account.passwordDescription')}
      >
        <SettingsRowSlot>
          <form className={styles.formStack} onSubmit={handleUpdatePassword}>
            <FormField label={t('settings.account.currentPassword')}>
              <Input
                size="m"
                type="password"
                value={currentPassword}
                onChange={(e) => setCurrentPassword(e.currentTarget.value)}
                autoComplete="current-password"
              />
            </FormField>
            <div className={styles.fieldGrid}>
              <FormField
                label={t('settings.account.newPassword')}
                description={t('settings.account.newPasswordDescription')}
              >
                <Input
                  size="m"
                  type="password"
                  value={newPassword}
                  onChange={(e) => setNewPassword(e.currentTarget.value)}
                  autoComplete="new-password"
                />
              </FormField>
              <FormField
                label={t('settings.account.confirmPassword')}
                status={passwordMismatch ? 'danger' : 'neutral'}
                message={passwordMismatch ? t('settings.account.passwordMismatch') : undefined}
              >
                <Input
                  size="m"
                  type="password"
                  value={confirmPassword}
                  onChange={(e) => setConfirmPassword(e.currentTarget.value)}
                  autoComplete="new-password"
                />
              </FormField>
            </div>
            <div className={styles.actionRow}>
              <Button
                type="submit"
                size="s"
                variant="secondary"
                tone="neutral"
                disabled={!canUpdatePassword}
              >
                {t('settings.account.updatePassword')}
              </Button>
            </div>
          </form>
        </SettingsRowSlot>
      </SettingsSection>

      <SettingsSection
        title={t('settings.account.tokensSection')}
        description={t('settings.account.tokensDescription')}
        variant="plain"
        actions={
          <Button
            size="s"
            variant="secondary"
            tone="neutral"
            iconLeft={Plus}
            onClick={() => setTokenModalOpen(true)}
            data-testid="create-token-button"
          >
            {t('settings.account.newToken')}
          </Button>
        }
      >
        {mintedSecret && (
          <Alert status="info">
            <AlertTitle>{t('settings.account.mintedTitle')}</AlertTitle>
            <AlertDescription>
              <div className={styles.secretBox}>
                <Text as="span" size="body-xs">
                  <Code>{mintedSecret}</Code>
                </Text>
                <Button
                  size="s"
                  variant="ghost"
                  tone="neutral"
                  iconLeft={Copy}
                  onClick={() => {
                    Promise.resolve(navigator.clipboard?.writeText(mintedSecret)).catch(
                      () => undefined,
                    );
                    toast.show({
                      title: t('settings.account.copiedToastTitle'),
                      description: t('settings.account.copiedToastBody'),
                      status: 'info',
                    });
                  }}
                >
                  {t('common.actions.copy')}
                </Button>
              </div>
            </AlertDescription>
          </Alert>
        )}

        <TableContainer aria-label={t('settings.account.tokensTableAria')}>
          <Table size="m" aria-label={t('settings.account.tokensTableAria')}>
            <TableHeader>
              <TableRow>
                <TableHead scope="col">{t('settings.account.colToken')}</TableHead>
                <TableHead scope="col">{t('settings.account.colScope')}</TableHead>
                <TableHead scope="col">{t('settings.account.colLastUsed')}</TableHead>
                <TableHead scope="col">{t('settings.account.colExpires')}</TableHead>
                <TableHead scope="col" align="end">
                  {t('settings.account.colAction')}
                </TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {snapshot.tokens.map((token) => (
                <TableRow key={token.id} data-testid="pat-row">
                  <TableCell>
                    <div className={styles.cellMain}>
                      <Text as="span" size="body-s" weight="medium" color="primary">
                        {token.name}
                      </Text>
                      <Text as="span" size="caption-l" color="muted">
                        <Code>{token.prefix}…</Code>
                      </Text>
                    </div>
                  </TableCell>
                  <TableCell>
                    <Badge size="s" status="neutral">
                      {token.scope}
                    </Badge>
                  </TableCell>
                  <TableCell>
                    <Text as="span" size="caption-l" color="muted" tabularNums>
                      {token.lastUsedAt
                        ? formatTimeAgo(token.lastUsedAt, bcp47, t, port.nowMs())
                        : t('common.status.never')}
                    </Text>
                  </TableCell>
                  <TableCell>
                    <Text as="span" size="caption-l" color="muted" tabularNums>
                      {token.expiresAt
                        ? formatIsoDay(token.expiresAt.slice(0, 10), bcp47)
                        : t('common.status.noExpiry')}
                    </Text>
                  </TableCell>
                  <TableCell align="end">
                    <Tooltip label={t('settings.account.revoke')}>
                      <IconButton
                        size="s"
                        variant="ghost"
                        tone="danger"
                        icon={Trash2}
                        aria-label={`${t('settings.account.revoke')}: ${token.name}`}
                        onClick={() => setRevokeTarget(token)}
                        data-testid={`pat-revoke-${token.id}`}
                      />
                    </Tooltip>
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        </TableContainer>
      </SettingsSection>

      <Modal open={tokenModalOpen} onOpenChange={setTokenModalOpen}>
        <ModalContent width="s" dismissOnBackdrop>
          <ModalHeader>
            <ModalTitle>{t('settings.account.modalTitle')}</ModalTitle>
            <ModalDescription>{t('settings.account.modalDescription')}</ModalDescription>
          </ModalHeader>
          <ModalBody>
            <div className={styles.formStack}>
              <FormField label={t('settings.account.tokenName')} required>
                <Input
                  size="m"
                  value={tokenName}
                  onChange={(e) => setTokenName(e.currentTarget.value)}
                  placeholder={t('settings.account.tokenNamePlaceholder')}
                  iconLeft={KeyRound}
                  data-testid="new-token-name"
                />
              </FormField>
              <div className={styles.fieldGrid}>
                <FormField label={t('settings.account.scopeLabel')}>
                  <Select
                    size="m"
                    width="full"
                    aria-label={t('settings.account.scopeAria')}
                    value={tokenScope}
                    onValueChange={(v) => {
                      if (v === 'read' || v === 'write' || v === 'admin') {
                        setTokenScope(v);
                      }
                    }}
                    options={scopeOptions}
                  />
                </FormField>
                <FormField label={t('settings.account.expirationLabel')}>
                  <Select
                    size="m"
                    width="full"
                    aria-label={t('settings.account.expirationAria')}
                    value={tokenExpiry}
                    onValueChange={(v) => {
                      if (v) {
                        setTokenExpiry(v);
                      }
                    }}
                    options={expiryOptions}
                  />
                </FormField>
              </div>
            </div>
          </ModalBody>
          <ModalFooter>
            <ModalClose asChild>
              <Button size="s" variant="secondary" tone="neutral">
                {t('common.actions.cancel')}
              </Button>
            </ModalClose>
            <Button
              size="s"
              variant="primary"
              tone="accent"
              disabled={tokenName.trim().length === 0}
              onClick={handleCreateToken}
              data-testid="confirm-create-token"
            >
              {t('settings.account.createButton')}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>

      <Modal
        open={Boolean(revokeTarget)}
        onOpenChange={(open) => {
          if (!open) {
            setRevokeTarget(null);
          }
        }}
      >
        <ModalContent role="alertdialog" width="s">
          <ModalHeader>
            <ModalTitle>{t('settings.account.revoke')}</ModalTitle>
            <ModalDescription>
              {revokeTarget ? `${revokeTarget.name} (${revokeTarget.prefix}…)` : ''}
            </ModalDescription>
          </ModalHeader>
          <ModalFooter>
            <ModalClose asChild>
              <Button size="s" variant="ghost">
                {t('common.actions.cancel')}
              </Button>
            </ModalClose>
            <Button
              size="s"
              variant="primary"
              tone="danger"
              onClick={() => {
                if (revokeTarget) {
                  port.revokeToken(revokeTarget.id);
                  toast.show({
                    title: t('settings.account.revokedToastTitle'),
                    description: revokeTarget.name,
                    status: 'info',
                  });
                  setRevokeTarget(null);
                }
              }}
              data-testid="confirm-revoke-token"
            >
              {t('settings.account.revoke')}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>
    </SettingsPageColumn>
  );
}
