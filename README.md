# Taskpod

Taskpod runs tasks from a declarative `.task` file. Tasks declare what they
need, and everything that can run in parallel does. Checks like
`unless pacman -Q zsh` make tasks idempotent, so running a file again only
does what's missing, and `--diff` shows what that would be, or tells you the
system already matches.

```sh
sudo template pkg lock pacman {   # one package install at a time
    unless pacman -Q {{ args }}
    run yay -S --needed --noconfirm {{ args }}
}

task bluetooth {
    pkg bluez-utils
    unless systemctl is-enabled -q bluetooth
    run sudo systemctl enable --now bluetooth
}

task config {
    file "~/.config/code-flags.conf" "--ozone-platform=wayland\n"
}
```

See [spec.task](spec.task) for the whole syntax, and [build.task](build.task)
for a small real example.

## Usage

```sh
taskpod [FILE]             # run every task that isn't manual (FILE defaults to main.task)
taskpod FILE -D            # diff: compare with the system, show only what would change
taskpod FILE -d            # dry run: every task and step, and what would change
taskpod FILE --pull        # bring changes made on the system back into the task files
taskpod FILE -u            # undo every task; -u -r a: task a and its subtasks; -u -D: only show it
taskpod FILE -H pi@rpi     # configure another machine over SSH
taskpod FILE -r a b        # run tasks a and b, and what they need
taskpod FILE -i a          # what task a would do
taskpod FILE -l            # list tasks
taskpod FILE -g            # task graph: each task with what runs before it (with -r: only those)
taskpod FILE -g dot        # the graph for Graphviz (| dot -Tsvg > tasks.svg), or -g mermaid
taskpod FILE --sources     # every file it reads (includes, env, secrets, `from` files) and secrets used, by file
taskpod FILE --check       # find mistakes: unknown names, missing files, unused variables
taskpod FILE --secrets s.yaml  # secrets for {{ secrets.name }}, see below
taskpod FILE -s a          # skip task a
taskpod FILE -j 4          # at most 4 tasks at once (default: one per CPU, at most 6 with -H)
taskpod FILE -v            # stream every command and its output
taskpod FILE --plain       # no live display, output prefixed by task
taskpod FILE -D --json     # the diff as JSON, for editors
taskpod FILE -D --no-secrets  # don't decrypt: steps that need secrets show as not checked
taskpod FILE -D --root     # let the diff read as root (asks for sudo once), still changing nothing
```

Diffs and dry runs run the `if` and `unless` checks (which shouldn't change
anything), compare files byte for byte, mode and owner (through symlinks, as
writes go), and show unified diffs. When the text is the same, they say what
differs instead: the encoding or byte order mark, line endings, or the final newline.
`--json` prints the result of a diff or dry run (`-d`) as one JSON document
on stdout, with plain text and secrets hidden, instead of the usual output;
it never asks anything. `--no-secrets` keeps a check from decrypting secrets
(no PIN or key touch): a step that needs one is reported as not checked, and
so is a task whose `if`, `unless` or variables need one. Checks never use
sudo on their own, so a `sudo` step's file that only root can read (or one in a
directory only root can enter) shows as unreadable; `--root` asks for sudo once
and reads those as root, along with root's undo journal. The `if` and
`unless` checks still run as you, and nothing is written.

A task that fails or is stopped after changing something (a failing command,
Ctrl-C, a lost connection) still owes its `changed` steps and subtasks, like
restarting a service after its config file. taskpod records that in its journal
on the machine before the change, so the next run does them even though the
files are up to date by then, and `-d` and `-D` show them. Secrets that a
task's own steps use (outside blocks and template calls) are decrypted before
it changes anything, so a wrong PIN fails it with nothing half done.

While running, each task gets a live spinner showing its latest output above
an overall progress bar; a failed task prints its last output. Questions
(`ask`, `confirm`, `choose`, `input`) pause the display. Commands that use
`sudo` make taskpod authenticate once, through sudo itself so security keys
work, and keep the credentials fresh, so parallel tasks never prompt at the
same time. Tasks marked `interactive` run alone with the terminal.

Commands run in the background of the terminal, so one that asks on it anyway
(a tool that runs `sudo -k`, doas, su, a security key touch, a question) is
stopped at once instead of waiting behind the display. In a task or block
marked `terminal` (or `sudo`) it then gets the terminal, one task at a time,
while other tasks keep running; anywhere else the step fails, saying it
wanted the terminal.

## Pulling changes back

Changed a config on the system and want to keep it? `--pull` goes the other
way: it compares every file step with the system (running `if` and `unless`
checks like a diff, but no commands) and brings the system's version back
into your task files, asking about each file. `--pull -D` shows the diffs
without writing anything, `--pull -d` lists every file, and `--pull --yes`
takes everything without asking.

- A `from "path"` file gets the system's copy (decoded to UTF-8 when it has
  an `encoding`). A `directory` step pulls each of its files, and copies files
  that are only on the system into the source directory: only from directories
  the source has too, and not ones another step of the task writes.
- Inline content is rewritten in the task file. If it uses `{{ variables }}`,
  changed plain lines are pulled and changed lines with a variable are shown
  for you to edit by hand, so values never end up in your task files. Lines
  holding a secret value are never pulled, wherever they are.
- A different mode updates (or adds) the step's `mode`, and a different owner
  the step's `owner` (when it has one). One written with a `{{ variable }}` is
  left alone, with a note. A file in another encoding (a different
  byte order mark, or text the step's encoding can't hold) updates or adds
  `encoding`. Files missing on the system are left alone.

A template's content is shared by every call, so a pulled change applies to
all of them; two calls wanting different content is reported as a conflict.

## Undo

`taskpod main.task --undo` (`-u`) undoes every task, `-u -r name` one task and
its subtasks (not what it needs, which other tasks may use). A task that other
tasks still need isn't undone on its own: taskpod names them, and you add them
to `-r` to undo them too. `-u -D` and `-u -d`
show what it would do. Tasks that need another go first, subtasks before their
parent, and inside a task the steps run last first.

- **Files** go back to what they were before taskpod first wrote them. Before
  each first write, taskpod records the old file in a journal on the machine
  it configures: its content (with its sha256 and size), mode, owner (names and
  ids) and modification, change and creation times, or that there was no file.
  Undo puts back the content, mode, owner and modification time; whether a file
  is already as it was depends on its content, mode and owner, never its times.
  Files written before the journal existed have no record: mark the ones
  taskpod created `new` and undo deletes them, otherwise undo reports them. A
  file changed since taskpod wrote it is asked about (`--yes` undoes it anyway).
- **The journal** is two SQLite databases (SQLite is built into taskpod, nothing
  needs installing): `~/.local/state/taskpod/journal.db` for what taskpod
  changed as you, and `/var/lib/taskpod/journal.db`, mode 600 and owned by root,
  for what it changed as root (`sudo` steps and ones with an `owner`), since old
  root files may hold anything. Settings go in yours. taskpod reads a database
  as a file (through sudo or SSH like any other), works on it in memory, and
  writes the whole file back beside it and renames it over, so nothing else is
  left on the machine. Two taskpod runs on the same machine at once can lose
  each other's records. Without `--root`, a check can't read root's journal, so
  it says what undo would do if the journal has a record.
- **Commands** can't be undone by themselves. `undo` says how, like `run`:

  ```
  template pkg {
      unless pacman -Q {{ args }}
      run yay -S --noconfirm {{ args }}
      undo yay -Rns --noconfirm {{ args }}
  }
  ```

  Each `undo` runs where it stands as the steps are walked backwards, so one at
  the end of a task runs before the task's files are removed (`docker compose
  down` before deleting `compose.yml`). A block with commands and no `undo` is
  reported as not undoable, unless it says `keep`: leave it as it is (a system
  update, data directories). `keep` on a file step leaves the file.
- **Reactions**: a `changed` block (or `changed run <command>`) with only
  commands, like a restart after its config file changed, runs again once the
  files, lines and settings right before it are undone (back to the command or
  template call before them, like the package install), if that changed
  something: the service picks up its old config before its package goes. One
  with an `undo` runs that instead, where it stands.
- **Settings**: a `setting` records what its `get` printed before taskpod first
  ran its `set`, and undo sets that again.
- **Directories**: a `directory` without `from` that taskpod made is deleted
  once it's empty (otherwise reported and left), and one that was there gets
  its mode and owner back; `keep` leaves it.
- **Lines**: the journal records each line taskpod added or replaced (and
  files it created from a `base`), so undo takes out only those, puts back a
  replaced line, and asks about a line changed since. A line with no record
  is reported and left, unless the step says `new`; `keep` leaves it.
- **Dropped files**: the journal also keeps which files each task wrote, so one
  taken out of the task file (or out of a `directory`'s source, or with another
  version in its path) is undone on the task's next run, without a step to
  remove it. Only if taskpod wrote it, it hasn't changed since, and no task
  still writes it; `keep` leaves it. Undo a whole task before deleting it.
- **Checks**: an `if` still says where a task applies; an `unless` says when
  there's something to undo, since its check passes when the task is done.

## Checking a task file

`taskpod FILE --check` finds mistakes before anything runs, and reports all of
them at once, with their place and a suggestion:

```
error: main.task:12:17: unknown variable 'versions.uv.versoin', did you mean `versions.uv.version`?
```

It looks at every task, whatever its guards say, and at the files a `template`
step fills in. Errors are syntax mistakes, unknown tasks, templates, variables
and secrets, and `from` files that don't exist. Warnings, which don't make it
fail, are variables, parameters and templates nothing uses, two tasks that
write the same path differently, and environment variables that aren't set
here. Files outside the main file's directory may be shared with other task
files, so what's unused in them isn't reported.

It decrypts nothing (sops leaves the names of secrets readable) and doesn't
connect to other machines. The only commands it runs are the checks of
`include ... if`, and it reads the files those skip too.

Environment variables are `{{ env.NAME }}`. Up to 0.24, an unknown `{{ NAME }}`
was looked up in the environment too, so a typo could go unnoticed.

## Remote machines

`taskpod main.task --host pi@raspberrypi` (or a `Host` from `~/.ssh/config`)
configures another machine over SSH. Taskpod doesn't need to be installed
there, only `sh` and the usual coreutils. The task file, variables, prompts
and secrets are handled locally, and everything that touches the system runs
remotely: `run` commands, `if`/`unless` checks, `$( )` variables, and file
reads and writes. `~`, `{{ home }}` and `{{ user }}` are the remote ones, and
commands run in the remote home unless a task sets `workdir`. Diffs, dry runs
and `--pull` work the same way.

SSH connects once (asking for a password or a key touch if it needs to), and
every command reuses that connection. Commands are sent over stdin, so they
and the secrets in them don't show up in `ps` of the ssh process, though the
remote shell has them in its command line, like locally. If sudo on the
remote machine needs a password, taskpod asks for it once and keeps it in
memory; each command that runs then gets a `sudo` that's given the password
through an askpass helper in a private temporary directory, removed when the
command ends. Scripts that call `/usr/bin/sudo` by its full path bypass that.
`--host` needs a Unix system to run on.

## Versions in one file

`vars` loads a YAML (or JSON) file as variables, so every version, checksum
and image digest can live in one place, separate from the tasks that use
them:

```yaml
# versions.yaml
uv:
  version: 0.13.9
  sha256: 0797542018e541a9288855df555c8077eed06f7a47d206362030480e8ecc9f3d
images:
  gitea: gitea/gitea:1@sha256:87a67ee09d3ae0d1df5fda5dcda3e2a1f9236a45b0a59025d6e00e46adc43bef
```

```sh
vars "versions.yaml" as versions

task uv {
    file "/var/cache/uv.tar.gz" sudo \
        url "https://github.com/astral-sh/uv/releases/download/{{ versions.uv.version }}/uv-aarch64-unknown-linux-gnu.tar.gz" \
        sha256 "{{ versions.uv.sha256 }}"
}

task gitea {
    # `template` fills in {{ }} in a copied file: image: {{ versions.images.gitea }}
    file "~/gitea/compose.yaml" template from "files/gitea/compose.yaml"
}
```

Nested keys join with dots, after the name given with `as`. Values are used
as written. In VS Code, Ctrl+click on a variable goes to its key in the file.

A source that ends in `/` has the step's own path under it, with the home
directory as `home`, and `in` runs steps in a directory, where their relative
paths start too. So with `files/` laid out like the machine, this copies
`files/home/gitea/compose.yaml`:

```sh
task gitea {
    in "~/gitea" {
        file "compose.yaml" template from "files/"
        changed run docker compose up -d
    }
}
```

`mode` and `owner` can hold variables too, as in `owner {{ user }}:app mode {{ bits }}`.

## Secrets

Secrets live in a [sops](https://github.com/getsops/sops)-encrypted file,
which is safe to commit next to your task files, and are used as
`{{ secrets.name }}`:

```sh
secrets "secrets.yaml"     # or: taskpod main.task --secrets secrets.yaml

task wifi {
    file "/etc/iwd/home.psk" mode 600 sudo """
        [Security]
        Passphrase={{ secrets.wifi.password }}
        """
}
```

Nested keys join with dots. Taskpod runs `sops` the first time a secret is
used, so tasks that don't use secrets, `--check` and `--list` need no key, and
a task that installs sops can run first. Decrypted values stay in memory and
are shown as `••••` in everything taskpod prints, including diffs. Output of
`interactive` tasks goes straight to the terminal and isn't hidden.

To set it up with an [age](https://github.com/FiloSottile/age) key:

```sh
sudo pacman -S sops age
mkdir -p ~/.config/sops/age
age-keygen -o ~/.config/sops/age/keys.txt   # back this file up somewhere safe
# Tell sops which key encrypts files here, using the public key age-keygen printed:
printf 'creation_rules:\n  - age: age1...\n' > .sops.yaml
sops secrets.yaml                           # opens your editor, saves encrypted
```

Or keep the key on a security key, so decrypting needs the key, its PIN and
a touch (asked once per run). Which age plugin depends on the key:
`ykman info` shows whether it has PIV.

- Any FIDO2 key, such as a YubiKey Security Key:
  [age-plugin-fido2-hmac](https://github.com/olastor/age-plugin-fido2-hmac)
  (`yay -S age-plugin-fido2-hmac`). `age-plugin-fido2-hmac -g` prints an
  `age1fido2-hmac1...` recipient; put the identity it prints, or
  `age-plugin-fido2-hmac -m` if you chose no separate identity, in
  `~/.config/sops/age/keys.txt`.
- A YubiKey with PIV (YubiKey 5):
  [age-plugin-yubikey](https://github.com/str4d/age-plugin-yubikey)
  (`pacman -S age-plugin-yubikey`). `age-plugin-yubikey` creates the key and
  prints an `age1yubikey1...` recipient, and
  `age-plugin-yubikey --identity >> ~/.config/sops/age/keys.txt` sets up sops.

Then use the recipient in `.sops.yaml`. Add a second
recipient as a backup, a spare YubiKey or a plain age key kept offline,
separated by commas: losing the only key means losing the secrets.

### Several files, one touch

Each sops file is unlocked on its own, so with a security key, every
secrets file costs a PIN and a touch. To unlock them all at once, make an age
key that's itself encrypted to the security key (plus the backup), and
encrypt the files to it too:

```sh
# Prints the new public key; the private key only ever goes to age, encrypted.
age-keygen | age -r age1fido2-hmac1... -r age1backup... -o taskpod.key.age
# Check: prints the same public key.
age -d -i ~/.config/sops/age/keys.txt taskpod.key.age | age-keygen -y
# Add the new public key to the recipients in .sops.yaml, then for each file:
sops updatekeys -y secrets.yaml
```

Then add `age-key "taskpod.key.age"` to the task file (it's encrypted, so
commit it). Taskpod decrypts it with `age` once, using the identity sops
would use (`SOPS_AGE_KEY_FILE` or `~/.config/sops/age/keys.txt`), keeps it in
memory and gives it to each `sops` in `SOPS_AGE_KEY`, with sops' own key file
hidden so the security key isn't asked again. A file that isn't encrypted to
it yet is unlocked the usual way, with a hint to run `sops updatekeys`.
Since the security key stays a recipient of every file, plain `sops` keeps
working as before.

A secret used inside a `run` command is part of that command line, which
other users on the machine can see while it runs; writing it into a file
with `file ... mode 600` avoids that.

## Install

Arch Linux, from [dist/arch/PKGBUILD](dist/arch/PKGBUILD):

```sh
cd dist/arch && makepkg -si
```

Or with [just](https://github.com/casey/just): `just install` builds and
installs the Arch package and the VS Code extension, `just arch` or
`just vscode` one of them (`just` lists every recipe).

Debian and Ubuntu, with [cargo-deb](https://github.com/kornelski/cargo-deb):
`cargo deb` (or `just deb`) builds `target/debian/taskpod_*.deb`, which
`sudo apt install ./target/debian/taskpod_*.deb` installs.

Anywhere else with Rust: `cargo install --path .`

[GitHub releases](https://github.com/Moudoux/taskpod/releases) have prebuilt
binaries for macOS (arm64) and Linux (arm64), a `.deb` and an Arch package for
Linux x86_64, and the VS Code extension. CI creates the release for the
version in `Cargo.toml` when a push to `master` has a version without one.

Latest CI builds of `master` (zip files, through [nightly.link](https://nightly.link),
since GitHub only lets signed-in users download build artifacts):

- [macOS arm64 binary](https://nightly.link/Moudoux/taskpod/workflows/ci/master/taskpod-macos-arm64.zip)
- [Linux arm64 binary](https://nightly.link/Moudoux/taskpod/workflows/ci/master/taskpod-linux-arm64.zip)
- [Debian package (x86_64)](https://nightly.link/Moudoux/taskpod/workflows/ci/master/taskpod-deb.zip)
- [Arch package (x86_64)](https://nightly.link/Moudoux/taskpod/workflows/ci/master/taskpod-arch.zip)
- [VS Code extension (.vsix)](https://nightly.link/Moudoux/taskpod/workflows/ci/master/taskpod-vscode.zip)

Or signed in, from the [latest CI runs](https://github.com/Moudoux/taskpod/actions/workflows/ci.yml?query=branch%3Amaster).

## VS Code

[editors/vscode](editors/vscode) has an extension with highlighting,
completion, hover docs, go to definition, diagnostics, run buttons and live
checks, which show above each task whether this system matches it. CI
builds it as a `.vsix`, attached to releases, and the
[latest build of master](https://nightly.link/Moudoux/taskpod/workflows/ci/master/taskpod-vscode.zip) is a download away; to build it yourself:

```sh
cd editors/vscode && bun install && bun run package
code --install-extension taskpod-*.vsix
```

or `just vscode`, which installs the version just built.

## JetBrains syntax highlighting

[Task.xml](Task.xml) is a file type for JetBrains IDEs: copy it to the IDE's
`filetypes` config directory.
