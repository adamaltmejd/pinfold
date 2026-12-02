//! Guarantee 8: if the owner dies the box loses its way out, its claim
//! stays unclean until a prune, and the leftover can be removed.

use e2e::{
    COMMAND, Client, Fixture, Held, Leftover, Project, TestEnv, box_name, default_image,
    hold_maintenance, json_lines, run, spawn,
};
use serde_json::json;

#[test]
fn losing_the_owner_fails_closed() {
    // Sabotage (run): skip `clean::prune_boxes` in cli.rs's `prune`. The
    // prune then prints no `pruned` line for the leftover. Sabotage (run):
    // in core/ownership.rs's `Claim::prepare`, retire an old record again
    // instead of refusing, and drop the record check before it in
    // core/box.rs's `up`. The restart then comes ready. The other root
    // seeing the owner alive before the kill, and the name coming up again
    // after the prune, are the positive controls.
    let image = default_image();
    let env = TestEnv::new("owner");
    // A second state root, created before the hold below.
    let other = TestEnv::new("owner-other");
    let name = box_name("owner");
    let fixture = Fixture::hold();
    let spec = json!({
        "name": name,
        "image": image,
        "egress": { "routes": { "fixture.internal": fixture.route() } },
    });
    let up = env.up(&spec);

    // The box's way out is open: a request through its proxy reaches the
    // host fixture, which holds it.
    let mut held = spawn(
        env.command()
            .args(["box", "exec", &name, "--", "curl", "-sS", "-o", "/dev/null"])
            .arg("http://fixture.internal/"),
    );
    assert_eq!(fixture.held(), Held::Arrived);

    // Control: before the kill the other root sees the owner alive.
    let run_id = up.ready()["run_id"].as_str().expect("run_id").to_string();
    let owner = json!(up.pid());
    let listed = other.listed(&run_id);
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(
        (&listed[0]["owner"], &listed[0]["owner_alive"]),
        (&owner, &json!(true)),
        "{}",
        listed[0]
    );

    let hold = hold_maintenance();
    let leftover = up.kill_owner();

    // The box loses its way out with its owner: the held request's
    // connection closes, on macOS too, where nothing outside the binary
    // shows the VM end. Sabotage (not run): run the proxy in a process
    // that outlives the owner; the connection then stays open and
    // `held` panics after COMMAND.
    assert_eq!(fixture.held(), Held::Closed);
    let _ = held.kill();
    let _ = held.wait();

    // Another state root sees the owner dead and the box unclean.
    // Sabotage (not run): in core/clean.rs's `owner`, report `alive` true.
    // The other root then lists the owner alive and the box `running`.
    let listed = other.listed(leftover.run_id());
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(
        (
            &listed[0]["name"],
            &listed[0]["owner"],
            &listed[0]["owner_alive"],
            &listed[0]["state"]
        ),
        (
            &json!(name),
            &json!(leftover.owner()),
            &json!(false),
            &json!("unclean")
        ),
        "{}",
        listed[0]
    );
    // A restart of the name is refused until a prune.
    // Sabotage (not run): in core/box.rs, skip the `NameInUse` refusal for
    // an existing ownership record. The restart then comes ready.
    match env.start(&spec) {
        Ok(up) => panic!("came ready over an unclean claim: {}", up.ready()),
        Err(line) => assert_eq!(
            (&line["event"], &line["reason"]),
            (&json!("refused"), &json!("name-in-use")),
            "{line}"
        ),
    }
    // The prune removes the leftover, naming the owner pid the test killed.
    let pruned = run(other.command().args(["box", "prune"]), COMMAND);
    assert_eq!(pruned.code, 0, "{pruned:?}");
    assert!(
        json_lines(&pruned.stdout).contains(&json!({
            "event": "pruned",
            "box": name,
            "owner": leftover.owner(),
        })),
        "box prune: {pruned:?}"
    );
    assert!(other.listed(leftover.run_id()).is_empty());
    drop(hold);
    drop(leftover);

    // The name is reusable.
    drop(env.up(&spec));

    project_client_exits_125(&env);
}

fn project_client_exits_125(env: &TestEnv) {
    let project = Project::new(env, "project");
    let config = project.config();
    let id = config["project"]["id"].as_str().expect("project id");

    let client =
        Client::spawn(project.command(&["--", "sh", "-c", "echo started; exec sleep 600"]));
    assert_eq!(client.line(), "started", "the session");

    // The one box labeled with this project's id; its owner is detached.
    let label = format!("dev.pinfold.project={id}");
    let listed = run(
        env.command().args(["box", "list", "--label", &label]),
        COMMAND,
    );
    let listed = json_lines(&listed.stdout);
    assert_eq!(listed.len(), 1, "boxes of project {id}: {listed:?}");
    let leftover = Leftover::listed(env, &listed[0]);
    // On Linux, the proof that killing the owner leaves nothing below it,
    // the VMM included. Sabotage: drop `set_pdeathsig` from `enter` in
    // core/runtime/firecracker/jail.rs. The VMM then outlives its owner
    // and `wait_gone` times out.
    #[cfg(target_os = "linux")]
    let below = e2e::Below::of(leftover.owner());
    let kill = leftover.kill();
    assert_eq!(kill.code, 0, "kill the project owner: {kill:?}");

    // `finish` closes stdin, which `sleep` never reads.
    assert_eq!(client.finish(), 125, "the client after its owner's SIGKILL");
    // The client can exit before the VMM has; removing the leftover
    // before then fails on a still-running orphan VMM.
    #[cfg(target_os = "linux")]
    below.wait_gone();
    drop(leftover);
}
