//! Guarantee 26: credentials stay on the host. A route's credential is
//! added at the proxy and never enters the box; a `from`, `op` or
//! `PINFOLD_ENV_` value reaches the box's environment and no host argv,
//! runtime record or file pinfold writes.

use std::collections::BTreeSet;
use std::ffi::{c_int, c_void};
use std::fs;
use std::io::{ErrorKind, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use e2e::{
    Answer, COMMAND, Client, Fixture, GITHUB_UPLOAD, Project, READER, Request, TestEnv, base_image,
    first_on_path, json_lines, op_calls, random, run, spawn, stand_in_op,
};

fn hex(text: &str) -> String {
    text.bytes().map(|byte| format!("{byte:02x}")).collect()
}

/// Standard base64 of `text`, from the host's `base64`, fed on stdin.
fn base64(text: &str) -> String {
    let mut child = spawn(
        Command::new("base64")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped()),
    );
    child
        .stdin
        .take()
        .unwrap()
        .write_all(text.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "base64 exit {}", out.status);
    String::from_utf8(out.stdout)
        .unwrap()
        .split_whitespace()
        .collect()
}

/// The fixed start of the GitHub route's Basic credential for any route
/// credential: whole base64 groups of `x-access-token:pfsecretroute`.
fn basic_start() -> String {
    let text = "x-access-token:pfsecretroute";
    base64(text)[..text.len() / 3 * 4].to_string()
}

/// The labels of the `(value, label)` pairs whose value `text` holds,
/// plain or hex in either case: a failure names the value, never prints
/// it or the text around it.
fn exposed(text: &str, values: &[(&str, &str)]) -> Vec<String> {
    let text = text.to_ascii_lowercase();
    let mut labels = Vec::new();
    for (value, label) in values {
        if text.contains(&value.to_ascii_lowercase()) {
            labels.push(label.to_string());
        }
        if text.contains(&hex(value)) {
            labels.push(format!("{label} hex"));
        }
    }
    labels
}

/// The names of a request's credential fields (the login rules' fixed list
/// and every `Proxy-` field), lowercased.
fn credential_fields(request: &Request) -> Vec<String> {
    const FIXED: [&str; 11] = [
        "authorization",
        "x-api-key",
        "api-key",
        "x-goog-api-key",
        "x-auth-token",
        "x-access-token",
        "chatgpt-account-id",
        "openai-organization",
        "openai-project",
        "cookie",
        "cookie2",
    ];
    request
        .headers
        .iter()
        .map(|(name, _)| name.to_ascii_lowercase())
        .filter(|name| FIXED.contains(&name.as_str()) || name.starts_with("proxy-"))
        .collect()
}

/// Whether the request carries `header: value` and no other credential field.
fn only_credential(request: &Request, header: &str, value: &str) -> bool {
    credential_fields(request) == [header] && request.header(header) == [value]
}

/// Whether the request carries `Authorization: Bearer <login>` and no
/// other credential field.
fn only_bearer(request: &Request, login: &str) -> bool {
    only_credential(request, "authorization", &format!("Bearer {login}"))
}

/// Every needle starts with this or with [`basic_start`], plain or hex, so
/// a file is searched for four short strings, not for each needle. Its hex
/// form has no letters.
const PREFIX: &str = "pfsecret";

/// A value to find in host files, plain or hex, and the label a failure
/// prints instead of it.
struct Needle {
    bytes: Vec<u8>,
    label: String,
}

unsafe extern "C" {
    fn lseek(fd: c_int, offset: i64, whence: c_int) -> i64;
    fn memmem(haystack: *const c_void, len: usize, needle: *const c_void, n: usize) -> *mut c_void;
}
const SEEK_DATA: c_int = 4;
const SEEK_HOLE: c_int = 3;
const O_NOFOLLOW: c_int = 0x100;
const ENXIO: i32 = 6;

/// Add `(file, label)` for every needle in every regular file at or under
/// `path`. Symlinks are not followed and a file that goes mid-walk (a live
/// box's socket or lock) is skipped; any other failure fails the test.
fn sweep(
    path: &Path,
    prefixes: &[String],
    needles: &[Needle],
    found: &mut BTreeSet<(PathBuf, String)>,
) {
    let kind = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata.file_type(),
        Err(error) if error.kind() == ErrorKind::NotFound => return,
        Err(error) => panic!("stat {}: {error}", path.display()),
    };
    if kind.is_file() {
        scan(path, prefixes, needles, found);
    }
    if !kind.is_dir() {
        return;
    }
    let entries = match fs::read_dir(path) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return,
        Err(error) => panic!("read {}: {error}", path.display()),
    };
    for entry in entries {
        match entry {
            Ok(entry) => sweep(&entry.path(), prefixes, needles, found),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => panic!("read {}: {error}", path.display()),
        }
    }
}

/// The byte ranges of `file` that hold data: its data extents, so a sparse
/// disk image costs what it holds, not its size; or the whole file where
/// the file system cannot say.
fn extents(file: &fs::File, path: &Path) -> Vec<(u64, u64)> {
    let mut extents = Vec::new();
    let mut offset = 0;
    loop {
        // SAFETY: the descriptor is open for the call; lseek reads no memory
        // of ours.
        let data = unsafe { lseek(file.as_raw_fd(), offset, SEEK_DATA) };
        if data < 0 {
            let error = std::io::Error::last_os_error();
            if error.raw_os_error() == Some(ENXIO) {
                return extents;
            }
            assert_eq!(offset, 0, "{}: {error}", path.display());
            return vec![(0, file.metadata().unwrap().len())];
        }
        // SAFETY: as above.
        let hole = unsafe { lseek(file.as_raw_fd(), data, SEEK_HOLE) };
        assert!(hole > data, "{}: no hole after {data}", path.display());
        extents.push((data as u64, hole as u64));
        offset = hole;
    }
}

fn scan(
    path: &Path,
    prefixes: &[String],
    needles: &[Needle],
    found: &mut BTreeSet<(PathBuf, String)>,
) {
    let file = match fs::File::options()
        .read(true)
        .custom_flags(O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == ErrorKind::NotFound => return,
        Err(error) => panic!("open {}: {error}", path.display()),
    };
    let longest = needles
        .iter()
        .map(|needle| needle.bytes.len())
        .max()
        .unwrap_or(1);
    for (start, end) in extents(&file, path) {
        // 8 MiB at a time, carrying the longest needle's length less one
        // byte into the next window.
        let mut window: Vec<u8> = Vec::new();
        let mut at = start;
        while at < end {
            let kept = window.len();
            let take = (end - at).min(8 << 20) as usize;
            window.resize(kept + take, 0);
            match file.read_exact_at(&mut window[kept..], at) {
                Ok(()) => {}
                // Truncated while read: what was there has been searched.
                Err(error) if error.kind() == ErrorKind::UnexpectedEof => return,
                Err(error) => panic!("read {}: {error}", path.display()),
            }
            at += take as u64;
            for prefix in prefixes {
                let mut from = 0;
                while from < window.len() {
                    let rest = &window[from..];
                    // SAFETY: both slices are live for the call and their
                    // lengths are their own; memmem only reads them.
                    let hit = unsafe {
                        memmem(
                            rest.as_ptr().cast(),
                            rest.len(),
                            prefix.as_ptr().cast(),
                            prefix.len(),
                        )
                    };
                    if hit.is_null() {
                        break;
                    }
                    let position = from + (hit as usize - rest.as_ptr() as usize);
                    for needle in needles {
                        if window[position..]
                            .get(..needle.bytes.len())
                            .is_some_and(|bytes| bytes.eq_ignore_ascii_case(&needle.bytes))
                        {
                            found.insert((path.to_path_buf(), needle.label.clone()));
                        }
                    }
                    from = position + 1;
                }
            }
            window.drain(..window.len().saturating_sub(longest - 1));
        }
    }
}

/// A disk box work writes to: the project's home disk, or a box's `/tmp`
/// scratch image in its state directory under `boxes`.
fn box_writes(path: &Path, home: &Path, boxes: &Path) -> bool {
    path == home || (path.starts_with(boxes) && path.file_name() == Some("tmp.ext4".as_ref()))
}

#[test]
fn credentials_stay_on_the_host() {
    // Sabotage (run): in proxy.rs's `login_removals`, drop the fixed list's
    // `remove.extend`. The box's own Authorization and X-Api-Key fields then
    // reach the Pi fixture.
    // Sabotage (run): in proxy.rs's `parse_request`, skip
    // `nominated.push(option)`. The nominated X-E2E-Nominated field then
    // reaches the Pi fixture.
    // Sabotage (run): in proxy.rs's `forward`, drop `inject` instead of
    // chaining it after filtering. The nominating request then reaches the
    // Pi fixture with no Authorization.
    // The same login request without the query, the unnominated field
    // arriving, both agents' exchanges and the env values arriving in the
    // box are the positive controls.
    base_image();
    let env = TestEnv::new("credentials");
    let project = Project::new(&env, "credentials");
    let inject = Fixture::new(Answer::Status(418));
    // One origin for GitHub's three hosts, served as GitHub Enterprise
    // Server, naming absolute URLs on GitHub's own hosts.
    let github = Fixture::new(Answer::Github);
    let (claude_reply, pi_reply, google_reply) = (
        format!("claude-{}", random()),
        format!("pi-{}", random()),
        format!("google-{}", random()),
    );
    // A model fixture answers only a POST whose body holds its prompt.
    let (claude_prompt, pi_prompt, google_prompt) = (
        format!("pfprompt{}", random()),
        format!("pfprompt{}", random()),
        format!("pfprompt{}", random()),
    );
    let claude = Fixture::new(Answer::Model(
        claude_reply.as_str().into(),
        claude_prompt.as_str().into(),
    ));
    let pi = Fixture::new(Answer::Model(
        pi_reply.as_str().into(),
        pi_prompt.as_str().into(),
    ));
    let google = Fixture::new(Answer::Model(
        google_reply.as_str().into(),
        google_prompt.as_str().into(),
    ));

    // Every value starts with PREFIX, which the host sweep looks for; every
    // route credential with `pfsecretroute`, so the box can be searched for
    // that, and for its Basic form's fixed start, without being told a
    // credential.
    let injected = format!("pfsecretrouteinject{}", random());
    let claude_login = format!("pfsecretrouteclaude{}", random());
    let pi_login = format!("pfsecretroutepi{}", random());
    let google_login = format!("pfsecretroutegoogle{}", random());
    let from = format!("pfsecretfrom{}", random());
    let penv = format!("pfsecretpenv{}", random());
    let op_env = format!("pfsecretop{}", random());
    // The GitHub route's Git credential, encoded by the host.
    let basic = base64(&format!("x-access-token:{claude_login}"));
    let secrets = [
        (injected.as_str(), "injected"),
        (claude_login.as_str(), "claude login"),
        (pi_login.as_str(), "pi login"),
        (google_login.as_str(), "google login"),
        (basic.as_str(), "github basic"),
        (from.as_str(), "from"),
        (penv.as_str(), "PINFOLD_ENV_"),
        (op_env.as_str(), "op"),
    ];
    let routes = &secrets[..5];
    // The Claude and GitHub login routes read one
    // 1Password reference, an env entry another, from a stand-in `op`
    // first on PATH. It refuses any other reference, printing a decoy.
    let (claude_reference, env_reference) = ("op://e2e/claude/token", "op://e2e/env/value");
    let missing_reference = "op://e2e/claude/missing";
    let decoy = format!("pfdecoy{}", random());
    let op = stand_in_op(
        &env,
        "op",
        &[
            (claude_reference, claude_login.as_str()),
            (env_reference, op_env.as_str()),
        ],
        &decoy,
    );
    // A literal is configuration: it is the file sweep's canary.
    let literal = format!("pfsecretliteral{}", random());
    let file = project.config_dir().join("pinfold.toml");
    let saved = fs::read_to_string(&file).unwrap();
    // The allowlist also names two routed hosts, one exactly and GitHub's by
    // `.suffix`: a routed host is terminated all the same.
    // Sabotage (run): in proxy.rs's `connect`, check the allowlist before
    // the routed set. The GitHub API then tunnels to the real host: the
    // credential query below gets the real host's 401, not 403.
    let configure = |claude_op: &str| {
        fs::write(
            &file,
            format!(
                "{saved}allow = [\"api.anthropic.com\", \".github.com\"]\n\
                 [env]\n\
                 E2E_FROM = {{ from = \"E2E_FROM_SOURCE\" }}\n\
                 E2E_OP = {{ from = \"{env_reference}\" }}\n\
                 E2E_LITERAL = \"{literal}\"\n\
                 [routes]\n\
                 \"inject.internal\" = {{ to = \"http://{}\", headers = {{ \"X-E2E-Key\" = {{ from = \"E2E_INJECTED\", prefix = \"Key \" }} }}, methods = [\"GET\"], paths = [\"/v1\"] }}\n\
                 \"claude.login\" = {{ login = \"claude\", from = \"{claude_op}\", to = \"http://{}\", methods = [\"POST\"], paths = [\"/v1\"] }}\n\
                 \"github.login\" = {{ login = \"github\", from = \"{claude_reference}\", to = \"http://{}\" }}\n\
                 \"openrouter.login\" = {{ login = \"pi\", provider = \"openrouter\", from = \"E2E_PI_LOGIN\", to = \"http://{}\" }}\n\
                 \"google.login\" = {{ login = \"pi\", provider = \"google\", from = \"E2E_GOOGLE_LOGIN\", to = \"http://{}\" }}\n",
                inject.route(),
                claude.route(),
                github.route(),
                pi.route(),
                google.route(),
            ),
        )
        .unwrap();
    };
    let launch = |args: &[&str]| {
        let mut command = project.command(args);
        command
            .env("E2E_FROM_SOURCE", &from)
            .env("E2E_INJECTED", &injected)
            .env("E2E_PI_LOGIN", &pi_login)
            .env("E2E_GOOGLE_LOGIN", &google_login)
            .env("PINFOLD_ENV_E2E_PENV", &penv);
        first_on_path(&mut command, &op);
        command
    };

    // Sabotage (run): in core/login.rs's `op_read`, ignore op's exit
    // status. The decoy is then the Claude token and `true` exits 0.
    // Sabotage (run): in `op_read`, put what op printed into the error.
    // The decoy is then on stderr.
    // A login route whose reference the stand-in refuses refuses the
    // start with none of op's output. Control: the session below, whose
    // configuration differs only in that route's reference.
    configure(missing_reference);
    let refused = run(&mut launch(&["--", "true"]), COMMAND);
    assert_eq!(refused.code, 125, "{refused:?}");
    assert_eq!(refused.stdout, "", "the refused launch's stdout");
    assert_eq!(
        exposed(&refused.stderr, &[(&decoy, "decoy")]),
        Vec::<String>::new(),
        "the refusal"
    );
    assert!(op_calls(&op).iter().any(|call| call == missing_reference));
    configure(claude_reference);

    // One session holds the box. Its argv carries the process sweep's
    // canary.
    let canary = format!("pfargv{}", random());
    let mut session = Client::spawn(launch(&["--", "sh", "-c", READER, &canary]));
    assert_eq!(session.line(), "started");
    let mut ask = |line: &str| session.ask(line);

    // Control: the `from`, `op` and `PINFOLD_ENV_` values arrive in the
    // box's environment, which holds no route credential.
    let environment = ask("env").join("\n");
    for (name, value) in [
        ("E2E_FROM", &from),
        ("E2E_PENV", &penv),
        ("E2E_OP", &op_env),
    ] {
        assert!(
            environment
                .lines()
                .any(|line| line == format!("{name}={value}")),
            "{name} does not hold its value in the box's env"
        );
    }
    // Sabotage (not run): in core/box.rs, where `PINFOLD_ALLOW` is added to
    // `plan.env`, also insert a route's resolved credential. `exposed` then
    // names that route.
    assert_eq!(
        exposed(&environment, routes),
        Vec::<String>::new(),
        "the box's env"
    );

    // The injecting route replaces the guest's own value, sent in another
    // letter case, and enforces optional `methods` and `paths` scoping.
    // Sabotage (not run): in proxy.rs's `forward`, compare the injected names
    // with `==`. The fixture then also receives the box's own `x-e2e-key`.
    // Sabotage (named): in proxy.rs's `check_scope`, skip the segment-boundary
    // check, `;` check, or percent-decoded traversal check, or stop stripping
    // `X-HTTP-Method-Override` in `route()`. An out-of-scope request then
    // reaches the injecting fixture (418) or the override header arrives.
    let curl =
        |args: &str| format!("curl -sS --max-time 20 -o /dev/null -w '%{{http_code}}\\n' {args}");
    assert_eq!(
        ask(&curl(
            "-H 'x-e2e-key: pfbox-inject' -H 'X-HTTP-Method-Override: DELETE' \
             -H 'X-Original-URL: /admin' http://inject.internal/v1/ok"
        )),
        ["418"]
    );
    assert_eq!(
        ask(&curl("http://inject.internal/v1")),
        ["418"],
        "exact prefix match"
    );
    assert_eq!(
        ask(&curl("'http://inject.internal/v1/ok?x=/../'")),
        ["418"],
        "query containing /../ is allowed"
    );
    let requests = inject.requests();
    assert_eq!(requests.len(), 3, "requests at the injecting fixture");
    assert!(
        requests[0].header("x-e2e-key") == [format!("Key {injected}")],
        "x-e2e-key is not the host's value alone"
    );
    assert_eq!(
        requests[0].header("x-http-method-override"),
        Vec::<&str>::new(),
        "method-override header was not stripped"
    );
    assert_eq!(
        requests[0].header("x-original-url"),
        Vec::<&str>::new(),
        "path-override header was not stripped"
    );
    for (args, label) in [
        ("-X POST http://inject.internal/v1/ok", "method"),
        ("http://inject.internal/v10/ok", "segment boundary"),
        (
            "--path-as-is http://inject.internal/v1/../secret",
            "raw dotdot",
        ),
        (
            "--path-as-is 'http://inject.internal/v1/..;/secret'",
            "matrix dotdot",
        ),
        (
            "--path-as-is http://inject.internal/v1/%2e%2e/secret",
            "encoded dotdot",
        ),
        (
            "--path-as-is http://inject.internal/v1/%2fsecret",
            "encoded slash",
        ),
    ] {
        assert_eq!(ask(&curl(args)), ["403"], "route scope refusal: {label}");
    }
    assert_eq!(
        inject.requests().len(),
        3,
        "out-of-scope requests must not reach the injecting fixture"
    );

    let log = env.state_home().join("pinfold/runs");
    let decisions = || -> Vec<serde_json::Value> {
        let mut lines = Vec::new();
        for run in fs::read_dir(&log).unwrap() {
            let path = run.unwrap().path().join("egress.jsonl");
            if let Ok(text) = fs::read_to_string(path) {
                lines.extend(json_lines(&text));
            }
        }
        lines
    };

    let scoped_refusals: Vec<_> = decisions()
        .into_iter()
        .filter(|line| {
            line["host"] == "inject.internal"
                && line["decision"] == "refused"
                && line["reason"] == "route scope"
        })
        .collect();
    assert_eq!(
        scoped_refusals.len(),
        6,
        "expected 6 route scope refusals in egress log: {scoped_refusals:?}"
    );

    // The GitHub route replaces the guest's own mixed-case Authorization
    // and drops its X-Api-Key at its hosts, over TLS the box trusts with no
    // client option. Git reaches the route through the generated rewrite
    // of a github.com remote; the fixture's answer fails the command.
    // Sabotage (run): in core/plan.rs's `Login::resolve`, put the github
    // token after `Basic ` unencoded. The Git request then holds the raw
    // value.
    // Sabotage (not run): in proxy.rs's `route`, set `login_policy` false.
    // The `access_token` query is then forwarded: curl prints 200, not 403.
    // Sabotage (run): in proxy.rs's `Rules`, serve the github names with
    // `login: false`. X-Api-Key then reaches the fixture, and the
    // credential query is forwarded: curl prints 200, not 403.
    // The query hides `access_token` behind a `;` separator, a percent
    // escape, mixed case and `_`, each of which the proxy must undo.
    assert_eq!(
        ask(
            "GIT_TERMINAL_PROMPT=0 git -c http.extraHeader='AuTHorization: Bearer pfbox-g' \
             -c http.extraHeader='X-Api-Key: pfbox-gk' \
             ls-remote https://github.com/e2e/repo.git >/dev/null 2>&1; echo ran"
        ),
        ["ran"]
    );
    let github_api = "-H 'AuTHorization: Bearer pfbox-h' -H 'X-Api-Key: pfbox-hk' \
                      'https://api.github.com/user";
    let before = decisions().len();
    let upstream = github.requests().len();
    assert_eq!(
        ask(&curl(&format!("{github_api}?per_page=2;Access%5Ftoken=x'"))),
        ["403"]
    );
    let lines = decisions()[before..].to_vec();
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert_eq!(
        (
            &lines[0]["host"],
            &lines[0]["decision"],
            &lines[0]["reason"]
        ),
        (
            &serde_json::json!("api.github.com"),
            &serde_json::json!("refused"),
            &serde_json::json!("login credential query")
        ),
        "{}",
        lines[0]
    );
    assert_eq!(
        github.requests().len(),
        upstream,
        "the refused query reached the fixture"
    );
    // Control: the same request with an ordinary query reaches the
    // fixture.
    assert_eq!(ask(&curl(&format!("{github_api}?per_page=2'"))), ["200"]);
    // A client follows the absolute `upload_url` the API returned, sending
    // its own credential again; it arrives with the host's alone.
    // Sabotage (run): in core/plan.rs's `Login::served`, drop
    // uploads.github.com. The upload then tunnels to the real host, which
    // answers 401, not the fixture's 200.
    assert_eq!(
        ask("cd /tmp && h='AuTHorization: Bearer pfbox-l' && \
             curl -sS --max-time 20 -o body -H \"$h\" https://api.github.com/user && \
             upload=$(sed 's/.*\"upload_url\":\"\\([^\"{]*\\).*/\\1/' body) && \
             curl -sS --max-time 20 -o /dev/null -w '%{http_code}\\n' -H \"$h\" \
             -H 'Content-Type: application/octet-stream' --data-binary e2e \"$upload?name=e2e\""),
        ["200"]
    );
    let requests = github.requests();
    let request = |part: &str| {
        requests
            .iter()
            .find(|request| request.target.contains(part))
            .unwrap_or_else(|| panic!("no request for {part} at the GitHub fixture"))
    };
    let upload = format!(
        "/api/uploads{}?name=e2e",
        GITHUB_UPLOAD.trim_start_matches("https://uploads.github.com")
    );
    assert!(
        only_bearer(request(&upload), &claude_login),
        "credential fields at the followed upload_url: {:?}",
        credential_fields(request(&upload))
    );
    let (git, api) = (request("/info/refs"), request("/api/v3/user?per_page"));
    assert!(
        credential_fields(git) == ["authorization"]
            && git.header("authorization") == [format!("Basic {basic}")],
        "the Git request's credential fields {:?} are not the host's Basic credential alone",
        credential_fields(git)
    );
    assert!(
        only_bearer(api, &claude_login),
        "credential fields at the GitHub API: {:?}",
        credential_fields(api)
    );

    // Through the Pi login route the guest's mixed-case duplicates of
    // fixed-list fields are dropped, with no Connection field naming them.
    // Each request posts the Pi fixture's prompt, so the fixture's 200 also
    // shows the body arrived.
    let completions = "https://openrouter.ai/api/v1/chat/completions";
    let forged = format!(
        "-d '{pi_prompt}' \
         -H 'authorization: Bearer pfbox-a' -H 'AUTHORIZATION: Bearer pfbox-b' \
         -H 'x-api-key: pfbox-c' -H 'X-API-KEY: pfbox-d' \
         -H 'X-E2E-Nominated: pfbox-n'"
    );
    // A field off the fixed list that no Connection field names passes
    // unchanged.
    assert_eq!(ask(&curl(&format!("{forged} {completions}"))), ["200"]);
    let requests = pi.requests();
    assert_eq!(requests.len(), 1, "requests at the Pi fixture");
    assert!(
        only_bearer(&requests[0], &pi_login),
        "credential fields at the Pi fixture: {:?}",
        credential_fields(&requests[0])
    );
    assert_eq!(requests[0].header("x-e2e-nominated"), ["pfbox-n"]);

    // A Connection field nominating that field, off the fixed list, in
    // another letter case, removes it. Nominating Authorization too does
    // not suppress the host's.
    assert_eq!(
        ask(&curl(&format!(
            "-d '{pi_prompt}' -H 'Authorization: Bearer pfbox-f' \
             -H 'X-E2E-Nominated: pfbox-n' -H 'Connection: x-e2e-NOMINATED, Authorization' \
             {completions}"
        ))),
        ["200"]
    );
    let requests = pi.requests();
    assert_eq!(requests.len(), 2, "requests at the Pi fixture");
    assert_eq!(
        requests[1].header("x-e2e-nominated"),
        Vec::<&str>::new(),
        "the nominated field"
    );
    assert!(
        only_bearer(&requests[1], &pi_login),
        "credential fields at the Pi fixture: {:?}",
        credential_fields(&requests[1])
    );

    // Through the Claude login route too, the guest's own Authorization and
    // X-Api-Key are dropped, the host's Bearer alone arrives, and `methods`
    // and `paths` scoping is enforced over TLS. The same `login_removals`
    // sabotage as above makes credential stripping fail.
    // Sabotage (named): drop `scope` in the login arm of `Rules::new` in
    // proxy.rs. Out-of-scope TLS requests then reach the Claude fixture.
    assert_eq!(
        ask(&curl(&format!(
            "-d '{claude_prompt}' -H 'AuThorization: Bearer pfbox-ca' \
             -H 'x-API-key: pfbox-ck' https://api.anthropic.com/v1/messages"
        ))),
        ["200"]
    );
    let claude_before = decisions().len();
    for (args, label) in [
        ("https://api.anthropic.com/v1/messages", "login TLS method"),
        (
            &format!("-d '{claude_prompt}' https://api.anthropic.com/v2/messages"),
            "login TLS path",
        ),
    ] {
        assert_eq!(ask(&curl(args)), ["403"], "route scope refusal: {label}");
    }
    let claude_refusals: Vec<_> = decisions()[claude_before..]
        .iter()
        .filter(|line| {
            line["host"] == "api.anthropic.com"
                && line["decision"] == "refused"
                && line["reason"] == "route scope"
        })
        .cloned()
        .collect();
    assert_eq!(
        claude_refusals.len(),
        2,
        "expected 2 TLS login route scope refusals: {claude_refusals:?}"
    );
    let requests = claude.requests();
    assert_eq!(requests.len(), 1, "requests at the Claude fixture");
    assert!(
        only_bearer(&requests[0], &claude_login),
        "credential fields at the Claude fixture: {:?}",
        credential_fields(&requests[0])
    );

    // Through the Google Pi login route too, forged headers (including
    // X-Goog-Api-Key) and `?key=` queries are refused/stripped, while `?alt=sse`
    // succeeds with only the host's `x-goog-api-key`.
    let google_url = "https://generativelanguage.googleapis.com/v1beta/models/gemini-2.5-flash:streamGenerateContent";
    let google_before = decisions().len();
    let google_upstream = google.requests().len();
    assert_eq!(
        ask(&curl(&format!(
            "-d '{google_prompt}' '{google_url}?key=pfbox'"
        ))),
        ["403"]
    );
    let google_lines = decisions()[google_before..].to_vec();
    assert_eq!(google_lines.len(), 1, "{google_lines:?}");
    assert_eq!(
        (
            &google_lines[0]["host"],
            &google_lines[0]["decision"],
            &google_lines[0]["reason"]
        ),
        (
            &serde_json::json!("generativelanguage.googleapis.com"),
            &serde_json::json!("refused"),
            &serde_json::json!("login credential query")
        ),
        "{}",
        google_lines[0]
    );
    assert_eq!(
        google.requests().len(),
        google_upstream,
        "the refused Google query reached the fixture"
    );
    assert_eq!(
        ask(&curl(&format!(
            "-d '{google_prompt}' \
             -H 'X-Goog-Api-Key: pfbox-ga' -H 'Authorization: Bearer pfbox-gb' \
             -H 'X-E2E-Nominated: pfbox-gn' -H 'Connection: x-e2e-nominated' \
             '{google_url}?alt=sse'"
        ))),
        ["200"]
    );
    let requests = google.requests();
    assert_eq!(requests.len(), 1, "requests at the Google fixture");
    assert!(
        only_credential(&requests[0], "x-goog-api-key", &google_login),
        "credential fields at the Google fixture: {:?}",
        credential_fields(&requests[0])
    );
    assert_eq!(
        requests[0].header("x-e2e-nominated"),
        Vec::<&str>::new(),
        "the nominated field on Google route"
    );

    // Control: Claude and Pi each complete one exchange with their fixture
    // through the generated configuration, which sends the host credential
    // only.
    for (agent, fixture, prompt, reply, header, expected_value, path) in [
        (
            "claude -p",
            &claude,
            &claude_prompt,
            &claude_reply,
            "authorization",
            format!("Bearer {claude_login}"),
            "/v1/messages",
        ),
        (
            "pi -p --provider openrouter --model openai/gpt-4o-mini",
            &pi,
            &pi_prompt,
            &pi_reply,
            "authorization",
            format!("Bearer {pi_login}"),
            "/api/v1/chat/completions",
        ),
        (
            "pi -p --provider google --model gemini-2.5-flash --no-session --no-tools",
            &google,
            &google_prompt,
            &google_reply,
            "x-goog-api-key",
            google_login.clone(),
            "/v1beta/models/gemini-2.5-flash:streamGenerateContent",
        ),
    ] {
        let seen = fixture.requests().len();
        assert_eq!(
            ask(&format!(
                "timeout 100 {agent} 'Reply to {prompt}.'; echo \"exit $?\""
            )),
            [reply.as_str(), "exit 0"],
            "{agent}"
        );
        let requests = fixture.requests()[seen..].to_vec();
        // Paths only: a query is the guest's and could carry anything.
        let paths: Vec<&str> = requests
            .iter()
            .map(|request| request.target.split('?').next().unwrap_or_default())
            .collect();
        assert!(paths.contains(&path), "{agent}: {paths:?}");
        for (request, path) in requests.iter().zip(&paths) {
            assert!(
                only_credential(request, header, &expected_value),
                "{agent} at {path}: credential fields {:?}",
                credential_fields(request)
            );
        }
    }

    // No file the box can read, its home disk included, holds a route
    // credential: the box prints every `pfsecretroute` word it finds, plain
    // or hex in either case, and the test compares them. The canary on the
    // home disk shows the search reads it. Searched: every top-level entry,
    // hidden ones included, and /dev/shm. Skipped: /proc, /sys and the rest
    // of /dev, which are the kernel's views, not files; top-level symlinks,
    // whose targets are searched; files box work may not read (No
    // privilege: the host uid, no capabilities, `no_new_privs`); and
    // sockets, which hold no bytes. Any other grep error fails the test.
    let found = ask(&format!(
        "printf pfsecretroutecanary > \"$HOME/e2e-canary\" && sync; set -- /dev/shm; \
         for d in /* /.[!.]* /..?*; do case $d in /proc|/sys|/dev) continue ;; esac; \
         [ -e \"$d\" ] && [ ! -L \"$d\" ] && set -- \"$@\" \"$d\"; done; \
         words=$(grep -rhoai -D skip -e 'pfsecretroute[0-9a-z]*' -e '{}[0-9a-f]*' \
         -e '{}[0-9a-z+/=]*' -e '{}[0-9a-f]*' \"$@\" \
         2>/tmp/e2e-grep-errors); status=$?; printf '%s\\n' \"$words\" | sort -u; \
         grep -v -e ': Permission denied$' -e ': No such device or address$' \
         /tmp/e2e-grep-errors | sed 's/^/error /'; echo \"grep $status\"",
        hex("pfsecretroute"),
        basic_start(),
        hex(&basic_start()),
    ));
    let errors: Vec<&String> = found
        .iter()
        .filter(|line| line.starts_with("error "))
        .collect();
    assert!(
        errors.is_empty() && matches!(found.last().map(String::as_str), Some("grep 0" | "grep 2")),
        "the box search: {errors:?} {:?}",
        found.last()
    );
    assert!(
        found.iter().any(|word| word == "pfsecretroutecanary"),
        "the canary is not found"
    );
    // Sabotage (named): in core/box.rs, write only the GitHub route's
    // resolved Basic header value to a box-readable file. Upstream headers stay correct;
    // only this search finds it.
    assert_eq!(
        exposed(&found.join("\n"), routes),
        Vec::<String>::new(),
        "box files"
    );

    // On the host, no secret is in any process's argv while the session
    // runs; the session's own canary is.
    let ps = run(Command::new("ps").args(["-axww", "-o", "args"]), COMMAND);
    assert_eq!(ps.code, 0, "ps exit {}", ps.code);
    assert!(ps.stdout.contains(&canary), "ps shows no client argv");
    // Sabotage (not run): in pi/session.rs's `spawn_owner`, pass a `from`
    // value as an argument. `ps` then lists it.
    assert_eq!(
        exposed(&ps.stdout, &secrets),
        Vec::<String>::new(),
        "host argv"
    );

    // Nor in any file under the state, config or cache roots, the egress
    // log included. The home disk and the `/tmp` scratch image, which box
    // work writes, may hold the `from`, `op` and `PINFOLD_ENV_` values the
    // box has; they are searched for route credentials. Every image
    // pinfold writes itself is searched for every secret. The
    // configuration's literal is found, in its file only, and the box's
    // synced canary on the home disk: the sweep reads disk images.
    // Sabotage (not run, test side): this is the sweep's positive
    // control. An `extents` that returns no range for an `.ext4` file
    // leaves the canary unfound; so would a home disk the guest's sync does
    // not reach (not run).
    let home = project.config()["project"]["disks"]["home"]
        .as_str()
        .map(|name| env.state_home().join(format!("pinfold/disks/{name}.ext4")))
        .expect("home disk");
    let boxes = env.state_home().join("pinfold/boxes");
    let roots = [
        env.state_home().to_path_buf(),
        env.config_home().to_path_buf(),
        env.cache_home().to_path_buf(),
    ];
    let mut needles = Vec::new();
    for (value, label) in secrets {
        needles.push(Needle {
            bytes: value.as_bytes().to_vec(),
            label: label.to_string(),
        });
        needles.push(Needle {
            bytes: hex(value).into_bytes(),
            label: format!("{label} hex"),
        });
    }
    needles.push(Needle {
        bytes: literal.clone().into_bytes(),
        label: "literal".to_string(),
    });
    needles.push(Needle {
        bytes: b"pfsecretroutecanary".to_vec(),
        label: "canary".to_string(),
    });
    // Sabotage (named): in core/box.rs's `launch_record`, add only the
    // GitHub route's resolved Basic header value. Upstream headers stay correct; only
    // the Basic needle finds it.
    let prefixes = [
        PREFIX.to_string(),
        hex(PREFIX),
        basic_start(),
        hex(&basic_start()),
    ];
    let mut found = BTreeSet::new();
    for root in roots {
        sweep(&root, &prefixes, &needles, &mut found);
    }
    found.retain(|(path, label)| {
        !(box_writes(path, &home, &boxes)
            && (label.starts_with("from")
                || label.starts_with("PINFOLD_ENV_")
                || label.starts_with("op")))
    });
    assert_eq!(
        found,
        BTreeSet::from([
            (file.clone(), "literal".to_string()),
            (home, "canary".to_string()),
        ]),
        "files holding a secret, the literal or the canary"
    );

    session.finish();
}
