//! Keeps clangd's compile database of an Unreal Engine project up to date, in the background.
//!
//! It starts with clangd: a project whose C++ files are never opened runs nothing.

use ide_build::compile;
use ide_core::event::NotifyLevel;
use ide_core::{CancellationToken, IdeError, IdeEvent, IdeResult, SharedSink, TaskId};
use ide_lsp::{CompileFlags, LspManager};
use parking_lot::{Mutex, RwLock};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use std::time::Duration;

const TITLE: &str = "Updating the Unreal compile database";
const FAILED: &str = "The Unreal compile database was not updated";
/// Changes that follow each other within this time cause one run.
const SETTLE: Duration = Duration::from_secs(1);

pub struct UnrealDatabase {
    root: PathBuf,
    cache: PathBuf,
    sink: SharedSink,
    trusted: Arc<AtomicBool>,
    closed: CancellationToken,
    lsp: OnceLock<Weak<LspManager>>,
    flags: RwLock<Option<compile::UnrealFlags>>,
    work: Mutex<Work>,
}

#[derive(Default)]
struct Work {
    /// clangd reads this database, not one the user chose.
    used: bool,
    /// The run in progress.
    running: Option<CancellationToken>,
    wanted: Option<Wanted>,
    /// Builds in progress: they need UnrealBuildTool for themselves.
    builds: usize,
    /// The last failure, which isn't shown twice.
    failure: Option<String>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Wanted {
    IfChanged,
    /// The user asked for it.
    Always,
}

/// Keeps UnrealBuildTool free for a build; the database is made afterwards.
pub(crate) struct BuildHold(Arc<UnrealDatabase>);

impl Drop for BuildHold {
    fn drop(&mut self) {
        self.0.work.lock().builds -= 1;
        // A clean deletes the generated headers.
        self.0.request(Wanted::IfChanged);
    }
}

impl UnrealDatabase {
    pub(crate) fn new(
        root: PathBuf,
        cache: PathBuf,
        sink: SharedSink,
        trusted: Arc<AtomicBool>,
        closed: CancellationToken,
    ) -> Arc<Self> {
        Arc::new(Self {
            root,
            cache,
            sink,
            trusted,
            closed,
            lsp: OnceLock::new(),
            flags: RwLock::default(),
            work: Mutex::default(),
        })
    }

    pub(crate) fn attach(self: &Arc<Self>, lsp: &Arc<LspManager>) {
        let _ = self.lsp.set(Arc::downgrade(lsp));
        let this = self.clone();
        lsp.set_compile_flags_hook(Box::new(move |path| this.flags_of(path)));
    }

    /// clangd starts or is configured again. Returns the folder of its database, once there is one.
    /// Without `wanted`, clangd reads a database the user chose.
    pub(crate) fn clangd_configured(self: &Arc<Self>, wanted: bool) -> Option<PathBuf> {
        let wanted = wanted && ide_workspace::unreal::editor_target(&self.root).is_some();
        let first = {
            let mut work = self.work.lock();
            !std::mem::replace(&mut work.used, wanted)
        };
        if !wanted {
            return None;
        }
        if first {
            if self.flags.read().is_none() {
                *self.flags.write() = compile::UnrealFlags::load(&self.root, &self.cache);
            }
            self.request(Wanted::IfChanged);
        }
        let dir = compile::unreal_database_dir(&self.cache);
        dir.join("compile_commands.json").is_file().then_some(dir)
    }

    fn flags_of(&self, path: &Path) -> Option<CompileFlags> {
        if !self.work.lock().used {
            return None;
        }
        let flags = self.flags.read().as_ref()?.of(path)?;
        Some(CompileFlags { directory: flags.directory, command: flags.command })
    }

    pub(crate) fn files_changed(self: &Arc<Self>, created: &[PathBuf], modified: &[PathBuf], removed: &[PathBuf]) {
        if !self.work.lock().used {
            return;
        }
        let listed = created.iter().chain(removed);
        // Files saved by other tools may arrive as created: whether anything changed is checked first.
        if compile::affects_unreal_database(&self.root, listed, modified.iter()) {
            self.request(Wanted::IfChanged);
        }
    }

    pub(crate) fn hold(self: &Arc<Self>) -> BuildHold {
        let mut work = self.work.lock();
        work.builds += 1;
        if let Some(running) = &work.running {
            running.cancel();
        }
        drop(work);
        BuildHold(self.clone())
    }

    /// The project was trusted, or no longer is.
    pub(crate) fn trust_changed(self: &Arc<Self>) {
        if self.trusted.load(Ordering::Acquire) {
            self.request(Wanted::IfChanged);
        } else if let Some(running) = &self.work.lock().running {
            running.cancel();
        }
    }

    /// Makes the database again although nothing seems to have changed.
    pub(crate) fn refresh(self: &Arc<Self>) -> IdeResult<()> {
        if ide_workspace::unreal::editor_target(&self.root).is_none() {
            return Err(IdeError::unavailable("No Unreal Engine project with C++ code is open"));
        }
        self.work.lock().failure = None;
        self.request(Wanted::Always);
        Ok(())
    }

    fn request(self: &Arc<Self>, wanted: Wanted) {
        let mut work = self.work.lock();
        if !work.used && wanted != Wanted::Always {
            return;
        }
        work.wanted = work.wanted.max(Some(wanted));
        if work.running.is_some() || work.builds > 0 || !self.may_run() {
            return;
        }
        let token = self.closed.child_token();
        work.running = Some(token.clone());
        drop(work);
        let this = self.clone();
        let spawned = std::thread::Builder::new().name("openidea-unreal-db".into()).spawn(move || this.run(token));
        if let Err(e) = spawned {
            tracing::warn!("making the Unreal compile database: {e}");
            self.work.lock().running = None;
        }
    }

    fn may_run(&self) -> bool {
        self.trusted.load(Ordering::Acquire) && !self.closed.is_cancelled()
    }

    /// Works off what is wanted, one run at a time.
    fn run(self: Arc<Self>, mut token: CancellationToken) {
        loop {
            std::thread::sleep(SETTLE);
            // A build that started meanwhile asks again when it ends.
            let wanted = if token.is_cancelled() { None } else { self.work.lock().wanted.take() };
            if let Some(wanted) = wanted
                && self.may_run()
                && (wanted == Wanted::Always || !compile::unreal_database_is_current(&self.root, &self.cache))
            {
                let result = self.generate(&token);
                self.finished(wanted, result);
            }
            let mut work = self.work.lock();
            if work.wanted.is_none() || work.builds > 0 || !self.may_run() {
                work.running = None;
                return;
            }
            token = self.closed.child_token();
            work.running = Some(token.clone());
        }
    }

    fn generate(&self, token: &CancellationToken) -> IdeResult<()> {
        let id = TaskId::next();
        let report = |message: Option<String>, fraction: Option<f32>, done: bool| {
            self.sink.emit(IdeEvent::Task { id, title: TITLE.into(), message, fraction, done, cancellable: !done });
        };
        let cancel = token.clone();
        let _cancel = ide_core::task::on_cancel(id, move || cancel.cancel());
        report(None, None, false);
        let result = compile::generate_unreal_database(&self.root, &self.cache, token, |message, fraction| {
            report(Some(message), fraction, false);
        });
        report(None, None, true);
        result
    }

    fn finished(&self, wanted: Wanted, result: IdeResult<()>) {
        match result {
            Ok(()) => {
                self.work.lock().failure = None;
                *self.flags.write() = compile::UnrealFlags::load(&self.root, &self.cache);
                if let Some(lsp) = self.lsp.get().and_then(Weak::upgrade) {
                    // Starts clangd again if it had no database yet.
                    lsp.reconfigure_soon();
                    lsp.refresh_compile_flags();
                }
            }
            Err(e) if e.kind == ide_core::error::ErrorKind::Cancelled => {
                let mut work = self.work.lock();
                if work.builds > 0 {
                    work.wanted = work.wanted.max(Some(wanted));
                }
            }
            Err(e) => {
                tracing::warn!("Unreal compile database of {}: {}", self.root.display(), e.message);
                let known = self.work.lock().failure.replace(e.message.clone());
                if known.as_ref() != Some(&e.message) {
                    self.sink.emit(IdeEvent::Notify {
                        level: NotifyLevel::Warning,
                        title: FAILED.into(),
                        body: Some(e.message),
                    });
                }
            }
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    struct Setup {
        temp: tempfile::TempDir,
        events: Arc<Mutex<Vec<IdeEvent>>>,
        trusted: Arc<AtomicBool>,
        database: Arc<UnrealDatabase>,
    }

    /// A project in an engine whose `Build.bat` notes each run, then does what `script` says.
    fn setup(script: &str) -> Setup {
        let temp = tempfile::tempdir().unwrap();
        let write = |path: &str, text: &str| {
            let path = temp.path().join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        write("UE/Engine/Binaries/x", "");
        write("UE/Engine/Build/Build.version", r#"{"MajorVersion":5,"MinorVersion":9}"#);
        write("UE/Engine/Build/BatchFiles/Build.bat", &format!("@echo run>>\"%~dp0runs\"\r\n{script}\r\n"));
        write("UE/Probe/Probe.uproject", "{}");
        write("UE/Probe/Source/ProbeEditor.Target.cs", "Type = TargetType.Editor;");
        let events = Arc::new(Mutex::new(Vec::new()));
        let sink = {
            let events = events.clone();
            Arc::new(move |e: IdeEvent| events.lock().push(e))
        };
        let trusted = Arc::new(AtomicBool::new(true));
        let root = temp.path().join("UE/Probe");
        let cache = temp.path().join("cache");
        let database = UnrealDatabase::new(root, cache, sink, trusted.clone(), CancellationToken::new());
        Setup { temp, events, trusted, database }
    }

    impl Setup {
        fn runs(&self) -> usize {
            let runs = std::fs::read_to_string(self.temp.path().join("UE/Engine/Build/BatchFiles/runs"));
            runs.map_or(0, |text| text.lines().count())
        }

        fn wait(&self, done: impl Fn() -> bool) {
            for _ in 0..300 {
                if done() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            panic!("nothing happened");
        }

        fn wait_idle(&self) {
            self.wait(|| self.database.work.lock().running.is_none());
        }

        fn notices(&self) -> usize {
            self.events.lock().iter().filter(|e| matches!(e, IdeEvent::Notify { .. })).count()
        }
    }

    #[test]
    fn it_runs_once_clangd_needs_it_and_shows_a_failure_once() {
        let s = setup("@echo error: broken\r\n@exit /b 6");
        let changed = [s.database.root.join("Source/Probe/New.cpp")];
        s.database.files_changed(&changed, &[], &[]);
        assert!(s.database.work.lock().running.is_none(), "clangd isn't used");
        assert_eq!(s.database.clangd_configured(true), None);
        s.wait_idle();
        assert_eq!((s.runs(), s.notices()), (1, 1));
        // Any settings change configures clangd again.
        s.database.clangd_configured(true);
        assert!(s.database.work.lock().running.is_none());
        s.database.files_changed(&changed, &[], &[]);
        s.wait_idle();
        assert_eq!((s.runs(), s.notices()), (2, 1));
        s.database.refresh().unwrap();
        s.wait_idle();
        assert_eq!((s.runs(), s.notices()), (3, 2));
    }

    #[test]
    fn a_build_stops_it_until_the_build_ends() {
        let s = setup("@ping -n 30 127.0.0.1 >nul");
        s.database.clangd_configured(true);
        s.wait(|| s.runs() == 1);
        let hold = s.database.hold();
        s.wait_idle();
        s.database.files_changed(&[s.database.root.join("Source/A.cpp")], &[], &[]);
        assert!(s.database.work.lock().running.is_none());
        drop(hold);
        s.wait(|| s.runs() == 2);
        s.database.closed.cancel();
        s.wait_idle();
        assert_eq!(s.notices(), 0);
    }

    #[test]
    fn an_untrusted_project_and_a_database_of_the_user_run_nothing() {
        let s = setup("");
        s.trusted.store(false, Ordering::Release);
        s.database.clangd_configured(true);
        assert!(s.database.work.lock().running.is_none());
        s.database.clangd_configured(false);
        s.trusted.store(true, Ordering::Release);
        s.database.trust_changed();
        assert!(s.database.work.lock().running.is_none());
    }
}
