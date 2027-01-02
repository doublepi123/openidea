//! The SSH keys of this computer's agent in a dev container. No key goes there: the container may
//! list them and have something signed, and the desktop answers each request ([`Logins::use_keys`]).
//!
//! Until the user has said yes, the container is told at once what an agent without keys says. The
//! question appears beside that ([`Question`]), and a yes counts from the next try.
//!
//! In the container, `SSH_AUTH_SOCK` is a socket of `openidea-server` ([`serve`]) unless the container
//! or the project sets its own. Its place doesn't change, and every request is asked for itself. So
//! programs that hold it work again once a window is back.

use crate::git_logins::Logins;
use ide_core::{CancellationToken, IdeResult, IpcBytes};
use ide_ssh::agent::{self, Message};
use ide_workspace::SettingsStore;
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::time::{Instant, timeout};

/// Server → client request ([`KeysRequest`] → [`KeysReply`]), dropped like a Git login.
pub const SSH_KEYS_REQUEST: &str = "ssh_keys";
/// Set for the server of a dev container whose desktop lends its keys.
pub const LENT_ENV: &str = "OPENIDEA_SSH_KEYS";
/// The user's answers, by project folder.
pub const ANSWERS: &str = "vcs.git.containerKeys";
/// How long a question stays away after the user closed it without an answer.
const PAUSE: Duration = Duration::from_secs(60);
/// The agent may ask the user for a touch or a password itself.
const AGENT_LIMIT: Duration = Duration::from_secs(120);

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct KeysRequest {
    pub id: u64,
    /// A background check, or the server itself: never show a question.
    pub quiet: bool,
    /// For the question: the server in the arguments of `ssh`, and the program.
    pub server: Option<String>,
    pub program: String,
    /// What the program sent about its server before.
    pub proofs: Vec<IpcBytes>,
    pub message: IpcBytes,
}

/// The agent's answer, or why the container gets that of an agent without keys.
pub type KeysReply = Result<IpcBytes, String>;

/// What the user said for `project`, where the switch for all projects is a no.
fn answered(settings: &SettingsStore, project: &str) -> Option<bool> {
    settings.read_effective(|s| {
        let git = &s.vcs.git;
        if git.share_with_containers { git.container_keys.get(project).copied() } else { Some(false) }
    })
}

async fn ask_agent(socket: Option<PathBuf>, proofs: &[IpcBytes], message: &[u8]) -> Result<Vec<u8>, String> {
    let socket = socket.ok_or("This computer has no SSH agent.")?;
    let proofs: Vec<&[u8]> = proofs.iter().map(|proof| proof.0.as_slice()).collect();
    let answer = timeout(AGENT_LIMIT, agent::ask(&socket, &proofs, message)).await;
    answer.map_err(|_| "The SSH agent did not answer.")?.map_err(|e| format!("SSH agent: {e}"))
}

impl Logins {
    /// Has the agent at `socket` answer the container of `project`, if the user allowed it.
    pub async fn use_keys(
        &self,
        request: &KeysRequest,
        project: &str,
        settings: &SettingsStore,
        socket: impl FnOnce() -> Option<PathBuf>,
    ) -> KeysReply {
        let allowed = || answered(settings, project).unwrap_or(false).then_some(()).ok_or("It is not allowed.");
        let answer = async {
            allowed()?;
            let answer = ask_agent(socket(), &request.proofs, &request.message).await?;
            // As it is now: the user may have changed it meanwhile.
            allowed()?;
            Ok(IpcBytes(answer))
        };
        self.until_dropped(request.id, answer).await
    }
}

/// By project: when its question was closed without an answer, and `None` while it is open.
pub type Questions = Arc<Mutex<HashMap<String, Option<Instant>>>>;

/// The question whether the container of a project may use the keys, the only one open for it.
pub struct Question {
    project: String,
    text: String,
    proofs: Vec<IpcBytes>,
    questions: Questions,
}

/// `name` as it may stand in the question. The container says it.
fn plain(name: &str) -> Option<&str> {
    let fits = (1..=100).contains(&name.len());
    (fits && name.chars().all(|c| c.is_ascii_alphanumeric() || ".:_-+".contains(c))).then_some(name)
}

impl Question {
    /// The question that `request` is a reason for. `questions` is shared by all connections.
    pub fn due(request: &KeysRequest, project: &str, settings: &SettingsStore, questions: &Questions) -> Option<Self> {
        if request.quiet || answered(settings, project).is_some() {
            return None;
        }
        {
            let mut questions = questions.lock();
            if questions.get(project).is_some_and(|ended| ended.is_none_or(|ended| ended.elapsed() < PAUSE)) {
                return None;
            }
            questions.insert(project.to_owned(), None);
        }
        let name = Path::new(project).file_name().unwrap_or(project.as_ref()).to_string_lossy();
        let program = plain(&request.program).unwrap_or("A program");
        let to = request.server.as_deref().and_then(plain).map(|server| format!(" to connect to {server}"));
        let to = to.unwrap_or_default();
        Some(Self {
            text: format!("Allow the dev container of {name} to use your SSH keys? {program} asked for them{to}."),
            project: project.to_owned(),
            proofs: request.proofs.clone(),
            questions: questions.clone(),
        })
    }

    /// Asks it, if the agent at `socket` has keys for that request. `show` shows it while it is polled,
    /// and saves what the user says.
    pub async fn ask(
        self,
        closed: &CancellationToken,
        settings: &SettingsStore,
        socket: Option<PathBuf>,
        show: impl AsyncFnOnce(String) -> IdeResult<()>,
    ) {
        let asked = async {
            if ask_agent(socket, &self.proofs, agent::LIST).await.is_ok_and(|keys| keys != agent::NO_KEYS) {
                if let Err(e) = show(self.text.clone()).await {
                    tracing::warn!("SSH keys: {e}");
                }
                if answered(settings, &self.project).is_none() {
                    self.questions.lock().insert(self.project.clone(), Some(Instant::now()));
                }
            }
        };
        closed.run_until_cancelled(asked).await;
    }
}

impl Drop for Question {
    fn drop(&mut self) {
        let mut questions = self.questions.lock();
        if questions.get(&self.project).is_some_and(Option::is_none) {
            questions.remove(&self.project);
        }
    }
}

// ---- in the container -------------------------------------------------------

#[cfg(unix)]
pub use container::{serve, set_up};

#[cfg(unix)]
mod container {
    use super::*;
    use crate::Host;
    use crate::git_logins::{GIT_LOGIN_DROPPED, folder, next_id};
    use crate::rpc::PeerHandle;
    use ide_jsonrpc::Peer;
    use tokio::io::{AsyncBufReadExt, BufReader};
    use tokio::net::UnixStream;
    use tokio::sync::Semaphore;

    /// Longer than the desktop's own limit: for one that hangs.
    const LIMIT: Duration = Duration::from_secs(150);
    /// So many requests of one window are with the desktop at a time. Each holds a thread there.
    const AT_ONCE: usize = 32;

    fn socket(base: &Path) -> Option<PathBuf> {
        std::env::var_os(LENT_ENV)?;
        Some(folder(base)?.join("ssh-agent.sock"))
    }

    /// Gives everything this process starts the desktop's agent, unless it has another. Call at
    /// startup, before any other thread reads the environment.
    pub fn set_up(base: &Path) {
        if let Some(socket) = socket(base)
            && std::env::var_os("SSH_AUTH_SOCK").is_none_or(|own| own.is_empty() || own == *socket)
        {
            // SAFETY: documented to run at startup before any other thread reads the environment.
            unsafe { std::env::set_var("SSH_AUTH_SOCK", &socket) };
        }
    }

    /// This container's agent, which passes each request on to the desktop.
    struct Lent {
        host: Arc<Host>,
        peers: Arc<dyn PeerHandle>,
        /// By window.
        turns: Mutex<HashMap<String, Arc<Semaphore>>>,
    }

    pub fn serve(base: &Path, host: Arc<Host>, peers: Arc<dyn PeerHandle>) {
        let Some(path) = socket(base) else { return };
        let _ = std::fs::remove_file(&path);
        let listener = match tokio::net::UnixListener::bind(&path) {
            Ok(listener) => listener,
            Err(e) => return tracing::warn!("SSH keys: {}: {e}", path.display()),
        };
        let lent = Arc::new(Lent { host, peers, turns: Mutex::default() });
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                };
                let lent = lent.clone();
                tokio::spawn(async move { drop(lent.answer(stream).await) });
            }
        });
    }

    impl Lent {
        /// Answers the program at the other end of `stream`, until it hangs up.
        async fn answer(&self, stream: UnixStream) -> std::io::Result<()> {
            let program = Program::of(stream.peer_cred().ok().and_then(|peer| peer.pid()));
            let (read, mut write) = stream.into_split();
            let mut read = BufReader::new(read);
            let mut proofs = Vec::new();
            loop {
                let message = agent::read(&mut read).await?;
                let reply = match agent::kind(&message) {
                    Message::Proof if proofs.len() < agent::MAX_PROOFS => {
                        proofs.push(IpcBytes(message));
                        agent::SUCCESS.to_vec()
                    }
                    Message::Proof | Message::Other => agent::FAILURE.to_vec(),
                    Message::Use => {
                        // It may send the next request before it has this answer.
                        let gone = async {
                            if read.fill_buf().await.is_ok_and(|next| !next.is_empty()) {
                                std::future::pending().await
                            }
                        };
                        let none = if message == agent::LIST { agent::NO_KEYS } else { agent::FAILURE };
                        match self.ask(&program, &proofs, message, gone).await {
                            Ok(answer) => answer.into_vec(),
                            Err(e) => {
                                tracing::debug!("SSH keys: {e}");
                                none.to_vec()
                            }
                        }
                    }
                };
                agent::write(&mut write, &reply).await?;
            }
        }

        async fn ask(
            &self,
            program: &Program,
            proofs: &[IpcBytes],
            message: Vec<u8>,
            gone: impl Future<Output = ()>,
        ) -> KeysReply {
            let (window, peer) = self.window_of(program).ok_or("No window of its project is open.")?;
            let id = next_id();
            let turn = self.turns.lock().entry(window).or_insert_with(|| Arc::new(Semaphore::new(AT_ONCE))).clone();
            let request = KeysRequest { id, proofs: proofs.to_vec(), message: IpcBytes(message), ..program.asks() };
            let asked = async {
                let _turn = turn.acquire().await;
                peer.request::<_, KeysReply>(SSH_KEYS_REQUEST, &request, None).await
            };
            tokio::select! {
                reply = asked => reply.map_err(|e| e.to_string())?,
                // The program is gone, or the desktop hangs.
                _ = timeout(LIMIT, gone) => {
                    let _ = peer.notify(GIT_LOGIN_DROPPED, id);
                    Err("The desktop did not answer.".into())
                }
            }
        }

        /// The desktop's window on the project of `program`, and never another project's.
        fn window_of(&self, program: &Program) -> Option<(String, Peer)> {
            let windows = self.host.windows().into_iter();
            let projects: Vec<(String, PathBuf)> = windows
                .filter(|window| ide_pair::scope_of(window).is_none() && Host::is_project_window(window))
                .filter_map(|window| Some((window.clone(), self.host.project(&window).ok()?.root.clone())))
                .collect();
            let roots = || projects.iter().map(|(_, root)| root);
            let holds = |folder: &PathBuf| {
                roots().filter(|root| folder.starts_with(root)).max_by_key(|root| root.components().count())
            };
            let only = || roots().next().filter(|first| program.ours && roots().all(|root| root == *first));
            let project = program.folders.iter().find_map(holds).or_else(only)?;
            projects.iter().filter(|(_, root)| root == project).find_map(|(window, _)| {
                let peer = self.peers.desktop_of(window).filter(|peer| !peer.is_closed())?;
                Some((window.clone(), peer))
            })
        }
    }

    /// The program that asks, from what it was started with.
    #[derive(Default)]
    struct Program {
        name: String,
        server: Option<String>,
        quiet: bool,
        /// Its folder, then those of the programs that started it.
        folders: Vec<PathBuf>,
        /// This server is or started it.
        ours: bool,
    }

    impl Program {
        fn of(pid: Option<i32>) -> Self {
            let mut program = Self::default();
            let file = |pid: i32, name: &str| PathBuf::from(format!("/proc/{pid}/{name}"));
            let mut next = pid;
            while let Some(pid) = next.filter(|_| program.folders.len() < 64) {
                program.ours = u32::try_from(pid) == Ok(std::process::id());
                let folder = std::fs::read_link(file(pid, "cwd"));
                let Some(folder) = folder.ok().filter(|_| !program.ours) else { break };
                program.folders.push(folder);
                // `pid (name) state parent …`
                let stat = std::fs::read_to_string(file(pid, "stat")).unwrap_or_default();
                next = stat.rsplit(')').next().and_then(|rest| rest.split(' ').nth(2)?.parse().ok());
            }
            let words = |name| -> Vec<String> {
                let text = pid.and_then(|pid| std::fs::read(file(pid, name)).ok()).unwrap_or_default();
                text.split(|&b| b == 0).map(|word| String::from_utf8_lossy(word).into_owned()).collect()
            };
            let args = words("cmdline");
            let name = |path: &Path| path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            program.name = name(args[0].as_ref());
            // Other programs are called `ssh` too, with options of their own.
            let openssh =
                pid.and_then(|pid| std::fs::read_link(file(pid, "exe")).ok()).is_some_and(|exe| name(&exe) == "ssh");
            program.server = (openssh && program.name == "ssh").then(|| destination(&args[1..])).flatten();
            let silent = format!("{}=1", ide_core::process::ASKPASS_SILENT_ENV);
            program.quiet = program.folders.is_empty() || words("environ").contains(&silent);
            program
        }

        fn asks(&self) -> KeysRequest {
            KeysRequest {
                quiet: self.quiet,
                server: self.server.clone(),
                program: self.name.clone(),
                ..Default::default()
            }
        }
    }

    /// The server in the arguments of `ssh`, as it was typed.
    fn destination(args: &[String]) -> Option<String> {
        /// The options with a value.
        const VALUED: &str = "bceilmopBDEFIJLOPQRSwW";
        let mut args = args.iter();
        let typed = loop {
            let arg = args.next()?;
            match arg.strip_prefix('-') {
                Some("-") => break args.next()?,
                Some(options) if !options.is_empty() => {
                    if options.find(|c| VALUED.contains(c)).is_some_and(|at| at + 1 == options.len()) {
                        args.next();
                    }
                }
                _ => break arg,
            }
        };
        let typed = typed.strip_prefix("ssh://").map_or(typed.as_str(), |url| url.split('/').next().unwrap_or(url));
        typed.rsplit('@').next().map(str::to_owned)
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn the_server_is_what_ssh_was_told() {
            for (args, server) in [
                ("git@github.com git-receive-pack 'a/b.git'", "github.com"),
                ("-o SendEnv=GIT_PROTOCOL -p 2222 git@git.example git-upload-pack", "git.example"),
                ("-p2222 -vvi key -oBatchMode=yes work", "work"),
                ("-x -oPermitLocalCommand=no -l ada -s -- files.example sftp", "files.example"),
                ("-J jump.example -NTL 1:localhost:1 me@name@host.example", "host.example"),
                ("ssh://git@git.example:2222/team/app.git", "git.example:2222"),
            ] {
                let args: Vec<String> = args.split(' ').map(str::to_owned).collect();
                assert_eq!(super::destination(&args).as_deref(), Some(server), "{args:?}");
            }
            for none in [&[][..], &["-V".to_owned()], &["-p".to_owned(), "22".to_owned()]] {
                assert_eq!(super::destination(none), None);
            }
        }
    }
}
