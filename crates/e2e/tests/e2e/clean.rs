//! Guarantee 15: cleanup removes only pinfold's garbage.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use e2e::{COMMAND, Client, Project, TestEnv, box_name, hold_maintenance, run, tree};
use serde_json::json;

const BUILD: Duration = Duration::from_secs(600);

#[test]
fn cleanup_removes_only_pinfolds_garbage() {
    // Sabotage (run): in cli/clean.rs, drop the `!live.contains(&project.id)`
    // test in `CleanPlan::idle` and the `locks.contains_key` skip in
    // `CleanPlan::remove`. The kept project's state directory is then gone.
    // Dropping only the live test passes: the owner's project lock still
    // keeps the project.
    // The idle project's state and disks going is the positive control.
    // Sabotage (run): in cli/clean.rs, make `CleanPlan::idle` ignore the
    // `Scope::Project` filter. `clean --idle 0s` naming the live project
    // then removes the idle project's state and disks.
    // Sabotage (not run): in cli/clean.rs, resolve the `--idle` project with
    // `select_project` (which falls back to `PINFOLD_PROJECT`). `clean --idle 0s`
    // with only `PINFOLD_PROJECT` set then exits 0 and removes the idle
    // project's state and disks.
    // Sabotage (run): in main.rs, drop the `clean` exemption
    // from the automatic pass. A dry run from a state root whose daily
    // pass is due then removes the unpinned artifact version; `clean`
    // removing it is the control.
    // Sabotage (not run): in cli/clean.rs, make `project_state_exists` return
    // false. The scoped clean then removes the idle project's image,
    // whose state is still there.
    // Sabotage (not run): in core/clean.rs's `remove_images`, drop the
    // in-use test, and in catalog.rs's `remove`, the lease test. The
    // scoped clean then removes the retired profile image the live
    // project's box runs. Dropping only the in-use test passes: the live
    // owner's lease still keeps the image.
    // The retired profile's image going is the positive control.
    // Sabotage (not run): in core/image.rs's `build`, give an agent image
    // empty family labels. The idle project's agent image then stays after
    // its state is gone.
    // Sabotage (not run): in pi/session/owner.rs's `teardown`, drop the
    // `record_run`. `clean --idle 1d` then removes the project whose box
    // started long ago and stopped just now. In pi/state.rs's
    // `state_dirs`, use the recorded time alone. The same clean then
    // removes the project with an old record and a disk just written.
    // Its own cache root, so its `clean` empties only its own builder
    // cache and retires only its own images. Small images: the default
    // image's tools are not needed.
    let env = TestEnv::own_cache("clean");
    let [retired, boxed] = retired_profiles(&env);
    // This root's `base` is the Debian base alone, and its `default` adds
    // nothing but an agent recipe that installs nothing, so the idle
    // project has both a project image and an agent image over it.
    let profiles = env.config_home().join("pinfold/profiles");
    for (file, recipe) in [
        ("base/Containerfile", "FROM debian:trixie-slim\n"),
        (
            "default/Containerfile",
            "FROM localhost/pinfold/profile-base:latest\n",
        ),
        (
            "default/agents/Containerfile",
            "ARG PINFOLD_BASE\nFROM ${PINFOLD_BASE}\n",
        ),
    ] {
        fs::create_dir_all(profiles.join(file).parent().unwrap()).unwrap();
        fs::write(profiles.join(file), recipe).unwrap();
    }
    let live = Project::new(&env, "live");
    let idle = Project::new(&env, "idle");
    let file = live.config_dir().join("pinfold.toml");
    let saved = fs::read_to_string(&file).unwrap();
    fs::write(&file, format!("image = \"{boxed}\"\n{saved}")).unwrap();
    fs::write(
        idle.config_dir().join("Containerfile"),
        "FROM debian:trixie-slim\n",
    )
    .unwrap();
    let built = run(&mut idle.command(&["build"]), BUILD);
    assert_eq!(built.code, 0, "build: {built:?}");

    // A kept project with a live box and no clients: its one session wrote
    // a file to its home disk, a disk on both OSes, and one to the box's
    // own /tmp, which a replacement box would not have, and ended.
    let box_mark = format!("box-{}", std::process::id());
    live.pinfold(&["start"]).ok("start");
    live.pinfold(&[
        "--",
        "sh",
        "-c",
        "echo kept > \"$HOME/e2e-marker\" && echo \"$1\" > /tmp/e2e-box && sync",
        "sh",
        &box_mark,
    ])
    .ok("write");
    // An idle project: one session, ended. Its owner holds the project's
    // lock through teardown and releases it before `stop` can see the box gone.
    let client =
        Client::spawn(idle.command(&["--", "sh", "-c", "echo started; read line; exit 0"]));
    assert_eq!(client.line(), "started");
    // The host dates its start long ago, and once it stopped its disks too:
    // only the stop is recent.
    let (live, idle) = (Facts::of(&env, &live), Facts::of(&env, &idle));
    idle.backdate_record();
    client.finish();
    idle.project.pinfold(&["stop"]).ok("stop");
    let written = fs::metadata(&idle.disks[0]).unwrap().modified().unwrap();
    for disk in &idle.disks {
        set_modified(disk, UNIX_EPOCH);
    }
    // The agent image's repository (Images).
    let idle_agent = format!("localhost/pinfold/agents-project-{}:latest", idle.id);
    // The live box's image, by id: which of its tags stays is not the
    // guarantee.
    let listed = run(
        env.command().args([
            "box",
            "list",
            "--label",
            &format!("dev.pinfold.project={}", live.id),
        ]),
        COMMAND,
    )
    .ok("box list");
    let line: serde_json::Value = serde_json::from_str(listed.lines().next().unwrap()).unwrap();
    let boxed_id = line["image"]["id"].as_str().expect("image id").to_string();
    let idle_config = fs::read(&idle.config).unwrap();
    for facts in [&live, &idle] {
        for path in facts.state() {
            assert!(path.exists(), "{} before clean", path.display());
        }
    }
    let live_record = contents(&live.state_dir);
    // An artifact version no pin names, which automatic maintenance
    // removes, and a state root whose daily pass is due.
    let unpinned = env.cache_home().join("pinfold/artifacts/e2e-unpinned/0");
    fs::create_dir_all(&unpinned).unwrap();
    fs::write(unpinned.join("file"), "unpinned\n").unwrap();
    let fresh = env.root().join("fresh-state");
    fs::create_dir(&fresh).unwrap();

    // Dead boxes are every root's to prune; hold them through `clean`.
    let hold = hold_maintenance();
    let listed = run(
        env.command()
            .env("XDG_STATE_HOME", &fresh)
            .args(["clean", "--dry-run"]),
        COMMAND,
    );
    assert_eq!(listed.code, 0, "{listed:?}");
    assert!(
        unpinned.exists(),
        "clean --dry-run removed {}",
        unpinned.display()
    );
    // `--idle` without an explicit NAME or --all-projects is refused even when
    // PINFOLD_PROJECT is set, and keeps the idle project.
    let implicit = run(
        &mut idle.project.command(&["clean", "--idle", "0s"]),
        COMMAND,
    );
    assert_ne!(
        implicit.code, 0,
        "clean --idle without explicit NAME: {implicit:?}"
    );
    for path in idle.state() {
        assert!(
            path.exists(),
            "{} after refused implicit clean",
            path.display()
        );
    }
    // Naming the live project keeps the idle project.
    let scoped = run(
        env.command().args(["clean", "--idle", "0s", &live.id]),
        COMMAND,
    );
    assert_eq!(scoped.code, 0, "{scoped:?}");
    for path in idle.state() {
        assert!(path.exists(), "{} after scoped clean", path.display());
    }
    // The retired profile's image is gone; the idle project's runnable
    // agent image, whose state stays, and the retired one a live box runs,
    // stay.
    assert!(!has_image(&env, &retired), "clean kept {retired}");
    assert!(has_image(&env, &idle_agent), "clean removed {idle_agent}");
    assert!(has_image(&env, &boxed_id), "clean removed {boxed_id}");
    // Naming the idle project keeps it while its stop is recent, or, as
    // after a killed owner that recorded none, its disk's last write.
    let clean_idle = || {
        let cleaned = run(
            env.command().args(["clean", "--idle", "1d", &idle.id]),
            COMMAND,
        );
        assert_eq!(cleaned.code, 0, "{cleaned:?}");
    };
    clean_idle();
    for path in idle.state() {
        assert!(path.exists(), "{} after a recent stop", path.display());
    }
    idle.backdate_record();
    set_modified(&idle.disks[0], written);
    clean_idle();
    for path in idle.state() {
        assert!(path.exists(), "{} after a recent write", path.display());
    }
    // With neither recent, it goes.
    set_modified(&idle.disks[0], UNIX_EPOCH);
    clean_idle();
    assert!(!unpinned.exists(), "clean kept {}", unpinned.display());
    for path in idle.state() {
        assert!(!path.exists(), "{} after clean", path.display());
    }
    // Its agent image went with its state; its configuration file stays.
    assert!(!has_image(&env, &idle_agent), "clean kept {idle_agent}");
    assert_eq!(fs::read(&idle.config).unwrap(), idle_config);

    let everything = run(
        env.command()
            .args(["clean", "--idle", "0s", "--all-projects"]),
        COMMAND,
    );
    drop(hold);
    assert_eq!(everything.code, 0, "{everything:?}");
    for path in live.state() {
        assert!(path.exists(), "{} after clean", path.display());
    }
    assert_eq!(contents(&live.state_dir), live_record);
    let read = live
        .project
        .pinfold(&["--", "sh", "-c", "cat \"$HOME/e2e-marker\" /tmp/e2e-box"]);
    assert_eq!(read.ok("read back"), format!("kept\n{box_mark}"));
}

/// Two profile images built in `env`'s cache root from another
/// configuration root, over a `base` of the Debian base alone. `env`'s
/// own configuration root has neither profile, so both are retired.
fn retired_profiles(env: &TestEnv) -> [String; 2] {
    let side = env.root().join("side-config");
    let profiles = side.join("pinfold/profiles");
    let names = ["e2e-retired", "e2e-boxed"];
    for (name, recipe) in [
        ("base", "FROM debian:trixie-slim\n"),
        (names[0], "FROM localhost/pinfold/profile-base:latest\n"),
        (names[1], "FROM localhost/pinfold/profile-base:latest\n"),
    ] {
        fs::create_dir_all(profiles.join(name)).unwrap();
        fs::write(profiles.join(name).join("Containerfile"), recipe).unwrap();
    }
    names.map(|name| {
        let built = run(
            env.command()
                .env("XDG_CONFIG_HOME", &side)
                .args(["build", "--profile", name]),
            BUILD,
        );
        assert_eq!(built.code, 0, "build --profile {name}: {built:?}");
        format!("localhost/pinfold/profile-{name}:latest")
    })
}

/// Whether `box up` finds `image`, a reference or an image id: a box
/// starts on it, or `up` refuses with `image-missing`.
fn has_image(env: &TestEnv, image: &str) -> bool {
    match env.start(&json!({ "name": box_name("clean-image"), "image": image })) {
        Ok(up) => {
            drop(up);
            true
        }
        Err(line) => {
            assert_eq!(line["reason"], "image-missing", "box up on {image}: {line}");
            false
        }
    }
}

fn set_modified(path: &Path, time: SystemTime) {
    fs::File::open(path).unwrap().set_modified(time).unwrap();
}

/// Every file under `dir` and its bytes.
fn contents(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    tree(dir)
        .into_iter()
        .filter(|(path, _, _)| fs::symlink_metadata(path).unwrap().is_file())
        .map(|(path, _, _)| {
            let bytes = fs::read(&path).unwrap();
            (path, bytes)
        })
        .collect()
}

/// One project's configuration file, state directory and disks.
struct Facts<'a> {
    project: &'a Project<'a>,
    id: String,
    config: PathBuf,
    state_dir: PathBuf,
    disks: Vec<PathBuf>,
}

impl<'a> Facts<'a> {
    fn of(env: &TestEnv, project: &'a Project<'a>) -> Facts<'a> {
        let config = project.config();
        let id = config["project"]["name"].as_str().expect("project name");
        // Disks: a disk is `<state>/pinfold/disks/<name>.xfs`.
        let disks = ["home", "project"]
            .into_iter()
            .filter_map(|kind| config["project"]["disks"][kind].as_str())
            .map(|name| env.state_home().join(format!("pinfold/disks/{name}.xfs")))
            .collect();
        Facts {
            project,
            id: id.to_string(),
            config: project.config_dir().join("pinfold.toml"),
            state_dir: env.state_home().join("pinfold/projects").join(id),
            disks,
        }
    }

    /// Date the project's last recorded run long ago.
    fn backdate_record(&self) {
        fs::write(self.state_dir.join("state.json"), r#"{"last_run":0}"#).unwrap();
    }

    fn state(&self) -> impl Iterator<Item = &PathBuf> {
        std::iter::once(&self.state_dir).chain(&self.disks)
    }
}
