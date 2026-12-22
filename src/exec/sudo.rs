//! Ask for sudo credentials once, then keep them fresh, so tasks running in
//! parallel never prompt for a password at the same time.

use crate::ui::ui;
use anyhow::{Result, bail};
use console::style;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

#[derive(PartialEq)]
enum State {
    Unknown,
    Authenticated,
    /// Authentication failed once; don't ask again for every task.
    Failed,
}

static STATE: Mutex<State> = Mutex::new(State::Unknown);

/// Make sure sudo has cached credentials. The first time, the live display
/// pauses and sudo itself asks (password, security key or fingerprint), so
/// taskpod never sees the password.
pub fn ensure(task: &str, ctx: &crate::vars::Ctx) -> Result<()> {
    if let Some(remote) = &ctx.remote {
        return remote.ensure_sudo(task);
    }
    if cfg!(not(unix)) {
        return Ok(());
    }
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    match *state {
        State::Authenticated => return Ok(()),
        State::Failed => bail!("sudo authentication failed earlier in this run"),
        State::Unknown => {}
    }
    if !sudo(&["-n", "true"]) {
        let ok = ui().suspend(|| {
            eprintln!(
                "{} {} {}",
                style("🔒").yellow(),
                style(format!("{task} needs sudo")).bold(),
                style("· authenticate once for the whole run").dim()
            );
            crate::tty::clean(Command::new("sudo").arg("-v"))
                .status()
                .is_ok_and(|s| s.success())
        });
        if !ok {
            *state = State::Failed;
            bail!("sudo authentication failed");
        }
    }
    *state = State::Authenticated;
    std::thread::spawn(|| {
        loop {
            std::thread::sleep(Duration::from_secs(60));
            sudo(&["-n", "-v"]);
        }
    });
    Ok(())
}

fn sudo(args: &[&str]) -> bool {
    crate::tty::clean(Command::new("sudo").args(args))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Whether a script calls sudo. Quoted text, like `echo "run sudo x"`, and
/// comments don't count, but a `$( )` in double quotes does.
pub fn mentions_sudo(script: &str) -> bool {
    /// What the text being read is in, innermost last.
    #[derive(PartialEq)]
    enum In {
        Double,
        /// `$( )`, or parentheses in one.
        Parens,
        Backticks,
    }
    let mut code = String::with_capacity(script.len());
    let mut stack: Vec<In> = Vec::new();
    let mut chars = script.chars();
    let mut heredocs: Vec<String> = Vec::new();
    let mut word_start = true;
    while let Some(c) = chars.next() {
        let quoted = stack.last() == Some(&In::Double);
        let starts_word = std::mem::replace(
            &mut word_start,
            !quoted && (c.is_whitespace() || matches!(c, ';' | '&' | '|' | '(')),
        );
        match c {
            // Outside quotes the character stands for itself: `\sudo` runs
            // sudo, and `it\'s` has no quote in it.
            '\\' => {
                let escaped = chars.next();
                code.extend(escaped.filter(|_| !quoted));
            }
            '"' => {
                if quoted {
                    stack.pop();
                } else {
                    stack.push(In::Double);
                }
                code.push(' ');
            }
            // A heredoc's text has no quotes, but may be a script for `sh`.
            '<' if !quoted && chars.as_str().starts_with('<') => {
                let rest = &script[script.len() - chars.as_str().len() - 1..];
                let (delimiter, len) = crate::parser::heredoc(rest);
                heredocs.extend(delimiter);
                chars = rest[len..].chars();
                code.push(' ');
            }
            '\n' if !quoted && !heredocs.is_empty() => {
                let rest = chars.as_str();
                let len = crate::parser::heredoc_text(rest, &heredocs);
                heredocs.clear();
                code.push('\n');
                code.push_str(&rest[..len]);
                chars = rest[len..].chars();
            }
            '$' if chars.as_str().starts_with('(') => {
                chars.next();
                stack.push(In::Parens);
                code.push(' ');
                word_start = true;
            }
            '`' => {
                if stack.last() == Some(&In::Backticks) {
                    stack.pop();
                } else {
                    stack.push(In::Backticks);
                    word_start = true;
                }
                code.push(' ');
            }
            _ if quoted => {}
            '\'' => {
                chars.by_ref().find(|c| *c == '\'');
                code.push(' ');
            }
            // An apostrophe in a comment isn't a quote.
            '#' if starts_word => {
                chars.by_ref().find(|c| *c == '\n');
                word_start = true;
                code.push(' ');
            }
            '(' if !stack.is_empty() => {
                stack.push(In::Parens);
                code.push(c);
            }
            ')' => {
                if stack.last() == Some(&In::Parens) {
                    stack.pop();
                }
                code.push(c);
            }
            c => code.push(c),
        }
    }
    code.split(|c: char| !(c.is_alphanumeric() || c == '-' || c == '_'))
        .any(|word| word == "sudo")
}

#[cfg(test)]
mod tests {
    #[test]
    fn detects_sudo() {
        assert!(super::mentions_sudo("echo x | sudo tee /etc/x"));
        assert!(super::mentions_sudo("a &&sudo b"));
        assert!(!super::mentions_sudo("pseudo-random sudoers"));
        assert!(!super::mentions_sudo("echo \"run 'sudo x'\" 'sudo'"));
        assert!(super::mentions_sudo("echo \"a\\\"\" && sudo b"));
        assert!(super::mentions_sudo("echo it\\'s && sudo b"));
        assert!(super::mentions_sudo("\\sudo b"));
        assert!(super::mentions_sudo("# don't ask twice\nsudo b"));
        assert!(!super::mentions_sudo("true # sudo isn't needed\ntrue"));
        assert!(super::mentions_sudo("echo a#b && sudo b # it's"));
        assert!(super::mentions_sudo("cat <<EOF\nit's\nEOF\nsudo b"));
        assert!(super::mentions_sudo("sh <<EOF\nsudo b\nEOF"));
        assert!(!super::mentions_sudo("cat <<EOF\nit's\nEOF\necho 'sudo'"));
        assert!(super::mentions_sudo("x=\"$(sudo cat /etc/x)\""));
        assert!(super::mentions_sudo("x=\"`sudo cat /etc/x`\""));
        assert!(super::mentions_sudo("x=\"$(echo \"a (b)\")\"; sudo b"));
        assert!(!super::mentions_sudo("x=\"$(echo \"sudo\") sudo\""));
    }
}
