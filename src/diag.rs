//! Mistakes in task files, with where they are, and suggestions for
//! misspelled names.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A file's text, kept to work out the lines of places in it.
pub struct Source {
    pub path: PathBuf,
    pub text: String,
}

impl Source {
    pub fn new(path: PathBuf, text: impl Into<String>) -> Arc<Self> {
        Arc::new(Source {
            path,
            text: text.into(),
        })
    }

    /// The line and column of a position, counted from 1.
    pub fn line_col(&self, pos: usize) -> (usize, usize) {
        let before = &self.text[..pos.min(self.text.len())];
        let line = before.matches('\n').count() + 1;
        let col = before.rsplit('\n').next().map_or(0, |l| l.chars().count()) + 1;
        (line, col)
    }

    /// All of it.
    pub fn whole(self: &Arc<Self>) -> Place {
        Place {
            source: Arc::clone(self),
            start: 0,
            end: self.text.len(),
            outer: 0,
        }
    }
}

/// Where a statement is written.
#[derive(Clone)]
pub struct Place {
    pub source: Arc<Source>,
    pub start: usize,
    pub end: usize,
    /// Where the statement around it starts, for one line of a call block or
    /// a `lines` block: part of what it says is in the block's first line.
    pub outer: usize,
}

impl fmt::Debug for Place {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{self}")
    }
}

impl fmt::Display for Place {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let (line, _) = self.source.line_col(self.start);
        write!(f, "{}:{line}", self.source.path.display())
    }
}

impl Place {
    fn text(&self, start: usize) -> &str {
        &self.source.text[start..self.end]
    }

    /// Where `find` finds something in it, or in the statement around it.
    fn find(&self, find: impl Fn(&str) -> Option<usize>) -> usize {
        [self.start, self.outer]
            .into_iter()
            .find_map(|start| Some(start + find(self.text(start))?))
            .unwrap_or(self.start)
    }

    /// The position of `{{ inner }}`, `inner` as it's written, spaces trimmed.
    pub fn variable(&self, inner: &str) -> usize {
        self.find(|text| {
            crate::vars::uses(text)
                .into_iter()
                .find(|(at, used)| used.unwrap_or(&text[at + 2..]).trim() == inner)
                .map(|(at, _)| at + text[at..].find(inner).unwrap_or(0))
        })
    }

    /// The position of a word.
    pub fn word(&self, word: &str) -> usize {
        self.find(|text| find_word(text, word))
    }

    /// The position of `name` in one of the `needs` in it.
    pub fn need(&self, name: &str) -> usize {
        self.find(|text| {
            let mut from = 0;
            while let Some(at) = find_word(&text[from..], "needs") {
                let start = from + at;
                let rest = &text[start..];
                let mut end = 0;
                for line in rest.split_inclusive('\n') {
                    end += line.len();
                    if !line.trim_end().ends_with('\\') {
                        break;
                    }
                }
                if let Some(at) = find_word(&rest[..end], name) {
                    return Some(start + at);
                }
                from = start + 5;
            }
            None
        })
    }

    pub fn error(&self, pos: usize, message: impl Into<String>) -> Diagnostic {
        self.diagnostic(Severity::Error, pos, message)
    }

    pub fn warning(&self, pos: usize, message: impl Into<String>) -> Diagnostic {
        self.diagnostic(Severity::Warning, pos, message)
    }

    pub fn diagnostic(
        &self,
        severity: Severity,
        pos: usize,
        message: impl Into<String>,
    ) -> Diagnostic {
        Diagnostic {
            severity,
            path: self.source.path.clone(),
            at: Some(self.source.line_col(pos)),
            message: message.into(),
        }
    }
}

fn find_word(text: &str, word: &str) -> Option<usize> {
    let part = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '.' | '+');
    text.match_indices(word)
        .find(|(at, _)| !text[..*at].ends_with(part) && !text[at + word.len()..].starts_with(part))
        .map(|(at, _)| at)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Severity {
    Error,
    Warning,
}

/// Shown as `file:line:col: message`, which the VS Code extension reads.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Diagnostic {
    pub severity: Severity,
    pub path: PathBuf,
    /// The line and column, from 1.
    pub at: Option<(usize, usize)>,
    pub message: String,
}

impl Diagnostic {
    /// About a whole file.
    pub fn file(path: &Path, message: impl Into<String>) -> Self {
        Diagnostic {
            severity: Severity::Error,
            path: path.to_path_buf(),
            at: None,
            message: message.into(),
        }
    }
}

impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let path = self.path.display();
        match self.at {
            Some((line, col)) => write!(f, "{path}:{line}:{col}: {}", self.message),
            None => write!(f, "{path}: {}", self.message),
        }
    }
}

impl std::error::Error for Diagnostic {}

/// Every mistake that keeps a file from being used, a line for each.
#[derive(Debug)]
pub struct Errors(pub Vec<Diagnostic>);

impl fmt::Display for Errors {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let lines: Vec<String> = self.0.iter().map(Diagnostic::to_string).collect();
        write!(f, "{}", lines.join("\n"))
    }
}

impl std::error::Error for Errors {}

/// ``, did you mean `x`?`` for the closest name, if one is close enough.
pub fn did_you_mean<'a>(name: &str, candidates: impl IntoIterator<Item = &'a str>) -> String {
    let wanted = name.to_lowercase();
    let limit = (wanted.chars().count() / 4).clamp(1, 3);
    candidates
        .into_iter()
        .filter(|c| *c != name)
        .map(|c| (distance(&wanted, &c.to_lowercase()), c))
        .filter(|(d, _)| *d <= limit)
        .min()
        .map(|(_, c)| format!(", did you mean `{c}`?"))
        .unwrap_or_default()
}

/// How many letters to add, drop, change or swap with the next to get from
/// one word to the other.
fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut before = Vec::new();
    let mut last: Vec<usize> = (0..=b.len()).collect();
    for i in 1..=a.len() {
        let mut row = vec![i];
        for j in 1..=b.len() {
            let change = last[j - 1] + usize::from(a[i - 1] != b[j - 1]);
            let mut best = change.min(last[j] + 1).min(row[j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                let swapped: &Vec<usize> = &before;
                best = best.min(swapped[j - 2] + 1);
            }
            row.push(best);
        }
        before = std::mem::replace(&mut last, row);
    }
    last[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn suggests_close_names() {
        let names = ["versions.uv.version", "versions.uv.sha256", "home"];
        assert_eq!(
            did_you_mean("versions.uv.versoin", names),
            ", did you mean `versions.uv.version`?"
        );
        assert_eq!(did_you_mean("HOME", names), ", did you mean `home`?");
        assert_eq!(did_you_mean("nothing", names), "");
        assert_eq!(distance("ab", "ba"), 1);
        assert_eq!(distance("", "abc"), 3);
    }

    #[test]
    fn finds_places() {
        let text = "task a needs b-c b {\n run \\{{ x }} {{ y }} {{x}}\n}\n";
        let place = Source::new("t".into(), text).whole();
        assert_eq!(place.source.line_col(place.need("b")), (1, 18));
        assert_eq!(place.source.line_col(place.variable("x")), (2, 25));
        assert_eq!(place.variable("nope"), 0);
    }
}
