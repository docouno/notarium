import {
  forwardRef,
  useEffect,
  useLayoutEffect,
  useId,
  useImperativeHandle,
  useMemo,
  useRef,
  useState,
  type FocusEvent,
  type KeyboardEvent,
  type ReactElement,
} from 'react';
import { Alert, AlertDescription, Button, Icon, IconButton, Text, Tooltip } from '@docouno/unica';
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
import { positionCommands } from './slashPosition.js';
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
    const toolbarRef = useRef<HTMLDivElement>(null);
    const slashPopoverRef = useRef<HTMLDivElement>(null);
    const slashOptionRefs = useRef<Array<HTMLButtonElement | null>>([]);
    const [selection, setSelection] = useState<{ readonly start: number; readonly end: number }>({
      start: 0,
      end: 0,
    });
    const [focused, setFocused] = useState(false);
    const [slashIndex, setSlashIndex] = useState(0);
    const [slashDismissedAt, setSlashDismissedAt] = useState<number | null>(null);

    const slashListId = useId();
    const slashHeadingId = useId();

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
      el.style.height = 'auto';
      el.style.height = `${Math.max(el.scrollHeight, 380)}px`;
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
    const safeSlashIdx = slashIndex < filteredSlash.length ? slashIndex : 0;
    const activeSlashItem = slashOpen ? filteredSlash[safeSlashIdx] : undefined;

    useLayoutEffect(() => {
      const field = textareaRef.current;
      const menu = slashPopoverRef.current;
      if (slashOpen && slashTriggerPos !== null && menu && field) {
        return positionCommands(field, menu, slashTriggerPos, () =>
          setSlashDismissedAt(slashTriggerPos),
        );
      }
    }, [slashOpen, slashTriggerPos, filteredSlash.length]);

    // Keep the keyboard-selected slash item scrolled into view.
    useEffect(() => {
      if (!slashOpen) {
        return;
      }
      const optionEl = slashOptionRefs.current[safeSlashIdx];
      const menu = slashPopoverRef.current;
      if (!optionEl || !menu) {
        return;
      }
      const top = optionEl.getBoundingClientRect().top - menu.getBoundingClientRect().top;
      if (top < 0) {
        menu.scrollTop += top;
      } else if (top + optionEl.offsetHeight > menu.clientHeight) {
        menu.scrollTop += top + optionEl.offsetHeight - menu.clientHeight;
      }
    }, [safeSlashIdx, slashOpen]);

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
          !isOpenMenuOrListboxPresent(slashPopoverRef.current) &&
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
          el.focus();
          el.setSelectionRange(caretStart, caretEnd);
        }
      });
    };

    const runWrap = (before: string, after = before, placeholder = 'text'): void => {
      const res = wrapTextSelection(
        value,
        selection.start,
        selection.end,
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
      setSlashIndex(0);
    };

    const handleTextareaKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>): void => {
      if (event.nativeEvent.isComposing || event.keyCode === 229) {
        return;
      }
      if (slashOpen) {
        if (activeSlashItem && event.key === 'ArrowDown') {
          event.preventDefault();
          setSlashIndex((prev) => (prev + 1) % filteredSlash.length);
          return;
        }
        if (activeSlashItem && event.key === 'ArrowUp') {
          event.preventDefault();
          setSlashIndex((prev) => (prev - 1 + filteredSlash.length) % filteredSlash.length);
          return;
        }
        if (activeSlashItem && (event.key === 'Enter' || event.key === 'Tab')) {
          event.preventDefault();
          commitSlashItem(activeSlashItem);
          return;
        }
        if (event.key === 'Escape') {
          event.preventDefault();
          setSlashDismissedAt(slashTriggerPos);
          return;
        }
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
        runWrap('**');
        return;
      }
      if (mod && event.code === 'KeyI') {
        event.preventDefault();
        runWrap('*');
        return;
      }
      if (mod && event.code === 'KeyE') {
        event.preventDefault();
        runWrap('`');
        return;
      }
      if (mod && event.code === 'KeyK') {
        event.preventDefault();
        runWrap('[', '](https://)', 'link');
        return;
      }
      if (mod && event.shiftKey && event.code === 'KeyX') {
        event.preventDefault();
        runWrap('~~');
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
      if (
        nextTarget &&
        (toolbarRef.current?.contains(nextTarget) || slashPopoverRef.current?.contains(nextTarget))
      ) {
        return;
      }
      setFocused(false);
    };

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

          {hasSelection && (
            <div
              ref={toolbarRef}
              className={styles.floatingBar}
              role="toolbar"
              aria-label={msg.formattingToolbar}
              data-testid="editor-format-bar"
            >
              <Tooltip label={msg.formatBold}>
                <IconButton
                  size="s"
                  variant="ghost"
                  icon={Bold}
                  aria-label={msg.formatBold}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={() => runWrap('**')}
                />
              </Tooltip>
              <Tooltip label={msg.formatItalic}>
                <IconButton
                  size="s"
                  variant="ghost"
                  icon={Italic}
                  aria-label={msg.formatItalic}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={() => runWrap('*')}
                />
              </Tooltip>
              <Tooltip label={msg.formatStrike}>
                <IconButton
                  size="s"
                  variant="ghost"
                  icon={Strikethrough}
                  aria-label={msg.formatStrike}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={() => runWrap('~~')}
                />
              </Tooltip>
              <Tooltip label={msg.formatCode}>
                <IconButton
                  size="s"
                  variant="ghost"
                  icon={Code}
                  aria-label={msg.formatCode}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={() => runWrap('`')}
                />
              </Tooltip>
              <Tooltip label={msg.formatLink}>
                <IconButton
                  size="s"
                  variant="ghost"
                  icon={Link2}
                  aria-label={msg.formatLink}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={() => runWrap('[', '](https://)', 'link')}
                />
              </Tooltip>
              <span className={styles.barSep} aria-hidden="true" />
              <Tooltip label={msg.formatHeading}>
                <IconButton
                  size="s"
                  variant="ghost"
                  icon={Heading}
                  aria-label={msg.formatHeading}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={() => runPrefixLine('## ')}
                />
              </Tooltip>
              <Tooltip label={msg.formatBullet}>
                <IconButton
                  size="s"
                  variant="ghost"
                  icon={List}
                  aria-label={msg.formatBullet}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={() => runPrefixLine('- ')}
                />
              </Tooltip>
              <Tooltip label={msg.formatQuote}>
                <IconButton
                  size="s"
                  variant="ghost"
                  icon={Quote}
                  aria-label={msg.formatQuote}
                  onMouseDown={(event) => event.preventDefault()}
                  onClick={() => runPrefixLine('> ')}
                />
              </Tooltip>
            </div>
          )}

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
                  setSlashIndex(0);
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
                aria-controls={slashOpen ? slashListId : undefined}
                aria-activedescendant={
                  activeSlashItem ? `${slashListId}-opt-${activeSlashItem.id}` : undefined
                }
                data-testid="note-editor-textarea"
              />

              {slashOpen && (
                <div
                  popover="manual"
                  data-surface="overlay"
                  ref={slashPopoverRef}
                  className={`${styles.slashPopover} unica-overlay-surface unica-scrollbar unica-scrollbar--compact`}
                  data-unica-scrollbar="always"
                  data-testid="editor-slash-menu"
                >
                  <div id={slashHeadingId} className={styles.slashHeading}>
                    {msg.slashTitle}
                  </div>
                  <div
                    id={slashListId}
                    role="listbox"
                    aria-labelledby={slashHeadingId}
                    className={styles.slashList}
                  >
                    {filteredSlash.map((item, idx) => (
                      <button
                        key={item.id}
                        ref={(node) => {
                          slashOptionRefs.current[idx] = node;
                        }}
                        id={`${slashListId}-opt-${item.id}`}
                        type="button"
                        role="option"
                        tabIndex={-1}
                        aria-selected={idx === safeSlashIdx}
                        className={styles.slashItem}
                        data-active={idx === safeSlashIdx ? 'true' : undefined}
                        onMouseDown={(event) => event.preventDefault()}
                        onClick={() => commitSlashItem(item)}
                        data-testid={`editor-slash-${item.id}`}
                      >
                        <span className={styles.slashItemLeft}>
                          <Icon icon={item.icon} size="s" color="muted" usage="slot" />
                          <span>{item.label}</span>
                        </span>
                        <span className={styles.slashHint}>{item.hint}</span>
                      </button>
                    ))}
                  </div>
                  {!activeSlashItem && (
                    <div role="status" className={styles.slashHeading}>
                      {msg.slashEmpty}
                    </div>
                  )}
                </div>
              )}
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
                {msg.formatWords(stats.words)} · {msg.formatChars(stats.chars)}
                {!hasSelection && stats.minutes > 0 ? ` · ${msg.formatMinutes(stats.minutes)}` : ''}
              </Text>
            </div>
          </footer>
        )}
      </div>
    );
  },
);
