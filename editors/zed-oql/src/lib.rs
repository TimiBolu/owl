//! Starts `oql-lsp` for OQL files. The server itself is a program of this
//! repository (`cargo install --path apps/oql-lsp`); the extension only
//! finds it on the path.

use zed_extension_api::{self as zed, LanguageServerId, Result};

struct OqlExtension;

impl zed::Extension for OqlExtension {
    fn new() -> Self {
        OqlExtension
    }

    fn language_server_command(
        &mut self,
        _language_server_id: &LanguageServerId,
        worktree: &zed::Worktree,
    ) -> Result<zed::Command> {
        let path = worktree.which("oql-lsp").ok_or_else(|| {
            "oql-lsp is not on the path. Install it with `cargo install --path apps/oql-lsp` from the Owl repository."
                .to_string()
        })?;
        Ok(zed::Command { command: path, args: Vec::new(), env: worktree.shell_env() })
    }
}

zed::register_extension!(OqlExtension);
