import type { ReactElement } from 'react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, render, screen } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import type { WorkspaceFileEntry } from '../generated/bindings';
import { appendQuote, type Quote } from '../utils/quote';
import { onQuote } from '../utils/workspaceUiEvents';
import * as workspaceClient from '../workspace/client';
import WorkspaceFilePreviewPanel from './WorkspaceFilePreviewPanel';

vi.mock('../workspace/client', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../workspace/client')>()),
  readWorkspaceFile: vi.fn(),
  readWorkspaceFileBase64: vi.fn(),
}));

const PATH = 'reports/index.html';
const SELECTION = 'clai-html-preview-selection';
const REPORT = { type: SELECTION, text: 'a passage', top: 100, bottom: 116, right: 200 };
const FRAME = { width: 400, height: 300 };

const entryFor = (path: string): WorkspaceFileEntry => ({
  path,
  relativePath: path,
  name: path,
  viewer: 'html',
  size: null,
  updatedAt: null,
  preview: null,
});

const panel = (path = PATH, workspaceId = 'ws-1') => (
  <WorkspaceFilePreviewPanel workspaceId={workspaceId} kind="artifact" entry={entryFor(path)} onClose={() => {}} />
);

const findFrame = (path = PATH) => screen.findByTitle<HTMLIFrameElement>(`${path} preview`);
const button = () => screen.queryByRole('button', { name: 'Quote' });

/** What the injected script posts, or what any script in any window may post. */
const post = (source: MessageEventSource | null, data: unknown) =>
  act(() => {
    window.dispatchEvent(new MessageEvent('message', { data, source }));
  });

let quotes: Quote[] = [];
let stop = () => {};
beforeEach(() => {
  quotes = [];
  stop = onQuote((quote) => quotes.push(quote));
  // jsdom has no layout.
  vi.spyOn(Element.prototype, 'clientWidth', 'get').mockReturnValue(FRAME.width);
  vi.spyOn(Element.prototype, 'clientHeight', 'get').mockReturnValue(FRAME.height);
  vi.mocked(workspaceClient.readWorkspaceFileBase64).mockResolvedValue({ path: 'v.mp4', mime: 'video/mp4', base64: 'VklE' });
  vi.mocked(workspaceClient.readWorkspaceFile).mockImplementation(async (_workspaceId, path) => ({
    path,
    viewer: 'html',
    content: '<p>a passage</p><video preload="none" src="v.mp4"></video>',
  }));
});
afterEach(() => {
  stop();
  vi.restoreAllMocks();
});

describe('Quote button for a selection in the HTML preview', () => {
  it('quotes the reported text as plain text from the page, once, on a click', async () => {
    render(panel());
    await post((await findFrame()).contentWindow, REPORT);
    await userEvent.click(button()!);
    expect(quotes).toEqual([{ text: 'a passage', source: PATH }]);
    expect(appendQuote('', quotes[0]!)).toBe(`From ${PATH}:\n> a passage\n\n`);
    expect(button()).toBeNull();
  });

  it('keeps the page in a sandbox with scripts only', async () => {
    render(panel());
    expect((await findFrame()).getAttribute('sandbox')).toBe('allow-scripts');
  });

  it('quotes nothing and moves no focus on a message alone', async () => {
    render(<><textarea aria-label="Elsewhere" />{panel()}</>);
    const frame = await findFrame();
    screen.getByLabelText('Elsewhere').focus();
    await post(frame.contentWindow, REPORT);
    await post(frame.contentWindow, REPORT);
    expect(button()).not.toBeNull();
    expect(quotes).toEqual([]);
    expect(screen.getByLabelText('Elsewhere')).toHaveFocus();
  });

  it('ignores a report from any window but the frame on screen, and other messages', async () => {
    render(panel());
    const frame = await findFrame();
    const unrelated = document.createElement('iframe');
    document.body.appendChild(unrelated);
    try {
      for (const source of [unrelated.contentWindow, window, null]) await post(source, REPORT);
    } finally {
      unrelated.remove();
    }
    expect(button()).toBeNull();
    for (const data of ['text', null, { ...REPORT, type: 'other' }]) await post(frame.contentWindow, data);
    expect(button()).toBeNull();
  });

  it.each([
    ['no text', { type: SELECTION }],
    ['a blank text', { ...REPORT, text: ' \n ' }],
    ['a text that is not a string', { ...REPORT, text: { length: 3, slice: 'x' } }],
    ['a coordinate that is not a number', { ...REPORT, right: '200' }],
    ['a missing coordinate', { ...REPORT, top: undefined }],
    ['a NaN coordinate', { ...REPORT, bottom: NaN }],
    ['an infinite coordinate', { ...REPORT, right: -Infinity }],
  ])('hides the button on a report with %s', async (_case, data) => {
    render(panel());
    const frame = await findFrame();
    await post(frame.contentWindow, REPORT);
    expect(button()).not.toBeNull();
    await post(frame.contentWindow, data);
    expect(button()).toBeNull();
  });

  it('keeps no more of a long text than shows that it was cut', async () => {
    render(panel());
    await post((await findFrame()).contentWindow, { ...REPORT, text: 'x'.repeat(50_000) });
    await userEvent.click(button()!);
    expect(quotes[0]!.text).toHaveLength(10_001);
    expect(appendQuote('', quotes[0]!)).toBe(`From ${PATH}:\n> ${'x'.repeat(10_000)}\n> […]\n\n`);
  });

  it('replaces half surrogate pairs, with which a message fails to send', async () => {
    render(panel());
    await post((await findFrame()).contentWindow, { ...REPORT, text: 'a\uD83D b\uDE00 😀' });
    await userEvent.click(button()!);
    expect(quotes[0]!.text).toBe('a\uFFFD b\uFFFD 😀');
  });

  it.each([
    ['far above and left', { top: -1e9, bottom: -1e9, right: -1e9 }],
    ['far below and right', { top: 1e9, bottom: 1e9, right: 1e9 }],
  ])('keeps the button inside the frame for an end %s', async (_case, end) => {
    render(panel());
    const frame = await findFrame();
    await post(frame.contentWindow, { ...REPORT, ...end });
    // Placed from the edges of the box that holds only the frame.
    expect(button()!.parentElement).toBe(frame.parentElement);
    const { top, bottom, right } = button()!.style;
    const fromEdge = parseFloat(top || bottom);
    expect(fromEdge).toBeGreaterThanOrEqual(0);
    expect(fromEdge).toBeLessThanOrEqual(FRAME.height - 28);
    expect(parseFloat(right)).toBeGreaterThanOrEqual(0);
    expect(parseFloat(right)).toBeLessThanOrEqual(FRAME.width - 60);
  });

  it.each([
    ['another file opens', (rerender: (ui: ReactElement) => void) => rerender(panel('b.html')), 'b.html'],
    ['the workspace changes', (rerender: (ui: ReactElement) => void) => rerender(panel(PATH, 'ws-2')), PATH],
    ['media loads, which reloads the page', () => userEvent.click(screen.getByRole('button', { name: 'Load media' })), PATH],
    ['the source view replaces the page', async () => {
      await userEvent.click(screen.getByRole('button', { name: 'Source' }));
      expect(button()).toBeNull();
      await userEvent.click(screen.getByRole('button', { name: 'Preview' }));
    }, PATH],
  ])('drops the selection when %s', async (_case, change, nextPath) => {
    const { rerender } = render(panel());
    const before = await findFrame();
    await post(before.contentWindow, REPORT);
    expect(button()).not.toBeNull();
    await change(rerender);
    await vi.waitFor(async () => expect(await findFrame(nextPath)).not.toBe(before));
    expect(button()).toBeNull();
  });

  it('drops the selection when the panel closes', async () => {
    const { unmount } = render(panel());
    await post((await findFrame()).contentWindow, REPORT);
    unmount();
    expect(button()).toBeNull();
  });
});
