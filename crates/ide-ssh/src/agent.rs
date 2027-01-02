//! Requests to this computer's SSH agent for programs elsewhere, which may list its keys and sign
//! with them and nothing else.

use std::io;
use std::path::Path;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The longest message OpenSSH's agent takes.
const MAX_MESSAGE: usize = 256 << 10;
/// As many servers as OpenSSH's agent keeps for one connection.
pub const MAX_PROOFS: usize = 16;
/// One is the server's host key and its signature: 208 bytes for Ed25519, 9 KiB for a certificate of
/// 250 names.
const MAX_PROOF: usize = 16 << 10;
pub const FAILURE: &[u8] = &[5];
pub const SUCCESS: &[u8] = &[6];
pub const LIST: &[u8] = &[11];
/// The answer of an agent without keys.
pub const NO_KEYS: &[u8] = &[12, 0, 0, 0, 0];
const SIGN: u8 = 13;
/// An extension by its name, which `ssh` proves to the agent with which server it connects to.
const PROOF: &[u8] = b"\x1b\0\0\0\x18session-bind@openssh.com";

/// What a program sent to its agent.
#[derive(Debug, PartialEq, Eq)]
pub enum Message {
    /// List the keys, or sign with one.
    Use,
    /// Counts for the requests after it on the same connection.
    Proof,
    /// It would change the agent, or is unknown.
    Other,
}

pub fn kind(message: &[u8]) -> Message {
    match message {
        LIST | [SIGN, ..] => Message::Use,
        _ if message.starts_with(PROOF) && message.len() <= MAX_PROOF => Message::Proof,
        _ => Message::Other,
    }
}

pub async fn read(from: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let len = from.read_u32().await? as usize;
    if !(1..=MAX_MESSAGE).contains(&len) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut message = vec![0; len];
    from.read_exact(&mut message).await?;
    Ok(message)
}

pub async fn write(to: &mut (impl AsyncWrite + Unpin), message: &[u8]) -> io::Result<()> {
    let len = u32::try_from(message.len()).map_err(io::Error::other)?;
    to.write_all(&[&len.to_be_bytes(), message].concat()).await?;
    to.flush().await
}

/// The answer of the agent at `socket` to `request`, made after `proofs` on a connection of its own.
pub async fn ask(socket: &Path, proofs: &[&[u8]], request: &[u8]) -> io::Result<Vec<u8>> {
    if kind(request) != Message::Use || proofs.len() > MAX_PROOFS || proofs.iter().any(|p| kind(p) != Message::Proof) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut agent = connect(socket).await?;
    // Without a proof the agent takes the program for one of this computer, which may use the keys
    // limited to some servers (`ssh-add -h`) for any. After one that proves nothing it may not.
    match exchange(&mut agent, PROOF).await {
        // OpenSSH for Windows before 8.9 hangs up on messages it doesn't know, this one and the one
        // that adds a limited key. So it has no limited keys to keep from the program.
        Err(e) if hung_up(&e) => agent = connect(socket).await?,
        answer => {
            answer?;
            for proof in proofs {
                exchange(&mut agent, proof).await?;
            }
        }
    }
    exchange(&mut agent, request).await
}

async fn exchange(agent: &mut (impl AsyncRead + AsyncWrite + Unpin), message: &[u8]) -> io::Result<Vec<u8>> {
    write(agent, message).await?;
    read(agent).await
}

fn hung_up(error: &io::Error) -> bool {
    use io::ErrorKind::{BrokenPipe, ConnectionAborted, ConnectionReset, UnexpectedEof};
    const ERROR_PIPE_NOT_CONNECTED: i32 = 233;
    matches!(error.kind(), UnexpectedEof | BrokenPipe | ConnectionReset | ConnectionAborted)
        || cfg!(windows) && error.raw_os_error() == Some(ERROR_PIPE_NOT_CONNECTED)
}

#[cfg(unix)]
async fn connect(socket: &Path) -> io::Result<tokio::net::UnixStream> {
    tokio::net::UnixStream::connect(socket).await
}

#[cfg(windows)]
async fn connect(pipe: &Path) -> io::Result<tokio::net::windows::named_pipe::NamedPipeClient> {
    const ERROR_PIPE_BUSY: i32 = 231;
    loop {
        match tokio::net::windows::named_pipe::ClientOptions::new().open(pipe) {
            Err(e) if e.raw_os_error() == Some(ERROR_PIPE_BUSY) => {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await
            }
            opened => return opened,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_listing_and_signing_are_passed_on() {
        assert_eq!(kind(LIST), Message::Use);
        assert_eq!(kind(&[SIGN, 0, 0, 0, 1, 7]), Message::Use);
        assert_eq!(kind(&[PROOF, &[0, 0, 0, 0]].concat()), Message::Proof);
        assert_eq!(kind(&[PROOF, &[0; MAX_PROOF]].concat()), Message::Other);
        // Add, remove one, remove all, add and remove a smart card, lock, unlock, add with limits.
        for other in [17, 18, 19, 20, 21, 22, 23, 25, 26, 27, 1, 0, 255] {
            assert_eq!(kind(&[other]), Message::Other, "{other}");
        }
        assert_eq!(kind(&[]), Message::Other);
        assert_eq!(kind(&[11, 0]), Message::Other);
        assert_eq!(kind(b"\x1b\0\0\0\x05query"), Message::Other);
    }

    #[tokio::test]
    async fn a_request_that_would_change_the_agent_never_reaches_it() {
        let nowhere = Path::new("/nonexistent/agent");
        let refused = |e: io::Result<Vec<u8>>| e.unwrap_err().kind() == io::ErrorKind::PermissionDenied;
        assert!(refused(ask(nowhere, &[], &[19]).await));
        assert!(refused(ask(nowhere, &[&[19]], LIST).await));
        assert!(refused(ask(nowhere, &[PROOF; MAX_PROOFS + 1], LIST).await));
        assert!(!refused(ask(nowhere, &[PROOF], LIST).await));
    }

    #[tokio::test]
    async fn a_message_too_long_is_refused_before_it_is_read() {
        for len in [0, MAX_MESSAGE as u32 + 1, u32::MAX] {
            assert!(read(&mut len.to_be_bytes().as_slice()).await.is_err());
        }
        let mut wire = Vec::new();
        write(&mut wire, LIST).await.unwrap();
        assert_eq!(read(&mut wire.as_slice()).await.unwrap(), LIST);
    }

    /// An agent that answers `on_proof` to a proof, or hangs up, and what it was sent by connection.
    #[cfg(unix)]
    fn agent_that(
        dir: &tempfile::TempDir,
        on_proof: fn(&[u8]) -> Option<&'static [u8]>,
    ) -> (std::path::PathBuf, std::sync::Arc<std::sync::Mutex<Vec<Vec<u8>>>>) {
        let (path, seen) = (dir.path().join("agent"), std::sync::Arc::<std::sync::Mutex<Vec<Vec<u8>>>>::default());
        let (listener, sent) = (tokio::net::UnixListener::bind(&path).unwrap(), seen.clone());
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                sent.lock().unwrap().push(Vec::new());
                while let Ok(message) = read(&mut stream).await {
                    sent.lock().unwrap().last_mut().unwrap().push(message[0]);
                    let answer = if kind(&message) == Message::Proof { on_proof(&message) } else { Some(NO_KEYS) };
                    let Some(answer) = answer else { break };
                    write(&mut stream, answer).await.unwrap();
                }
            }
        });
        (path, seen)
    }

    /// As that of OpenSSH for Windows before 8.9.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_agent_that_hangs_up_on_proofs_is_asked_without_one() {
        let dir = tempfile::tempdir().unwrap();
        let (agent, seen) = agent_that(&dir, |_| None);
        assert_eq!(ask(&agent, &[&[PROOF, &[1]].concat()], LIST).await.unwrap(), NO_KEYS);
        assert_eq!(*seen.lock().unwrap(), [[27], [11]]);
    }

    /// It may have keys that are limited to a server.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_agent_that_knows_proofs_is_never_asked_without_one() {
        let dir = tempfile::tempdir().unwrap();
        let (refuses, seen) = agent_that(&dir, |_| Some(FAILURE));
        assert_eq!(ask(&refuses, &[], LIST).await.unwrap(), NO_KEYS);
        assert_eq!(*seen.lock().unwrap(), [[27, 11]]);
        let dir = tempfile::tempdir().unwrap();
        // It hangs up for another reason than the kind of message.
        let (agent, seen) = agent_that(&dir, |proof| (proof == PROOF).then_some(SUCCESS));
        assert!(ask(&agent, &[&[PROOF, &[1]].concat()], LIST).await.is_err());
        assert_eq!(*seen.lock().unwrap(), [[27, 27]]);
    }
}
