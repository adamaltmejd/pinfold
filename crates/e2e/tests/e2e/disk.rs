//! Guarantees 11 and 45: a disk outlives its box, attaches to one writer
//! at a time, is not read while unclean and returns freed blocks at stop;
//! export writes only a new destination.

use std::fs;
use std::io::Write;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::thread;

use e2e::{BoxUp, COMMAND, TestEnv, base_image, box_name, hold_maintenance, json_lines, run};
use serde_json::{Value, json};

/// A box with one disk at `/data`.
fn spec(name: &str, disk: &str, readonly: bool) -> Value {
    json!({
        "name": name,
        "image": base_image(),
        "disks": [{ "name": disk, "guest": "/data", "size": "1G", "readonly": readonly }],
    })
}

/// The reason `up` gave instead of `ready`.
fn refusal(started: Result<BoxUp, Value>) -> String {
    let line = match started {
        Ok(up) => panic!("came ready instead of refused: {}", up.ready()),
        Err(line) => line,
    };
    assert_eq!(line["event"], "refused", "{line}");
    line["reason"].as_str().unwrap_or_default().to_string()
}

#[test]
fn disks_persist_and_attach_exclusively() {
    // Sabotage (run): delete the `disk-unclean` refusal in core/disk.rs's
    // `claim`. The read-only attachment after the prune then comes ready.
    // Sabotage (run): open each writable root in init's
    // `unmount` instead of at mount; PID 1 cannot open the private root.
    // Sabotage (run): stop init's `trim` after its first range. One range
    // is 128 MiB, under the 240 MiB the check needs, wherever the file sits.
    // Sabotage (not run): in core/disk.rs's `resize`, drop the attachment,
    // unclean, or shrink guard; `disk resize` then succeeds instead of
    // refusing `disk-in-use`, `disk-unclean`, or `spec`.
    // Sabotage (not run): in init/formatter.rs's `RESIZE`, skip
    // `resize2fs`; the guest `stat -f` size stays below 1 GiB after resize.
    // The writable recovery run, `disk resize` to 2G, and the read-only run
    // after it are the positive controls; the image's growth by the written
    // file is the reclaim's.
    base_image();
    let env = TestEnv::new("disk-attach");
    let disk = format!("e2e-{}-attach", std::process::id());
    let (first, second) = (box_name("attach-a"), box_name("attach-b"));

    // Two writable `up`s race for one new disk.
    // Sabotage (not run): in core/disk.rs's `claim`, drop the holder check
    // that refuses a disk another box attaches. Both `up`s then come ready.
    let (a, b) = thread::scope(|scope| {
        let a = scope.spawn(|| env.start(&spec(&first, &disk, false)));
        let b = scope.spawn(|| env.start(&spec(&second, &disk, false)));
        (a.join().unwrap(), b.join().unwrap())
    });
    let (writer, writer_name, refused) = match (a, b) {
        (Ok(up), Err(line)) => (up, &first, line),
        (Err(line), Ok(up)) => (up, &second, line),
        (a, b) => panic!(
            "exactly one writer must run: {:?}, {:?}",
            a.map(|_| "ready"),
            b.map(|_| "ready")
        ),
    };
    assert_eq!(refusal(Err(refused)), "disk-in-use");

    let marker = format!("pf-disk-{}", std::process::id());
    let write = env.exec(
        writer_name,
        &[
            "sh",
            "-c",
            "echo \"$1\" > /data/marker && sync",
            "sh",
            &marker,
        ],
    );
    assert_eq!(write.code, 0, "{write:?}");

    // The dead writer's claim pins the disk until a prune retires it; then
    // the disk is unclean until a writable run ends.
    let reader = box_name("attach-reader");
    let hold = hold_maintenance();
    let dead = writer.kill_owner();
    // Sabotage (not run): the same holder check, dropped, lets the
    // read-only attachment through to the unclean check, which refuses
    // `disk-unclean`, not `disk-in-use`.
    assert_eq!(
        refusal(env.start(&spec(&reader, &disk, true))),
        "disk-in-use"
    );
    // Nor is the disk removed while the dead box's claim stands.
    // Sabotage (not run): in core/disk.rs's `remove`, skip a holder
    // whose `name_alive` is false. `disk rm` then removes the disk and
    // exits 0. The same skip in `record_attachments` is caught above.
    let rm = |env: &TestEnv| {
        let out = run(env.command().args(["disk", "rm", &disk, "--json"]), COMMAND);
        (out.code, json_lines(&out.stdout))
    };
    let (code, lines) = rm(&env);
    assert_eq!(code, 1, "{lines:?}");
    assert_eq!(
        (&lines[0]["event"], &lines[0]["reason"]),
        (&json!("refused"), &json!("disk-in-use")),
        "{}",
        lines[0]
    );
    let resize = |env: &TestEnv, size: &str| {
        let out = run(
            env.command()
                .args(["disk", "resize", &disk, size, "--json"]),
            COMMAND,
        );
        (out.code, json_lines(&out.stdout))
    };
    let (code, lines) = resize(&env, "2G");
    assert_eq!(code, 1, "{lines:?}");
    assert_eq!(
        (&lines[0]["event"], &lines[0]["reason"]),
        (&json!("refused"), &json!("disk-in-use")),
        "{}",
        lines[0]
    );
    let pruned = run(env.command().args(["box", "prune"]), COMMAND);
    assert_eq!(pruned.code, 0, "{pruned:?}");
    assert_eq!(
        refusal(env.start(&spec(&reader, &disk, true))),
        "disk-unclean"
    );
    let (code, lines) = resize(&env, "2G");
    assert_eq!(code, 1, "{lines:?}");
    assert_eq!(
        (&lines[0]["event"], &lines[0]["reason"]),
        (&json!("refused"), &json!("disk-unclean")),
        "{}",
        lines[0]
    );
    // Only now: the guard's cleanup could itself retire the claim.
    drop(hold);
    drop(dead);

    // Control: the next box to attach the disk reads the writer's file.
    let read = |name: &str| {
        let out = env.exec(name, &["cat", "/data/marker"]);
        assert_eq!(out.code, 0, "{out:?}");
        out.stdout.trim().to_string()
    };
    let recovery = env.up(&spec(&first, &disk, false));
    assert_eq!(read(&first), marker);

    // The recovery run writes and deletes a file, then makes the disk's
    // root private. The stop returns the freed blocks to the host.
    let image = env
        .state_home()
        .join("pinfold/disks")
        .join(format!("{disk}.ext4"));
    let allocated = || fs::metadata(&image).unwrap().blocks() * 512;
    // Blocks a file reuses were already allocated, so both checks allow a
    // sixteenth of slack.
    const FILL: u64 = 256 << 20;
    const MOVED: u64 = FILL * 15 / 16;
    let deleted = {
        let base = allocated();
        let out = env.exec(
            &first,
            &[
                "sh",
                "-c",
                "head -c \"$1\" /dev/urandom > /data/fill && sync",
                "sh",
                &FILL.to_string(),
            ],
        );
        assert_eq!(out.code, 0, "{out:?}");
        let written = allocated();
        assert!(written >= base + MOVED, "{base} -> {written}");
        let out = env.exec(
            &first,
            &["sh", "-c", "rm /data/fill && chmod 700 /data && sync"],
        );
        assert_eq!(out.code, 0, "{out:?}");
        allocated()
    };

    drop(recovery);
    let stopped = allocated();
    assert!(stopped + MOVED <= deleted, "{deleted} -> {stopped}");

    // Grow the clean stopped 1G disk to 2G offline and refuse shrinking back
    // to 1G.
    let (code, lines) = resize(&env, "2G");
    assert_eq!(code, 0, "{lines:?}");
    assert_eq!(fs::metadata(&image).unwrap().len(), 2u64 << 30);
    let (code, lines) = resize(&env, "1G");
    assert_eq!(code, 1, "{lines:?}");
    assert_eq!(
        (&lines[0]["event"], &lines[0]["reason"]),
        (&json!("refused"), &json!("spec")),
        "{}",
        lines[0]
    );
    assert_eq!(fs::metadata(&image).unwrap().len(), 2u64 << 30);

    // After the writable run ends with `down`, a read-only one comes up
    // and reads the file the trim kept and the expanded ext4 filesystem.
    let reading = env.up(&spec(&reader, &disk, true));
    assert_eq!(read(&reader), marker);
    let fs_stat = env.exec(&reader, &["stat", "-f", "-c", "%b %S", "/data"]);
    assert_eq!(fs_stat.code, 0, "{fs_stat:?}");
    let mut parts = fs_stat.stdout.split_whitespace();
    let blocks: u64 = parts.next().unwrap().parse().unwrap();
    let block_size: u64 = parts.next().unwrap().parse().unwrap();
    assert!(
        blocks * block_size > (1536u64 << 20),
        "ext4 filesystem did not grow: {} bytes",
        blocks * block_size
    );
    drop(reading);
    assert!(
        image.exists(),
        "{} after the read-only box",
        image.display()
    );
    let (code, lines) = rm(&env);
    assert_eq!(code, 0, "{lines:?}");
    assert!(!image.exists(), "{} after disk rm", image.display());
}

fn mode(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
}

#[test]
fn disk_export_writes_only_a_new_destination() {
    // Sabotage (run): in core/disk_export.rs's `Staging::new`, drop
    // AT_SYMLINK_NOFOLLOW from the `fstatat`, and publish with plain
    // `renameat`. The dangling link at the destination then passes the
    // check, and the rename fails without naming `destination-exists`.
    // Sabotage (run): in `receive`, after `symlinkat`, `fchmodat` the new
    // link to 0644 without AT_SYMLINK_NOFOLLOW. The 0600 host target then
    // becomes 0644.
    // Sabotage: in core/cp.rs, skip the `!options.force` check or follow
    // symlinks on box->host copy; in init/bootstrap.rs, omit writing
    // `/etc/pinfold/status.json`.
    // The export into a new destination, live `pinfold cp` (both directions,
    // `--force`, `-`, and `NAME:path`), and stopped-project refusal are the
    // positive controls.
    base_image();
    let env = TestEnv::new("export");
    let disk = format!("e2e-{}-export", std::process::id());
    let root = env.root().to_path_buf();

    // A host file the box links to, mode 0600, so a mode normalization
    // that follows the link changes it.
    let target = root.join("host-target");
    fs::write(&target, "host\n").unwrap();
    fs::set_permissions(&target, fs::Permissions::from_mode(0o600)).unwrap();
    let before = fs::metadata(&target).unwrap();

    let name = box_name("export");
    let up = env.up(&spec(&name, &disk, false));
    let made = env.exec(
        &name,
        &[
            "sh",
            "-c",
            "ln -s \"$1\" /data/link && printf '#!/bin/sh\\n' > /data/tool && chmod 755 /data/tool \
             && sync",
            "sh",
            target.to_str().unwrap(),
        ],
    );
    assert_eq!(made.code, 0, "{made:?}");
    drop(up);

    let export = |dest: &Path| {
        let out = run(
            env.command()
                .args(["disk", "export", &disk])
                .arg(dest)
                .arg("--json"),
            COMMAND,
        );
        (out.code, json_lines(&out.stdout), out.stderr)
    };

    // An existing destination that is a dangling symlink: a check that
    // follows it finds nothing there.
    let existing = root.join("existing");
    let absent = root.join("absent");
    std::os::unix::fs::symlink(&absent, &existing).unwrap();
    let inode = fs::symlink_metadata(&existing).unwrap().ino();
    let (code, lines, stderr) = export(&existing);
    assert_eq!(code, 1, "{lines:?} {stderr}");
    assert!(
        stderr
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
            .any(|word| word == "destination-exists"),
        "{stderr}"
    );
    assert_eq!(fs::symlink_metadata(&existing).unwrap().ino(), inode);
    assert_eq!(fs::read_link(&existing).unwrap(), absent);

    // Control: a new destination.
    let dest = root.join("exported");
    let (code, lines, _) = export(&dest);
    assert_eq!(code, 0, "{lines:?}");
    let link = dest.join("link");
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&link).unwrap(), target);
    assert_eq!(
        (
            mode(&dest.join("tool")),
            fs::read(dest.join("tool")).unwrap()
        ),
        (0o755, b"#!/bin/sh\n".to_vec())
    );
    let after = fs::metadata(&target).unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"host\n");
    assert_eq!(
        (
            after.ino(),
            after.mtime(),
            after.mtime_nsec(),
            mode(&target)
        ),
        (
            before.ino(),
            before.mtime(),
            before.mtime_nsec(),
            before.permissions().mode() & 0o7777
        )
    );

    // Live `pinfold cp` and `/etc/pinfold/status.json` in a disk project.
    let project = e2e::Project::new(&env, "cpproj");
    fs::write(
        project.config_dir().join("pinfold.toml"),
        "profile = \"base\"\nmounts = [{ host = \".\", kind = \"disk\" }]\n",
    )
    .unwrap();

    // Control: `pinfold cp` against a stopped project refuses without starting.
    let stopped_cp = project.pinfold(&["cp", ":missing", "-"]);
    assert_eq!(stopped_cp.code, 1, "{stopped_cp:?}");

    project.pinfold(&["start"]).ok("start cpproj");

    // Verify read-only `/etc/pinfold/status.json`.
    let status_out = project
        .pinfold(&["--", "cat", "/etc/pinfold/status.json"])
        .ok("read status.json");
    let status: serde_json::Value =
        serde_json::from_str(&status_out).expect("status.json is valid JSON");
    assert_eq!(status["project"]["name"], "cpproj");
    assert_eq!(status["project"]["mount"], "disk");
    assert_eq!(status["project"]["path"], "/work/cpproj");
    let ro = project.pinfold(&["--", "sh", "-c", "echo x > /etc/pinfold/status.json"]);
    assert_ne!(ro.code, 0, "status.json must be read-only");

    // Host -> box: directory copy and stdin streaming.
    let in_dir = root.join("in-dir");
    fs::create_dir(&in_dir).unwrap();
    fs::write(in_dir.join("note.txt"), "hello\n").unwrap();
    fs::write(in_dir.join("run.sh"), "#!/bin/sh\n").unwrap();
    fs::set_permissions(in_dir.join("run.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    project
        .pinfold(&["cp", in_dir.to_str().unwrap(), ":in-dir"])
        .ok("cp dir to box");
    let check_in = project
        .pinfold(&["--", "cat", "in-dir/note.txt"])
        .ok("read copied file");
    assert_eq!(check_in, "hello");

    let mut stdin_cmd = project.command(&["cp", "-", ":streamed.txt"]);
    stdin_cmd
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = stdin_cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(b"from-stdin\n")
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{out:?}");

    // Box -> host: directory with executable + symlink to 0600 host target.
    project
        .pinfold(&[
            "--",
            "sh",
            "-c",
            "mkdir -p out-dir && ln -s \"$1\" out-dir/link && printf '#!/bin/sh\\n' > out-dir/tool && chmod 755 out-dir/tool",
            "sh",
            target.to_str().unwrap(),
        ])
        .ok("prepare out-dir");
    let cp_out = root.join("cp-out");
    project
        .pinfold(&["cp", ":out-dir", cp_out.to_str().unwrap()])
        .ok("cp dir from box");
    assert!(
        fs::symlink_metadata(cp_out.join("link"))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(cp_out.join("link")).unwrap(), target);
    assert_eq!(mode(&cp_out.join("tool")), 0o755);
    assert_eq!(mode(&target), 0o600);

    // Overwrite refused without --force, allowed with --force.
    let dup = root.join("dup.txt");
    fs::write(&dup, "old\n").unwrap();
    let refused = project.pinfold(&["cp", ":streamed.txt", dup.to_str().unwrap()]);
    assert_eq!(refused.code, 1, "{refused:?}");
    assert!(
        refused
            .stderr
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
            .any(|word| word == "destination-exists"),
        "{}",
        refused.stderr
    );
    assert_eq!(fs::read(&dup).unwrap(), b"old\n");
    project
        .pinfold(&["cp", "--force", ":streamed.txt", dup.to_str().unwrap()])
        .ok("cp --force");
    assert_eq!(fs::read(&dup).unwrap(), b"from-stdin\n");

    // Box -> stdout (`-`).
    let stdout_cp = project
        .pinfold(&["cp", ":streamed.txt", "-"])
        .ok("cp to stdout");
    assert_eq!(stdout_cp, "from-stdin");

    // Copy by `NAME:path` from outside the project directory.
    let outside = root.join("outside.txt");
    let named = run(
        env.command().current_dir(&root).args([
            "cp",
            "cpproj:streamed.txt",
            outside.to_str().unwrap(),
        ]),
        COMMAND,
    );
    assert_eq!(named.code, 0, "{named:?}");
    assert_eq!(fs::read(&outside).unwrap(), b"from-stdin\n");
}
