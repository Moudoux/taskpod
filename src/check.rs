//! `--check`: mistakes in a task file, found without running, decrypting or
//! connecting to anything (only `include ... if` checks run, as in every
//! parse).
//!
//! It walks every task as a run would, into the templates it calls, but
//! whatever the guards say. A template sees its caller's variables, so names
//! are looked up for each call.

use crate::ast::{
    Block, CallArgs, Check, CheckKind, DeclarationKind, FileMode, FileSource, FileStep, Guard,
    LinePlace, Step, Task, TaskFile, Template, split_call,
};
use crate::diag::{Diagnostic, Place, Severity, Source, did_you_mean};
use crate::secrets::PREFIX;
use crate::vars::{ENV, Var, Vars, expand_tilde, uses};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Component, Path, PathBuf};

/// Files given on the command line rather than in the task file.
#[derive(Default)]
pub struct Extra {
    pub secrets: Vec<PathBuf>,
}

/// Every mistake in a task file and the files it includes.
pub fn check(path: &Path, extra: &Extra) -> Vec<Diagnostic> {
    let first = Pass::new(path, extra, HashMap::new());
    let mut seen = first.files();
    let mut todo = first.skipped.clone();
    let mut found = first.found;
    let mut unused = first.unused;
    // Files a guard skips here are looked at too, one at a time: two of them
    // may not go together. Only what's in them counts, and what they use.
    let mut includes = first.includes;
    includes.extend(todo.iter().map(|key| (key.clone(), false)));
    let mut looked = HashSet::new();
    while let Some(key) = todo.pop() {
        if !looked.insert(key.clone()) {
            continue;
        }
        let mut with = includes.clone();
        with.insert(key, true);
        let pass = Pass::new(path, extra, with);
        let new: HashSet<PathBuf> = pass.files().difference(&seen).cloned().collect();
        todo.extend(pass.skipped.iter().cloned());
        found.extend(pass.found.into_iter().filter(|d| new.contains(&d.path)));
        unused.retain(|d| pass.unused.contains(d));
        unused.extend(pass.unused.into_iter().filter(|d| new.contains(&d.path)));
        seen.extend(new);
    }
    // One mistake is enough to miss a use.
    if !found.iter().any(|d| d.severity == Severity::Error) {
        found.extend(unused);
    }
    let mut seen = HashSet::new();
    found.retain(|d| seen.insert(d.clone()));
    found.sort_by(|a, b| (&a.path, a.at).cmp(&(&b.path, b.at)));
    found
}

/// One reading of the file, with some `include ... if` files left out.
struct Pass {
    found: Vec<Diagnostic>,
    unused: Vec<Diagnostic>,
    /// The includes left out, by task file and line.
    skipped: Vec<(PathBuf, usize)>,
    includes: HashMap<(PathBuf, usize), bool>,
    read: HashSet<PathBuf>,
}

impl Pass {
    fn new(path: &Path, extra: &Extra, includes: HashMap<(PathBuf, usize), bool>) -> Self {
        let mut file = crate::parser::read_file(path, None, |file| {
            file.includes = includes;
            file.ctx.secrets.disable();
            for path in &extra.secrets {
                file.ctx.secrets.add(path.clone());
            }
        });
        let mut found = std::mem::take(&mut file.errors);
        found.extend(file.link());
        let mut checker = Checker::new(&file);
        checker.run(extra);
        found.append(&mut checker.found);
        let unused = checker.unused();
        let mut read = HashSet::from([file.path.clone()]);
        read.extend(checker.templated);
        let mut skipped = Vec::new();
        for declaration in &file.declarations {
            match &declaration.kind {
                DeclarationKind::Include { skipped: Some(_) } => {
                    skipped.push((declaration.file.clone(), declaration.line));
                }
                DeclarationKind::Include { skipped: None } => {
                    read.insert(declaration.path.clone());
                }
                _ => {}
            }
        }
        Pass {
            found,
            unused,
            skipped,
            includes: file.includes,
            read,
        }
    }

    fn files(&self) -> HashSet<PathBuf> {
        self.read.clone()
    }
}

/// Text only known in a run (a command's output, a secret, an answer), in a
/// text that's worked out without running: the variable's name between two of
/// these, so two texts with the same one in it are the same.
const UNKNOWN: char = '\u{0}';

/// A layer of variables, the one around it in `parent`.
struct Layer<'a> {
    vars: Option<&'a Vars>,
    /// Names that aren't in a `Vars`: a call's arguments, `tmp` and `value`,
    /// with the value if it's known here.
    given: HashMap<String, Option<String>>,
    /// The template whose arguments are in `given`.
    template: Option<&'a Template>,
    parent: Option<&'a Layer<'a>>,
}

impl<'a> Layer<'a> {
    fn vars(vars: &'a Vars, parent: Option<&'a Layer<'a>>) -> Self {
        Layer {
            vars: Some(vars),
            given: HashMap::new(),
            template: None,
            parent,
        }
    }

    fn given(given: HashMap<String, Option<String>>, parent: &'a Layer<'a>) -> Self {
        Layer {
            vars: None,
            given,
            template: None,
            parent: Some(parent),
        }
    }

    /// `{{ tmp }}`, unless the task file has a variable of that name.
    fn tmp(parent: &'a Layer<'a>) -> Self {
        let mut given = HashMap::new();
        if !matches!(parent.find("tmp"), Some(Named::Var(..))) {
            given.insert("tmp".to_string(), None);
        }
        Layer::given(given, parent)
    }

    fn find(&self, name: &str) -> Option<Named<'_, 'a>> {
        let mut layer = Some(self);
        while let Some(current) = layer {
            if let Some(var) = current.vars.and_then(|vars| vars.get(name)) {
                return Some(Named::Var(var, current));
            }
            if let Some(value) = current.given.get(name) {
                return Some(Named::Given(value.as_deref(), current.template));
            }
            layer = current.parent;
        }
        None
    }

    fn names(&self) -> Vec<&str> {
        let mut names = Vec::new();
        let mut layer = Some(self);
        while let Some(current) = layer {
            names.extend(
                current
                    .vars
                    .iter()
                    .flat_map(|v| v.iter())
                    .map(|(n, _)| n.as_str()),
            );
            names.extend(current.given.keys().map(String::as_str));
            layer = current.parent;
        }
        names
    }
}

enum Named<'l, 'a> {
    Var(&'a Var, &'l Layer<'a>),
    Given(Option<&'l str>, Option<&'a Template>),
}

const BUILTINS: [&str; 4] = ["home", "user", "pwd", "dir"];

/// Something a task writes.
struct Write<'a> {
    task: &'a str,
    place: Place,
    kind: Kind,
    /// Everything about what's written, if it's known here.
    what: Option<String>,
    /// The checks on the way to it, and what each has to say.
    guards: Vec<(bool, String)>,
}

#[derive(PartialEq, Clone, Copy)]
enum Kind {
    File,
    Line,
    Dir,
}

struct Checker<'a> {
    file: &'a TaskFile,
    found: Vec<Diagnostic>,
    /// Variables something uses, by address: names can be defined twice.
    used: HashSet<*const Var>,
    /// Template parameters something uses.
    params: HashSet<(String, String)>,
    secrets: Option<BTreeSet<String>>,
    writes: BTreeMap<String, Vec<Write<'a>>>,
    /// The `from` files read for their variables.
    templated: HashSet<PathBuf>,
    /// The task being walked, or none for templates nothing calls.
    task: Option<&'a str>,
    guards: Vec<(bool, String)>,
    /// The templates being walked, to stop at one that calls itself.
    stack: Vec<&'a str>,
    /// Only note what's used.
    quiet: bool,
}

impl<'a> Checker<'a> {
    fn new(file: &'a TaskFile) -> Self {
        Checker {
            file,
            found: Vec::new(),
            used: HashSet::new(),
            params: HashSet::new(),
            secrets: file.ctx.secrets.names(),
            writes: BTreeMap::new(),
            templated: HashSet::new(),
            task: None,
            guards: Vec::new(),
            stack: Vec::new(),
            quiet: false,
        }
    }

    fn run(&mut self, extra: &Extra) {
        let file = self.file;
        for declaration in &file.declarations {
            if declaration.kind == DeclarationKind::Secrets && !declaration.path.exists() {
                self.found.push(Diagnostic {
                    severity: Severity::Error,
                    path: declaration.file.clone(),
                    at: Some((declaration.line, 1)),
                    message: format!("{} doesn't exist", declaration.path.display()),
                });
            }
        }
        for path in extra.secrets.iter().filter(|p| !p.exists()) {
            self.found
                .push(Diagnostic::file(path, "the secrets file doesn't exist"));
        }
        let root = Layer::vars(&file.vars, None);
        self.vars(&file.vars, &root);
        for (guard, place) in file.guards.iter().zip(&file.guard_places) {
            self.guard(guard, &root, place);
        }
        for task in file.tasks.values() {
            self.task(task, &root);
        }
        self.repeated_paths();
        // Templates nothing calls: in a file other machines share, one may
        // use what only they define.
        self.task = None;
        let mut templates: Vec<&Template> = file.templates.values().collect();
        templates.sort_by_key(|t| &t.name);
        let called = self.called();
        for template in templates {
            if !called.contains(template.name.as_str()) {
                self.quiet = !self.is_own(&template.place);
                self.template(template, None, &root, None, &template.place);
                self.quiet = false;
            }
        }
    }

    fn task(&mut self, task: &'a Task, root: &Layer) {
        self.task = Some(&task.name);
        let layer = Layer {
            vars: Some(&task.vars),
            given: HashMap::new(),
            template: None,
            parent: Some(root),
        };
        self.vars(&task.vars, &layer);
        let layer = Layer::tmp(&layer);
        for text in task.desc.iter().chain(&task.workdir) {
            self.scan(text, &layer, &task.place);
        }
        // Where commands run by default: this file's directory, or the home
        // directory on another machine.
        let mut cwd = Some(format!("{UNKNOWN}cwd{UNKNOWN}"));
        if let Some(dir) = &task.workdir {
            cwd = self.join(cwd.as_deref(), dir, &layer);
        }
        self.block(&task.body, &layer, cwd.as_deref());
    }

    fn report(&mut self, diagnostic: Diagnostic) {
        if !self.quiet && !self.found.contains(&diagnostic) {
            self.found.push(diagnostic);
        }
    }

    /// Whether a place is in the main file's directory (or below): what's
    /// outside it is shared with other task files.
    fn is_own(&self, place: &Place) -> bool {
        clean(&place.source.path).starts_with(clean(&self.file.ctx.dir))
    }

    // ---- Names ------------------------------------------------------------

    /// Check the names in the variables of a layer.
    fn vars(&mut self, vars: &'a Vars, layer: &Layer) {
        for (name, var) in vars.iter() {
            if let Some(place) = vars.place(name) {
                for text in var.texts() {
                    self.scan(text, layer, place);
                }
            }
        }
    }

    /// Check the names `text` uses, and note that they're used.
    fn scan(&mut self, text: &str, layer: &Layer, place: &Place) {
        for (at, inner) in uses(text) {
            let Some(inner) = inner else {
                let rest = text[at + 2..].trim();
                let pos = place.variable(rest);
                self.report(place.error(pos, "unclosed '{{' (`\\{{` is a literal one)"));
                continue;
            };
            let name = inner.trim();
            let pos = place.variable(name);
            if name.is_empty() || !name.chars().all(crate::vars::is_var_char) {
                let message =
                    format!("invalid variable name {name:?} (`\\{{{{` is a literal {{{{)");
                self.report(place.error(pos, message));
            } else if let Some(secret) = name.strip_prefix(PREFIX) {
                self.secret(secret, place, pos);
            } else if let Some(env) = name.strip_prefix(ENV) {
                if std::env::var_os(env).is_none() {
                    let names: Vec<String> = std::env::vars_os()
                        .filter_map(|(name, _)| name.into_string().ok())
                        .collect();
                    let hint = did_you_mean(env, names.iter().map(String::as_str));
                    let message = format!("environment variable '{env}' isn't set here{hint}");
                    self.report(place.warning(pos, message));
                }
            } else {
                match layer.find(name) {
                    Some(Named::Var(var, _)) => {
                        self.used.insert(std::ptr::from_ref(var));
                    }
                    Some(Named::Given(_, template)) => self.use_param(template, name),
                    None if BUILTINS.contains(&name) || is_number(name) => {
                        self.use_numbered(layer, name);
                    }
                    None if self.file.lost.has(name) => {}
                    None => self.unknown(name, layer, place, pos),
                }
            }
        }
    }

    fn use_param(&mut self, template: Option<&Template>, name: &str) {
        let Some(template) = template else { return };
        // The words by number, or all of them: every parameter's.
        if name == "args" || is_number(name) {
            let params = template.params.iter().flatten();
            self.params
                .extend(params.map(|p| (template.name.clone(), p.name.clone())));
        } else {
            self.params
                .insert((template.name.clone(), name.to_string()));
        }
    }

    fn use_numbered(&mut self, layer: &Layer, name: &str) {
        if is_number(name)
            && let Some(Named::Given(_, template)) = layer.find("args")
        {
            self.use_param(template, name);
        }
    }

    fn unknown(&mut self, name: &str, layer: &Layer, place: &Place, pos: usize) {
        let hint = if name == "args" {
            ", only templates have it".to_string()
        } else if name == "value" {
            ", only a setting's `set` has it".to_string()
        } else if name == "tmp" {
            ", a `let` can't use it: put it in the step".to_string()
        } else if name.starts_with('.') {
            " (`\\{{` is a literal {{)".to_string()
        } else if std::env::var_os(name).is_some() {
            format!(", did you mean `{ENV}{name}`?")
        } else {
            let names = layer.names().into_iter().chain(BUILTINS);
            // The keys of a mapping, for one used as a value.
            let inside = format!("{name}.");
            let mut keys: Vec<&str> = names.clone().filter(|n| n.starts_with(&inside)).collect();
            keys.sort_unstable();
            keys.dedup();
            if keys.is_empty() {
                did_you_mean(name, names)
            } else {
                let more = if keys.len() > 3 { ", ..." } else { "" };
                keys.truncate(3);
                format!(", it has {}{more}", keys.join(", "))
            }
        };
        self.report(place.error(pos, format!("unknown variable '{name}'{hint}")));
    }

    fn secret(&mut self, name: &str, place: &Place, pos: usize) {
        let files = self.file.ctx.secrets.files();
        if files.is_empty() {
            let message = format!(
                "secret '{name}' is used, but no secrets file is given (`secrets \"FILE\"` or --secrets)"
            );
            self.report(place.warning(pos, message));
            return;
        }
        let Some(names) = &self.secrets else { return };
        if !names.contains(name) {
            let shown: Vec<_> = files
                .iter()
                .filter_map(|f| Some(f.file_name()?.to_string_lossy()))
                .collect();
            let hint = did_you_mean(name, names.iter().map(String::as_str));
            let message = format!("no secret '{name}' in {}{hint}", shown.join(", "));
            self.report(place.error(pos, message));
        }
    }

    /// `text` with its variables filled in, those only a run knows as
    /// [`UNKNOWN`] marks. `None` if one can differ from place to place.
    fn resolve(&self, text: &str, layer: &Layer) -> Option<String> {
        self.resolve_depth(text, layer, 0)
    }

    fn resolve_depth(&self, text: &str, layer: &Layer, depth: usize) -> Option<String> {
        if depth > 32 {
            return None;
        }
        let mut out = String::new();
        let mut from = 0;
        for (at, inner) in uses(text) {
            let inner = inner?;
            out.push_str(&text[from..at].replace("\\{{", "{{"));
            from = at + 2 + inner.len() + 2;
            let name = inner.trim();
            let mark = || Some(format!("{UNKNOWN}{name}{UNKNOWN}"));
            let value = if name.starts_with(PREFIX) || name.starts_with(ENV) {
                mark()
            } else {
                match layer.find(name) {
                    Some(Named::Var(Var::Literal(value), _)) => Some(value.clone()),
                    Some(Named::Var(Var::Template(text), layer)) => {
                        self.resolve_depth(text, layer, depth + 1)
                    }
                    // The same for every task only when it's the file's.
                    Some(Named::Var(_, layer)) if layer.parent.is_none() => mark(),
                    Some(Named::Var(..)) => None,
                    Some(Named::Given(value, _)) => value.map(String::from),
                    None => match name {
                        "home" => Some("~".to_string()),
                        "user" => mark(),
                        "dir" => Some(self.file.ctx.dir.display().to_string()),
                        "pwd" => std::env::current_dir()
                            .ok()
                            .map(|d| d.display().to_string()),
                        _ if is_number(name) => Some(String::new()),
                        _ => None,
                    },
                }
            };
            out.push_str(&value?);
        }
        out.push_str(&text[from..].replace("\\{{", "{{"));
        Some(out)
    }

    // ---- Steps ------------------------------------------------------------

    fn guard(&mut self, guard: &Guard, layer: &Layer, place: &Place) {
        match guard {
            Guard::If(check) | Guard::Unless(check) => self.check(check, layer, place),
            Guard::Ask(text) => self.scan(text, layer, place),
            Guard::Changed => {}
        }
    }

    fn check(&mut self, check: &Check, layer: &Layer, place: &Place) {
        match &check.kind {
            CheckKind::Shell => self.scan(&check.text, layer, place),
            CheckKind::Exists(text) | CheckKind::Which(text) => self.scan(text, layer, place),
            CheckKind::Output { command, value, .. } => {
                self.scan(command, layer, place);
                self.scan(value, layer, place);
            }
        }
    }

    /// A block's steps, with its guards noted for the paths they write. The
    /// guards and `workdir` belong to what's around it, but use its variables.
    fn block(&mut self, block: &'a Block, layer: &Layer, cwd: Option<&str>) {
        let outer = self.guards.len();
        for (guard, place) in block.guards.iter().zip(&block.guard_places) {
            self.guard(guard, layer, place);
            let (wanted, check) = match guard {
                Guard::If(check) => (true, check),
                Guard::Unless(check) => (false, check),
                _ => continue,
            };
            if let Some(text) = self.resolve(&check.text, layer) {
                self.guards.push((wanted, text));
            }
        }
        for (step, place) in block.placed() {
            self.step(step, layer, place, cwd);
        }
        self.guards.truncate(outer);
    }

    fn step(&mut self, step: &'a Step, layer: &Layer, place: &'a Place, cwd: Option<&str>) {
        match step {
            Step::Run(text) | Step::Undo(text) | Step::Notice(text) => {
                self.scan(text, layer, place);
            }
            Step::Wait(wait) => {
                if let Some(text) = &wait.message {
                    self.scan(text, layer, place);
                }
                self.check(&wait.check, layer, place);
            }
            Step::Setting(setting) => {
                let texts = [&setting.value, &setting.get]
                    .into_iter()
                    .chain(&setting.name)
                    .chain(&setting.default);
                for text in texts {
                    self.scan(text, layer, place);
                }
                let value = HashMap::from([("value".to_string(), None)]);
                self.scan(&setting.set, &Layer::given(value, layer), place);
            }
            Step::File(file) => self.file(file, layer, place, cwd),
            Step::Line(line) => {
                let around = line.place.as_ref().map(|place| match place {
                    LinePlace::Before(text) | LinePlace::After(text) => text,
                });
                let texts = [&line.path, &line.text]
                    .into_iter()
                    .chain(&line.base)
                    .chain(&line.matcher)
                    .chain(around);
                for text in texts {
                    self.scan(text, layer, place);
                }
                let path = self.join(cwd, &line.path, layer);
                self.write(path, Kind::Line, None, place);
            }
            Step::Call { template, args } => {
                self.scan(args, layer, place);
                if let Some(template) = self.file.templates.get(template) {
                    self.template(template, Some(args), layer, cwd, place);
                }
            }
            Step::Block(block) => {
                self.nested(block, layer, place, cwd);
                if let Some(other) = &block.otherwise {
                    let guard = block.guards.first().and_then(|g| match g {
                        Guard::If(check) => self.resolve(&check.text, layer),
                        _ => None,
                    });
                    let outer = self.guards.len();
                    self.guards.extend(guard.map(|text| (false, text)));
                    self.nested(other, layer, place, cwd);
                    self.guards.truncate(outer);
                }
            }
        }
    }

    fn nested(&mut self, block: &'a Block, layer: &Layer, place: &Place, cwd: Option<&str>) {
        match &block.workdir {
            Some(dir) => {
                self.scan(dir, layer, place);
                let cwd = self.join(cwd, dir, layer);
                self.block(block, layer, cwd.as_deref());
            }
            None => self.block(block, layer, cwd),
        }
    }

    /// A call of a template, or, without `args`, what's wrong in it whatever
    /// it's called with.
    fn template(
        &mut self,
        template: &'a Template,
        args: Option<&str>,
        layer: &Layer,
        cwd: Option<&str>,
        place: &Place,
    ) {
        if self.stack.contains(&template.name.as_str()) {
            return;
        }
        self.stack.push(&template.name);
        let given = self.arguments(template, args, layer, place);
        let mut arguments = Layer {
            vars: None,
            given,
            template: Some(template),
            parent: Some(layer),
        };
        // A default can use the other parameters.
        for param in template.params.iter().flatten() {
            if let Some(default) = &param.default {
                self.scan(default, &arguments, &template.place);
                if !arguments.given.contains_key(&param.name) {
                    let value = self.resolve(default, &arguments);
                    arguments.given.insert(param.name.clone(), value);
                }
            }
        }
        let vars = Layer {
            vars: Some(&template.vars),
            given: HashMap::new(),
            template: None,
            parent: Some(&arguments),
        };
        self.vars(&template.vars, &vars);
        let inner = Layer::tmp(&vars);
        self.nested(&template.body, &inner, &template.place, cwd);
        self.stack.pop();
    }

    /// `args`, `1`, `2`, ... and the parameters of a call, as far as they're
    /// known. Parameters it leaves out for their default aren't in it.
    fn arguments(
        &mut self,
        template: &Template,
        args: Option<&str>,
        layer: &Layer,
        place: &Place,
    ) -> HashMap<String, Option<String>> {
        let params = template.params.as_deref().unwrap_or_default();
        let all = || {
            let names = params.iter().map(|p| p.name.clone());
            names.chain(["args".to_string()]).map(|n| (n, None))
        };
        let Some(raw) = args else {
            return all().collect();
        };
        let Ok(words) = split_call(raw, template.params.as_deref()) else {
            return all().collect();
        };
        // An unquoted word with spaces in it is several: how many is only
        // known when its value is.
        let certain = words.iter().all(|w| {
            let value = self.resolve(&w.value, layer);
            w.quoted || w.name.is_some() || value.is_some_and(|v| !v.contains(UNKNOWN))
        });
        // A value that isn't known is one word.
        let unknown = format!("{UNKNOWN}{UNKNOWN}");
        let filled = CallArgs::new(template, raw, |text| {
            Ok(self.resolve(text, layer).unwrap_or_else(|| unknown.clone()))
        });
        let Ok(filled) = filled.as_ref() else {
            return all().collect();
        };
        if !certain {
            let mut given: HashMap<_, _> = all().collect();
            given.extend((1..=filled.words.len()).map(|n| (n.to_string(), None)));
            return given;
        }
        // Without variables, `link` checked it.
        if raw.contains("{{")
            && let Err(e) = template.check_call(filled)
        {
            let call = format!("{} {raw}", template.name);
            let pos = place.word(&template.name);
            self.report(place.error(pos, format!("`{}`: {e}", call.trim())));
        }
        let known = |value: &str| (!value.contains(&unknown)).then(|| value.to_string());
        let mut given = HashMap::from([("args".to_string(), known(&filled.text))]);
        for (i, word) in filled.words.iter().enumerate() {
            given.insert((i + 1).to_string(), known(word));
            if let Some(param) = params.get(i) {
                given.insert(param.name.clone(), known(word));
            }
        }
        for (name, value) in &filled.named {
            given.insert(name.clone(), known(value));
        }
        // A required one that's missing is an error already.
        for param in params.iter().filter(|p| p.default.is_none()) {
            given.entry(param.name.clone()).or_insert(None);
        }
        given
    }

    fn file(&mut self, file: &FileStep, layer: &Layer, place: &Place, cwd: Option<&str>) {
        for text in std::iter::once(&file.path).chain(&file.owner) {
            self.scan(text, layer, place);
        }
        let path = self.join(cwd, &file.path, layer);
        let mode = file.mode.as_ref().map(|mode| match mode {
            FileMode::Bits(bits) => Some(format!("{bits:o}")),
            FileMode::Text(text) => self.resolve(text, layer),
        });
        if let Some(FileMode::Text(text)) = &file.mode {
            self.scan(text, layer, place);
            if let Some(Some(mode)) = &mode
                && !mode.contains(UNKNOWN)
                && let Err(e) = FileMode::parse(mode)
            {
                self.report(place.error(place.word("mode"), format!("{e}, from `mode {text}`")));
            }
        }
        let owner = file.owner.as_deref().map(|o| self.resolve(o, layer));
        let details = |what: Option<String>| {
            Some(format!(
                "{} {:?} {:?} {} {:?}",
                what?,
                mode.clone().map(|m| m.unwrap_or_default()),
                owner.clone().map(|o| o.unwrap_or_default()),
                file.template,
                file.encoding
            ))
        };
        match &file.source {
            FileSource::Inline(text) => {
                self.scan(text, layer, place);
                let what = details(self.resolve(text, layer));
                self.write(path, Kind::File, what, place);
            }
            FileSource::Url { url, sha256 } => {
                self.scan(url, layer, place);
                self.scan(sha256, layer, place);
                let what = details(self.resolve(sha256, layer));
                self.write(path, Kind::File, what, place);
            }
            FileSource::Empty => self.write(path, Kind::Dir, details(Some("".into())), place),
            FileSource::Copy(source) => {
                self.scan(source, layer, place);
                let source = self.source_path(file, source, layer, path.as_deref());
                let names = match &source {
                    Some(source) => self.source(file, source, layer, place),
                    None => Vec::new(),
                };
                let source = source.map(|s| s.display().to_string());
                if !file.dir {
                    self.write(path, Kind::File, details(source), place);
                    return;
                }
                for name in names {
                    let under = |base: &str| format!("{}/{name}", base.trim_end_matches('/'));
                    let what = details(source.as_deref().map(under));
                    self.write(path.as_deref().map(under), Kind::File, what, place);
                }
            }
        }
    }

    /// Where a step's `from` source is, if that's known here: `path` is where
    /// it's written, which says what a source that mirrors it is.
    fn source_path(
        &self,
        file: &FileStep,
        source: &str,
        layer: &Layer,
        path: Option<&str>,
    ) -> Option<PathBuf> {
        let source = self.resolve(source, layer)?;
        if source.contains(UNKNOWN) {
            return None;
        }
        let source = self.source_dir(file).join(expand_tilde(&source));
        if !file.mirror {
            return Some(source);
        }
        let path = path.filter(|path| !path.contains(UNKNOWN))?;
        let home = crate::vars::home_dir();
        let inside = crate::exec::mirrored(Path::new(&expand_tilde(path)), home.as_deref())?;
        Some(source.join(inside))
    }

    fn source_dir<'f>(&self, file: &'f FileStep) -> &'f Path
    where
        'a: 'f,
    {
        file.origin.file.parent().unwrap_or(&self.file.ctx.dir)
    }

    /// Check a `from` source, and with `template`, the names in its text. For
    /// a directory, the files in it.
    fn source(
        &mut self,
        file: &FileStep,
        path: &Path,
        layer: &Layer,
        place: &Place,
    ) -> Vec<String> {
        let pos = place.word("from");
        let what = if file.dir { "directory" } else { "file" };
        let problem = if !path.exists() {
            Some(format!("{} doesn't exist", clean(path).display()))
        } else if path.is_dir() != file.dir {
            let step = if file.dir { "file" } else { "directory" };
            let shown = clean(path);
            Some(format!(
                "{} isn't a {what}, copy it with `{step}`",
                shown.display()
            ))
        } else {
            None
        };
        if let Some(message) = problem {
            // One outside the task file's directory may be made by a task.
            self.report(if path.starts_with(self.source_dir(file)) {
                place.error(pos, message)
            } else {
                place.warning(pos, message)
            });
            return Vec::new();
        }
        let mut names = Vec::new();
        if file.dir {
            if let Err(e) = crate::exec::list_files(path, "", &mut names) {
                self.report(place.error(pos, format!("can't list {}: {e}", path.display())));
            } else if names.is_empty() {
                let message = format!("{} has no files to copy", clean(path).display());
                self.report(place.error(pos, message));
            }
        }
        if file.template {
            let files = if file.dir {
                names.iter().map(|name| path.join(name)).collect()
            } else {
                vec![path.to_path_buf()]
            };
            for path in files {
                match std::fs::read_to_string(&path) {
                    Ok(text) => {
                        let path = clean(&path);
                        self.templated.insert(path.clone());
                        let source = Source::new(path, text);
                        self.scan(&source.text, layer, &source.whole());
                    }
                    Err(e) => {
                        let message = format!("can't fill in {}: {e}", clean(&path).display());
                        self.report(place.error(pos, message));
                    }
                }
            }
        }
        names
    }

    // ---- Paths ------------------------------------------------------------

    /// A path on the machine, from `cwd` if it's relative. `None` if it's not
    /// known here.
    fn join(&self, cwd: Option<&str>, path: &str, layer: &Layer) -> Option<String> {
        let path = self.resolve(path, layer)?;
        let path = if path.starts_with('/') || path == "~" || path.starts_with("~/") {
            path
        } else if path.starts_with(UNKNOWN) {
            return None;
        } else {
            format!("{}/{path}", cwd?)
        };
        Some(clean(Path::new(&path)).display().to_string())
    }

    fn write(&mut self, path: Option<String>, kind: Kind, what: Option<String>, place: &Place) {
        if let (Some(path), Some(task)) = (path, self.task) {
            self.writes.entry(path).or_default().push(Write {
                task,
                place: place.clone(),
                kind,
                what,
                guards: self.guards.clone(),
            });
        }
    }

    /// Paths that two tasks write, each their own way.
    fn repeated_paths(&mut self) {
        for (path, writes) in std::mem::take(&mut self.writes) {
            for (i, second) in writes.iter().enumerate() {
                let Some(first) = writes[..i].iter().find(|first| collide(first, second)) else {
                    continue;
                };
                let shown = path.replace(UNKNOWN, "");
                let message = format!(
                    "task '{}' writes {shown} too, differently from task '{}' ({})",
                    second.task, first.task, first.place
                );
                self.report(second.place.warning(second.place.start, message));
            }
        }
    }

    // ---- Unused -----------------------------------------------------------

    /// The templates called from anywhere, whatever calls them.
    fn called(&self) -> HashSet<&'a str> {
        fn calls<'a>(block: &'a Block, out: &mut HashSet<&'a str>) {
            for step in &block.steps {
                if let Step::Call { template, .. } = step {
                    out.insert(template);
                }
            }
            block.inner_blocks().for_each(|inner| calls(inner, out));
        }
        let mut called = HashSet::new();
        let file = self.file;
        let tasks = file.tasks.values().map(|t| &t.body);
        for body in tasks.chain(file.templates.values().map(|t| &t.body)) {
            calls(body, &mut called);
        }
        called
    }

    /// Warnings for the variables, parameters and templates nothing uses, in
    /// files that aren't shared.
    fn unused(&self) -> Vec<Diagnostic> {
        let mut found = Vec::new();
        let mut unused = |place: &Place, what: &str, name: &str| {
            if self.is_own(place) {
                let message = format!("{what} '{name}' is never used");
                found.push(place.warning(place.word(name), message));
            }
        };
        let file = self.file;
        let tasks = file.tasks.values().map(|t| &t.vars);
        let templates = file.templates.values().map(|t| &t.vars);
        for vars in std::iter::once(&file.vars).chain(tasks).chain(templates) {
            for (name, var) in vars.iter() {
                if let Some(place) = vars.place(name)
                    && !self.used.contains(&std::ptr::from_ref(var))
                {
                    unused(place, "variable", name);
                }
            }
        }
        let called = self.called();
        for template in file.templates.values() {
            if !called.contains(template.name.as_str()) {
                unused(&template.place, "template", &template.name);
            }
            for param in template.params.iter().flatten() {
                let key = (template.name.clone(), param.name.clone());
                if !self.params.contains(&key) {
                    unused(&template.place, "parameter", &param.name);
                }
            }
        }
        found
    }
}

/// Whether two writes to one path get in each other's way.
fn collide(first: &Write, second: &Write) -> bool {
    if first.task == second.task {
        return false;
    }
    let differs = match (first.kind, second.kind) {
        (Kind::Line, Kind::Line) => false,
        (a, b) if a != b => true,
        _ => match (&first.what, &second.what) {
            (Some(a), Some(b)) => a != b,
            // The same step, called by both: it may well be the same.
            _ => {
                let place = |w: &Write| (w.place.source.path.clone(), w.place.start);
                place(first) != place(second)
            }
        },
    };
    let opposite =
        |(wanted, check): &(bool, String)| second.guards.contains(&(!wanted, check.clone()));
    differs && !first.guards.iter().any(opposite)
}

fn is_number(name: &str) -> bool {
    name.chars().all(|c| c.is_ascii_digit())
}

/// A path without `.` and `..`, from its text alone.
pub(crate) fn clean(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::CurDir => {}
            Component::ParentDir if out.file_name().is_some() => {
                out.pop();
            }
            part => out.push(part),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What `--check` says about `main.task` with these other files next to
    /// it, as `[W] file:line:col message`.
    fn check_files(main: &str, others: &[(&str, &str)]) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        for (name, text) in others.iter().chain(&[("main.task", main)]) {
            let path = root.join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let shown = format!("{}/", root.display());
        check(&root.join("main.task"), &Extra::default())
            .into_iter()
            .map(|d| {
                let severity = match d.severity {
                    Severity::Error => "",
                    Severity::Warning => "W ",
                };
                format!("{severity}{d}").replace(&shown, "")
            })
            .collect()
    }

    fn check_str(main: &str) -> Vec<String> {
        check_files(main, &[])
    }

    #[test]
    fn every_unknown_name_with_its_place() {
        let found = check_files(
            "vars \"v.yaml\" as versions\n\
             let greeting = \"hi {{ nmae }}\"\n\
             let name = x\n\
             task a {\n  if false\n  run echo {{ greting }} {{ greeting }} \\{{ x }}\n  run {\n    true\n    echo {{ versions.uv.versoin }}\n  }\n\
             \x20 unless test {{ nope }} {\n    file \"/x\" template from \"f\"\n  }\n  run {{ versions.uv }} {{ name }}\n}\n",
            &[
                ("v.yaml", "uv: {version: 1, sha: 2}\n"),
                ("f", "a\nb {{ naem }}\n"),
            ],
        );
        assert_eq!(
            found,
            [
                "f:2:6: unknown variable 'naem', did you mean `name`?",
                "main.task:2:23: unknown variable 'nmae', did you mean `name`?",
                "main.task:6:15: unknown variable 'greting', did you mean `greeting`?",
                "main.task:9:13: unknown variable 'versions.uv.versoin', did you mean `versions.uv.version`?",
                "main.task:11:18: unknown variable 'nope'",
                "main.task:14:10: unknown variable 'versions.uv', it has versions.uv.sha, versions.uv.version",
            ]
        );
    }

    #[test]
    fn names_only_some_places_have() {
        let found = check_str(
            "task a {\n let d = \"{{ tmp }}/x\"\n run {{ d }} {{ tmp }}\n run {{ args }}\n run {{ .Names }}\n\
             \x20setting x {\n  get {{ value }}\n  set {{ value }}\n }\n}\n",
        );
        assert_eq!(found.len(), 4, "{found:?}");
        assert!(found[0].contains("main.task:2:14: unknown variable 'tmp', a `let` can't"));
        assert!(found[1].contains("'args', only templates"));
        assert!(found[2].contains("'.Names' (`\\{{` is"));
        assert!(found[3].contains("'value', only a setting's"));
        // Missing words of a call are empty.
        assert!(
            check_str(
                "template t {\n run {{ 1 }}{{ 2 }}{{ args }}{{ tmp }}\n}\ntask a {\n t x\n}\n"
            )
            .is_empty()
        );
    }

    #[test]
    fn templates_see_their_callers_variables() {
        let template = "template t(a, b=\"{{ a }}\") {\n run {{ a }} {{ b }} {{ c }}\n}\n";
        let fine = format!("{template}task x {{\n let c = 1\n t 1\n}}\n");
        assert!(check_str(&fine).is_empty());
        let found = check_str(&format!("{fine}task y {{\n t 2\n}}\n"));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with("main.task:2:25: unknown variable 'c'"));
        // Calls with variables are checked too.
        let found = check_str(&format!(
            "let w = \"1 2 3\"\n{template}task x {{\n let c = 1\n t {{{{ w }}}}\n t \"{{{{ w }}}}\"\n}}\n"
        ));
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("main.task:7:2: `t {{ w }}`: template 't' takes at most 2"));
        // How many words a command prints isn't known.
        let lazy =
            "let w = $(echo 1 2 3)\ntemplate t(a) {\n run {{ a }}\n}\ntask x {\n t {{ w }}\n}\n";
        assert!(check_str(lazy).is_empty());
    }

    #[test]
    fn the_environment() {
        let found =
            check_str("task a {\n run {{ PATH }} {{ env.PATH }} {{ env.TASKPOD_NOPE }}\n}\n");
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].contains("did you mean `env.PATH`?"));
        assert!(found[1].starts_with("W ") && found[1].contains("'TASKPOD_NOPE' isn't set"));
        let found = check_str("let env.x = 1\nlet secrets.x = 1\n");
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].contains("names that start with `env.` are taken"));
    }

    #[test]
    fn secret_names_without_values() {
        let secrets = "wifi:\n  password: ENC[hidden]\nsops:\n  mac: x\n";
        let main = "secrets \"s.yaml\"\ntask a {\n run {{ secrets.wifi.password }} {{ secrets.wifi.pasword }}\n}\n";
        let found = check_files(main, &[("s.yaml", secrets)]);
        assert_eq!(
            found,
            ["main.task:3:37: no secret 'wifi.pasword' in s.yaml, did you mean `wifi.password`?"]
        );
        let found = check_files(main, &[]);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with("main.task:1:1: ") && found[0].ends_with("s.yaml doesn't exist")
        );
        let found = check_str("task a {\n run {{ secrets.x }}\n}\n");
        assert!(found[0].starts_with("W ") && found[0].contains("no secrets file is given"));
    }

    #[test]
    fn sources_that_are_missing_or_the_wrong_kind() {
        let found = check_files(
            "template t {\n file \"/{{ 1 }}\" from \"files/{{ 1 }}\"\n}\n\
             let lazy = $(echo x)\n\
             task a {\n t a\n t b\n file \"/c\" from \"files\"\n directory \"/d\" from \"files/a\"\n\
             \x20directory \"/e\" from \"empty\"\n file \"/f\" from \"/taskpod/nope\"\n file \"/g\" from \"{{ lazy }}\"\n}\n",
            &[("files/a", "x")],
        );
        assert_eq!(found.len(), 5, "{found:?}");
        assert!(
            found[0].contains("main.task:2:18: ") && found[0].contains("files/b doesn't exist")
        );
        assert!(found[1].contains("isn't a file, copy it with `directory`"));
        assert!(found[2].contains("isn't a directory, copy it with `file`"));
        assert!(found[3].contains("empty doesn't exist"));
        assert!(found[4].starts_with("W ") && found[4].contains("/taskpod/nope"));
    }

    #[test]
    fn unused_names() {
        let shared = "let theirs = 1\ntemplate shared(a) {\n run {{ only_there }}\n}\n";
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("shared.task"), shared).unwrap();
        let main = format!(
            "include \"{}/shared.task\"\nvars \"v.yaml\" as v\nlet unused = 1\nlet used = 2\n\
             template t(a, b=2) {{\n let c = 3\n run {{{{ a }}}}\n}}\ntemplate words(a) {{\n run {{{{ args }}}}\n}}\n\
             template none {{\n run {{{{ used }}}}\n}}\ntask a {{\n t 1\n words 1\n}}\n",
            dir.path().canonicalize().unwrap().display()
        );
        assert_eq!(
            check_files(&main, &[("v.yaml", "a: 1\n")]),
            [
                "W main.task:3:5: variable 'unused' is never used",
                "W main.task:5:15: parameter 'b' is never used",
                "W main.task:6:6: variable 'c' is never used",
                "W main.task:12:10: template 'none' is never used",
            ]
        );
    }

    #[test]
    fn paths_two_tasks_write() {
        let one = |a: &str, b: &str| {
            let found = check_str(&format!("task a {{\n{a}\n}}\ntask b {{\n{b}\n}}\n"));
            assert!(found.len() < 2, "{found:?}");
            found.into_iter().next().unwrap_or_default()
        };
        let found = one(" file \"~/x\" \"1\"", " workdir \"~\"\n file \"./x\" \"2\"");
        assert!(
            found.starts_with(
                "W main.task:6:2: task 'b' writes ~/x too, differently from task 'a' ("
            ) && found.ends_with("main.task:2)"),
            "{found}"
        );
        assert!(one(" file \"/x\" \"1\"", " line \"/x\" \"2\"").contains("writes /x too"));
        assert!(one(" directory \"/x\"", " directory \"/x\" mode 700").contains("/x too"));
        // The same thing, or only one of them at a time.
        assert_eq!(one(" file \"/x\" \"1\"", " file \"/x\" \"1\""), "");
        assert_eq!(one(" line \"/x\" \"1\"", " line \"/x\" \"2\""), "");
        assert_eq!(
            one(
                " if a\n file \"/x\" \"1\"",
                " unless a {\n  file \"/x\" \"2\"\n }"
            ),
            ""
        );
        assert_eq!(
            one(" file \"{{ tmp }}/x\" \"1\"", " file \"{{ tmp }}/x\" \"2\""),
            ""
        );
        assert_eq!(
            one(" file \"/x\" \"1\"\n file \"/x\" \"2\"", " run true"),
            ""
        );
        // One template, called with the same path and something else in it.
        let template = "template t(d, x) {\n workdir \"~/{{ d }}\"\n file \"k\" \"{{ x }}\"\n}\n";
        let calls = |b: &str| {
            check_str(&format!(
                "{template}task a {{\n t s 1\n}}\ntask b {{\n {b}\n}}\n"
            ))
        };
        assert_eq!(calls("t s 2").len(), 1);
        assert!(calls("t s 1").is_empty() && calls("t o 2").is_empty());
    }

    #[test]
    fn goes_on_after_mistakes_in_the_syntax() {
        let found = check_str(
            "let x \"no\"\nbogus {\n it's }\n}\n\
             task a neds b {\n run {{ x }}\n}\n\
             task c needs a d {\n file \"/x\" mode 9 \"\"\"\n  }\n  \"\"\"\n\
             \x20setting on {\n  gte x\n  set y\n }\n if true {\n  file 1\n }\n run {{ nope }}\n}\n\
             fial\n",
        );
        let lines: Vec<&str> = found
            .iter()
            .map(|f| f.split(": ").next().unwrap())
            .collect();
        assert_eq!(
            lines,
            [
                "main.task:1:7",
                "main.task:2:1",
                "main.task:5:8",
                "main.task:8:16",
                "main.task:9:12",
                "main.task:13:3",
                "main.task:17:8",
                "main.task:19:9",
                "main.task:21:1",
            ],
            "{found:#?}"
        );
        // A `}` that's missing doesn't take the next task with it.
        let found =
            check_str("task a {\n if true {\n  run true\n}\nsudo task b {\n run {{ nope }}\n}\n");
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].contains("main.task:1:1: missing closing '}'"));
        assert!(found[1].starts_with("main.task:6:9: unknown variable 'nope'"));
    }

    #[test]
    fn references_with_suggestions() {
        let found = check_str(
            "template pkg {\n run {{ args }}\n}\ntask yay {\n pkg a\n}\ntask a needs yya {\n pgk b\n fiel \"/x\" \"y\"\n}\nsubtask s of aa {\n run true\n}\n",
        );
        assert_eq!(
            found,
            [
                "main.task:7:14: task 'a' needs unknown task 'yya', did you mean `yay`?",
                "main.task:8:2: unknown directive or template 'pgk', did you mean `pkg`?",
                "main.task:9:2: unknown directive or template 'fiel', did you mean `file`?",
                "main.task:11:14: task 's' needs unknown task 'aa', did you mean `a`?",
            ]
        );
    }

    #[test]
    fn includes() {
        // Skipped ones are read too, and what they use counts.
        let found = check_files(
            "let theirs = 1\nlet nobodys = 2\ninclude \"a.task\" if false\ninclude \"b.task\" if false\n",
            &[
                ("a.task", "task x {\n run {{ theirs }} {{ nope }}\n}\n"),
                ("b.task", "task x {\n run true\n}\n"),
            ],
        );
        assert_eq!(found, ["a.task:2:22: unknown variable 'nope'"]);
        let found = check_files(
            "let nobodys = 2\nlet theirs = 1\ninclude \"a.task\" if false\n",
            &[("a.task", "task x {\n run {{ theirs }}\n}\n")],
        );
        assert_eq!(found, ["W main.task:1:5: variable 'nobodys' is never used"]);
        // One that can't be read hides its names, nothing else.
        let found = check_files(
            "include \"a.task\"\ninclude \"nope.task\"\ntask a needs x {\n run true\n}\n",
            &[("a.task", "include \"main.task\"\n")],
        );
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].starts_with("a.task:1:1: ") && found[0].contains("includes itself"));
        assert!(found[1].starts_with("main.task:2:1: failed to read"));
    }

    #[test]
    fn in_blocks_mirrors_and_modes() {
        let files = [
            ("files/home/app/a", "{{ nope }}"),
            ("files/etc/x", ""),
            ("files/home/app/conf/c", ""),
        ];
        let found = check_files(
            "let bad = 9\nlet good = 600\ntemplate key(name, mode) {\n file \"{{ name }}\" mode {{ mode }} \"\"\n}\n\
             task a {\n in \"~/{{ dirname }}\" {\n }\n in \"~/app\" {\n  file \"a\" template from \"files/\"\n  file \"b\" from \"files/\"\n\
             \x20 directory \"conf\" from \"files/\"\n  key k 600\n  key l {{ bad }}\n }\n file \"/etc/x\" mode {{ good }} from \"files/\"\n\
             \x20file \"{{ home }}/app/c\" from \"files/\"\n file \"/{{ tmp }}\" from \"files/\"\n}\n",
            &files,
        );
        assert_eq!(
            found,
            [
                "files/home/app/a:1:4: unknown variable 'nope'",
                "main.task:4:20: invalid octal mode '9', from `mode {{ mode }}`",
                "main.task:7:11: unknown variable 'dirname'",
                "main.task:11:12: files/home/app/b doesn't exist",
                "main.task:17:26: files/home/app/c doesn't exist",
            ]
        );
    }

    #[test]
    fn the_wrong_directory_for_a_stack() {
        // Copied from another task, with its directory left in.
        let found = check_str(
            "template secret(name, text) {\n file \"{{ name }}\" \"{{ text }}\"\n}\n\
             task a {\n in \"~/stacks/a\" {\n  secret key 1\n }\n}\ntask b {\n in \"~/stacks/a\" {\n  secret key 2\n }\n}\n",
        );
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("task 'b' writes ~/stacks/a/key too"));
    }
}
