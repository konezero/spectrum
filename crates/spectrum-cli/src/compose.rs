//! Calls that stand for several ordinary calls, so a client needs fewer round trips:
//!
//! - `target_attach` with `title_contains` (instead of `target_ref`) finds the window,
//!   with `interact` also starts an interaction and focuses the window, and with `image`
//!   also returns the masked window image.
//! - `interaction_batch` with `finish` ends the interaction after a completed batch.
//!
//! This sits between stdio and the request loop. It only rewrites such a call into the
//! existing calls and joins their replies: every step is an ordinary request with the
//! ordinary scope, input opt-in, tool selection and lease checks. Anything else passes
//! through untouched.

use std::collections::HashMap;
use std::io::Write;
use std::sync::mpsc;
use std::time::Duration;

use serde_json::{Value, json};

const ID_PREFIX: &str = "spectrum-compose:";
const BUSY_RETRIES: u32 = 10;
const BUSY_DELAY: Duration = Duration::from_millis(300);

#[derive(Debug, PartialEq)]
enum Out {
    Server(Value),
    ServerAfter(Value, Duration),
    Client(Value),
}

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    List,
    Attach,
    Start,
    Focus,
    Image,
    Batch,
    Finish,
}

struct Job {
    client_id: Value,
    meta: Value,
    stage: Stage,
    /// The request in flight, kept for a retry after `busy`.
    request: Value,
    retries: u32,
    /// Arguments of the client's call without the composing fields.
    args: Value,
    interact: bool,
    image: bool,
    /// The reply the joined answer is built on, and what was added to it.
    base: Value,
    summary: Value,
    extra: Vec<Value>,
}

#[derive(Default)]
struct Composer {
    jobs: HashMap<String, Job>,
    next: u64,
}

fn reply_text(reply: &Value) -> &str {
    reply["result"]["content"][0]["text"].as_str().unwrap_or("")
}

fn reply_error(reply: &Value) -> Option<String> {
    if let Some(error) = reply.get("error") {
        return Some(error["message"].as_str().unwrap_or("error").to_owned());
    }
    (reply["result"]["isError"] == true).then(|| reply_text(reply).to_owned())
}

fn reply_json(reply: &Value) -> Value {
    serde_json::from_str(reply_text(reply)).unwrap_or(Value::Null)
}

impl Composer {
    fn request(&mut self, job: &mut Job, stage: Stage, tool: &str, arguments: Value) -> Out {
        self.next += 1;
        let id = format!("{ID_PREFIX}{}", self.next);
        let mut params = json!({"name":tool,"arguments":arguments});
        if !job.meta.is_null() {
            params["_meta"] = job.meta.clone();
        }
        job.stage = stage;
        job.retries = 0;
        job.request = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":params});
        Out::Server(job.request.clone())
    }

    fn client(&mut self, message: Value) -> Vec<Out> {
        if message["method"] == "notifications/cancelled" {
            return self.cancel(message);
        }
        if message["method"] != "tools/call" || message["jsonrpc"] != "2.0" {
            return vec![Out::Server(message)];
        }
        let Some(client_id) = message.get("id").cloned() else {
            return vec![Out::Server(message)];
        };
        let Some(mut args) = message["params"]["arguments"].as_object().cloned() else {
            return vec![Out::Server(message)];
        };
        let mut job = Job {
            client_id,
            meta: message["params"]["_meta"].clone(),
            stage: Stage::Attach,
            request: Value::Null,
            retries: 0,
            args: Value::Null,
            interact: false,
            image: false,
            base: Value::Null,
            summary: Value::Null,
            extra: Vec::new(),
        };
        let out = match message["params"]["name"].as_str() {
            Some("target_attach")
                if ["title_contains", "interact", "image"]
                    .iter()
                    .any(|key| args.contains_key(*key)) =>
            {
                job.interact = args.remove("interact") == Some(Value::Bool(true));
                job.image = args.remove("image") == Some(Value::Bool(true));
                let title = args.remove("title_contains");
                let has_ref = args.contains_key("target_ref");
                job.args = Value::Object(args);
                match title {
                    Some(title) if !has_ref => {
                        let list = json!({"title_contains":title,"limit":100});
                        self.request(&mut job, Stage::List, "target_list", list)
                    }
                    Some(_) => {
                        return vec![Out::Client(failure(
                            &job,
                            "invalid_argument: give target_ref or title_contains, not both",
                        ))];
                    }
                    None => {
                        let attach = job.args.clone();
                        self.request(&mut job, Stage::Attach, "target_attach", attach)
                    }
                }
            }
            Some("interaction_batch") if args.contains_key("finish") => {
                let finish = args.remove("finish") == Some(Value::Bool(true));
                let args = Value::Object(args);
                if !finish {
                    let mut plain = message;
                    plain["params"]["arguments"] = args;
                    return vec![Out::Server(plain)];
                }
                job.args = args.clone();
                self.request(&mut job, Stage::Batch, "interaction_batch", args)
            }
            _ => return vec![Out::Server(message)],
        };
        self.jobs.insert(job.client_id.to_string(), job);
        vec![out]
    }

    fn cancel(&mut self, mut message: Value) -> Vec<Out> {
        let Some(job) = self
            .jobs
            .remove(&message["params"]["requestId"].to_string())
        else {
            return vec![Out::Server(message)];
        };
        message["params"]["requestId"] = job.request["id"].clone();
        let mut out = vec![Out::Server(message)];
        // An interaction this call opened would otherwise stay open unknown to the client.
        if job.summary["interaction"].is_u64() {
            self.next += 1;
            out.push(Out::Server(json!({
                "jsonrpc":"2.0","id":format!("{ID_PREFIX}{}", self.next),"method":"tools/call",
                "params":{"name":"interaction_cancel","arguments":{
                    "interaction":job.summary["interaction"],
                    "target_session":job.summary["target_session"]}}
            })));
        }
        out
    }

    fn server(&mut self, reply: Value) -> Vec<Out> {
        let Some(key) = self
            .jobs
            .iter()
            .find(|(_, job)| job.request["id"] == reply["id"])
            .map(|(key, _)| key.clone())
        else {
            return Vec::new();
        };
        let mut job = self.jobs.remove(&key).expect("key was just found");
        let error = reply_error(&reply);
        if let Some(error) = &error
            && error.starts_with("busy")
            && job.stage != Stage::Batch
            && job.retries < BUSY_RETRIES
        {
            job.retries += 1;
            let request = job.request.clone();
            self.jobs.insert(key, job);
            return vec![Out::ServerAfter(request, BUSY_DELAY)];
        }
        let out = self.advance(&mut job, reply, error);
        if matches!(out, Out::Server(_)) {
            self.jobs.insert(key, job);
        }
        vec![out]
    }

    fn advance(&mut self, job: &mut Job, reply: Value, error: Option<String>) -> Out {
        match job.stage {
            Stage::List => {
                if let Some(error) = error {
                    return Out::Client(failure(job, &error));
                }
                let listed = reply_json(&reply);
                match unique_window(&listed) {
                    Ok(target_ref) => {
                        let mut attach = job.args.clone();
                        attach["target_ref"] = target_ref;
                        self.request(job, Stage::Attach, "target_attach", attach)
                    }
                    Err(why) => Out::Client(failure(job, &why)),
                }
            }
            Stage::Attach => {
                if error.is_some() {
                    return Out::Client(with_id(reply, &job.client_id));
                }
                job.summary = reply_json(&reply);
                if !job.summary.is_object() {
                    return Out::Client(with_id(reply, &job.client_id));
                }
                job.base = reply;
                if job.interact {
                    let args = json!({"target_session":job.summary["target_session"]});
                    self.request(job, Stage::Start, "interaction_start", args)
                } else {
                    self.image_or_done(job)
                }
            }
            Stage::Start => {
                if let Some(error) = error {
                    job.summary["interaction_error"] = json!(error);
                    return self.image_or_done(job);
                }
                let started = reply_json(&reply);
                job.summary["interaction"] = started["interaction"].clone();
                job.summary["generation"] = started["generation"].clone();
                let args = json!({
                    "interaction":started["interaction"],
                    "generation":started["generation"],
                    "target_session":job.summary["target_session"],
                });
                self.request(job, Stage::Focus, "focus", args)
            }
            Stage::Focus => {
                job.summary["focus"] = match error {
                    Some(error) => json!(error),
                    None => json!("sent"),
                };
                self.image_or_done(job)
            }
            Stage::Image => {
                match error {
                    Some(error) => job.summary["image_error"] = json!(error),
                    None => {
                        if let Some(content) = reply["result"]["content"].as_array() {
                            job.extra = content.clone();
                        }
                    }
                }
                Out::Client(joined(job))
            }
            Stage::Batch => {
                let summary = reply_json(&reply);
                if error.is_some() || !summary.is_object() {
                    return Out::Client(with_id(reply, &job.client_id));
                }
                job.base = reply;
                job.summary = summary;
                if job.summary["status"] == "completed" && job.summary["replayed"] != true {
                    let mut args = json!({"interaction":job.args["interaction"]});
                    if !job.args["target_session"].is_null() {
                        args["target_session"] = job.args["target_session"].clone();
                    }
                    let out = self.request(job, Stage::Finish, "interaction_finish", args);
                    // The interaction belongs to the client; a cancel here must not end it.
                    out
                } else {
                    job.summary["interaction_finished"] = json!(false);
                    Out::Client(rewritten(job))
                }
            }
            Stage::Finish => {
                job.summary["interaction_finished"] = json!(error.is_none());
                if let Some(error) = error {
                    job.summary["finish_error"] = json!(error);
                }
                Out::Client(rewritten(job))
            }
        }
    }

    fn image_or_done(&mut self, job: &mut Job) -> Out {
        if job.image {
            let args = json!({"target_session":job.summary["target_session"]});
            self.request(job, Stage::Image, "image", args)
        } else {
            Out::Client(joined(job))
        }
    }
}

fn unique_window(listed: &Value) -> Result<Value, String> {
    let windows = listed["windows"]
        .as_array()
        .ok_or("unsupported: target_list returned no window list")?;
    if listed["truncated"] == true
        || listed["title_filter_incomplete"] == true
        || !listed["next_cursor"].is_null()
    {
        return Err("invalid_argument: the window list for this title is incomplete, so a match cannot be called unique; use target_list and pass target_ref".into());
    }
    match windows.as_slice() {
        [window] => Ok(window["target_ref"].clone()),
        [] => Err(
            "stale_reference: no listed window title contains that text; check target_list".into(),
        ),
        several => {
            let candidates: Vec<Value> = several
                .iter()
                .take(10)
                .map(|w| json!({"target_ref":w["target_ref"],"title":w["title"],"process":w["process"]}))
                .collect();
            Err(format!(
                "invalid_argument: {} windows match that title; pass the target_ref of one: {}",
                several.len(),
                Value::Array(candidates)
            ))
        }
    }
}

fn with_id(mut reply: Value, id: &Value) -> Value {
    reply["id"] = id.clone();
    reply
}

fn failure(job: &Job, error: &str) -> Value {
    let mut result = json!({"isError":true,"content":[{"type":"text","text":error}]});
    if job
        .meta
        .get("io.modelcontextprotocol/protocolVersion")
        .is_some()
    {
        result["resultType"] = json!("complete");
    }
    json!({"jsonrpc":"2.0","id":job.client_id,"result":result})
}

/// The attach reply with the summary extended and the image blocks appended.
fn joined(job: &mut Job) -> Value {
    let mut reply = with_id(job.base.take(), &job.client_id);
    let mut content = vec![json!({"type":"text","text":job.summary.to_string()})];
    content.append(&mut job.extra);
    reply["result"]["content"] = Value::Array(content);
    reply
}

/// The batch reply with only its summary replaced; its image blocks stay.
fn rewritten(job: &mut Job) -> Value {
    let mut reply = with_id(job.base.take(), &job.client_id);
    reply["result"]["content"][0]["text"] = json!(job.summary.to_string());
    reply
}

enum Event {
    Client(Result<Option<Vec<u8>>, String>),
    Server(Value),
}

/// Starts the composing layer. `read` returns the client's next line; `forward` hands a
/// line (or end of input) to the request loop and returns false once the loop is gone.
/// The returned writer is the server's output.
pub(crate) fn start(
    mut read: impl FnMut() -> Result<Option<Vec<u8>>, String> + Send + 'static,
    mut forward: impl FnMut(Result<Option<Vec<u8>>, String>) -> bool + Send + 'static,
) -> Box<dyn Write + Send> {
    let (events, inbox) = mpsc::channel();
    let from_stdin = events.clone();
    std::thread::spawn(move || {
        loop {
            let next = read();
            let done = !matches!(next, Ok(Some(_)));
            if from_stdin.send(Event::Client(next)).is_err() || done {
                break;
            }
        }
    });
    std::thread::spawn(move || {
        let mut composer = Composer::default();
        // End of input waits until the composed calls in flight have been answered.
        let mut end: Option<Result<Option<Vec<u8>>, String>> = None;
        loop {
            if composer.jobs.is_empty()
                && let Some(end) = end.take()
            {
                forward(end);
                return;
            }
            let Ok(event) = inbox.recv() else { return };
            let outs = match event {
                Event::Client(Ok(Some(line))) => match serde_json::from_slice::<Value>(&line) {
                    Ok(message) => composer.client(message),
                    Err(_) => {
                        if !forward(Ok(Some(line))) {
                            return;
                        }
                        continue;
                    }
                },
                Event::Client(last) => {
                    end = Some(last);
                    continue;
                }
                Event::Server(reply) => composer.server(reply),
            };
            for out in outs {
                let request = match out {
                    Out::Client(reply) => {
                        let mut stdout = std::io::stdout().lock();
                        let _ = writeln!(stdout, "{reply}").and_then(|()| stdout.flush());
                        continue;
                    }
                    Out::ServerAfter(request, delay) => {
                        std::thread::sleep(delay);
                        request
                    }
                    Out::Server(request) => request,
                };
                if !forward(Ok(Some(request.to_string().into_bytes()))) {
                    return;
                }
            }
        }
    });
    Box::new(ServerOutput {
        events,
        line: Vec::new(),
    })
}

/// Passes the server's reply lines to stdout, except replies to composed steps.
struct ServerOutput {
    events: mpsc::Sender<Event>,
    line: Vec<u8>,
}

fn internal_reply(line: &[u8]) -> Option<Value> {
    let head = &line[..line.len().min(96)];
    if !head
        .windows(ID_PREFIX.len())
        .any(|w| w == ID_PREFIX.as_bytes())
    {
        return None;
    }
    let reply: Value = serde_json::from_slice(line).ok()?;
    reply["id"]
        .as_str()?
        .starts_with(ID_PREFIX)
        .then_some(reply)
}

impl Write for ServerOutput {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.line.extend_from_slice(bytes);
        while let Some(end) = self.line.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.line.drain(..=end).collect();
            if let Some(reply) = internal_reply(&line) {
                let _ = self.events.send(Event::Server(reply));
            } else {
                let mut stdout = std::io::stdout().lock();
                stdout.write_all(&line)?;
                stdout.flush()?;
            }
        }
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        std::io::stdout().flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(tool: &str, arguments: Value) -> Value {
        json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":tool,"arguments":arguments}})
    }

    /// The single request sent to the server, as (tool, arguments, id).
    fn sent(outs: &[Out]) -> (String, Value, Value) {
        match outs {
            [Out::Server(m)] | [Out::ServerAfter(m, _)] => (
                m["params"]["name"].as_str().unwrap().to_owned(),
                m["params"]["arguments"].clone(),
                m["id"].clone(),
            ),
            other => panic!("expected one request, got {other:?}"),
        }
    }

    fn ok(id: &Value, body: Value) -> Value {
        json!({"jsonrpc":"2.0","id":id,"result":{"content":[{"type":"text","text":body.to_string()}]}})
    }

    fn err(id: &Value, text: &str) -> Value {
        json!({"jsonrpc":"2.0","id":id,"result":{"isError":true,"content":[{"type":"text","text":text}]}})
    }

    fn answer(outs: &[Out]) -> &Value {
        match outs {
            [Out::Client(reply)] => reply,
            other => panic!("expected an answer, got {other:?}"),
        }
    }

    #[test]
    fn ordinary_calls_pass_through() {
        let mut c = Composer::default();
        for message in [
            call("target_attach", json!({"target_ref":"window:1"})),
            call("interaction_batch", json!({"batch_id":"a"})),
            call("image", json!({})),
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}),
        ] {
            assert_eq!(c.client(message.clone()), [Out::Server(message)]);
        }
        assert!(c.jobs.is_empty());
    }

    #[test]
    fn attach_by_title_with_interaction_and_image() {
        let mut c = Composer::default();
        let (tool, args, id) = sent(&c.client(call(
            "target_attach",
            json!({"title_contains":"Notepad","interact":true,"image":true}),
        )));
        assert_eq!(tool, "target_list");
        assert_eq!(args, json!({"title_contains":"Notepad","limit":100}));
        let (tool, args, id) =
            sent(&c.server(ok(&id, json!({"windows":[{"target_ref":"window:3"}]}))));
        assert_eq!(tool, "target_attach");
        assert_eq!(args, json!({"target_ref":"window:3"}));
        let (tool, args, id) = sent(&c.server(ok(&id, json!({"target_session":"s:2"}))));
        assert_eq!(tool, "interaction_start");
        assert_eq!(args, json!({"target_session":"s:2"}));
        let (tool, args, id) = sent(&c.server(ok(&id, json!({"interaction":4,"generation":1}))));
        assert_eq!(tool, "focus");
        assert_eq!(
            args,
            json!({"interaction":4,"generation":1,"target_session":"s:2"})
        );
        let (tool, _, id) = sent(&c.server(ok(&id, json!({"delivery":"sent"}))));
        assert_eq!(tool, "image");
        let outs = c.server(json!({"jsonrpc":"2.0","id":id,"result":{"content":[
            {"type":"text","text":"{\"frame\":9}"},
            {"type":"image","data":"AA==","mimeType":"image/png"}]}}));
        let reply = answer(&outs);
        assert_eq!(reply["id"], 7);
        let content = reply["result"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 3);
        assert_eq!(
            serde_json::from_str::<Value>(content[0]["text"].as_str().unwrap()).unwrap(),
            json!({"target_session":"s:2","interaction":4,"generation":1,"focus":"sent"})
        );
        assert_eq!(content[2]["type"], "image");
        assert!(c.jobs.is_empty());
    }

    #[test]
    fn a_title_that_is_not_unique_attaches_nothing() {
        for (listed, expected) in [
            (json!({"windows":[]}), "no listed window"),
            (
                json!({"windows":[{"target_ref":"window:1"},{"target_ref":"window:2"}]}),
                "2 windows match",
            ),
            (
                json!({"windows":[{"target_ref":"window:1"}],"next_cursor":"x"}),
                "incomplete",
            ),
            (
                json!({"windows":[{"target_ref":"window:1"}],"title_filter_incomplete":true}),
                "incomplete",
            ),
        ] {
            let mut c = Composer::default();
            let (_, _, id) = sent(&c.client(call("target_attach", json!({"title_contains":"a"}))));
            let outs = c.server(ok(&id, listed));
            let reply = answer(&outs);
            assert_eq!(reply["result"]["isError"], true);
            assert!(reply_text(reply).contains(expected), "{reply}");
            assert!(c.jobs.is_empty());
        }
    }

    #[test]
    fn a_refused_step_is_reported_and_the_attachment_is_kept() {
        let mut c = Composer::default();
        let (_, _, id) = sent(&c.client(call(
            "target_attach",
            json!({"target_ref":"window:1","interact":true}),
        )));
        let (_, _, id) = sent(&c.server(ok(&id, json!({"target_session":"s:2"}))));
        let outs = c.server(err(&id, "permission_denied: input is off"));
        let summary = reply_json(answer(&outs));
        assert_eq!(summary["target_session"], "s:2");
        assert_eq!(
            summary["interaction_error"],
            "permission_denied: input is off"
        );
    }

    #[test]
    fn a_refused_focus_still_returns_the_interaction() {
        let mut c = Composer::default();
        let (_, _, id) = sent(&c.client(call(
            "target_attach",
            json!({"target_ref":"window:1","interact":true}),
        )));
        let (_, _, id) = sent(&c.server(ok(&id, json!({"target_session":"s:2"}))));
        let (_, _, id) = sent(&c.server(ok(&id, json!({"interaction":4,"generation":1}))));
        let outs = c.server(err(&id, "focus_refused"));
        let summary = reply_json(answer(&outs));
        assert_eq!(summary["interaction"], 4);
        assert_eq!(summary["focus"], "focus_refused");
    }

    #[test]
    fn busy_is_retried_a_bounded_number_of_times() {
        let mut c = Composer::default();
        let (_, _, id) = sent(&c.client(call(
            "target_attach",
            json!({"target_ref":"window:1","image":true}),
        )));
        for _ in 0..BUSY_RETRIES {
            let outs = c.server(err(&id, "busy: later"));
            assert!(matches!(outs.as_slice(), [Out::ServerAfter(m, _)] if m["id"] == id));
        }
        let outs = c.server(err(&id, "busy: later"));
        assert_eq!(reply_text(answer(&outs)), "busy: later");
    }

    fn batch(finish: bool) -> Value {
        call(
            "interaction_batch",
            json!({"batch_id":"a","interaction":4,"generation":1,"steps":[],"target_session":"s:2","finish":finish}),
        )
    }

    #[test]
    fn a_completed_batch_is_finished() {
        let mut c = Composer::default();
        let (tool, args, id) = sent(&c.client(batch(true)));
        assert_eq!(tool, "interaction_batch");
        assert!(args.get("finish").is_none());
        let (tool, args, id) = sent(&c.server(
            json!({"jsonrpc":"2.0","id":id,"result":{"content":[
            {"type":"text","text":"{\"status\":\"completed\"}"},
            {"type":"image","data":"AA==","mimeType":"image/png"}]}}),
        ));
        assert_eq!(tool, "interaction_finish");
        assert_eq!(args, json!({"interaction":4,"target_session":"s:2"}));
        let outs = c.server(ok(&id, json!({"status":"finished"})));
        let reply = answer(&outs);
        assert_eq!(reply["id"], 7);
        assert_eq!(reply_json(reply)["interaction_finished"], true);
        assert_eq!(reply["result"]["content"][1]["type"], "image");
    }

    #[test]
    fn a_stopped_batch_leaves_the_interaction_open() {
        let mut c = Composer::default();
        let (_, _, id) = sent(&c.client(batch(true)));
        let outs = c.server(ok(&id, json!({"status":"stopped"})));
        assert_eq!(reply_json(answer(&outs))["interaction_finished"], false);
    }

    #[test]
    fn finish_false_is_an_ordinary_batch() {
        let mut c = Composer::default();
        let (tool, args, id) = sent(&c.client(batch(false)));
        assert_eq!((tool.as_str(), id), ("interaction_batch", json!(7)));
        assert!(args.get("finish").is_none());
        assert!(c.jobs.is_empty());
    }

    #[test]
    fn cancelling_cancels_the_step_in_flight_and_the_interaction_it_opened() {
        let mut c = Composer::default();
        let (_, _, id) = sent(&c.client(call(
            "target_attach",
            json!({"target_ref":"window:1","interact":true}),
        )));
        let (_, _, id) = sent(&c.server(ok(&id, json!({"target_session":"s:2"}))));
        let (_, _, focus) = sent(&c.server(ok(&id, json!({"interaction":4,"generation":1}))));
        let outs = c.client(
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7}}),
        );
        let [Out::Server(cancel), Out::Server(release)] = outs.as_slice() else {
            panic!("{outs:?}");
        };
        assert_eq!(cancel["params"]["requestId"], focus);
        assert_eq!(release["params"]["name"], "interaction_cancel");
        assert_eq!(release["params"]["arguments"]["interaction"], 4);
        assert!(c.jobs.is_empty());
    }

    #[test]
    fn only_replies_to_composed_steps_are_held_back() {
        let own = br#"{"id":"spectrum-compose:3","jsonrpc":"2.0","result":{}}"#;
        assert!(internal_reply(own).is_some());
        let other = br#"{"id":3,"jsonrpc":"2.0","result":{"t":"spectrum-compose:3"}}"#;
        assert!(internal_reply(other).is_none());
    }
}
