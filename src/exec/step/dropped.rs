//! Files a task used to have: the journal keeps which files and directories
//! each task wrote, so when one is gone from the task file (a step taken out,
//! a path with a new version in it, a file gone from a `directory`'s source)
//! the next run undoes it, as `--undo` would have: deletes it if taskpod
//! created it, or puts back what was there before.
//!
//! It only ever touches what the undo journal says taskpod changed, and
//! leaves a file alone when anything is unclear: when it changed since
//! taskpod wrote it, when any task still has it (whatever its guards say), or
//! when a path in the task file can't be worked out.

use super::*;

impl<'r> TaskRun<'r> {
    /// Note that the task has `path`, with `content` if it's a file. One that
    /// `keep` covers is never undone, so it's not kept track of.
    pub(super) fn wrote(
        &mut self,
        file: &FileStep,
        path: &Path,
        root: bool,
        content: Option<&[u8]>,
    ) {
        if self.checking() {
            return;
        }
        if file.keep || self.keeping > 0 {
            self.unwritten.push(path.to_path_buf());
            return;
        }
        self.written.push(journal::Written {
            path: path.to_path_buf(),
            root,
            dir: content.is_none(),
            sha256: content
                .filter(|c| !pull::has_secret(&String::from_utf8_lossy(c)))
                .map(sha256_hex),
        });
    }

    /// Put what [`Self::wrote`] noted in the journal.
    pub(super) fn save_written(&mut self) -> Result<()> {
        let written = std::mem::take(&mut self.written);
        let forget = std::mem::take(&mut self.unwritten);
        if self.checking() || written.is_empty() && forget.is_empty() {
            return Ok(());
        }
        let file = self.runner.file;
        journal::update_written(&file.ctx, &file.path, &self.task.name, &written, &forget)
    }

    /// After an undo, the task has no files.
    pub(super) fn forget_task_files(&mut self) -> Result<()> {
        if self.checking() {
            return Ok(());
        }
        let file = self.runner.file;
        let had = journal::read_written(&file.ctx, &file.path, &self.task.name)?;
        self.unwritten.extend(had.into_iter().map(|w| w.path));
        Ok(())
    }

    /// Undo the files the task had in an earlier run that no task has now.
    /// Before its steps, so `changed` steps follow it like any other change.
    pub(super) fn undo_dropped(&mut self) -> Result<()> {
        let file = self.runner.file;
        if self.runner.opts.pull {
            return Ok(());
        }
        let mut had = journal::read_written(&file.ctx, &file.path, &self.task.name)?;
        if had.is_empty() {
            return Ok(());
        }
        // This task's own first: mostly that's all of them, and other tasks'
        // paths don't have to be worked out.
        let mut paths = HashSet::new();
        if !self.task_paths(self.task, true, &mut paths) {
            return Ok(());
        }
        had.retain(|w| !paths.contains(&w.path));
        if had.is_empty() {
            return Ok(());
        }
        for task in file.tasks.values().filter(|t| t.name != self.task.name) {
            if !self.task_paths(task, true, &mut paths) {
                return Ok(());
            }
        }
        had.retain(|w| !paths.contains(&w.path));
        self.followed = self.task.body.steps.iter().any(|s| file.has_changed(s));
        // What's in a directory before the directory.
        for old in had.iter().rev() {
            if old.dir {
                self.undo_dropped_dir(old)?;
            } else {
                self.undo_dropped_file(old)?;
            }
        }
        Ok(())
    }

    fn undo_dropped_file(&mut self, old: &journal::Written) -> Result<()> {
        let ctx = &self.runner.file.ctx;
        let task = self.task.name.clone();
        let path = &old.path;
        let label = format!("file {} · no longer in the task file", path.display());
        let as_root = self.reads_as_root() && old.root;
        let current = target::read(ctx, &task, path, as_root)?;
        let previous = match journal::read(ctx, &task, path, old.root, as_root)? {
            // It was there before, and taskpod never changed it.
            Entry::None => {
                self.unwritten.push(path.clone());
                return Ok(());
            }
            Entry::Unreadable => None,
            Entry::Some(previous) => Some(previous),
        };
        if current == Current::Missing && matches!(previous, None | Some(Previous::Missing)) {
            return self.forget_dropped(old);
        }
        if let (Current::Content(now), Some(sha256)) = (&current, &old.sha256)
            && sha256_hex(now) != *sha256
        {
            let text = format!("{label}, but changed since taskpod wrote it: left as it is");
            self.notice(&text, 0);
            self.unwritten.push(path.clone());
            return Ok(());
        }
        let what = match &previous {
            Some(Previous::Missing) => "delete it, taskpod created it".to_string(),
            Some(Previous::File { .. }) => "put back what was there before taskpod".to_string(),
            None => format!("put back what was there before taskpod{UNREAD_JOURNAL}"),
        };
        self.change(0, &format!("{label}, {what}"));
        if self.mode() != Mode::Run {
            return Ok(());
        }
        self.owe()?;
        let previous = previous
            .ok_or_else(|| anyhow!("can't read the undo journal's entry for {}", path.display()))?;
        self.put_back(path, previous, old.root, old.root)?;
        self.forget_dropped(old)
    }

    fn undo_dropped_dir(&mut self, old: &journal::Written) -> Result<()> {
        let ctx = &self.runner.file.ctx;
        let task = self.task.name.clone();
        let path = &old.path;
        let label = format!("directory {} · no longer in the task file", path.display());
        let as_root = self.reads_as_root() && old.root;
        let previous = match journal::read(ctx, &task, path, old.root, as_root)? {
            Entry::None => {
                self.unwritten.push(path.clone());
                return Ok(());
            }
            Entry::Unreadable => None,
            Entry::Some(previous) => Some(previous),
        };
        let state = target::dir_state(ctx, &task, path, as_root)?;
        if matches!(state, DirState::Missing | DirState::NotDir) {
            return self.forget_dropped(old);
        }
        let what = match &previous {
            // What's in it isn't taskpod's: the directory stays with it.
            Some(Previous::Missing) if state == DirState::NotEmpty => {
                self.unwritten.push(path.clone());
                return Ok(());
            }
            Some(Previous::Missing) => "delete it, taskpod created it".to_string(),
            Some(Previous::File { mode, .. }) => format!("put back mode {mode:o}"),
            None => format!("put back what was there before taskpod{UNREAD_JOURNAL}"),
        };
        self.change(0, &format!("{label}, {what}"));
        if self.mode() != Mode::Run {
            return Ok(());
        }
        self.owe()?;
        match previous {
            Some(Previous::Missing) => target::remove_dir(ctx, &task, path, old.root),
            Some(Previous::File { mode, owner, .. }) => {
                let owner = old.root.then_some(owner.as_str());
                target::make_dir(ctx, &task, path, mode, owner, old.root)
            }
            None => bail!("can't read the undo journal's entry for {}", path.display()),
        }
        .with_context(|| format!("failed to undo {}", path.display()))?;
        self.forget_dropped(old)
    }

    /// It's undone: neither part of the journal has to know it.
    fn forget_dropped(&mut self, old: &journal::Written) -> Result<()> {
        if self.checking() {
            return Ok(());
        }
        journal::remove(&self.runner.file.ctx, &self.task.name, &old.path, old.root)?;
        self.unwritten.push(old.path.clone());
        Ok(())
    }

    /// Add the paths `task`'s steps write to `out`. False if some can't be
    /// worked out, with only variables that are [known](Scope::known) if
    /// `known` says so.
    pub(super) fn task_paths(&self, task: &Task, known: bool, out: &mut HashSet<PathBuf>) -> bool {
        let root = self.runner.root_scope();
        let root = if known { root.known() } else { root };
        let scope = root.child(&task.vars);
        let tmp = crate::vars::tmp_vars(&scope, true);
        let scope = scope.child(&tmp);
        let Ok(cwd) = self.runner.workdir(task, &scope) else {
            return false;
        };
        self.block_paths(&task.body, &scope, &cwd, out)
    }

    /// The same for a block, whose steps run in `cwd`. Guards don't count: a
    /// file in a block that doesn't apply now is still the task file's.
    fn block_paths(
        &self,
        block: &Block,
        scope: &Scope,
        cwd: &Path,
        out: &mut HashSet<PathBuf>,
    ) -> bool {
        let ctx = &self.runner.file.ctx;
        // `join` gives an absolute path as it is.
        let target =
            |path: &str| -> Result<PathBuf> { Ok(cwd.join(ctx.target_path(&scope.expand(path)?))) };
        let mut all = true;
        for step in &block.steps {
            all &= match step {
                Step::File(file) => target(&file.path).is_ok_and(|path| {
                    let known = match &file.source {
                        FileSource::Copy(source) if file.dir => {
                            let mut names = Vec::new();
                            let listed = copy_source(source, scope, source_dir(file, &ctx.dir))
                                .and_then(|dir| list_files(&dir, "", &mut names));
                            out.extend(names.iter().map(|name| path.join(name)));
                            listed.is_ok()
                        }
                        _ => true,
                    };
                    out.insert(path);
                    known
                }),
                Step::Line(line) => target(&line.path).is_ok_and(|path| {
                    out.insert(path);
                    true
                }),
                Step::Block(inner) => {
                    let own = self.nested_paths(inner, scope, cwd, out);
                    let other = inner.otherwise.as_ref();
                    own & other.is_none_or(|other| self.nested_paths(other, scope, cwd, out))
                }
                Step::Call { template, args } => {
                    let template = &self.runner.file.templates[template];
                    !self.writes_files(&template.body)
                        || Call::new(template, args, scope).is_ok_and(|call| {
                            let call_scope = scope.child(&call.args);
                            let inner = call_scope.child(&call.vars);
                            let tmp = crate::vars::tmp_vars(&inner, true);
                            self.nested_paths(&template.body, &inner.child(&tmp), cwd, out)
                        })
                }
                _ => true,
            };
        }
        all
    }

    fn writes_files(&self, block: &Block) -> bool {
        let other = block.otherwise.as_ref();
        other.is_some_and(|other| self.writes_files(other))
            || block.steps.iter().any(|step| match step {
                Step::File(_) | Step::Line(_) => true,
                Step::Block(inner) => self.writes_files(inner),
                Step::Call { template, .. } => {
                    self.writes_files(&self.runner.file.templates[template].body)
                }
                _ => false,
            })
    }

    /// The same as [`Self::block_paths`] for a template's body or an inline
    /// block, in its `workdir`.
    fn nested_paths(
        &self,
        block: &Block,
        scope: &Scope,
        cwd: &Path,
        out: &mut HashSet<PathBuf>,
    ) -> bool {
        let Some(dir) = &block.workdir else {
            return self.block_paths(block, scope, cwd, out);
        };
        let Ok(dir) = scope.expand(dir) else {
            return false;
        };
        let dir = cwd.join(self.runner.file.ctx.target_path(&dir));
        self.block_paths(block, scope, &dir, out)
    }
}
