// A line-based index of a task file: definitions, references and the context
// of each line. It's forgiving, so it works on files that are half written.

import { KEYWORDS } from "./docs";

export interface Span {
  line: number;
  start: number;
  end: number;
}

export interface TaskDef extends Span {
  name: string;
  kind: "task" | "subtask";
  parent?: string;
  desc?: string;
  needs: string[];
  manual: boolean;
  interactive: boolean;
  endLine: number;
}

export interface TemplateDef extends Span {
  name: string;
  /** Named parameters, `template name(a, b="default") {`. */
  params: string[];
  needs: string[];
  endLine: number;
}

export interface VarDef extends Span {
  name: string;
  value: string;
  /** The task or template that defines it, or undefined at the top level. */
  owner?: string;
}

export type RefKind = "task" | "template" | "var";

export interface Ref extends Span {
  name: string;
  kind: RefKind;
}

export interface PathRef extends Span {
  path: string;
  /** include/env/vars/secrets/from point at files next to the task file; target is where a file step writes. */
  kind: "include" | "env" | "vars" | "secrets" | "age-key" | "from" | "target";
  /** A `vars` file's `as name`: its variables are `{{ name.key }}`. */
  prefix?: string;
}

export type Context = "top" | "body" | "shell" | "string";

export interface LineInfo {
  context: Context;
  /** Enclosing task or template. */
  owner?: string;
  ownerKind?: "task" | "template";
}

export interface Index {
  tasks: TaskDef[];
  templates: TemplateDef[];
  vars: VarDef[];
  refs: Ref[];
  paths: PathRef[];
  lines: LineInfo[];
}

const NAME = "[\\p{L}\\p{N}_.+-]+";
// Flags may come before the keyword: `sudo interactive task name ... {`.
const DEFINITION = new RegExp(
  `^(\\s*)((?:(?:sudo|terminal|keep|manual|interactive)\\s+)*)(task|subtask|template)\\s+(${NAME})(?:\\s+of\\s+(${NAME}))?`,
  "u",
);
/** A word of a definition's header, a quoted default included. */
const HEADER_WORD = /(?:[^\s\\{"']|"[^"]*"|'[^']*')+/g;
const LET = new RegExp(`^(\\s*)let\\s+(${NAME})\\s*=\\s*(.*)$`, "u");
const WORD = new RegExp(NAME, "gu");
const INTERPOLATION = /(?<!\\)\{\{\s*([\p{L}\p{N}_.\-/]+)\s*\}\}/gu;
const STRING = /"((?:[^"\\]|\\.)*)"|'([^']*)'/g;

/** Statements whose rest is a shell command, as written. */
const SHELL = new Set(["run", "undo", "get", "set"]);

interface Frame {
  /** `args`: a call block or `lines` block, whose lines are a call's words or line steps. */
  kind: "task" | "template" | "block" | "args";
  owner?: string;
  ownerKind?: "task" | "template";
  task?: TaskDef;
  template?: TemplateDef;
  /** Where its relative paths start, if an `in` or `workdir` around it says. */
  dir?: string;
}

/** A path as written, from `dir` when it's relative; undefined if that isn't known here. */
function joinPath(dir: string | undefined, path: string): string | undefined {
  const written = path.replace(/^\{\{\s*home\s*\}\}/, "~");
  if (/^[/~]/.test(written)) return written;
  return dir === undefined || written.startsWith("{{") ? undefined : `${dir.replace(/\/+$/, "")}/${written}`;
}

/** The file a `from "files/"` step copies: the step's own path under it, `~` as `home`. */
export function mirroredSource(source: string, target: string | undefined): string {
  if (!source.endsWith("/") || target === undefined) return source;
  const parts: string[] = [];
  for (const part of target.replace(/^~(?=\/|$)/, "/home").split("/")) {
    if (part === "..") parts.pop();
    else if (part && part !== ".") parts.push(part);
  }
  return source + parts.join("/");
}

/** Whether a line goes on on the next one: it ends with a `\\`, not an escaped one. */
const continues = (line: string) => /(?:^|[^\\])(?:\\\\)*\\$/.test(line);

/** Strip a trailing ` # comment` that isn't inside quotes. */
function stripComment(line: string): string {
  let quote: string | undefined;
  for (let i = 0; i < line.length; i++) {
    const c = line[i];
    if (quote) {
      if (c === "\\" && quote === '"') i++;
      else if (c === quote) quote = undefined;
    } else if (c === '"' || c === "'") {
      quote = c;
    } else if (c === "#" && (i === 0 || /\s/.test(line[i - 1]))) {
      return line.slice(0, i);
    }
  }
  return line;
}

/** A template's `(a, b="default")` from `start` (its `(`), up to the `)`. */
function parseParams(text: string, start: number): { params: { name: string; value?: string; start: number }[]; end: number } | undefined {
  const params: { name: string; value?: string; start: number }[] = [];
  let i = start + 1;
  let item = "";
  let itemStart = i;
  let quote: string | undefined;
  const push = () => {
    const lead = item.length - item.trimStart().length;
    const param = item.trim().match(new RegExp(`^(${NAME})(?:\\s*=\\s*(.*))?$`, "u"));
    if (param) params.push({ name: param[1], value: param[2]?.replace(/^["']|["']$/g, ""), start: itemStart + lead });
  };
  for (; i < text.length; i++) {
    const c = text[i];
    if (quote) {
      if (c === quote) quote = undefined;
    } else if (c === '"' || c === "'") {
      quote = c;
    } else if (c === "," || c === ")") {
      push();
      item = "";
      itemStart = i + 1;
      if (c === ")") return { params, end: i + 1 };
      continue;
    }
    item += c;
  }
  return undefined;
}

/** Strings on a line, with the column of their content. */
function strings(line: string): { value: string; start: number; end: number }[] {
  const found = [];
  for (const m of line.matchAll(STRING)) {
    const value = m[1] ?? m[2] ?? "";
    found.push({ value, start: m.index! + 1, end: m.index! + 1 + value.length });
  }
  return found;
}

/** A heredoc's start, `<<EOF`, `<<-EOF` or `<<'EOF'`, or a `<<<` string, which isn't one. */
const HEREDOC = /^<<(?:<|-?[ \t]*(?:'([^']+)'|"([^"]+)"|\\?([^\s;&|<>()'"\\]+)))/;

/**
 * Count `{` minus `}` outside quotes and comments, for raw shell blocks. The
 * delimiters of heredocs the line starts are added to `heredocs`.
 */
function braceDelta(line: string, heredocs: string[]): number {
  let delta = 0;
  let quote: string | undefined;
  for (let i = 0; i < line.length; i++) {
    const c = line[i];
    if (quote) {
      if (c === "\\" && quote === '"') i++;
      else if (c === quote) quote = undefined;
    } else if (c === "\\") {
      i++;
    } else if (c === '"' || c === "'") {
      quote = c;
    } else if (c === "#" && (i === 0 || /[\s;&|(]/.test(line[i - 1]))) {
      break;
    } else if (c === "<" && line[i + 1] === "<") {
      const m = line.slice(i).match(HEREDOC);
      const delimiter = m?.[1] ?? m?.[2] ?? m?.[3];
      if (delimiter) heredocs.push(delimiter);
      i += (m?.[0].length ?? 2) - 1;
    } else if (c === "{") {
      delta++;
    } else if (c === "}") {
      delta--;
    }
  }
  return delta;
}

export function parse(text: string): Index {
  const index: Index = { tasks: [], templates: [], vars: [], refs: [], paths: [], lines: [] };
  const lines = text.split(/\r?\n/);
  const stack: Frame[] = [];
  let shellDepth = 0; // inside `run {` while > 0
  let heredocs: string[] = []; // delimiters of the heredocs still to end in it
  let inTriple = false;
  let continued = false; // the previous line ended with `\`
  let statement = ""; // the keyword of the last statement, for lines that go on with it

  const top = () => stack[stack.length - 1];
  // The `{` of a statement that started on an earlier line.
  const openLate = () => {
    if (!stack.length || !statement) return;
    const block = ["if", "unless", "ask", "changed", "setting", "in"].includes(statement);
    if (!block && statement !== "lines" && KEYWORDS[statement]) return;
    stack.push({ kind: block ? "block" : "args", owner: top()?.owner, ownerKind: top()?.ownerKind, dir: top()?.dir });
  };
  const info = (context: Context): LineInfo => ({ context, owner: top()?.owner, ownerKind: top()?.ownerKind });
  const varRefs = (line: string, number: number) => {
    for (const m of line.matchAll(INTERPOLATION)) {
      const start = m.index! + m[0].indexOf(m[1], 2);
      index.refs.push({ name: m[1], kind: "var", line: number, start, end: start + m[1].length });
    }
  };

  lines.forEach((raw, number) => {
    if (inTriple) {
      index.lines.push(info("string"));
      varRefs(raw, number);
      const close = raw.indexOf('"""');
      if (close >= 0) {
        inTriple = false;
        // What follows it is still the statement's: `""" {` in a setting.
        const tail = stripComment(raw.slice(close + 3)).trim();
        continued = continues(tail);
        if (tail.endsWith("{")) openLate();
      }
      return;
    }
    if (shellDepth > 0) {
      index.lines.push(info("shell"));
      varRefs(raw, number);
      if (heredocs.length) {
        if (raw.trim() === heredocs[0]) heredocs.shift();
        return;
      }
      shellDepth += braceDelta(raw, heredocs);
      // One that never ends isn't a heredoc: `$((1 << n))`.
      if (heredocs.length) heredocs = heredocs.filter((d) => lines.slice(number + 1).some((l) => l.trim() === d));
      return;
    }
    const line = stripComment(raw);
    const trimmed = line.trim();
    index.lines.push(info(stack.length ? "body" : "top"));
    const isContinuation = continued;
    continued = continues(trimmed);
    if (!trimmed) return;
    varRefs(line, number);
    if (isContinuation) {
      if (index.refs.at(-1)?.kind === "task" && /^\s*needs\b/.test(lines[number - 1] ?? "")) {
        for (const m of line.matchAll(WORD)) {
          index.refs.push({ name: m[0], kind: "task", line: number, start: m.index!, end: m.index! + m[0].length });
          top()?.task?.needs.push(m[0]);
        }
      }
      if (statement && !SHELL.has(statement) && (line.match(/"""/g)?.length ?? 0) % 2 === 1) inTriple = true;
      else if (trimmed.endsWith("{")) openLate();
      return;
    }
    statement = "";
    if ((line.match(/"""/g)?.length ?? 0) % 2 === 1) inTriple = true;

    // `} else {` closes a block and opens the next one.
    if (/^\}\s*else\s*\{$/.test(trimmed)) return;
    if (trimmed === "}" || trimmed.startsWith("} ")) {
      const frame = stack.pop();
      if (frame?.task) frame.task.endLine = number;
      if (frame?.template) frame.template.endLine = number;
      return;
    }
    // A call's words or a line step: nothing to index but variables.
    if (top()?.kind === "args") return;

    const definition = !stack.length && line.match(DEFINITION);
    if (definition) {
      const [whole, indent, flags, kind, name, parent] = definition;
      const start = line.indexOf(name, indent.length + flags.length + kind.length);
      const span = { line: number, start, end: start + name.length };
      let template: TemplateDef | undefined;
      let task: TaskDef | undefined;
      if (kind === "template") {
        template = { ...span, name, params: [], needs: [], endLine: number };
        index.templates.push(template);
        stack.push({ kind: "template", owner: name, ownerKind: "template", template });
        // Defaults can use the template's parameters, so its header is inside it.
        index.lines[number] = { ...index.lines[number], owner: name, ownerKind: "template" };
      } else {
        task = {
          ...span,
          name,
          kind: kind as "task" | "subtask",
          parent,
          needs: [],
          manual: /\bmanual\b/.test(flags),
          interactive: /\binteractive\b/.test(flags),
          endLine: number,
        };
        index.tasks.push(task);
        if (parent) {
          const parentStart = whole.length - parent.length;
          index.refs.push({ name: parent, kind: "task", line: number, start: parentStart, end: parentStart + parent.length });
        }
        stack.push({ kind: "task", owner: name, ownerKind: "task", task });
      }
      // The header after the name: a template's parameters, then `needs` and
      // `lock` clauses, up to the `{`, over `\` continued lines too.
      let mode: "params" | "needs" | "lock" = "params";
      let at = number;
      let from = whole.length;
      const parens = template && line[from] === "(" ? parseParams(line, from) : undefined;
      if (template && parens) {
        for (const param of parens.params) {
          template.params.push(param.name);
          index.vars.push({ name: param.name, value: param.value ?? "(parameter)", line: number, start: param.start, end: param.start + param.name.length, owner: name });
        }
        from = parens.end;
      }
      for (;;) {
        const text = stripComment(lines[at] ?? "");
        const brace = text.indexOf("{", from);
        const segment = text.slice(from, brace < 0 ? text.length : brace);
        for (const m of segment.matchAll(HEADER_WORD)) {
          const word = m[0];
          const wordStart = from + m.index!;
          if (word === "needs" || word === "lock") {
            mode = word;
          } else if (mode === "params" && task && /^["']/.test(word)) {
            task.desc = word.slice(1, -1);
          } else if (mode === "needs") {
            index.refs.push({ name: word, kind: "task", line: at, start: wordStart, end: wordStart + word.length });
            task?.needs.push(word);
            template?.needs.push(word);
          }
        }
        if (brace >= 0 || !text.trim().endsWith("\\")) break;
        at++;
        from = 0;
      }
      return;
    }

    const letMatch = line.match(LET);
    if (letMatch) {
      const [, indent, name, value] = letMatch;
      const start = line.indexOf(name, indent.length + 3);
      index.vars.push({ name, value: value.trim(), line: number, start, end: start + name.length, owner: top()?.owner });
      return;
    }

    const keyword = trimmed.match(/^[\p{L}\p{N}_.+-]+/u)?.[0] ?? "";
    const rest = trimmed.slice(keyword.length);
    // `changed run <command>` is shell to its end.
    statement = keyword === "changed" && /^\s+run\b/.test(rest) ? "run" : keyword;
    const frame = top();
    switch (keyword) {
      case "include":
      case "env":
      case "vars":
      case "secrets":
      case "age-key": {
        const path = strings(line)[0];
        if (!path) return;
        const ref: PathRef = { path: path.value, kind: keyword, line: number, start: path.start, end: path.end };
        if (keyword === "vars") ref.prefix = stripComment(line).slice(path.end + 1).match(new RegExp(`^\\s+as\\s+(${NAME})`, "u"))?.[1];
        index.paths.push(ref);
        return;
      }
      case "desc":
        if (frame?.task) frame.task.desc = strings(line)[0]?.value;
        return;
      case "manual":
        if (frame?.task) frame.task.manual = true;
        return;
      case "interactive":
        if (frame?.task) frame.task.interactive = true;
        return;
      case "needs": {
        const from = line.indexOf("needs") + 5;
        for (const m of line.slice(from).matchAll(WORD)) {
          const start = from + m.index!;
          index.refs.push({ name: m[0], kind: "task", line: number, start, end: start + m[0].length });
          frame?.task?.needs.push(m[0]);
          frame?.template?.needs.push(m[0]);
        }
        return;
      }
      case "run":
      case "undo":
      case "get":
      case "set":
        if (/^\s*\{\s*$/.test(rest)) shellDepth = 1;
        return;
      case "setting":
        if (stack.length && /\{\s*$/.test(rest)) stack.push({ kind: "block", owner: frame?.owner, ownerKind: frame?.ownerKind, dir: frame?.dir });
        return;
      case "in":
      case "workdir": {
        const dir = strings(line)[0];
        if (!frame || !dir) return;
        const inside = joinPath(frame.dir, dir.value);
        if (keyword === "workdir") frame.dir = inside;
        else if (/\{\s*$/.test(rest)) stack.push({ kind: "block", owner: frame.owner, ownerKind: frame.ownerKind, dir: inside });
        return;
      }
      case "changed":
        // `changed run <command>`, or `changed run {` with a shell block.
        if (/^\s+run\b/.test(rest)) {
          if (/^\s+run\s*\{\s*$/.test(rest)) shellDepth = 1;
          return;
        }
        if (stack.length && /\{\s*$/.test(rest)) stack.push({ kind: "block", owner: frame?.owner, ownerKind: frame?.ownerKind, dir: frame?.dir });
        return;
      case "if":
      case "unless":
      case "ask":
        if (stack.length && /\{\s*$/.test(rest)) stack.push({ kind: "block", owner: frame?.owner, ownerKind: frame?.ownerKind, dir: frame?.dir });
        return;
      case "file":
      case "directory":
      case "line":
      case "lines": {
        const found = strings(line);
        if (found[0]) index.paths.push({ path: found[0].value, kind: "target", line: number, start: found[0].start, end: found[0].end });
        if (keyword === "lines" && stack.length && /\{\s*$/.test(rest)) stack.push({ kind: "args", owner: frame?.owner, ownerKind: frame?.ownerKind, dir: frame?.dir });
        const base = keyword.startsWith("line") && line.match(/\bbase\s+("[^"]*"|'[^']*')/);
        if (base) {
          const start = base.index! + base[0].indexOf(base[1]) + 1;
          index.paths.push({ path: base[1].slice(1, -1), kind: "target", line: number, start, end: start + base[1].length - 2 });
        }
        const from = line.match(/\bfrom\s+("[^"]*"|'[^']*')/);
        if (from) {
          const start = from.index! + from[0].indexOf(from[1]) + 1;
          const source = from[1].slice(1, -1);
          const path = found[0] ? mirroredSource(source, joinPath(frame?.dir, found[0].value)) : source;
          index.paths.push({ path, kind: "from", line: number, start, end: start + from[1].length - 2 });
        }
        return;
      }
      default:
        if (stack.length && keyword && !KEYWORDS[keyword]) {
          const start = line.indexOf(keyword);
          index.refs.push({ name: keyword, kind: "template", line: number, start, end: start + keyword.length });
          // `name words {`: a call for each line inside.
          if (/(^|\s)\{$/.test(rest.trim()) || rest.trim() === "{") stack.push({ kind: "args", owner: frame?.owner, ownerKind: frame?.ownerKind, dir: frame?.dir });
        }
    }
  });
  return index;
}

/** The definition or reference under a position. */
export function symbolAt(index: Index, line: number, character: number): { name: string; kind: RefKind; definition: boolean } | undefined {
  const within = (s: Span) => s.line === line && character >= s.start && character <= s.end;
  for (const t of index.tasks) if (within(t)) return { name: t.name, kind: "task", definition: true };
  for (const t of index.templates) if (within(t)) return { name: t.name, kind: "template", definition: true };
  for (const v of index.vars) if (within(v)) return { name: v.name, kind: "var", definition: true };
  for (const r of index.refs) if (within(r)) return { name: r.name, kind: r.kind, definition: false };
  return undefined;
}

/** The variable definition a reference on `line` resolves to: the enclosing task's own first, then top level. */
export function resolveVar(index: Index, name: string, line: number): VarDef | undefined {
  const owner = index.lines[line]?.owner;
  return index.vars.find((v) => v.name === name && v.owner === owner && owner !== undefined) ?? index.vars.find((v) => v.name === name && v.owner === undefined);
}
