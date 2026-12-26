//! The parsed form of a task file.

use crate::diag::{Diagnostic, Place, did_you_mean};
use crate::vars::{Ctx, Vars};
use anyhow::Result;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::PathBuf;

pub struct TaskFile {
    pub ctx: Ctx,
    /// The main task file.
    pub path: PathBuf,
    /// `include`, `env`, `secrets` and `age-key` statements, in the order read.
    pub declarations: Vec<Declaration>,
    pub vars: Vars,
    /// Guards that apply to the whole file.
    pub guards: Vec<Guard>,
    pub guard_places: Vec<Place>,
    pub tasks: BTreeMap<String, Task>,
    pub templates: HashMap<String, Template>,
    /// Mistakes found while parsing.
    pub errors: Vec<Diagnostic>,
    /// What the mistakes left out, so using it isn't one more mistake.
    pub lost: Lost,
    /// Whether each `include ... if` reads its file, by task file and line:
    /// what its check said, or what `--check` wants to look at.
    pub includes: HashMap<(PathBuf, usize), bool>,
    /// The files being read now, each included by the one before it.
    pub reading: Vec<PathBuf>,
}

/// Names a mistake left undefined.
#[derive(Debug, Default)]
pub struct Lost {
    /// Tasks, templates and variables.
    pub names: HashSet<String>,
    /// `vars` files that can't be read, by their `as name.`.
    pub prefixes: Vec<String>,
    /// It could be any name: an include that can't be read, for one.
    pub all: bool,
}

impl Lost {
    pub fn has(&self, name: &str) -> bool {
        self.all
            || self.names.contains(name)
            || self.prefixes.iter().any(|p| name.starts_with(p.as_str()))
    }
}

/// A file-level statement that reads another file, for `--sources`.
#[derive(Debug, Clone)]
pub struct Declaration {
    /// The task file it's in.
    pub file: PathBuf,
    pub line: usize,
    pub kind: DeclarationKind,
    /// The file it reads, resolved.
    pub path: PathBuf,
}

#[derive(Debug, Clone, PartialEq)]
pub enum DeclarationKind {
    /// `include`; `skipped` is the guard that kept it out.
    Include {
        skipped: Option<String>,
    },
    Env,
    /// `vars "file.yaml" [as name]`.
    Vars,
    Secrets,
    AgeKey,
}

#[derive(Debug)]
pub struct Task {
    pub name: String,
    pub desc: Option<String>,
    /// Tasks that must finish first, including those needed by called templates.
    pub needs: Vec<String>,
    /// For subtasks: the task this one follows. It only runs if the parent changed something.
    pub parent: Option<String>,
    /// Only runs when selected with `--run` or needed by another task.
    pub manual: bool,
    /// Gets the terminal to itself; nothing else runs at the same time.
    pub interactive: bool,
    pub workdir: Option<String>,
    pub vars: Vars,
    pub body: Block,
    pub origin: String,
    pub place: Place,
}

#[derive(Debug)]
pub struct Template {
    pub name: String,
    /// Named parameters, `template name(a, b, c="default") {`. Without
    /// parentheses, calls take any words, as `{{ args }}` and `{{ 1 }}`, `{{ 2 }}`, ...
    pub params: Option<Vec<Param>>,
    pub needs: Vec<String>,
    pub vars: Vars,
    pub body: Block,
    pub origin: String,
    pub place: Place,
}

/// A template parameter: `name`, or `name="default"` for an optional one.
#[derive(Debug, Clone, PartialEq)]
pub struct Param {
    pub name: String,
    pub default: Option<String>,
}

/// One word of a template call, as written: `{{ }}` and quotes keep spaces
/// in it, and `name=value` sets a named parameter.
#[derive(Debug, Clone, PartialEq)]
pub struct CallWord {
    /// The parameter it names, for `name=value`.
    pub name: Option<String>,
    /// The value, without its quotes.
    pub value: String,
    /// Quoted (all of it, or the value after `name=`): it stays one word
    /// once its variables are filled in.
    pub quoted: bool,
}

/// Split a template call's arguments into words, as written (before
/// variables are filled in). `'...'` and `"..."` quote, with `\"` and
/// `\\` in double quotes, and `{{ ... }}` is part of the word it's in.
/// `name=` is only taken for a parameter's name when `params` has it, so a
/// template without named parameters gets `x=y` as a word.
pub fn split_call(
    args: &str,
    params: Option<&[Param]>,
) -> std::result::Result<Vec<CallWord>, String> {
    let mut words = Vec::new();
    let mut chars = args.char_indices().peekable();
    while let Some(&(start, c)) = chars.peek() {
        if c.is_whitespace() {
            chars.next();
            continue;
        }
        let mut value = String::new();
        let mut quoted = false;
        let mut name = None;
        while let Some(&(i, c)) = chars.peek() {
            if c.is_whitespace() {
                break;
            }
            chars.next();
            match c {
                '\'' | '"' => {
                    quoted = true;
                    let mut closed = false;
                    while let Some((_, d)) = chars.next() {
                        if d == c {
                            closed = true;
                            break;
                        }
                        if c == '"' && d == '\\' {
                            match chars.peek() {
                                Some(&(_, e @ ('"' | '\\'))) => {
                                    chars.next();
                                    value.push(e);
                                }
                                _ => value.push(d),
                            }
                        } else {
                            value.push(d);
                        }
                    }
                    if !closed {
                        return Err(format!("unclosed quote in `{}`", &args[start..]));
                    }
                }
                '{' if args[i..].starts_with("{{") => {
                    let Some(len) = args[i..].find("}}") else {
                        return Err(format!("missing '}}}}' in `{}`", &args[start..]));
                    };
                    value.push_str(&args[i..i + len + 2]);
                    while chars.peek().is_some_and(|&(j, _)| j < i + len + 2) {
                        chars.next();
                    }
                }
                '=' if name.is_none() && !quoted && value.chars().all(crate::vars::is_var_char) => {
                    if params.is_some_and(|ps| ps.iter().any(|p| p.name == value)) {
                        name = Some(std::mem::take(&mut value));
                    } else {
                        value.push(c);
                    }
                }
                c => value.push(c),
            }
        }
        words.push(CallWord {
            name,
            value,
            quoted,
        });
    }
    Ok(words)
}

/// A call's arguments with their variables filled in.
#[derive(Debug, Default)]
pub struct CallArgs {
    /// `{{ args }}`: all of them, as written, filled in.
    pub text: String,
    /// The words given by position: `{{ 1 }}`, `{{ 2 }}`, ...
    pub words: Vec<String>,
    /// `name=value`s.
    pub named: Vec<(String, String)>,
}

impl CallArgs {
    /// Fill in `raw`'s variables with `expand`. An unquoted word whose
    /// variables hold spaces becomes several words, as it always has.
    pub fn new(
        template: &Template,
        raw: &str,
        expand: impl Fn(&str) -> Result<String>,
    ) -> Result<Self> {
        let mut args = CallArgs {
            text: expand(raw)?,
            ..CallArgs::default()
        };
        let words = split_call(raw, template.params.as_deref())
            .map_err(|e| anyhow::anyhow!("`{} {raw}`: {e}", template.name))?;
        for word in words {
            let value = expand(&word.value)?;
            match word.name {
                Some(name) => args.named.push((name, value)),
                None if word.quoted => args.words.push(value),
                None => args
                    .words
                    .extend(value.split_whitespace().map(String::from)),
            }
        }
        Ok(args)
    }
}

impl Template {
    /// The usage line: `name a [b]`.
    fn usage(&self, params: &[Param]) -> String {
        let names: Vec<String> = params
            .iter()
            .map(|p| match &p.default {
                Some(_) => format!("[{}]", p.name),
                None => p.name.clone(),
            })
            .collect();
        format!("{} {}", self.name, names.join(" "))
    }

    /// Check that a call gives each required parameter once, if the template
    /// names its parameters. Optional ones come last.
    pub fn check_call(&self, args: &CallArgs) -> std::result::Result<(), String> {
        let Some(params) = &self.params else {
            return Ok(());
        };
        let usage = self.usage(params);
        if args.words.len() > params.len() {
            return Err(format!(
                "template '{}' takes at most {}: {usage}",
                self.name,
                plural(params.len(), "argument")
            ));
        }
        for (i, (name, _)) in args.named.iter().enumerate() {
            if args.named[..i].iter().any(|(n, _)| n == name) {
                return Err(format!("`{name}=` is given twice"));
            }
            if params.iter().position(|p| &p.name == name) < Some(args.words.len()) {
                return Err(format!("`{name}` is given by position and as `{name}=`"));
            }
        }
        let missing: Vec<&str> = params
            .iter()
            .enumerate()
            .filter(|(i, p)| {
                p.default.is_none()
                    && *i >= args.words.len()
                    && !args.named.iter().any(|(n, _)| n == &p.name)
            })
            .map(|(_, p)| p.name.as_str())
            .collect();
        if !missing.is_empty() {
            let required = params.iter().filter(|p| p.default.is_none()).count();
            return Err(format!(
                "template '{}' needs {} ({} missing): {usage}",
                self.name,
                plural(required, "argument"),
                missing.join(", ")
            ));
        }
        Ok(())
    }

    /// Variables for one call: `{{ args }}`, `{{ 1 }}`, `{{ 2 }}`, ... and
    /// each named parameter, with its default when the call leaves it out.
    pub fn arg_vars(&self, args: &CallArgs) -> Vars {
        let mut vars = Vars::for_args(&args.text, &args.words);
        for (i, param) in self.params.iter().flatten().enumerate() {
            let named = args.named.iter().find(|(n, _)| n == &param.name);
            match (args.words.get(i).or(named.map(|(_, v)| v)), &param.default) {
                (Some(word), _) => vars.literal(param.name.clone(), word.as_str()),
                (None, Some(default)) => vars.set(
                    param.name.clone(),
                    crate::vars::Var::Template(default.clone()),
                ),
                (None, None) => {}
            }
        }
        vars
    }
}

fn plural(n: usize, word: &str) -> String {
    if n == 1 {
        format!("1 {word}")
    } else {
        format!("{n} {word}s")
    }
}

#[derive(Debug, Default)]
pub struct Block {
    pub guards: Vec<Guard>,
    /// Where each guard is written.
    pub guard_places: Vec<Place>,
    pub locks: Vec<String>,
    /// Ask for sudo credentials before running. Implies `terminal`.
    pub sudo: bool,
    /// `terminal`: a command that wants the terminal (a password, a key
    /// touch, a question) is given it, one at a time, instead of failing.
    pub terminal: bool,
    /// `keep`: `--undo` leaves what this block did in place.
    pub keep: bool,
    /// `workdir` in a template or an inline block, or `in "dir" {`: where its checks and
    /// commands run, relative to the directory around it. A task's own is
    /// [`Task::workdir`].
    pub workdir: Option<String>,
    pub steps: Vec<Step>,
    /// Where each step is written.
    pub places: Vec<Place>,
    /// `} else {` after an `if` block: run instead when its guard fails.
    pub otherwise: Option<Box<Block>>,
}

impl Block {
    pub fn push(&mut self, step: Step, place: Place) {
        self.steps.push(step);
        self.places.push(place);
    }

    /// The steps, each with where it's written.
    pub fn placed(&self) -> impl Iterator<Item = (&Step, &Place)> {
        self.steps.iter().zip(&self.places)
    }

    /// A `changed` block that only runs commands, with no `undo` and no
    /// `keep`, like a restart after a config file changed. `--undo` runs it
    /// again once the steps before it are undone, if that changed something.
    pub fn is_reaction(&self) -> bool {
        self.guards.iter().any(|g| matches!(g, Guard::Changed))
            && !self.keep
            && !self.steps.is_empty()
            && self.steps.iter().all(|s| matches!(s, Step::Run(_)))
    }

    /// A block with nothing to say about whether it runs, like `in "dir" {`:
    /// its steps are as good as the ones around it.
    pub fn is_plain(&self) -> bool {
        self.guards.is_empty() && self.otherwise.is_none()
    }

    /// What the block is shown as.
    pub fn label(&self) -> String {
        match (self.guards.first(), &self.workdir) {
            (Some(guard), _) => guard.describe(),
            (None, Some(dir)) => format!("in {dir}"),
            (None, None) => "block".to_string(),
        }
    }

    /// The inline blocks directly in this one, `else` blocks included.
    pub fn inner_blocks(&self) -> impl Iterator<Item = &Block> {
        self.steps.iter().flat_map(|step| match step {
            Step::Block(inner) => std::iter::once(inner)
                .chain(inner.otherwise.as_deref())
                .collect(),
            _ => Vec::new(),
        })
    }

    /// Whether `--undo` knows what to do about this block's commands: it has
    /// an `undo`, or says `keep`.
    pub fn undo_covers_commands(&self) -> bool {
        self.keep || self.steps.iter().any(|s| matches!(s, Step::Undo(_)))
    }
}

#[derive(Debug)]
pub enum Step {
    /// A shell script.
    Run(String),
    /// A shell script that undoes the block, only run by `--undo`.
    Undo(String),
    File(Box<FileStep>),
    /// One line in a file that's otherwise left as it is.
    Line(Box<LineStep>),
    /// A template call; the template's guards only apply to this step.
    Call {
        template: String,
        args: String,
    },
    /// A block with its own guards, e.g. `unless <check> {`.
    Block(Block),
    /// `notice "text"`: a message for me, shown under the task and again
    /// at the end of the run. Changes nothing.
    Notice(String),
    /// `setting "value" { get ...; set ... }`: a value read and written by commands.
    Setting(Box<SettingStep>),
    /// `wait "message" until <check>`: poll the check until it passes.
    Wait(Box<WaitStep>),
}

/// `wait ["message"] [timeout <seconds>] until <check>`: checked every
/// second until it passes. Changes nothing.
#[derive(Debug, Clone)]
pub struct WaitStep {
    pub message: Option<String>,
    pub timeout: Option<u64>,
    pub check: Check,
}

impl WaitStep {
    /// What it's shown as: the message, or the check.
    pub fn label(&self) -> String {
        match &self.message {
            Some(message) => format!("wait: {message}"),
            None => format!("wait until {}", self.check.text),
        }
    }
}

/// `setting "value" { get <command> set <command> }`: `get` prints the
/// current value, `set` changes it to `{{ value }}`. The journal keeps the
/// value from before taskpod first set it, so `--undo` sets that again.
#[derive(Debug, Clone)]
pub struct SettingStep {
    /// `setting name = value {`: what it's called in the output.
    pub name: Option<String>,
    pub value: String,
    pub get: String,
    pub set: String,
    /// `default "value"`: what `--undo` sets when the journal has no record,
    /// like a setting made before taskpod kept one.
    pub default: Option<String>,
    /// `--undo` leaves it as it is.
    pub keep: bool,
}

#[derive(Debug, Clone)]
pub struct FileStep {
    pub path: String,
    /// `directory`: each file in the `from` directory is written at the same
    /// place under `path`, as if it had its own step.
    pub dir: bool,
    pub source: FileSource,
    /// `from "files/"`: the source is a directory, and the content is what's in
    /// it at the step's own path: `files/etc/x` for `/etc/x`, `files/home/x`
    /// for `~/x`.
    pub mirror: bool,
    /// Permission bits, default 644 (755 for content starting with `#!`).
    pub mode: Option<FileMode>,
    /// `user` or `user:group`; only checked and set when given.
    pub owner: Option<String>,
    pub encoding: Encoding,
    /// Copy the source's bytes unchanged (a `from` file with no encoding).
    pub raw: bool,
    /// `template`: `{{ }}` in a `from` file is filled in, like inline content.
    pub template: bool,
    pub sudo: bool,
    /// `new`: the file didn't exist before taskpod, so `--undo` deletes it
    /// when there's no record of what was there.
    pub new: bool,
    /// `keep`: `--undo` leaves the file as it is.
    pub keep: bool,
    /// Where the step is written, so `--pull` can rewrite it.
    pub origin: FileOrigin,
}

/// A step's `mode`: its bits, or text with variables that gives them.
#[derive(Debug, Clone, PartialEq)]
pub enum FileMode {
    Bits(u32),
    Text(String),
}

impl FileMode {
    /// Permission bits written in octal.
    pub fn parse(text: &str) -> std::result::Result<u32, String> {
        let digits = !text.is_empty() && text.chars().all(|c| c.is_digit(8));
        digits
            .then(|| u32::from_str_radix(text, 8).ok())
            .flatten()
            .filter(|bits| *bits <= 0o7777)
            .ok_or_else(|| format!("invalid octal mode '{text}'"))
    }
}

/// `line "path" [sudo] [new] [keep] [base "path"] [match "start"]
/// [before|after "start"] "text"`: the file has this line (compared ignoring
/// spacing). With `match`, a line starting with that is this one, and is
/// replaced. Missing, it's added: before the first other line starting with
/// `before`, after the last starting with `after` (both ignoring
/// indentation), or at the end; on the wrong side, it's moved. `--undo` puts
/// back what taskpod changed, from the journal.
#[derive(Debug, Clone)]
pub struct LineStep {
    pub path: String,
    pub text: String,
    pub place: Option<LinePlace>,
    /// A file on the target machine to start from when the file is missing,
    /// like an override of a vendor file. `--undo` deletes the file once it's
    /// the same as the base again.
    pub base: Option<String>,
    /// `match "start"`: a line starting with this (ignoring indentation)
    /// counts as this step's line, and is replaced by the text.
    pub matcher: Option<String>,
    /// `new`: with no journal record, `--undo` takes it that taskpod added
    /// the line (and created the file, if it has a base).
    pub new: bool,
    /// Read and write as root; the file keeps its owner and mode.
    pub sudo: bool,
    /// `--undo` leaves the line in.
    pub keep: bool,
}

#[derive(Debug, Clone)]
pub enum LinePlace {
    Before(String),
    After(String),
}

/// Positions in the task file of a file step's parts.
#[derive(Debug, Clone, Default)]
pub struct FileOrigin {
    pub file: std::path::PathBuf,
    /// Right after the path string, where a `mode` can be added.
    pub after_path: usize,
    /// The mode's value, if given.
    pub mode: Option<Span>,
    /// The owner's value, if given.
    pub owner: Option<Span>,
    /// The encoding's name, if given.
    pub encoding: Option<Span>,
    /// The inline content's string literal, quotes included.
    pub content: Option<Span>,
}

/// A piece of source text and where it is.
#[derive(Debug, Clone, PartialEq)]
pub struct Span {
    pub start: usize,
    pub end: usize,
    pub text: String,
}

/// How a file's text is written. Copied files (`from`) are written byte for
/// byte unless an encoding is given, in which case they're read as UTF-8.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub enum Encoding {
    #[default]
    Utf8,
    Utf8Bom,
    /// UTF-16 little endian, with a byte order mark.
    Utf16Le,
    /// UTF-16 big endian, with a byte order mark.
    Utf16Be,
    Latin1,
    Ascii,
}

impl Encoding {
    pub const NAMES: &[&str] = &[
        "utf-8",
        "utf-8-bom",
        "utf-16le",
        "utf-16be",
        "latin1",
        "ascii",
    ];

    pub fn parse(name: &str) -> Option<Self> {
        Some(match name.to_ascii_lowercase().as_str() {
            "utf-8" | "utf8" => Encoding::Utf8,
            "utf-8-bom" | "utf8-bom" => Encoding::Utf8Bom,
            "utf-16le" | "utf16le" | "utf-16" => Encoding::Utf16Le,
            "utf-16be" | "utf16be" => Encoding::Utf16Be,
            "latin1" | "latin-1" | "iso-8859-1" => Encoding::Latin1,
            "ascii" | "us-ascii" => Encoding::Ascii,
            _ => return None,
        })
    }

    /// The name used in task files.
    pub fn name(self) -> &'static str {
        match self {
            Encoding::Utf8 => "utf-8",
            Encoding::Utf8Bom => "utf-8-bom",
            Encoding::Utf16Le => "utf-16le",
            Encoding::Utf16Be => "utf-16be",
            Encoding::Latin1 => "latin1",
            Encoding::Ascii => "ascii",
        }
    }

    /// The encoding of a file on the system: from its byte order mark, else
    /// UTF-8 if it's valid UTF-8, else Latin-1, which decodes anything.
    pub fn detect(bytes: &[u8]) -> Self {
        if bytes.starts_with(&[0xEF, 0xBB, 0xBF]) {
            Encoding::Utf8Bom
        } else if bytes.starts_with(&[0xFF, 0xFE]) {
            Encoding::Utf16Le
        } else if bytes.starts_with(&[0xFE, 0xFF]) {
            Encoding::Utf16Be
        } else if std::str::from_utf8(bytes).is_ok() {
            Encoding::Utf8
        } else {
            Encoding::Latin1
        }
    }

    pub fn encode(self, text: &str) -> Result<Vec<u8>> {
        Ok(match self {
            Encoding::Utf8 => text.as_bytes().to_vec(),
            Encoding::Utf8Bom => [&[0xEF, 0xBB, 0xBF][..], text.as_bytes()].concat(),
            Encoding::Utf16Le => [0xFF, 0xFE]
                .into_iter()
                .chain(text.encode_utf16().flat_map(u16::to_le_bytes))
                .collect(),
            Encoding::Utf16Be => [0xFE, 0xFF]
                .into_iter()
                .chain(text.encode_utf16().flat_map(u16::to_be_bytes))
                .collect(),
            Encoding::Latin1 | Encoding::Ascii => {
                let max = if self == Encoding::Latin1 { 0xFF } else { 0x7F };
                let name = if self == Encoding::Latin1 {
                    "latin1"
                } else {
                    "ascii"
                };
                text.chars()
                    .map(|c| match u8::try_from(c as u32) {
                        Ok(b) if u32::from(b) <= max => Ok(b),
                        _ => Err(anyhow::anyhow!("{c:?} can't be written as {name}")),
                    })
                    .collect::<Result<_>>()?
            }
        })
    }

    /// Decode for showing a diff.
    pub fn decode(self, bytes: &[u8]) -> Option<String> {
        match self {
            Encoding::Utf8 | Encoding::Utf8Bom | Encoding::Ascii => {
                let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
                String::from_utf8(bytes.to_vec()).ok()
            }
            Encoding::Latin1 => Some(bytes.iter().map(|&b| b as char).collect()),
            Encoding::Utf16Le | Encoding::Utf16Be => {
                // Without its byte order mark it's in another encoding.
                let bytes = bytes.strip_prefix(if self == Encoding::Utf16Le {
                    &[0xFF, 0xFE]
                } else {
                    &[0xFE, 0xFF]
                })?;
                if bytes.len() % 2 != 0 {
                    return None;
                }
                let units = bytes.chunks(2).map(|c| {
                    if self == Encoding::Utf16Le {
                        u16::from_le_bytes([c[0], c[1]])
                    } else {
                        u16::from_be_bytes([c[0], c[1]])
                    }
                });
                char::decode_utf16(units)
                    .collect::<std::result::Result<String, _>>()
                    .ok()
            }
        }
    }
}

#[derive(Debug, Clone)]
pub enum FileSource {
    Inline(String),
    /// Copy of a file. Relative paths are relative to the file that uses them.
    Copy(String),
    /// `url "https://..." sha256 "..."`: downloaded, and checked against the hash.
    Url {
        url: String,
        sha256: String,
    },
    /// A `directory` with no `from`: only the directory itself.
    Empty,
}

/// What `if`, `unless` and `wait ... until` check: a shell command, or one
/// of the built-in checks, which need no shell.
#[derive(Debug, Clone)]
pub struct Check {
    /// As written, with `\` continuations joined: a shell command is run as this.
    pub text: String,
    pub kind: CheckKind,
}

#[derive(Debug, Clone, PartialEq)]
pub enum CheckKind {
    /// Passes if the command (`Check::text`) succeeds.
    Shell,
    /// `exists "path"`: something is at the path, on the machine being configured.
    Exists(String),
    /// `which name`: an executable of that name is on the PATH.
    Which(String),
    /// `$(command) == "value"`: compares what the command prints, trimmed,
    /// whether or not it succeeds.
    Output {
        command: String,
        compare: Compare,
        value: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Compare {
    /// `==`
    Equals,
    /// `!=`
    NotEquals,
    /// `contains`
    Contains,
    /// `has-line`: one of its lines is the value, ignoring spaces at either end.
    HasLine,
    /// `has-words`: every word of the value is one of its words.
    HasWords,
}

impl Compare {
    pub fn matches(self, output: &str, value: &str) -> bool {
        let value = value.trim();
        match self {
            Compare::Equals => output.trim() == value,
            Compare::NotEquals => output.trim() != value,
            Compare::Contains => output.contains(value),
            Compare::HasLine => output.lines().any(|line| line.trim() == value),
            Compare::HasWords => value
                .split_whitespace()
                .all(|word| output.split_whitespace().any(|w| w == word)),
        }
    }
}

impl Check {
    /// A check that runs `command` in the shell.
    pub fn shell(command: impl Into<String>) -> Self {
        Check {
            text: command.into(),
            kind: CheckKind::Shell,
        }
    }
}

#[derive(Debug, Clone)]
pub enum Guard {
    /// Run only if the check passes.
    If(Check),
    /// Skip if the check passes.
    Unless(Check),
    /// Ask the user.
    Ask(String),
    /// `changed`: run only if an earlier step in the task changed something.
    /// Only in templates and inline blocks, where something can come before.
    Changed,
}

impl Guard {
    pub fn describe(&self) -> String {
        match self {
            Guard::If(check) => format!("if {}", check.text),
            Guard::Unless(check) => format!("unless {}", check.text),
            Guard::Ask(prompt) => format!("ask {prompt:?}"),
            Guard::Changed => "changed".to_string(),
        }
    }
}

impl Step {
    pub fn describe(&self) -> String {
        match self {
            Step::Run(script) => script.clone(),
            Step::Undo(script) => format!("undo {script}"),
            Step::Notice(text) => format!("notice {text}"),
            Step::Wait(wait) => wait.label(),
            Step::Setting(setting) => match &setting.name {
                Some(name) => format!("setting {name}"),
                None => format!("setting {}", setting.get),
            },
            Step::File(file) if file.dir => format!("directory {}", file.path),
            Step::File(file) => format!("file {}", file.path),
            Step::Line(line) => format!("line {}", line.path),
            Step::Call { template, args } => format!("{template} {args}").trim().to_string(),
            Step::Block(block) => block.label(),
        }
    }
}

impl TaskFile {
    pub fn new(ctx: Ctx, path: PathBuf) -> Self {
        TaskFile {
            ctx,
            path,
            declarations: Vec::new(),
            vars: Vars::default(),
            guards: Vec::new(),
            guard_places: Vec::new(),
            tasks: BTreeMap::new(),
            templates: HashMap::new(),
            errors: Vec::new(),
            lost: Lost::default(),
            includes: HashMap::new(),
            reading: Vec::new(),
        }
    }

    /// Add the `needs` of called templates to each task, and check references.
    pub fn link(&mut self) -> Vec<Diagnostic> {
        let mut errors = Vec::new();
        let mut templates: Vec<&Template> = self.templates.values().collect();
        templates.sort_by_key(|t| &t.name);
        for template in templates {
            let mut stack = vec![template.name.as_str()];
            self.check_calls(&template.body, &mut stack, &mut errors);
        }
        let mut hoisted = Vec::new();
        for task in self.tasks.values() {
            self.check_calls(&task.body, &mut Vec::new(), &mut errors);
            for need in task.needs.iter().filter(|n| self.is_unknown_task(n)) {
                errors.push(self.unknown_task(&task.place, &format!("task '{}'", task.name), need));
            }
            if let Some(parent) = task.parent.as_ref().filter(|p| self.is_unknown_task(p)) {
                let mut error =
                    self.unknown_task(&task.place, &format!("task '{}'", task.name), parent);
                error.at = Some(task.place.source.line_col(task.place.word(parent)));
                errors.push(error);
            }
            let mut called = BTreeMap::new();
            self.called(&task.body, &mut called);
            let mut needs = BTreeSet::new();
            for template in called.values() {
                for need in &template.needs {
                    if self.is_unknown_task(need) {
                        errors.push(self.unknown_task(
                            &template.place,
                            &format!("template '{}'", template.name),
                            need,
                        ));
                    }
                    needs.insert(need.clone());
                }
            }
            needs.remove(&task.name);
            hoisted.push((task.name.clone(), needs));
        }
        for (name, needs) in hoisted {
            let task = self.tasks.get_mut(&name).expect("task exists");
            for need in needs {
                if !task.needs.contains(&need) {
                    task.needs.push(need);
                }
            }
        }
        // A template's are found again for each call.
        let mut seen = HashSet::new();
        errors.retain(|e| seen.insert(e.clone()));
        errors
    }

    fn is_unknown_task(&self, name: &str) -> bool {
        !self.tasks.contains_key(name) && !self.lost.has(name)
    }

    fn unknown_task(&self, place: &Place, who: &str, need: &str) -> Diagnostic {
        let hint = did_you_mean(need, self.tasks.keys().map(String::as_str));
        let message = format!("{who} needs unknown task '{need}'{hint}");
        place.error(place.need(need), message)
    }

    fn check_calls<'a>(
        &'a self,
        block: &'a Block,
        stack: &mut Vec<&'a str>,
        errors: &mut Vec<Diagnostic>,
    ) {
        for inner in block.inner_blocks() {
            self.check_calls(inner, stack, errors);
        }
        for (step, place) in block.placed() {
            if let Step::Call { template, args } = step {
                let at = place.word(template);
                let Some(called) = self.templates.get(template) else {
                    if !self.lost.has(template) {
                        let known = self.templates.keys().map(String::as_str);
                        let hint = did_you_mean(
                            template,
                            known.chain(crate::parser::DIRECTIVES.iter().copied()),
                        );
                        errors.push(place.error(
                            at,
                            format!("unknown directive or template '{template}'{hint}"),
                        ));
                    }
                    continue;
                };
                // Arguments with variables are checked once they're worked out.
                if !args.contains("{{") {
                    let call = format!("{template} {args}");
                    let checked = CallArgs::new(called, args, |s| Ok(s.to_string()))
                        .map_err(|e| e.to_string())
                        .and_then(|a| called.check_call(&a));
                    if let Err(e) = checked {
                        errors.push(place.error(at, format!("`{}`: {e}", call.trim())));
                    }
                }
                if stack.contains(&template.as_str()) {
                    errors.push(place.error(at, format!("template '{template}' calls itself")));
                    continue;
                }
                stack.push(template);
                self.check_calls(&called.body, stack, errors);
                stack.pop();
            }
        }
    }

    /// The templates a block calls, also through others.
    fn called<'a>(&'a self, block: &'a Block, out: &mut BTreeMap<&'a str, &'a Template>) {
        for inner in block.inner_blocks() {
            self.called(inner, out);
        }
        for step in &block.steps {
            if let Step::Call { template, .. } = step
                && let Some(template) = self.templates.get(template)
                && out.insert(&template.name, template).is_none()
            {
                self.called(&template.body, out);
            }
        }
    }

    /// Whether a `changed` guard is on `step` or anywhere in it.
    pub fn has_changed(&self, step: &Step) -> bool {
        match step {
            Step::Block(block) => self.block_has_changed(block),
            Step::Call { template, .. } => self.block_has_changed(&self.templates[template].body),
            _ => false,
        }
    }

    fn block_has_changed(&self, block: &Block) -> bool {
        block.guards.iter().any(|g| matches!(g, Guard::Changed))
            || block.steps.iter().any(|s| self.has_changed(s))
            || block
                .otherwise
                .as_deref()
                .is_some_and(|b| self.block_has_changed(b))
    }

    /// The locks taken inside `block`: by its inline blocks and the templates it calls.
    pub fn inner_locks<'a>(&'a self, block: &'a Block) -> BTreeSet<&'a str> {
        let called = block.steps.iter().filter_map(|step| match step {
            Step::Call { template, .. } => Some(&self.templates[template].body),
            _ => None,
        });
        let mut names = BTreeSet::new();
        for inner in block.inner_blocks().chain(called) {
            names.extend(inner.locks.iter().map(String::as_str));
            names.extend(self.inner_locks(inner));
        }
        names
    }

    /// Names of every lock used anywhere in the file.
    pub fn lock_names(&self) -> BTreeSet<String> {
        let blocks = self
            .tasks
            .values()
            .map(|t| &t.body)
            .chain(self.templates.values().map(|t| &t.body));
        let mut names = BTreeSet::new();
        for block in blocks {
            collect_locks(block, &mut names);
        }
        names
    }
}

fn collect_locks(block: &Block, names: &mut BTreeSet<String>) {
    names.extend(block.locks.iter().cloned());
    for inner in block.inner_blocks() {
        collect_locks(inner, names);
    }
}
