//! Direct input to the user's own loaded Codex thread through its owner.
//! Every action re-reads the thread and acts only on the exact turn the user
//! saw: steer or interrupt a running turn, start one on an idle thread, or
//! rename the thread.
//! Send is explicit: if work starts in a race after the last check, a
//! started turn may join it. Lost acknowledgements are never retried.
use std::time::Duration;

use anyhow::Result;
use serde_json::{json, Value};
use tokio::sync::{mpsc, oneshot};
use tokio::time::Instant;

use super::rpc::Client;
use super::{helper, id, Activity, Roster, MAX_TEXT};

/// A request not picked up within this long is stale: the user moved on.
const QUEUED: Duration = Duration::from_secs(5);
/// Longest thread name, in bytes, that a rename sends.
const MAX_NAME: usize = 240;

/// The latest turn of a thread: running if `working`, else finished.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) id: String,
    pub(crate) turn: String,
    pub(crate) working: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Command {
    /// Validate only, when the composer opens. Never writes.
    Prepare {
        id: String,
        working: bool,
    },
    Send(Target, String),
    Interrupt(Target),
    Rename(Target, String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Ready(Target),
    Sent,
    Interrupted,
    Renamed,
    /// Definitely not done: nothing was written, or the server rejected it.
    Refused,
    /// The write may or may not have happened.
    Unknown,
}

pub(crate) struct Request {
    command: Command,
    reply: oneshot::Sender<Outcome>,
    queued: Instant,
}

#[cfg(test)]
impl Request {
    pub(crate) fn answer(self, outcome: Outcome) -> Command {
        let _ = self.reply.send(outcome);
        self.command
    }
}

/// One connection's action queue. Each connection gets a new channel.
#[derive(Clone, Debug)]
pub(crate) struct Controls(mpsc::Sender<Request>);

impl PartialEq for Controls {
    fn eq(&self, other: &Self) -> bool {
        self.0.same_channel(&other.0)
    }
}

impl Eq for Controls {}

impl Controls {
    /// Never blocks: None while another action is queued or the connection ended.
    /// A dropped reply means Unknown.
    pub(crate) fn request(&self, command: Command) -> Option<oneshot::Receiver<Outcome>> {
        let (reply, rx) = oneshot::channel();
        self.0.try_send(Request { command, reply, queued: Instant::now() }).ok()?;
        Some(rx)
    }

    pub(crate) fn open(&self) -> bool {
        !self.0.is_closed()
    }
}

pub(crate) fn channel() -> (Controls, mpsc::Receiver<Request>) {
    let (tx, rx) = mpsc::channel(1);
    (Controls(tx), rx)
}

/// A user's own persistent top-level thread that accepts direct input.
pub(crate) fn eligible(t: &Value) -> bool {
    t["id"].as_str().is_some_and(|key| key.len() <= 128 && crate::util::is_safe(key))
        && t["threadSource"] == "user"
        && t["canAcceptDirectInput"] == true
        && t["ephemeral"] == false
        && !helper(t)
        && match t["status"]["type"].as_str() {
            Some("idle") => true,
            Some("active") => t["status"]["activeFlags"].as_array().is_some_and(Vec::is_empty),
            _ => false,
        }
}

/// Fresh, read-only validation of the latest turn. None on anything
/// unexpected, including a pending invalidation for the thread.
async fn check(c: &mut Client, roster: &Roster, key: &str, working: bool) -> Result<Option<Target>> {
    let listed = roster.get(key).is_some_and(|t| {
        t.direct
            && match t.activity {
                Activity::Working => working,
                Activity::Idle | Activity::Interrupted | Activity::Failed => !working,
                _ => false,
            }
    });
    if !listed || c.dirty.contains(key) {
        return Ok(None);
    }
    let Some(data) = c.call("thread/read", json!({"threadId":key,"includeTurns":false})).await? else {
        return Ok(None);
    };
    let t = &data["thread"];
    if t["id"] != key || !eligible(t) || (t["status"]["type"] == "active") != working {
        return Ok(None);
    }
    let params = json!({"threadId":key,"limit":1,"sortDirection":"desc","itemsView":"notLoaded"});
    let Some(page) = c.call("thread/turns/list", params).await? else { return Ok(None) };
    let latest = &page["data"][0];
    let status = latest["status"].as_str();
    let fits = match working {
        true => status == Some("inProgress"),
        false => matches!(status, Some("completed" | "interrupted" | "failed")),
    };
    let turn = id(&latest["id"]).filter(|turn| fits && latest["id"] == turn.as_str() && !c.dirty.contains(key));
    Ok(turn.map(|turn| Target { id: key.to_owned(), turn, working }))
}

/// Writes only after the target matches again, and at most once.
async fn write(c: &mut Client, roster: &Roster, command: Command, reply: &oneshot::Sender<Outcome>) -> Result<Outcome> {
    let (target, text) = match &command {
        Command::Send(t, text) if !text.trim().is_empty() && text.len() <= MAX_TEXT => (t, text.as_str()),
        Command::Interrupt(t) if t.working => (t, ""),
        Command::Rename(t, name) if valid_name(name.trim()) => (t, name.trim()),
        _ => return Ok(Outcome::Refused),
    };
    // Do not write for a requester who has gone away meanwhile.
    if check(c, roster, &target.id, target.working).await?.as_ref() != Some(target) || reply.is_closed() {
        return Ok(Outcome::Refused);
    }
    let (key, turn) = (target.id.as_str(), target.turn.as_str());
    let input = json!([{"type":"text","text":text}]);
    let (method, params) = match (&command, target.working) {
        (Command::Interrupt(_), _) => ("turn/interrupt", json!({"threadId":key,"turnId":turn})),
        (Command::Rename(..), _) => ("thread/name/set", json!({"threadId":key,"name":text})),
        (_, true) => ("turn/steer", json!({"threadId":key,"expectedTurnId":turn,"input":input})),
        (_, false) => ("turn/start", json!({"threadId":key,"input":input})),
    };
    // Whatever happens next, the thread's state must be read again.
    c.dirty.insert(key.to_owned());
    let Some(result) = c.call(method, params).await? else {
        return Ok(if c.error.is_some() { Outcome::Refused } else { Outcome::Unknown });
    };
    let empty = result.as_object().is_some_and(|o| o.is_empty());
    let new = &result["turn"]["id"];
    Ok(match (&command, target.working) {
        (Command::Interrupt(_), _) if empty => Outcome::Interrupted,
        (Command::Rename(..), _) if empty => Outcome::Renamed,
        (Command::Send(..), true) if result["turnId"] == turn => Outcome::Sent,
        (Command::Send(..), false) if id(new).is_some_and(|n| *new == n.as_str() && n != turn) => Outcome::Sent,
        _ => Outcome::Unknown,
    })
}

/// A trimmed name the owner can store and the TUI can show unchanged.
pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && !name.chars().any(char::is_control)
        && crate::util::sanitize::clean(name) == name
}

/// Runs one request on the observer's connection. Transport errors
/// propagate; the dropped reply then reads as Unknown.
pub(crate) async fn execute(c: &mut Client, roster: &Roster, req: Request) -> Result<()> {
    let Request { command, reply, queued } = req;
    if reply.is_closed() {
        return Ok(());
    }
    let outcome = if queued.elapsed() > QUEUED {
        Outcome::Refused
    } else {
        match command {
            Command::Prepare { id, working } => {
                check(c, roster, &id, working).await?.map_or(Outcome::Refused, Outcome::Ready)
            }
            command => write(c, roster, command, &reply).await?,
        }
    };
    let _ = reply.send(outcome);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::{accept_async, tungstenite::Message};

    fn thread(status: Value) -> Value {
        json!({"id":"a","threadSource":"user","canAcceptDirectInput":true,"ephemeral":false,
            "parentThreadId":null,"status":status})
    }

    #[test]
    fn only_eligible_user_threads() {
        let t = thread(json!({"type":"idle"}));
        assert!(eligible(&t));
        for (k, v) in [
            ("threadSource", json!("thread_title")),
            ("canAcceptDirectInput", json!("true")),
            ("ephemeral", json!(true)),
            ("ephemeral", Value::Null),
            ("parentThreadId", json!("p")),
            ("status", json!({"type":"systemError"})),
            ("status", json!({"type":"notLoaded"})),
            ("status", json!({"type":"active","activeFlags":["waitingOnUserInput"]})),
            ("id", json!("a\n")),
        ] {
            let mut bad = t.clone();
            bad[k] = v;
            assert!(!eligible(&bad), "{k}");
        }
    }

    #[test]
    fn requests_never_block_and_channels_are_distinct() {
        let (controls, rx) = channel();
        let (other, _keep) = channel();
        assert!(controls == controls.clone() && controls != other && controls.open());
        let prepare = || Command::Prepare { id: "a".into(), working: false };
        assert!(controls.request(prepare()).is_some());
        assert!(controls.request(prepare()).is_none(), "busy");
        drop(rx);
        assert!(!controls.open() && controls.request(prepare()).is_none());
    }

    type Ws = tokio_tungstenite::WebSocketStream<tokio::net::UnixStream>;

    async fn answer(ws: &mut Ws, method: &str, kind: &str, body: Value) -> Value {
        let frame = ws.next().await.unwrap().unwrap();
        let msg: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(msg["method"], method);
        let mut reply = json!({"id":msg["id"]});
        reply[kind] = body;
        ws.send(Message::text(reply.to_string())).await.unwrap();
        msg["params"].clone()
    }

    async fn look(ws: &mut Ws, status: Value, turn: Option<(&str, &str)>) {
        let read = answer(ws, "thread/read", "result", json!({"thread":thread(status)})).await;
        assert_eq!(read, json!({"threadId":"a","includeTurns":false}));
        if let Some((id, status)) = turn {
            let list = answer(ws, "thread/turns/list", "result", json!({"data":[{"id":id,"status":status}]})).await;
            assert_eq!(list, json!({"threadId":"a","limit":1,"sortDirection":"desc","itemsView":"notLoaded"}));
        }
    }

    async fn run(c: &mut Client, roster: &Roster, command: Command, age: Duration) -> Option<Outcome> {
        let (controls, mut rx) = channel();
        let reply = controls.request(command).unwrap();
        let mut req = rx.recv().await.unwrap();
        req.queued -= age;
        execute(c, roster, req).await.unwrap();
        reply.await.ok()
    }

    // The fake owner asserts every request, so any write that was not
    // re-validated, or any request after a refusal, fails the test.
    #[tokio::test]
    async fn writes_only_to_the_exact_revalidated_turn() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("owner.sock");
        let listener = tokio::net::UnixListener::bind(&path).unwrap();
        let server = async {
            let mut ws = accept_async(listener.accept().await.unwrap().0).await.unwrap();
            answer(&mut ws, "initialize", "result", json!({})).await;
            ws.next().await.unwrap().unwrap();
            let idle = || json!({"type":"idle"});
            let busy = || json!({"type":"active","activeFlags":[]});
            look(&mut ws, idle(), Some(("t1", "completed"))).await;
            look(&mut ws, idle(), Some(("t1", "completed"))).await;
            let start = answer(&mut ws, "turn/start", "result", json!({"turn":{"id":"t2"}})).await;
            assert_eq!(start, json!({"threadId":"a","input":[{"type":"text","text":"hi"}]}));
            look(&mut ws, idle(), Some(("t2", "completed"))).await;
            look(&mut ws, busy(), Some(("t3", "inProgress"))).await;
            let stop = answer(&mut ws, "turn/interrupt", "result", json!({"ok":true})).await;
            assert_eq!(stop, json!({"threadId":"a","turnId":"t3"}));
            look(&mut ws, busy(), Some(("t3", "inProgress"))).await;
            let steer = answer(&mut ws, "turn/steer", "error", json!({"code":-32600,"message":"no"})).await;
            assert_eq!(steer["expectedTurnId"], "t3");
            look(&mut ws, json!({"type":"active","activeFlags":["waitingOnApproval"]}), None).await;
            for _ in 0..2 {
                look(&mut ws, busy(), Some(("t3", "inProgress"))).await; // stale steer and interrupt
            }
            for id in ["wrong", "t3"] {
                look(&mut ws, busy(), Some(("t3", "inProgress"))).await;
                let params = answer(&mut ws, "turn/steer", "result", json!({"turnId":id})).await;
                assert_eq!(
                    params,
                    json!({"threadId":"a","expectedTurnId":"t3","input":[{"type":"text","text":"more"}]})
                );
            }
            look(&mut ws, busy(), Some(("t3", "inProgress"))).await;
            answer(&mut ws, "turn/interrupt", "result", json!({})).await;
            look(&mut ws, busy(), Some(("t3", "inProgress"))).await;
            let name = answer(&mut ws, "thread/name/set", "result", json!({})).await;
            assert_eq!(name, json!({"threadId":"a","name":"New name"}));
            // Simulate the owner disappearing after reading a write, before acknowledging it.
            look(&mut ws, busy(), Some(("t3", "inProgress"))).await;
            let frame = ws.next().await.unwrap().unwrap();
            assert_eq!(serde_json::from_str::<Value>(frame.to_text().unwrap()).unwrap()["method"], "turn/steer");
        };
        let client = async {
            let mut c = Client::connect(&path).await.unwrap();
            let mut row = super::super::metadata(&thread(json!({"type":"idle"})), "a").unwrap();
            row.direct = true;
            let mut roster = Roster::from([("a".to_owned(), row)]);
            let now = Duration::ZERO;
            let prepare = || Command::Prepare { id: "a".into(), working: false };
            let stale = run(&mut c, &roster, prepare(), QUEUED + Duration::from_secs(1)).await;
            assert_eq!(stale, Some(Outcome::Refused));
            let (controls, mut rx) = channel();
            drop(controls.request(prepare()));
            execute(&mut c, &roster, rx.recv().await.unwrap()).await.unwrap();
            let t1 = Target { id: "a".into(), turn: "t1".into(), working: false };
            assert_eq!(run(&mut c, &roster, prepare(), now).await, Some(Outcome::Ready(t1.clone())));
            assert_eq!(run(&mut c, &roster, Command::Send(t1.clone(), "hi".into()), now).await, Some(Outcome::Sent));
            assert!(c.dirty.contains("a"));
            assert_eq!(run(&mut c, &roster, prepare(), now).await, Some(Outcome::Refused), "dirty");
            c.dirty.clear();
            let send = |t: &Target, s: String| Command::Send(t.clone(), s);
            assert_eq!(run(&mut c, &roster, send(&t1, "x".repeat(MAX_TEXT + 1)), now).await, Some(Outcome::Refused));
            assert_eq!(
                run(&mut c, &roster, send(&t1, "again".into()), now).await,
                Some(Outcome::Refused),
                "turn moved"
            );
            roster.get_mut("a").unwrap().activity = Activity::Working;
            let t3 = Target { id: "a".into(), turn: "t3".into(), working: true };
            assert_eq!(run(&mut c, &roster, Command::Interrupt(t3.clone()), now).await, Some(Outcome::Unknown));
            c.dirty.clear();
            assert_eq!(run(&mut c, &roster, send(&t3, "steer".into()), now).await, Some(Outcome::Refused));
            c.dirty.clear();
            assert_eq!(
                run(&mut c, &roster, Command::Interrupt(t3.clone()), now).await,
                Some(Outcome::Refused),
                "approval"
            );
            let previous = Target { turn: "t2".into(), ..t3.clone() };
            for cmd in [send(&previous, "stale".into()), Command::Interrupt(previous)] {
                assert_eq!(run(&mut c, &roster, cmd, now).await, Some(Outcome::Refused));
            }
            for outcome in [Outcome::Unknown, Outcome::Sent] {
                assert_eq!(run(&mut c, &roster, send(&t3, "more".into()), now).await, Some(outcome));
                c.dirty.clear();
            }
            assert_eq!(run(&mut c, &roster, Command::Interrupt(t3.clone()), now).await, Some(Outcome::Interrupted));
            c.dirty.clear();
            let long = "x".repeat(MAX_NAME + 1);
            for bad in [" ", "a\nb", "a\tb", "\x1b[31mred", "a\u{9b}b", long.as_str()] {
                let cmd = Command::Rename(t3.clone(), bad.into());
                assert_eq!(run(&mut c, &roster, cmd, now).await, Some(Outcome::Refused), "{bad:?}");
            }
            let rename = Command::Rename(t3.clone(), "  New name \n".into());
            assert_eq!(run(&mut c, &roster, rename, now).await, Some(Outcome::Renamed));
            assert!(c.dirty.contains("a"));
            c.dirty.clear();
            let reply = controls.request(send(&t3, "once".into())).unwrap();
            assert!(execute(&mut c, &roster, rx.recv().await.unwrap()).await.is_err());
            assert!(reply.await.is_err() && rx.is_empty());
        };
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(server, client) }).await.unwrap();
    }
}
