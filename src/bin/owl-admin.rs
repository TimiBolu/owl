use owl_db::admin::AdminCli;

#[cfg(feature = "mimalloc")]
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

fn main() {
    if let Err(e) = AdminCli::run() {
        eprintln!("Error: {}", e);
        std::process::exit(1);
    }
}
