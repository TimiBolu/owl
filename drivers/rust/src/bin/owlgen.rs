//! Owlgen writes a Rust function for every named query in a queries file.
//! See [`owl_client::owlgen`] for what it does and how it is run.

use owl_client::owlgen::{run, Settings, USAGE};

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    if arguments.iter().any(|argument| argument == "--help" || argument == "-h") {
        println!("{USAGE}");
        return;
    }
    let env = |name: &str| std::env::var(name).unwrap_or_default();
    let done = Settings::from_args(&arguments, env("OWL_URL"), env("OWL_TOKEN")).and_then(|settings| {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build()?;
        runtime.block_on(run(&settings))
    });
    if let Err(error) = done {
        eprintln!("owlgen: {error}");
        std::process::exit(1);
    }
}
