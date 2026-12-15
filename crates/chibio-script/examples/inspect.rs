//! Prints the declarations of the scripts of a library: a minimal binary
//! linking `chibio-script`, to measure what the engine adds to a binary
//! (`cargo build --release -p chibio-script --example inspect`).
//!
//! Usage: `inspect <library-dir>`

fn main() {
    let Some(root) = std::env::args().nth(1) else {
        eprintln!("usage: inspect <library-dir>");
        std::process::exit(2);
    };
    let lib = chibio_script::library::ScriptLibrary::new(root);
    for e in lib.list() {
        match lib.info(&e.path) {
            Ok(i) => match i.error {
                None => println!("{}: {} (needs {:?}, owns {:?})", e.path, i.title, i.needs, i.owns),
                Some(err) => println!("{}: error: {err}", e.path),
            },
            Err(err) => println!("{}: {err}", e.path),
        }
    }
}
