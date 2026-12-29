//! The `rho-core` host and CLI used as an Agent uses them: every call is a
//! separate client process, and the host is a real process that a test can
//! terminate or kill. Runs must outlive the clients, duplicate deliveries must
//! not dispatch again, and a request that was not delivered must start nothing.

use std::fs;
use std::io::{BufRead, BufReader, Write};
#[cfg(unix)]
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::Value;
use tempfile::TempDir;

mod support;

use support::dispatch;

const BIN: &str = env!("CARGO_BIN_EXE_rho-core");
const CALLER: &str = "agent";
const PATIENCE: Duration = Duration::from_secs(20);

/// Records its dispatch, then runs until `release` exists. It writes to stdout
/// only after release, so a killed host's closed pipe does not end it early.
const HOLD: &str = "printf 'hold\\n' >> dispatches.txt
while [ ! -f release ]; do sleep 0.05; done
echo released";

struct Fixture {
    dir: TempDir,
}

#[cfg(windows)]
thread_local! {
    /// The stop file each serve() registered, in spawn order.
    static STOP_FILES: std::cell::RefCell<Vec<PathBuf>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("project/analysis")).unwrap();
        Self { dir }
    }

    fn state(&self) -> PathBuf {
        self.dir.path().join("state")
    }

    fn work(&self, name: &str) -> PathBuf {
        self.dir.path().join("project/analysis").join(name)
    }

    fn dispatches(&self) -> usize {
        dispatch::read(&self.work("dispatches.txt")).map_or(0, |lines| lines.len())
    }

    fn release(&self) {
        fs::write(self.work("release"), "").unwrap();
    }

    fn serve_command(&self, extra: &[&str]) -> Command {
        let mut command = Command::new(BIN);
        #[cfg(windows)]
        {
            // The host runs in its own process group so no stop signal
            // reaches the test runner; stopping uses the stop file.
            use std::os::windows::process::CommandExt;
            const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
            command.creation_flags(CREATE_NEW_PROCESS_GROUP);
        }
        command
            .arg("serve")
            .arg("--project")
            .arg(self.dir.path().join("project"))
            .arg("--state-dir")
            .arg(self.state())
            .args(["--executor", &format!("sh={}", support::sh_program())])
            .args(extra);
        command
    }

    fn serve(&self, extra: &[&str]) -> Host {
        let mut serve_command = self.serve_command(extra);
        #[cfg(windows)]
        {
            use std::sync::atomic::{AtomicU64, Ordering};
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let stop_file = self.dir.path().join(format!(
                "host-{}-{}.stop",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::SeqCst),
            ));
            let _ = fs::remove_file(&stop_file);
            serve_command.env("RHO_CORE_STOP_FILE", &stop_file);
            STOP_FILES.with(|files| files.borrow_mut().push(stop_file));
        }
        let mut child = serve_command.stdout(Stdio::piped()).spawn().unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let ready = next_line(&mut stdout);
        let socket = ready["ready"]["socket"]
            .as_str()
            .unwrap_or_else(|| panic!("no readiness line: {ready}"))
            .into();
        Host {
            child,
            stdout,
            socket,
            #[cfg(windows)]
            stop_file: STOP_FILES.with(|files| files.borrow_mut().pop()),
            #[cfg(unix)]
            stop_file: None,
        }
    }
}

fn next_line(stdout: &mut BufReader<ChildStdout>) -> Value {
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap_or(Value::Null)
}

struct Host {
    child: Child,
    stdout: BufReader<ChildStdout>,
    socket: PathBuf,
    /// The stop file the host watches on Windows; unused elsewhere.
    #[allow(dead_code)]
    stop_file: Option<PathBuf>,
}

impl Host {
    fn cli(&self, args: &[&str]) -> (i32, Value) {
        cli(&self.socket, CALLER, args, None)
    }

    fn signal(&self, signal: i32) {
        support::send_signal(self.child.id(), signal);
    }

    fn kill(&mut self) {
        self.signal(9);
        self.child.wait().unwrap();
    }

    /// Sends a stop signal and returns the exit success and the shutdown
    /// report. On Windows the host stops through its stop file (console
    /// ctrl events cannot reach a new-console process); the report follows
    /// once the runs have stopped.
    fn terminate(&mut self) -> (bool, Value) {
        if let Some(stop_file) = self.stop_file.take() {
            fs::write(stop_file, b"").unwrap();
        }
        #[cfg(unix)]
        self.signal(15);
        // The shutdown line follows the stop; give the handler a moment.
        let deadline = Instant::now() + PATIENCE;
        loop {
            let report = next_line(&mut self.stdout);
            if !report.is_null() || Instant::now() >= deadline {
                return (self.child.wait().unwrap().success(), report);
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if matches!(self.child.try_wait(), Ok(None)) {
            self.signal(15);
            let deadline = Instant::now() + PATIENCE;
            while matches!(self.child.try_wait(), Ok(None)) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(20));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

fn client(socket: &Path, caller: &str, args: &[&str]) -> Command {
    let mut command = Command::new(BIN);
    command
        .args(args)
        .env("RHO_CORE_SOCKET", socket)
        .env("RHO_CORE_CALLER", caller)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn cli(socket: &Path, caller: &str, args: &[&str], stdin: Option<&str>) -> (i32, Value) {
    let mut command = client(socket, caller, args);
    if stdin.is_some() {
        command.stdin(Stdio::piped());
    }
    let mut child = command.spawn().unwrap();
    if let Some(input) = stdin {
        child
            .stdin
            .take()
            .unwrap()
            .write_all(input.as_bytes())
            .unwrap();
    }
    reply(child.wait_with_output().unwrap())
}

fn reply(output: Output) -> (i32, Value) {
    let code = output.status.code().expect("client ended by a signal");
    let value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        Value::String(format!(
            "stdout: {} stderr: {}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ))
    });
    (code, value)
}

#[track_caller]
fn success((code, reply): (i32, Value)) -> Value {
    assert_eq!(code, 0, "{reply}");
    reply
}

fn submit_args<'a>(id: &'a str, code: &'a str) -> [&'a str; 9] {
    [
        "submit",
        "--id",
        id,
        "--executor",
        "sh",
        "--workdir",
        "analysis",
        "--code",
        code,
    ]
}

fn submit(host: &Host, id: &str, code: &str) -> (i32, Value) {
    host.cli(&submit_args(id, code))
}

fn eventually(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(20));
    }
}

fn kind(reply: &Value) -> &str {
    reply["error"]["kind"].as_str().unwrap_or("")
}

#[test]
fn an_agent_drives_one_run_through_separate_cli_calls() {
    let fixture = Fixture::new();
    let host = fixture.serve(&[]);
    let script = "printf '%s\\n' \"$@\" > args.txt
printf 'run\\n' >> dispatches.txt
echo out; echo err >&2
while [ ! -f release ]; do sleep 0.05; done
echo done";
    let args = [
        "submit",
        "--id",
        "job-1",
        "--executor",
        "sh",
        "--workdir",
        "analysis",
        "--code-file",
        "-",
        "--",
        "alpha",
        "beta gamma",
    ];
    let accepted = success(cli(&host.socket, CALLER, &args, Some(script)));
    assert_eq!(accepted["value"]["disposition"], "accepted");
    let run_id = accepted["value"]["run"]["run_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // That client has exited; the host still holds the run for later calls.
    let view = success(host.cli(&["lookup", "--id", "job-1"]));
    assert_eq!(view["value"]["run_id"], run_id.as_str());
    assert_eq!(view["value"]["held"], true);
    assert!(view["value"]["status"]["Running"].is_object(), "{view}");
    let (_, listed) = host.cli(&["list"]);
    assert_eq!(listed["value"]["runs"][0]["request_id"], "job-1");
    // Another caller's scope does not contain it.
    let (code, other) = cli(
        &host.socket,
        "someone-else",
        &["lookup", "--id", "job-1"],
        None,
    );
    assert_eq!((code, kind(&other)), (1, "not_found"), "{other}");

    fixture.release();
    let done = success(host.cli(&["wait", "--id", "job-1", "--timeout", "20"]));
    assert_eq!(done["value"]["terminal"], true, "{done}");
    assert_eq!(done["value"]["status"]["Finished"]["exit"]["Code"], 0);
    let (_, stdout) = host.cli(&["read", "--id", "job-1"]);
    assert_eq!(stdout["value"]["text"], "out\ndone\n", "{stdout}");
    assert_eq!(stdout["value"]["more_retained"], false);
    let (_, stderr) = host.cli(&["read", "--id", "job-1", "--stream", "stderr"]);
    assert_eq!(stderr["value"]["text"], "err\n");
    assert_eq!(
        fs::read_to_string(fixture.work("args.txt")).unwrap(),
        "alpha\nbeta gamma\n"
    );

    // Delivering the same submission again returns the original run.
    let again = success(cli(&host.socket, CALLER, &args, Some(script)));
    assert_eq!(again["value"]["disposition"], "existing");
    assert_eq!(again["value"]["run"]["run_id"], run_id.as_str());
    assert_eq!(fixture.dispatches(), 1);

    success(host.cli(&["forget", "--id", "job-1"]));
    let (code, gone) = host.cli(&["lookup", "--id", "job-1"]);
    assert_eq!((code, kind(&gone)), (1, "not_found"));
    let (code, _) = host.cli(&["submit", "--executor", "sh", "--code", "true"]);
    assert_eq!(code, 2, "a usage error sends nothing");
}

#[test]
fn without_a_host_nothing_is_sent_and_nothing_runs() {
    let fixture = Fixture::new();
    let state = fixture.state();
    fs::create_dir_all(&state).unwrap();
    let socket = state.join("host.sock");
    let args = submit_args("job", "printf 'x\\n' >> dispatches.txt");
    let (code, reply) = cli(&socket, CALLER, &args, None);
    assert_eq!((code, kind(&reply)), (3, "host_unavailable"), "{reply}");

    // A socket left behind by a host that is gone refuses connections.
    #[cfg(unix)]
    {
        drop(UnixListener::bind(&socket).unwrap());
        let (code, reply) = cli(&socket, CALLER, &args, None);
        assert_eq!((code, kind(&reply)), (3, "host_unavailable"), "{reply}");
        assert_eq!(fixture.dispatches(), 0);
    }
    #[cfg(windows)]
    {
        // A named pipe vanishes with its server; nothing to leave behind.
        let (code, reply) = cli(&socket, CALLER, &args, None);
        assert_eq!((code, kind(&reply)), (3, "host_unavailable"), "{reply}");
        assert_eq!(fixture.dispatches(), 0);
    }

    // A new host replaces that socket and has no record of the request.
    let host = fixture.serve(&[]);
    let (code, reply) = host.cli(&["lookup", "--id", "job"]);
    assert_eq!((code, kind(&reply)), (1, "not_found"), "{reply}");
    assert_eq!(fixture.dispatches(), 0);
}

#[test]
fn concurrent_duplicate_submissions_from_separate_processes_dispatch_once() {
    let fixture = Fixture::new();
    let host = fixture.serve(&[]);
    let code = "printf 'x\\n' >> dispatches.txt; sleep 0.2";
    let clients: Vec<Child> = (0..8)
        .map(|_| {
            client(&host.socket, CALLER, &submit_args("same", code))
                .spawn()
                .unwrap()
        })
        .collect();
    let replies: Vec<Value> = clients
        .into_iter()
        .map(|child| success(reply(child.wait_with_output().unwrap())))
        .collect();
    let accepted = replies
        .iter()
        .filter(|r| r["value"]["disposition"] == "accepted")
        .count();
    assert_eq!(accepted, 1, "{replies:?}");
    let run_id = &replies[0]["value"]["run"]["run_id"];
    assert!(
        replies
            .iter()
            .all(|r| &r["value"]["run"]["run_id"] == run_id)
    );

    let (_, done) = host.cli(&["wait", "--id", "same", "--timeout", "20"]);
    assert_eq!(done["value"]["terminal"], true, "{done}");
    assert_eq!(fixture.dispatches(), 1);

    // The same id with different code is a conflict and starts nothing.
    let (code, conflict) = submit(&host, "same", "printf 'y\\n' >> dispatches.txt");
    assert_eq!((code, kind(&conflict)), (1, "conflict"), "{conflict}");
    assert_eq!(&conflict["error"]["existing"]["run_id"], run_id);
    assert_eq!(fixture.dispatches(), 1);
}

#[test]
fn cancel_through_the_host_ends_the_run_with_sigterm() {
    let fixture = Fixture::new();
    // A long grace keeps SIGKILL out of the picture: a run that cannot
    // receive SIGTERM (e.g. an inherited blocked mask) would end by SIGKILL.
    let host = fixture.serve(&["--limit", "stop_grace_ms=10000"]);
    success(submit(&host, "job", HOLD));
    eventually("dispatch", || fixture.dispatches() == 1);

    let cancelled = success(host.cli(&["cancel", "--id", "job"]));
    assert_eq!(cancelled["value"]["cancel"]["reason"], "Caller");
    let (_, done) = host.cli(&["wait", "--id", "job", "--timeout", "20"]);
    let finished = &done["value"]["status"]["Finished"];
    #[cfg(unix)]
    assert_eq!(finished["exit"]["Signal"], 15, "{done}");
    #[cfg(windows)]
    assert_eq!(finished["exit"]["Code"], 1, "{done}");
    assert_eq!(finished["group_released"], true);
    assert!(done["value"]["cancel"]["kill_sent_at"].is_null(), "{done}");
}

#[test]
fn a_killed_host_restarts_and_finds_its_runs_without_dispatching_again() {
    let fixture = Fixture::new();
    let mut host = fixture.serve(&[]);
    let accepted = success(submit(&host, "job", HOLD));
    let run_id = accepted["value"]["run"]["run_id"].clone();
    eventually("dispatch", || fixture.dispatches() == 1);

    host.kill();
    #[cfg(unix)]
    assert!(host.socket.exists(), "a killed host leaves its socket");
    let (code, reply) = host.cli(&["lookup", "--id", "job"]);
    assert_eq!((code, kind(&reply)), (3, "host_unavailable"), "{reply}");

    let host = fixture.serve(&[]);
    let view = success(host.cli(&["lookup", "--id", "job"]));
    assert_eq!(view["value"]["run_id"], run_id);
    assert_eq!(view["value"]["held"], false);
    assert_eq!(
        view["value"]["status"]["Detached"]["present"], true,
        "{view}"
    );
    let again = success(submit(&host, "job", HOLD));
    assert_eq!(again["value"]["disposition"], "existing");
    assert_eq!(again["value"]["run"]["run_id"], run_id);
    let (code, protected) = host.cli(&["forget", "--id", "job"]);
    assert_eq!((code, kind(&protected)), (1, "protected"), "{protected}");

    fixture.release();
    let (_, done) = host.cli(&["wait", "--id", "job", "--timeout", "20"]);
    let gone = &done["value"]["status"]["Gone"];
    assert_eq!(gone["evidence"], "MainPidAbsent", "{done}");
    assert_eq!(gone["group_released"], true);
    success(host.cli(&["forget", "--id", "job"]));
    assert_eq!(fixture.dispatches(), 1);
}

#[test]
fn a_terminated_host_stops_its_runs_and_removes_its_socket() {
    let fixture = Fixture::new();
    let mut host = fixture.serve(&[]);
    let (_, accepted) = submit(&host, "job", HOLD);
    let run_id = accepted["value"]["run"]["run_id"].clone();
    eventually("dispatch", || fixture.dispatches() == 1);

    let (success, report) = host.terminate();
    assert!(success, "{report}");
    assert_eq!(report["shutdown"]["stopped"][0], run_id, "{report}");
    #[cfg(unix)]
    assert!(!host.socket.exists());
    let (code, reply) = host.cli(&["list"]);
    assert_eq!((code, kind(&reply)), (3, "host_unavailable"), "{reply}");

    let host = fixture.serve(&[]);
    let (_, view) = host.cli(&["lookup", "--id", "job"]);
    assert_eq!(view["value"]["terminal"], true, "{view}");
    #[cfg(unix)]
    assert_eq!(view["value"]["status"]["Finished"]["exit"]["Signal"], 15);
    #[cfg(windows)]
    assert_eq!(view["value"]["status"]["Finished"]["exit"]["Code"], 1);
    assert_eq!(view["value"]["cancel"]["reason"], "Shutdown");
    assert_eq!(fixture.dispatches(), 1);
}

#[test]
fn a_second_host_cannot_take_over_a_state_dir_in_use() {
    let fixture = Fixture::new();
    let host = fixture.serve(&[]);
    let second = fixture.serve_command(&[]).output().unwrap();
    assert!(!second.status.success());
    assert!(
        second.stdout.is_empty(),
        "the second host never became ready"
    );
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(stderr.contains("in use by another Core"), "{stderr}");

    assert!(host.socket.exists(), "the first host's socket is untouched");
    success(host.cli(&["capability"]));
}

#[test]
fn oversized_requests_are_refused_before_anything_starts() {
    let fixture = Fixture::new();
    let host = fixture.serve(&[
        "--limit",
        "max_code_bytes=1024",
        "--limit",
        "max_arg_bytes=1024",
        "--limit=max_args=8",
    ]);
    let marker = "printf 'x\\n' >> dispatches.txt\n";

    // Within the host's request bound, Core refuses the code size.
    let (code, reply) = submit(&host, "big", &format!("{marker}{}", "#".repeat(2000)));
    assert_eq!((code, kind(&reply)), (1, "invalid_request"), "{reply}");
    let (code, reply) = host.cli(&["lookup", "--id", "big"]);
    assert_eq!((code, kind(&reply)), (1, "not_found"));

    // Beyond it the client sends nothing.
    let (_, capability) = host.cli(&["capability"]);
    let max = capability["value"]["host"]["max_request_bytes"]
        .as_u64()
        .unwrap() as usize;
    let file = fixture.dir.path().join("huge.sh");
    fs::write(&file, format!("{marker}{}", "#".repeat(max))).unwrap();
    let (code, reply) = host.cli(&[
        "submit",
        "--id",
        "huge",
        "--executor",
        "sh",
        "--workdir",
        "analysis",
        "--code-file",
        file.to_str().unwrap(),
    ]);
    assert_eq!((code, kind(&reply)), (1, "request_too_large"), "{reply}");

    // A client that ignores the bound gets an answer and the host goes on.
    #[cfg(unix)]
    let raw = UnixStream::connect(&host.socket).unwrap();
    #[cfg(windows)]
    #[cfg(windows)]
    let raw = unsafe { rho_core::os::debug_connect_pipe(&host.socket.to_string_lossy()).unwrap() };
    let mut reader = BufReader::new(&raw);
    let mut greeting = String::new();
    reader.read_line(&mut greeting).unwrap();
    assert!(greeting.contains("\"ready\""), "{greeting}");
    (&raw).write_all(&vec![b'x'; max]).unwrap();
    let mut answer = String::new();
    reader.read_line(&mut answer).unwrap();
    let answer: Value = serde_json::from_str(&answer).unwrap();
    assert_eq!(kind(&answer), "request_too_large", "{answer}");

    let reply = success(host.cli(&["list"]));
    assert_eq!(reply["value"]["runs"], Value::Array(Vec::new()));
    assert_eq!(fixture.dispatches(), 0);
}

#[test]
fn a_full_host_answers_busy_and_a_lost_reply_is_reported_unknown() {
    let fixture = Fixture::new();
    let mut host = fixture.serve(&["--max-connections", "1"]);
    let accepted = success(submit(&host, "job", HOLD));
    let pid = accepted["value"]["run"]["status"]["Running"]["pid"]
        .as_i64()
        .unwrap_or_else(|| panic!("not running: {accepted}")) as i32;
    let waiter = || {
        client(
            &host.socket,
            CALLER,
            &["wait", "--id", "job", "--timeout", "60"],
        )
        .spawn()
        .unwrap()
    };

    // The waiter occupies the only connection; a probe that collides with it
    // instead turns the waiter away, so start the waiter again.
    let mut waiting = waiter();
    eventually("a busy answer", || {
        if matches!(waiting.try_wait(), Ok(Some(_))) {
            waiting = waiter();
        }
        let (code, reply) = host.cli(&["lookup", "--id", "job"]);
        assert!(code == 0 || kind(&reply) == "busy", "{reply}");
        code == 3
    });

    // The waiter's request is out; the host dies before replying.
    thread::sleep(Duration::from_millis(200));
    host.kill();
    let (code, reply) = reply(waiting.wait_with_output().unwrap());
    assert_eq!((code, kind(&reply)), (4, "reply_unknown"), "{reply}");
    assert_eq!(fixture.dispatches(), 1);
    // No host holds the run any more; end it before its directory goes away.
    fixture.release();
    // SAFETY: signal 0 only checks for existence.
    eventually("the run to end", || !support::process_alive(pid as u32));
}

#[cfg(unix)]
#[test]
fn short_state_dir_keeps_direct_host_sock_path() {
    let dir = tempfile::tempdir_in("/tmp").unwrap();
    let project = dir.path().join("p");
    let state = dir.path().join("s");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&state).unwrap();
    let canonical_state = fs::canonicalize(&state).unwrap();
    let expected = canonical_state.join("host.sock");
    assert!(
        expected.as_os_str().as_encoded_bytes().len() <= 103,
        "fixture path must stay within direct Unix socket limit: {}",
        expected.display()
    );

    let mut child = Command::new(BIN)
        .args(["serve", "--project"])
        .arg(&project)
        .arg("--state-dir")
        .arg(&state)
        .args(["--executor", &format!("sh={}", support::sh_program())])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let ready = next_line(&mut stdout);
    let socket = PathBuf::from(ready["ready"]["socket"].as_str().unwrap());
    let mut host = Host {
        child,
        stdout,
        socket,
        stop_file: None,
    };

    assert_eq!(host.socket, expected);
    assert!(expected.exists());
    let cap = success(cli(&expected, CALLER, &["capability"], None));
    assert_eq!(cap["value"]["socket"], expected.to_string_lossy().as_ref());

    let (ok, report) = host.terminate();
    assert!(ok, "{report}");
    assert!(!expected.exists());
    assert!(!canonical_state.join("host.endpoint.json").exists());
}

#[cfg(unix)]
#[test]
fn deep_utf8_state_dir_relocates_socket_and_preserves_lock_recovery_and_cleanup() {
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;

    let base = tempfile::tempdir_in("/tmp").unwrap();
    let deep_root = base
        .path()
        .join("深层实验分析目录_单细胞测序结果验证_2026年12月")
        .join("workspace_segment_alpha_beta_gamma_delta_epsilon")
        .join("子项目工作区_连续性回归测试");
    let project = deep_root.join("project");
    let analysis = project.join("analysis");
    let state = deep_root.join(".rho");
    fs::create_dir_all(&analysis).unwrap();
    fs::create_dir_all(&state).unwrap();
    let canonical_state = fs::canonicalize(&state).unwrap();
    let logical_socket = canonical_state.join("host.sock");
    assert!(
        logical_socket.as_os_str().as_bytes().len() > 140,
        "expected >140 bytes, got {}",
        logical_socket.as_os_str().as_bytes().len()
    );

    let spawn_deep_serve = |extra: &[&str]| {
        let mut cmd = Command::new(BIN);
        cmd.arg("serve")
            .arg("--project")
            .arg(&project)
            .arg("--state-dir")
            .arg(&state)
            .args(["--executor", &format!("sh={}", support::sh_program())])
            .args(extra);
        cmd
    };
    let start_deep_host = |extra: &[&str]| {
        let mut child = spawn_deep_serve(extra)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdout = BufReader::new(child.stdout.take().unwrap());
        let ready = next_line(&mut stdout);
        let socket = PathBuf::from(
            ready["ready"]["socket"]
                .as_str()
                .unwrap_or_else(|| panic!("no readiness line: {ready}")),
        );
        Host {
            child,
            stdout,
            socket,
            stop_file: None,
        }
    };

    // 1. Start Host on >140-byte UTF-8 state_dir: relocates cleanly to 0700 short runtime socket.
    let mut host = start_deep_host(&[]);
    let bound_socket = host.socket.clone();
    assert!(
        bound_socket.as_os_str().as_bytes().len() <= 103,
        "relocated socket must stay well under macOS sun_path limit: {}",
        bound_socket.display()
    );
    assert_ne!(bound_socket, logical_socket);
    assert!(
        !logical_socket.exists(),
        "direct host.sock must not be created when relocated"
    );
    assert!(bound_socket.exists());
    let parent_meta = fs::symlink_metadata(bound_socket.parent().unwrap()).unwrap();
    assert!(parent_meta.file_type().is_dir());
    assert_eq!(parent_meta.mode() & 0o777, 0o700);
    let sock_meta = fs::symlink_metadata(&bound_socket).unwrap();
    assert_eq!(sock_meta.mode() & 0o777, 0o600);
    let endpoint_file = canonical_state.join("host.endpoint.json");
    assert!(endpoint_file.exists());
    assert_eq!(
        fs::symlink_metadata(&endpoint_file).unwrap().mode() & 0o777,
        0o600
    );

    // 2. Client answers capability via bound short socket, logical >140B host.sock, AND --state-dir.
    let cap_direct = success(cli(&bound_socket, CALLER, &["capability"], None));
    assert_eq!(
        cap_direct["value"]["socket"],
        bound_socket.to_string_lossy().as_ref()
    );
    let cap_logical = success(cli(&logical_socket, CALLER, &["capability"], None));
    assert_eq!(
        cap_logical["value"]["socket"],
        bound_socket.to_string_lossy().as_ref()
    );
    let cap_state_dir = success(reply(
        Command::new(BIN)
            .args(["capability", "--state-dir"])
            .arg(&state)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .unwrap(),
    ));
    assert_eq!(
        cap_state_dir["value"]["socket"],
        bound_socket.to_string_lossy().as_ref()
    );

    // 3. Reject a concurrent second Host on the same deep state_dir via storage lock.
    let second = spawn_deep_serve(&[]).output().unwrap();
    assert!(!second.status.success());
    assert!(second.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&second.stderr);
    assert!(stderr.contains("in use by another Core"), "{stderr}");
    assert!(
        bound_socket.exists(),
        "first host's short socket must stay untouched"
    );
    assert!(
        endpoint_file.exists(),
        "first host's endpoint metadata must stay untouched"
    );

    // 4. Execute a managed run through the logical >140B socket path.
    let quick = success(cli(
        &logical_socket,
        CALLER,
        &submit_args("deep-quick", "printf 'deep-ok\\n'"),
        None,
    ));
    assert_eq!(quick["value"]["disposition"], "accepted");
    let done = success(cli(
        &logical_socket,
        CALLER,
        &["wait", "--id", "deep-quick", "--timeout", "20"],
        None,
    ));
    assert_eq!(done["value"]["status"]["Finished"]["exit"]["Code"], 0);
    let out = success(cli(
        &logical_socket,
        CALLER,
        &["read", "--id", "deep-quick"],
        None,
    ));
    assert_eq!(out["value"]["text"], "deep-ok\n");

    // 5. Client disconnect + lookup under the same identity, plus deterministic fallback without metadata.
    let held = success(cli(
        &logical_socket,
        CALLER,
        &submit_args("deep-hold", HOLD),
        None,
    ));
    let held_run_id = held["value"]["run"]["run_id"].clone();
    eventually("deep dispatch", || {
        dispatch::read(&analysis.join("dispatches.txt")).map_or(0, |lines| lines.len()) == 1
    });
    let mut waiting = client(
        &logical_socket,
        CALLER,
        &["wait", "--id", "deep-hold", "--timeout", "60"],
    )
    .spawn()
    .unwrap();
    thread::sleep(Duration::from_millis(150));
    // Simulate abrupt client disconnect while the run is active.
    let _ = waiting.kill();
    let _ = waiting.wait();

    // Even if host.endpoint.json is temporarily removed, deterministic fallback still locates the Host.
    let saved_meta = fs::read(&endpoint_file).unwrap();
    fs::remove_file(&endpoint_file).unwrap();
    let after_disconnect = success(cli(
        &logical_socket,
        CALLER,
        &["lookup", "--id", "deep-hold"],
        None,
    ));
    assert_eq!(after_disconnect["value"]["run_id"], held_run_id);
    assert_eq!(after_disconnect["value"]["held"], true);
    fs::write(&endpoint_file, saved_meta).unwrap();

    // 6. Lost reply on Host SIGKILL -> exit 4 -> restart Host -> lookup recovers same identity without replay.
    let waiting_for_kill = client(
        &logical_socket,
        CALLER,
        &["wait", "--id", "deep-hold", "--timeout", "60"],
    )
    .spawn()
    .unwrap();
    thread::sleep(Duration::from_millis(200));
    host.kill();
    let (lost_code, lost_reply) = reply(waiting_for_kill.wait_with_output().unwrap());
    assert_eq!(
        (lost_code, kind(&lost_reply)),
        (4, "reply_unknown"),
        "{lost_reply}"
    );
    assert!(
        bound_socket.exists(),
        "a killed host leaves its relocated socket"
    );

    let mut recovered = start_deep_host(&[]);
    assert_eq!(recovered.socket, bound_socket);
    let view = success(cli(
        &logical_socket,
        CALLER,
        &["lookup", "--id", "deep-hold"],
        None,
    ));
    assert_eq!(view["value"]["run_id"], held_run_id);
    assert_eq!(view["value"]["held"], false);
    assert_eq!(
        view["value"]["status"]["Detached"]["present"], true,
        "{view}"
    );
    let dup = success(cli(
        &logical_socket,
        CALLER,
        &submit_args("deep-hold", HOLD),
        None,
    ));
    assert_eq!(dup["value"]["disposition"], "existing");
    assert_eq!(dup["value"]["run"]["run_id"], held_run_id);
    assert_eq!(
        dispatch::read(&analysis.join("dispatches.txt")).map_or(0, |lines| lines.len()),
        1
    );
    fs::write(analysis.join("release"), "").unwrap();
    let gone = success(cli(
        &logical_socket,
        CALLER,
        &["wait", "--id", "deep-hold", "--timeout", "20"],
        None,
    ));
    assert_eq!(
        gone["value"]["status"]["Gone"]["group_released"], true,
        "{gone}"
    );

    // 7. Clean shutdown removes both the relocated short socket and endpoint metadata.
    let (ok, report) = recovered.terminate();
    assert!(ok, "{report}");
    assert!(
        !bound_socket.exists(),
        "short socket must be removed on clean shutdown"
    );
    assert!(
        !endpoint_file.exists(),
        "endpoint metadata must be removed on clean shutdown"
    );
    let (code, unavailable) = cli(&logical_socket, CALLER, &["capability"], None);
    assert_eq!(
        (code, kind(&unavailable)),
        (3, "host_unavailable"),
        "{unavailable}"
    );
}
