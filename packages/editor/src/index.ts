export { MarkdownEditor } from './MarkdownEditor.js';
export {
  applyTextRangeEdit,
  computeDocumentStats,
  detectSlashTrigger,
  extractDocumentTitle,
  prefixCurrentLine,
  wrapTextSelection,
} from './markdownText.js';
export type {
  DocumentTextStats,
  ExtractedDocumentTitle,
  SlashTriggerMatch,
  TextEditResult,
} from './markdownText.js';
export { DEFAULT_EDITOR_MESSAGES } from './types.js';
export type {
  EditorMessages,
  EditorPreviewContext,
  EditorSlashItem,
  EditorSurfaceFont,
  EditorTextScale,
  MarkdownEditorHandle,
  MarkdownEditorProps,
} from './types.js';
