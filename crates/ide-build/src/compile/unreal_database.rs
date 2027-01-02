//! The compile database clangd reads for an Unreal Engine project, written by UnrealBuildTool.
//!
//! clangd gets a database of the project's own files, so it doesn't index the engine. The flags of
//! the engine's files are looked up one by one ([`super::UnrealFlags`]).

use super::unreal::{self as build, progress_of};
use ide_core::{CancellationToken, IdeError, IdeResult};
use ide_workspace::unreal::{self, engine};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

const DATABASE: &str = "compile_commands.json";
const STATE: &str = "state.json";
/// Folders of a project or plugin without source files.
const NO_SOURCES: [&str; 6] = ["Binaries", "Content", "DerivedDataCache", "Intermediate", "Saved", "node_modules"];

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Entry {
    pub file: String,
    pub command: String,
    pub directory: String,
}

impl Entry {
    /// The compiler, and the file with the rest of the command line.
    pub(super) fn parts(&self) -> Option<(&str, &str)> {
        let (compiler, rest) = self.command.split_once("@\"")?;
        Some((compiler.trim().trim_matches('"'), rest.split_once('"')?.0))
    }
}

/// What the database was made from; another one is needed once this changes.
#[derive(PartialEq, Eq, Serialize, Deserialize)]
struct State {
    inputs: String,
    /// The project's folders of generated headers, which a clean deletes.
    generated: Vec<PathBuf>,
}

fn base(cache: &Path) -> PathBuf {
    cache.join("unreal-clangd")
}

/// The folder whose `compile_commands.json` clangd reads; the file is there once it was generated.
pub fn unreal_database_dir(cache: &Path) -> PathBuf {
    base(cache).join("project")
}

/// Every file of the engine and the project that UnrealBuildTool compiles.
pub(super) fn all_entries(cache: &Path) -> Option<Vec<Entry>> {
    serde_json::from_slice(&std::fs::read(base(cache).join("all").join(DATABASE)).ok()?).ok()
}

pub(super) fn project_entries(cache: &Path) -> Option<Vec<Entry>> {
    serde_json::from_slice(&std::fs::read(unreal_database_dir(cache).join(DATABASE)).ok()?).ok()
}

/// The folder for files written for clangd.
pub(super) fn work_dir(cache: &Path) -> PathBuf {
    base(cache).join("flags")
}

/// Paths on Windows differ in case and separators only by accident.
pub(super) fn comparable(path: &str) -> String {
    path.replace('\\', "/").trim_end_matches('/').to_lowercase()
}

pub(super) fn slashed(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

/// Replaces `path` in one step, so clangd never reads half a file.
pub(super) fn write_if_changed(path: &Path, content: &[u8]) -> IdeResult<()> {
    if std::fs::read(path).is_ok_and(|old| old == content) {
        return Ok(());
    }
    let dir = path.parent().unwrap_or(path);
    std::fs::create_dir_all(dir)?;
    let mut file = tempfile::NamedTempFile::new_in(dir)?;
    std::io::Write::write_all(&mut file, content)?;
    file.persist(path).map_err(|e| IdeError::from(e.error))?;
    Ok(())
}

/// Whether adding, removing or renaming `path` changes the database.
fn is_source(path: &Path) -> bool {
    let extension = path.extension().map(|e| e.to_string_lossy().to_lowercase());
    extension.is_some_and(|e| matches!(e.as_str(), "c" | "cc" | "cpp" | "cxx" | "h" | "hpp" | "inl"))
}

/// Whether the text of `path` decides what is compiled, and with which flags.
fn is_rule(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().to_lowercase()).unwrap_or_default();
    [".build.cs", ".target.cs", ".uproject", ".uplugin"].iter().any(|end| name.ends_with(end))
}

/// Whether the project's database may need to be made again after these files were added or removed
/// (`listed`) or edited.
pub fn affects_unreal_database<'a>(
    root: &Path,
    mut listed: impl Iterator<Item = &'a PathBuf>,
    mut edited: impl Iterator<Item = &'a PathBuf>,
) -> bool {
    let inside = |path: &Path| {
        path.strip_prefix(root).is_ok_and(|rel| {
            !rel.components().any(|c| NO_SOURCES.iter().any(|d| c.as_os_str().eq_ignore_ascii_case(d)))
        })
    };
    // A folder that was moved or deleted comes without its files.
    listed.any(|p| inside(p) && (is_source(p) || is_rule(p) || p.extension().is_none()))
        || edited.any(|p| inside(p) && is_rule(p))
}

#[derive(Default)]
struct Inputs {
    sources: BTreeSet<PathBuf>,
    rules: BTreeSet<PathBuf>,
}

fn collect(dir: &Path, inputs: &mut Inputs) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let (path, name) = (entry.path(), entry.file_name());
        let Ok(kind) = entry.file_type() else { continue };
        if kind.is_dir() {
            let skipped =
                name.to_string_lossy().starts_with('.') || NO_SOURCES.iter().any(|d| name.eq_ignore_ascii_case(d));
            if !skipped {
                collect(&path, inputs);
            }
        } else if is_rule(&path) {
            inputs.rules.insert(path);
        } else if is_source(&path) {
            inputs.sources.insert(path);
        }
    }
}

impl Inputs {
    fn of(root: &Path) -> Self {
        let mut inputs = Inputs::default();
        inputs.rules.extend(unreal::project_file(root));
        for dir in ["Source", "Plugins"] {
            collect(&root.join(dir), &mut inputs);
        }
        inputs
    }

    fn hash(&self, engine: &Path) -> String {
        let mut hash = blake3::Hasher::new();
        let mut add = |bytes: &[u8]| {
            hash.update(&(bytes.len() as u64).to_le_bytes());
            hash.update(bytes);
        };
        add(engine.to_string_lossy().as_bytes());
        add(&std::fs::read(engine.join("Engine/Build/Build.version")).unwrap_or_default());
        for path in &self.sources {
            add(path.to_string_lossy().as_bytes());
        }
        for path in &self.rules {
            add(path.to_string_lossy().as_bytes());
            add(&std::fs::read(path).unwrap_or_default());
        }
        hash.finalize().to_hex().to_string()
    }

    /// The project's folder and those of its plugins: each has its own `Intermediate`.
    fn owners(&self, root: &Path) -> Vec<PathBuf> {
        let plugins = self.rules.iter().filter(|p| unreal::is_plugin_file(p)).filter_map(|p| p.parent());
        std::iter::once(root).chain(plugins).map(Path::to_path_buf).collect()
    }
}

/// The response files of the project's editor builds, with their times.
///
/// With an engine from Epic's launcher, UnrealBuildTool replaces them with Clang's while it makes the
/// database. It compares their times with the last build, so the next build would compile the whole
/// project again. Dropping this puts them back.
struct BuildFiles(Vec<(PathBuf, Vec<u8>, SystemTime)>);

impl BuildFiles {
    fn save(owners: &[PathBuf]) -> Self {
        let children = |dir: PathBuf| {
            let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
            entries.map(|e| e.path()).collect::<Vec<_>>()
        };
        let mut files = Vec::new();
        for owner in owners {
            let targets = children(owner.join("Intermediate/Build/Win64/x64"));
            for module in targets.into_iter().flat_map(|t| children(t.join("Development"))) {
                for path in children(module).into_iter().filter(|p| is_build_file(p)) {
                    let time = std::fs::metadata(&path).and_then(|m| m.modified());
                    if let (Ok(time), Ok(content)) = (time, std::fs::read(&path)) {
                        files.push((path, content, time));
                    }
                }
            }
        }
        BuildFiles(files)
    }
}

fn is_build_file(path: &Path) -> bool {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    name.ends_with(".rsp") || (name.starts_with("Definitions") && name.ends_with(".h"))
}

impl Drop for BuildFiles {
    fn drop(&mut self) {
        for (path, content, time) in &self.0 {
            if std::fs::metadata(path).and_then(|m| m.modified()).is_ok_and(|now| now == *time) {
                continue;
            }
            let restored = std::fs::write(path, content)
                .and_then(|()| std::fs::File::options().write(true).open(path)?.set_modified(*time));
            if let Err(e) = restored {
                tracing::warn!("putting back {}: {e}", path.display());
            }
        }
    }
}

/// Whether the project has a database that still fits its files. Always true for a project without
/// C++ code or an engine, which gets none.
pub fn unreal_database_is_current(root: &Path, cache: &Path) -> bool {
    let Some((engine, _)) = editor(root) else { return true };
    let state = std::fs::read(base(cache).join(STATE)).ok().and_then(|s| serde_json::from_slice::<State>(&s).ok());
    state.is_some_and(|state| {
        unreal_database_dir(cache).join(DATABASE).is_file()
            && state.generated.iter().all(|dir| dir.is_dir())
            && state.inputs == Inputs::of(root).hash(&engine)
    })
}

/// The project's engine and editor target, whose build includes the game's code.
fn editor(root: &Path) -> Option<(PathBuf, String)> {
    let target = unreal::editor_target(root)?;
    Some((PathBuf::from(unreal::detect(root)?.engine?.root), target))
}

/// Has UnrealBuildTool make the database of the project in `root`. It runs the project's C# files and
/// generates headers, but compiles no C++. An earlier database stays when it fails.
pub fn generate_unreal_database(
    root: &Path,
    cache: &Path,
    cancel: &CancellationToken,
    mut on_progress: impl FnMut(String, Option<f32>),
) -> IdeResult<()> {
    let (engine, target) =
        editor(root).ok_or_else(|| IdeError::unavailable("no Unreal Engine project with C++ code"))?;
    let project = unreal::project_file(root).ok_or_else(|| IdeError::not_found("no Unreal Engine project found"))?;
    let inputs = Inputs::of(root);
    let hash = inputs.hash(&engine);
    let all = base(cache).join("all");
    std::fs::create_dir_all(&all)?;
    let _build_files = engine::is_installed_build(&engine).then(|| BuildFiles::save(&inputs.owners(root)));

    let (project, output) = (format!("-Project={}", project.display()), format!("-OutputDir={}", all.display()));
    let fresh = format!("{DATABASE}.new");
    let name = format!("-OutputFilename={fresh}");
    let args = [&target, "Win64", "Development", "-Mode=GenerateClangDatabase", &project, &output, &name, "-WaitMutex"];
    let (success, text) = build::run_tool(root, &engine, &args, cancel, |line| {
        if let Some((message, fraction)) = progress_of(line) {
            on_progress(message, fraction);
        }
    })?;
    if !success {
        return Err(failure(&text));
    }
    let entries: Vec<Entry> = serde_json::from_slice(&std::fs::read(all.join(&fresh))?)
        .map_err(|e| IdeError::internal(format!("UnrealBuildTool wrote a broken compile database: {e}")))?;
    let (own, generated) = keep_flags(root, cache, &entries)?;
    if own.is_empty() {
        return Err(IdeError::internal("UnrealBuildTool listed no C++ files of the project"));
    }
    std::fs::rename(all.join(&fresh), all.join(DATABASE))?;
    write_if_changed(&unreal_database_dir(cache).join(DATABASE), &to_json(&own)?)?;
    write_if_changed(&base(cache).join(STATE), &to_json(&State { inputs: hash, generated })?)
}

fn to_json(value: &impl Serialize) -> IdeResult<Vec<u8>> {
    serde_json::to_vec_pretty(value).map_err(|e| IdeError::internal(e.to_string()))
}

fn failure(output: &str) -> IdeError {
    let lines = || output.lines().map(str::trim).filter(|l| !l.is_empty());
    if lines().any(|l| l.contains("must be installed in order to build this target") && l.contains("Clang")) {
        return IdeError::unavailable(
            "Clang is not installed. Add \"C++ Clang tools for Windows\" in the Visual Studio Installer, then run \
             Refresh Unreal Compile Database.",
        );
    }
    let errors: Vec<&str> = lines().filter(|l| l.to_lowercase().contains("error")).take(3).collect();
    let text = if errors.is_empty() {
        lines().next_back().unwrap_or("UnrealBuildTool failed").into()
    } else {
        errors.join("\n")
    };
    IdeError::internal(text)
}

/// Copies what the project's entries refer to, since builds and cleans replace or delete it. Returns
/// the entries for the copies, and the project's folders of generated headers.
fn keep_flags(root: &Path, cache: &Path, entries: &[Entry]) -> IdeResult<(Vec<Entry>, Vec<PathBuf>)> {
    let prefix = comparable(&slashed(root)) + "/";
    let mut own = Vec::new();
    let mut copied: BTreeSet<String> = BTreeSet::new();
    let mut generated = BTreeSet::new();
    for entry in entries.iter().filter(|e| comparable(&e.file).starts_with(&prefix)) {
        let mut entry = entry.clone();
        let response = entry.parts().and_then(|(_, r)| r.rsplit_once('/')).map(|(d, n)| (d.to_owned(), n.to_owned()));
        let Some((from, name)) = response else {
            own.push(entry);
            continue;
        };
        let module = from.rsplit('/').next().unwrap_or(&from);
        let target = work_dir(cache).join(module);
        let to = slashed(&target);
        let source = Path::new(&entry.directory).join(&from);
        let copy = |name: &str| -> IdeResult<String> {
            let text = std::fs::read_to_string(source.join(name))?;
            let text = text
                .replace(&format!("@\"{from}/"), &format!("@\"{to}/"))
                .replace(&format!("/FI\"{from}/"), &format!("/FI\"{to}/"));
            write_if_changed(&target.join(name), text.as_bytes())?;
            Ok(text)
        };
        if copied.insert(from.clone()) {
            for file in std::fs::read_dir(&source)?.flatten() {
                let name = file.file_name().to_string_lossy().into_owned();
                if name.ends_with(".Shared.rsp") || (name.starts_with("Definitions") && name.ends_with(".h")) {
                    let text = copy(&name)?;
                    let folders = text.lines().filter_map(|l| l.strip_prefix("/I \"")?.strip_suffix('"'));
                    generated.extend(
                        folders
                            .filter(|f| comparable(f).starts_with(&prefix) && f.ends_with("/UHT"))
                            .map(PathBuf::from)
                            .filter(|f| f.is_dir()),
                    );
                }
            }
        }
        copy(&name)?;
        entry.command = entry.command.replace(&format!("@\"{from}/"), &format!("@\"{to}/"));
        own.push(entry);
    }
    Ok((own, generated.into_iter().collect()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn write(path: &Path, text: &str) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    /// A project inside a prebuilt engine whose `Build.bat` does what `script` says.
    fn project(temp: &Path, script: &str) -> PathBuf {
        let engine = temp.join("UE");
        std::fs::create_dir_all(engine.join("Engine/Binaries")).unwrap();
        write(&engine.join("Engine/Build/Build.version"), r#"{"MajorVersion":5,"MinorVersion":9}"#);
        write(&engine.join("Engine/Build/InstalledBuild.txt"), "");
        write(&engine.join("Engine/Build/BatchFiles/Build.bat"), &script.replace('\n', "\r\n"));
        let root = engine.join("Probe");
        write(&root.join("Probe.uproject"), "{}");
        write(&root.join("Source/ProbeEditor.Target.cs"), "Type = TargetType.Editor;");
        write(&root.join("Source/Probe/Probe.Build.cs"), "");
        write(&root.join("Source/Probe/Probe.cpp"), "");
        root
    }

    fn module(root: &Path) -> PathBuf {
        root.join("Intermediate/Build/Win64/x64/UnrealEditor/Development/Probe")
    }

    /// What UnrealBuildTool leaves: one file of the engine and one of the project.
    fn written(temp: &Path, root: &Path) -> Vec<Entry> {
        let flags = slashed(&module(root));
        let headers = root.join("Intermediate/Build/Win64/UnrealEditor/Inc/Probe/UHT");
        std::fs::create_dir_all(&headers).unwrap();
        write(&module(root).join("Probe.Shared.rsp"), &format!("/X\n/I \"{}\"", slashed(&headers)));
        write(&module(root).join("Definitions.h"), "#define PROBE_API");
        let response = format!("\"Probe.cpp\"\n@\"{flags}/Probe.Shared.rsp\"\n/FI\"{flags}/Definitions.h\"");
        write(&module(root).join("Probe.cpp.obj.rsp"), &response);
        let entry = |file: String, response: String| Entry {
            file,
            command: format!("\"C:/LLVM/clang-cl.exe\" @\"{response}\" "),
            directory: slashed(&temp.join("UE/Engine/Source")),
        };
        vec![
            entry(slashed(&temp.join("UE/Engine/Source/A.cpp")), "../Intermediate/A.cpp.obj.rsp".into()),
            entry(slashed(&root.join("Source/Probe/Probe.cpp")), format!("{flags}/Probe.cpp.obj.rsp")),
        ]
    }

    #[test]
    fn clangd_gets_the_projects_files_with_flags_of_its_own() {
        let temp = tempfile::tempdir().unwrap();
        let (root, cache) = (project(temp.path(), ""), temp.path().join("cache"));
        let (own, generated) = keep_flags(&root, &cache, &written(temp.path(), &root)).unwrap();
        assert_eq!(own.len(), 1);
        assert_eq!(generated.len(), 1);
        // A build or a clean no longer matters.
        std::fs::remove_dir_all(root.join("Intermediate")).unwrap();
        let (compiler, response) = own[0].parts().unwrap();
        assert_eq!(compiler, "C:/LLVM/clang-cl.exe");
        let text = std::fs::read_to_string(response).unwrap();
        let named = text.split('"').filter(|part| part.contains("/flags/"));
        assert_eq!(named.filter(|path| Path::new(path).is_file()).count(), 2, "{text}");
    }

    #[test]
    fn response_files_of_builds_are_put_back_with_their_times() {
        let temp = tempfile::tempdir().unwrap();
        let root = project(temp.path(), "");
        let (changed, same) = (module(&root).join("Probe.Shared.rsp"), module(&root).join("Definitions.h"));
        write(&changed, "msvc");
        write(&same, "same");
        let old = SystemTime::now() - Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&changed).unwrap().set_modified(old).unwrap();
        let time = |path: &Path| std::fs::metadata(path).unwrap().modified().unwrap();
        let (before, untouched) = (time(&changed), time(&same));
        let saved = BuildFiles::save(&Inputs::of(&root).owners(&root));
        write(&changed, "clang");
        drop(saved);
        assert_eq!((std::fs::read_to_string(&changed).unwrap().as_str(), time(&changed)), ("msvc", before));
        assert_eq!(time(&same), untouched);
    }

    #[test]
    fn what_changes_the_database() {
        let root = Path::new("/p");
        let affects = |listed: &[&str], edited: &[&str]| {
            let paths = |names: &[&str]| names.iter().map(|n| root.join(n)).collect::<Vec<_>>();
            let (listed, edited) = (paths(listed), paths(edited));
            affects_unreal_database(root, listed.iter(), edited.iter())
        };
        assert!(affects(&["Source/Probe/New.cpp"], &[]));
        assert!(affects(&["Plugins/P/Source"], &[]));
        assert!(affects(&[], &["Source/Probe/Probe.Build.cs"]));
        assert!(affects(&[], &["Probe.uproject"]));
        assert!(!affects(&[], &["Source/Probe/Probe.cpp"]));
        assert!(!affects(&["Intermediate/Build/X.gen.cpp", "Content/Map.umap"], &[]));
    }

    #[test]
    fn a_missing_clang_says_how_to_add_it() {
        let missing = "Clang x64 must be installed in order to build this target.\nResult: Failed";
        assert!(failure(missing).message.contains("Visual Studio Installer"));
        let broken = "Creating makefile\nProbe.Build.cs(3,1): error CS1002: ; expected\nResult: Failed\n";
        assert_eq!(failure(broken).message, "Probe.Build.cs(3,1): error CS1002: ; expected");
        assert_eq!(failure("something\nlast\n\n").message, "last");
    }

    #[cfg(windows)]
    #[test]
    fn a_database_is_current_until_its_inputs_change_and_survives_a_failure() {
        let temp = tempfile::tempdir().unwrap();
        let root = project(temp.path(), "");
        let cache = temp.path().join("cache");
        let out = base(&cache).join("all").join(format!("{DATABASE}.new"));
        let scripts = temp.path().join("UE/Engine/Build/BatchFiles");
        let script = format!("@copy /y \"%~dp0db.json\" \"{}\" >nul\r\n@exit /b 0\r\n", out.display());
        write(&scripts.join("Build.bat"), &script);
        write(&scripts.join("db.json"), &String::from_utf8(to_json(&written(temp.path(), &root)).unwrap()).unwrap());
        let generate = || generate_unreal_database(&root, &cache, &CancellationToken::new(), |_, _| {});

        assert!(!unreal_database_is_current(&root, &cache));
        generate().unwrap();
        assert!(unreal_database_is_current(&root, &cache));
        assert_eq!((all_entries(&cache).unwrap().len(), project_entries(&cache).unwrap().len()), (2, 1));

        write(&root.join("Source/Probe/New.cpp"), "");
        assert!(!unreal_database_is_current(&root, &cache));
        write(&scripts.join("Build.bat"), "@echo error: broken\r\n@exit /b 6\r\n");
        assert_eq!(generate().unwrap_err().message, "error: broken");
        assert_eq!(project_entries(&cache).unwrap().len(), 1);

        write(&scripts.join("Build.bat"), &script);
        generate().unwrap();
        assert!(unreal_database_is_current(&root, &cache));
        std::fs::remove_dir_all(root.join("Intermediate")).unwrap();
        assert!(!unreal_database_is_current(&root, &cache));
    }
}
