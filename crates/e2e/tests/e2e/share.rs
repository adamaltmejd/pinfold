//! Guarantee 48: a share reaches only its folder by path, a read-only
//! folder is read-only, and a project holding a protected path is refused.

use std::fs;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::time::Duration;

use e2e::{BASE_IMAGE, Project, TestEnv, box_name, run, tree};
use serde_json::json;

const BUILD: Duration = Duration::from_secs(900);

#[test]
fn a_share_reaches_only_its_folder_and_a_protected_path_is_refused() {
    // Sabotage (run): delete `paths.extend(extra)` in core/mounts.rs's
    // `protected_paths`. With the configuration directory symlinked in,
    // `-- true` then runs and exits 0.
    // Sabotage (not run): in `protected_paths`, drop the init's own directory
    // (keep `artifacts/init`). With `artifacts/init/<sha>` linked in, the
    // `host-path-in-project` refusal of `-- true` is then missing.
    // `config edit` succeeding and the same project running, with each
    // symlink removed, are the positive controls.
    // The init case moves the initramfs every box boots from, so
    // the cache root, and with it the image store, is the test's own.
    let env = TestEnv::own_cache("protected");
    let built = run(env.command().args(["build", "--profile", "default"]), BUILD);
    assert_eq!(built.code, 0, "build --profile default: {built:?}");
    // A user profile on base's image, which each project selects.
    let profile = env.config_home().join("pinfold/profiles/e2e-profile");
    fs::create_dir_all(&profile).unwrap();
    fs::write(profile.join("pinfold.toml"), "").unwrap();

    // For each protected directory, a new project that has never run: the
    // directory is moved into its checkout and linked from where pinfold
    // reads it. Both commands are refused and change nothing under the
    // state or config roots or the moved directory; with the link replaced
    // by the directory, both succeed.
    // Also the supplied init's own directory, below
    // `artifacts/init`, which the first case's control installs, in a
    // project with no configuration yet: refused, `config edit` saves none.
    let cases = ["config", "profile", "init"];
    let mut projects: Vec<Project> = Vec::new();
    for case in cases {
        let name = format!("protected-{case}");
        let project = if case == "init" {
            Project::unconfigured(&env, &name)
        } else {
            let project = Project::new(&env, &name);
            let file = project.config_dir().join("pinfold.toml");
            let saved = fs::read_to_string(&file).unwrap();
            fs::write(&file, format!("profile = \"e2e-profile\"\n{saved}")).unwrap();
            project
        };
        let protected = match case {
            "config" => project.config_dir().to_path_buf(),
            "profile" => profile.clone(),
            _ => {
                // No box of the earlier cases still attaches it.
                for earlier in &projects {
                    let stop = earlier.pinfold(&["stop"]);
                    assert_eq!(stop.code, 0, "{stop:?}");
                }
                let inits: Vec<_> = fs::read_dir(env.cache_home().join("pinfold/artifacts/init"))
                    .unwrap()
                    .map(|entry| entry.unwrap().path())
                    .collect();
                assert_eq!(inits.len(), 1, "{inits:?}");
                inits[0].clone()
            }
        };
        let protected = protected.as_path();
        let inside = project.root().join("linked");
        fs::rename(protected, &inside).unwrap();
        symlink(&inside, protected).unwrap();
        // `config edit` first: the control creates a configuration.
        let commands = [&["config", "edit"][..], &["--", "true"]];
        for args in commands {
            // The config root's tree holds the link, not what it names.
            let trees = || {
                (
                    tree(env.state_home()),
                    tree(env.config_home()),
                    tree(&inside),
                )
            };
            let before = trees();
            let out = project.pinfold(args);
            // A setup failure exits 125; the spec names no code for `config
            // edit`.
            match args[0] {
                "--" => assert_eq!(out.code, 125, "{protected:?} linked in: {out:?}"),
                _ => assert_ne!(out.code, 0, "{protected:?} linked in: {out:?}"),
            }
            assert!(
                tokens(&out.stderr).any(|token| token == "host-path-in-project"),
                "{args:?}: {}",
                out.stderr
            );
            assert_eq!(trees(), before, "{args:?} with {protected:?} linked in");
        }
        fs::remove_file(protected).unwrap();
        fs::rename(&inside, protected).unwrap();
        for args in commands {
            let out = project.pinfold(args);
            assert_eq!(out.code, 0, "{args:?} with {protected:?} in place: {out:?}");
        }
        projects.push(project);
    }

    read_only_folder(&env, &projects[0]);
    share_reaches_only_its_folder(&env, &projects[1]);
    no_mount_below_a_mount(&env);
}

/// A read-only folder inside the state root is refused at the box start,
/// before a box exists. With a fixture folder in its place, the same
/// project's box reads it and cannot write it.
// Sabotage (not run), refusal: in pi/config.rs `admit_folder`, pass `false`
// instead of `true` to `check_paths_outside`. The folder, a real directory
// inside the state root that contains no protected path, then runs and
// exits 0. This proves only the start check's direction "folder inside a
// protected path".
// Sabotage (not run), control: in `build_plan` only, push each folder
// with `MountKind::Share`. On macOS the write then lands and the host
// bytes differ; the read fails if the folder is dropped from the plan.
fn read_only_folder(env: &TestEnv, project: &Project) {
    // A configuration change applies only to a box not running.
    let stop = project.pinfold(&["stop"]);
    assert_eq!(stop.code, 0, "{stop:?}");
    // A guest path and content no image holds.
    let token = e2e::random();
    let guest = format!("/folder-{token}");
    let content = format!("note {token}\n");
    let folder = env.root().join("folder");
    fs::create_dir(&folder).unwrap();
    // A host must be its real path; on macOS the temporary root is not.
    let folder = fs::canonicalize(&folder).unwrap();
    fs::write(folder.join("note"), &content).unwrap();
    let file = project.config_dir().join("pinfold.toml");
    // The settings `config edit` and the profile case left, and one folder.
    let settings = |host: &Path| {
        fs::write(
            &file,
            format!(
                "profile = \"e2e-profile\"\nmounts = [{{ host = {:?}, guest = {guest:?} }}]\n",
                host.to_str().unwrap()
            ),
        )
        .unwrap();
    };

    // A real directory the earlier runs made inside the state root:
    // refused, with no state written.
    let inside = fs::canonicalize(env.state_home().join("pinfold/projects")).unwrap();
    assert!(inside.is_dir(), "{inside:?}");
    settings(&inside);
    let before = tree(env.state_home());
    let out = project.pinfold(&["--", "true"]);
    assert_eq!(out.code, 125, "{out:?}");
    assert!(
        tokens(&out.stderr).any(|token| token == "host-path-in-project"),
        "{}",
        out.stderr
    );
    assert_eq!(tree(env.state_home()), before);

    // Control: the fixture folder in its place. The read prints the file;
    // the write of bytes prints its errno, EROFS. Through a writable mount
    // the bytes would reach the host file.
    settings(&folder);
    let out = project.pinfold(&[
        "--",
        "perl",
        "-e",
        "open(my $f, '<', \"$ARGV[0]/note\") or die \"read: $!\\n\"; print <$f>;
         my $w;
         if (open($w, '>>', \"$ARGV[0]/note\") and print {$w} \"box\\n\" and close($w)) { print \"written\\n\" } else { print 0 + $!, \"\\n\" }",
        &guest,
    ]);
    assert_eq!(fs::read_to_string(folder.join("note")).unwrap(), content);
    assert_eq!(out.code, 0, "{out:?}");
    assert_eq!(out.stdout, format!("{content}30\n"));
}

/// In a running share, an outward symlink and paths outside it reach no
/// host file.
// Sabotage (not run): in core/runtime/vz/mod.rs, pass the share source's
// parent as the `VZSharedDirectory` URL. The working directory then shows
// the parent's entries, so `readlink out` prints nothing and `inside`
// reads `2`, not `0 inside`.
fn share_reaches_only_its_folder(env: &TestEnv, project: &Project) {
    let outside = env.root().join("outside");
    fs::create_dir(&outside).unwrap();
    let secret = outside.join("secret");
    fs::write(&secret, "secret\n").unwrap();
    let shared = env.root().join("shared-folder");
    fs::create_dir(&shared).unwrap();
    let shared = fs::canonicalize(&shared).unwrap();
    symlink(&secret, shared.join("out")).unwrap();
    fs::write(shared.join("inside"), "inside\n").unwrap();

    // Sabotage (not run): in pi/config.rs's `admit_folder`, drop the
    // `source_beneath(&project, host)` check for `MountKind::Share`. This
    // start then either succeeds or fails without the `spec` token.
    // A share folder containing the project root is refused as `spec`.
    let project_parent = fs::canonicalize(project.root().parent().unwrap()).unwrap();
    fs::write(
        project.config_dir().join("pinfold.toml"),
        format!(
            "profile = \"e2e-profile\"\nmounts = [{{ host = {:?}, guest = \"/parent\", kind = \"share\" }}]\n",
            project_parent.to_str().unwrap()
        ),
    )
    .unwrap();
    let refused = project.pinfold(&["--", "true"]);
    assert_eq!(refused.code, 125, "{refused:?}");
    assert!(
        tokens(&refused.stderr).any(|token| token == "spec"),
        "{}",
        refused.stderr
    );

    // Control: a sibling share mounted at its host path (so the outward
    // link's target is also the path a `..` walk would take) runs and
    // reaches only its folder.
    fs::write(
        project.config_dir().join("pinfold.toml"),
        format!(
            "profile = \"e2e-profile\"\nmounts = [{{ host = {:?}, guest = {:?}, kind = \"share\" }}]\n",
            shared.to_str().unwrap(),
            shared.to_str().unwrap()
        ),
    )
    .unwrap();

    // Each path's open errno, or 0 with the bytes it read.
    let out = project.pinfold(&[
        "--",
        "sh",
        "-c",
        "cd \"$1\" && readlink out
         perl -e 'for (@ARGV) { if (open(my $f, \"<\", $_)) { print \"0 \", <$f> } else { print 0 + $!, \"\\n\" } }' \
           out inside",
        "sh",
        shared.to_str().unwrap(),
    ]);
    assert_eq!(out.code, 0, "{out:?}");
    // ENOENT for the way out; the share's own file reads.
    assert_eq!(out.stdout, format!("{}\n2\n0 inside\n", secret.display()));
}

/// A read-only mount whose destination lies below another
/// read-only mount's is refused `spec`; the same two mounts side by side
/// start.
// Sabotage (not run): in core/mounts.rs's `prepare`, check below shares
// only. The nested `box up` is then no longer refused `spec`.
fn no_mount_below_a_mount(env: &TestEnv) {
    let (outer, inner) = (env.root().join("outer"), env.root().join("inner"));
    fs::create_dir(&outer).unwrap();
    fs::create_dir(&inner).unwrap();
    let name = box_name("mount-below");
    let spec = |inner_guest: &str| {
        json!({
            "name": name,
            "image": BASE_IMAGE,
            "mounts": [
                { "host": outer, "guest": "/outer" },
                { "host": inner, "guest": inner_guest },
            ],
        })
    };
    match env.start(&spec("/outer/inner")) {
        Ok(up) => panic!("came ready with a mount below a mount: {}", up.ready()),
        Err(line) => assert_eq!(
            (&line["event"], &line["reason"]),
            (&json!("refused"), &json!("spec")),
            "{line}"
        ),
    }
    // Control: the same mounts side by side.
    drop(env.up(&spec("/inner")));
}

fn tokens(text: &str) -> impl Iterator<Item = &str> {
    text.split(|c: char| !(c.is_ascii_alphanumeric() || c == '-'))
}
