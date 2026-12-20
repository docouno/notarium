import { useId, useLayoutEffect, useRef, useState } from 'react';
import type { ComponentProps, HTMLAttributes, ReactElement, ReactNode } from 'react';
import { Card, IconButton, Select, StatusDot } from '@docouno/unica';
import { useBoardMove, type MoveCard } from './board-move.js';
import './board.css';

type Tone = 'neutral' | 'info' | 'success' | 'warning' | 'danger';
type HostProps = HTMLAttributes<HTMLElement> & {
  [key: `data-${string}`]: string | undefined;
};
type StepAction = { label?: string; icon: ComponentProps<typeof IconButton>['icon'] };

export interface BoardColumnProps {
  id: string;
  title: string;
  status: Tone;
  cards: readonly ReactElement[];
  empty?: ReactNode;
  sectionProps?: HostProps;
  marker?: ReactNode;
}

export function BoardColumn({
  id,
  title,
  status,
  cards,
  empty,
  sectionProps,
  marker,
}: BoardColumnProps): ReactElement {
  const titleId = useId();
  return (
    <section
      {...sectionProps}
      className="board-column"
      aria-labelledby={titleId}
      data-board-column={id}
    >
      <h3 id={titleId} className="board-heading" tabIndex={-1}>
        {marker ?? <StatusDot status={status} />}
        <span className="board-column-name">{title}</span>
        <span className="board-count">{cards.length}</span>
      </h3>
      <div className="board-stack">
        {cards}
        {!cards.length && empty && <div className="board-empty">{empty}</div>}
      </div>
    </section>
  );
}

export function BoardCard({
  title,
  articleProps,
  cardId,
  onOpen,
  actions,
  context,
  footer,
}: {
  title: ReactNode;
  articleProps?: HostProps;
  cardId?: string | undefined;
  onOpen?: () => void;
  actions?: ReactNode;
  context?: ReactNode;
  footer?: ReactNode;
}): ReactElement {
  return (
    <Card asChild size="s">
      <article {...articleProps} className="board-card" data-board-card={cardId}>
        {context && <div className="board-context">{context}</div>}
        {onOpen ? (
          <button type="button" className="board-card-title" onClick={onOpen}>
            {title}
          </button>
        ) : (
          <span className="board-card-title">{title}</span>
        )}
        {footer && <div className="board-footer">{footer}</div>}
        {actions && <div className="board-card-actions">{actions}</div>}
      </article>
    </Card>
  );
}

function alignColumn(node: HTMLDivElement, column: Element): void {
  const rtl = getComputedStyle(node).direction === 'rtl';
  const bounds = node.getBoundingClientRect();
  const target = column.getBoundingClientRect();
  const scale = bounds.width / node.offsetWidth || 1;
  const delta = rtl ? target.right - bounds.right : target.left - bounds.left;
  node.scrollBy({ left: delta / scale, behavior: 'instant' });
}

export function Board({
  label,
  columns,
  navigation,
  subject,
  onMove,
  order = 'sorted',
}: {
  label: string;
  order?: 'manual' | 'sorted';
  onMove?: MoveCard | undefined;
  columns: readonly BoardColumnProps[];
  navigation?: { jump: string; previous: StepAction; next: StepAction } | undefined;
  subject?: { readonly 'data-wb-subject': '' } | undefined;
}): ReactElement {
  const strip = useRef<HTMLDivElement>(null);
  const { preview, start, dragged } = useBoardMove(onMove, order);
  const placed = useRef(false);
  const [edges, setEdges] = useState({ before: -1, after: -1 });
  useLayoutEffect(() => {
    const node = strip.current;
    if (!node) {
      return;
    }
    const update = () => {
      if (!placed.current && node.clientWidth > 0) {
        placed.current = true;
        const first = columns.findIndex((column) => column.cards.length > 0);
        const target = node.children[first];
        if (node.clientWidth <= 500 && first > 0 && target) {
          alignColumn(node, target);
        }
      }
      const distance = Math.abs(node.scrollLeft);
      const max = node.scrollWidth - node.clientWidth;
      const first = node.children[0];
      const second = node.children[1];
      const scale = node.getBoundingClientRect().width / node.offsetWidth || 1;
      const stride =
        first && second
          ? Math.abs(second.getBoundingClientRect().left - first.getBoundingClientRect().left) /
            scale
          : 0;
      // Use the same one-pixel tolerance for button availability and step targets.
      const before = stride && distance > 1 ? Math.ceil((distance - 1) / stride) - 1 : -1;
      const next = stride ? Math.floor((distance + 1) / stride) + 1 : -1;
      const after =
        max - distance <= 1 || !stride ? -1 : next * stride >= max - 1 ? columns.length - 1 : next;
      setEdges((old) => (old.before === before && old.after === after ? old : { before, after }));
    };
    update();
    node.addEventListener('scroll', update);
    const observer = typeof ResizeObserver === 'undefined' ? null : new ResizeObserver(update);
    observer?.observe(node);
    for (const child of node.children) {
      observer?.observe(child);
    }
    return () => {
      observer?.disconnect();
      node.removeEventListener('scroll', update);
    };
  }, [columns]);
  function jump(index: number, stepDirection = 0) {
    const node = strip.current;
    const column = node?.children[index];
    if (!node || !column) {
      return;
    }
    alignColumn(node, column);
    // At an edge or after a direct jump, continue reading in the destination.
    const distance = Math.abs(node.scrollLeft);
    if (stepDirection > 0 && node.scrollWidth - node.clientWidth - distance > 1) {
      return;
    }
    if (stepDirection < 0 && distance > 1) {
      return;
    }
    const destination = stepDirection > 0 ? node.lastElementChild : column;
    node.ownerDocument.defaultView?.requestAnimationFrame(() => {
      destination?.querySelector('h3')?.focus({ preventScroll: true });
    });
  }
  function stepLabel(action: StepAction, index: number, fallback: number): string {
    const target = columns[index] ?? columns[fallback];
    return action.label ?? [navigation?.jump, target?.title].join(' ');
  }
  const overflow = edges.before >= 0 || edges.after >= 0;
  return (
    <div {...subject} className="board-root" role="group" aria-label={label}>
      {overflow && navigation && (
        <div className="board-nav">
          <Select
            size="s"
            width="full"
            aria-label={navigation.jump}
            placeholder={navigation.jump + ' (' + columns.length + ')'}
            value={null}
            options={columns.map((c) => ({
              value: c.id,
              label: c.title + ' (' + c.cards.length + ')',
            }))}
            onValueChange={(id) => jump(columns.findIndex((c) => c.id === id))}
          />
          <IconButton
            size="s"
            variant="ghost"
            tone="neutral"
            aria-label={stepLabel(navigation.previous, edges.before, 0)}
            icon={navigation.previous.icon}
            disabled={edges.before < 0}
            onClick={() => jump(edges.before, -1)}
          />
          <IconButton
            size="s"
            variant="ghost"
            tone="neutral"
            aria-label={stepLabel(navigation.next, edges.after, columns.length - 1)}
            icon={navigation.next.icon}
            disabled={edges.after < 0}
            onClick={() => jump(edges.after, 1)}
          />
        </div>
      )}
      <div
        className="board-strip unica-scrollbar"
        ref={strip}
        tabIndex={overflow && !navigation ? 0 : undefined}
        data-order={order}
        data-overflow={overflow || undefined}
        onPointerDown={start}
        onClickCapture={(event) => {
          if (dragged.current && event.detail > 0) {
            event.preventDefault();
            event.stopPropagation();
          }
        }}
      >
        {columns.map((column) => (
          <BoardColumn key={column.id} {...column} />
        ))}
      </div>
      {onMove && (
        <div className="board-preview" ref={preview} popover="manual" aria-hidden="true" inert />
      )}
    </div>
  );
}
