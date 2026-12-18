//! `fmtkit serve` and the calls it answers, against the built binary.

#![cfg(unix)]

mod common;

use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, SystemTime};

use common::{BIN, Fixture, assert_exit, text};

const UNFORMATTED: &str = "const  a = 1\nexport default a\n";

/// How long a server may take to start or to log a call.
const PATIENCE: Duration = Duration::from_secs(60);

/// A running `fmtkit serve` and the lines it logs.
struct Server {
    child: Child,
    lines: Receiver<String>,
    /// The line the server starts with.
    banner: String,
}

impl Server {
    fn start(fixture: &Fixture) -> Self {
        Self::start_with(fixture.command(&["serve"]))
    }

    fn start_with(mut command: Command) -> Self {
        command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());

        let mut child = while_busy(|| command.spawn());
        let stderr = child.stderr.take().unwrap();
        let (send, lines) = mpsc::channel();

        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                let _ = send.send(line);
            }
        });

        let mut server = Self { child, lines, banner: String::new() };

        server.banner = server.next();

        assert!(server.banner.contains("serving"), "{}", server.banner);

        server
    }

    fn next(&self) -> String {
        self.lines.recv_timeout(PATIENCE).expect("the server logs a line")
    }

    fn kill(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.kill();
    }
}

#[test]
fn a_server_answers_as_a_local_run_would() {
    let fixture = Fixture::new(&[("app.ts", UNFORMATTED)]);
    let local = fixture.run(&["check", "--format", "agent", "--no-cache"]);
    let server = Server::start(&fixture);
    let answer = fixture.run(&["check", "--format", "agent"]);

    assert_exit(&answer, 1);
    assert!(server.next().contains("answered"));
    assert_eq!(text(&answer), text(&local));

    assert_exit(&fixture.run(&["format"]), 0);
    assert!(server.next().contains("with exit 0"));
    assert_eq!(fixture.read("app.ts"), "const a = 1;\n\nexport default a;\n");

    assert_exit(&fixture.run(&["check"]), 0);
    assert!(server.next().contains("with exit 0"));
}

#[test]
fn relative_paths_name_entries_of_the_callers_directory() {
    let fixture = Fixture::new(&[("sub/app.ts", UNFORMATTED), ("top.ts", UNFORMATTED)]);
    let server = Server::start(&fixture);
    let output = fixture.command(&["check", "--format", "agent", "app.ts"]).current_dir(fixture.path().join("sub")).output().unwrap();

    assert_exit(&output, 1);
    assert!(server.next().contains("answered"));
    assert!(text(&output).contains("sub/app.ts") && !text(&output).contains("top.ts"), "{}", text(&output));
}

#[test]
fn the_configuration_is_read_for_every_call() {
    let fixture = Fixture::new(&[("app.ts", UNFORMATTED)]);
    let server = Server::start(&fixture);

    assert_exit(&fixture.run(&["check"]), 1);
    assert!(server.next().contains("with exit 1"));

    fixture.write("fmtkit.toml", "[files]\nexclude = [\"app.ts\"]\n");

    assert_exit(&fixture.run(&["check"]), 0);
    assert!(server.next().contains("with exit 0"));
}

#[test]
fn a_call_from_another_environment_runs_locally() {
    let fixture = Fixture::new(&[("app.ts", UNFORMATTED)]);
    let server = Server::start(&fixture);
    let output = fixture.command(&["check"]).env("FMTKIT_JOBS", "1").output().unwrap();

    assert_exit(&output, 1);
    assert!(server.next().contains("refused a call: the server runs with another environment"));
}

#[test]
fn one_server_per_repository_and_a_dead_ones_socket_is_replaced() {
    let fixture = Fixture::new(&[("app.ts", UNFORMATTED)]);
    let mut first = Server::start(&fixture);
    let second = fixture.command(&["serve"]).output().unwrap();

    assert_exit(&second, 2);
    assert!(text(&second).contains("another fmtkit serve is running"), "{}", text(&second));

    // Killed, the server leaves its socket behind; nothing answers on it.
    first.kill();

    assert_exit(&fixture.run(&["check"]), 1);

    let replacement = Server::start(&fixture);

    assert_exit(&fixture.run(&["check"]), 1);
    assert!(replacement.next().contains("answered"));
}

#[test]
fn a_relative_path_in_the_environment_counts_from_the_callers_directory() {
    let fixture = Fixture::new(&[("sub/app.ts", UNFORMATTED)]);
    let mut serve = fixture.command(&["serve"]);

    serve.env("FMTKIT_GO_HELPER", "./tools/fmtkit-go-helper");

    let server = Server::start_with(serve);

    // Named from the server's directory, it is the same file.
    let same = fixture.command(&["check"]).env("FMTKIT_GO_HELPER", "./tools/fmtkit-go-helper").output().unwrap();

    assert_exit(&same, 1);
    assert!(server.next().contains("answered"));

    // Named from another directory, the same text is another file.
    let other = fixture.command(&["check"]).env("FMTKIT_GO_HELPER", "./tools/fmtkit-go-helper").current_dir(fixture.path().join("sub")).output().unwrap();

    assert_exit(&other, 1);
    assert!(server.next().contains("refused a call: the server runs with another environment"));
}

#[test]
fn a_relative_configuration_path_counts_from_the_root_of_the_call() {
    let fixture = Fixture::new(&[("sub/app.ts", UNFORMATTED), ("alt.toml", "[files]\nexclude = [\"sub/app.ts\"]\n")]);
    let mut serve = fixture.command(&["serve"]);

    serve.env("FMTKIT_CONFIG", "alt.toml");

    let server = Server::start_with(serve);

    // From a subdirectory, the same relative value still names <root>/alt.toml.
    let excluded = fixture.command(&["check"]).env("FMTKIT_CONFIG", "alt.toml").current_dir(fixture.path().join("sub")).output().unwrap();

    assert_exit(&excluded, 0);
    assert!(server.next().contains("with exit 0"));

    // An absolute path is not the same value, even when it names the same file.
    let absolute = fixture.command(&["check"]).env("FMTKIT_CONFIG", fixture.path().join("alt.toml")).output().unwrap();

    assert_exit(&absolute, 0);
    assert!(server.next().contains("refused a call: the server runs with another environment"));
}

#[test]
fn the_config_flag_counts_from_the_callers_directory() {
    let fixture = Fixture::new(&[("sub/app.ts", UNFORMATTED), ("config/tools/fmtkit.toml", "[files]\nexclude = [\"sub/app.ts\"]\n")]);
    let server = Server::start(&fixture);
    let excluded = fixture.command(&["check", "--config", "../config/tools/fmtkit.toml"]).current_dir(fixture.path().join("sub")).output().unwrap();

    assert_exit(&excluded, 0);
    assert!(server.next().contains("answered"), "the server answers a call that names its configuration");

    assert_exit(&fixture.run(&["check"]), 1);
}

#[test]
fn one_server_answers_every_work_tree_of_its_repository() {
    let fixture = Fixture::new(&[("app.ts", "export const app = 1;\n")]);

    common::git(fixture.path(), &["add", "-A"]);
    common::git(fixture.path(), &["-c", "user.name=fmtkit", "-c", "user.email=fmtkit@example.com", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"]);

    let linked = tempfile::tempdir().unwrap();
    let worktree = linked.path().join("wt");

    common::git(fixture.path(), &["worktree", "add", "-q", "--detach", worktree.to_str().unwrap()]);

    let server = Server::start_with(fixture.command(&["serve", "--watch"]));
    let from_worktree = |args: &[&str]| fixture.command(args).current_dir(&worktree).output().unwrap();

    // The work tree's server is this one: a second refuses to start there.
    let second = from_worktree(&["serve"]);

    assert_exit(&second, 2);
    assert!(text(&second).contains("another fmtkit serve is running"), "{}", text(&second));

    // Each work tree is judged on its own files.
    fs::write(worktree.join("other.ts"), UNFORMATTED).unwrap();

    let answer = from_worktree(&["check", "--format", "agent"]);

    assert_exit(&answer, 1);

    let logged = server.next();

    assert!(logged.contains("with exit 1"), "{logged}");
    assert!(text(&answer).contains("other.ts"), "{}", text(&answer));

    assert_exit(&fixture.run(&["check", "--format", "agent"]), 0);
    assert!(server.next().contains("with exit 0"));

    assert_exit(&from_worktree(&["format"]), 0);
    assert!(server.next().contains("with exit 0"));
    assert_eq!(fs::read_to_string(worktree.join("other.ts")).unwrap(), "const a = 1;\n\nexport default a;\n");

    // A removed work tree is dropped, and the server goes on serving the rest.
    common::git(fixture.path(), &["worktree", "remove", "--force", worktree.to_str().unwrap()]);

    assert!(server.next().contains("was removed; forgetting it"));

    fixture.write("new.ts", UNFORMATTED);
    assert_exit(&fixture.run(&["check"]), 1);
    assert!(server.next().contains("with exit 1"));
}

#[test]
fn an_idle_server_stops_after_the_time_it_was_given() {
    let fixture = Fixture::new(&[("app.ts", UNFORMATTED)]);
    let mut server = Server::start_with(fixture.command(&["serve", "--idle", "1s"]));

    assert_exit(&fixture.run(&["check"]), 1);
    assert!(server.next().contains("answered"));
    assert!(server.next().contains("no call for 1s; stopping"));

    let status = server.child.wait().unwrap();

    assert!(status.success(), "{status}");

    // The socket is gone, so the next call runs locally.
    assert_exit(&fixture.run(&["check"]), 1);
}

#[test]
fn a_server_whose_executable_changed_refuses_and_stops() {
    let fixture = Fixture::new(&[("app.ts", UNFORMATTED)]);
    let bin = tempfile::tempdir().unwrap();
    let exe = bin.path().join("fmtkit");

    install(&exe, SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000));

    let server = Server::start_with(fixture.command_with(&exe, &["serve"]));

    assert_exit(&output(fixture.command_with(&exe, &["check"])), 1);
    assert!(server.next().contains("answered"));

    // An upgrade replaces the file; the server notices on the next call.
    install(&exe, SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000));

    assert_exit(&output(fixture.command_with(&exe, &["check"])), 1);
    assert!(server.next().contains("refused a call: the server's executable changed"));
    assert!(server.next().contains("stopping"));
}

#[test]
fn a_watching_server_follows_each_change() {
    let fixture = Fixture::new(&[("app.ts", UNFORMATTED), ("lib/util.ts", "export const util = 1;\n")]);

    common::git(fixture.path(), &["add", "-A"]);
    common::git(fixture.path(), &["-c", "user.name=fmtkit", "-c", "user.email=fmtkit@example.com", "-c", "commit.gpgsign=false", "commit", "-q", "-m", "init"]);

    let server = Server::start_with(fixture.command(&["serve", "--watch"]));

    assert!(server.banner.ends_with("watching it"), "{}", server.banner);

    // Committed, so nothing changed.
    assert_exit(&fixture.run(&["check"]), 0);
    assert!(server.next().contains("with exit 0"));

    fixture.write("app.ts", &format!("{UNFORMATTED}// edited\n"));
    assert_exit(&fixture.run(&["check"]), 1);
    assert!(server.next().contains("with exit 1"));

    assert_exit(&fixture.run(&["format"]), 0);
    assert!(server.next().contains("with exit 0"));
    assert_exit(&fixture.run(&["check"]), 0);
    assert!(server.next().contains("with exit 0"));

    fixture.write("lib/new.ts", UNFORMATTED);
    assert_exit(&fixture.run(&["check"]), 1);
    assert!(server.next().contains("with exit 1"));

    fs::remove_file(fixture.path().join("lib/new.ts")).unwrap();
    assert_exit(&fixture.run(&["check"]), 0);
    assert!(server.next().contains("with exit 0"));
}

/// Copy the built binary to `exe` by replacing it, dated `modified`.
/// Runs `command` to completion, as [`while_busy`] allows.
fn output(mut command: Command) -> Output {
    while_busy(|| command.output())
}

/// Retries `run` while the executable is busy. Linux refuses to execute a file
/// that a process holds open for writing, and a child another test forks while
/// [`install`] writes the copy inherits that descriptor until it calls exec.
fn while_busy<T>(mut run: impl FnMut() -> io::Result<T>) -> T {
    for _ in 0..100 {
        match run() {
            Err(error) if error.kind() == io::ErrorKind::ExecutableFileBusy => thread::sleep(Duration::from_millis(20)),
            result => return result.unwrap(),
        }
    }

    run().unwrap()
}

fn install(exe: &Path, modified: SystemTime) {
    let staged = exe.with_extension("new");

    fs::copy(BIN, &staged).unwrap();
    fs::File::options().write(true).open(&staged).unwrap().set_modified(modified).unwrap();
    fs::rename(&staged, exe).unwrap();
}
