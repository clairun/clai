// Prism's tokenizer (refractor 5.0.0 lib/prism-core.js; MIT notice above
// createTokenizer) ported unchanged except for one step: a greedy rule may carry
// a "probe" that finds where the rule's next match starts more cheaply.
//
// Prism runs a greedy rule from the current position over the whole text and
// discards the match when it starts inside an earlier token. Markdown italic
// may cross single newlines and every **bold** item holds a possible start, so
// in a block of bold items each attempt matches to the end of the block and
// is discarded: quadratic in the block length. WebKit cannot JIT these
// patterns; 1,000 such lines took 4.3 s in its engine.
//
// A probe has exactly the same matches as its rule but lazy quantifiers.
// Whether a regex matches at a position does not depend on greedy or lazy
// quantifiers, so the probe finds the same leftmost start, and that start fixes
// the lookbehind group. A start inside a token is skipped as before; otherwise
// the real pattern runs from that start, so the tokens are identical.
//
// Grammars without a probed rule go to Prism's own tokenizer. Their nested
// grammars still reach this one, since Prism tokenizes `inside` through
// `Prism.tokenize`: markdown in tables, GraphQL descriptions and the `md`
// alias (the same grammar object) all get the probes.

export interface PrismToken {
  type: string;
  content: string | TokenStream;
  alias: string | string[] | undefined;
  length: number;
}
export type TokenStream = Array<string | PrismToken>;

interface GrammarRule {
  pattern: RegExp;
  lookbehind?: boolean;
  greedy?: boolean;
  alias?: string | string[];
  inside?: Grammar | null;
}
type GrammarEntry = RegExp | GrammarRule;
export interface Grammar {
  [name: string]: GrammarEntry | GrammarEntry[] | Grammar | undefined;
}

export interface PrismCore {
  languages: Record<string, Grammar | undefined>;
  tokenize: (text: string, grammar: Grammar) => TokenStream;
  Token: new (
    type: string,
    content: string | TokenStream,
    alias: string | string[] | undefined,
    matchedStr: string
  ) => PrismToken;
}

export type Probes = WeakMap<object, RegExp>;

interface ListNode {
  value: string | PrismToken;
  prev: ListNode;
  next: ListNode;
}
interface TokenList {
  head: ListNode;
  tail: ListNode;
  length: number;
}
interface Rematch {
  cause: string;
  reach: number;
}

function createList(): TokenList {
  const head = { value: '', prev: null, next: null } as unknown as ListNode;
  const tail = { value: '', prev: head, next: null } as unknown as ListNode;
  head.next = tail;
  return { head, tail, length: 0 };
}

function addAfter(list: TokenList, node: ListNode, value: string | PrismToken): ListNode {
  const next = node.next;
  const added: ListNode = { value, prev: node, next };
  node.next = added;
  next.prev = added;
  list.length++;
  return added;
}

function removeRange(list: TokenList, node: ListNode, count: number) {
  let next = node.next;
  let i = 0;
  for (; i < count && next !== list.tail; i++) {
    next = next.next;
  }
  node.next = next;
  next.prev = node;
  list.length -= i;
}

function toArray(list: TokenList): TokenStream {
  const values: TokenStream = [];
  for (let node = list.head.next; node !== list.tail; node = node.next) {
    values.push(node.value);
  }
  return values;
}

function matchPattern(pattern: RegExp, pos: number, text: string, lookbehind: boolean) {
  pattern.lastIndex = pos;
  const match = pattern.exec(text);
  if (match && lookbehind && match[1]) {
    // remove the text matched by the Prism lookbehind group
    const lookbehindLength = match[1].length;
    match.index += lookbehindLength;
    match[0] = match[0].slice(lookbehindLength);
  }
  return match;
}

/*! @license
 * createTokenizer below is ported from refractor 5.0.0 lib/prism-core.js,
 * itself derived from Prism (https://github.com/PrismJS/prism).
 *
 * (The MIT License)
 *
 * Copyright (c) Titus Wormer <tituswormer@gmail.com>
 * Copyright (c) Lea Verou
 *
 * Permission is hereby granted, free of charge, to any person obtaining
 * a copy of this software and associated documentation files (the
 * 'Software'), to deal in the Software without restriction, including
 * without limitation the rights to use, copy, modify, merge, publish,
 * distribute, sublicense, and/or sell copies of the Software, and to
 * permit persons to whom the Software is furnished to do so, subject to
 * the following conditions:
 *
 * The above copyright notice and this permission notice shall be
 * included in all copies or substantial portions of the Software.
 *
 * THE SOFTWARE IS PROVIDED 'AS IS', WITHOUT WARRANTY OF ANY KIND,
 * EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
 * MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT.
 * IN NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY
 * CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT,
 * TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE
 * SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
 */
export function createTokenizer(prism: PrismCore, probes: Probes) {
  const { Token, tokenize: prismTokenize } = prism;

  const hasProbe = (grammar: Grammar) =>
    Object.values(grammar).some((entries) =>
      (Array.isArray(entries) ? entries : [entries]).some((entry) => typeof entry === 'object' && probes.has(entry))
    );

  function tokenize(text: string, grammar: Grammar): TokenStream {
    const rest = grammar.rest as Grammar | undefined;
    if (rest) {
      for (const name in rest) {
        grammar[name] = rest[name];
      }
      delete grammar.rest;
    }
    if (!hasProbe(grammar)) {
      return prismTokenize(text, grammar);
    }

    const tokenList = createList();
    addAfter(tokenList, tokenList.head, text);
    matchGrammar(text, tokenList, grammar, tokenList.head, 0);
    return toArray(tokenList);
  }

  function matchGrammar(
    text: string,
    tokenList: TokenList,
    grammar: Grammar,
    startNode: ListNode,
    startPos: number,
    rematch?: Rematch
  ) {
    for (const token in grammar) {
      if (!Object.prototype.hasOwnProperty.call(grammar, token) || !grammar[token]) {
        continue;
      }

      const entries = grammar[token] as GrammarEntry | GrammarEntry[];
      const patterns = Array.isArray(entries) ? entries : [entries];

      for (let j = 0; j < patterns.length; ++j) {
        if (rematch && rematch.cause === `${token},${j}`) {
          return;
        }

        const patternObj = patterns[j] as GrammarEntry;
        const rule = patternObj as Partial<GrammarRule>;
        const inside = rule.inside;
        const lookbehind = !!rule.lookbehind;
        const greedy = !!rule.greedy;
        const alias = rule.alias;

        if (greedy && rule.pattern && !rule.pattern.global) {
          // Without the global flag, lastIndex won't work
          const flags = /[imsuy]*$/.exec(rule.pattern.toString())?.[0] ?? '';
          rule.pattern = RegExp(rule.pattern.source, `${flags}g`);
        }

        const pattern = rule.pattern || (patternObj as RegExp);
        const probe = greedy ? probes.get(patternObj) : undefined;

        let currentNode = startNode.next;
        let pos = startPos;
        for (; currentNode !== tokenList.tail; pos += currentNode.value.length, currentNode = currentNode.next) {
          if (rematch && pos >= rematch.reach) {
            break;
          }

          let str = currentNode.value;

          if (tokenList.length > text.length) {
            // Something went terribly wrong, ABORT, ABORT!
            return;
          }

          if (str instanceof Token) {
            continue;
          }

          let removeCount = 1; // this is the to parameter of removeRange
          let match: RegExpExecArray | null;

          if (greedy) {
            match = matchPattern(probe || pattern, pos, text, lookbehind);
            if (!match || match.index >= text.length) {
              break;
            }

            const from = match.index;
            let p = pos;

            // find the node that contains the match
            p += currentNode.value.length;
            while (from >= p) {
              currentNode = currentNode.next;
              p += currentNode.value.length;
            }
            // adjust pos (and p)
            p -= currentNode.value.length;
            pos = p;

            // the current node is a Token, then the match starts inside another Token, which is invalid
            if (currentNode.value instanceof Token) {
              continue;
            }

            if (probe) {
              // pattern matches where probe did, with the same lookbehind
              const start = from - (lookbehind && match[1] ? match[1].length : 0);
              match = matchPattern(pattern, start, text, lookbehind);
              if (!match || match.index !== from) {
                throw new Error(`Prism probe for "${token}" disagrees with its pattern`);
              }
            }
            const to = match.index + match[0].length;

            // find the last node which is affected by this match
            for (
              let k = currentNode;
              k !== tokenList.tail && (p < to || typeof k.value === 'string');
              k = k.next
            ) {
              removeCount++;
              p += k.value.length;
            }
            removeCount--;

            // replace with the new match
            str = text.slice(pos, p);
            match.index -= pos;
          } else {
            match = matchPattern(pattern, 0, str as string, lookbehind);
            if (!match) {
              continue;
            }
          }

          const source = str as string;
          const from = match.index;
          const matchStr = match[0];
          const before = source.slice(0, from);
          const after = source.slice(from + matchStr.length);

          const reach = pos + source.length;
          if (rematch && reach > rematch.reach) {
            rematch.reach = reach;
          }

          let removeFrom = currentNode.prev;

          if (before) {
            removeFrom = addAfter(tokenList, removeFrom, before);
            pos += before.length;
          }

          removeRange(tokenList, removeFrom, removeCount);

          const wrapped = new Token(token, inside ? tokenize(matchStr, inside) : matchStr, alias, matchStr);
          currentNode = addAfter(tokenList, removeFrom, wrapped);

          if (after) {
            addAfter(tokenList, currentNode, after);
          }

          if (removeCount > 1) {
            // at least one Token object was removed, so we have to do some rematching
            // this can only happen if the current pattern is greedy
            const nestedRematch: Rematch = { cause: `${token},${j}`, reach };
            matchGrammar(text, tokenList, grammar, currentNode.prev, pos, nestedRematch);

            // the reach might have been extended because of the rematching
            if (rematch && nestedRematch.reach > rematch.reach) {
              rematch.reach = nestedRematch.reach;
            }
          }
        }
      }
    }
  }

  return tokenize;
}

// Markdown bold and italic, written as in refractor's markdown grammar with
// every `)+` made lazy.
const inner = /(?:\\.|[^\\\n\r]|(?:\n|\r\n?)(?![\r\n]))/.source;
const inline = (pattern: string) =>
  RegExp(`${/((?:^|[^\\])(?:\\{2})*)/.source}(?:${pattern.replace(/<inner>/g, () => inner)})`, 'g');

const MARKDOWN_PROBES = {
  bold: inline(
    /\b__(?:(?!_)<inner>|_(?:(?!_)<inner>)+?_)+?__\b|\*\*(?:(?!\*)<inner>|\*(?:(?!\*)<inner>)+?\*)+?\*\*/.source
  ),
  italic: inline(
    /\b_(?:(?!_)<inner>|__(?:(?!_)<inner>)+?__)+?_\b|\*(?:(?!\*)<inner>|\*\*(?:(?!\*)<inner>)+?\*\*)+?\*/.source
  ),
};

// The flags Prism matches a greedy rule with: it adds `g` to a pattern
// without it, keeping only the flags it reads from the literal.
const greedyFlags = (pattern: RegExp) =>
  pattern.global ? pattern.flags : RegExp('', `${/[imsuy]*$/.exec(String(pattern))?.[0] ?? ''}g`).flags;

/** Probes for the installed markdown grammar; a rule whose pattern differs
 * from its probe in more than quantifier laziness, or in its flags, gets none. */
export function markdownProbes(prism: PrismCore): Probes {
  const probes: Probes = new WeakMap();
  const markdown = prism.languages.markdown;
  for (const [name, probe] of Object.entries(MARKDOWN_PROBES)) {
    const rule = markdown?.[name] as GrammarRule | undefined;
    if (
      rule?.greedy &&
      rule.pattern &&
      probe.source.replaceAll(')+?', ')+') === rule.pattern.source &&
      probe.flags === greedyFlags(rule.pattern)
    ) {
      probes.set(rule, probe);
    }
  }
  return probes;
}
