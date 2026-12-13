// Mirror only the text before the slash. The textarea owns wrapping and scroll.
function slashPosition(field: HTMLTextAreaElement, offset: number): DOMRect {
  const doc = field.ownerDocument;
  const style = getComputedStyle(field);
  const mirror = doc.createElement('div');
  mirror.setAttribute('aria-hidden', 'true');
  Object.assign(mirror.style, {
    position: 'fixed',
    inset: '0 auto auto 0',
    visibility: 'hidden',
    pointerEvents: 'none',
    overflow: 'hidden',
    boxSizing: 'border-box',
    width: field.clientWidth + 'px',
    height: '1px',
    whiteSpace: style.whiteSpace,
    overflowWrap: style.overflowWrap,
    wordBreak: style.wordBreak,
    fontFamily: style.fontFamily,
    fontSize: style.fontSize,
    fontStyle: style.fontStyle,
    fontWeight: style.fontWeight,
    direction: style.direction,
    letterSpacing: style.letterSpacing,
    wordSpacing: style.wordSpacing,
    lineHeight: style.lineHeight,
    tabSize: style.tabSize,
    padding: style.padding,
    textAlign: style.textAlign,
  });
  const marker = doc.createElement('span');
  marker.textContent = '/';
  mirror.append(field.value.slice(0, offset), marker);
  doc.body.append(mirror);
  const box = marker.getBoundingClientRect();
  mirror.remove();
  const frame = field.getBoundingClientRect();
  const lineHeight = Number.parseFloat(style.lineHeight) || box.height;
  return new DOMRect(
    frame.x + field.clientLeft + box.x - field.scrollLeft,
    frame.y + field.clientTop + box.y - field.scrollTop - (lineHeight - box.height) / 2,
    box.width,
    lineHeight,
  );
}

export function positionCommands(
  field: HTMLTextAreaElement,
  menu: HTMLElement,
  offset: number,
  dismiss: () => void,
): () => void {
  const view = field.ownerDocument.defaultView;
  if (!view?.ResizeObserver || !menu.showPopover) {
    return () => {};
  }
  const viewport = view.visualViewport;
  const place = (): void => {
    const rect = slashPosition(field, offset);
    const left = (viewport?.offsetLeft ?? 0) + 8;
    const top = (viewport?.offsetTop ?? 0) + 8;
    const right = left + (viewport?.width ?? view.innerWidth) - 16;
    const bottom = top + (viewport?.height ?? view.innerHeight) - 16;
    const below = bottom - rect.bottom - 4;
    const above = rect.top - top - 4;
    const flip = below < Math.min(320, menu.scrollHeight + 2) && above > below;
    const anchor =
      getComputedStyle(field).direction === 'rtl' ? rect.right - menu.offsetWidth : rect.left;
    menu.style.maxWidth = Math.max(0, right - left) + 'px';
    menu.style.maxHeight = Math.max(0, Math.min(320, flip ? above : below)) + 'px';
    menu.style.left = Math.max(left, Math.min(anchor, right - menu.offsetWidth)) + 'px';
    menu.style.top =
      Math.max(
        top,
        Math.min(
          flip ? rect.top - 4 - menu.offsetHeight : rect.bottom + 4,
          bottom - menu.offsetHeight,
        ),
      ) + 'px';
    const box = field.getBoundingClientRect();
    if (
      rect.bottom < Math.max(top, box.top) ||
      rect.top > Math.min(bottom, box.bottom) ||
      rect.right < left ||
      rect.left > right
    ) {
      dismiss();
    }
  };
  menu.showPopover();
  place();
  const scroll = (event: Event): void => {
    if (event.target !== menu) {
      place();
    }
  };
  const resize = new view.ResizeObserver(place);
  resize.observe(field);
  view.addEventListener('scroll', scroll, true);
  view.addEventListener('resize', place);
  viewport?.addEventListener('resize', place);
  viewport?.addEventListener('scroll', place);
  return () => {
    resize.disconnect();
    view.removeEventListener('scroll', scroll, true);
    view.removeEventListener('resize', place);
    viewport?.removeEventListener('resize', place);
    viewport?.removeEventListener('scroll', place);
    if (menu.isConnected && menu.matches(':popover-open')) {
      menu.hidePopover();
    }
  };
}
