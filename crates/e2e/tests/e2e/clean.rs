//! Guarantee 15: cleanup removes only pinfold's garbage.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use e2e::{
    COMMAND, Client, Project, TestEnv, hold_maintenance, json_lines, run, tree, wait_exited,
};

#[test]
fn cleanup_removes_only_pinfolds_garbage() {
    // Sabotage (run): in cli.rs, drop the `!live.contains(&project.id)`
    // test in `CleanPlan::idle` and the `locks.contains_key` skip in
    // `CleanPlan::remove`. The kept project's state directory is then gone.
    // Dropping only the live test passes: the owner's project lock still
    // keeps the project.
    // The idle project's state and disks going is the positive control.
    // Sabotage (run): in cli.rs, make `CleanPlan::idle` ignore the
    // `Scope::Project` filter. `clean --idle 0s` from the live project's
    // folder then removes the idle project's state and disks.
    // Sabotage (run): in cli.rs, make `current_scope` return
    // `Scope::NoProject`. `clean --idle 0s` from the idle project's own
    // folder then keeps its state and disks.
    // Sabotage (run): in main.rs, drop the `clean` exemption
    // from the automatic pass. A dry run from a state root whose daily
    // pass is due then removes the unpinned artifact version; `clean`
    // removing it is the control.
    // Its own cache root, so its `clean` empties only its own builder
    // cache, and a small image of its own: the default image's tools are
    // not needed.
    let env = TestEnv::own_cache("clean");
    let image = small_image(&env);
    let live = Project::new(&env, "live");
    let idle = Project::new(&env, "idle");
    for project in [&live, &idle] {
        let file = project.config_dir().join("pinfold.toml");
        let saved = fs::read_to_string(&file).unwrap();
        fs::write(&file, format!("image = \"{image}\"\n{saved}")).unwrap();
    }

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
    // An idle project: one session, ended, and a host file in its
    // checkout. The owner `box list` names while the session runs has
    // exited before `clean`: until then it holds the project's lock.
    let client =
        Client::spawn(idle.command(&["--", "sh", "-c", "echo started; read line; exit 0"]));
    assert_eq!(client.line(), "started");
    let owner = owner(&env, &idle);
    client.finish();
    wait_exited(owner);
    fs::write(idle.root().join("host-file"), "host\n").unwrap();

    let (live, idle) = (Facts::of(&env, &live), Facts::of(&env, &idle));
    let idle_tree = tree(&idle.root);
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
    // From another project's folder, `--idle` keeps the idle project.
    let scoped = run(
        &mut live.project.command(&["clean", "--idle", "0s"]),
        COMMAND,
    );
    assert_eq!(scoped.code, 0, "{scoped:?}");
    for path in idle.state() {
        assert!(path.exists(), "{} after scoped clean", path.display());
    }
    // From its own folder, it removes it.
    let cleaned = run(
        &mut idle.project.command(&["clean", "--idle", "0s"]),
        COMMAND,
    );
    assert_eq!(cleaned.code, 0, "{cleaned:?}");
    assert!(!unpinned.exists(), "clean kept {}", unpinned.display());
    for path in idle.state() {
        assert!(!path.exists(), "{} after clean", path.display());
    }
    assert_eq!(tree(&idle.root), idle_tree);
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

/// The owner pid `box list` names for `project`'s one box.
fn owner(env: &TestEnv, project: &Project) -> u32 {
    let config = project.config();
    let id = config["project"]["id"].as_str().expect("project id");
    let label = format!("dev.pinfold.project={id}");
    let listed = run(
        env.command().args(["box", "list", "--label", &label]),
        COMMAND,
    );
    let listed = json_lines(&listed.ok("box list"));
    assert_eq!(listed.len(), 1, "boxes of project {id}: {listed:?}");
    listed[0]["owner"].as_u64().expect("owner") as u32
}

/// A caller image of the Debian base alone, built in `env`'s cache root.
fn small_image(env: &TestEnv) -> String {
    let dir = env.root().join("image");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("Containerfile"), "FROM debian:trixie-slim\n").unwrap();
    let built = run(
        env.command()
            .args(["image", "build", "e2e-clean", "--containerfile"])
            .arg(dir.join("Containerfile"))
            .arg("--context")
            .arg(&dir),
        Duration::from_secs(600),
    );
    assert_eq!(built.code, 0, "image build: {built:?}");
    "localhost/pinfold/image-e2e-clean:latest".to_string()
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

/// One project's checkout, configuration file, state directory and disks.
struct Facts<'a> {
    project: &'a Project<'a>,
    root: PathBuf,
    config: PathBuf,
    state_dir: PathBuf,
    disks: Vec<PathBuf>,
}

impl<'a> Facts<'a> {
    fn of(env: &TestEnv, project: &'a Project<'a>) -> Facts<'a> {
        let config = project.config();
        let id = config["project"]["id"].as_str().expect("project id");
        // Disks: a disk is `<state>/pinfold/disks/<name>.ext4`. On macOS
        // the project folder is a share, so only the home disk exists.
        let disks = ["home", "project"]
            .into_iter()
            .filter_map(|kind| config["project"]["disks"][kind].as_str())
            .map(|name| env.state_home().join(format!("pinfold/disks/{name}.ext4")))
            .collect();
        Facts {
            project,
            root: project.root().to_path_buf(),
            config: project.config_dir().join("pinfold.toml"),
            state_dir: env.state_home().join("pinfold/projects").join(id),
            disks,
        }
    }

    fn state(&self) -> impl Iterator<Item = &PathBuf> {
        std::iter::once(&self.state_dir).chain(&self.disks)
    }
}
