// Small helpers for building the page. Text is only ever set as text, never parsed as HTML, so
// nothing a model or a file says can become part of the page.

type Child = Node | string | null | undefined | false;
type Props<K extends keyof HTMLElementTagNameMap> = Partial<
  Omit<HTMLElementTagNameMap[K], "style" | "children" | "dataset">
> & { aria?: Record<string, string> };

export function el<K extends keyof HTMLElementTagNameMap>(
  tag: K,
  props: Props<K> = {},
  ...children: Child[]
): HTMLElementTagNameMap[K] {
  const { aria, ...rest } = props;
  const node = Object.assign(document.createElement(tag), rest);
  for (const [name, value] of Object.entries(aria ?? {})) node.setAttribute(`aria-${name}`, value);
  node.append(...children.filter((c): c is Node | string => c !== null && c !== undefined && c !== false));
  return node;
}

const ICONS = {
  collapse: "M6 12h12",
  back: "M14.5 6.5 9 12l5.5 5.5",
  chevron: "M8 10l4 4 4-4",
  folder: "M4 8.2c0-1 .7-1.7 1.7-1.7h3.6l1.9 2h7.1c1 0 1.7.7 1.7 1.7v6.6c0 1-.7 1.7-1.7 1.7H5.7c-1 0-1.7-.7-1.7-1.7z",
  save: "M12 5v10m-3.8-3.6L12 15.2l3.8-3.8M6 18.8h12",
  send: "M12 18.5v-13m-5 5 5-5 5 5",
  stop: "M8 8h8v8H8z",
  check: "M6.5 12.5l3.5 3.5 7.5-8",
};

export function icon(name: keyof typeof ICONS): SVGSVGElement {
  const ns = "http://www.w3.org/2000/svg";
  const svg = document.createElementNS(ns, "svg");
  svg.setAttribute("viewBox", "0 0 24 24");
  svg.setAttribute("aria-hidden", "true");
  svg.setAttribute("class", `icon icon-${name}`);
  const path = document.createElementNS(ns, "path");
  path.setAttribute("d", ICONS[name]);
  svg.append(path);
  return svg;
}

/** The parts of Markdown that models use in short answers. */
export function markdown(text: string): DocumentFragment {
  const out = document.createDocumentFragment();
  const lines = text.replace(/\r/g, "").split("\n");
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    if (!line.trim()) {
      i++;
    } else if (/^\s*```/.test(line)) {
      const code: string[] = [];
      for (i++; i < lines.length && !/^\s*```/.test(lines[i]); i++) code.push(lines[i]);
      i++;
      out.append(el("pre", {}, el("code", {}, code.join("\n"))));
    } else if (/^#{1,6}\s/.test(line)) {
      out.append(el("h3", {}, ...inline(line.replace(/^#+\s+/, ""))));
      i++;
    } else if (POINT.test(line)) {
      i = list(out, lines, i);
    } else {
      const words: string[] = [];
      for (; i < lines.length && lines[i].trim() && !BREAK.test(lines[i]); i++) words.push(lines[i].trim());
      out.append(el("p", {}, ...inline(words.join(" "))));
    }
  }
  return out;
}

const POINT = /^(\s*)(?:[-*•]|(\d+)[.)])\s+/;
const BLOCK = /^\s*(?:```|#{1,6}\s)/;
const BREAK = /^\s*(?:```|#{1,6}\s|[-*•]\s|\d+[.)]\s)/;

/** Adds the list that starts at a line, with the lists inside it, and returns the line after it. */
function list(out: DocumentFragment, lines: string[], i: number): number {
  // The lists that the next point can belong to, the innermost last.
  const open: { indent: number; points: HTMLElement }[] = [];
  for (; i < lines.length && !BLOCK.test(lines[i]); i++) {
    const point = POINT.exec(lines[i]);
    if (point) {
      const [marker, { length: indent }, number] = point;
      while (open.length && open[open.length - 1].indent > indent + 1) open.pop();
      let last = open[open.length - 1];
      if (last && indent <= last.indent + 1 && (last.points.tagName === "OL") !== !!number) {
        open.pop();
        last = open[open.length - 1];
      }
      if (!last || indent > last.indent + 1) {
        const points = number ? el("ol", { start: Number(number) }) : el("ul");
        (last?.points.lastElementChild ?? out).append(points);
        open.push((last = { indent, points }));
      }
      last.points.append(el("li", {}, ...inline(lines[i].slice(marker.length))));
    } else if (lines[i].trim()) {
      open[open.length - 1].points.lastElementChild?.append(" ", ...inline(lines[i].trim()));
    } else {
      // Models like to leave blank lines between points. The list ends when something else follows.
      while (i + 1 < lines.length && !lines[i + 1].trim()) i++;
      if (i + 1 < lines.length && !POINT.test(lines[i + 1])) break;
    }
  }
  return i;
}

function inline(text: string): (Node | string)[] {
  return text.split(/(`[^`]+`|\*\*[^*]+\*\*|\*[^\s*](?:[^*]*[^\s*])?\*(?!\w))/).map((part) => {
    if (part.length > 2 && part.startsWith("`") && part.endsWith("`")) return el("code", {}, part.slice(1, -1));
    if (part.length > 4 && part.startsWith("**") && part.endsWith("**")) {
      return el("strong", {}, ...inline(part.slice(2, -2)));
    }
    if (part.length > 2 && part.startsWith("*") && part.endsWith("*")) return el("em", {}, ...inline(part.slice(1, -1)));
    return part;
  });
}
