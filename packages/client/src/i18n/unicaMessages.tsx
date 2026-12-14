import { Fragment, useMemo, type ReactNode } from 'react';
import type { UnicaMessages } from '@docouno/unica';
import { formatFileSize } from './format.js';
import { useI18n } from './I18nContext.js';

/**
 * Builds the centralized `UnicaMessages` dictionary passed once into
 * `<UnicaProvider locale={bcp47} messages={unicaMessages}>`.
 */
export function useUnicaMessages(): UnicaMessages {
  const { bcp47, t } = useI18n();

  return useMemo<UnicaMessages>(
    () => ({
      appShell: {
        skipToContent: t('unica.appShell.skipToContent'),
        canvas: t('unica.appShell.canvas'),
        navigation: t('unica.appShell.navigation'),
        inspector: t('unica.appShell.inspector'),
        workspaceSections: t('unica.appShell.workspaceSections'),
        showNavigation: t('unica.appShell.showNavigation'),
        hideNavigation: t('unica.appShell.hideNavigation'),
        showInspector: t('unica.appShell.showInspector'),
        hideInspector: t('unica.appShell.hideInspector'),
        closeNavigation: t('unica.appShell.closeNavigation'),
        closeInspector: t('unica.appShell.closeInspector'),
        resizeNavigation: t('unica.appShell.resizeNavigation'),
        resizeInspector: t('unica.appShell.resizeInspector'),
      },
      breadcrumb: {
        ancestors: t('unica.breadcrumb.ancestors'),
        closeAncestors: t('unica.breadcrumb.closeAncestors'),
      },
      stickyActionBar: {
        label: t('unica.stickyActionBar.label'),
      },
      tagGroup: {
        empty: t('unica.tagGroup.empty'),
        more: (count) => t('unica.tagGroup.more', { count }),
        less: t('unica.tagGroup.less'),
        moreLabel: (count) => t('unica.tagGroup.moreLabel', { count }),
        lessLabel: t('unica.tagGroup.lessLabel'),
        removed: (labels) => t('unica.tagGroup.removed', { labels: labels.join(', ') }),
      },
      copyButton: {
        label: t('unica.copyButton.label'),
        pending: t('unica.copyButton.pending'),
        success: t('unica.copyButton.success'),
        error: t('unica.copyButton.error'),
      },
      codeBlock: { copy: t('unica.codeBlock.copy'), listing: t('unica.codeBlock.listing') },
      commandPalette: {
        dialogLabel: t('unica.commandPalette.dialogLabel'),
        clearSearch: t('unica.commandPalette.clearSearch'),
        resultsLabel: t('unica.commandPalette.resultsLabel'),
      },
      treeView: {
        emptyTree: t('unica.treeView.emptyTree'),
        emptyBranch: t('unica.treeView.emptyBranch'),
      },
      fileIntake: {
        chooseFile: t('unica.dropzone.chooseFile'),
        addFiles: t('unica.dropzone.addFiles'),
        browse: t('unica.dropzone.browse'),
        dropFile: t('unica.dropzone.dropFile'),
        dropFiles: t('unica.dropzone.dropFiles'),
        releaseToAdd: t('unica.dropzone.releaseToAdd'),
        checking: t('unica.dropzone.checking'),
        readOnly: t('unica.dropzone.readOnly'),
        disabled: t('unica.dropzone.disabled'),
        required: t('unica.dropzone.required'),
        formatSize: (bytes) => formatFileSize(bytes, bcp47, t),
        invitation: (multiple: boolean, browse: ReactNode): ReactNode => {
          const template = multiple
            ? t('unica.dropzone.invitationMultiple')
            : t('unica.dropzone.invitationSingle');
          const [before, after] = template.split('{{browse}}');
          return (
            <Fragment>
              {before}
              {browse}
              {after}
            </Fragment>
          );
        },
        selection: (files, showSize) => {
          if (files.length === 0) {
            return t('unica.dropzone.noFileSelected');
          }
          const base = t('unica.dropzone.selected', { count: files.length });
          if (!showSize) {
            return base;
          }
          const total = files.reduce((sum, file) => sum + file.size, 0);
          return `${base}, ${formatFileSize(total, bcp47, t)}`;
        },
        limits: (accept, maxSize, maxFiles) => {
          const parts: string[] = [];
          if (accept) {
            parts.push(t('unica.dropzone.accepted', { accept: accept.split(',').join(', ') }));
          }
          if (maxSize !== undefined) {
            parts.push(t('unica.dropzone.upToSize', { size: formatFileSize(maxSize, bcp47, t) }));
          }
          if (maxFiles !== undefined) {
            parts.push(t('unica.dropzone.maxFiles', { count: maxFiles }));
          }
          return parts.join(' · ');
        },
        remove: (name) => t('unica.dropzone.removeFile', { name }),
      },
      fileList: {
        formatSize: (bytes) => formatFileSize(bytes, bcp47, t),
        removing: t('unica.fileList.removing'),
        remove: (name) => t('unica.fileList.remove', { name }),
        retry: (name) => t('unica.fileList.retry', { name }),
        retryAction: t('unica.fileList.retryAction'),
        removed: (names) => t('unica.fileList.removed', { names: names.join(', ') }),
      },
      toast: {
        regionLabel: t('unica.toast.regionLabel'),
        listLabel: t('unica.toast.listLabel'),
        actionsLabel: t('unica.toast.actionsLabel'),
        dismissAll: t('unica.toast.dismissAll'),
        dismiss: (title) => t('unica.toast.dismiss', { title }),
        dismissAllLabel: (count) => t('unica.toast.dismissAllLabel', { count }),
        expand: (count) => t('unica.toast.expand', { count }),
        collapse: () => t('unica.toast.collapse'),
      },
    }),
    [bcp47, t],
  );
}
