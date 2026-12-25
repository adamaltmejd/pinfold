//! Guarantee 15: cleanup removes only pinfold's garbage.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use e2e::{COMMAND, Project, TestEnv, box_name, hold_maintenance, run};
use serde_json::json;

const BUILD: Duration = Duration::from_secs(600);

#[test]
fn cleanup_removes_only_pinfolds_garbage() {
    // Sabotage (not run): in cli/rm.rs, drop the three `in_use` refusals.
    // `rm` of the live project then marks it for removal and names no
    // `project-in-use`.
    // Sabotage (not run): in cli/rm.rs, take the name from `select_project`
    // (which falls back to `PINFOLD_PROJECT`), or drop the `interactive`
    // refusal. `rm` without a name, or without `--yes`, then removes the idle
    // project's state and disks.
    // Sabotage (not run): in cli/rm.rs, take every disk instead of the
    // project's own. `rm` of the idle project is then refused for the live
    // one's disks.
    // The idle project's state and disks going is the positive control.
    // Sabotage (not run): in cli/clean.rs, remove on `--dry-run` too. The dry
    // run then removes the unpinned artifact version; `clean` removing it is
    // the control.
    // Sabotage (not run): in cli/clean.rs, make `project_state_exists` return
    // false. `clean` then removes the idle project's image,
    // whose state is still there.
    // Sabotage (not run): in catalog.rs's `remove`, drop the lease test.
    // `clean` then removes the retired profile image the live project's box
    // runs. The retired profile's image going is the positive control.
    // Sabotage (not run): in catalog.rs's `collect_unreferenced`, drop the
    // lease test. The rebuild then deletes the image it superseded under the
    // live box. That image going once the box stopped is the control.
    // Sabotage (not run): in core/image.rs's `build`, give an agent image
    // empty family labels. The idle project's agent image then stays after
    // its state is gone.
    // Sabotage (not run): in core/image/preparation.rs, drop `every_cache`'s
    // digest check. `clean` then removes the directory pinfold did not make
    // from among the build caches. The other builder root's cache going is
    // the control.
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
    // An idle project: one session, ended and stopped.
    idle.pinfold(&["--", "true"]).ok("idle session");
    idle.pinfold(&["stop"]).ok("stop");
    let (live, idle) = (Facts::of(&env, &live), Facts::of(&env, &idle));
    // The agent image's repository (Images).
    let idle_agent = format!("localhost/pinfold/agents-project-{}:latest", idle.id);
    // The live box's image, by id: a rebuild moves its name below.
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
    // An artifact version no pin names.
    let unpinned = env.cache_home().join("pinfold/artifacts/e2e-unpinned/0");
    fs::create_dir_all(&unpinned).unwrap();
    fs::write(unpinned.join("file"), "unpinned\n").unwrap();
    // Another builder root's build cache, beside a directory of the user's.
    let caches = env.cache_home().join("pinfold/builder");
    let (cache, foreign) = (caches.join("0".repeat(64)), caches.join("e2e-foreign"));
    for dir in [&cache, &foreign] {
        fs::create_dir(dir).unwrap();
        fs::write(dir.join("cache.ext4"), "cache\n").unwrap();
    }

    // Dead boxes are every root's to prune; hold them through `clean`.
    let hold = hold_maintenance();
    let listed = run(env.command().args(["clean", "--dry-run"]), COMMAND);
    assert_eq!(listed.code, 0, "{listed:?}");
    assert!(
        unpinned.exists(),
        "clean --dry-run removed {}",
        unpinned.display()
    );
    // `rm` is refused without a NAME, even when PINFOLD_PROJECT is set, and
    // without a terminal or `--yes` to confirm it.
    for (args, reason) in [
        (["rm", "--yes"], "project-required"),
        (["rm", &idle.id], "confirmation-required"),
    ] {
        let refused = run(&mut idle.project.command(&args), COMMAND);
        assert_ne!(refused.code, 0, "{args:?}: {refused:?}");
        assert!(refused.stderr.contains(reason), "{args:?}: {refused:?}");
        for path in idle.state() {
            assert!(path.exists(), "{} after {args:?}", path.display());
        }
    }
    let cleaned = run(env.command().arg("clean"), COMMAND);
    drop(hold);
    assert_eq!(cleaned.code, 0, "{cleaned:?}");
    for path in [&unpinned, &cache] {
        assert!(!path.exists(), "clean kept {}", path.display());
    }
    assert!(
        foreign.join("cache.ext4").exists(),
        "clean removed {}",
        foreign.display()
    );
    for path in idle.state().chain(live.state()) {
        assert!(path.exists(), "{} after clean", path.display());
    }
    // The retired profile's image is gone; the idle project's runnable
    // agent image, whose state stays, and the retired one a live box runs,
    // stay.
    assert!(!has_image(&env, &retired), "clean kept {retired}");
    assert!(has_image(&env, &idle_agent), "clean removed {idle_agent}");
    assert!(has_image(&env, &boxed_id), "clean removed {boxed_id}");

    let rm = |id: &str| run(env.command().args(["rm", id, "--yes"]), COMMAND);
    let refused = rm(&live.id);
    assert_ne!(refused.code, 0, "{refused:?}");
    assert!(refused.stderr.contains("project-in-use"), "{refused:?}");
    let removed = rm(&idle.id);
    assert_eq!(removed.code, 0, "{removed:?}");
    for path in idle.state() {
        assert!(!path.exists(), "{} after rm", path.display());
    }
    // Its agent image went with its state; its configuration file stays.
    assert!(!has_image(&env, &idle_agent), "rm kept {idle_agent}");
    assert_eq!(fs::read(&idle.config).unwrap(), idle_config);
    for path in live.state() {
        assert!(path.exists(), "{} after rm", path.display());
    }
    let read = live
        .project
        .pinfold(&["--", "sh", "-c", "cat \"$HOME/e2e-marker\" /tmp/e2e-box"]);
    assert_eq!(read.ok("read back"), format!("kept\n{box_mark}"));

    // A rebuild moves the name off the live box's image, which stays until
    // the box stops.
    build_retired(&env, "e2e-boxed", "FROM debian:trixie-slim\n");
    assert!(has_image(&env, &boxed_id), "a build removed {boxed_id}");
    live.project.pinfold(&["stop"]).ok("stop");
    let hold = hold_maintenance();
    let cleaned = run(env.command().arg("clean"), COMMAND);
    drop(hold);
    assert_eq!(cleaned.code, 0, "{cleaned:?}");
    assert!(!has_image(&env, &boxed_id), "clean kept {boxed_id}");
}

/// Two profile images built in `env`'s cache root from another
/// configuration root, over a `base` of the Debian base alone. `env`'s
/// own configuration root has neither profile, so both are retired.
fn retired_profiles(env: &TestEnv) -> [String; 2] {
    ["e2e-retired", "e2e-boxed"]
        .map(|name| build_retired(env, name, "FROM localhost/pinfold/profile-base:latest\n"))
}

fn build_retired(env: &TestEnv, name: &str, recipe: &str) -> String {
    let side = env.root().join("side-config");
    for (name, recipe) in [("base", "FROM debian:trixie-slim\n"), (name, recipe)] {
        let profile = side.join("pinfold/profiles").join(name);
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join("Containerfile"), recipe).unwrap();
    }
    let built = run(
        env.command()
            .env("XDG_CONFIG_HOME", &side)
            .args(["build", "--profile", name]),
        BUILD,
    );
    assert_eq!(built.code, 0, "build --profile {name}: {built:?}");
    format!("localhost/pinfold/profile-{name}:latest")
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

    fn state(&self) -> impl Iterator<Item = &PathBuf> {
        std::iter::once(&self.state_dir).chain(&self.disks)
    }
}
