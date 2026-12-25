//! Guarantee 47: a project's sessions share one box under its startup
//! configuration. One session ending does not end another, and a client
//! with different configuration is refused.

use std::fs;
use std::path::Path;
use std::process::Command;

use e2e::{
    COMMAND, Client, Project, READER, TestEnv, base_image, first_on_path, json_lines, op_calls,
    run, stand_in_op,
};
use serde_json::Value;

/// The caller variable the project's `env` reads with `from`.
const SOURCE: &str = "E2E_SESSION_SOURCE";
/// The 1Password reference the project's `env` reads with `op`, and the
/// value the stand-in `op` gives it.
const REFERENCE: &str = "op://e2e/sessions/one";
const OP_VALUE: &str = "e2esessionop";

#[test]
fn a_projects_sessions_share_one_box() {
    // Sabotage (run): in project/session_snapshot.rs's `differences`, drop the
    // `env.values` comparison. The client holding another value then joins
    // and its `cat` exits 0, not 125.
    // The same value joining is the positive control.
    base_image();
    let env = TestEnv::new("sessions");
    let project = Project::new(&env, "sessions");

    // Arguments reach the command literally, the empty one and `--help`
    // included.
    let ran = project.pinfold(&["--", "printf", "[%s]", "", "--help", "a b"]);
    assert_eq!(
        (ran.code, ran.stdout.as_str()),
        (0, "[][--help][a b]"),
        "{ran:?}"
    );

    // The startup configuration: one allowed host, a `from` variable and
    // an `op` reference. The two first launches have a stand-in `op`
    // first on PATH that gives the value; every later client has one
    // that refuses every read.
    let file = project.config_dir().join("pinfold.toml");
    let saved = fs::read_to_string(&file).unwrap();
    let configure = |allow: &str, reference: &str| {
        fs::write(
            &file,
            format!(
                "{saved}allow = [\"{allow}\"]\nenv = {{ E2E_SESSION = {{ from = \"{SOURCE}\" }}, \
                 E2E_SESSION_OP = {{ from = \"{reference}\" }} }}\n"
            ),
        )
        .unwrap();
    };
    configure("api.github.com", REFERENCE);
    let op = stand_in_op(&env, "op", &[(REFERENCE, OP_VALUE)], "e2edecoy");
    let refusing = stand_in_op(&env, "op-refusing", &[], "e2edecoy");
    let session = |value: &str, args: &[&str], op: &Path| -> Command {
        let mut command = project.command(args);
        command.env(SOURCE, value);
        first_on_path(&mut command, op);
        command
    };

    // Two simultaneous first launches. A holds a background child in its
    // command group; B runs each line it reads and then prints `done`.
    let a = Client::spawn(session(
        "one",
        &[
            "--",
            "sh",
            "-c",
            "sleep 600 & echo $! > /tmp/e2e-a-child; echo $$ > /tmp/e2e-a; echo started; wait",
        ],
        &op,
    ));
    let mut b = Client::spawn(session(
        "one",
        &["--", "sh", "-c", &format!("echo $$ > /tmp/e2e-b; {READER}")],
        &op,
    ));
    assert_eq!(a.line(), "started");
    assert_eq!(b.line(), "started");
    // Sabotage (run): in project/session.rs, read `op` in `resolve_spec`,
    // which a join runs too. The first launch that joins then asks `op` as well,
    // and the stand-in logs more than one call.
    // The one that started the box asked `op` once; the other joined
    // without it.
    assert_eq!(op_calls(&op), [REFERENCE], "op calls");

    // One box serves the project: one owner, one generation.
    let id = project
        .config_dir()
        .file_name()
        .and_then(|name| name.to_str())
        .expect("the project id")
        .to_string();
    let label = format!("dev.pinfold.project={id}");
    let boxes = || -> Vec<Value> {
        let out = run(
            env.command().args(["box", "list", "--label", &label]),
            COMMAND,
        );
        assert_eq!(out.code, 0, "box list: {out:?}");
        json_lines(&out.stdout)
    };
    let listed = boxes();
    assert_eq!(listed.len(), 1, "boxes of project {id}: {listed:?}");
    let generation = listed[0]["labels"]["dev.pinfold.generation"]
        .as_str()
        .expect("a generation")
        .to_string();

    // Sabotage (not run): give a joined session's command the environment
    // its own Join snapshot resolves, where an `op` source has no value,
    // not the started box's. The join then prints no `op` value.
    // Control: a client whose `from` variable holds the same value joins,
    // sees both sessions' files in that box's own /tmp, and has the `op`
    // value the start read, though its own stand-in refuses every read.
    let both = [
        "--",
        "sh",
        "-c",
        "cat /tmp/e2e-a /tmp/e2e-b > /dev/null && printenv E2E_SESSION_OP",
    ];
    let joined = run(&mut session("one", &both, &refusing), COMMAND);
    assert_eq!(
        (joined.code, joined.stdout.trim()),
        (0, OP_VALUE),
        "{joined:?}"
    );

    // The same command with another value is refused, naming the differing
    // field.
    let other = run(&mut session("two", &both, &refusing), COMMAND);
    assert_eq!(other.code, 125, "{other:?}");
    let named: Vec<&str> = tokens(&other.stderr).collect();
    assert!(
        named.contains(&"config-changed") && named.contains(&"env.values"),
        "{}",
        other.stderr
    );

    // Sabotage (run): in project/session_snapshot.rs's `differences`, compare
    // `env.names` with each `op` source's reference blanked. The client
    // naming another reference then joins and exits 0, not 125.
    // An `op` source compares by its reference.
    configure("api.github.com", "op://e2e/sessions/two");
    let changed = run(&mut session("one", &both, &refusing), COMMAND);
    configure("api.github.com", REFERENCE);
    assert_eq!(changed.code, 125, "{changed:?}");
    let named: Vec<&str> = tokens(&changed.stderr).collect();
    assert!(
        named.contains(&"config-changed") && named.contains(&"env.names"),
        "{}",
        changed.stderr
    );

    // Exit codes pass through.
    for code in [23, 126, 127] {
        let out = run(
            &mut session(
                "one",
                &["--", "sh", "-c", &format!("exit {code}")],
                &refusing,
            ),
            COMMAND,
        );
        assert_eq!(out.code, code, "{out:?}");
    }
    // Sabotage (not run): in init/session_io.rs's `relay`, drop `slave` at the
    // start. The guest then hangs the terminal up once no process has it
    // open, and the command ends 129.
    // A command that closes its terminal and then exits 0 is a success. The
    // guest's `sleep` gives a wrong hangup time to arrive before the exit.
    let name = listed[0]["name"].as_str().expect("a box name");
    let closed = "exec 0<&- 1>&- 2>&-; sleep 1; exit 0";
    let out = run(
        env.command()
            .args(["box", "exec", name, "--tty", "--", "sh", "-c", closed]),
        COMMAND,
    );
    assert_eq!(out.code, 0, "{out:?}");
    // Sabotage (not run): in init/session_io.rs's `relay`, disconnect when
    // the drain limit passes instead of taking the `tail`. The last lines
    // are then missing.
    // All of a command's output reaches a caller that reads it only after
    // the 1 s limit has passed. The second command outlives the first and
    // leaves a child holding its output, so it returns only through its own
    // limit, after the first one's. The 240 KB fill the host's buffers
    // (about 210 KB) and part of the guest's 64 KiB pipe, so the writer
    // exits with output still in both places.
    let slow = Client::spawn(session(
        "one",
        &["--", "sh", "-c", "echo $$; exec seq 1 42000"],
        &refusing,
    ));
    let writer = slow.line();
    let limit = run(
        &mut session(
            "one",
            &[
                "--",
                "sh",
                "-c",
                &format!(
                    "timeout 60 tail --pid={writer} -f /dev/null && {{ sleep 600 & echo held; }}"
                ),
            ],
            &refusing,
        ),
        COMMAND,
    );
    assert_eq!((limit.code, limit.stdout.trim()), (0, "held"), "{limit:?}");
    for number in 1..=42000 {
        assert_eq!(slow.line(), number.to_string());
    }
    assert_eq!(slow.finish(), 0);

    // Sabotage (not run): in init/session.rs's `signal`, signal the command's
    // leader alone with `kill`, not its process group with `killpg`. A's background
    // child then outlives A's client and `tail --pid` times out.
    // Killing A's client ends A's command group, background child
    // included, while B keeps working in the same box. Both are alive
    // before.
    assert_eq!(
        b.ask("kill -0 \"$(cat /tmp/e2e-a)\" \"$(cat /tmp/e2e-a-child)\"; echo $?"),
        ["0"]
    );
    drop(a);
    assert_eq!(
        b.ask(
            "timeout 60 tail --pid=\"$(cat /tmp/e2e-a)\" -f /dev/null && \
             timeout 60 tail --pid=\"$(cat /tmp/e2e-a-child)\" -f /dev/null; echo $?"
        ),
        ["0"]
    );

    // Sabotage (not run): in project/session_snapshot.rs's `differences`,
    // drop the `allow` comparison. The client launched after the allowlist
    // changes then joins and exits 0, not 125.
    // After the file's allowlist changes, a new client is refused naming
    // `allow`, and for the running session the started one still decides:
    // the newly listed host is refused and the started one goes through.
    configure("example.com", REFERENCE);
    let moved = run(&mut session("one", &both, &refusing), COMMAND);
    assert_eq!(moved.code, 125, "{moved:?}");
    let named: Vec<&str> = tokens(&moved.stderr).collect();
    assert!(
        named.contains(&"config-changed") && named.contains(&"allow"),
        "{}",
        moved.stderr
    );
    // No later client asked `op`.
    assert_eq!(
        op_calls(&refusing),
        Vec::<String>::new(),
        "op calls on joins"
    );
    let log = env
        .state_home()
        .join("pinfold/runs")
        .join(&generation)
        .join("egress.jsonl");
    let before = json_lines(&fs::read_to_string(&log).unwrap()).len();
    for (host, connect) in [("example.com", "403 56"), ("api.github.com", "200 0")] {
        let out = b.ask(&format!(
            "curl -sS --max-time 20 -o /dev/null -w '%{{http_connect}}' https://{host}/; echo \" $?\""
        ));
        assert_eq!(out, [connect], "{host}");
    }
    let lines = json_lines(&fs::read_to_string(&log).unwrap())[before..].to_vec();
    assert!(
        lines.iter().any(|line| line["host"] == "example.com"
            && line["decision"] == "refused"
            && line["reason"] == "not allowlisted"),
        "{lines:?}"
    );

    b.finish();
}

/// The words of `text`, a word being letters, digits, `-`, `.` and `_`,
/// without a sentence's final period.
fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || "-._".contains(c)))
        .map(|token| token.trim_end_matches('.'))
}
