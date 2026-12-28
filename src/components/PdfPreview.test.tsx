import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { act, cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import type { PDFPageProxy } from 'pdfjs-dist';
import * as workspaceClient from '../workspace/client';
import * as pdfDocument from '../utils/pdfDocument';
import { useDefaultAppOpens } from '../hooks/useDefaultAppOpens';
import type { WorkspaceFileEntry } from '../generated/bindings';
import WorkspaceFilePreviewPanel from './WorkspaceFilePreviewPanel';

vi.mock('../workspace/client', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../workspace/client')>()),
  readWorkspaceFile: vi.fn(),
  readWorkspaceFileBase64: vi.fn(),
  openWorkspaceArtifact: vi.fn(),
  openWorkspacePath: vi.fn(),
}));
vi.mock('../utils/pdfDocument', async (importOriginal) => ({
  ...(await importOriginal<typeof import('../utils/pdfDocument')>()),
  openPdf: vi.fn(),
}));

const readWorkspaceFile = vi.mocked(workspaceClient.readWorkspaceFile);
const readBytes = vi.mocked(workspaceClient.readWorkspaceFileBase64);
const openWorkspaceArtifact = vi.mocked(workspaceClient.openWorkspaceArtifact);
const openWorkspacePath = vi.mocked(workspaceClient.openWorkspacePath);
const openPdf = vi.mocked(pdfDocument.openPdf);

const pdfEntry: WorkspaceFileEntry = {
  path: 'out/report.pdf', relativePath: 'out/report.pdf', name: 'report.pdf', viewer: 'pdf', size: null, updatedAt: null, preview: null,
};

// The panel as the workspace page renders it.
const Page = ({ entry = pdfEntry }: { entry?: WorkspaceFileEntry }) => {
  const opens = useDefaultAppOpens();
  return (
    <WorkspaceFilePreviewPanel
      workspaceId="ws-1"
      kind="artifact"
      entry={entry}
      onClose={() => {}}
      defaultAppOpen={opens.statusOf('ws-1', entry.path)}
      onOpenInDefaultApp={() => void opens.open('ws-1', entry.path)}
    />
  );
};

// jsdom has no layout: the test decides the panel's width and what is near.
let resizePanel = (_width: number) => {};
const observers: { target: Element; notify: (near: boolean) => void }[] = [];
const PANEL_WIDTH = 400;

const pageOf = (width = 200, height = 300, draw: () => Promise<void> = async () => {}) => {
  const render = vi.fn((_options: { canvas: HTMLCanvasElement }) => ({ promise: draw() }));
  const page = {
    getViewport: ({ scale }: { scale: number }) => ({ width: width * scale, height: height * scale }),
    render,
    cleanup: vi.fn(),
  };
  return { page: page as unknown as PDFPageProxy, render, cleanup: page.cleanup };
};

const canvasIn = (name: string) => screen.getByRole('img', { name }).querySelector('canvas');
const setNear = async (name: string, near: boolean) => {
  const observer = await waitFor(() => {
    const found = observers.find(({ target }) => target === screen.getByRole('img', { name }));
    if (!found) throw new Error(`${name} is not observed yet`);
    return found;
  });
  act(() => observer.notify(near));
  // The page it starts to draw settles.
  await act(async () => {});
};

beforeEach(() => {
  observers.length = 0;
  vi.stubGlobal('IntersectionObserver', class {
    constructor(private callback: (entries: { isIntersecting: boolean }[]) => void) {}
    observe(target: Element) {
      observers.push({ target, notify: (isIntersecting) => this.callback([{ isIntersecting }]) });
    }
    disconnect() {}
  });
  vi.stubGlobal('ResizeObserver', class {
    constructor(private callback: (entries: { contentRect: { width: number } }[]) => void) {}
    observe() {
      resizePanel = (width) => this.callback([{ contentRect: { width } }]);
      resizePanel(PANEL_WIDTH);
    }
    disconnect() {}
  });
  readBytes.mockResolvedValue({ path: pdfEntry.path, mime: 'application/octet-stream', base64: btoa('%PDF') });
});
afterEach(() => {
  // Unmount first: pending effects still need the observers.
  cleanup();
  vi.unstubAllGlobals();
});

describe('PDF preview', () => {
  it('shows it is loading, then every page, without reading the file as text', async () => {
    let finish: (pdf: pdfDocument.PdfDocument) => void = () => {};
    openPdf.mockReturnValue(new Promise((resolve) => { finish = resolve; }));
    render(<Page />);
    expect(screen.getByRole('status')).toHaveTextContent('Loading PDF…');

    await act(async () => finish({ pageCount: 2, pages: [pageOf().page, pageOf().page] }));
    expect(screen.getByText('2 pages')).toBeInTheDocument();
    expect(screen.getAllByRole('img').map((page) => page.getAttribute('aria-label'))).toEqual(['Page 1 of 2', 'Page 2 of 2']);
    expect(new TextDecoder().decode(openPdf.mock.calls[0]?.[0])).toBe('%PDF');
    expect(readWorkspaceFile).not.toHaveBeenCalled();
    expect(screen.queryByRole('alert')).not.toBeInTheDocument();
  });

  it('keeps a canvas only for the pages near the visible area', async () => {
    const [first, second] = [pageOf(), pageOf()];
    openPdf.mockResolvedValue({ pageCount: 2, pages: [first.page, second.page] });
    render(<Page />);
    await screen.findByText('2 pages');
    expect(first.render).not.toHaveBeenCalled();

    await setNear('Page 1 of 2', true);
    const canvas = canvasIn('Page 1 of 2');
    expect(canvas).toHaveProperty('width', PANEL_WIDTH);
    expect(second.render).not.toHaveBeenCalled();

    await setNear('Page 1 of 2', false);
    expect(canvasIn('Page 1 of 2')).toBeNull();
    expect(canvas).toHaveProperty('width', 0);
    expect(first.cleanup).toHaveBeenCalled();
  });

  it('draws one page at a time and cleans it up before the next', async () => {
    let finish = () => {};
    const first = pageOf(200, 300, () => new Promise((resolve) => { finish = resolve; }));
    const [second, third] = [pageOf(), pageOf()];
    openPdf.mockResolvedValue({ pageCount: 3, pages: [first.page, second.page, third.page] });
    render(<Page />);
    await screen.findByText('3 pages');
    for (const n of [1, 2, 3]) await setNear(`Page ${n} of 3`, true);
    expect(first.render).toHaveBeenCalled();
    expect(second.render).not.toHaveBeenCalled();

    // Scrolled past before its turn.
    await setNear('Page 2 of 3', false);
    await act(async () => finish());
    expect(canvasIn('Page 1 of 3')).not.toBeNull();
    expect(second.render).not.toHaveBeenCalled();
    expect(canvasIn('Page 3 of 3')).not.toBeNull();
    expect(first.cleanup.mock.invocationCallOrder[0]).toBeLessThan(third.render.mock.invocationCallOrder[0] ?? 0);
  });

  it('finishes a started drawing before it draws the page at a new width, and shows only the new one', async () => {
    const finish: (() => void)[] = [];
    const only = pageOf(200, 300, () => new Promise((resolve) => { finish.push(resolve); }));
    openPdf.mockResolvedValue({ pageCount: 1, pages: [only.page] });
    render(<Page />);
    await screen.findByText('1 page');
    await setNear('Page 1 of 1', true);
    for (const width of [500, 600]) await act(async () => resizePanel(width));
    expect(only.render).toHaveBeenCalledTimes(1);

    await act(async () => finish[0]?.());
    expect(canvasIn('Page 1 of 1')).toBeNull();
    expect(only.render.mock.calls[0]?.[0].canvas.width).toBe(0);
    expect(only.cleanup.mock.invocationCallOrder[0]).toBeLessThan(only.render.mock.invocationCallOrder[1] ?? 0);

    await act(async () => finish[1]?.());
    expect(canvasIn('Page 1 of 1')).toHaveProperty('width', 600);
    expect(only.render).toHaveBeenCalledTimes(2);
  });

  it('zooms in, out and back to the width, drawing the page again at each size', async () => {
    openPdf.mockResolvedValue({ pageCount: 1, pages: [pageOf().page] });
    render(<Page />);
    await screen.findByText('1 page');
    await setNear('Page 1 of 1', true);
    const zoom = within(screen.getByRole('group', { name: 'Zoom' }));

    await userEvent.click(zoom.getByRole('button', { name: 'Zoom in' }));
    expect(canvasIn('Page 1 of 1')).toHaveProperty('width', PANEL_WIDTH * 1.25);
    await userEvent.click(zoom.getByRole('button', { name: '125%, fit to width' }));
    expect(canvasIn('Page 1 of 1')).toHaveProperty('width', PANEL_WIDTH);
    await userEvent.click(zoom.getByRole('button', { name: 'Zoom out' }));
    await userEvent.click(zoom.getByRole('button', { name: 'Zoom out' }));
    expect(canvasIn('Page 1 of 1')).toHaveProperty('width', PANEL_WIDTH * 0.5);
    expect(zoom.getByRole('button', { name: 'Zoom out' })).toBeDisabled();
  });

  describe('keeps the middle of the visible area in place', () => {
    const zoomIn = () => userEvent.click(screen.getByRole('button', { name: 'Zoom in' }));
    const zoomOut = () => userEvent.click(screen.getByRole('button', { name: 'Zoom out' }));

    // Ten pages, each 1.5 times as high as wide with a gap of 0.02 widths:
    // 15.18 widths in all. As in a browser, the scroll position is limited to
    // what the pages' present size allows, also when they shrink under it.
    // A horizontal scrollbar takes `scrollbar` pixels while the pages are wider
    // than the panel.
    const showPages = async (size: { width: number; height: number }, scrollbar = 0) => {
      openPdf.mockResolvedValue({ pageCount: 10, pages: Array.from({ length: 10 }, () => pageOf().page) });
      render(<Page />);
      const firstPage = (await screen.findByRole('img', { name: 'Page 1 of 10' })).parentElement;
      const pageWidth = () => parseFloat(firstPage?.style.width ?? '');
      const scroller = screen.getByRole('region', { name: 'PDF pages' });
      const position = (max: () => number) => {
        let value = 0;
        const limit = (wanted: number) => Math.max(0, Math.min(wanted, max()));
        return { get: () => (value = limit(value)), set: (wanted: number) => { value = limit(wanted); } };
      };
      Object.defineProperties(scroller, {
        clientWidth: { get: () => size.width },
        offsetHeight: { get: () => size.height },
        clientHeight: { get: () => size.height - (pageWidth() > size.width ? scrollbar : 0) },
        scrollLeft: position(() => pageWidth() - size.width),
        scrollTop: position(() => pageWidth() * 15.18 - scroller.clientHeight),
      });
      const scrollTo = (left: number, top: number) => {
        scroller.scrollLeft = left;
        scroller.scrollTop = top;
        fireEvent.scroll(scroller);
      };
      const resize = (next: { width: number; height: number }) => act(async () => {
        size = next;
        resizePanel(next.width);
      });
      act(() => resizePanel(size.width));
      return { scroller, scrollTo, resize };
    };

    it('when zooming in', async () => {
      const { scroller, scrollTo } = await showPages({ width: 400, height: 200 });
      scrollTo(0, 1000);
      await zoomIn();
      // The middle was at 200, 1100; at 125% it is at 250, 1375.
      expect([scroller.scrollLeft, scroller.scrollTop]).toEqual([50, 1275]);
    });

    it('when zooming out on the last page, step by step', async () => {
      const { scroller, scrollTo } = await showPages({ width: 400, height: 200 });
      scrollTo(0, 5600);
      await zoomOut();
      // The middle was at 5700; at 75% it is at 4275.
      expect(scroller.scrollTop).toBeCloseTo(4175);
      await zoomOut();
      expect(scroller.scrollTop).toBeCloseTo(2750);
      // The browser reports the new positions later.
      fireEvent.scroll(scroller);
      await zoomIn();
      expect(scroller.scrollTop).toBeCloseTo(4175);
    });

    it('when the panel gets narrower on the last page', async () => {
      const { scroller, scrollTo, resize } = await showPages({ width: 400, height: 200 });
      await zoomIn();
      scrollTo(80, 7000);
      await resize({ width: 300, height: 200 });
      // The pages went from 500 to 375 wide: the middle from 280, 7100 to 210, 5325.
      expect(scroller.scrollTop).toBeCloseTo(5225);
      expect(scroller.scrollLeft).toBeCloseTo(60);
    });

    it('when the panel gets narrower in steps and scrollbars take space', async () => {
      const { scroller, scrollTo, resize } = await showPages({ width: 400, height: 200 }, 20);
      scrollTo(0, 3000);
      // The scrollbar shows at each step until the pages follow.
      for (const width of [380, 360, 340, 320, 300]) await resize({ width, height: 200 });
      // The middle was at 3100; at 300 wide it is at 2325.
      expect(scroller.scrollTop).toBeCloseTo(2225);

      // Zoomed in, the scrollbar stays.
      await zoomIn();
      for (const width of [280, 260, 240]) await resize({ width, height: 200 });
      // The pages are 300 wide again.
      expect(scroller.scrollTop).toBeCloseTo(2225);
    });

    it('after the panel changed height only', async () => {
      const { scroller, scrollTo, resize } = await showPages({ width: 400, height: 200 });
      scrollTo(0, 1000);
      await resize({ width: 400, height: 600 });
      await zoomOut();
      // The middle was at 1300; at 75% it is at 975.
      expect(scroller.scrollTop).toBeCloseTo(675);
    });

    it('from the very start and to the very end', async () => {
      const { scroller, scrollTo } = await showPages({ width: 400, height: 200 });
      await zoomOut();
      expect(scroller.scrollTop).toBe(0);
      await zoomIn();
      scrollTo(0, 1e6);
      await zoomOut();
      expect(scroller.scrollTop).toBeCloseTo(300 * 15.18 - 200);
    });
  });

  it('caps the canvas of a huge page', async () => {
    openPdf.mockResolvedValue({ pageCount: 2, pages: [pageOf(10, 14_400).page, pageOf(14_400, 14_400).page] });
    render(<Page />);
    await screen.findByText('2 pages');
    for (let i = 0; i < 5; i += 1) await userEvent.click(screen.getByRole('button', { name: 'Zoom in' }));
    for (const name of ['Page 1 of 2', 'Page 2 of 2']) {
      await setNear(name, true);
      const { width = 0, height = 0 } = canvasIn(name) ?? {};
      expect(width * height).toBeGreaterThan(0);
      expect(width * height).toBeLessThanOrEqual(16 * 1024 * 1024);
      expect(Math.max(width, height)).toBeLessThanOrEqual(16_384);
    }
  });

  it('says which page is broken and still shows the others', async () => {
    const failing = pageOf(200, 300, () => Promise.reject(new Error('bad stream')));
    const throwing = pageOf(200, 300, () => { throw new Error('no canvas'); });
    openPdf.mockResolvedValue({ pageCount: 4, pages: [null, failing.page, throwing.page, pageOf().page] });
    render(<Page />);
    await screen.findByText('4 pages');
    for (const n of [2, 3, 4]) await setNear(`Page ${n} of 4`, true);

    for (const n of [1, 2, 3]) expect(screen.getByText(`Page ${n} of 4 can’t be shown.`)).toBeInTheDocument();
    expect(canvasIn('Page 4 of 4')).not.toBeNull();
  });

  it('says when content or pages are left out', async () => {
    openPdf.mockImplementation(async (_bytes, { onMissingData }) => {
      onMissingData();
      return { pageCount: 1500, pages: [pageOf().page] };
    });
    render(<Page />);

    const notice = await screen.findByText(/use a format the preview can’t show/);
    expect(notice.closest('[role=status]')).toHaveTextContent('Only the first 1 of 1500 pages are shown.');
  });

  it('shows the size limit without opening the file', async () => {
    readBytes.mockRejectedValue('/ws/out/report.pdf is too large to inline (more than 10000000 bytes)');
    render(<Page />);

    expect(await screen.findByRole('alert')).toHaveTextContent('This PDF can’t be shown here. /ws/out/report.pdf is too large');
    expect(openPdf).not.toHaveBeenCalled();
  });

  it('refuses to hand a program renamed to .pdf to the system from the error screen', async () => {
    openPdf.mockRejectedValue(Object.assign(new Error('Invalid PDF structure.'), { name: 'InvalidPDFException' }));
    const refusal = 'CLAI does not open programs, scripts, installers or shortcuts: out/report.pdf';
    openWorkspaceArtifact.mockRejectedValue(refusal);
    render(<Page />);
    expect(await screen.findByRole('alert')).toHaveTextContent('This file is damaged or is not a PDF.');

    await userEvent.click(screen.getByRole('button', { name: 'Open with the system app' }));
    expect(openWorkspaceArtifact.mock.calls).toEqual([['ws-1', 'out/report.pdf', 'manual']]);
    // The unchecked route.
    expect(openWorkspacePath).not.toHaveBeenCalled();
    expect(screen.getByText(refusal)).toBeInTheDocument();
  });

  it.each([
    { state: 'reading the file', shown: 'Loading PDF…', set: () => readBytes.mockReturnValue(new Promise(() => {})) },
    { state: 'showing every page', shown: '1 page', set: () => openPdf.mockResolvedValue({ pageCount: 1, pages: [pageOf().page] }) },
    {
      state: 'showing pages with content left out',
      shown: /use a format the preview can’t show/,
      set: () => openPdf.mockImplementation(async (_bytes, { onMissingData }) => {
        onMissingData();
        return { pageCount: 1, pages: [pageOf().page] };
      }),
    },
    {
      state: 'showing only the first pages',
      shown: 'Only the first 1 of 1500 pages are shown.',
      set: () => openPdf.mockResolvedValue({ pageCount: 1500, pages: [pageOf().page] }),
    },
    { state: 'refusing a file it cannot read', shown: /is too large to inline/, set: () => readBytes.mockRejectedValue('report.pdf is too large to inline') },
    {
      state: 'refusing a damaged file',
      shown: /This file is damaged/,
      set: () => openPdf.mockRejectedValue(Object.assign(new Error('Invalid PDF structure.'), { name: 'InvalidPDFException' })),
    },
    { state: 'unable to start', shown: /The PDF viewer didn’t start/, set: () => openPdf.mockRejectedValue(new Error('The PDF worker did not start')) },
  ])('can be opened in the default app from the header while $state', async ({ shown, set }) => {
    set();
    openWorkspaceArtifact.mockResolvedValue('opened');
    render(<Page />);
    await screen.findByText(shown);

    const button = screen.getByRole('button', { name: 'Open in default app' });
    expect(button).toBeEnabled();
    await userEvent.click(button);
    expect(openWorkspaceArtifact.mock.calls).toEqual([['ws-1', 'out/report.pdf', 'manual']]);
    expect(screen.getByText(shown)).toBeInTheDocument();
  });

  it('offers no unchecked way to open a PDF: "Open in editor" can be the system app', async () => {
    openPdf.mockResolvedValue({ pageCount: 1, pages: [pageOf().page] });
    readWorkspaceFile.mockResolvedValue({ content: 'notes', viewer: 'text' } as never);
    const { rerender } = render(<Page />);
    await screen.findByText('1 page');
    expect(screen.queryByRole('button', { name: 'Open in editor' })).not.toBeInTheDocument();
    for (const button of screen.getAllByRole('button', { name: /^open/i })) await userEvent.click(button);
    expect(openWorkspaceArtifact).toHaveBeenCalled();
    expect(openWorkspacePath).not.toHaveBeenCalled();

    // By name alone: a chat link carries no viewer.
    rerender(<Page entry={{ ...pdfEntry, path: 'out/B.PDF', viewer: 'text' }} />);
    expect(screen.queryByRole('button', { name: 'Open in editor' })).not.toBeInTheDocument();

    rerender(<Page entry={{ ...pdfEntry, path: 'notes.txt', viewer: 'text' }} />);
    expect(screen.getByRole('button', { name: 'Open in editor' })).toBeInTheDocument();
    expect(await screen.findByText('notes')).toBeInTheDocument();
  });

  it('stops the document when the preview closes', async () => {
    openPdf.mockResolvedValue({ pageCount: 1, pages: [pageOf().page] });
    const { unmount } = render(<Page />);
    await screen.findByText('1 page');
    const signal = openPdf.mock.calls[0]?.[1].signal;
    expect(signal?.aborted).toBe(false);
    unmount();
    expect(signal?.aborted).toBe(true);
  });

  describe('text over the pages', () => {
    const itemsOf = (...strings: string[]) => strings.map((str) => ({
      str, dir: 'ltr', width: 50, height: 10, transform: [10, 0, 0, 10, 20, 200], fontName: 'f1', hasEOL: false,
    }));
    const chunkOf = (items: unknown[]) => ({ items, styles: { f1: { fontFamily: 'sans-serif' } }, lang: null });

    // A page whose text arrives when the test sends it. It has no
    // getTextContent: layers made from that are never freed in WebKit.
    const textPage = (draw?: () => Promise<void>) => {
      const { page } = pageOf(200, 300, draw);
      const readers: ReadableStreamDefaultController[] = [];
      // Like a worker that was killed, it never confirms.
      const cancelled = vi.fn(() => new Promise<void>(() => {}));
      const streamTextContent = vi.fn(() => new ReadableStream({
        start: (controller) => { readers.push(controller); },
        cancel: cancelled,
      }));
      Object.assign(page, {
        streamTextContent,
        userUnit: 2,
        getViewport: ({ scale }: { scale: number }) => ({
          width: 200 * scale, height: 300 * scale, scale, rotation: 0,
          rawDims: { pageWidth: 100, pageHeight: 150, pageX: 0, pageY: 0 },
        }),
      });
      const sendPart = (...chunks: unknown[][]) => act(async () => {
        for (const items of chunks) readers.at(-1)?.enqueue(chunkOf(items));
        // The library loads on first use, and streams take several turns.
        await new Promise((resolve) => setTimeout(resolve, 20));
      });
      const send = async (...chunks: unknown[][]) => {
        const sent = sendPart(...chunks);
        readers.at(-1)?.close();
        await sent;
      };
      return { page, streamTextContent, cancelled, send, sendPart };
    };
    const layers = () => [...(screen.getByRole('region', { name: 'PDF pages' })
      .querySelectorAll<HTMLElement>('[data-main-rotation]'))];
    const showNearPage = async () => {
      const text = textPage();
      openPdf.mockResolvedValue({ pageCount: 1, pages: [text.page] });
      render(<Page />);
      await screen.findByText('1 page');
      await setNear('Page 1 of 1', true);
      await waitFor(() => expect(text.streamTextContent).toHaveBeenCalled());
      return text;
    };

    beforeEach(() => {
      URL.createObjectURL = vi.fn(() => 'blob:worker');
      // pdf.js measures the text with it; jsdom has none.
      vi.spyOn(HTMLCanvasElement.prototype, 'getContext').mockImplementation(function (this: HTMLCanvasElement) {
        return { canvas: this, measureText: () => ({ width: 40, fontBoundingBoxAscent: 8, fontBoundingBoxDescent: 2 }) } as never;
      });
    });
    afterEach(() => vi.restoreAllMocks());

    it('puts the document’s strings on the page as text, never as HTML', async () => {
      const { send } = await showNearPage();
      const hostile = '<img src=x onerror=alert(1)><a href="https://evil.test">click</a>';
      await send(itemsOf(hostile, 'e\0ective'));

      const [layer] = layers();
      expect(layer).toHaveTextContent(`${hostile}eective`);
      expect(new Set([...(layer?.querySelectorAll('*') ?? [])].map(({ tagName }) => tagName))).toEqual(new Set(['SPAN']));
      // The Quote button names the file by this.
      expect(layer?.closest('[data-quote-source]')).toHaveAttribute('data-quote-source', 'out/report.pdf');
      expect(screen.getByText('1 page').closest('[data-quote-source]')).toBeNull();
    });

    it('has text only while the page is near, and one layer after it returns', async () => {
      const { send } = await showNearPage();
      await send(itemsOf('first'));
      expect(layers()).toHaveLength(1);

      await setNear('Page 1 of 1', false);
      expect(layers()).toEqual([]);

      await setNear('Page 1 of 1', true);
      await waitFor(() => expect(canvasIn('Page 1 of 1')).not.toBeNull());
      await send(itemsOf('second'));
      expect(layers().map(({ textContent }) => textContent)).toEqual(['second']);
    });

    it.each([
      { when: 'the page is scrolled away', leave: () => setNear('Page 1 of 1', false) },
      { when: 'the preview closes', leave: async () => cleanup() },
    ])('stops reading the text and lets go of it when $when', async ({ leave }) => {
      const { TextLayer } = await import('pdfjs-dist/legacy/build/pdf.mjs');
      const { sendPart, cancelled } = await showNearPage();
      await sendPart(itemsOf('part'));
      const measuringCanvas = () => document.querySelector('body > canvas');
      expect(measuringCanvas()).not.toBeNull();

      await leave();
      await waitFor(() => expect(cancelled).toHaveBeenCalled());
      expect(document.querySelector('[data-main-rotation]')).toBeNull();
      // pdf.js removes this canvas only when it holds no unfinished layer.
      TextLayer.cleanup();
      expect(measuringCanvas()).toBeNull();
    });

    it('reads no text for a page scrolled away while it was drawn', async () => {
      let finish = () => {};
      const { page, streamTextContent, sendPart } = textPage(() => new Promise((resolve) => { finish = resolve; }));
      openPdf.mockResolvedValue({ pageCount: 1, pages: [page] });
      render(<Page />);
      await screen.findByText('1 page');
      await setNear('Page 1 of 1', true);
      await setNear('Page 1 of 1', false);
      finish();
      await sendPart();
      expect(streamTextContent).not.toHaveBeenCalled();
    });

    it('draws the next page while the text of this one is still being read', async () => {
      const [first, second] = [textPage(), pageOf()];
      openPdf.mockResolvedValue({ pageCount: 2, pages: [first.page, second.page] });
      render(<Page />);
      await screen.findByText('2 pages');
      await setNear('Page 1 of 2', true);
      await waitFor(() => expect(first.streamTextContent).toHaveBeenCalled());
      await setNear('Page 2 of 2', true);
      expect(canvasIn('Page 2 of 2')).not.toBeNull();
    });

    it('keeps the text, scaled with the page, when the width changes', async () => {
      const { send, streamTextContent } = await showNearPage();
      await send(itemsOf('words'));
      const [layer] = layers();
      const scaleOf = () => layer?.closest<HTMLElement>('[style*="--total-scale-factor"]')?.style.getPropertyValue('--total-scale-factor');
      expect(scaleOf()).toBe('4');
      await userEvent.click(screen.getByRole('button', { name: 'Zoom in' }));
      expect(layers()).toEqual([layer]);
      expect(scaleOf()).toBe('5');
      expect(streamTextContent).toHaveBeenCalledTimes(1);
    });

    it.each([
      { extra: 0, shown: 1 },
      { extra: 1, shown: 0 },
    ])('with $extra items over the limit, shows the page and $shown text layers', async ({ extra, shown }) => {
      const { send } = await showNearPage();
      const half = pdfDocument.MAX_TEXT_ITEMS / 2;
      await send(itemsOf(...Array<string>(half).fill('a')), itemsOf(...Array<string>(half + extra).fill('b')));
      await waitFor(() => expect(layers()).toHaveLength(shown));
      expect(canvasIn('Page 1 of 1')).not.toBeNull();
      expect(screen.queryByText(/can’t be shown/)).not.toBeInTheDocument();
    });

    it('clears the selection when a blank part is pressed, but not on text or with another button', async () => {
      const { send } = await showNearPage();
      await send(itemsOf('words'));
      const words = screen.getByText('words');
      const blank = screen.getByRole('img', { name: 'Page 1 of 1' });
      document.getSelection()?.selectAllChildren(words);

      fireEvent.mouseDown(words);
      fireEvent.mouseDown(blank, { button: 2 });
      expect(document.getSelection()?.toString()).toBe('words');
      fireEvent.mouseDown(blank);
      expect(document.getSelection()?.toString()).toBe('');
    });
  });
});
