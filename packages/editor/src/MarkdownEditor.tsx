import { textareaCaret } from './textareaCaret.js';
import {
  forwardRef,
  useEffect,
  useLayoutEffect,
  useImperativeHandle,
  useMemo,
  useRef,
  useState,
  type FocusEvent,
  type KeyboardEvent,
  type ReactElement,
} from 'react';
import {
  FloatingToolbar,
  SuggestionMenu,
  useSuggestionNavigation,
  Alert,
  AlertDescription,
  Button,
  Text,
} from '@docouno/unica';
import {
  Bold,
  Code,
  Heading,
  Italic,
  Link2,
  List,
  ListChecks,
  MessageSquareQuote,
  Minus,
  Quote,
  Strikethrough,
  Table2,
  TerminalSquare,
} from 'lucide-react';
import {
  applyTextRangeEdit,
  computeDocumentStats,
  detectSlashTrigger,
  extractDocumentTitle,
  inlineActions,
  prefixCurrentLine,
  wrapTextSelection,
} from './markdownText.js';
import {
  DEFAULT_EDITOR_MESSAGES,
  type EditorMessages,
  type EditorSlashItem,
  type MarkdownEditorHandle,
  type MarkdownEditorProps,
} from './types.js';
import styles from './MarkdownEditor.module.css';

function buildDefaultSlashItems(messages: EditorMessages): readonly EditorSlashItem[] {
  return [
    {
      id: 'h2',
      icon: Heading,
      label: messages.slashHeading2,
      hint: '##',
      snippet: '## ',
      keywords: ['heading', 'h2'],
    },
    {
      id: 'h3',
      icon: Heading,
      label: messages.slashHeading3,
      hint: '###',
      snippet: '### ',
      keywords: ['heading', 'h3'],
    },
    {
      id: 'bullet',
      icon: List,
      label: messages.slashBullet,
      hint: '- ',
      snippet: '- ',
      keywords: ['list', 'ul'],
    },
    {
      id: 'task',
      icon: ListChecks,
      label: messages.slashTask,
      hint: '- [ ]',
      snippet: '- [ ] ',
      keywords: ['todo', 'check', 'checkbox'],
    },
    {
      id: 'callout',
      icon: MessageSquareQuote,
      label: messages.slashCallout,
      hint: '[!NOTE]',
      snippet: '> [!NOTE] Title\n> ',
      keywords: ['alert', 'note', 'admonition'],
    },
    {
      id: 'code',
      icon: TerminalSquare,
      label: messages.slashCode,
      hint: '```',
      snippet: '```ts\n\n```',
      keywords: ['fence', 'snippet'],
    },
    {
      id: 'table',
      icon: Table2,
      label: messages.slashTable,
      hint: '| |',
      snippet: '| Column A | Column B |\n| --- | --- |\n| Value 1 | Value 2 |',
      keywords: ['grid'],
    },
    {
      id: 'divider',
      icon: Minus,
      label: messages.slashDivider,
      hint: '---',
      snippet: '---\n',
      keywords: ['hr', 'rule'],
    },
  ];
}

function isElementOpenOverlay(el: Element): boolean {
  if (el.closest('[hidden], [inert], [aria-hidden="true"]')) {
    return false;
  }
  const dialog = el.closest('dialog');
  if (dialog && !dialog.hasAttribute('open')) {
    return false;
  }
  const popover = el.closest('[popover]');
  if (popover) {
    try {
      return popover.matches(':popover-open');
    } catch {
      return false;
    }
  }
  return true;
}

function isOpenModalPresent(): boolean {
  const nodes = document.querySelectorAll('dialog[open], [role="dialog"], [role="alertdialog"]');
  for (const node of nodes) {
    if (isElementOpenOverlay(node)) {
      return true;
    }
  }
  return false;
}

function isOpenMenuOrListboxPresent(excludeRoot?: Element | null): boolean {
  const nodes = document.querySelectorAll('[role="menu"], [role="listbox"]');
  for (const node of nodes) {
    if (excludeRoot && excludeRoot.contains(node)) {
      continue;
    }
    if (isElementOpenOverlay(node)) {
      return true;
    }
  }
  return false;
}

export const MarkdownEditor = forwardRef<MarkdownEditorHandle, MarkdownEditorProps>(
  function MarkdownEditor(
    {
      value,
      onChange,
      preview = false,
      renderPreview,
      workspacePreview = false,
      slashItems,
      extraSlashItems,
      surfaceFont = 'proportional',
      onSurfaceFontChange,
      textScale = 'm',
      showMissingTitleWarning = true,
      autoFocus = false,
      onSave,
      onCancel,
      messages: customMessages,
      testId = 'note-editor-surface',
    },
    ref,
  ): ReactElement {
    const msg = useMemo<EditorMessages>(
      () => ({ ...DEFAULT_EDITOR_MESSAGES, ...customMessages }),
      [customMessages],
    );

    const textareaRef = useRef<HTMLTextAreaElement>(null);
    const [bar, setBar] = useState<HTMLDivElement | null>(null);
    const [editor, setEditor] = useState<HTMLTextAreaElement | null>(null);
    const mirror = useRef<HTMLDivElement>(null);
    const [dismissed, setDismissed] = useState<string | null>(null);
    const [enterBar, setEnterBar] = useState(false);
    useLayoutEffect(() => {
      setEditor(textareaRef.current);
    }, [preview]);
    const [selection, setSelection] = useState<{ readonly start: number; readonly end: number }>({
      start: 0,
      end: 0,
    });
    const [focused, setFocused] = useState(false);

    const [slashDismissedAt, setSlashDismissedAt] = useState<number | null>(null);

    const commands = useMemo<readonly EditorSlashItem[]>(() => {
      const base = slashItems ?? buildDefaultSlashItems(msg);
      return extraSlashItems && extraSlashItems.length > 0 ? [...base, ...extraSlashItems] : base;
    }, [extraSlashItems, msg, slashItems]);

    useImperativeHandle(
      ref,
      () => ({
        focus: () => {
          textareaRef.current?.focus();
        },
        focusEnd: () => {
          const el = textareaRef.current;
          if (!el) {
            return;
          }
          el.focus();
          const end = el.value.length;
          el.setSelectionRange(end, end);
          setSelection({ start: end, end });
        },
      }),
      [],
    );

    // Move focus into the editing surface on entry so keyboard users do not fall back to document.body.
    useEffect(() => {
      if (!autoFocus || preview) {
        return;
      }
      const el = textareaRef.current;
      if (!el) {
        return;
      }
      el.focus();
      const firstLineBreak = el.value.indexOf('\n');
      const pos = firstLineBreak === -1 ? el.value.length : firstLineBreak;
      el.setSelectionRange(pos, pos);
      setSelection({ start: pos, end: pos });
      setFocused(true);
    }, [autoFocus, preview]);

    // Auto-size textarea height cleanly so ancestor scroll containers own scrolling.
    useEffect(() => {
      const el = textareaRef.current;
      if (!el || preview) {
        return;
      }
      // Preserve the canvas extent while measuring. Shrinking a live scroll
      // owner to the minimum textarea height can discard its scroll position.
      const canvas = el.parentElement;
      if (!canvas) {
        return;
      }
      const previousMin = canvas.style.minBlockSize;
      canvas.style.minBlockSize = `${canvas.offsetHeight}px`;
      el.style.flex = 'none';
      el.style.height = 'auto';
      el.style.height = `${Math.max(el.scrollHeight, 380)}px`;
      el.style.removeProperty('flex');
      canvas.style.minBlockSize = previousMin;
    }, [value, preview]);

    const extracted = useMemo(() => extractDocumentTitle(value), [value]);
    const slashMatch = useMemo(
      () =>
        focused && !preview ? detectSlashTrigger(value, selection.start, selection.end) : null,
      [focused, preview, selection.end, selection.start, value],
    );
    const slashTriggerPos = slashMatch?.triggerPos ?? null;
    const slashQuery = slashMatch?.query ?? '';

    const filteredSlash = useMemo(() => {
      if (slashTriggerPos === null || slashDismissedAt === slashTriggerPos) {
        return [];
      }
      return commands.filter(
        (item) =>
          !slashQuery ||
          item.label.toLowerCase().includes(slashQuery) ||
          item.id.toLowerCase().includes(slashQuery) ||
          Boolean(item.keywords?.some((kw) => kw.toLowerCase().includes(slashQuery))),
      );
    }, [commands, slashDismissedAt, slashQuery, slashTriggerPos]);

    const slashOpen =
      focused &&
      !preview &&
      slashTriggerPos !== null &&
      slashDismissedAt !== slashTriggerPos &&
      commands.length > 0;
    const options = filteredSlash.map((item) => ({
      key: item.id,
      label: item.label,
      icon: item.icon,
      hint: item.hint,
    }));
    const dismissSlash = () => setSlashDismissedAt(slashTriggerPos);
    const choose = (key: string) => {
      const item = filteredSlash.find((item) => item.id === key);
      if (item) {
        commitSlashItem(item);
      }
    };
    const navigation = useSuggestionNavigation({
      open: slashOpen,
      options,
      onChoose: choose,
      onDismiss: dismissSlash,
      loop: true,
    });
    const onSaveRef = useRef(onSave);
    const onCancelRef = useRef(onCancel);
    const slashOpenRef = useRef(slashOpen);
    useEffect(() => {
      onSaveRef.current = onSave;
      onCancelRef.current = onCancel;
      slashOpenRef.current = slashOpen;
    });

    // Global editor shortcuts (Mod+S, Mod+Enter, Esc) work across Edit, Preview and sidebars,
    // and use event.code so Russian/non-Latin layouts work identically.
    useEffect(() => {
      const handleWindowKeyDown = (event: globalThis.KeyboardEvent): void => {
        if (
          event.defaultPrevented ||
          event.isComposing ||
          event.keyCode === 229 ||
          isOpenModalPresent()
        ) {
          return;
        }
        const mod = event.metaKey || event.ctrlKey;
        if (mod && (event.code === 'KeyS' || event.key === 'Enter')) {
          if (onSaveRef.current) {
            event.preventDefault();
            onSaveRef.current();
          }
          return;
        }
        if (
          event.key === 'Escape' &&
          !slashOpenRef.current &&
          !isOpenMenuOrListboxPresent() &&
          onCancelRef.current
        ) {
          event.preventDefault();
          onCancelRef.current();
        }
      };
      window.addEventListener('keydown', handleWindowKeyDown);
      return () => {
        window.removeEventListener('keydown', handleWindowKeyDown);
      };
    }, []);

    const hasSelection = focused && !preview && selection.end > selection.start;
    const statsText = hasSelection ? value.slice(selection.start, selection.end) : value;
    const stats = useMemo(() => computeDocumentStats(statsText), [statsText]);

    const commitEdit = (nextContent: string, caretStart: number, caretEnd = caretStart): void => {
      onChange(nextContent);
      setSelection({ start: caretStart, end: caretEnd });
      requestAnimationFrame(() => {
        const el = textareaRef.current;
        if (el) {
          el.focus({ preventScroll: true });
          el.setSelectionRange(caretStart, caretEnd);
        }
      });
    };

    const runWrap = (before: string, after = before, placeholder = 'text'): void => {
      // A word selected with the keyboard often includes a space. Markdown
      // emphasis needs both delimiters against the text they format.
      const trim = hasSelection && before === after && before !== '`';
      const text = trim ? value.slice(selection.start, selection.end) : '';
      const res = wrapTextSelection(
        value,
        selection.start + text.length - text.trimStart().length,
        selection.end - text.length + text.trimEnd().length,
        before,
        after,
        placeholder,
      );
      commitEdit(res.content, res.selectionStart, res.selectionEnd);
    };

    const runPrefixLine = (prefix: string): void => {
      const res = prefixCurrentLine(value, selection.start, prefix);
      commitEdit(res.content, res.selectionStart, res.selectionEnd);
    };

    const commitSlashItem = (item: EditorSlashItem): void => {
      if (slashTriggerPos === null) {
        return;
      }
      const res = applyTextRangeEdit(
        value,
        slashTriggerPos,
        selection.start,
        item.snippet,
        slashTriggerPos + item.snippet.length,
      );
      commitEdit(res.content, res.selectionStart, res.selectionEnd);
      setSlashDismissedAt(null);
    };

    const actionsAt = useMemo(
      () => (hasSelection ? inlineActions(value) : null),
      [hasSelection, value],
    );
    const inlineAction = actionsAt?.(selection.start, selection.end) ?? (() => 'wrap' as const);
    const toggleWrap = (mark: string): void => {
      const action = inlineAction(mark);
      if (action === 'disabled') {
        return;
      }
      if (action === 'wrap') {
        runWrap(mark);
        return;
      }
      const { from, to } = action;
      commitEdit(
        value.slice(0, from) + value.slice(from + mark.length, to - mark.length) + value.slice(to),
        selection.start - mark.length,
        selection.end - mark.length,
      );
    };

    const handleTextareaKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>): void => {
      if (event.nativeEvent.isComposing || event.keyCode === 229) {
        return;
      }
      if (navigation.handleKey(event.nativeEvent)) {
        event.preventDefault();
        return;
      }
      // Tab confirms the current command in this editor. Shift+Tab leaves the field.
      const { activeKey } = navigation.menuProps;
      if (
        activeKey !== undefined &&
        event.key === 'Tab' &&
        !event.shiftKey &&
        !event.ctrlKey &&
        !event.altKey &&
        !event.metaKey
      ) {
        event.preventDefault();
        navigation.menuProps.onChoose(activeKey);
        return;
      }
      if (hasSelection && event.key === 'F8') {
        event.preventDefault();
        setDismissed(null);
        setEnterBar(true);
        return;
      }
      if (barOpen && event.key === 'Escape') {
        event.preventDefault();
        event.stopPropagation();
        setDismissed(rangeKey);
        return;
      }

      const mod = event.metaKey || event.ctrlKey;
      if (mod && (event.code === 'KeyS' || event.key === 'Enter')) {
        if (onSave) {
          event.preventDefault();
          onSave();
        }
        return;
      }
      if (event.key === 'Escape') {
        if (onCancel) {
          event.preventDefault();
          onCancel();
        }
        return;
      }
      if (mod && event.code === 'KeyB') {
        event.preventDefault();
        toggleWrap('**');
        return;
      }
      if (mod && event.code === 'KeyI') {
        event.preventDefault();
        toggleWrap('*');
        return;
      }
      if (mod && event.code === 'KeyE') {
        event.preventDefault();
        toggleWrap('`');
        return;
      }
      if (mod && event.code === 'KeyK') {
        event.preventDefault();
        runWrap('[', '](https://)', 'link');
        return;
      }
      if (mod && event.shiftKey && event.code === 'KeyX') {
        event.preventDefault();
        toggleWrap('~~');
      }
    };

    const syncSelection = (): void => {
      const el = textareaRef.current;
      if (!el) {
        return;
      }
      const nextStart = el.selectionStart;
      const nextEnd = el.selectionEnd;
      setSelection({ start: nextStart, end: nextEnd });
      const nextTrigger = detectSlashTrigger(el.value, nextStart, nextEnd);
      if (slashDismissedAt !== null && nextTrigger?.triggerPos !== slashDismissedAt) {
        setSlashDismissedAt(null);
      }
    };

    const handleSurfaceBlur = (event: FocusEvent<HTMLTextAreaElement>): void => {
      const nextTarget = event.relatedTarget as Node | null;
      if (nextTarget && bar?.contains(nextTarget)) {
        return;
      }
      setFocused(false);
    };

    const rangeKey = selection.start + '-' + selection.end;
    const barOpen = hasSelection && dismissed !== rangeKey;
    useLayoutEffect(() => {
      if (dismissed !== rangeKey) {
        setDismissed(null);
      }
    }, [rangeKey, dismissed]);
    useLayoutEffect(() => {
      if (enterBar && barOpen && bar) {
        bar
          .querySelector<HTMLButtonElement>('button[tabindex="0"]')
          ?.focus({ preventScroll: true });
        setEnterBar(false);
      }
    }, [bar, barOpen, enterBar]);
    const wrappers = [
      ['bold', msg.formatBold, Bold, '**'],
      ['italic', msg.formatItalic, Italic, '*'],
      ['strike', msg.formatStrike, Strikethrough, '~~'],
      ['code', msg.formatCode, Code, '`'],
    ] as const;
    const actions = [
      ...wrappers.map(([id, label, icon, mark]) => ({
        id,
        label,
        icon,
        pressed: typeof inlineAction(mark) === 'object',
        disabled: inlineAction(mark) === 'disabled',
        apply: () => toggleWrap(mark),
      })),
      {
        id: 'link',
        label: msg.formatLink,
        icon: Link2,
        apply: () => runWrap('[', '](https://)', 'link'),
      },
      {
        id: 'heading',
        separatorBefore: true,
        label: msg.formatHeading,
        icon: Heading,
        apply: () => runPrefixLine('## '),
      },
      { id: 'list', label: msg.formatBullet, icon: List, apply: () => runPrefixLine('- ') },
      { id: 'quote', label: msg.formatQuote, icon: Quote, apply: () => runPrefixLine('> ') },
    ];

    const shouldWarnMissingTitle =
      showMissingTitleWarning && !preview && !extracted.title && extracted.body.trim().length > 0;

    return (
      <div className={styles.editorRoot} data-testid={testId}>
        <div
          className={styles.editorCanvas}
          data-workspace-preview={preview && workspacePreview ? 'true' : undefined}
        >
          {shouldWarnMissingTitle && (
            <Alert status="warning" size="s" data-testid="editor-missing-title">
              <AlertDescription>{msg.missingTitleHint}</AlertDescription>
            </Alert>
          )}

          <div
            aria-hidden="true"
            style={{
              position: 'absolute',
              inset: 0,
              visibility: 'hidden',
              overflow: 'clip',
              pointerEvents: 'none',
            }}
          >
            <div
              ref={mirror}
              style={{
                boxSizing: 'border-box',
                whiteSpace: 'pre-wrap',
                overflowWrap: 'break-word',
              }}
            />
          </div>

          {preview ? (
            renderPreview ? (
              renderPreview({ value, title: extracted.title, body: extracted.body })
            ) : (
              <pre>{value}</pre>
            )
          ) : (
            <>
              <textarea
                ref={textareaRef}
                className={styles.editorTextarea}
                data-surface-font={surfaceFont}
                data-text-scale={textScale}
                value={value}
                onChange={(event) => {
                  const next = event.currentTarget.value;
                  const pos = event.currentTarget.selectionStart;
                  onChange(next);
                  setSelection({ start: pos, end: event.currentTarget.selectionEnd });

                  const nextTrigger = detectSlashTrigger(
                    next,
                    pos,
                    event.currentTarget.selectionEnd,
                  );
                  if (slashDismissedAt !== null && nextTrigger?.triggerPos !== slashDismissedAt) {
                    setSlashDismissedAt(null);
                  }
                }}
                onFocus={() => setFocused(true)}
                onBlur={handleSurfaceBlur}
                onSelect={syncSelection}
                onKeyUp={syncSelection}
                onClick={syncSelection}
                onKeyDown={handleTextareaKeyDown}
                placeholder={msg.placeholder}
                aria-label={msg.editorAriaLabel}
                aria-haspopup="listbox"
                aria-keyshortcuts="F8"
                {...navigation.editorProps}
                data-testid="note-editor-textarea"
              />

              {barOpen && (
                <FloatingToolbar
                  label={msg.formattingToolbar}
                  ref={setBar}
                  anchor={{
                    editor,
                    getAnchor: () =>
                      editor && mirror.current ? textareaCaret(editor, mirror.current, true) : null,
                  }}
                  actions={actions}
                  data-testid="editor-format-bar"
                  onAction={(key) => actions.find((action) => action.id === key)?.apply()}
                  onExit={() => {
                    setDismissed(rangeKey);
                    if (document.activeElement !== editor) {
                      setFocused(false);
                    }
                  }}
                  onEscape={() => {
                    setDismissed(rangeKey);
                    editor?.focus({ preventScroll: true });
                  }}
                />
              )}
              <SuggestionMenu
                {...navigation.menuProps}
                data-testid={slashOpen ? 'editor-slash-menu' : undefined}
                label={msg.slashTitle}
                anchor={{
                  editor,
                  getAnchor: () =>
                    editor && mirror.current
                      ? textareaCaret(editor, mirror.current, false, slashTriggerPos ?? undefined)
                      : null,
                }}
                emptyMessage={msg.slashEmpty}
              />
            </>
          )}
        </div>

        {!preview && (
          <footer className={styles.statusBar} data-testid="editor-statusbar">
            <div className={styles.statusLeft}>
              {onSurfaceFontChange && (
                <Button
                  size="s"
                  variant="ghost"
                  pressed={surfaceFont === 'monospace'}
                  onPressedChange={(nextPressed) =>
                    onSurfaceFontChange(nextPressed ? 'monospace' : 'proportional')
                  }
                  data-testid="editor-font-toggle"
                >
                  {surfaceFont === 'monospace' ? msg.fontMonospace : msg.fontProportional}
                </Button>
              )}
            </div>

            <div className={styles.statusRight}>
              <Text as="span" size="caption-l" color="muted" className={styles.tabular}>
                {hasSelection ? `${msg.selectionPrefix}: ` : ''}
                {msg.formatWords(stats.words)}
              </Text>
              <Text as="span" size="caption-l" color="muted" className={styles.tabular}>
                {msg.formatChars(stats.chars)}
              </Text>
              {!hasSelection && stats.minutes > 0 && (
                <Text as="span" size="caption-l" color="muted" className={styles.tabular}>
                  {msg.formatMinutes(stats.minutes)}
                </Text>
              )}
            </div>
          </footer>
        )}
      </div>
    );
  },
);
