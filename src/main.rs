use std::env;
use std::process;

mod exec;
mod jobs;
mod parser;
mod shell;
mod signals;

fn main() {
    // startup directory arg
    let args: Vec<String> = env::args().collect();
    match args.as_slice() {
        [_] => {} // nothing needed
        [_, dir] => {
            if let Err(e) = env::set_current_dir(dir) {
                eprintln!("simple-shell: {}: {}", dir, e);
                process::exit(1);
            }
        }
        _ => {
            eprintln!("Intended usage: ./simple-shell [start_dir]");
            process::exit(2);
        }
    }

    // main loop for shell
    shell::Shell::new().run();
}
