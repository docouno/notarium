import { useEffect, useRef } from 'react';
import type { PointerEvent as ReactPointerEvent } from 'react';

// An omitted anchor changes groups only. A null anchor appends in manual order.
export type MoveCard = (cardId: string, columnId: string, beforeId?: string | null) => void;

function lift(card: HTMLElement, preview: HTMLElement) {
  const box = card.getBoundingClientRect();
  const copy = card.cloneNode(true) as HTMLElement;
  // Keep the visual content without a second live set of controls or identifiers.
  for (const element of [copy, ...copy.querySelectorAll('*')]) {
    for (const name of [
      'id',
      'data-testid',
      'data-board-card',
      'data-move',
      'href',
      'popovertarget',
      'aria-controls',
    ]) {
      element.removeAttribute(name);
    }
  }
  const scale = box.width / card.offsetWidth;
  preview.style.width = card.offsetWidth + 'px';
  preview.style.height = card.offsetHeight + 'px';
  copy.style.transform = 'scale(' + scale + ')';
  preview.replaceChildren(copy);
  preview.showPopover();
  return box;
}

function stackOf(column: HTMLElement) {
  return column.querySelector<HTMLElement>('.board-stack')!;
}

function nextCard(column: HTMLElement, source: HTMLElement, y: number) {
  const stack = stackOf(column);
  const heading = column.querySelector('h3')!.getBoundingClientRect();
  for (const item of stack.querySelectorAll<HTMLElement>('[data-board-card]')) {
    if (item === source) {
      continue;
    }
    const rect = item.getBoundingClientRect();
    if (y < heading.bottom || y < rect.top + rect.height / 2) {
      return item;
    }
  }
  return null;
}

// Split the gutter between neighbours so crossing the gap never loses the target.
function columnAt(strip: HTMLElement, x: number, y: number): HTMLElement | null {
  const under = strip.ownerDocument.elementFromPoint(x, y);
  if (!under || !strip.contains(under)) {
    return null;
  }
  const column = under.closest<HTMLElement>('[data-board-column]');
  if (column) {
    return column;
  }
  let nearest: HTMLElement | null = null;
  let distance = Infinity;
  for (const candidate of strip.querySelectorAll<HTMLElement>('[data-board-column]')) {
    const rect = candidate.getBoundingClientRect();
    const dx = Math.max(rect.left - x, x - rect.right, 0);
    if (y >= rect.top && y <= rect.bottom && dx < distance) {
      nearest = candidate;
      distance = dx;
    }
  }
  return nearest;
}

export function useBoardMove(move: MoveCard | undefined, order: 'sorted' | 'manual') {
  const manual = order === 'manual';
  const preview = useRef<HTMLDivElement>(null);
  const cancel = useRef<(() => void) | null>(null);
  const dragged = useRef(false);
  useEffect(() => () => cancel.current?.(), []);

  function start(event: ReactPointerEvent<HTMLDivElement>) {
    if (!event.isPrimary || event.button !== 0) {
      return;
    }
    cancel.current?.();
    dragged.current = false;
    if (
      !move ||
      event.pointerType === 'touch' ||
      event.metaKey ||
      event.ctrlKey ||
      event.shiftKey ||
      event.altKey
    ) {
      return;
    }
    const target = event.target as Element;
    const card = target.closest<HTMLElement>('[data-board-card]');
    const column = card?.closest<HTMLElement>('[data-board-column]');
    const strip = event.currentTarget;
    const win = strip.ownerDocument.defaultView;
    const ghost = preview.current;
    const cardId = card?.dataset.boardCard;
    if (
      !win ||
      !ghost ||
      !card ||
      !cardId ||
      !column ||
      !strip.contains(card) ||
      target.closest('.board-card-actions')
    ) {
      return;
    }
    const { pointerId, clientX: originX, clientY: originY } = event;
    const listeners = new AbortController();
    const options = { signal: listeners.signal, capture: true };
    const hint = strip.ownerDocument.createElement('div');
    hint.className = 'board-placement';
    const sourceNext = card.nextElementSibling as HTMLElement | null;
    const page = strip.closest('main') ?? strip.ownerDocument.scrollingElement;
    let destination: HTMLElement | null = null;
    let anchor: HTMLElement | null = null;
    let lifted: DOMRect | undefined;
    let verticalSince = 0;
    let direction = 0;

    function resetSlot() {
      if (destination) {
        destination.removeAttribute('data-drop-target');
        stackOf(destination).removeAttribute('data-slot');
      }
      anchor?.removeAttribute('data-insert-before');
      anchor = null;
      destination = null;
    }

    function project(hit: HTMLElement | null, before: HTMLElement | null) {
      if (destination === hit && before === anchor) {
        return;
      }
      resetSlot();
      hint.remove();
      destination = hit;
      anchor = before;
      if (!hit) {
        return;
      }
      if (hit !== column || before !== sourceNext) {
        hit.dataset.dropTarget = 'true';
      }
      if (manual) {
        stackOf(hit).dataset.slot = before ? 'before' : 'end';
        before?.setAttribute('data-insert-before', '');
      }
    }
    let frame = 0;
    let x = originX;
    let y = originY;
    let lastTick = 0;

    const clear = () => {
      listeners.abort();
      win.cancelAnimationFrame(frame);
      if (strip.hasPointerCapture(pointerId)) {
        strip.releasePointerCapture(pointerId);
      }
      card.removeAttribute('data-dragging');
      strip.removeAttribute('data-moving');
      strip.style.removeProperty('--slot-height');
      strip.style.removeProperty('min-block-size');
      resetSlot();
      if (ghost.matches(':popover-open')) {
        ghost.hidePopover();
      }
      ghost.replaceChildren();
      cancel.current = null;
    };

    // A short column can end above the viewport while its empty space is still a target.
    const indicatePlacement = (target: HTMLElement | null, before: HTMLElement | null) => {
      if (!target || !lifted) {
        hint.remove();
        return;
      }
      const heading = target.querySelector('h3')!;
      const stack = stackOf(target);
      const bottom = before
        ? before.getBoundingClientRect().top
        : stack.getBoundingClientRect().bottom;
      const top = Math.max(
        0,
        page?.getBoundingClientRect().top ?? 0,
        heading.getBoundingClientRect().bottom,
      );
      if (bottom > top) {
        hint.remove();
        return;
      }
      if (!hint.isConnected) {
        const peers = [...stack.querySelectorAll<HTMLElement>('[data-board-card]')].filter(
          (item) => item !== card,
        );
        const position = before ? peers.indexOf(before) + 1 : peers.length + 1;
        const name = strip.ownerDocument.createElement('span');
        name.textContent = '↑ ' + heading.querySelector('.board-column-name')?.textContent;
        hint.replaceChildren(name, position + ' / ' + (peers.length + 1));
        ghost.append(hint);
      }
      // Only constrain the hint. The card must stay under the original grip point.
      const left = lifted.left + x - originX;
      const start = lifted.top + y - originY;
      const above = start - hint.offsetHeight - 6;
      const preferred = above >= 6 ? above : start + lifted.height + 6;
      hint.style.left =
        Math.max(6, Math.min(left, win.innerWidth - hint.offsetWidth - 6)) - left + 'px';
      hint.style.top =
        Math.max(6, Math.min(preferred, win.innerHeight - hint.offsetHeight - 6)) - start + 'px';
    };

    const locate = () => {
      const hit = columnAt(strip, x, y);
      const before = manual && hit ? nextCard(hit, card, y) : null;
      project(!manual && hit === column ? null : hit, before);
      if (manual) {
        indicatePlacement(hit, before);
      }
    };

    const pan = (time: number) => {
      const rect = strip.getBoundingClientRect();
      const elapsed = Math.min(32, time - lastTick);
      lastTick = time;
      if (x >= rect.left && x <= rect.right && y >= rect.top && y <= rect.bottom) {
        const edge = Math.min(52, rect.width / 6);
        const speed =
          Math.max(0, 1 - (rect.right - x) / edge) - Math.max(0, 1 - (x - rect.left) / edge);
        if (speed) {
          strip.scrollBy({ left: speed * elapsed * 0.7, behavior: 'instant' });
        }
      }
      // Only pan the page when the pointer deliberately rests at its edge.
      if (manual && page && destination) {
        const viewport = page.getBoundingClientRect();
        const top =
          Math.max(0, viewport.top) + (parseFloat(getComputedStyle(page).scrollPaddingTop) || 0);
        const bottom = Math.min(win.innerHeight, viewport.bottom);
        const dy = Math.max(0, y - bottom + 36) - Math.max(0, top + 36 - y);
        if (Math.sign(dy) !== direction) {
          direction = Math.sign(dy);
          verticalSince = time;
        }
        if (dy && time - verticalSince > 240) {
          // The page can extend past the board. Keep its edge under a stationary pointer.
          const room = dy > 0 ? rect.bottom - y : y - rect.top;
          const step = Math.min(Math.abs((dy * elapsed) / 85), Math.max(0, room - 2));
          page.scrollBy({ top: direction * step, behavior: 'instant' });
        }
      } else {
        direction = 0;
      }
      locate();
      frame = win.requestAnimationFrame(pan);
    };

    const track = (e: PointerEvent) => {
      if (e.pointerId !== pointerId) {
        return;
      }
      x = e.clientX;
      y = e.clientY;
      if (!(e.buttons & 1)) {
        clear();
        return;
      }
      if (!lifted) {
        if (Math.hypot(x - originX, y - originY) < 5) {
          return;
        }
        dragged.current = true;
        strip.setPointerCapture(pointerId);
        lifted = lift(card, ghost);
        strip.dataset.moving = 'true';
        if (manual) {
          // Removing the source must not shorten the board under the pointer.
          strip.style.minBlockSize = strip.offsetHeight + 'px';
          strip.style.setProperty('--slot-height', card.offsetHeight + 'px');
          project(column, sourceNext);
        }
        card.dataset.dragging = 'true';
        lastTick = win.performance.now();
        frame = win.requestAnimationFrame(pan);
      }
      e.preventDefault();
      locate();
      const dx = lifted.left + x - originX;
      const dy = lifted.top + y - originY;
      ghost.style.transform = 'translate(' + dx + 'px, ' + dy + 'px)';
    };

    cancel.current = clear;
    win.addEventListener('pointermove', track, options);
    win.addEventListener(
      'pointerup',
      (e) => {
        if (e.pointerId !== pointerId) {
          return;
        }
        x = e.clientX;
        y = e.clientY;
        if (dragged.current) {
          locate();
        }
        const key = destination?.dataset.boardColumn;
        const unchanged = destination === column && anchor === sourceNext;
        const before = anchor?.dataset.boardCard ?? null;
        clear();
        if (key && !unchanged) {
          move(cardId, key, manual ? before : undefined);
        }
      },
      options,
    );
    win.addEventListener(
      'keydown',
      (e) => {
        if (e.key === 'Escape') {
          if (dragged.current) {
            e.preventDefault();
            e.stopPropagation();
          }
          clear();
        }
      },
      options,
    );
    const lost = (e: PointerEvent) => {
      if (e.pointerId === pointerId) {
        clear();
      }
    };
    win.addEventListener('pointercancel', lost, options);
    strip.addEventListener('lostpointercapture', lost, options);
    win.addEventListener('blur', clear, { signal: listeners.signal });
  }
  return { preview, start, dragged };
}
