import type { ReactNode } from 'react';
import type { LucideIcon } from 'lucide-react';

export type EditorSurfaceFont = 'proportional' | 'monospace';
export type EditorTextScale = 's' | 'm' | 'l' | 'xl';

export interface EditorSlashItem {
  readonly id: string;
  readonly icon: LucideIcon;
  readonly label: string;
  readonly hint: string;
  readonly snippet: string;
  readonly keywords?: readonly string[];
}

export interface EditorPreviewContext {
  readonly value: string;
  readonly title: string | null;
  readonly body: string;
}

export interface EditorMessages {
  readonly editorAriaLabel: string;
  readonly placeholder: string;
  readonly missingTitleHint: string;
  readonly formattingToolbar: string;
  readonly formatBold: string;
  readonly formatItalic: string;
  readonly formatStrike: string;
  readonly formatCode: string;
  readonly formatLink: string;
  readonly formatHeading: string;
  readonly formatBullet: string;
  readonly formatQuote: string;
  readonly slashTitle: string;
  readonly slashEmpty: string;
  readonly slashHeading2: string;
  readonly slashHeading3: string;
  readonly slashBullet: string;
  readonly slashTask: string;
  readonly slashCallout: string;
  readonly slashCode: string;
  readonly slashTable: string;
  readonly slashDivider: string;
  readonly fontMonospace: string;
  readonly fontProportional: string;
  readonly selectionPrefix: string;
  readonly formatWords: (count: number) => string;
  readonly formatChars: (count: number) => string;
  readonly formatMinutes: (minutes: number) => string;
}

export interface MarkdownEditorHandle {
  focus(): void;
  focusEnd(): void;
}

export interface MarkdownEditorProps {
  readonly value: string;
  readonly onChange: (nextValue: string) => void;
  readonly preview?: boolean;
  readonly renderPreview?: (ctx: EditorPreviewContext) => ReactNode;
  readonly workspacePreview?: boolean;
  /** Replaces default Markdown slash commands when provided. */
  readonly slashItems?: readonly EditorSlashItem[];
  /** Appends product-specific slash commands (for example declarative views) after defaults. */
  readonly extraSlashItems?: readonly EditorSlashItem[];
  readonly surfaceFont?: EditorSurfaceFont;
  readonly onSurfaceFontChange?: (font: EditorSurfaceFont) => void;
  readonly textScale?: EditorTextScale;
  readonly showMissingTitleWarning?: boolean;
  readonly autoFocus?: boolean;
  readonly onSave?: () => void;
  readonly onCancel?: () => void;
  readonly messages?: Partial<EditorMessages>;
  readonly testId?: string;
}

export const DEFAULT_EDITOR_MESSAGES: EditorMessages = {
  editorAriaLabel: 'Markdown document editor',
  placeholder: '# Title\n\nStart writing, or type / at the start of a line to insert blocks…',
  missingTitleHint: 'Add a # Heading or opening title line before saving.',
  formattingToolbar: 'Text formatting',
  formatBold: 'Bold',
  formatItalic: 'Italic',
  formatStrike: 'Strikethrough',
  formatCode: 'Inline code',
  formatLink: 'Link',
  formatHeading: 'Heading 2',
  formatBullet: 'Bullet list',
  formatQuote: 'Quote',
  slashTitle: 'Insert block',
  slashEmpty: 'No commands found',
  slashHeading2: 'Heading 2',
  slashHeading3: 'Heading 3',
  slashBullet: 'Bullet list',
  slashTask: 'Task list',
  slashCallout: 'Callout',
  slashCode: 'Code block',
  slashTable: 'Table',
  slashDivider: 'Divider',
  fontMonospace: 'Monospace',
  fontProportional: 'Proportional',
  selectionPrefix: 'Selection',
  formatWords: (count) => `${count} ${count === 1 ? 'word' : 'words'}`,
  formatChars: (count) => `${count} chars`,
  formatMinutes: (minutes) => `${minutes} min read`,
};
