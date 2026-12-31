//! The `--mcp` side: finds the session, or starts one, and forwards calls to it.

use std::path::{Path, PathBuf};
use std::process::Child;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::{Call, Reply};
use crate::instance::{self, Holder};

/// How long a session gets to come up, or to finish changing hands: a window
/// taking over waits for the old session to flush first.
const SESSION_WAIT: Duration = Duration::from_secs(25);

/// How long the owner gets to answer. Longer than it gives its engine
/// (`ENGINE_WAIT`), so its own explanation arrives rather than ours.
const REPLY_WAIT: Duration = Duration::from_secs(15);

const POLL: Duration = Duration::from_millis(50);

/// How often a call that finds its session gone may look for the next one.
const ATTEMPTS: usize = 3;

pub struct SessionClient {
    session_dir: PathBuf,
    /// What a session started from here is started with — see
    /// `Cli::forwarded`.
    forwarded: Vec<String>,
    /// The session this process started, if it had to. Dropping it closes its
    /// stdin, which is what ends it.
    own: Mutex<Option<Child>>,
}

impl SessionClient {
    pub fn new(session_dir: PathBuf, forwarded: Vec<String>) -> Self {
        Self {
            session_dir,
            forwarded,
            own: Mutex::new(None),
        }
    }

    /// Have the session carry out `call`. Blocks; the session is looked up anew
    /// each time, because the user opens and closes windows while a client
    /// stays connected.
    pub fn call(&self, call: Call) -> Reply {
        let call = resolve_path(call);
        for _ in 0..ATTEMPTS {
            let owner = self.find_or_start_session()?;
            let id = instance::nonce();
            instance::send_request(
                &self.session_dir,
                &instance::Request::Mcp {
                    id: id.clone(),
                    call: call.clone(),
                },
            )
            .map_err(|e| format!("Could not reach TorrentTUI: {e:#}"))?;
            if let Some(reply) = self.wait_for_reply(&id, owner) {
                return reply;
            }
        }
        Err("TorrentTUI keeps stopping before it can answer.".to_string())
    }

    /// `None` when the session ended without having seen the call, which makes
    /// sending it again safe.
    fn wait_for_reply(&self, id: &str, owner: u32) -> Option<Reply> {
        let dir = &self.session_dir;
        let deadline = Instant::now() + REPLY_WAIT;
        loop {
            // In this order: an owner that answered and then quit did answer.
            let gone = owner_of(dir) != Some(owner);
            if let Some(reply) = instance::take_mcp_reply(dir, id) {
                return Some(reply);
            }
            if gone || Instant::now() >= deadline {
                let unseen = instance::withdraw_mcp_call(dir, id);
                return match (gone, unseen) {
                    (true, true) => None,
                    (false, true) => Some(Err(format!(
                        "TorrentTUI (pid {owner}) is running but not responding."
                    ))),
                    // Never sent again: it may have been carried out.
                    (_, false) => Some(Err(
                        "TorrentTUI stopped before answering. Check list_torrents for whether \
                         this still took effect."
                            .to_string(),
                    )),
                };
            }
            std::thread::sleep(POLL);
        }
    }

    /// The pid of a session that answers MCP calls, starting one when nobody
    /// owns it.
    fn find_or_start_session(&self) -> Result<u32, String> {
        // Held throughout, so that parallel calls start one session, not two.
        let mut own = self.own.lock().unwrap_or_else(|p| p.into_inner());
        let deadline = Instant::now() + SESSION_WAIT;
        loop {
            match instance::probe(&self.session_dir) {
                Holder::Held(Some(r)) | Holder::Contested(r) if r.mcp => return Ok(r.pid),
                Holder::Held(Some(r)) | Holder::Contested(r) => {
                    return Err(format!(
                        "TorrentTUI is running (pid {}) but not open to MCP: it was started with \
                         --tui, or is an older version. Quit it and start it again with `{}`.",
                        r.pid,
                        crate::config::command("")
                    ))
                }
                Holder::Unknown(e) => return Err(format!("Could not read the session lock: {e}")),
                // Someone is between taking the lock and saying who they are.
                Holder::Held(None) => {}
                Holder::Free => {
                    let ended = match own.as_mut() {
                        Some(child) => !matches!(child.try_wait(), Ok(None)),
                        None => true,
                    };
                    if ended {
                        if let Some(reason) = own.take().and_then(failure) {
                            return Err(format!("TorrentTUI could not start: {reason}"));
                        }
                        let child = instance::spawn_tied_child(&self.forwarded)
                            .map_err(|e| format!("{e:#}"))?;
                        *own = Some(child);
                    }
                }
            }
            if Instant::now() >= deadline {
                return Err("TorrentTUI did not start in time.".to_string());
            }
            std::thread::sleep(POLL);
        }
    }
}

fn owner_of(session_dir: &Path) -> Option<u32> {
    instance::probe(session_dir).record().map(|r| r.pid)
}

/// Why a session that has ended failed, or `None` when it did not: a window
/// taking over ends it too, and that is no error.
fn failure(child: Child) -> Option<String> {
    let output = child.wait_with_output().ok()?;
    let said = String::from_utf8_lossy(&output.stderr);
    let reason = said.lines().find(|line| !line.trim().is_empty())?;
    (!output.status.success()).then(|| reason.trim_start_matches("Error: ").to_string())
}

/// A path means what it means *here*; the session runs somewhere else.
fn resolve_path(call: Call) -> Call {
    match call {
        Call::Add { source }
            if !source.trim().starts_with("magnet:?") && !source.contains("://") =>
        {
            let path = crate::config::expand_tilde(source.trim());
            let absolute = std::path::absolute(&path)
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or(path);
            Call::Add { source: absolute }
        }
        Call::Add { source } => Call::Add {
            source: source.trim().to_string(),
        },
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::{DaemonRecord, Mode, Request, State};

    /// A session owned by this process, as another process would see it.
    fn owned(mcp: bool) -> (tempfile::TempDir, PathBuf, instance::SessionGuard) {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("session");
        let guard = instance::acquire(&dir).unwrap().unwrap();
        let mut record = DaemonRecord::new(Mode::Tui, State::Running, "n", "/dl");
        record.mcp = mcp;
        instance::write_record(&dir, &record).unwrap();
        (tmp, dir, guard)
    }

    #[test]
    fn a_call_is_answered_by_the_session_that_is_running() {
        let (_tmp, dir, _guard) = owned(true);
        let client = SessionClient::new(dir.clone(), Vec::new());
        let asking = std::thread::spawn(move || client.call(Call::Pause { id: 3 }));
        let (id, call) = loop {
            if let Some(Request::Mcp { id, call }) = instance::take_requests(&dir).pop() {
                break (id, call);
            }
            std::thread::sleep(Duration::from_millis(5));
        };
        assert_eq!(call, Call::Pause { id: 3 });
        instance::send_mcp_reply(&dir, &id, &Ok("done".to_string())).unwrap();
        // The owner keeps polling; that must not sweep an answer in waiting.
        assert!(instance::take_requests(&dir).is_empty());
        assert_eq!(asking.join().unwrap(), Ok("done".to_string()));
    }

    #[test]
    fn a_session_closed_to_mcp_is_named_not_joined_or_replaced() {
        let (_tmp, dir, _guard) = owned(false);
        let client = SessionClient::new(dir, Vec::new());
        let err = client.call(Call::List).unwrap_err();
        assert!(err.contains(&std::process::id().to_string()), "{err}");
        assert!(client.own.lock().unwrap().is_none());
    }

    #[test]
    fn a_call_is_sent_again_only_when_nobody_took_it() {
        let (_tmp, dir, guard) = owned(true);
        let client = SessionClient::new(dir.clone(), Vec::new());
        let me = std::process::id();
        let send = |id: &str| {
            let (id, call) = (id.to_string(), Call::List);
            instance::send_request(&dir, &Request::Mcp { id, call }).unwrap();
        };
        send("taken");
        assert_eq!(instance::take_requests(&dir).len(), 1);
        send("unseen");
        drop(guard);
        assert!(client.wait_for_reply("unseen", me).is_none());
        assert!(client.wait_for_reply("taken", me).unwrap().is_err());
    }

    #[test]
    fn a_relative_path_is_resolved_where_the_client_runs() {
        let here = std::env::current_dir().unwrap().join("a.torrent");
        assert_eq!(
            resolve_path(Call::Add {
                source: " a.torrent ".to_string()
            }),
            Call::Add {
                source: here.to_string_lossy().into_owned()
            }
        );
    }
}
