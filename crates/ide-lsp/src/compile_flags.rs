//! Compile flags that clangd can't find in a database: sent for each file before it is opened.

use super::*;

const SERVER: &str = "clangd";

/// How a file is compiled: the command, and the folder its relative paths start from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileFlags {
    pub directory: String,
    pub command: Vec<String>,
}

pub type CompileFlagsFn = dyn Fn(&Path) -> Option<CompileFlags> + Send + Sync;

impl LspManager {
    /// Asked for the flags of each file clangd opens. Runs while documents are locked, so it must
    /// answer from what it has loaded.
    pub fn set_compile_flags_hook(&self, hook: Box<CompileFlagsFn>) {
        *self.compile_flags_hook.write() = Some(Arc::from(hook));
    }

    /// Sends the flags of `path` to clangd. They replace those of its database.
    pub(crate) fn send_compile_flags(&self, server: &Server, run: &Running, path: &Path) {
        if server.name != SERVER {
            return;
        }
        let Some(hook) = self.compile_flags_hook.read().clone() else { return };
        let Some(flags) = hook(path) else { return };
        // With the separators of the system: clangd updates an open file only under the path it uses itself.
        let path = path.components().collect::<PathBuf>().to_string_lossy().into_owned();
        let entry = json!({ "workingDirectory": flags.directory, "compilationCommand": flags.command });
        let settings = json!({ "settings": { "compilationDatabaseChanges": { path: entry } } });
        if let Err(e) = run.peer.notify("workspace/didChangeConfiguration", settings) {
            tracing::debug!("{}: didChangeConfiguration: {e}", server.name);
        }
    }

    /// Sends the flags of the files open in clangd again, which updates their diagnostics: clangd
    /// reads a changed database only when a file is edited.
    pub fn refresh_compile_flags(&self) {
        let docs = self.docs.lock();
        for doc in docs.values().filter(|d| d.notebook.is_none()) {
            for attached in doc.servers.iter().filter(|a| a.server.name == SERVER) {
                if let Some(run) = attached.server.running().filter(|run| attached.opened_gen == Some(run.generation)) {
                    self.send_compile_flags(&attached.server, &run, &doc.path);
                }
            }
        }
    }
}
