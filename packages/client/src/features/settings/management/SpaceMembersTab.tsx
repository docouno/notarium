import { useMemo, useState, type ReactElement } from 'react';
import { Navigate } from 'react-router';
import {
  Avatar,
  Badge,
  Button,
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
  PageHeader,
  SectionNavTrigger,
  Select,
  SettingsSection,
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
import { Trash2, UserPlus } from 'lucide-react';
import { workspaceManagementRoute } from '../../../app/routePaths.js';
import { useDataPort } from '../../../data/ports.js';
import type { SpaceMember } from '../../../data/types.js';
import { useI18n } from '../../../i18n/index.js';
import { useWorkspace } from '../../../shell/WorkspaceContext.js';
import styles from '../SettingsTabs.module.css';

export function SpaceMembersTab(): ReactElement {
  const { space, activeSpace, dataVersion } = useWorkspace();
  const port = useDataPort();
  const toast = useToast();
  const { t } = useI18n();

  const snapshot = useMemo(() => {
    void dataVersion;
    return port.getSpaceSettings(space);
  }, [dataVersion, port, space]);

  const roleOptions = useMemo(
    () =>
      [
        { value: 'owner', label: t('common.roles.owner') },
        { value: 'editor', label: t('common.roles.editor') },
        { value: 'reader', label: t('common.roles.reader') },
      ] as const,
    [t],
  );

  const [inviteOpen, setInviteOpen] = useState(false);
  const [inviteName, setInviteName] = useState('');
  const [inviteEmail, setInviteEmail] = useState('');
  const [inviteRole, setInviteRole] = useState<SpaceMember['role']>('editor');

  if (activeSpace.personal) {
    return <Navigate to={workspaceManagementRoute(space, 'projects')} replace />;
  }

  const members = snapshot?.members ?? [];

  function roleLabel(role: SpaceMember['role']): string {
    return role === 'owner'
      ? t('common.roles.owner')
      : role === 'editor'
        ? t('common.roles.editor')
        : t('common.roles.reader');
  }

  function handleInvite(): void {
    if (!inviteEmail.trim()) {
      return;
    }
    port.inviteMember(space, {
      name: inviteName.trim(),
      email: inviteEmail.trim(),
      role: inviteRole,
    });
    toast.show({
      title: t('management.members.addedToast'),
      description: t('management.members.addedBody', {
        name: inviteName.trim() || inviteEmail.trim(),
        role: roleLabel(inviteRole),
      }),
      status: 'success',
    });
    setInviteName('');
    setInviteEmail('');
    setInviteRole('editor');
    setInviteOpen(false);
  }

  return (
    <div className={styles.column} data-testid="management-members">
      <PageHeader
        title={
          <SectionNavTrigger
            label={t('shell.breadcrumbs.management')}
            closeLabel={t('common.actions.close')}
          >
            {t('management.members.title')}
          </SectionNavTrigger>
        }
        description={t('management.members.description', { space: activeSpace.name })}
        actions={
          <Button
            size="s"
            variant="secondary"
            tone="neutral"
            iconLeft={UserPlus}
            onClick={() => setInviteOpen(true)}
            data-testid="invite-member-button"
          >
            {t('management.members.inviteButton')}
          </Button>
        }
      />

      <div className={styles.sections}>
        <SettingsSection title={t('management.members.activeCount', { count: members.length })}>
          <TableContainer aria-label={t('management.members.tableAria')}>
            <Table size="m" aria-label={t('management.members.tableAria')}>
              <TableHeader>
                <TableRow>
                  <TableHead scope="col">{t('management.members.colMember')}</TableHead>
                  <TableHead scope="col">{t('management.members.colRole')}</TableHead>
                  <TableHead scope="col" align="end">
                    {t('management.members.colAction')}
                  </TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {members.map((member) => (
                  <TableRow key={member.id} data-testid="member-row">
                    <TableCell>
                      <div className={styles.memberCell}>
                        <Avatar alt="" name={member.name} size="s" />
                        <div className={styles.cellMain}>
                          <Text as="span" size="body-s" weight="medium" color="primary">
                            {member.name}
                          </Text>
                          <Text as="span" size="caption-l" color="muted">
                            @{member.username} — {member.email}
                          </Text>
                        </div>
                      </div>
                    </TableCell>
                    <TableCell>
                      {member.isSelf ? (
                        <Badge size="s" status="neutral">
                          {t('common.roles.ownerYou')}
                        </Badge>
                      ) : (
                        <Select
                          size="s"
                          width="auto"
                          aria-label={t('management.members.roleAria', { name: member.name })}
                          value={member.role}
                          onValueChange={(value) => {
                            if (value === 'owner' || value === 'editor' || value === 'reader') {
                              port.updateMemberRole(space, member.id, value);
                              toast.show({
                                title: t('management.members.roleUpdatedToast'),
                                description: t('management.members.roleUpdatedBody', {
                                  name: member.name,
                                  role: roleLabel(value),
                                }),
                                status: 'info',
                              });
                            }
                          }}
                          options={roleOptions}
                        />
                      )}
                    </TableCell>
                    <TableCell align="end">
                      {!member.isSelf && (
                        <Tooltip label={t('common.actions.remove')}>
                          <IconButton
                            size="s"
                            variant="ghost"
                            tone="danger"
                            icon={Trash2}
                            aria-label={`${t('common.actions.remove')}: ${member.name}`}
                            onClick={() => {
                              port.removeMember(space, member.id);
                              toast.show({
                                title: t('management.members.removedToast'),
                                description: member.name,
                                status: 'info',
                              });
                            }}
                          />
                        </Tooltip>
                      )}
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          </TableContainer>
        </SettingsSection>
      </div>

      <Modal open={inviteOpen} onOpenChange={setInviteOpen}>
        <ModalContent width="s" dismissOnBackdrop>
          <ModalHeader>
            <ModalTitle>
              {t('management.members.modalTitle', { space: activeSpace.name })}
            </ModalTitle>
            <ModalDescription>{t('management.members.modalDescription')}</ModalDescription>
          </ModalHeader>
          <ModalBody>
            <div className={styles.formStack}>
              <FormField
                label={t('management.members.fullName')}
                optional={t('common.fields.optional')}
              >
                <Input
                  size="m"
                  value={inviteName}
                  onChange={(e) => setInviteName(e.currentTarget.value)}
                  placeholder={t('management.members.fullNamePlaceholder')}
                />
              </FormField>
              <FormField label={t('management.members.email')} required>
                <Input
                  size="m"
                  type="email"
                  value={inviteEmail}
                  onChange={(e) => setInviteEmail(e.currentTarget.value)}
                  placeholder={t('management.members.emailPlaceholder')}
                />
              </FormField>
              <FormField label={t('management.members.roleLabel')}>
                <Select
                  size="m"
                  width="full"
                  aria-label={t('management.members.invitedRoleAria')}
                  value={inviteRole}
                  onValueChange={(v) => {
                    if (v === 'owner' || v === 'editor' || v === 'reader') {
                      setInviteRole(v);
                    }
                  }}
                  options={roleOptions}
                />
              </FormField>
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
              disabled={inviteEmail.trim().length === 0}
              onClick={handleInvite}
            >
              {t('management.members.sendInvite')}
            </Button>
          </ModalFooter>
        </ModalContent>
      </Modal>
    </div>
  );
}
