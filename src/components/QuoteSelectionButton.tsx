import { useEffect, useState, type CSSProperties } from 'react';
import { createPortal } from 'react-dom';
import { fixedRightAlignedMenuStyleFromRect } from '../utils/floatingMenu';
import type { Quote } from '../utils/quote';
import { dispatchQuote } from '../utils/workspaceUiEvents';
import styles from './QuoteSelectionButton.module.css';

const WIDTH = 60;
const HEIGHT = 28;
const GAP = 6;
const MARGIN = 8;

/**
 * The selected range and its quote, when all of its text is inside one
 * `data-quote-source` element. The attribute holds the document's path, or
 * nothing for a conversation. A source view inside it carries
 * `data-quote-code`: "file-lines" when it shows the file's own lines.
 */
const readSelection = (): { range: Range; quote: Quote } | null => {
  const selection = document.getSelection();
  if (selection?.rangeCount !== 1 || selection.isCollapsed) return null;
  const text = selection.toString();
  if (!text.trim()) return null;

  const range = selection.getRangeAt(0);
  const { startContainer } = range;
  const start = startContainer instanceof Element ? startContainer : startContainer.parentElement;
  const source = start?.closest<HTMLElement>('[data-quote-source]');
  if (!source) return null;
  // A triple click on the last paragraph ends at the start of whatever comes
  // after the source, so ask whether any text beyond it is selected.
  const beyond = range.cloneRange();
  beyond.setStartAfter(source);
  if (beyond.toString().trim()) return null;

  const quote: Quote = { text, source: source.dataset.quoteSource || undefined };
  const code = start?.closest<HTMLElement>('[data-quote-code]');
  // Around a source view there are only the panel's own words.
  if (!code && source.querySelector('[data-quote-code]')) return null;
  if (code) {
    quote.isCode = true;
    if (code.dataset.quoteCode === 'file-lines') {
      const before = document.createRange();
      before.setStart(code, 0);
      before.setEnd(startContainer, range.startOffset);
      quote.firstLine = before.toString().split('\n').length;
    }
  }
  return { range, quote };
};

/** Places the button by the end of a selection, inside a view of the given size. */
export const quoteButtonPlace = (
  end: Pick<DOMRect, 'top' | 'bottom' | 'right'>,
  { width, height }: { width: number; height: number }
): CSSProperties => {
  // The end may be scrolled out of the view when the text was selected upwards.
  const inView = (y: number) => Math.min(Math.max(y, MARGIN - GAP), height - (MARGIN - GAP));
  return fixedRightAlignedMenuStyleFromRect(
    { top: inView(end.top), bottom: inView(end.bottom), right: end.right },
    { width, height },
    { estimatedHeight: HEIGHT + GAP + MARGIN, gap: GAP, margin: MARGIN, minWidth: WIDTH }
  );
};

const placeButton = (): CSSProperties | null => {
  const end = Array.from(readSelection()?.range.getClientRects() ?? []).at(-1);
  return end ? quoteButtonPlace(end, { width: window.innerWidth, height: window.innerHeight }) : null;
};

export const QuoteButton = ({ place, onClick }: { place: CSSProperties; onClick: () => void }) => (
  <button
    type="button"
    className={styles.button}
    style={place}
    // Pressing a button would otherwise take the focus and clear the selection.
    onMouseDown={(event) => event.preventDefault()}
    onClick={onClick}
  >
    Quote
  </button>
);

/** Offers to quote the text just selected with the mouse into the message box. */
const QuoteSelectionButton = () => {
  const [place, setPlace] = useState<CSSProperties | null>(null);

  useEffect(() => {
    const onMouseUp = (event: MouseEvent) => {
      // The next task runs after the click's own handlers: one that closes the
      // document removes the selected text, for which WebKit sends no event.
      if (event.button === 0) setTimeout(() => setPlace(placeButton()));
    };
    // Clearing the selection hides the button; extending it moves it along.
    const onSelectionChange = () => setPlace((current) => current && placeButton());
    const hide = () => setPlace(null);
    // Another pane may scroll by itself, as the chat does while a run writes.
    const onScroll = (event: Event) => {
      const selected = document.getSelection()?.anchorNode ?? null;
      if ((event.target as Node).contains(selected)) hide();
    };

    // Capture: scroll does not bubble, and content may stop its mouse events.
    document.addEventListener('mouseup', onMouseUp, true);
    document.addEventListener('selectionchange', onSelectionChange);
    document.addEventListener('scroll', onScroll, true);
    window.addEventListener('resize', hide);
    return () => {
      document.removeEventListener('mouseup', onMouseUp, true);
      document.removeEventListener('selectionchange', onSelectionChange);
      document.removeEventListener('scroll', onScroll, true);
      window.removeEventListener('resize', hide);
    };
  }, []);

  if (!place) return null;

  const quoteSelection = () => {
    const selected = readSelection();
    setPlace(null);
    if (!selected) return;
    // Cleared first: the message box puts its cursor in the same selection.
    document.getSelection()?.removeAllRanges();
    dispatchQuote(selected.quote);
  };

  return createPortal(<QuoteButton place={place} onClick={quoteSelection} />, document.body);
};

export default QuoteSelectionButton;
