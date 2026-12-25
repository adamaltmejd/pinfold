//! Guarantees 11 and 45: a disk outlives its box, attaches to one writer
//! at a time, is not read after a crash until a writable mount recovers it
//! and returns deleted space as the box runs, and its box pauses before the
//! Mac volume is full; export writes only a new destination.

use std::fs;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Instant;

use e2e::{
    BoxUp, COMMAND, Client, TestEnv, base_image, box_name, hold_maintenance, in_drop, json_lines,
    run,
};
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

/// Rename the regular files of the running box's claim away. Returns each
/// file's old and new path.
fn hide_claim(name: &str) -> Vec<(PathBuf, PathBuf)> {
    let host = |tool: &str, args: &[&str]| {
        let out = run(Command::new(tool).args(args), COMMAND).ok(tool);
        PathBuf::from(out.trim())
    };
    let user = host("getconf", &["DARWIN_USER_DIR"]);
    let boot = host("sysctl", &["-n", "kern.bootsessionuuid"]);
    let files: Vec<PathBuf> = fs::read_dir(user.join("pinfold").join(boot))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| fs::symlink_metadata(path).is_ok_and(|file| file.is_file()))
        .collect();
    let owner = files
        .iter()
        .find(|path| {
            fs::read(path)
                .ok()
                .and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
                .is_some_and(|record| record["name"] == name)
        })
        .unwrap_or_else(|| panic!("no claim names {name}"));
    let mut hidden = Vec::new();
    for file in files.iter().filter(|p| p.file_stem() == owner.file_stem()) {
        // Not `.owner` last: that suffix is what lists a claim.
        let to = file.with_added_extension("e2e-hidden");
        fs::rename(file, &to).unwrap();
        hidden.push((file.clone(), to));
    }
    assert!(hidden.len() > 1, "lock and record: {hidden:?}");
    hidden
}

/// A small Mac volume of its own, mounted over a test's state root.
struct Volume(PathBuf);

impl Volume {
    fn new(env: &TestEnv) -> Volume {
        let image = env.root().join("volume.sparseimage");
        let hdiutil = |args: &[&str], path: &Path| {
            run(Command::new("hdiutil").args(args).arg(path), COMMAND).ok("hdiutil");
        };
        let create = ["create", "-size", "9g", "-type", "SPARSE", "-fs", "APFS"];
        hdiutil(&create, &image);
        let at = env.state_home().to_str().unwrap();
        hdiutil(&["attach", "-nobrowse", "-mountpoint", at], &image);
        // It owns the mount before anything else can fail.
        let volume = Volume(env.state_home().to_path_buf());
        // Spend the new root's daily pass now.
        let _hold = hold_maintenance();
        run(env.command().args(["disk", "list", "--json"]), COMMAND).ok("pinfold disk list");
        volume
    }

    /// Leave 4 GiB free, below the 5 GiB at which boxes pause. The space is
    /// reserved, not written.
    fn fill(&self) {
        let volume = nix::sys::statfs::statfs(&self.0).unwrap();
        let free = volume.blocks_available() * u64::from(volume.block_size());
        let file = fs::File::create(self.0.join("filler")).unwrap();
        let mut store = nix::libc::fstore_t {
            fst_flags: nix::libc::F_ALLOCATEALL,
            fst_posmode: nix::libc::F_PEOFPOSMODE,
            fst_offset: 0,
            fst_length: (free - (4 << 30)) as i64,
            fst_bytesalloc: 0,
        };
        // SAFETY: an open file and a valid fstore_t.
        let result =
            unsafe { nix::libc::fcntl(file.as_raw_fd(), nix::libc::F_PREALLOCATE, &mut store) };
        assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
    }

    fn clear(&self) {
        fs::remove_file(self.0.join("filler")).unwrap();
    }
}

impl Drop for Volume {
    fn drop(&mut self) {
        let mut detach = Command::new("hdiutil");
        detach.args(["detach", "-force"]).arg(&self.0);
        if let Err(error) = in_drop(move || match run(&mut detach, COMMAND) {
            out if out.code == 0 => Ok(()),
            out => Err(format!("{out:?}")),
        }) {
            eprintln!("e2e: {} is still mounted: {error}", self.0.display());
        }
    }
}

/// At zero free space on the Mac, VZ fails a box's writes behind its page
/// cache, so a box must stop running before that.
fn pauses_before_the_mac_is_full() {
    // Sabotage (run): in core/runtime/vz/boxes.rs's `watch_vm`, drop the
    // `space.check` call. The box then never reports its pause.
    // Sabotage (run): in its `down`, drop `keep_awake`. The stop of the
    // paused box then fails its unmount and exits 1.
    let env = TestEnv::new("disk-full");
    let volume = Volume::new(&env);
    let disk = format!("e2e-{}-full", std::process::id());
    let name = box_name("full");
    // A command the paused box holds back, once its client says so.
    let held = |text: &str| {
        let mut command = env.command();
        command.args(["box", "exec", &name, "--"]).args([
            "sh",
            "-c",
            &format!("echo {text} >> /data/file"),
        ]);
        let client = Client::spawn_stderr(command);
        client.line();
        client
    };
    let up = env.up(&spec(&name, &disk, false));
    volume.fill();
    up.reported();
    let first = held("first");
    volume.clear();
    // Control: the held command runs once space is back.
    assert_eq!(first.finish(), 0);

    // Stopping is how a user frees space, so it works while paused, and
    // keeps the write the box never synced. A command whose client left
    // before the box resumed never runs.
    volume.fill();
    up.reported();
    drop(held("second"));
    drop(up);
    volume.clear();
    let _up = env.up(&spec(&name, &disk, true));
    assert_eq!(env.exec(&name, &["cat", "/data/file"]).ok("cat"), "first");
}

#[test]
fn disks_persist_and_attach_exclusively() {
    // Sabotage (run by hand): in init/bootstrap.rs, mount read-only XFS
    // attachments with `norecovery`. The read-only attachment after
    // `box down` then comes ready.
    // Sabotage (run by hand): in init/bootstrap.rs, mount XFS attachments
    // without `discard`. The running box's image then never shrinks.
    // Sabotage (not run): in core/disk.rs's `resize`, drop the attachment or
    // shrink guard; `disk resize` then succeeds instead of refusing
    // `disk-in-use` or `spec`.
    // Sabotage (run): in init/formatter.rs's `RESIZE`, skip `xfs_growfs`;
    // the guest `stat -f` size stays below 1 GiB after resize.
    // `disk resize` to 2G, the writable runs and the read-only run after them
    // are the positive controls; the image's growth by the written file is
    // the reclaim's.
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

    // The dead writer's claim pins the disk until `box down` retires it; then
    // the disk is not read until a writable mount replays its log.
    let reader = box_name("attach-reader");
    let hold = hold_maintenance();
    let dead = writer.kill_owner();
    // Sabotage (not run): the same holder check, dropped, lets the
    // read-only attachment through to the guest, which fails it as
    // `disk-unclean` instead of refusing `disk-in-use`.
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
    let down = run(env.command().args(["box", "down", writer_name]), COMMAND);
    assert_eq!(down.code, 0, "{down:?}");
    let line = match env.start(&spec(&reader, &disk, true)) {
        Ok(up) => panic!("read a crashed box's disk: {}", up.ready()),
        Err(line) => line,
    };
    assert_eq!(line["event"], "failed", "{line}");
    let detail = line["detail"].as_str().unwrap_or_default();
    assert!(detail.contains("disk-unclean"), "{line}");
    let image = env
        .state_home()
        .join("pinfold/disks")
        .join(format!("{disk}.xfs"));
    // Grow the crashed disk offline, and refuse to shrink it back.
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
    // Only now: the guard's cleanup could itself retire the claim.
    drop(hold);
    drop(dead);

    // Box work has the exec service's user, so it can kill the service; its
    // writes, not synced, still reach the disk before the VM ends.
    // Sabotage (run): in init's `serve_control`, drop the `unmount` before
    // the service's end ends PID 1. The append is then missing.
    let killed = env.up(&spec(&first, &disk, false));
    env.exec(
        &first,
        &["sh", "-c", "echo unsynced >> /data/marker && kill -9 -1"],
    );
    let (line, _) = killed.ended();
    assert_eq!(line["reason"], "exited", "{line}");
    let marker = format!("{marker}\nunsynced");

    // Control: the next box to attach the disk reads both boxes' writes.
    let read = |name: &str| {
        let out = env.exec(name, &["cat", "/data/marker"]);
        assert_eq!(out.code, 0, "{out:?}");
        out.stdout.trim().to_string()
    };
    let recovery = env.up(&spec(&first, &disk, false));
    assert_eq!(read(&first), marker);

    // The recovery run writes and deletes a file. The freed blocks return
    // to the host while the box runs.
    let allocated = || fs::metadata(&image).unwrap().blocks() * 512;
    // Blocks a file reuses were already allocated, so both checks allow a
    // sixteenth of slack.
    const FILL: u64 = 256 << 20;
    const MOVED: u64 = FILL * 15 / 16;
    {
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
        let out = env.exec(&first, &["rm", "/data/fill"]);
        assert_eq!(out.code, 0, "{out:?}");
        // XFS frees the file in the background and discards after its next
        // log commit, which each sync asks for.
        let deadline = Instant::now() + COMMAND;
        while allocated() + MOVED > written {
            assert!(Instant::now() < deadline, "{written} -> {}", allocated());
            let out = env.exec(&first, &["sync"]);
            assert_eq!(out.code, 0, "{out:?}");
        }
    }

    // A running box's claim files gone, as a host cleaner would leave them:
    // its disk is still in use, attached writable or read-only.
    // Sabotage (run by hand): in core/runtime/mod.rs's `remove_disk` and
    // core/disk.rs's `resize`, ignore a refused image lock. `disk rm` then
    // removes the running box's disk. With a shared probe instead, it
    // removes the read-only box's.
    let refused_unclaimed = |name: &str| {
        // Another test's `clean` would sweep the box's sockets meanwhile.
        let _hold = hold_maintenance();
        let hidden = hide_claim(name);
        for (code, lines) in [rm(&env), resize(&env, "3G")] {
            assert_eq!(code, 1, "{lines:?}");
            assert_eq!(
                (&lines[0]["event"], &lines[0]["reason"]),
                (&json!("refused"), &json!("disk-in-use")),
                "{}",
                lines[0]
            );
        }
        assert!(image.exists(), "{} was removed", image.display());
        for (from, to) in hidden {
            fs::rename(to, from).unwrap();
        }
    };
    refused_unclaimed(&first);

    drop(recovery);

    // After the writable run ends with `down`, a read-only one comes up
    // and reads the file the discards kept and the expanded filesystem.
    let reading = env.up(&spec(&reader, &disk, true));
    assert_eq!(read(&reader), marker);
    let fs_stat = env.exec(&reader, &["stat", "-f", "-c", "%b %S", "/data"]);
    assert_eq!(fs_stat.code, 0, "{fs_stat:?}");
    let mut parts = fs_stat.stdout.split_whitespace();
    let blocks: u64 = parts.next().unwrap().parse().unwrap();
    let block_size: u64 = parts.next().unwrap().parse().unwrap();
    assert!(
        blocks * block_size > (1536u64 << 20),
        "filesystem did not grow: {} bytes",
        blocks * block_size
    );
    refused_unclaimed(&reader);
    drop(reading);
    assert!(
        image.exists(),
        "{} after the read-only box",
        image.display()
    );
    let (code, lines) = rm(&env);
    assert_eq!(code, 0, "{lines:?}");
    assert!(!image.exists(), "{} after disk rm", image.display());

    pauses_before_the_mac_is_full();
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
    // Sabotage: in core/cp.rs's `resolve_host_dest`, replace
    // `fs::symlink_metadata` with `fs::metadata`. `box cp` to `link_dest`
    // (a symlink to `outside_dir`) then takes the directory branch and fails
    // the `O_NOFOLLOW` open with ELOOP instead of refusing `destination-exists`
    // (or replacing `link_dest` under `--force`).
    // Sabotage (run by hand): in init/export.rs's `cp_recv`, remove the old target
    // before the rename. The share's file is then gone from the host.
    // Export into a new destination, `box cp` into a real host directory and
    // `box cp --force` over a directory without a mount are the positive
    // controls.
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
             && mkdir -p /data/tree/share /data/other/tree && touch /data/other/tree/old \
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

    // Live `box cp` must never follow a symlink at the host destination,
    // either without or with `--force`.
    let cp_box = box_name("cp");
    let share = root.join("share");
    fs::create_dir(&share).unwrap();
    fs::write(share.join("kept"), "host\n").unwrap();
    let mut cp_spec = spec(&cp_box, &disk, false);
    cp_spec["mounts"] = json!([{ "host": share, "guest": "/data/tree/share", "kind": "share" }]);
    let cp_up = env.up(&cp_spec);
    let wrote = env.exec(
        &cp_box,
        &["sh", "-c", "printf 'from-box\\n' > /data/payload"],
    );
    assert_eq!(wrote.code, 0, "{wrote:?}");

    let outside_dir = root.join("outside-dir");
    fs::create_dir(&outside_dir).unwrap();
    let link_dest = root.join("link-dest");
    std::os::unix::fs::symlink(&outside_dir, &link_dest).unwrap();

    // Without --force: refused `destination-exists`, outside_dir untouched.
    let refused = run(
        env.command()
            .args(["box", "cp", &cp_box, ":/data/payload"])
            .arg(&link_dest),
        COMMAND,
    );
    assert_eq!(refused.code, 1, "{refused:?}");
    assert!(
        refused
            .stderr
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
            .any(|word| word == "destination-exists"),
        "{}",
        refused.stderr
    );
    assert!(
        fs::symlink_metadata(&link_dest)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(fs::read_dir(&outside_dir).unwrap().next().is_none());

    // With --force: replaces the symlink itself with the file, outside_dir untouched.
    let forced = run(
        env.command()
            .args(["box", "cp", &cp_box, "--force", ":/data/payload"])
            .arg(&link_dest),
        COMMAND,
    );
    assert_eq!(forced.code, 0, "{forced:?}");
    assert!(
        fs::symlink_metadata(&link_dest)
            .unwrap()
            .file_type()
            .is_file()
    );
    assert_eq!(fs::read(&link_dest).unwrap(), b"from-box\n");
    assert!(fs::read_dir(&outside_dir).unwrap().next().is_none());

    // Control: copying into a real host directory places the file inside it.
    let real_dir = root.join("real-dir");
    fs::create_dir(&real_dir).unwrap();
    let copied = run(
        env.command()
            .args(["box", "cp", &cp_box, ":/data/payload"])
            .arg(&real_dir),
        COMMAND,
    );
    assert_eq!(copied.code, 0, "{copied:?}");
    assert_eq!(fs::read(real_dir.join("payload")).unwrap(), b"from-box\n");

    // A forced copy that fails leaves the old target. Removing this one
    // first would empty the share on the host.
    let tree = root.join("tree");
    fs::create_dir(&tree).unwrap();
    fs::write(tree.join("new"), "").unwrap();
    let force = |dest: &str| {
        run(
            env.command()
                .args(["box", "cp", &cp_box, "--force"])
                .arg(&tree)
                .arg(dest),
            COMMAND,
        )
    };
    let refused = force(":/data");
    assert_eq!(fs::read(share.join("kept")).unwrap(), b"host\n");
    assert_eq!(refused.code, 1, "{refused:?}");
    assert!(
        refused
            .stderr
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
            .any(|word| word == "spec"),
        "{}",
        refused.stderr
    );

    // Control: the same copy over a directory without a mount.
    let replaced = force(":/data/other");
    assert_eq!(replaced.code, 0, "{replaced:?}");
    let listed = env.exec(&cp_box, &["ls", "/data/other/tree"]);
    assert_eq!(listed.stdout, "new\n", "{listed:?}");
    drop(cp_up);
}
