import { render } from '@testing-library/react';
import { refractor } from 'refractor/all';
import { describe, expect, it } from 'vitest';
import { codePalette } from './codePalette';
import { renderCodeRows } from './codeRenderer';
import { SyntaxHighlighter } from './highlighter';

class MatchedChars extends RegExp {
  constructor(
    regex: RegExp,
    private readonly counter: { chars: number }
  ) {
    super(regex.source, regex.flags.includes('g') ? regex.flags : `${regex.flags}g`);
  }

  override exec(text: string) {
    const match = super.exec(text);
    if (match) this.counter.chars += match[0].length;
    return match;
  }
}

const ROWS = 1000;
const items = Array.from({ length: ROWS }, (_, i) => `**ROW${i}**`);
const SAMPLES = {
  markdown: items.map((item) => `- ${item} with prose.`).join('\n'),
  table: `| item | note |\n| --- | --- |\n${items.map((item) => `| ${item} x | *y* |`).join('\n')}`,
  graphql: `"""\n${items.map((item) => `- ${item} with prose.`).join('\n')}\n"""\ntype Query { a: Int }\n`,
};

// Renders like the file preview and reports the text styled bold and how
// many characters the markdown bold and italic rules matched. With inline
// styles the token spans keep no Prism class, so select by the style.
function highlight(language: string, text: string) {
  const markdown = refractor.languages.markdown as unknown as Record<'bold' | 'italic', { pattern: RegExp }>;
  const rules = [markdown.bold, markdown.italic];
  const saved = rules.map((rule) => rule.pattern);
  const counter = { chars: 0 };
  rules.forEach((rule) => {
    rule.pattern = new MatchedChars(rule.pattern, counter);
  });
  try {
    const { container, unmount } = render(
      <SyntaxHighlighter
        language={language}
        style={codePalette('dark')}
        showLineNumbers
        wrapLines={false}
        renderer={renderCodeRows}
      >
        {text}
      </SyntaxHighlighter>
    );
    const bold = [...container.querySelectorAll<HTMLElement>('span')]
      .filter((element) => element.style.fontWeight === 'bold')
      .map((element) => element.textContent)
      .join('');
    unmount();
    return { bold, matchedChars: counter.chars };
  } finally {
    rules.forEach((rule, i) => {
      rule.pattern = saved[i] as RegExp;
    });
  }
}

function expectBoldHighlightedCheaply({ bold, matchedChars }: ReturnType<typeof highlight>, text: string) {
  expect(bold).toBe(items.join(''));
  expect(matchedChars).toBeGreaterThan(0);
  // Prism's own tokenizer matches about 500 times the text length here.
  expect(matchedChars).toBeLessThan(5 * text.length);
}

describe('SyntaxHighlighter', () => {
  it.each([
    ['markdown', SAMPLES.markdown],
    ['md', SAMPLES.markdown],
    ['markdown', SAMPLES.table],
    ['graphql', SAMPLES.graphql],
  ])('styles every bold item in %s without rescanning the block per item', (language, text) => {
    expectBoldHighlightedCheaply(highlight(language, text), text);
  });

  it('fails the check when the text is not highlighted', () => {
    expect(() => expectBoldHighlightedCheaply(highlight('text', SAMPLES.markdown), SAMPLES.markdown)).toThrow();
  });
});
