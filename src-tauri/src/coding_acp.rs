use crate::error::{err, Result};
use crate::redact::redact;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};

const MAX_LINE: u64 = 1024 * 1024;
const START_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) struct Prompt<'a> {
    pub program: &'a str,
    pub args: &'a [String],
    pub cwd: &'a Path,
    pub text: &'a str,
    pub model: Option<&'a str>,
    pub effort: Option<&'a str>,
    pub envs: &'a [(&'a str, &'a str)],
    pub mcp_servers: &'a [Value],
    pub auto_approve: bool,
}

pub(crate) struct Events<'a> {
    pub stop: &'a dyn Fn() -> bool,
    pub activity: &'a dyn Fn(),
    pub text: &'a mut dyn FnMut(&str),
    pub permission: &'a dyn Fn(&Value) -> Option<Receiver<bool>>,
}

pub(crate) fn run(
    prompt: Prompt<'_>,
    events: Events<'_>,
) -> Result<(i32, String)> {
    // Rust invokes Windows batch shims with its own argument escaping.
    let mut command = Command::new(prompt.program);
    command
        .args(prompt.args)
        .current_dir(prompt.cwd)
        .envs(prompt.envs.iter().copied().filter(|(_, value)| !value.is_empty()))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let mut child = command
        .spawn()
        .map_err(|error| err(format!("Could not start ACP agent: {error}")))?;
    let mut stdin = child.stdin.take().expect("piped ACP input");
    let stdout = child.stdout.take().expect("piped ACP output");
    let stderr = child.stderr.take().expect("piped ACP error output");
    let (send, outbound) = mpsc::sync_channel::<Value>(16);
    let (incoming, recv) = mpsc::sync_channel(32);
    let write_errors = incoming.clone();
    std::thread::spawn(move || {
        for mut line in outbound.iter().map(|message| message.to_string()) {
            line.push('\n');
            if let Err(error) = stdin.write_all(line.as_bytes()) {
                let _ =
                    write_errors.send(Err(err(format!("Could not write to ACP agent: {error}"))));
                break;
            }
        }
    });
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        loop {
            let mut line = Vec::new();
            let message = match reader.by_ref().take(MAX_LINE + 1).read_until(b'\n', &mut line) {
                Ok(0) => Err(err("ACP agent exited before replying. Check its executable, ACP arguments, and sign-in.")),
                Ok(size) if size as u64 > MAX_LINE => Err(err("ACP agent sent a message larger than 1 MB.")),
                Ok(_) if line.iter().all(u8::is_ascii_whitespace) => continue,
                Ok(_) => serde_json::from_slice::<Value>(&line).map_err(|_| err("ACP agent wrote non-JSON output. Check that its command starts ACP over stdio.")),
                Err(error) => Err(err(format!("Could not read ACP agent: {error}"))),
            };
            let failed = message.is_err();
            if incoming.send(message).is_err() || failed {
                break;
            }
        }
    });
    let diagnostics = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let stderr_tail = diagnostics.clone();
    std::thread::spawn(move || {
        let mut stderr = stderr;
        let mut buffer = [0; 2048];
        while let Ok(size @ 1..) = stderr.read(&mut buffer) {
            let mut tail = stderr_tail
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            tail.clear();
            tail.extend_from_slice(&buffer[..size]);
        }
    });

    let result = prompt_session(&mut Session::new(send, recv), &prompt, events);
    let shutdown = Instant::now() + Duration::from_millis(250);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < shutdown => std::thread::sleep(Duration::from_millis(20)),
            _ => {
                crate::util::stop_child(&mut child);
                break;
            }
        }
    }
    result.map_err(|error| {
        let tail = diagnostics
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let detail = redact(String::from_utf8_lossy(&tail).trim());
        if detail.is_empty() {
            error
        } else {
            err(format!("{}\n{}", error.0, detail))
        }
    })
}

struct Session {
    send: SyncSender<Value>,
    recv: Receiver<Result<Value>>,
    next_id: u64,
    id: String,
    denied_permission: bool,
}

impl Session {
    fn new(send: SyncSender<Value>, recv: Receiver<Result<Value>>) -> Self {
        Self {
            send,
            recv,
            next_id: 0,
            id: String::new(),
            denied_permission: false,
        }
    }

    fn send(&self, message: Value) -> Result<()> {
        self.send
            .try_send(message)
            .map_err(|_| err("ACP agent stopped accepting messages."))
    }

    fn request(
        &mut self,
        method: &str,
        params: Value,
        deadline: Option<Instant>,
        auto_approve: bool,
        events: &mut Events<'_>,
    ) -> Result<Value> {
        if (events.stop)() {
            return Err(err("ACP run cancelled."));
        }
        self.next_id += 1;
        let id = self.next_id;
        self.send(json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))?;
        let mut cancel_deadline = None;
        let mut pending = VecDeque::<(Value, Receiver<bool>)>::new();
        let mut tool_calls = HashMap::<String, Value>::new();
        let is_prompt = method == "session/prompt";
        loop {
            let timed_out = deadline.is_some_and(|until| Instant::now() >= until);
            if cancel_deadline.is_none() && ((events.stop)() || timed_out) {
                if !is_prompt {
                    return Err(err(format!("ACP {method} stopped before the agent replied. Check its sign-in and ACP support.")));
                }
                let _ = self.send(json!({"jsonrpc": "2.0", "method": "session/cancel", "params": {"sessionId": self.id}}));
                cancel_deadline = Some(Instant::now() + Duration::from_secs(1));
            }
            if cancel_deadline.is_some_and(|until| Instant::now() >= until) {
                return Err(err("ACP agent did not acknowledge cancellation."));
            }
            while let Some((request, decision)) = pending.front() {
                let decision = if cancel_deadline.is_some() {
                    None
                } else {
                    match decision.try_recv() {
                        Ok(allow) => Some(allow),
                        Err(mpsc::TryRecvError::Empty) => break,
                        Err(mpsc::TryRecvError::Disconnected) => None,
                    }
                };
                (events.activity)();
                self.reply_permission(request, decision)?;
                pending.pop_front();
            }
            let message = match self.recv.recv_timeout(Duration::from_millis(30)) {
                Ok(message) => message?,
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => {
                    return Err(err("ACP agent disconnected before replying."))
                }
            };
            if message["jsonrpc"] != "2.0" {
                return Err(err("ACP agent sent an invalid JSON-RPC message."));
            }
            let params = &message["params"];
            let matches_session = !self.id.is_empty() && params["sessionId"] == self.id;
            match message["method"].as_str() {
                Some("session/update") if is_prompt && matches_session => {
                    (events.activity)();
                    let update = &params["update"];
                    if let Some(call_id) = update["toolCallId"].as_str() {
                        if matches!(update["status"].as_str(), Some("completed" | "failed")) {
                            tool_calls.remove(call_id);
                        } else if tool_calls.contains_key(call_id) || tool_calls.len() < 32 {
                            let saved = tool_calls.entry(call_id.into()).or_insert_with(|| json!({}));
                            for key in ["title", "name", "kind", "rawInput", "locations"] {
                                if !update[key].is_null() {
                                    saved[key] = update[key].clone();
                                }
                            }
                        }
                    }
                    if update["sessionUpdate"] == "agent_message_chunk"
                        && update["content"]["type"] == "text"
                    {
                        if let Some(text) = update["content"]["text"].as_str() {
                            (events.text)(text);
                        }
                    }
                }
                Some("session/request_permission") if !message["id"].is_null() => {
                    if is_prompt && matches_session && cancel_deadline.is_none() {
                        (events.activity)();
                        if auto_approve {
                            self.reply_permission(&message, Some(true))?;
                            continue;
                        }
                        let mut tool = params["toolCall"].clone();
                        if let Some(saved) = tool["toolCallId"].as_str().and_then(|id| tool_calls.get(id)) {
                            for key in ["title", "name", "kind", "rawInput", "locations"] {
                                if tool[key].is_null() && !saved[key].is_null() {
                                    tool[key] = saved[key].clone();
                                }
                            }
                        }
                        if pending.len() < 16 && permission_option(params, "allow_once").is_some() {
                            if let Some(decision) = (events.permission)(&tool) {
                                pending.push_back((message, decision));
                                continue;
                            }
                        }
                    }
                    self.reply_permission(&message, None)?;
                }
                Some(_) if !message["id"].is_null() => {
                    self.send(json!({"jsonrpc": "2.0", "id": message["id"], "error": {"code": -32601, "message": "Client method not supported"}}))?;
                }
                None if message["id"] == id => {
                    if cancel_deadline.is_none() {
                        (events.activity)();
                    }
                    if let Some(reason) = message["error"]["message"].as_str() {
                        return Err(err(format!("ACP {method}: {}", redact(reason))));
                    }
                    return message
                        .get("result")
                        .cloned()
                        .ok_or_else(|| err(format!("ACP {method} response has no result.")));
                }
                _ => {}
            }
        }
    }

    fn reply_permission(&mut self, request: &Value, decision: Option<bool>) -> Result<()> {
        let params = &request["params"];
        let option = decision.and_then(|allow| permission_option(params, if allow { "allow_once" } else { "reject_once" }));
        self.denied_permission |= params["sessionId"] == self.id && (decision != Some(true) || option.is_none());
        let outcome = option.map_or_else(
            || json!({"outcome": "cancelled"}),
            |id| json!({"outcome": "selected", "optionId": id}),
        );
        self.send(json!({"jsonrpc": "2.0", "id": request["id"], "result": {"outcome": outcome}}))
    }
}

fn permission_option<'a>(params: &'a Value, kind: &str) -> Option<&'a str> {
    params["options"].as_array()?.iter()
        .find(|option| option["kind"] == kind)?
        .get("optionId")?.as_str()
}

fn prompt_session(
    session: &mut Session,
    prompt: &Prompt<'_>,
    mut events: Events<'_>,
) -> Result<(i32, String)> {
    let result = (|| -> Result<String> {
        let mut setup = |session: &mut Session, method: &str, params: Value| {
            session.request(method, params, Some(Instant::now() + START_TIMEOUT), false, &mut events)
        };
        let init = setup(
            session,
            "initialize",
            json!({"protocolVersion": 1, "clientCapabilities": {}}),
        )?;
        if init["protocolVersion"] != 1 {
            return Err(err("This agent does not support ACP protocol version 1."));
        }
        let created = setup(
            session,
            "session/new",
            json!({"cwd": prompt.cwd, "mcpServers": prompt.mcp_servers}),
        )?;
        session.id = created["sessionId"]
            .as_str()
            .filter(|id| !id.is_empty())
            .ok_or_else(|| err("ACP agent did not return a session ID."))?
            .into();
        let config = |category: &str| created["configOptions"].as_array()?.iter()
            .find(|option| option["category"] == category);
        if let Some(model) = prompt.model {
            let model_config = config("model");
            let variants = created["models"]["availableModels"].as_array();
            let listed_variant = variants.is_some_and(|models| models.iter().any(|m| m["modelId"] == model));
            let listed_config = model_config.and_then(|opt| opt["options"].as_array())
                .is_some_and(|options| options.iter().any(|opt| opt["value"] == model));
            if (listed_variant && !listed_config) || (model_config.is_none() && variants.is_some()) {
                setup(
                    session,
                    "session/set_model",
                    json!({"sessionId": session.id, "modelId": model}),
                )?;
            } else if let Some(option) = model_config {
                setup(
                    session,
                    "session/set_config_option",
                    json!({"sessionId": session.id, "configId": option["id"], "value": model}),
                )?;
            } else {
                return Err(err(
                    "This ACP agent does not offer a model selection. Use its default model.",
                ));
            }
        }
        if let (Some(effort), Some(option)) = (prompt.effort, config("thought_level")) {
            let has_max = option["options"].as_array().is_some_and(|opts| opts.iter().any(|opt| opt["value"] == "max"));
            let effort = if effort == "max" && !has_max { "xhigh" } else { effort };
            setup(
                session, "session/set_config_option",
                json!({"sessionId": session.id, "configId": option["id"], "value": effort}),
            )?;
        }
        (events.activity)();
        let response = session.request(
            "session/prompt",
            json!({
                "sessionId": session.id, "prompt": [{"type": "text", "text": prompt.text}]
            }),
            None,
            prompt.auto_approve,
            &mut events,
        )?;
        response["stopReason"]
            .as_str()
            .map(str::to_string)
            .ok_or_else(|| err("ACP prompt finished without a stop reason."))
    })();
    let reason = if (events.stop)() {
        "cancelled".to_string()
    } else {
        result?
    };
    Ok(match reason.as_str() {
        "cancelled" => (130, reason),
        "end_turn" if session.denied_permission => (1, "permission_denied".into()),
        "end_turn" => (0, reason),
        _ => (1, reason),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};

    fn events<'a>(stop: &'a dyn Fn() -> bool, text: &'a mut dyn FnMut(&str)) -> Events<'a> {
        Events { stop, text, activity: &|| {}, permission: &|_| None }
    }

    fn fixture(
        serve: impl FnOnce(Receiver<Value>, SyncSender<Result<Value>>) + Send + 'static,
    ) -> (Session, std::thread::JoinHandle<()>) {
        let (send, requests) = mpsc::sync_channel(16);
        let (replies, recv) = mpsc::sync_channel(16);
        let peer = std::thread::spawn(move || serve(requests, replies));
        (Session::new(send, recv), peer)
    }

    fn receive(requests: &Receiver<Value>, method: &str) -> Value {
        let message = requests.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(message["method"], method);
        message
    }

    fn reply(responses: &SyncSender<Result<Value>>, request: &Value, result: Value) {
        responses
            .send(Ok(
                json!({"jsonrpc": "2.0", "id": request["id"], "result": result}),
            ))
            .unwrap();
    }

    fn setup(requests: &Receiver<Value>, replies: &SyncSender<Result<Value>>, cwd: &Path, mcp_servers: &[Value]) {
        let init = receive(requests, "initialize");
        assert_eq!(init["params"]["protocolVersion"], 1);
        reply(replies, &init, json!({"protocolVersion": 1}));
        let create = receive(requests, "session/new");
        assert_eq!(create["params"]["cwd"], json!(cwd));
        assert_eq!(create["params"]["mcpServers"], json!(mcp_servers));
        reply(
            replies,
            &create,
            json!({"sessionId": "s1", "configOptions": [{"category": "model", "id": "model-choice"}]}),
        );
    }

    #[test]
    fn streams_the_active_session_and_only_grants_per_call_permissions() {
        let cwd = std::env::temp_dir();
        let text = "Check the sample & show \"quoted text\".\nKeep the second line.";
        let mcp_servers = [json!({"name":"ronic-os", "command":cwd.join("bridge"), "args":["--mcp-stdio"], "env":[]})];
        for (approve, decision) in [(true, None), (false, None), (false, Some(true)), (false, Some(false))] {
            let path = cwd.clone();
            let servers = mcp_servers.clone();
            let (mut session, peer) = fixture(move |requests, replies| {
                setup(&requests, &replies, &path, &servers);
                let model = receive(&requests, "session/set_config_option");
                assert_eq!(model["params"]["configId"], "model-choice");
                assert_eq!(model["params"]["value"], "some-model");
                reply(&replies, &model, json!({}));
                let prompt = receive(&requests, "session/prompt");
                assert_eq!(prompt["params"]["prompt"][0]["text"], text);
                replies.send(Ok(json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                    "sessionId": "s1", "update": {"sessionUpdate": "tool_call", "toolCallId": "call-1",
                        "title": "Read the test file", "rawInput": {"path": "sample.txt"}}
                }}))).unwrap();
                replies.send(Ok(json!({"jsonrpc": "2.0", "id": 77, "method": "session/request_permission", "params": {
                    "sessionId": "s1", "toolCall": {"toolCallId": "call-1"},
                    "options": [{"optionId": "always", "kind": "allow_always"}, {"optionId": "one", "kind": "allow_once"},
                        {"optionId": "deny", "kind": "reject_once"}]
                }}))).unwrap();
                let permission = requests.recv_timeout(Duration::from_secs(2)).unwrap();
                assert_eq!(permission["id"], 77);
                assert_eq!(
                    permission["result"]["outcome"],
                    if approve || decision == Some(true) {
                        json!({"outcome":"selected","optionId":"one"})
                    } else if decision == Some(false) {
                        json!({"outcome":"selected","optionId":"deny"})
                    } else {
                        json!({"outcome":"cancelled"})
                    }
                );
                for (id, chunk) in [("other-session", "ignore this"), ("s1", "Task result")] {
                    replies.send(Ok(json!({"jsonrpc": "2.0", "method": "session/update", "params": {
                        "sessionId": id, "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": chunk}}
                    }}))).unwrap();
                }
                reply(&replies, &prompt, json!({"stopReason": "end_turn"}));
            });
            let prompt = Prompt {
                program: "",
                args: &[],
                cwd: &cwd,
                text,
                model: Some("some-model"),
                effort: None,
                envs: &[],
                mcp_servers: &mcp_servers,
                auto_approve: approve,
            };
            let mut streamed = String::new();
            let ticks = std::cell::Cell::new(0);
            let (exit, reason) = prompt_session(
                &mut session,
                &prompt,
                Events {
                    activity: &|| ticks.set(ticks.get() + 1),
                    permission: &|tool| {
                        let allow = decision?;
                        assert_eq!(tool["title"], "Read the test file");
                        assert_eq!(tool["rawInput"]["path"], "sample.txt");
                        let (reply, response) = mpsc::channel();
                        reply.send(allow).unwrap();
                        Some(response)
                    },
                    ..events(&|| false, &mut |chunk| streamed.push_str(chunk))
                },
            )
            .unwrap();
            peer.join().unwrap();
            assert_eq!(streamed, "Task result");
            assert!(ticks.get() >= 4);
            assert_eq!(
                (exit, reason.as_str()),
                if approve || decision == Some(true) {
                    (0, "end_turn")
                } else {
                    (1, "permission_denied")
                }
            );
        }
    }

    #[test]
    fn sends_cancel_and_waits_for_the_agent_to_stop() {
        let cwd = std::env::temp_dir();
        let path = cwd.clone();
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let (mut session, peer) = fixture(move |requests, replies| {
            setup(&requests, &replies, &path, &[]);
            let prompt = receive(&requests, "session/prompt");
            replies.send(Ok(json!({"jsonrpc":"2.0", "id":77, "method":"session/request_permission", "params":{
                "sessionId":"s1", "options":[{"optionId":"one","kind":"allow_once"}]
            }}))).unwrap();
            let cancel = receive(&requests, "session/cancel");
            assert!(cancel.get("id").is_none());
            assert_eq!(cancel["params"]["sessionId"], "s1");
            let permission = requests.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(permission["id"], 77);
            assert_eq!(permission["result"]["outcome"]["outcome"], "cancelled");
            reply(&replies, &prompt, json!({"stopReason": "cancelled"}));
        });
        let prompt = Prompt {
            program: "",
            args: &[],
            cwd: &cwd,
            text: "stop fixture",
            model: None,
            effort: None,
            envs: &[],
            mcp_servers: &[],
            auto_approve: false,
        };
        let (unanswered, answer) = mpsc::channel();
        let answer = std::cell::RefCell::new(Some(answer));
        let result = prompt_session(
            &mut session,
            &prompt,
            Events {
                permission: &|_| {
                    flag.store(true, Ordering::Relaxed);
                    answer.borrow_mut().take()
                },
                ..events(&|| flag.load(Ordering::Relaxed), &mut |_| {})
            },
        )
        .unwrap();
        drop(unanswered);
        peer.join().unwrap();
        assert_eq!((result.0, result.1.as_str()), (130, "cancelled"));
    }

    #[test]
    fn a_silent_handoff_polls_until_the_agent_returns() {
        let cwd = std::env::temp_dir();
        let path = cwd.clone();
        let (waiting, prompt_started) = mpsc::channel();
        let (keepalive, observed) = mpsc::channel();
        let (mut session, peer) = fixture(move |requests, replies| {
            setup(&requests, &replies, &path, &[]);
            let prompt = receive(&requests, "session/prompt");
            waiting.send(()).unwrap();
            for _ in 0..3 {
                observed.recv_timeout(Duration::from_secs(2)).unwrap();
            }
            reply(&replies, &prompt, json!({"stopReason": "end_turn"}));
        });
        let prompt = Prompt {
            program: "",
            args: &[],
            cwd: &cwd,
            text: "Run the fixture checks",
            model: None,
            effort: None,
            envs: &[],
            mcp_servers: &[],
            auto_approve: false,
        };
        let polling = std::cell::Cell::new(false);
        let (exit, reason) = prompt_session(
            &mut session,
            &prompt,
            events(&|| {
                if prompt_started.try_recv().is_ok() {
                    polling.set(true);
                }
                if polling.get() {
                    let _ = keepalive.send(());
                }
                false
            }, &mut |_| panic!("the agent sent no output")),
        )
        .unwrap();
        peer.join().unwrap();
        assert_eq!((exit, reason.as_str()), (0, "end_turn"));
    }

    #[cfg(windows)]
    #[test]
    fn launches_a_windows_batch_shim_with_literal_arguments() {
        let cwd = std::env::temp_dir().join(crate::util::nid("ronic ACP test"));
        std::fs::create_dir(&cwd).unwrap();
        let script = cwd.join("fixture.ps1");
        let shim = cwd.join("agent shim.cmd");
        std::fs::write(&shim, r#"@echo off
"%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe" -NoProfile -NonInteractive -ExecutionPolicy Bypass -File "%~dp0fixture.ps1" %*
"#).unwrap();
        std::fs::write(&script, r#"
$ErrorActionPreference = 'Stop'
if ($args[0] -cne 'argument with spaces') { throw 'Invalid launcher argument' }
while ($null -ne ($line = [Console]::ReadLine())) {
    $request = $line | ConvertFrom-Json
    switch ($request.method) {
        'initialize' { $result = @{protocolVersion=1} }
        'session/new' {
            if ($request.params.cwd -ne (Get-Location).Path) { throw 'Invalid working directory' }
            $result = @{sessionId='test'}
        }
        'session/prompt' {
            $update = @{jsonrpc='2.0';method='session/update';params=@{sessionId='test';update=@{
                sessionUpdate='agent_message_chunk';content=@{type='text';text=$request.params.prompt[0].text}
            }}}
            [Console]::WriteLine(($update | ConvertTo-Json -Compress -Depth 8))
            $result = @{stopReason='end_turn'}
        }
        default { throw 'Unexpected method' }
    }
    [Console]::WriteLine((@{jsonrpc='2.0';id=$request.id;result=$result} | ConvertTo-Json -Compress))
}
"#).unwrap();
        let text = "Spaces & quotes \" and %variable%\nplus a new line";
        let prompt = Prompt {
            program: shim.to_str().unwrap(),
            args: &["argument with spaces".into()],
            cwd: &cwd,
            text,
            model: None,
            effort: None,
            envs: &[],
            mcp_servers: &[],
            auto_approve: false,
        };
        let mut output = String::new();
        let result = run(prompt, events(&|| false, &mut |chunk| output.push_str(chunk)));
        std::fs::remove_file(shim).unwrap();
        std::fs::remove_file(script).unwrap();
        std::fs::remove_dir(cwd).unwrap();
        assert_eq!(result.unwrap(), (0, "end_turn".into()));
        assert_eq!(output, text);
    }
}
