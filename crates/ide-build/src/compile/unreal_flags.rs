//! The compile flags of single files of an Unreal Engine project and its engine.
//!
//! clangd's own database only has the project's files. For a file of the engine the flags come from
//! UnrealBuildTool's full database or, with an engine from Epic's launcher, which that database leaves
//! out, from the files the engine ships.

use super::unreal_database::{Entry, all_entries, comparable, project_entries, slashed, work_dir, write_if_changed};
use ide_workspace::unreal;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

const INTERMEDIATE: &str = "Intermediate/Build/Win64";
const MODULE_OUTPUT: &str = "Intermediate/Build/Win64/x64/UnrealEditor/Development";

/// How a file is compiled: the command, and the folder its relative paths start from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompileFlags {
    pub directory: String,
    pub command: Vec<String>,
}

pub struct UnrealFlags {
    root: PathBuf,
    /// The engine's `Engine` folder.
    engine: PathBuf,
    /// Where the files made for clangd go.
    work: PathBuf,
    compiler: String,
    directory: String,
    /// The response file of each compiled file, by its [`comparable`] path.
    files: HashMap<String, String>,
    /// One compiled C++ file of each module, for those that aren't compiled themselves.
    modules: HashMap<String, String>,
    shipped: Shipped,
}

/// The modules of the engine, by name in capitals: `ENGINE_API` names `Engine`.
#[derive(Default)]
struct Shipped(HashMap<String, Module>);

struct Module {
    name: String,
    /// Its folder, relative to the engine's.
    dir: String,
}

impl Shipped {
    /// Reads the engine's lists of `.Build.cs` files. Their paths are those of the computer it was
    /// built on.
    fn load(engine: &Path) -> Self {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Manifest {
            source_files: Vec<String>,
        }
        let mut modules = HashMap::new();
        for file in std::fs::read_dir(engine.join("Intermediate/Build/BuildRules")).into_iter().flatten().flatten() {
            if !file.file_name().to_string_lossy().ends_with("RulesManifest.json") {
                continue;
            }
            let manifest = std::fs::read(file.path()).ok().and_then(|t| serde_json::from_slice::<Manifest>(&t).ok());
            for path in manifest.into_iter().flat_map(|m| m.source_files) {
                let path = path.replace('\\', "/");
                let Some((dir, rules)) = path.split_once("/Engine/").and_then(|(_, rel)| rel.rsplit_once('/')) else {
                    continue;
                };
                if let Some(name) = module_name(rules) {
                    modules.insert(name.to_uppercase(), Module { name: name.to_owned(), dir: dir.to_owned() });
                }
            }
        }
        Shipped(modules)
    }
}

fn module_name(rules: &str) -> Option<&str> {
    let end = rules.len().checked_sub(".Build.cs".len())?;
    rules.get(end..)?.eq_ignore_ascii_case(".Build.cs").then(|| &rules[..end])
}

/// The module a file belongs to: the nearest folder above it with a `.Build.cs`.
fn module_of(path: &Path, within: &Path) -> Option<String> {
    path.ancestors().skip(1).take_while(|dir| dir.starts_with(within)).find_map(|dir| {
        std::fs::read_dir(dir).ok()?.flatten().find_map(|f| module_name(f.file_name().to_str()?).map(str::to_owned))
    })
}

impl UnrealFlags {
    /// Reads the database of the project in `root`; `None` until there is one.
    pub fn load(root: &Path, cache: &Path) -> Option<Self> {
        let engine = PathBuf::from(unreal::detect(root)?.engine?.root).join("Engine");
        Self::new(root, engine, work_dir(cache), all_entries(cache)?, project_entries(cache)?)
    }

    fn new(root: &Path, engine: PathBuf, work: PathBuf, all: Vec<Entry>, own: Vec<Entry>) -> Option<Self> {
        let first = own.first()?;
        let (compiler, directory) = (first.parts()?.0.to_owned(), first.directory.clone());
        let (mut files, mut modules) = (HashMap::new(), HashMap::new());
        // The project's own entries last: they name the copies of the response files.
        for entry in all.into_iter().chain(own) {
            let Some((_, response)) = entry.parts() else { continue };
            let module = response.rsplit('/').nth(1).filter(|_| entry.file.ends_with(".cpp"));
            if let Some(module) = module {
                modules.insert(module.to_lowercase(), response.to_owned());
            }
            files.insert(comparable(&entry.file), response.to_owned());
        }
        let shipped = Shipped::load(&engine);
        Some(UnrealFlags { root: root.to_path_buf(), engine, work, compiler, directory, files, modules, shipped })
    }

    /// The flags of `path`; `None` when it belongs to neither the project nor its engine, or nothing
    /// tells them.
    pub fn of(&self, path: &Path) -> Option<CompileFlags> {
        if let Some(response) = self.files.get(&comparable(&slashed(path))) {
            return Some(self.command([format!("@{response}")]));
        }
        let within = [&self.root, &self.engine].into_iter().find(|dir| path.starts_with(dir))?;
        let module = module_of(path, within)?;
        let (response, stubs) = match self.modules.get(&module.to_lowercase()) {
            Some(response) => (self.without_source(&module, response)?, None),
            None => (self.derive(&module)?, self.stubs(path)),
        };
        let stubs = stubs.map(|dir| format!("/I{}", slashed(&dir)));
        let source = ["/TP".to_owned(), slashed(path)];
        Some(self.command(std::iter::once(format!("@{response}")).chain(stubs).chain(source)))
    }

    fn command(&self, args: impl IntoIterator<Item = String>) -> CompileFlags {
        let command = std::iter::once(self.compiler.clone()).chain(args).collect();
        CompileFlags { directory: self.directory.clone(), command }
    }

    /// The flags every file of `module` shares: `response` without its first line, the file it is for,
    /// and without `/TP`, which clangd reports when it is given twice.
    fn without_source(&self, module: &str, response: &str) -> Option<String> {
        let text = std::fs::read_to_string(Path::new(&self.directory).join(response)).ok()?;
        let shared: Vec<&str> = text.lines().skip(1).filter(|line| line.trim() != "/TP").collect();
        self.keep(module, &shared.join("\n"))
    }

    fn keep(&self, module: &str, text: &str) -> Option<String> {
        let path = self.work.join("modules").join(format!("{module}.rsp"));
        write_if_changed(&path, text.as_bytes()).ok()?;
        Some(slashed(&path))
    }

    /// The flags of a prebuilt module: those the project's files share, with the module's own
    /// definitions and the include folders of every module these name.
    fn derive(&self, module: &str) -> Option<String> {
        let this = self.shipped.0.get(&module.to_uppercase())?;
        let output = self.owner(this).join(MODULE_OUTPUT).join(module);
        let definitions = ["Definitions.h".to_owned(), format!("Definitions.{module}.h")];
        let definitions = definitions.iter().map(|name| output.join(name)).find(|path| path.is_file())?;
        let mut text = std::fs::read_to_string(&definitions).ok()?;
        let mut folders = self.include_folders(this);
        folders.extend([self.engine.join(&this.dir).join("Private"), self.engine.join(&this.dir)]);
        // `#include "SharedDefinitions.UnrealEd.Cpp20.h"`, in the output of the module it names.
        let included: Vec<String> = text
            .lines()
            .filter_map(|l| l.trim().strip_prefix("#include \"SharedDefinitions.")?.strip_suffix('"'))
            .map(str::to_owned)
            .collect();
        for rest in included {
            let dir = self.engine.join(MODULE_OUTPUT).join(rest.split('.').next().unwrap_or_default());
            let shared = std::fs::read_to_string(dir.join(format!("SharedDefinitions.{rest}"))).ok()?;
            text.push('\n');
            text.push_str(&shared);
            folders.push(dir);
        }
        for line in text.lines() {
            let name = line.strip_prefix("#define ").and_then(|l| l.split(' ').next()?.strip_suffix("_API"));
            if let Some(other) = name.and_then(|name| self.shipped.0.get(name)) {
                folders.extend(self.include_folders(other));
            }
        }
        let mut seen = std::collections::HashSet::new();
        folders.retain(|dir| seen.insert(dir.clone()) && dir.is_dir());

        let (shared, project) = (self.project_flags()?, comparable(&slashed(&self.root)) + "/");
        let includes = folders.iter().map(|dir| format!("/I \"{}\"", slashed(dir)));
        let shared = shared.lines().filter(|l| !comparable(l).contains(&project)).map(str::to_owned);
        let own = [format!("/FI\"{}\"", slashed(&definitions)), "/GR-".into(), "/std:c++20".into()];
        self.keep(module, &includes.chain(shared).chain(own).collect::<Vec<_>>().join("\n"))
    }

    /// The flags that the files of one of the project's modules share.
    fn project_flags(&self) -> Option<String> {
        let response = self.modules.values().find(|r| comparable(r).starts_with(&comparable(&slashed(&self.work))))?;
        let text = std::fs::read_to_string(response).ok()?;
        let shared = text.lines().find_map(|l| l.strip_prefix("@\"")?.strip_suffix('"'))?;
        std::fs::read_to_string(shared).ok()
    }

    /// The folder whose `Intermediate` has the module's output: its plugin's, or the engine's.
    fn owner(&self, module: &Module) -> PathBuf {
        match module.dir.split_once("/Source/") {
            Some((plugin, _)) if plugin.starts_with("Plugins/") => self.engine.join(plugin),
            _ => self.engine.clone(),
        }
    }

    /// What other modules see of a module.
    fn include_folders(&self, module: &Module) -> Vec<PathBuf> {
        let generated = self.owner(module).join(INTERMEDIATE).join("UnrealEditor/Inc").join(&module.name);
        let dir = self.engine.join(&module.dir);
        let own = ["Classes", "Public", "Internal"].map(|name| dir.join(name));
        [generated.join("UHT"), generated.join("VerseVMBytecode")].into_iter().chain(own).collect()
    }

    /// A folder with an empty file for each generated `.cpp` that `path` includes: a prebuilt engine
    /// comes without them.
    fn stubs(&self, path: &Path) -> Option<PathBuf> {
        let text = String::from_utf8_lossy(&std::fs::read(path).ok()?).into_owned();
        let dir = self.work.join("generated");
        let mut names = text.split("UE_INLINE_GENERATED_CPP_BY_NAME(").skip(1).filter_map(|rest| {
            let name = rest.split(')').next()?.trim();
            name.chars().all(|c| c.is_alphanumeric() || c == '_').then(|| dir.join(format!("{name}.gen.cpp")))
        });
        let first = names.next()?;
        for stub in std::iter::once(first).chain(names) {
            write_if_changed(&stub, b"").ok()?;
        }
        Some(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(path: &Path, text: &str) -> String {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
        slashed(path)
    }

    struct Setup {
        _temp: tempfile::TempDir,
        root: PathBuf,
        engine: PathBuf,
        flags: UnrealFlags,
    }

    /// A project with one module, and an engine with the modules `Engine` and `UMG`. The full
    /// database has `UMG` only when `built` from source.
    fn setup(built: bool) -> Setup {
        let temp = tempfile::tempdir().unwrap();
        let (root, engine, work) =
            (temp.path().join("Probe"), temp.path().join("UE/Engine"), temp.path().join("cache/flags"));
        write(&root.join("Source/Probe/Probe.Build.cs"), "");
        for module in ["Engine", "UMG"] {
            write(&engine.join(format!("Source/Runtime/{module}/{module}.Build.cs")), "");
            write(&engine.join(format!("Source/Runtime/{module}/Public/{module}.h")), "");
        }
        let output = engine.join(MODULE_OUTPUT);
        write(
            &output.join("UMG/Definitions.UMG.h"),
            "#include \"SharedDefinitions.Engine.Cpp20.h\"\n#define UMG_API X",
        );
        write(&output.join("Engine/SharedDefinitions.Engine.Cpp20.h"), "#define ENGINE_API DLLIMPORT \n");
        let list =
            |module: &str| format!("D:\\\\build\\\\Engine\\\\Source\\\\Runtime\\\\{module}\\\\{module}.Build.cs");
        let manifest = format!("{{\"SourceFiles\":[\"{}\",\"{}\"]}}", list("Engine"), list("UMG"));
        write(&engine.join("Intermediate/Build/BuildRules/UE5RulesManifest.json"), &manifest);

        let project = slashed(&root);
        let shared = write(&work.join("Probe/Probe.Shared.rsp"), &format!("/X\n/I \"{project}/Source\"\n/W4"));
        let response = write(&work.join("Probe/Probe.cpp.obj.rsp"), &format!("\"Probe.cpp\"\n@\"{shared}\"\n/TP"));
        let directory = slashed(&engine.join("Source"));
        let entry = |file: String, response: &str| Entry {
            file,
            command: format!("\"C:/LLVM/clang-cl.exe\" @\"{response}\" "),
            directory: directory.clone(),
        };
        let own = entry(format!("{project}/Source/Probe/Probe.cpp"), &response);
        let mut all = vec![entry(own.file.clone(), "original.rsp")];
        if built {
            write(&engine.join("Intermediate/UMG/UMG.cpp.obj.rsp"), "\"UMG.cpp\"\n/DFROM_BUILD");
            all.push(entry(format!("{directory}/Runtime/UMG/Private/UMG.cpp"), "../Intermediate/UMG/UMG.cpp.obj.rsp"));
        }
        let flags = UnrealFlags::new(&root, engine.clone(), work, all, vec![own]).unwrap();
        Setup { _temp: temp, root, engine, flags }
    }

    fn response(flags: &CompileFlags) -> String {
        std::fs::read_to_string(Path::new(&flags.directory).join(flags.command[1].trim_start_matches('@'))).unwrap()
    }

    #[test]
    fn a_compiled_file_has_the_flags_of_the_database() {
        let s = setup(true);
        let own = s.flags.of(&s.root.join("Source/Probe/Probe.cpp")).unwrap();
        assert_eq!(own.command[0], "C:/LLVM/clang-cl.exe");
        assert!(own.command[1].ends_with("flags/Probe/Probe.cpp.obj.rsp"), "{own:?}");
        let engine = s.flags.of(&s.engine.join("Source/Runtime/UMG/Private/UMG.cpp")).unwrap();
        assert_eq!(engine.command[1], "@../Intermediate/UMG/UMG.cpp.obj.rsp");
        assert_eq!(engine.directory, slashed(&s.engine.join("Source")));
    }

    #[test]
    fn a_header_and_a_new_file_have_the_flags_of_their_module() {
        let s = setup(true);
        let header = s.engine.join("Source/Runtime/UMG/Public/UMG.h");
        let flags = s.flags.of(&header).unwrap();
        assert_eq!(response(&flags), "/DFROM_BUILD");
        assert_eq!(flags.command[2..], ["/TP".to_owned(), slashed(&header)]);
        let new = s.flags.of(&s.root.join("Source/Probe/New.cpp")).unwrap();
        assert!(response(&new).contains("Probe.Shared.rsp"));
        assert!(!response(&new).contains("Probe.cpp"));
        assert!(!response(&new).contains("/TP"), "it is given with the file");
        assert_eq!(s.flags.of(Path::new("/elsewhere/a.cpp")), None);
    }

    #[test]
    fn flags_of_a_prebuilt_module_come_from_what_the_engine_ships() {
        let s = setup(false);
        let file = s.engine.join("Source/Runtime/UMG/Private/UserWidget.cpp");
        write(&file, "#include UE_INLINE_GENERATED_CPP_BY_NAME(UserWidget)\n");
        let flags = s.flags.of(&file).unwrap();
        let text = response(&flags);
        for wanted in [
            "/X",
            "/W4",
            "UMG/Public\"",
            "UMG/Private\"",
            "Engine/Public\"",
            "Development/Engine\"",
            "Definitions.UMG.h\"",
        ] {
            assert!(text.contains(wanted), "{wanted} in {text}");
        }
        assert!(!text.contains("/Probe/Source"), "{text}");
        let stubs = flags.command[2].strip_prefix("/I").unwrap();
        assert!(Path::new(stubs).join("UserWidget.gen.cpp").is_file());
        // A module the engine ships nothing of.
        assert_eq!(s.flags.of(&s.engine.join("Source/Runtime/Engine/Private/A.cpp")), None);
    }
}
