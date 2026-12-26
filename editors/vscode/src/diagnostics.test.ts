import { expect, test } from "bun:test";
import { needsIncluder, parseProblems, quotedName } from "./diagnostics";

test("reads errors and warnings with their places", () => {
  const output = [
    "error: /a/main.task:4:17: unknown variable 'x.y', did you mean `x.z`?",
    "warning: /a/main.task:9:2: task 'b' writes ~/x too, differently from task 'a' (/a/main.task:2)",
    "error: /a/main.task:3: old style",
    "✗ main.task has 2 errors, 1 warning",
  ].join("\n");
  expect(parseProblems(output)).toEqual([
    { severity: "error", file: "/a/main.task", line: 4, column: 17, message: "unknown variable 'x.y', did you mean `x.z`?" },
    { severity: "warning", file: "/a/main.task", line: 9, column: 2, message: "task 'b' writes ~/x too, differently from task 'a' (/a/main.task:2)" },
    { severity: "error", file: "/a/main.task", line: 3, column: 1, message: "old style" },
  ]);
});

test("knows what only a file that includes this one can tell", () => {
  for (const message of ["task 'a' needs unknown task 'b'", "unknown directive or template 'pkg'", "unknown variable 'x'", "no secret 'x' in a.yaml", "template 'pkg' is never used"]) {
    expect(needsIncluder(message)).toBe(true);
  }
  expect(needsIncluder("invalid octal mode '9'")).toBe(false);
  expect(needsIncluder("/x doesn't exist")).toBe(false);
});

test("matches messages about the same name", () => {
  expect(quotedName("Unknown variable 'x', it isn't defined")).toBe("x");
  expect(quotedName("unknown variable 'x', did you mean `y`?")).toBe("x");
  expect(quotedName("task 'a' needs unknown task 'b'")).toBe("b");
  expect(quotedName("no secret 'a.b' in s.yaml")).toBe("a.b");
});
