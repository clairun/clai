import { refractor } from 'refractor/all';
import { describe, expect, it, vi } from 'vitest';
import makefile from '../../../Makefile?raw';
import changelog from '../../../CHANGELOG.md?raw';
import viteConfig from '../../../vite.config.js?raw';
import indexHtml from '../../../index.html?raw';
import packageJson from '../../../package.json?raw';
import readme from '../../../README.md?raw';
import pristineTree from '../../../scripts/assert-pristine-tree.sh?raw';
import cliRs from '../../../src-tauri/src/cli.rs?raw';
import previewPanel from '../WorkspaceFilePreviewPanel.tsx?raw';
import tokenizerSource from './prismTokenizer.ts?raw';
import { createTokenizer, markdownProbes, type Grammar, type PrismCore, type Probes } from './prismTokenizer';

// This file must not import ./highlighter, which replaces prism.tokenize:
// the comparisons below run against Prism's own tokenizer.
const prism = Object.getPrototypeOf(refractor) as PrismCore;
const prismTokenize = prism.tokenize;
const probes = markdownProbes(prism);
const tokenize = createTokenizer(prism, probes);
const tokenizeWithoutProbes = createTokenizer(prism, new WeakMap());

const grammar = (language: string) => {
  const found = prism.languages[language];
  if (!found) throw new Error(`no grammar for ${language}`);
  return found;
};
const tokens = (run: (text: string, grammar: Grammar) => unknown, text: string, language: string) =>
  JSON.stringify(run(text, grammar(language)));

const boldRows = (count: number) =>
  Array.from({ length: count }, (_, i) => `- **ROW${String(i).padStart(4, '0')}** with prose.`).join('\n');

const MARKDOWN_FIXTURES = [
  boldRows(40),
  boldRows(40).replaceAll('\n', '\n\n'),
  '*a **b** c*\n**a *b* c**\n_a __b__ c_\n__a _b_ c__\n\\*not\\* \\\\*yes*\n',
  'line *one\ncontinues* here\n\n*not\n\nacross*\n**x\ny**',
  '# **Title** *x*\n> *quote\n> more*\n```js\nconst a = 2 * 3 * 4;\n```\n- *a*\n- **b** *c* **d**\n',
  '***both*** **a***b* *a**b** ~~s~~ `*code*` [*l*](u) __init__ snake_case_name\n',
  '| item | **note** |\n| --- | --- |\n| **a** x | *y\nz* |\n| `*c*` | __d__ |\n',
];

const graphqlDescription = (markdown: string) => `"""\n${markdown}\n"""\ntype Query { a: Int }\n`;

function randomMarkdown(count: number, seed: number) {
  const pieces = ['*', '*', '**', '_', '__', '\\', 'a', 'b', ' ', '\n', '\n\n', '\r\n', '~', '`', '#', '- ', '[', ']', '(', ')', '>'];
  let state = seed;
  const next = (n: number) => {
    state = (Math.imul(state, 1103515245) + 12345) >>> 0;
    return (state >>> 16) % n;
  };
  return Array.from({ length: count }, () =>
    Array.from({ length: next(40) + 1 }, () => pieces[next(pieces.length)]).join('')
  );
}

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

describe('Prism tokenizer with probes', () => {
  it('tokenizes bold Markdown without Object.hasOwn', () => {
    const markdown = grammar('markdown');
    const text = boldRows(3);
    const expected = JSON.stringify(prismTokenize(text, markdown));
    const descriptor = Object.getOwnPropertyDescriptor(Object, 'hasOwn');
    let actual: ReturnType<typeof tokenize>;
    Reflect.deleteProperty(Object, 'hasOwn');
    try {
      actual = tokenize(text, markdown);
    } finally {
      if (descriptor) Object.defineProperty(Object, 'hasOwn', descriptor);
    }
    expect(JSON.stringify(actual)).toBe(expected);
  });

  it('has a probe for markdown bold and italic', () => {
    const markdown = grammar('markdown');
    expect(probes.has(markdown.bold as object)).toBe(true);
    expect(probes.has(markdown.italic as object)).toBe(true);
  });

  it('gives probes the flags Prism matches their rule with and only lazy groups', () => {
    const markdown = grammar('markdown');
    for (const rule of [markdown.bold, markdown.italic] as unknown as Array<{ pattern: RegExp }>) {
      const probe = probes.get(rule);
      expect(probe?.flags).toBe('g');
      expect(probe?.source).not.toMatch(/\)\+(?!\?)/);
    }
  });

  it('gives no probe to a rule whose pattern or flags differ', () => {
    const markdown = grammar('markdown');
    const variants = (edit: (pattern: RegExp) => RegExp) => {
      const rule = (name: 'bold' | 'italic') => {
        const original = markdown[name] as unknown as { pattern: RegExp; greedy: boolean };
        return { ...original, pattern: edit(original.pattern) };
      };
      const languages = { markdown: { bold: rule('bold'), italic: rule('italic') } };
      const found = markdownProbes({ ...prism, languages } as unknown as PrismCore);
      return [found.has(languages.markdown.bold), found.has(languages.markdown.italic)];
    };
    // Prism makes a greedy pattern global before use; either form gets a probe.
    expect(variants((p) => RegExp(p.source, ''))).toEqual([true, true]);
    expect(variants((p) => RegExp(p.source, 'g'))).toEqual([true, true]);
    expect(variants((p) => RegExp(p.source, 'm'))).toEqual([false, false]);
    expect(variants((p) => RegExp(p.source, 'gi'))).toEqual([false, false]);
    expect(variants((p) => RegExp(p.source.replace('\\*\\*', '\\*\\*\\*')))).toEqual([false, false]);
  });

  it('hands grammars without a probed rule to Prism', () => {
    const prismSpy = vi.fn(prismTokenize);
    const spied = createTokenizer(Object.assign(Object.create(prism) as PrismCore, { tokenize: prismSpy }), probes);
    const ts = grammar('typescript');
    spied('const a = 1;', ts);
    expect(prismSpy).toHaveBeenCalledExactlyOnceWith('const a = 1;', ts);
    prismSpy.mockClear();
    spied('**a**', grammar('markdown'));
    expect(prismSpy).not.toHaveBeenCalledWith('**a**', grammar('markdown'));
  });

  it.each([
    ['markdown', 'CHANGELOG.md', changelog],
    ['markdown', 'README.md', readme],
    ['tsx', 'WorkspaceFilePreviewPanel.tsx', previewPanel],
    ['typescript', 'prismTokenizer.ts', tokenizerSource],
    ['javascript', 'vite.config.js', viteConfig],
    ['json', 'package.json', packageJson],
    ['markup', 'index.html', indexHtml],
    ['rust', 'cli.rs', cliRs],
    ['bash', 'assert-pristine-tree.sh', pristineTree],
    ['makefile', 'Makefile', makefile],
  ])('tokenizes %s (%s) exactly as Prism', (language, _name, text) => {
    const expected = tokens(prismTokenize, text, language);
    expect(tokens(tokenize, text, language)).toBe(expected);
    expect(tokens(tokenizeWithoutProbes, text, language)).toBe(expected);
  });

  it('matches Prism when GraphQL dispatches nested Markdown to the candidate tokenizer', () => {
    const description = boldRows(40);
    const text = graphqlDescription(description);
    const expected = tokens(prismTokenize, text, 'graphql');
    const dispatch = vi.spyOn(prism, 'tokenize').mockImplementation(tokenize);
    try {
      expect(tokens(prism.tokenize, text, 'graphql')).toBe(expected);
      expect(dispatch).toHaveBeenCalledWith(`\n${description}\n`, grammar('markdown'));
    } finally {
      dispatch.mockRestore();
    }
  });

  it('tokenizes markdown fixtures and random markdown exactly as Prism', () => {
    const generated = randomMarkdown(3000, 1);
    expect(new Set(generated).size).toBeGreaterThan(2700);
    for (const text of [...MARKDOWN_FIXTURES, ...generated]) {
      expect(tokens(tokenize, text, 'markdown'), JSON.stringify(text)).toBe(tokens(prismTokenize, text, 'markdown'));
      expect(tokens(tokenize, text, 'md'), JSON.stringify(text)).toBe(tokens(prismTokenize, text, 'markdown'));
    }
  });

  it('does not rescan the rest of a block of bold items for every item', () => {
    const markdown = grammar('markdown');
    const rules = [markdown.bold, markdown.italic] as unknown as Array<{ pattern: RegExp }>;
    const matchedChars = (withProbes: boolean, text: string) => {
      const counter = { chars: 0 };
      const saved = rules.map((rule) => rule.pattern);
      const counted: Probes = new WeakMap();
      for (const rule of rules) {
        const probe = probes.get(rule);
        if (withProbes && probe) counted.set(rule, new MatchedChars(probe, counter));
        rule.pattern = new MatchedChars(rule.pattern, counter);
      }
      try {
        createTokenizer(prism, counted)(text, markdown);
      } finally {
        rules.forEach((rule, i) => {
          rule.pattern = saved[i] as RegExp;
        });
      }
      return counter.chars;
    };
    const text = boldRows(2000);

    expect(matchedChars(true, text)).toBeLessThan(5 * text.length);
    // Without probes each bold item starts an italic match that runs to the
    // end of the block and is discarded.
    expect(matchedChars(false, text)).toBeGreaterThan(500 * text.length);
  });
});
