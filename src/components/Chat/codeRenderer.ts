import React, { type CSSProperties, type ReactNode } from 'react';
import { createElement, type SyntaxHighlighterProps } from 'react-syntax-highlighter';

type RendererProps = Parameters<NonNullable<SyntaxHighlighterProps['renderer']>>[0];
type Stylesheet = RendererProps['stylesheet'];
type Row = RendererProps['rows'][number];

interface ClassStyle {
  className: string | undefined;
  style: CSSProperties;
}

type ClassStyles = Map<string, ClassStyle>;

// The library's createElement rescans every stylesheet selector for each
// token it renders, which makes a highlighted file cost tokens × selectors.
// A token's class attribute and inline style depend only on its class list
// and the stylesheet, so ask the library once per distinct class list. The
// cache lives for one render: class lists come from the content (a fenced
// block's language label becomes a class), so a longer-lived one would grow
// with everything ever shown.
const classStyleFor = (classNames: string[], stylesheet: Stylesheet, cache: ClassStyles): ClassStyle => {
  const key = classNames.join(' ');
  let entry = cache.get(key);
  if (!entry) {
    const probe = createElement({
      node: { type: 'element', tagName: 'span', properties: { className: classNames }, children: [] },
      stylesheet,
      useInlineStyles: true,
      key: 0,
    }) as React.ReactElement<{ className?: string; style: CSSProperties }>;
    entry = { className: probe.props.className, style: probe.props.style };
    cache.set(key, entry);
  }
  return entry;
};

const renderNode = (node: Row, stylesheet: Stylesheet, cache: ClassStyles, key: React.Key): ReactNode => {
  if (node.type === 'text') return node.value;
  if (!node.tagName) return undefined;
  const properties = node.properties ?? { className: [] };
  const { className, style } = classStyleFor(properties.className, stylesheet, cache);
  const children = (node.children ?? []).map((child, i) => renderNode(child, stylesheet, cache, `code-segment-1-${i}`));
  // Same props, keys and style key order as the library: a node's own
  // `key` (inline line numbers) wins over the positional one.
  return React.createElement(
    node.tagName,
    { key, ...properties, className, style: Object.assign({}, properties.style as CSSProperties | undefined, style) },
    children,
  );
};

/**
 * SyntaxHighlighter `renderer` with the library's output and inline styles,
 * resolving each distinct token class list once per render. Pass `wrapLines`
 * explicitly with it: a renderer otherwise turns line wrapping on.
 */
export const renderCodeRows = ({ rows, stylesheet, useInlineStyles }: RendererProps): ReactNode => {
  const cache: ClassStyles = new Map();
  return rows.map((node, i) =>
    useInlineStyles
      ? renderNode(node, stylesheet, cache, `code-segment-${i}`)
      : createElement({ node, stylesheet, useInlineStyles, key: `code-segment-${i}` }),
  );
};
