 # simple-shell
A proof-of-concept minimal functional shell written in rust
Written while learning rust, and my first rust program! Hello, world!

# Implemented Features:
- Optional path argument to set current working directory
- Built-in commands: `exit`, `cd`, `jobs`, `fg`, `bg`, `kill %job`
- Command piping (`a | b | c`) and sequences (`a; b`)
- Quoting with `'single'` and `"double"` quotes, backslash escapes, `# comments`
- Redirections: `<`, `>`, `>>`, `2>`, `2>>`, `2>&1`, `&>`, `&>>` (any fd number works, e.g. `3>file`)
- Background jobs with `&`, with "Done" notices at the next prompt
- Job control: Ctrl-Z stops the foreground job, `fg`/`bg` resume it, every
  pipeline runs in its own process group, and the terminal is handed back and forth
- Signal handling: Ctrl-C cancels the current line at the prompt, and the shell
  itself ignores Ctrl-Z / Ctrl-\ so only the running job is affected
- Text coloring (for error output and user prompt) via crate owo-colors

The original version written for CS377 is preserved on the
[`legacy`](https://github.com/pkustura/simple-shell/tree/legacy) branch.

## How it's organized
- `src/parser.rs`: turns a line into pipelines of commands with redirections
- `src/exec.rs`: starts the processes of a pipeline (pipes, process groups, `dup2`)
- `src/jobs.rs`: the job table and process states
- `src/signals.rs`: which signals the shell ignores, and resetting them in children
- `src/shell.rs`: the main loop, builtins, and moving jobs between foreground and background

# Features to-do:
- Variables and `$VAR` expansion, `~` expansion, globbing (`*.txt`)
- `&&` / `||`
- Builtins inside pipelines and with redirections
- configuration file (for colors, aliases, etc)

# Using simple-shell
Clone this repo. To build the binary:
```
cargo build
```
And to run (dev):
```
cargo run
```
Run the tests with:
```
cargo test
```

# For CS377:

My video presentation is located here: https://drive.google.com/file/d/1ZZmIbefCgjPwfUYxlCmPQjpjwOT5_7ay/view

