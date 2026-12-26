# Taskpod

A declarative task runner written in Rust. Task files (`.task`) declare tasks
with dependencies; tasks run in parallel, and `if`/`unless` checks make them
idempotent. Its main use is setting up an Arch system from
[system-config](https://github.com/Moudoux/system-config)'s `main.task`.

[spec.task](spec.task) is the language reference, keep it in sync with the parser.

## Layout

- `src/parser.rs`: line-based parser (statements end at the line end, `\` continues).
  Definitions take flags before `task`/`template`, a template's `(params)` or a task's description
  string after the name, then `needs`/`lock` (`Parser::definition`); the same directives in the body
  still work and add up. A template call ending in `{` and a `lines "path" {` block are expanded
  here into one `Step::Call` / `Step::Line` per line. `secrets` globs its file name (`glob`).
  `vars` loads YAML into literal variables (`load_vars_file`, flattened by `secrets::flatten`).
  `run` lines and `run { }` blocks are raw shell; brace matching in blocks skips quotes and comments.
  Checks (`if`/`unless`/`wait until`, `Parser::check`) are shell unless the whole check is a built-in
  (`CheckKind`: `exists`, `which`, `$( )` comparisons), run by `parser::check_passes`.
- `src/ast.rs`: the parsed file, `link()` checks references and hoists template `needs` into tasks.
  Call arguments are split as written (`split_call`: quotes, `{{ }}`, `name=` for a parameter's name),
  then filled in by `CallArgs::new`; `Template::check_call` checks them.
  File encodings live here too.
- `src/diag.rs`: `Place` (where a statement is, `Block::places`), `Diagnostic` (`file:line:col: message`)
  and `did_you_mean`. The parser and `link()` collect mistakes instead of stopping (`Parser::recover` skips
  the broken statement; `TaskFile::lost` has the names that went with it, so using them isn't reported too).
- `src/check.rs`: `--check`, a walk of every task into the templates it calls, guards ignored. `Layer` mirrors
  `Scope` (keep the two in step) and `resolve` fills in texts without running anything. Files that an
  `include ... if` skips are read in another pass each. A new step or option with a text needs a `scan` here.
- `src/vars.rs`: `{{ name }}` templating, scopes, lazy `$( )` and prompt variables, how commands are spawned.
- `src/secrets.rs`: `{{ secrets.name }}` from sops files, decrypted on first use; `ui::redact`
  hides the values from everything printed (lines, spinners, diffs, errors). A script that holds one
  reaches its shell through the environment, not as an argument (`Ctx::script_arg`).
- `src/exec/mod.rs`: task selection, the parallel scheduler (job slots, named locks,
  an RwLock so `interactive` tasks run alone), summaries. Modes: run, dry run (`-d`), diff (`-D`).
- `src/exec/step.rs`: running steps: shell, files (content/mode/owner, diffs; `url` downloads with curl,
  checked by sha256), settings, template calls (named parameters: `Template::arg_vars`) and inline
  blocks (`else`: `Block::otherwise`), a block's `workdir` (`TaskRun::in_workdir`) and `wait`.
  `in "dir" {` is a block with only a `workdir` (`Block::is_plain`: its steps count as the task's own).
  A `from` ending in `/` (`FileStep::mirror`) is worked out by `source_path`; `FileMode` is a mode, or its text with variables.
  `{{ tmp }}` is a lazy `Var::Tmp`, one per task run and template call (`vars::tmp_vars`). In an undo, `changed`
  reactions (`Block::is_reaction`) run again after the file/line/setting steps before them.
  With `--pull` (`Options::pull`, combined with the Run/DryRun/Diff mode) file steps are compared the
  other way and queue edits on `Runner::edits`, which `main` applies at the end.
- `src/exec/step/adopt.rs`: `--adopt` (`Options::adopt`), a walk like undo's (`undo_guard`) that
  records in the journal what `new` file, directory and line steps say, for what was written
  before the journal; writes only in `Mode::Run`.
- `src/exec/journal.rs`: `--undo`'s record of each file before taskpod first wrote it (content and
  everything `target::details` stats), lines, and each `setting`'s value, keyed by its `get` command
  without its secrets (`setting_key`).
  Two SQLite databases (bundled `rusqlite`) on the target machine: `~/.local/state/taskpod/journal.db`,
  and `/var/lib/taskpod/journal.db` (root only) for root writes. Each is read through `target::read`
  once per run into an in-memory connection (`Ctx::journals`) and written back whole after each change
  (`target::replace` for the user's, the root `INSTALL` for root's). `Ctx::journal` overrides the place
  (`user.db`, `root.db`), and test builds always use the task file's directory. The user's journal also keeps `fingerprints` (sha256 and stat) of
  root-only files taskpod wrote without a secret in them, which checks without root trust while the
  file's stat is the same (`TaskRun::fingerprinted`, `keep_fingerprint`). Its `owed` table
  keeps `changed` steps and subtasks that still have to run after a change (`TaskRun::owe`, written
  before the change; `settle` forgets it), for the run after one that failed. Checks read as root
  only with `--root` (`Options::root`, `TaskRun::reads_as_root`). Undo itself (`undo_task`, `undo_block`,
  `undo_file`) is in `src/exec/step.rs`; `Runner::run` reverses dependencies when `Options::undo`.
- `src/exec/step/dropped.rs`: files a task no longer has are undone before its steps (`undo_dropped`), from
  the user's journal's `written` table (`TaskRun::wrote`, saved by `save_written`). Every path in the
  task file is worked out first, guards ignored (`block_paths`), with `Scope::known`, which never runs a
  lazy variable; one it can't work out means nothing is undone. A new step that writes files needs both.
- `src/exec/graph.rs`: `--graph` (tree, dot, mermaid) of the tasks `select` picks, from the file alone.
- `src/exec/sources.rs`: `--sources`, a tree of the files a task file reads, by the file naming them:
  `TaskFile::declarations` (include/env/secrets/age-key, recorded by the parser), `from` sources and
  secret names used (through variables and template calls too). Like `--graph`, only reads the file.
- `src/exec/json.rs`: `--json` documents. `TaskRun` records each step as a `StepRecord` next to the
  printed lines; `--no-secrets` errors (`secrets::NOT_CHECKED`, matched by text since lazy variables
  stringify errors) make a step `unchecked`, or the task `Outcome::Unchecked` if a guard or variable needs one.
- `src/exec/pull.rs`: mapping system content back onto templates (plain lines only, never secrets),
  writing string literals, and applying edits by the source spans the parser records (`FileOrigin`).
- `src/exec/target.rs`: reading, stat-ing and writing files on the machine being configured, local or remote.
  Root writes (`INSTALL`, local and remote) `install` to a `.taskpod.XXXXXX` file beside the target
  and `mv` it over, so watchers never see it missing; user writes truncate in place.
- `src/remote.rs`: `--host`: one ssh master connection per run, every command a POSIX script sent over
  stdin to a fixed bootstrap. Remote sudo passwords go through an askpass helper. `Ctx::remote` is set
  before parsing, since `include ... if` checks run on the target.
- `src/exec/sudo.rs`: authenticates once through `sudo -v` and keeps credentials fresh.
- `src/tty.rs`: job control. Commands run in their own process group (`Job::spawn`), in the
  background of taskpod's terminal session (so sudo's tty-bound cache still applies), with
  `tostop` set; a watcher thread finds groups stopped by SIGTTIN/SIGTTOU (`/proc`, or `ps`
  off Linux) and kills them, or tells `Step::piped` so a `terminal`/`sudo` step gets the
  terminal (`Job::foreground`). taskpod blocks SIGTTIN/SIGTTOU in every thread, so every
  command it starts must go through `Job::spawn` or `tty::clean`, which unblock them.
  `tty::init` in `main` also passes INT/TERM/HUP/QUIT on to the jobs' groups.
- `src/ui.rs`: indicatif live display and inquire prompts; plain prefixed lines without a terminal.
- `editors/vscode/`: VS Code extension (TypeScript, built with bun). `src/index.ts` is its own
  line-based indexer of task files, separate from the Rust parser; update both when the syntax changes,
  along with the TextMate grammar, `src/docs.ts` and [Task.xml](Task.xml).
  `src/diagnostics.ts` reads what `--check` prints; its patterns follow the messages in `src/check.rs`.
  `src/project.ts` tracks which workspace files include which, so an included file is read
  together with the files above it (lookups, diagnostics, and `--check` run from those files).
  Live checks: `src/live.ts` reads `--json` (no vscode imports, unit tested), `src/checks.ts` runs
  checks for files enabled in workspace state and shows results; bump `JSON_VERSION` in both with the shape.
- `dist/arch/PKGBUILD`: Arch package, builds from the repo (`cd dist/arch && makepkg -si`).
  Its `pkgver` must match `Cargo.toml`; CI checks this.
- `[package.metadata.deb]` in `Cargo.toml`: the Debian package, built with cargo-deb (`cargo deb`, `just deb`).

## Commands

```sh
cargo fmt && cargo clippy --all-targets -- -D warnings && cargo test
cargo run -- spec.task -D          # try the example file
cd editors/vscode && bun install && bun test && bun run check && bun run package
just install                       # build and install the Arch package and the extension (justfile)
```

CI (`.github/workflows/ci.yml`) runs fmt, clippy, tests, the extension tests and builds
macOS and Linux arm64 binaries, the .deb and the Arch package (x86_64) and the .vsix. A push to
master whose `Cargo.toml` version has no `v<version>` release yet creates it with those files.

## Rules

- Tests must never call sudo. To test anything that might, put a fake `sudo` that fails
  first on `PATH`. Remote tests use a fake `ssh` that runs commands locally (`fake_remote` in
  `src/exec/tests.rs`). Write fake executables with `test_util::write_script`, which avoids
  "text file busy" races with parallel tests. Dry runs and diffs only run `if`/`unless` checks, so keep checks read-only.
- Every change to the code bumps the version, or `makepkg -si` won't install it: `version` in
  `Cargo.toml` (and `Cargo.lock`, a build updates it), `pkgver` in `dist/arch/PKGBUILD` with
  `pkgrel=1`, and `version` in `editors/vscode/package.json` (CI checks they match). Patch for
  fixes, minor for new syntax or features. Pushing a new version to master releases it. Do it before asking me to reinstall.
- `.gitignore` patterns are anchored to the root (`/test*`), so source files aren't ignored by accident.
- Pushing straight to master is fine. Commits use the GitHub noreply address set in this
  repo's git config. Commits are signed with a YubiKey, which needs a touch, so a commit
  can time out if nobody is at the key.
