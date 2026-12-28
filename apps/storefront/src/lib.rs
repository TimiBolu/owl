//! The storefront's dataset and its two engine wrappers, shared with the
//! other comparison suites in `apps/`.

pub mod data;
pub mod engines;
pub mod load;
pub mod mongo;
pub mod wire;

/// An empty directory for a benchmark's databases, on the disk the project
/// is on. The system's temporary directory is often held in memory, where a
/// sync costs nothing and a load is not timed honestly. `OWL_BENCH_DIR` names
/// another place.
pub fn scratch() -> std::io::Result<tempfile::TempDir> {
    let root = std::env::var_os("OWL_BENCH_DIR").map_or_else(
        || std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/bench"),
        std::path::PathBuf::from,
    );
    std::fs::create_dir_all(&root)?;
    tempfile::TempDir::new_in(root)
}
