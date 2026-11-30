//! Guarantee 50: a profile with a base applies the base beneath it and is
//! outdated when the base changes.

use std::collections::hash_map::RandomState;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::time::Duration;

use e2e::{Exec, Project, TestEnv, run};

const BUILD: Duration = Duration::from_secs(900);

/// The chain's root `FROM`: a small public base, built in the test's own
/// cache root.
const ROOT_BASE: &str = "debian:trixie-slim";

#[test]
fn a_profile_with_a_base_applies_it_and_is_outdated_when_it_changes() {
    // Sabotage (run): in pi/launch.rs's freshness walk, give `None` where
    // a base is itself outdated (`builds on an outdated image`). After the
    // root changes, only the root names `image-outdated`.
    // The box from the top link with every link's file and seed, and the
    // root alone not outdated after its own rebuild, are the positive
    // controls.
    let env = TestEnv::own_cache("chain");
    let word = format!("{:08x}", RandomState::new().build_hasher().finish() as u32);
    let prefix = format!("e2e-{}-{word}", std::process::id());
    let [root, mid, top] = ["root", "mid", "top"].map(|link| format!("{prefix}-{link}"));
    let profiles = env.config_home().join("pinfold/profiles");
    let link = |name: &str, base: Option<&str>, recipe: String, seeds: &[(&str, &str)]| {
        let dir = profiles.join(name);
        fs::create_dir_all(dir.join("home")).unwrap();
        let config = base.map_or(String::new(), |base| format!("base = \"{base}\"\n"));
        fs::write(dir.join("pinfold.toml"), config).unwrap();
        fs::write(dir.join("Containerfile"), recipe).unwrap();
        for (path, text) in seeds {
            fs::write(dir.join("home").join(path), text).unwrap();
        }
    };
    let recipe = |from: &str, file: &str, text: &str| {
        format!("FROM {from}\nRUN echo {text} > /etc/e2e-{file}\n")
    };
    let above = |base: &str| format!("localhost/pinfold/profile-{base}:latest");
    // Each lower link seeds a path of its own, and one the top replaces.
    let root_link = |text: &str| {
        link(
            &root,
            None,
            recipe(ROOT_BASE, "root", text),
            &[("e2e-root-seed", "root-seed"), ("e2e-seed", "root")],
        );
    };
    root_link("root");
    link(
        &mid,
        Some(&root),
        recipe(&above(&root), "mid", "mid"),
        &[("e2e-mid-seed", "mid-seed")],
    );
    link(
        &top,
        Some(&mid),
        recipe(&above(&mid), "top", "top"),
        &[("e2e-seed", "top")],
    );
    let build = |name: &str| {
        let built = run(env.command().args(["build", "--profile", name]), BUILD);
        assert_eq!(built.code, 0, "build --profile {name}: {built:?}");
    };
    build(&top);

    // A project on the top link.
    let project = Project::new(&env, "chain");
    let file = project.config_dir().join("pinfold.toml");
    let saved = fs::read_to_string(&file).unwrap();
    fs::write(&file, format!("profile = \"{top}\"\n{saved}")).unwrap();
    let launch = || -> Exec {
        project.pinfold(&[
            "--",
            "sh",
            "-c",
            "cd \"$HOME\" && cat /etc/e2e-root /etc/e2e-mid /etc/e2e-top \
             e2e-root-seed e2e-mid-seed e2e-seed",
        ])
    };
    let outdated = |out: &Exec| -> Vec<String> {
        [&root, &mid, &top]
            .into_iter()
            .filter(|name| {
                let reference = above(name);
                out.stderr.lines().any(|line| {
                    tokens(line).any(|token| token == "image-outdated")
                        && tokens(line).any(|token| token == reference)
                })
            })
            .cloned()
            .collect()
    };
    let files = |root_text: &str| format!("{root_text}\nmid\ntop\nroot-seedmid-seedtop");

    // A change at the root names every image above it.
    root_link("root-2");
    let changed = launch();
    assert_eq!(changed.code, 0, "{changed:?}");
    assert_eq!(
        outdated(&changed),
        [root.clone(), mid.clone(), top.clone()],
        "{}",
        changed.stderr
    );

    // The root rebuilt alone is current; the two above it now record a
    // base that is not the root's image, and are named.
    build(&root);
    let root_only = launch();
    assert_eq!(root_only.code, 0, "{root_only:?}");
    assert_eq!(
        outdated(&root_only),
        [mid.clone(), top.clone()],
        "{}",
        root_only.stderr
    );

    // After the chain's rebuild, no image is named at all, and the top's
    // box has every link's file and seed, the new root's among them, and
    // the top's replacement.
    build(&top);
    let rebuilt = launch();
    assert_eq!(
        (rebuilt.code, rebuilt.stdout.clone()),
        (0, files("root-2")),
        "{rebuilt:?}"
    );
    assert!(
        !rebuilt
            .stderr
            .lines()
            .any(|line| tokens(line).any(|token| token == "image-outdated")),
        "{}",
        rebuilt.stderr
    );
}

fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| c.is_whitespace() || ",;`'\"()".contains(c))
        .map(|token| token.trim_end_matches(['.', ':']))
}
