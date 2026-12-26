// Reads what `taskpod --check` prints. No vscode imports, so it's unit tested.

export interface Problem {
  severity: "error" | "warning";
  file: string;
  /** From 1. A whole file's problem is on its first line. */
  line: number;
  column: number;
  message: string;
}

export function parseProblems(stderr: string): Problem[] {
  const problems: Problem[] = [];
  for (const text of stderr.split(/\r?\n/)) {
    const m = text.match(/^(error|warning): (.+?):(\d+)(?::(\d+))?: (.*)$/);
    if (m) problems.push({ severity: m[1] as Problem["severity"], file: m[2], line: Number(m[3]), column: Number(m[4] ?? 1), message: m[5] });
  }
  return problems;
}

/** Problems that may only mean a name is defined, or used, in a file that includes this one. */
const NEEDS_INCLUDER =
  /needs unknown task '|^unknown (directive or template|variable) '|^no secret '|no secrets file is given|^(variable|parameter|template) '.*' is never used$/;

export const needsIncluder = (message: string): boolean => NEEDS_INCLUDER.test(message);

/** The first name a message quotes, to tell if two are about the same thing. */
export const quotedName = (message: string): string | undefined => message.match(/(?:^no secret|unknown [\w ]+) '([^']+)'/i)?.[1];
