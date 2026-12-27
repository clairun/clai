import { afterAll, afterEach, beforeAll, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, fireEvent, render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import type { WorkspaceFileEntry } from '../generated/bindings';
import type { Quote } from '../utils/quote';
import { onQuote } from '../utils/workspaceUiEvents';
import * as workspaceClient from '../workspace/client';
import QuoteSelectionButton from './QuoteSelectionButton';
import WorkspaceFilePreviewPanel, { MAX_HIGHLIGHT_CHARS } from './WorkspaceFilePreviewPanel';

vi.mock('../workspace/client', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../workspace/client')>()),
  readWorkspaceFile: vi.fn(),
}));

// jsdom has no layout, and no Range.getClientRects or scrollIntoView at all.
beforeAll(() => {
  Range.prototype.getClientRects = () => [new DOMRect(10, 10, 50, 16)] as unknown as DOMRectList;
  Element.prototype.scrollIntoView = () => {};
});
afterAll(() => {
  Reflect.deleteProperty(Range.prototype, 'getClientRects');
  Reflect.deleteProperty(Element.prototype, 'scrollIntoView');
});

let quotes: Quote[] = [];
let stop = () => {};
beforeEach(() => {
  quotes = [];
  stop = onQuote((quote) => quotes.push(quote));
});
afterEach(() => {
  stop();
  document.getSelection()?.removeAllRanges();
});

const button = () => screen.queryByRole('button', { name: 'Quote' });

/** Selects from one point to another and releases the mouse. */
const select = async (from: Node, fromOffset: number, to: Node, toOffset: number) => {
  await act(async () => {
    document.getSelection()!.setBaseAndExtent(from, fromOffset, to, toOffset);
    fireEvent.mouseUp(document.body);
    // The button appears in the task after the release.
    await new Promise((resolve) => setTimeout(resolve));
  });
};

const text = (content: string) => screen.getByText(content).firstChild!;

describe('QuoteSelectionButton', () => {
  beforeEach(() => {
    render(
      <>
        <div data-quote-source="">
          <p>chat one</p>
          <p>chat two</p>
          <p> </p>
        </div>
        <div data-quote-source="notes.md">
          <p>a document</p>
        </div>
        <aside>outside</aside>
        <QuoteSelectionButton />
      </>
    );
  });

  it('quotes a selection in the chat, then hides and clears it', async () => {
    await select(text('chat one'), 5, text('chat one'), 8);
    await userEvent.click(button()!);
    expect(quotes).toEqual([{ text: 'one', source: undefined }]);
    expect(button()).toBeNull();
    expect(document.getSelection()!.isCollapsed).toBe(true);
  });

  it('names the document the selection is in', async () => {
    await select(text('a document'), 0, text('a document'), 10);
    await userEvent.click(button()!);
    expect(quotes).toEqual([{ text: 'a document', source: 'notes.md' }]);
  });

  it('quotes a last paragraph selected by a triple click, which ends at the start of what follows', async () => {
    await select(text('a document'), 0, screen.getByText('outside'), 0);
    await userEvent.click(button()!);
    expect(quotes).toHaveLength(1);
  });

  it('is not offered for a selection that leaves its source, is outside one, is empty or is blank', async () => {
    await select(text('chat two'), 0, text('a document'), 3);
    expect(button()).toBeNull();
    await select(text('outside'), 0, text('outside'), 4);
    expect(button()).toBeNull();
    await select(text('chat one'), 3, text('chat one'), 3);
    expect(button()).toBeNull();
    await select(text('chat one'), 4, text('chat one'), 5);
    expect(button()).toBeNull();
  });

  it('hides when the selection is cleared, on a scroll and on a resize', async () => {
    const show = () => select(text('chat one'), 0, text('chat one'), 4);
    await show();
    expect(button()).not.toBeNull();
    act(() => {
      document.getSelection()!.removeAllRanges();
      fireEvent(document, new Event('selectionchange'));
    });
    expect(button()).toBeNull();

    await show();
    expect(button()).not.toBeNull();
    fireEvent.scroll(screen.getByText('outside'));
    expect(button()).toBeNull();

    await show();
    expect(button()).not.toBeNull();
    fireEvent(window, new Event('resize'));
    expect(button()).toBeNull();
  });

  it('keeps the selection and the focus while it is pressed', async () => {
    await select(text('chat one'), 0, text('chat one'), 4);
    // fireEvent returns false when the default action was prevented.
    expect(fireEvent.mouseDown(button()!)).toBe(false);
  });
});

describe('QuoteSelectionButton on a previewed file', () => {
  const open = async (path: string, viewer: string, content: string, line?: number) => {
    vi.mocked(workspaceClient.readWorkspaceFile).mockResolvedValue({ path, viewer, content });
    const entry: WorkspaceFileEntry = {
      path,
      relativePath: path,
      name: path,
      viewer,
      size: null,
      updatedAt: null,
      preview: null,
    };
    const { container } = render(
      <>
        <WorkspaceFilePreviewPanel workspaceId="ws" kind="artifact" entry={entry} line={line} onClose={() => {}} />
        <QuoteSelectionButton />
      </>
    );
    await vi.waitFor(() => expect(container.querySelector('[data-quote-source]')).not.toBeNull());
    return container;
  };

  /** Selects a word of the file, wherever the view puts it, and quotes it. */
  const quoteWord = async (container: HTMLElement, word: string) => {
    const walker = document.createTreeWalker(container.querySelector('[data-quote-source]')!, NodeFilter.SHOW_TEXT);
    while (walker.nextNode()) {
      const node = walker.currentNode as Text;
      const at = node.data.indexOf(word);
      if (at === -1) continue;
      await select(node, at, node, at + word.length);
      await userEvent.click(button()!);
      return quotes.at(-1);
    }
    throw new Error(`${word} is not shown`);
  };

  const LINES = ['use w1;', '', '/* w3', '   w4 */', 'fn w5() {', '    let s = "w6";', '}', '// w8'];
  const CODE = LINES.join('\n');

  it.each([
    ['highlighted', 'main.rs', CODE, undefined],
    ['highlighted with a linked line', 'main.rs', CODE, 5],
    ['with Windows line ends', 'main.rs', LINES.join('\r\n'), undefined],
    ['too long to highlight', 'main.rs', `${CODE}\n${'x'.repeat(MAX_HIGHLIGHT_CHARS)}`, undefined],
    ['too long to highlight, with a linked line', 'main.rs', `${CODE}\n${'x'.repeat(MAX_HIGHLIGHT_CHARS)}`, 5],
  ])('finds the line of every word of a file shown %s', async (_, path, content, line) => {
    const container = await open(path, 'code', content, line);
    for (const lineNumber of [1, 3, 4, 5, 6, 8]) {
      expect(await quoteWord(container, `w${lineNumber}`)).toEqual({
        text: `w${lineNumber}`,
        source: path,
        isCode: true,
        firstLine: lineNumber,
      });
    }
  });

  it('gives no line for JSON shown reformatted', async () => {
    const reformatted = await open('a.json', 'json', '{"k1":1,"k2":2}');
    expect(await quoteWord(reformatted, 'k2')).toEqual({ text: 'k2', source: 'a.json', isCode: true });
  });

  it('gives the line of JSON shown as it is in the file', async () => {
    const asWritten = await open('b.json', 'json', '{\n  "k1": 1,\n  "k2": 2\n}');
    expect(await quoteWord(asWritten, 'k2')).toMatchObject({ isCode: true, firstLine: 3 });
  });

  it('quotes rendered Markdown as text and its source as code', async () => {
    const container = await open('notes.md', 'markdown', '# Title\n\nsome words\n');
    expect(await quoteWord(container, 'words')).toEqual({ text: 'words', source: 'notes.md' });
    await userEvent.click(screen.getByRole('button', { name: 'Source' }));
    expect(await quoteWord(container, 'words')).toMatchObject({ isCode: true, firstLine: 3 });
  });
});
