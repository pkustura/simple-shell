//! Turning a line of user input into something we can execute.
//!
//! Parsing happens in two passes:
//!
//! 1. `tokenize` walks the characters and produces a flat list of
//!    `Token`s: words (with quotes and backslashes already handled) and
//!    operators like `|`, `&`, `;`, `>`, `2>>`, `>&`.
//! 2. `parse` walks the tokens and groups them into `Pipeline`s, each made
//!    of one or more `SimpleCommand`s with their redirections.
//!
//! Splitting it this way keeps the "which characters are special" logic
//! separate from the "what does the grammar look like" logic.

use std::fmt;

/// Which way a redirection points, and whether it truncates or appends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RedirectMode {
    /// `<file`: open the file for reading.
    Read,
    /// `>file`: create/truncate the file for writing.
    Write,
    /// `>>file`: create the file if needed, write at the end.
    Append,
}

/// What a redirection points at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RedirectTarget {
    /// A path on disk, e.g. `out.txt`.
    File(String),
    /// Another file descriptor, e.g. the `1` in `2>&1`.
    Fd(i32),
}

/// A single redirection such as `2>>errors.log` or `2>&1`.
///
/// `fd` is the descriptor *in the child* that gets replaced: 0 is stdin,
/// 1 is stdout, 2 is stderr.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Redirect {
    pub fd: i32,
    pub mode: RedirectMode,
    pub target: RedirectTarget,
}

/// One program invocation: `grep -i foo < input.txt`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SimpleCommand {
    pub argv: Vec<String>,
    /// Applied in order, just like bash, so `>out 2>&1` and `2>&1 >out`
    /// mean different things.
    pub redirects: Vec<Redirect>,
}

/// Commands joined by `|`, optionally run in the background with `&`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pipeline {
    pub commands: Vec<SimpleCommand>,
    pub background: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RedirOp {
    In,         // <
    Out,        // >
    Append,     // >>
    DupOut,     // >&
    DupIn,      // <&
    Both,       // &>   (stdout and stderr to the same file)
    BothAppend, // &>>
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Token {
    Word(String),
    Pipe,
    Amp,
    Semi,
    /// `fd` is the optional number written right before the operator,
    /// like the `2` in `2>`.
    Redir {
        fd: Option<i32>,
        op: RedirOp,
    },
}

/// Parse a full input line into the pipelines it contains.
///
/// `a | b & c ; d` gives three pipelines: `a | b` (background), `c` and `d`.
pub fn parse(line: &str) -> Result<Vec<Pipeline>, String> {
    let tokens = tokenize(line)?;
    let mut pipelines = Vec::new();
    let mut commands: Vec<SimpleCommand> = Vec::new();
    let mut current = SimpleCommand::default();
    let mut tokens = tokens.into_iter();

    while let Some(token) = tokens.next() {
        match token {
            Token::Word(word) => current.argv.push(word),
            Token::Redir { fd, op } => {
                // Every redirection operator needs a word after it.
                let target = match tokens.next() {
                    Some(Token::Word(word)) => word,
                    _ => return Err(format!("syntax error: expected a file name after `{}`", op)),
                };
                current.redirects.extend(build_redirects(fd, op, target)?);
            }
            Token::Pipe => {
                if current.argv.is_empty() {
                    return Err("syntax error near `|`".to_string());
                }
                commands.push(std::mem::take(&mut current));
            }
            Token::Amp | Token::Semi => {
                let background = token == Token::Amp;
                if current.argv.is_empty() {
                    // A lone `;` or `&` with nothing before it.
                    if !commands.is_empty() || background {
                        let op = if background { "&" } else { ";" };
                        return Err(format!("syntax error near `{}`", op));
                    }
                    continue;
                }
                commands.push(std::mem::take(&mut current));
                pipelines.push(Pipeline {
                    commands: std::mem::take(&mut commands),
                    background,
                });
            }
        }
    }

    if !current.argv.is_empty() {
        commands.push(current);
    } else if !commands.is_empty() {
        // Line ended right after a `|`.
        return Err("syntax error: expected a command after `|`".to_string());
    } else if !current.redirects.is_empty() {
        return Err("syntax error: redirection without a command".to_string());
    }
    if !commands.is_empty() {
        pipelines.push(Pipeline {
            commands,
            background: false,
        });
    }
    Ok(pipelines)
}

/// Turn one redirection operator plus its target word into `Redirect`s.
fn build_redirects(fd: Option<i32>, op: RedirOp, target: String) -> Result<Vec<Redirect>, String> {
    let file = |fd, mode| Redirect {
        fd,
        mode,
        target: RedirectTarget::File(target.clone()),
    };
    let dup = |fd, mode| -> Result<Redirect, String> {
        let other: i32 = target
            .parse()
            .map_err(|_| format!("`{}`: expected a file descriptor number", target))?;
        Ok(Redirect {
            fd,
            mode,
            target: RedirectTarget::Fd(other),
        })
    };

    Ok(match op {
        RedirOp::In => vec![file(fd.unwrap_or(0), RedirectMode::Read)],
        RedirOp::Out => vec![file(fd.unwrap_or(1), RedirectMode::Write)],
        RedirOp::Append => vec![file(fd.unwrap_or(1), RedirectMode::Append)],
        RedirOp::DupIn => vec![dup(fd.unwrap_or(0), RedirectMode::Read)?],
        RedirOp::DupOut => vec![dup(fd.unwrap_or(1), RedirectMode::Write)?],
        // `&>file` is shorthand for `>file 2>&1`.
        RedirOp::Both | RedirOp::BothAppend => {
            let mode = if op == RedirOp::Both {
                RedirectMode::Write
            } else {
                RedirectMode::Append
            };
            vec![
                file(1, mode),
                Redirect {
                    fd: 2,
                    mode: RedirectMode::Write,
                    target: RedirectTarget::Fd(1),
                },
            ]
        }
    })
}

/// Split a line into tokens, handling quotes, backslashes and comments.
fn tokenize(line: &str) -> Result<Vec<Token>, String> {
    let mut tokens = Vec::new();
    let mut chars = line.chars().peekable();

    // The word being built. `in_word` is separate from `word.is_empty()`
    // so that `""` still produces an (empty) argument.
    let mut word = String::new();
    let mut in_word = false;
    // Whether any part of the current word was quoted. `2>` is a redirect
    // of fd 2, but `"2">` is the word "2" followed by `>`.
    let mut quoted = false;

    // Push the current word (if any) and reset the buffers.
    fn finish(tokens: &mut Vec<Token>, word: &mut String, in_word: &mut bool, quoted: &mut bool) {
        if *in_word {
            tokens.push(Token::Word(std::mem::take(word)));
        }
        *in_word = false;
        *quoted = false;
    }

    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => finish(&mut tokens, &mut word, &mut in_word, &mut quoted),

            // A `#` at the start of a word starts a comment.
            '#' if !in_word => break,

            '\'' => {
                // Single quotes: everything is literal until the next `'`.
                in_word = true;
                quoted = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => word.push(c),
                        None => return Err("unterminated single quote".to_string()),
                    }
                }
            }
            '"' => {
                // Double quotes: literal except that `\"` and `\\` are escapes.
                in_word = true;
                quoted = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') => match chars.next() {
                            Some(c @ ('"' | '\\' | '$' | '`')) => word.push(c),
                            Some(c) => {
                                word.push('\\');
                                word.push(c);
                            }
                            None => return Err("unterminated double quote".to_string()),
                        },
                        Some(c) => word.push(c),
                        None => return Err("unterminated double quote".to_string()),
                    }
                }
            }
            '\\' => {
                // Backslash outside quotes: the next character is literal.
                in_word = true;
                quoted = true;
                if let Some(c) = chars.next() {
                    word.push(c);
                }
            }

            '|' => {
                finish(&mut tokens, &mut word, &mut in_word, &mut quoted);
                tokens.push(Token::Pipe);
            }
            ';' => {
                finish(&mut tokens, &mut word, &mut in_word, &mut quoted);
                tokens.push(Token::Semi);
            }
            '&' => {
                finish(&mut tokens, &mut word, &mut in_word, &mut quoted);
                if chars.peek() == Some(&'>') {
                    chars.next();
                    let op = if chars.peek() == Some(&'>') {
                        chars.next();
                        RedirOp::BothAppend
                    } else {
                        RedirOp::Both
                    };
                    tokens.push(Token::Redir { fd: None, op });
                } else {
                    tokens.push(Token::Amp);
                }
            }
            '<' | '>' => {
                // If the word right before the operator is all digits (and
                // unquoted), it's the fd number: `2>`, `10<`.
                let fd = if in_word
                    && !quoted
                    && !word.is_empty()
                    && word.chars().all(|d| d.is_ascii_digit())
                {
                    let n = word
                        .parse()
                        .map_err(|_| format!("bad file descriptor `{}`", word))?;
                    word.clear();
                    in_word = false;
                    Some(n)
                } else {
                    finish(&mut tokens, &mut word, &mut in_word, &mut quoted);
                    None
                };
                let op = match (c, chars.peek()) {
                    ('>', Some('>')) => {
                        chars.next();
                        RedirOp::Append
                    }
                    ('>', Some('&')) => {
                        chars.next();
                        RedirOp::DupOut
                    }
                    ('<', Some('&')) => {
                        chars.next();
                        RedirOp::DupIn
                    }
                    ('>', _) => RedirOp::Out,
                    _ => RedirOp::In,
                };
                tokens.push(Token::Redir { fd, op });
            }

            c => {
                in_word = true;
                word.push(c);
            }
        }
    }
    finish(&mut tokens, &mut word, &mut in_word, &mut quoted);
    Ok(tokens)
}

impl fmt::Display for RedirOp {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let s = match self {
            RedirOp::In => "<",
            RedirOp::Out => ">",
            RedirOp::Append => ">>",
            RedirOp::DupOut => ">&",
            RedirOp::DupIn => "<&",
            RedirOp::Both => "&>",
            RedirOp::BothAppend => "&>>",
        };
        f.write_str(s)
    }
}

// Display impls rebuild a readable command line, used by `jobs` and
// the "[1]+ Stopped ..." messages.

impl fmt::Display for Redirect {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let default_fd = if self.mode == RedirectMode::Read {
            0
        } else {
            1
        };
        if self.fd != default_fd {
            write!(f, "{}", self.fd)?;
        }
        let op = match self.mode {
            RedirectMode::Read => "<",
            RedirectMode::Write => ">",
            RedirectMode::Append => ">>",
        };
        match &self.target {
            RedirectTarget::File(path) => write!(f, "{}{}", op, path),
            RedirectTarget::Fd(n) => write!(f, "{}&{}", op, n),
        }
    }
}

impl fmt::Display for SimpleCommand {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let parts: Vec<String> = self
            .argv
            .iter()
            .cloned()
            .chain(self.redirects.iter().map(|r| r.to_string()))
            .collect();
        f.write_str(&parts.join(" "))
    }
}

impl fmt::Display for Pipeline {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        let parts: Vec<String> = self.commands.iter().map(|c| c.to_string()).collect();
        f.write_str(&parts.join(" | "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(p: &Pipeline, i: usize) -> Vec<&str> {
        p.commands[i].argv.iter().map(|s| s.as_str()).collect()
    }

    #[test]
    fn simple_command() {
        let p = parse("ls -la /tmp").unwrap();
        assert_eq!(p.len(), 1);
        assert_eq!(argv(&p[0], 0), ["ls", "-la", "/tmp"]);
        assert!(!p[0].background);
    }

    #[test]
    fn empty_and_comment_lines() {
        assert!(parse("").unwrap().is_empty());
        assert!(parse("   \n").unwrap().is_empty());
        assert!(parse("# just a comment").unwrap().is_empty());
        assert_eq!(argv(&parse("echo hi # bye").unwrap()[0], 0), ["echo", "hi"]);
    }

    #[test]
    fn quotes_and_escapes() {
        let p = parse(r#"echo 'a | b' "c \"d\"" e\ f """#).unwrap();
        assert_eq!(argv(&p[0], 0), ["echo", "a | b", "c \"d\"", "e f", ""]);
    }

    #[test]
    fn pipes() {
        let p = parse("cat file|grep x | wc -l").unwrap();
        assert_eq!(p[0].commands.len(), 3);
        assert_eq!(argv(&p[0], 1), ["grep", "x"]);
    }

    #[test]
    fn background_and_sequences() {
        let p = parse("sleep 5 & echo hi; ls &").unwrap();
        assert_eq!(p.len(), 3);
        assert!(p[0].background);
        assert!(!p[1].background);
        assert!(p[2].background);
    }

    #[test]
    fn redirections() {
        let p = parse("sort < in.txt > out.txt 2>> err.log").unwrap();
        let r = &p[0].commands[0].redirects;
        assert_eq!(argv(&p[0], 0), ["sort"]);
        assert_eq!(
            r[0],
            Redirect {
                fd: 0,
                mode: RedirectMode::Read,
                target: RedirectTarget::File("in.txt".into())
            }
        );
        assert_eq!(
            r[1],
            Redirect {
                fd: 1,
                mode: RedirectMode::Write,
                target: RedirectTarget::File("out.txt".into())
            }
        );
        assert_eq!(
            r[2],
            Redirect {
                fd: 2,
                mode: RedirectMode::Append,
                target: RedirectTarget::File("err.log".into())
            }
        );
    }

    #[test]
    fn redirection_without_spaces_and_dup() {
        let p = parse("make >build.log 2>&1").unwrap();
        let r = &p[0].commands[0].redirects;
        assert_eq!(r[0].target, RedirectTarget::File("build.log".into()));
        assert_eq!(
            r[1],
            Redirect {
                fd: 2,
                mode: RedirectMode::Write,
                target: RedirectTarget::Fd(1)
            }
        );
    }

    #[test]
    fn ampersand_redirect() {
        let p = parse("cmd &> all.log").unwrap();
        let r = &p[0].commands[0].redirects;
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].fd, 1);
        assert_eq!(r[1].target, RedirectTarget::Fd(1));
        assert!(!p[0].background);
    }

    #[test]
    fn quoted_digit_is_not_an_fd() {
        let p = parse("echo \"2\">out").unwrap();
        assert_eq!(argv(&p[0], 0), ["echo", "2"]);
        assert_eq!(p[0].commands[0].redirects[0].fd, 1);
    }

    #[test]
    fn syntax_errors() {
        assert!(parse("| ls").is_err());
        assert!(parse("ls |").is_err());
        assert!(parse("ls >").is_err());
        assert!(parse("& ls").is_err());
        assert!(parse("echo 'oops").is_err());
        assert!(parse("ls 2>&x").is_err());
    }

    #[test]
    fn display_round_trip() {
        let p = parse("cat <in | grep -v x 2>&1 >>out").unwrap();
        assert_eq!(p[0].to_string(), "cat <in | grep -v x 2>&1 >>out");
    }
}
