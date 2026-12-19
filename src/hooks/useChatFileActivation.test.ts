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
  const view = renderHook(
    (props: { workspaceId: string }) => useChatFileActivation({ ...props, openPreview, onError }),
    { initialProps: { workspaceId } },
  );
  return { ...view, openPreview, onError };
};

// Settles every pending promise chain the handler started.
const flush = () => act(async () => {});

describe('useChatFileActivation', () => {
  beforeEach(() => {
    openWorkspaceArtifact.mockReset();
  });

  it('previews a supported file at the linked line', async () => {
    openWorkspaceArtifact.mockResolvedValue('preview');
    const { result, openPreview, onError } = setup();

    result.current('src/main.rs', 42);

    await waitFor(() => expect(openPreview).toHaveBeenCalledWith('src/main.rs', 42));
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

    result.current(path);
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

    result.current('plot.png', 3);

    await waitFor(() => expect(onError).toHaveBeenCalledWith(message));
    expect(onError).toHaveBeenCalledTimes(1);
    expect(openPreview).not.toHaveBeenCalled();
  });

  it('reports an unexpected response instead of guessing', async () => {
    openWorkspaceArtifact.mockResolvedValue('launched' as never);
    const { result, openPreview, onError } = setup();

    result.current('plot.png');

    await waitFor(() => expect(onError).toHaveBeenCalledWith('Unexpected response while opening plot.png.'));
    expect(openPreview).not.toHaveBeenCalled();
  });

  it('keeps memory links on the preview route without asking the backend', () => {
    const { result, openPreview } = setup();

    result.current('.clai/memory/notes.md', 7);

    expect(openPreview).toHaveBeenCalledWith('.clai/memory/notes.md', 7);
    expect(openWorkspaceArtifact).not.toHaveBeenCalled();
  });

  it('opens a file once when it is activated again before the first open settles', async () => {
    let settle: (value: 'opened') => void = () => {};
    openWorkspaceArtifact.mockImplementation(() => new Promise((resolve) => { settle = resolve; }));
    const { result } = setup();

    result.current('plot.png');
    result.current('plot.png');
    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(1);

    await act(async () => settle('opened'));
    openWorkspaceArtifact.mockResolvedValue('opened');
    result.current('plot.png');
    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(2);
  });

  it('allows another open after a failed one', async () => {
    openWorkspaceArtifact.mockRejectedValueOnce('No application is associated with this file');
    openWorkspaceArtifact.mockResolvedValueOnce('opened');
    const { result, onError } = setup();

    result.current('plot.png');
    await waitFor(() => expect(onError).toHaveBeenCalledTimes(1));
    result.current('plot.png');
    await flush();

    expect(openWorkspaceArtifact).toHaveBeenCalledTimes(2);
  });

  it('dispatches nothing on mount or re-render', async () => {
    const { rerender } = setup();
    rerender({ workspaceId: 'ws-1' });
    rerender({ workspaceId: 'ws-2' });
    await flush();

    expect(openWorkspaceArtifact).not.toHaveBeenCalled();
  });
});
