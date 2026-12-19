import { beforeEach, describe, expect, it, vi } from 'vitest';
import { act, renderHook, waitFor } from '@testing-library/react';
import * as workspaceClient from '../workspace/client';
import { useChatFileActivation } from './useChatFileActivation';

vi.mock('../workspace/client', () => ({
  openWorkspaceArtifact: vi.fn(),
}));

const openWorkspaceArtifact = vi.mocked(workspaceClient.openWorkspaceArtifact);

const setup = (workspaceId = 'ws-1') => {
  const openPreview = vi.fn();
  const onError = vi.fn();
  const onOpenFailed = vi.fn();
  const refreshPreview = vi.fn();
  // Stand in for the page's view state, where replacing the view is the user
  // navigating, and for the preview on screen, which the page may replace in
  // place without the user moving on.
  let view: object = {};
  let preview: object = {};
  const currentView = () => view;
  const currentPreview = () => preview;
  const hook = renderHook(
    (props: { workspaceId: string }) =>
      useChatFileActivation({
        ...props,
        openPreview,
        onError,
        refreshPreview,
        onOpenFailed,
        currentView,
        currentPreview,
      }),
    { initialProps: { workspaceId } },
  );
  const navigate = () => {
    view = {};
    preview = {};
  };
  const replacePreview = () => {
    preview = {};
  };
  return {
    ...hook,
    openPreview,
    onError,
    refreshPreview,
    onOpenFailed,
    navigate,
    replacePreview,
    currentView,
    currentPreview,
  };
};

// A link as the chat renders it: the resolved path and the target as written.
const link = (path: string, line?: number, href = line ? `${path}:${line}` : path) => ({ path, line, href });

// An open whose answer the test releases.
const deferredOpen = () => {
  let answer: (value: 'preview' | 'opened') => void = () => {};
  openWorkspaceArtifact.mockImplementationOnce(() => new Promise((resolve) => { answer = resolve; }));
  return (value: 'preview' | 'opened') => act(async () => answer(value));
};

// An open the test settles by hand, with any answer or a rejection.
const heldOpen = () => {
  let settle: { resolve: (value: unknown) => void; reject: (reason: unknown) => void } = {
    resolve: () => {},
    reject: () => {},
  };
  openWorkspaceArtifact.mockImplementationOnce(
    () => new Promise((resolve, reject) => { settle = { resolve: resolve as (value: unknown) => void, reject }; }),
  );
  return {
    reject: (reason: unknown) => act(async () => settle.reject(reason)),
    resolve: (value: unknown) => act(async () => settle.resolve(value)),
  };
};

// Settles every pending promise chain the handler started.
const flush = () => act(async () => {});

describe('useChatFileActivation', () => {
  beforeEach(() => {
    openWorkspaceArtifact.mockReset();
  });

  it('previews a supported file at the linked line', async () => {
    openWorkspaceArtifact.mockResolvedValue('preview');
    const { result, openPreview, onError, currentView } = setup();

    result.current(link('src/main.rs', 42));

    // The answer names the view it was asked from, for the page to check
    // again when the change applies.
    await waitFor(() => expect(openPreview).toHaveBeenCalledWith('src/main.rs', 42, { view: currentView() }));
    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(1);
    expect(openWorkspaceArtifact).toHaveBeenCalledWith('ws-1', 'src/main.rs', 'chat');
    expect(onError).not.toHaveBeenCalled();
  });

  it.each([
    ['a PNG with spaces and an upper-case extension', 'plots/Q3 Revenue.PNG'],
    ['a file of unknown type', 'exports/model.weights'],
  ])('leaves the panel alone after opening %s in the default app', async (_label, path) => {
    openWorkspaceArtifact.mockResolvedValue('opened');
    const { result, openPreview, onError } = setup();

    result.current(link(path));
    await flush();

    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(1);
    expect(openWorkspaceArtifact).toHaveBeenCalledWith('ws-1', path, 'chat');
    expect(openPreview).not.toHaveBeenCalled();
    expect(onError).not.toHaveBeenCalled();
  });

  it.each([
    ['a refusal string', 'Refusing to open launchable file: setup.sh', 'Refusing to open launchable file: setup.sh'],
    ['an Error', new Error('File not found: gone.png'), 'File not found: gone.png'],
    ['an empty rejection', undefined, 'Failed to open plot.png.'],
  ])('reports %s and does not fall back to the preview', async (_label, rejection, message) => {
    openWorkspaceArtifact.mockRejectedValue(rejection);
    const { result, openPreview, onError } = setup();

    result.current(link('plot.png', 3));

    await waitFor(() => expect(onError).toHaveBeenCalledWith(message));
    expect(onError).toHaveBeenCalledTimes(1);
    expect(openPreview).not.toHaveBeenCalled();
  });

  it('reports an unexpected response instead of guessing', async () => {
    openWorkspaceArtifact.mockResolvedValue('launched' as never);
    const { result, openPreview, onError } = setup();

    result.current(link('plot.png'));

    await waitFor(() => expect(onError).toHaveBeenCalledWith('Unexpected response while opening plot.png.'));
    expect(openPreview).not.toHaveBeenCalled();
  });

  it('keeps memory links on the preview route without asking the backend', () => {
    const { result, openPreview } = setup();

    result.current(link('.clai/memory/notes.md', 7));

    expect(openPreview).toHaveBeenCalledWith('.clai/memory/notes.md', 7);
    expect(openWorkspaceArtifact).not.toHaveBeenCalled();
  });

  it.each([
    ['a plain parent reference', '../plot.png'],
    ['an encoded parent reference', '%2E%2E/plot.png'],
    ['an encoded separator', '..%2Fplot.png'],
    ['a backslash', '..\\plot.png'],
    ['a reference inside the workspace', 'reports/../plot.png'],
    ['a line reference', '../plot.png:12'],
    ['an encoded separator before a line', 'plots%2F%2E%2E:12'],
    ['leading encoded whitespace', '%20../plot.png'],
    ['leading encoded whitespace and a line', '%20../plot.png:12'],
    ['a leading encoded tab before an encoded separator', '%09..%2Fplot.png'],
    ['a leading encoded no-break space', '%C2%A0../plot.png'],
    ['trailing encoded whitespace', 'plots/..%20'],
    ['trailing encoded whitespace and a line', 'plots/..%20:12'],
    ['whitespace inside a component', 'plots/%20..%20/plot.png'],
    ['a query after the reference', '%20../plot.png?v=2'],
  ])('refuses %s before asking the backend', async (_label, href) => {
    const { result, openPreview, onError } = setup();

    result.current({ path: 'plot.png', href });
    await flush();

    expect(openWorkspaceArtifact).not.toHaveBeenCalled();
    expect(openPreview).not.toHaveBeenCalled();
    expect(onError).toHaveBeenCalledWith(`Not opening ${href}: links from chat cannot use "..".`);
  });

  it.each([
    ['a trailing separator', 'plot.png/'],
    ['a trailing . component', 'plot.png/.'],
    ['an encoded trailing separator', 'plot.png%2F'],
    ['an encoded separator and .', 'plot.png%2F%2E'],
    ['an encoded backslash', 'plot.png%5C'],
    ['a trailing separator and a line', 'plot.png/:3'],
    ['a trailing . component and a line', 'plot.png/.:3'],
    ['an encoded . and a line', 'plot.png/%2E:3'],
    ['a trailing encoded space component', 'plot.png/%20'],
    ['a query after the separator', 'plot.png/?v=2'],
    ['a leading / outside the folder', '/reports/plot.png/'],
  ])('refuses a target ending as a folder, %s, before asking the backend', async (_label, href) => {
    const { result, openPreview, onError } = setup();

    result.current({ path: 'plot.png', href, absolute: href.startsWith('/') ? 'outside' : undefined });
    await flush();

    expect(openWorkspaceArtifact).not.toHaveBeenCalled();
    expect(openPreview).not.toHaveBeenCalled();
    expect(onError).toHaveBeenCalledTimes(1);
    expect(onError).toHaveBeenCalledWith(`Not opening ${href}: links from chat must name a file, not a folder.`);
  });

  it.each([
    ['an absolute target inside the workspace', '/home/user/ws/plots/q3.png'],
    ['an inner . component', 'plots/./q3.png'],
    ['an inner doubled separator', 'plots//q3.png'],
    ['a name with dots', 'plots/q3..final.png'],
    ['a component starting with dots', 'plots/..q3.png'],
  ])('still opens %s', async (_label, href) => {
    openWorkspaceArtifact.mockResolvedValue('opened');
    const { result, onError } = setup();

    result.current({ path: 'plots/q3.png', href });
    await flush();

    expect(openWorkspaceArtifact).toHaveBeenCalledWith('ws-1', 'plots/q3.png', 'chat');
    expect(onError).not.toHaveBeenCalled();
  });

  describe('a leading / not matched to the workspace folder', () => {
    it('is refused while the folder is still unknown', async () => {
      const { result, openPreview, onError } = setup();
      const href = '/home/user/ws/reports/q3.pdf';

      result.current({ path: 'home/user/ws/reports/q3.pdf', href, absolute: 'unresolved' });
      await flush();

      expect(onError).toHaveBeenCalledTimes(1);
      expect(onError).toHaveBeenCalledWith(
        `Not opening ${href} yet: the workspace folder is still loading. Try again in a moment.`,
      );
      expect(openWorkspaceArtifact).not.toHaveBeenCalled();
      expect(openPreview).not.toHaveBeenCalled();
    });

    it('previews outside the known folder, at its line, and never asks for the OS', async () => {
      const { result, openPreview, onError } = setup();

      result.current({ path: 'tmp/out.png', line: 4, href: '/tmp/out.png:4', absolute: 'outside' });
      await flush();

      expect(openPreview).toHaveBeenCalledTimes(1);
      expect(openPreview).toHaveBeenCalledWith('tmp/out.png', 4);
      expect(openWorkspaceArtifact).not.toHaveBeenCalled();
      expect(onError).not.toHaveBeenCalled();
    });

    it('is refused for a parent reference first', async () => {
      const { result, openPreview, onError } = setup();

      result.current({ path: 'plot.png', href: '/tmp/../plot.png', absolute: 'outside' });
      await flush();

      expect(onError).toHaveBeenCalledWith('Not opening /tmp/../plot.png: links from chat cannot use "..".');
      expect(openPreview).not.toHaveBeenCalled();
      expect(openWorkspaceArtifact).not.toHaveBeenCalled();
    });

    it('drops the late preview answer of an earlier link', async () => {
      const answer = deferredOpen();
      const { result, openPreview } = setup();

      result.current(link('notes/first.md'));
      result.current({ path: 'tmp/out.png', href: '/tmp/out.png', absolute: 'outside' });
      await answer('preview');

      expect(openPreview.mock.calls).toEqual([['tmp/out.png', undefined]]);
    });
  });

  it('opens a file once when it is activated again before the first open settles', async () => {
    const answer = deferredOpen();
    const { result } = setup();

    result.current(link('plot.png'));
    result.current(link('plot.png'));
    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(1);

    await answer('opened');
    openWorkspaceArtifact.mockResolvedValue('opened');
    result.current(link('plot.png'));
    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(2);
  });

  it('allows another open after a failed one', async () => {
    openWorkspaceArtifact.mockRejectedValueOnce('No application is associated with this file');
    openWorkspaceArtifact.mockResolvedValueOnce('opened');
    const { result, onError } = setup();

    result.current(link('plot.png'));
    await waitFor(() => expect(onError).toHaveBeenCalledTimes(1));
    result.current(link('plot.png'));
    await flush();

    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(2);
  });

  describe('a late preview answer', () => {
    it('is dropped once a newer link previewed', async () => {
      const answerFirst = deferredOpen();
      openWorkspaceArtifact.mockResolvedValueOnce('preview');
      const { result, openPreview, refreshPreview, navigate, currentView } = setup();
      openPreview.mockImplementation(navigate);
      const asked = { view: currentView() };

      result.current(link('notes/first.md'));
      result.current(link('notes/second.md', 4));
      await flush();
      expect(openPreview.mock.calls).toEqual([['notes/second.md', 4, asked]]);

      await answerFirst('preview');

      expect(openPreview.mock.calls).toEqual([['notes/second.md', 4, asked]]);
      expect(refreshPreview).not.toHaveBeenCalled();
    });

    it.each([
      ['opened in the default app', (answerNewer: ReturnType<typeof deferredOpen>) => answerNewer('opened')],
      ['has not answered', async () => {}],
    ])(
      'only offers a refresh of what the view shows once a newer link %s',
      async (_label, settleNewer) => {
        const answerFirst = deferredOpen();
        const answerNewer = deferredOpen();
        const { result, openPreview, refreshPreview, currentPreview } = setup();

        result.current(link('notes/first.md', 3));
        const asked = currentPreview();
        result.current(link('plots/q3.png'));
        await settleNewer(answerNewer);
        await answerFirst('preview');

        expect(openPreview).not.toHaveBeenCalled();
        expect(refreshPreview.mock.calls).toEqual([['notes/first.md', 3, asked]]);
      }
    );

    it('names the preview shown at each activation, after the page refreshed it in place', async () => {
      const { result, refreshPreview, onOpenFailed, onError, openPreview, replacePreview, currentPreview } = setup();
      const shown: unknown[] = [];

      for (let cycle = 0; cycle < 2; cycle += 1) {
        const answerNotes = deferredOpen();
        openWorkspaceArtifact.mockResolvedValueOnce('opened');
        result.current(link('notes.md', 2));
        shown.push(currentPreview());
        result.current(link('plot.png'));
        await flush();
        await answerNotes('preview');
        // The page refreshed the preview: the view is the user's, unchanged.
        replacePreview();
      }
      const failing = heldOpen();
      result.current(link('notes.md'));
      shown.push(currentPreview());
      await failing.reject('File not found: notes.md');

      expect(new Set(shown).size).toBe(3);
      expect(refreshPreview.mock.calls).toEqual([
        ['notes.md', 2, shown[0]],
        ['notes.md', 2, shown[1]],
      ]);
      expect(onOpenFailed.mock.calls).toEqual([['notes.md', shown[2]]]);
      expect(onError.mock.calls).toEqual([['File not found: notes.md']]);
      expect(openPreview).not.toHaveBeenCalled();
    });

    it('offers no refresh once the page left the workspace and came back', async () => {
      const answerFirst = deferredOpen();
      openWorkspaceArtifact.mockResolvedValueOnce('opened');
      const { result, rerender, openPreview, refreshPreview } = setup('ws-1');

      result.current(link('notes/first.md'));
      rerender({ workspaceId: 'ws-2' });
      result.current(link('plots/q3.png'));
      rerender({ workspaceId: 'ws-1' });
      await answerFirst('preview');

      expect(openPreview).not.toHaveBeenCalled();
      expect(refreshPreview).not.toHaveBeenCalled();
    });

    it('is dropped once the user navigated elsewhere, even when newer links followed', async () => {
      for (const newer of [false, true]) {
        const answer = deferredOpen();
        const { result, openPreview, refreshPreview, navigate, unmount } = setup();

        result.current(link('notes/first.md'));
        if (newer) result.current(link('../plot.png'));
        navigate();
        await answer('preview');

        expect(openPreview).not.toHaveBeenCalled();
        expect(refreshPreview).not.toHaveBeenCalled();
        unmount();
      }
    });

    it.each([
      ['shows another workspace', ['ws-2']],
      ['left the workspace and came back', ['ws-2', 'ws-1']],
    ])('is dropped once the page %s', async (_label, switches) => {
      const answer = deferredOpen();
      const { result, rerender, openPreview } = setup('ws-1');

      result.current(link('notes/first.md'));
      for (const workspaceId of switches) rerender({ workspaceId });
      await answer('preview');

      expect(openPreview).not.toHaveBeenCalled();
    });

    it('serves the file activated again while its open was pending, at the newer line', async () => {
      const answerFirst = deferredOpen();
      openWorkspaceArtifact.mockResolvedValueOnce('opened');
      const { result, openPreview, currentView } = setup();

      result.current(link('src/main.rs', 10));
      result.current(link('plots/q3.png'));
      await flush();
      result.current(link('src/main.rs', 42));
      await answerFirst('preview');

      expect(openWorkspaceArtifact).toHaveBeenCalledTimes(2);
      expect(openPreview.mock.calls).toEqual([['src/main.rs', 42, { view: currentView() }]]);
    });

    it('still reports a failure', async () => {
      let fail: (reason: string) => void = () => {};
      openWorkspaceArtifact.mockImplementationOnce(() => new Promise((_resolve, reject) => { fail = reject; }));
      const { result, onError, navigate } = setup();

      result.current(link('plots/q3.png'));
      navigate();
      await act(async () => fail('No application is associated with this file'));

      expect(onError).toHaveBeenCalledWith('No application is associated with this file');
    });
  });

  describe('a failed open', () => {
    it.each([
      ['a rejection', (open: ReturnType<typeof heldOpen>) => open.reject('File not found: notes.md'), 'File not found: notes.md'],
      ['an unexpected answer', (open: ReturnType<typeof heldOpen>) => open.resolve('launched'), 'Unexpected response while opening notes.md.'],
    ])('names the file and the preview shown when it was asked, after %s', async (_label, settle, message) => {
      const open = heldOpen();
      const { result, onError, onOpenFailed, navigate, currentPreview } = setup();

      result.current(link('notes.md'));
      const asked = currentPreview();
      navigate();
      await settle(open);

      expect(onError.mock.calls).toEqual([[message]]);
      expect(onOpenFailed.mock.calls).toEqual([['notes.md', asked]]);
    });

    it.each([
      ['a rejection', (open: ReturnType<typeof heldOpen>) => open.reject('first failed')],
      ['an unexpected answer', (open: ReturnType<typeof heldOpen>) => open.resolve('launched')],
    ])('is not reported after %s once a newer link failed', async (_label, settle) => {
      const first = heldOpen();
      openWorkspaceArtifact.mockRejectedValueOnce('second failed');
      const { result, onError, onOpenFailed } = setup();

      result.current(link('notes/first.md'));
      result.current(link('notes/second.md'));
      await flush();
      await settle(first);

      expect(onError.mock.calls).toEqual([['second failed']]);
      expect(onOpenFailed.mock.calls).toEqual([
        ['notes/second.md', expect.anything()],
        ['notes/first.md', expect.anything()],
      ]);
    });

    it('is not reported once a newer link was refused', async () => {
      const first = heldOpen();
      const { result, onError, onOpenFailed } = setup();

      result.current(link('notes.md'));
      result.current(link('plot.png', undefined, '../plot.png'));
      await first.reject('File not found: notes.md');

      expect(onError.mock.calls).toEqual([['Not opening ../plot.png: links from chat cannot use "..".']]);
      expect(onOpenFailed.mock.calls).toEqual([['notes.md', expect.anything()]]);
    });

    it.each([
      ['opened in the default app', 'opened'],
      ['previewed', 'preview'],
    ] as const)('is reported though a newer link since %s', async (_label, answer) => {
      const first = heldOpen();
      openWorkspaceArtifact.mockResolvedValueOnce(answer);
      const { result, onError, onOpenFailed } = setup();

      result.current(link('report.pdf'));
      result.current(link('plot.png'));
      await flush();
      await first.reject('No application is associated with this file');

      expect(onError.mock.calls).toEqual([['No application is associated with this file']]);
      expect(onOpenFailed.mock.calls).toEqual([['report.pdf', expect.anything()]]);
    });

    it.each([
      ['opened a file', 'opened', []],
      ['failed', 'beta failed', [['beta failed']]],
      ['was refused', 'refused', [['Not opening ../plot.png: links from chat cannot use "..".']]],
    ])('is reported though a link in another workspace since %s', async (_label, beta, betaErrors) => {
      const alpha = heldOpen();
      if (beta === 'opened') openWorkspaceArtifact.mockResolvedValueOnce('opened');
      if (beta === 'beta failed') openWorkspaceArtifact.mockRejectedValueOnce('beta failed');
      const { result, rerender, onError } = setup('ws-1');

      result.current(link('report.pdf'));
      rerender({ workspaceId: 'ws-2' });
      result.current(link('plot.png', undefined, beta === 'refused' ? '../plot.png' : 'plot.png'));
      await flush();
      await alpha.reject('alpha failed');

      expect(onError.mock.calls).toEqual([...betaErrors, ['alpha failed']]);
    });

    it.each([
      ['shows another workspace', ['ws-2']],
      ['left the workspace and came back', ['ws-2', 'ws-1']],
    ])('is reported but marks no preview stale once the page %s', async (_label, switches) => {
      const open = heldOpen();
      const { result, rerender, onError, onOpenFailed } = setup('ws-1');

      result.current(link('notes.md'));
      for (const workspaceId of switches) rerender({ workspaceId });
      await open.reject('File not found: notes.md');

      expect(onError.mock.calls).toEqual([['File not found: notes.md']]);
      expect(onOpenFailed).not.toHaveBeenCalled();
    });
  });

  it('dispatches nothing on mount or re-render', async () => {
    const { rerender } = setup();
    rerender({ workspaceId: 'ws-1' });
    rerender({ workspaceId: 'ws-2' });
    await flush();

    expect(openWorkspaceArtifact).not.toHaveBeenCalled();
  });
});
