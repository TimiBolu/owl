use std::path::PathBuf;

/// What the backend is told through its environment.
#[derive(Clone, Debug)]
pub struct Config {
    /// `PORT`: where to listen, on 127.0.0.1.
    pub port: u16,
    /// `OWL_URL`: the Owl server.
    pub owl_url: String,
    /// `OWL_TOKEN`: its bearer token. The default is a made-up value for a
    /// server on your own machine.
    pub owl_token: String,
    /// `NOTES_APP`: the `apps/notes` folder, which holds `queries.oql`,
    /// `seed.json` and the built page. By default it is found from where
    /// this crate was built.
    pub app_dir: PathBuf,
}

impl Config {
    pub fn from_env() -> Self {
        Config {
            port: variable("PORT").and_then(|port| port.parse().ok()).unwrap_or(8714),
            owl_url: variable("OWL_URL").unwrap_or_else(|| "http://127.0.0.1:7979".to_string()),
            owl_token: variable("OWL_TOKEN").unwrap_or_else(|| "notes-dev-token".to_string()),
            app_dir: variable("NOTES_APP")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(concat!(env!("CARGO_MANIFEST_DIR"), "/../.."))),
        }
    }

    pub fn queries_file(&self) -> PathBuf {
        self.app_dir.join("queries.oql")
    }

    pub fn seed_file(&self) -> PathBuf {
        self.app_dir.join("seed.json")
    }

    /// The built page. It may not be there: the page is built separately.
    pub fn page_dir(&self) -> PathBuf {
        self.app_dir.join("web").join("dist")
    }
}

/// An environment variable, where it is set to something.
fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}
