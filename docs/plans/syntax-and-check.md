# Plan: stricter `--check`, shorter file steps, and migrating system-config

Goal: catch mistakes in task files before anything runs, and take the repeated
paths, owners and modes out of stack tasks. Then move every task file in
`~/Documents/Code/system-config` to the new syntax.

The ideas come from comparing taskpod with nami (https://namios.dev/language),
whose files are checked for unknown and unused names before an apply.

## Status (2026-12-26)

- **Part 1 is built**, as 0.25.0 (14a2c3f): `src/check.rs`, `src/diag.rs`, error recovery in the
  parser, `{{ env.NAME }}` instead of the environment fallback, and the extension. All five main files of
  system-config pass it without errors or warnings.
- **Part 2 is built** in the same version: `in "dir" { }`, `from "files/"` for `file` and
  `directory`, and variables in `mode` and `owner`. Alex approved the syntax, including the new meaning of a
  trailing slash on a `directory` source.
- **Part 3**: the task files, docs and the `pi-new-app` skill are migrated in system-config. Applied
  in containers with stubs and dummy secrets, old and new give the same files, owners, modes and docker calls. `-D --no-secrets`
  against the three servers shows nothing from the migration. Left: the full `-D` with the security key, and
  `images.task` and `stack-image.task`, once the Pi has 0.25.0. `services/` had nothing to change.

system-config's systemd reload fixes are committed (99c5ace).

Decided for `--check`:

- "Unused" only covers files in the main file's directory or below, and never `vars` or `env` files.
- A skipped `include ... if` is read in another pass, one at a time.
- A missing `from` outside the task file's directory (`~`, absolute) is a warning, since a task may make it.
- `pi/files/home/image-deploy/images.task` can't be checked in the repo: its `versions.yaml` is only on the Pi.

## What was measured

On taskpod 0.24.3, with small test files:

- `--check` says "valid" for: an unknown variable, a misspelled `vars` key
  (`{{ versions.uv.versoin }}`), a `from` file that doesn't exist, two tasks writing
  different content to the same file, and unused variables and templates.
- `-D` does find unknown variables ("unknown variable 'x'"), but only in steps it reaches.
- `--check` stops at the first error.
- `mode {{ mode }}` is a parse error ("expected a file mode but found '{'").
- A relative path in a `file` step already follows the block's `workdir`.
- A template's `needs` reach the calling task, also in `-g`.

In system-config's task files (2874 lines):

| Pattern | Count |
|---|---|
| `file` steps | 199 |
| `file`/`directory` steps with `from` | 113, of which 109 mirror the destination under `files/` |
| `owner <x>:container-app` | 45 |
| `sudo owner <x>:container-app mode 640` | 19 |
| `directory ... owner container-app:container-app ... keep` | 20 |
| calls of the `compose` template | 23, 11 with `--force-recreate` |

The four that don't mirror are the LAN CA (arch and pi) and docker-api's
`nginx.conf` and `inspect.js` (oracle), which come from `pi/files`.

## Part 1: a stricter `--check`

Do this first: it protects the migration.

Errors:

- An unknown variable, anywhere: strings, `run` scripts, checks, call arguments,
  template defaults, and `from` files with `template`. Also in tasks and blocks whose
  guards would skip them.
- A misspelled key of a `vars` file.
- A misspelled `secrets.` name, without decrypting: sops leaves the key names in YAML
  and JSON readable. Read only the names, and never print a value, encrypted or not.
- A `from` file or directory that doesn't exist.

Warnings:

- Variables and templates that nothing uses.
- Two tasks writing the same path.

And:

- Report every mistake in one run, in the `error: file:line:col: message` form the
  VS Code extension parses, with "did you mean `x`?" when a name is close.

Watch out for:

- **Environment variables.** Unknown names fall back to the environment
  (`Scope::lookup`, `src/vars.rs`), so any typo might be one. Proposed: `{{ env.HOME }}`,
  and no fallback. This breaks existing files, so it's a documented breaking change.
  No upper-case `{{ NAME }}` is used in system-config's task files. `env ".env"` files
  define ordinary variables and stay as they are.
- **Positional arguments.** A missing `{{ 1 }}` is empty on purpose.
- **Shared files.** `debian/common.task`, `oracle/common.task` and `oracle/versions.yaml` serve
  several machines, so something unused on one isn't a mistake. Only warn about names
  defined in the main file's own directory, or find a better rule. Don't warn
  about unused `versions.yaml` keys at all unless that works out.
- **Same path twice** is fine in the two branches of an `if`/`else`, and possibly under
  different guards. That's why it's a warning.
- **Conditional includes** (`include "kde.task" if ...`) are checked on this machine during
  parsing. Decide whether `--check` should read them anyway.
- `--check` must stay offline: no SSH, no sops, no commands beyond what parsing does now.

Where: `TaskFile::link` and `check_calls` (`src/ast.rs`) check references now and `bail!` at the
first. `Scope::known` (`src/vars.rs`) resolves names without running anything, and
`src/exec/sources.rs` already walks `from` files and secret names through templates and
variables. `main.rs` prints "is valid" right after parsing.

## Part 2: syntax

### `in "dir" { }`

A block whose steps run in, and whose relative paths are under, `dir`. Today that needs a
guard, since a plain block doesn't exist:

```
in "~/stacks/tidemark" {
    file "compose.yml" template from "files/"
}
```

It's a block with only a `workdir`, so most of the executor is there (`in_workdir`,
`src/exec/step.rs`). To check: `changed` inside it sees changes made earlier in the block and
before it, a template call inside it starts in `dir`, and `dir` may not exist yet when its
first `file` step makes it.

### `from "files/"`

A source ending in `/`, on a `file` step, means the destination's path under that directory:
`/etc/x` is `files/etc/x`, `~/x` is `files/home/x`. It works with relative paths inside `in`.
For `directory`, where `from "files/x/"` may already mean the directory itself, look at what
a trailing slash does now before giving it a meaning.

`--check` and `--sources` don't connect to the machine, so they can't know the remote home:
map `~` as written there. A path that needs a `$( )` variable can't be checked: skip it.
`--pull` must write to the resolved source.

### Variables in `mode` and `owner`

`FileStep::mode` is an `Option<u32>` filled in while parsing. Accept `mode {{ mode }}`, checked when
it's worked out. Check whether `owner` takes a variable already. `--pull` rewrites both, so it
must leave ones with a variable alone and say so.

### Every place to update

Parser, `ast.rs`, executor, `--undo`, `--pull`, dropped files (`block_paths` in
`src/exec/step/dropped.rs`), `--sources`, `--json`, `spec.task`, `README.md`, `CLAUDE.md`, and the
extension (`index.ts`, `docs.ts`, the TextMate grammar, `Task.xml`), with tests for each.

## Part 3: migrate system-config

Read its `CLAUDE.md`, and the one in each folder, first. Covers every `.task` file in `arch/`, `debian/`, `pi/`,
`oracle/` and `services/`. Leave `nix/` alone.

1. Run the new `--check` on all five main files and fix what it finds.
2. Use `from "files/"` where the source mirrors the destination.
3. Add templates for what the stacks repeat: a key only the app reads
   (`container-app:container-app`, 600), a secret the container reads (640) and a data directory
   (`container-app:container-app`, `keep`). They get `needs userns`, so stacks no longer list it.
   Host users differ: `pi` on the Pi, `ubuntu` on Oracle. Exceptions
   to keep: files for `container-root`, and the data directories' different modes.
4. Put stack tasks in `in "~/stacks/<name>" { }`.
   The `compose` template takes a directory now; let it default to the current one.
5. Update the docs that show the syntax: the `CLAUDE.md` files, READMEs, and the skills in
   `arch/files/home/.claude/skills`, above all `pi-new-app`, which writes new stack tasks.

`tidemark` should end up about like this:

```
task tidemark "Mood diary" needs docker-networks lan-ca noswap {
    in "~/stacks/tidemark" {
        file "compose.yml" template from "files/"
        stack-image tidemark "{{ versions.images.tidemark }}"
        app-key tidemark.key "{{ secrets.tidemark.encryption_key }}"
        app-secret oidc-client-secret "{{ secrets.tidemark.oidc_client_secret }}"
        app-data data
        compose
    }
}
```

Keep the comments that say why, and move one that every stack repeats (files are written before
compose, or Docker mounts a directory there) to the template.

**The Pi has its own taskpod** for automatic deploys, pinned in `pi/versions.yaml` (`taskpod`). It runs
`pi/files/home/image-deploy/images.task` and `stack-image.task`. Leave those two in
syntax the pinned version knows until the new version is released, pinned
and applied on the Pi. The Arch machine needs the new version installed before the rest is applied.

**The migration must change nothing on the machines.** Before and after, compare each main file's
`taskpod main.task -D --json --no-secrets` (with `-H` for the servers): same paths, modes, owners and
outcomes. `--no-secrets` leaves steps with secrets unchecked, so compare those by reading the diff
of the task files; Alex runs the full `-D` with the security key.

## Unit files

Found on the way, for new or changed tasks: `service` and `user-service` do nothing for a unit
that's already enabled, so a task that writes a unit file needs a reload. Tested with user
units, for apply, edit and undo:

```
file "/etc/systemd/system/x.service" sudo from "files/etc/systemd/system/x.service"
changed run sudo systemctl daemon-reload
service x.service
changed run sudo systemctl try-restart x.service
```

`daemon-reload && try-restart` in one step before `service` fails in an undo: it runs again once the
unit is gone, and `try-restart` exits 5. A timer needs only the `daemon-reload`.

## Not in this plan

Discussed, not decided:

- Undoing packages and services taken out of a task file. It has to work per word, since
  `pkg a b c` is one call.
- `changed revert-after 10min { }`, for the three hand-built rollback timers (ufw on the Pi, ufw
  and sshd on Oracle).
- `--wait --wait-timeout 120` in the shared `compose` template, as in `images.task`.

Decided against: imports like `from pacman import x`, and config files written as blocks.
