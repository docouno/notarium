export function textareaCaret(
  editor: HTMLTextAreaElement,
  mirror: HTMLElement,
  selection = false,
  offset = editor.selectionEnd,
): DOMRectReadOnly | null {
  const hasSelection = editor.selectionStart !== editor.selectionEnd;
  if (selection !== hasSelection) {
    return null;
  }

  const style = getComputedStyle(editor);
  const properties = [
    'font-family',
    'font-size',
    'font-weight',
    'font-style',
    'font-kerning',
    'font-feature-settings',
    'line-height',
    'letter-spacing',
    'word-spacing',
    'tab-size',
    'direction',
    'text-align',
    'padding-top',
    'padding-right',
    'padding-bottom',
    'padding-left',
  ];
  for (const property of properties) {
    mirror.style.setProperty(property, style.getPropertyValue(property));
  }
  mirror.style.width = `${editor.clientWidth}px`;

  const { ownerDocument, value, selectionEnd } = editor;
  const tail = ownerDocument.createElement('span');
  const remainder = value.slice(selection ? editor.selectionStart : offset);
  tail.textContent =
    !selection && (!remainder || remainder.startsWith('\n')) ? '\u200b' + remainder : remainder;
  mirror.replaceChildren(value.slice(0, selection ? editor.selectionStart : offset), tail);

  const range = ownerDocument.createRange();
  range.setStart(tail.firstChild!, 0);
  if (selection) {
    range.setEnd(tail.firstChild!, selectionEnd - editor.selectionStart);
  } else {
    range.collapse(true);
  }
  const bounds = mirror.getBoundingClientRect();
  const field = editor.getBoundingClientRect();
  const scale = field.width / editor.offsetWidth || 1;
  const left = field.left + editor.clientLeft * scale;
  const top = field.top + editor.clientTop * scale;
  const viewport = ownerDocument.defaultView?.visualViewport;
  let visibleTop = Math.max(top, viewport?.offsetTop ?? 0);
  let visibleBottom = Math.min(
    top + editor.clientHeight * scale,
    viewport ? viewport.offsetTop + viewport.height : ownerDocument.documentElement.clientHeight,
  );
  // A long selection can begin above a scrolled workspace or dialog.
  if (selection) {
    for (
      let parent = editor.parentElement;
      parent && parent !== ownerDocument.documentElement;
      parent = parent.parentElement
    ) {
      if (getComputedStyle(parent).overflowY !== 'visible') {
        const rect = parent.getBoundingClientRect();
        visibleTop = Math.max(visibleTop, rect.top);
        visibleBottom = Math.min(visibleBottom, rect.bottom);
      }
      if (parent.matches('dialog:modal, :popover-open')) {
        break;
      }
    }
  }
  for (const caret of range.getClientRects()) {
    const x = left + caret.left - bounds.left - editor.scrollLeft * scale;
    const y = top + caret.top - bounds.top - editor.scrollTop * scale;
    if (
      caret.height &&
      x >= left - 1 &&
      x <= left + editor.clientWidth * scale + 1 &&
      y + caret.height > visibleTop &&
      y < visibleBottom
    ) {
      return new DOMRect(x, y, caret.width, caret.height);
    }
  }
  return null;
}
