import { describe, expect, it, vi } from 'vitest';
import { render } from '@testing-library/react';
import * as highlighter from 'react-syntax-highlighter';
import type { SyntaxHighlighterProps } from 'react-syntax-highlighter';
import { codePalette } from './codePalette';
import { renderCodeRows } from './codeRenderer';

vi.mock('react-syntax-highlighter', async (importOriginal) => {
  const actual = await importOriginal<typeof import('react-syntax-highlighter')>();
  return { ...actual, createElement: vi.fn(actual.createElement) };
});

// Nested grammars give tokens three and more classes (markdown emphasis in a
// link, CSS and JS inside HTML, JSX in TS), the cases where the library's
// class-combination styling matters most.
const SAMPLES: Record<string, string> = {
  tsx: [
    "import React, { useState } from 'react';",
    '// a comment with `ticks`',
    'export const App = <T extends { id: string }>({ items }: { items: T[] }) => {',
    '  const [n, setN] = useState(0x1f);',
    '  return <ul className="list" onClick={() => setN(n + 1)}>{items.map((i) => <li key={i.id}>{`#${i.id}`}</li>)}</ul>;',
    '};',
  ].join('\n'),
  markdown: [
    '# Title with `code`',
    '',
    '> quote with **bold [link](https://example.com "t")** and ~~strike~~',
    '',
    '- [ ] task *italic **both***',
    '',
    '```js',
    'const x = /re+/g;',
    '```',
    '',
    '| a | b |',
    '|---|---|',
    '| 1 | [ref][1] |',
    '',
    '[1]: https://example.com',
  ].join('\n'),
  markup: [
    '<!DOCTYPE html>',
    '<html lang="en">',
    '<head><style>.a > b:hover { color: red; background: url("x.png"); }</style></head>',
    '<body onload="init()">',
    '  <a href="other.html" data-x=\'1\'>link &amp; text</a>',
    '  <script>const t = `x ${1 + 2}`; function init() { return null; }</script>',
    '</body>',
    '</html>',
  ].join('\n'),
  json: '{\n  "a": [1, 2.5, -3e4, true, null],\n  "b": { "c": "d\\n" }\n}',
  python: 'import os\n\n@decorator\ndef f(x: int = 1) -> str:\n    """doc"""\n    return f"{x!r}"  # done\n',
  text: 'plain\n\ttabbed line\n\nlast',
};

const SyntaxHighlighter = highlighter.Prism;

const markup = (props: SyntaxHighlighterProps) => {
  const { container, unmount } = render(<SyntaxHighlighter {...props} />);
  const html = container.innerHTML;
  unmount();
  return html;
};

const lineProps = (number: number) => ({ 'data-preview-line': number, className: number === 3 ? 'target' : undefined });

// Each call site's props before the renderer was added, and the props it
// passes now.
const CALL_SITES: Record<string, { before: Omit<SyntaxHighlighterProps, 'children'>; after: Omit<SyntaxHighlighterProps, 'children'> }> = {
  'chat code block': {
    before: { PreTag: 'div', customStyle: { margin: 0 }, codeTagProps: { style: { fontFamily: 'mono' } } },
    after: { PreTag: 'div', customStyle: { margin: 0 }, codeTagProps: { style: { fontFamily: 'mono' } }, wrapLines: false, renderer: renderCodeRows },
  },
  'file preview': {
    before: { showLineNumbers: true, wrapLines: false, wrapLongLines: false, lineNumberStyle: { minWidth: '2.5em' }, lineProps },
    after: { showLineNumbers: true, wrapLines: false, wrapLongLines: false, lineNumberStyle: { minWidth: '2.5em' }, lineProps, renderer: renderCodeRows },
  },
  'file preview at a line': {
    before: { showLineNumbers: true, wrapLines: true, wrapLongLines: false, lineNumberStyle: { minWidth: '2.5em' }, lineProps },
    after: { showLineNumbers: true, wrapLines: true, wrapLongLines: false, lineNumberStyle: { minWidth: '2.5em' }, lineProps, renderer: renderCodeRows },
  },
};

describe('renderCodeRows', () => {
  for (const theme of ['dark', 'light'] as const) {
    for (const [site, { before, after }] of Object.entries(CALL_SITES)) {
      it.each(Object.keys(SAMPLES))(`renders %s exactly like the library (${site}, ${theme})`, (language) => {
        const code = SAMPLES[language]!;
        const style = codePalette(theme);
        const expected = markup({ ...before, language, style, children: code });
        expect(expected).toContain('<span');
        expect(markup({ ...after, language, style, children: code })).toBe(expected);
      });
    }
  }

  it('resolves each distinct class list once per render, however many tokens use it', () => {
    const createElement = vi.mocked(highlighter.createElement);
    const style = codePalette('dark');
    const code = Array.from({ length: 400 }, (_, i) => `const v${i} = fn(${i}, 'x', [1, 2]); // ${i}`).join('\n');
    const highlight = () =>
      render(
        <SyntaxHighlighter language="typescript" style={style} showLineNumbers wrapLines={false} renderer={renderCodeRows}>
          {code}
        </SyntaxHighlighter>,
      );

    const { container, unmount } = highlight();
    expect(container.querySelectorAll('span').length).toBeGreaterThan(4000);
    const lookups = createElement.mock.calls.length;
    expect(lookups).toBeGreaterThan(0);
    expect(lookups).toBeLessThan(40);
    unmount();

    // Class lists come from the content, so the cache must not outlive the
    // render: the same stylesheet resolves them again.
    highlight();
    expect(createElement.mock.calls.length).toBe(2 * lookups);
  });
});
