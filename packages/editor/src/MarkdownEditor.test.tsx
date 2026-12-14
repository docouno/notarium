import { useState, type ReactElement } from 'react';
import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { UnicaProvider } from '@docouno/unica';
import { afterEach, describe, expect, it, vi } from 'vitest';
import {
  computeDocumentStats,
  detectSlashTrigger,
  extractDocumentTitle,
  MarkdownEditor,
  wrapTextSelection,
} from './index.js';

afterEach(() => {
  cleanup();
});

function ControlledHarness({
  initialValue = '# Hello\n\nBody text',
  onSave,
  onCancel,
  preview = false,
}: {
  initialValue?: string;
  onSave?: () => void;
  onCancel?: () => void;
  preview?: boolean;
}): ReactElement {
  const [value, setValue] = useState(initialValue);
  return (
    <UnicaProvider theme="frost-dark" iconAdapter="lucide">
      <MarkdownEditor
        value={value}
        onChange={setValue}
        preview={preview}
        autoFocus
        {...(onSave ? { onSave } : {})}
        {...(onCancel ? { onCancel } : {})}
        renderPreview={({ title, body }) => (
          <div data-testid="custom-preview">
            <h1>{title ?? 'Untitled'}</h1>
            <p>{body}</p>
          </div>
        )}
      />
    </UnicaProvider>
  );
}

describe('markdownText utilities', () => {
  it('extracts H1 title, prose title, and returns null for structural start or bare #', () => {
    expect(extractDocumentTitle('# Heading\n\nBody')).toEqual({ title: 'Heading', body: 'Body' });
    expect(extractDocumentTitle('Plain title\n\nParagraph')).toEqual({
      title: 'Plain title',
      body: 'Paragraph',
    });
    expect(extractDocumentTitle('# ')).toEqual({ title: null, body: '' });
    expect(extractDocumentTitle('## Subheading\n\nText')).toEqual({
      title: null,
      body: '## Subheading\n\nText',
    });
  });

  it('only triggers slash commands at the start of a line, never inside inline paths', () => {
    expect(detectSlashTrigger('/h2', 3, 3)).toEqual({ triggerPos: 0, query: 'h2' });
    expect(detectSlashTrigger('# Title\n  /cal', 14, 14)).toEqual({ triggerPos: 10, query: 'cal' });
    expect(detectSlashTrigger('See /s/engineering', 6, 6)).toBeNull();
    expect(detectSlashTrigger('Flag /t', 7, 7)).toBeNull();
    expect(detectSlashTrigger('/h2', 0, 3)).toBeNull();
  });

  it('wraps selection and computes text stats', () => {
    expect(wrapTextSelection('hello world', 6, 11, '**')).toEqual({
      content: 'hello **world**',
      selectionStart: 8,
      selectionEnd: 13,
    });
    expect(computeDocumentStats('one two three')).toEqual({ words: 3, chars: 13, minutes: 1 });
  });
});

describe('MarkdownEditor', () => {
  it('dismisses an empty command search before cancelling the editor', () => {
    const onCancel = vi.fn();
    render(<ControlledHarness initialValue="" onCancel={onCancel} />);
    const field = screen.getByTestId('note-editor-textarea');
    fireEvent.change(field, { target: { value: '/xyz', selectionStart: 4, selectionEnd: 4 } });
    expect(screen.getByRole('status').textContent).toBe('No commands found');
    expect(field.hasAttribute('aria-activedescendant')).toBe(false);
    fireEvent.keyDown(field, { key: 'Escape' });
    expect(screen.queryByTestId('editor-slash-menu')).toBeNull();
    expect(onCancel).not.toHaveBeenCalled();
    fireEvent.keyDown(field, { key: 'Escape' });
    expect(onCancel).toHaveBeenCalledTimes(1);
  });

  it('supports slash menu via keyboard and click with valid ARIA listbox semantics', () => {
    render(<ControlledHarness initialValue="" />);
    const textarea = screen.getByTestId<HTMLTextAreaElement>('note-editor-textarea');
    expect(document.activeElement).toBe(textarea);

    fireEvent.change(textarea, { target: { value: '/cal', selectionStart: 4, selectionEnd: 4 } });
    const menu = screen.getByTestId('editor-slash-menu');
    expect(menu.getAttribute('popover')).toBe('manual');
    expect(menu.getAttribute('data-surface')).toBe('overlay');
    expect(menu.querySelector('[data-unica-scrollbar="always"]')).not.toBeNull();
    expect(textarea.hasAttribute('aria-expanded')).toBe(false);
    const listboxId = textarea.getAttribute('aria-controls');
    expect(listboxId).toBeTruthy();
    // jsdom keeps native popovers hidden. Resolve both ID references in the DOM.
    const listbox = screen.getByRole('listbox', { hidden: true });
    expect(listbox.id).toBe(listboxId);
    const option = screen.getByRole('option', { hidden: true });
    expect(listbox.contains(option)).toBe(true);
    expect(textarea.getAttribute('aria-activedescendant')).toBe(option.id);

    fireEvent.click(option);
    expect(textarea.value).toContain('> [!NOTE] Title');
    expect(screen.queryByTestId('editor-slash-menu')).toBeNull();
  });

  it('wraps slash navigation, ignores composing keys and accepts with Tab', () => {
    render(<ControlledHarness initialValue="" />);
    const field = screen.getByTestId<HTMLTextAreaElement>('note-editor-textarea');
    fireEvent.change(field, { target: { value: '/', selectionStart: 1, selectionEnd: 1 } });
    const options = screen.getAllByRole('option', { hidden: true });
    fireEvent.keyDown(field, { key: 'ArrowUp' });
    expect(field.getAttribute('aria-activedescendant')).toBe(options.at(-1)?.id);
    fireEvent.keyDown(field, { key: 'Enter', isComposing: true });
    fireEvent.keyDown(field, { key: 'Tab', shiftKey: true });
    expect(field.value).toBe('/');
    fireEvent.keyDown(field, { key: 'Tab' });
    expect(field.value).toBe('---\n');
    expect(field.hasAttribute('aria-controls')).toBe(false);
  });

  it('triggers formatting and save via event.code regardless of keyboard layout', () => {
    const onSave = vi.fn();
    render(<ControlledHarness initialValue="привет мир" onSave={onSave} />);
    const textarea = screen.getByTestId<HTMLTextAreaElement>('note-editor-textarea');
    textarea.setSelectionRange(0, 6);
    fireEvent.select(textarea);

    // Russian layout Ctrl+И (physical KeyB) wraps selection in bold.
    fireEvent.keyDown(textarea, { key: 'и', code: 'KeyB', ctrlKey: true });
    expect(textarea.value).toBe('**привет** мир');

    // Russian layout Ctrl+Ы (physical KeyS) invokes onSave.
    fireEvent.keyDown(textarea, { key: 'ы', code: 'KeyS', ctrlKey: true });
    expect(onSave).toHaveBeenCalledTimes(1);
  });

  it.each([
    ['KeyI', '*'],
    ['KeyB', '**'],
    ['KeyE', '`'],
    ['KeyX', '~~'],
  ])('toggles existing formatting off with %s', (code, mark) => {
    render(<ControlledHarness initialValue={mark + 'text' + mark} />);
    const field = screen.getByTestId<HTMLTextAreaElement>('note-editor-textarea');
    field.setSelectionRange(mark.length, mark.length + 4);
    fireEvent.select(field);
    fireEvent.keyDown(field, { code, ctrlKey: true, shiftKey: code === 'KeyX' });
    expect(field.value).toBe('text');
  });

  it.each([
    ['KeyE', '```js\na=3\n```', 'js\na=3\n'],
    ['KeyE', '# Note\n```js\na=3\n```', '``js\na=3\n``'],
    ['KeyE', '```js\nconst x = `abc`;\n```', 'abc'],
    ['KeyI', '```js\na*b*c\n```', 'b'],
    ['KeyI', '# Note\n* One\n* Two', ' One\n'],
    ['KeyB', '# Note\n***\n\nBody\n\n***', '\n\nBody\n\n'],
    ['KeyI', '# Note\n***\n\nBody\n\n***', '\n\nBody\n\n'],
    ['KeyI', 'See `a*b*c` here', 'b'],
    ['KeyI', '# Note\nExample `x +\na*b*c` here', 'b'],
    ['KeyI', 'See ``a*b*c`` here', 'b'],
    ['KeyI', '~~~js\na*b*c\n~~~', 'b'],
    ['KeyI', '[link](https://app.test/*sub*/guide)', 'sub'],
    ['KeyI', 'https://app.test/*sub*/guide', 'sub'],
    ['KeyI', 'http://localhost:3000/api/*sub*/x', 'sub'],
    ['KeyI', 'https://example.test?b=*sub*&c=2', 'sub'],
    ['KeyI', 'HTTPS://example.test#/*sub*/x', 'sub'],
    ['KeyB', 'http://[::1]:5173/**sub**/x', 'sub'],
    ['KeyB', 'https://app.test/**sub**/x', 'sub'],
    ['KeyX', 'https://app.test/~~sub~~/x', 'sub'],
    ['KeyI', '    ```js\na*sub*c\n    ```', 'sub'],
    ['KeyB', '**one**and**two**', 'and'],
    ['KeyE', '`one`+`two`', '+'],
    ['KeyB', '**one** and **two**', 'one** and **two'],
  ])('preserves structural or literal delimiters for %s in %s', (code, source, selected) => {
    render(<ControlledHarness initialValue={source} />);
    const field = screen.getByTestId<HTMLTextAreaElement>('note-editor-textarea');
    const start = source.indexOf(selected);
    field.setSelectionRange(start, start + selected.length);
    fireEvent.select(field);
    fireEvent.keyDown(field, { code, ctrlKey: true, shiftKey: code === 'KeyX' });
    expect(field.value).toBe(source);
  });

  it.each([
    ['# Note\n*****', 9, 10, 'KeyB', '# Note\n*****'],
    ['**~~word~~**', 4, 8, 'KeyB', '~~word~~'],
    ['~~**word**~~', 4, 8, 'KeyX', '**word**'],
    ['**`word`**', 3, 7, 'KeyB', '`word`'],
    ['***word***', 3, 7, 'KeyB', '*word*'],
    ['***word***', 3, 7, 'KeyI', '**word**'],
    ['**word**', 2, 6, 'KeyI', '***word***'],
    ['```\nx\n```\n**end**', 12, 15, 'KeyB', '```\nx\n```\nend'],
  ] as const)(
    'handles structural and nested delimiters for %s at %i–%i with %s',
    (source, start, end, code, expected) => {
      render(<ControlledHarness initialValue={source} />);
      const field = screen.getByTestId<HTMLTextAreaElement>('note-editor-textarea');
      field.setSelectionRange(start, end);
      fireEvent.select(field);
      fireEvent.keyDown(field, { code, ctrlKey: true, shiftKey: code === 'KeyX' });
      expect(field.value).toBe(expected);
    },
  );

  it.each([
    ['KeyB', '**'],
    ['KeyI', '*'],
    ['KeyX', '~~'],
  ])('keeps selected word spacing outside %s and toggles it back', async (code, mark) => {
    const source = '# Note\n hello world';
    render(<ControlledHarness initialValue={source} />);
    const field = screen.getByTestId<HTMLTextAreaElement>('note-editor-textarea');
    field.setSelectionRange(7, 14);
    const command = () =>
      fireEvent.keyDown(field, { code, ctrlKey: true, shiftKey: code === 'KeyX' });
    fireEvent.select(field);
    command();
    expect(field.value).toBe('# Note\n ' + mark + 'hello' + mark + ' world');
    await waitFor(() =>
      expect(field.value.slice(field.selectionStart, field.selectionEnd)).toBe('hello'),
    );
    fireEvent.select(field);
    command();
    expect(field.value).toBe(source);
  });

  it('does not show missing-title alert on a fresh "# " stub, only on body without title', () => {
    render(<ControlledHarness initialValue="# " />);
    expect(screen.queryByTestId('editor-missing-title')).toBeNull();

    const textarea = screen.getByTestId<HTMLTextAreaElement>('note-editor-textarea');
    fireEvent.change(textarea, {
      target: { value: '## Subheading\n\nBody', selectionStart: 19, selectionEnd: 19 },
    });
    expect(screen.getByTestId('editor-missing-title')).toBeTruthy();
  });

  it('renders injected preview and handles Mod+S while in preview mode', () => {
    const onSave = vi.fn();
    render(<ControlledHarness initialValue="# Preview Title\n\nBody" preview onSave={onSave} />);
    expect(screen.getByTestId('custom-preview').textContent).toContain('Preview Title');
    fireEvent.keyDown(window, { key: 's', code: 'KeyS', metaKey: true });
    expect(onSave).toHaveBeenCalledTimes(1);
  });
});
